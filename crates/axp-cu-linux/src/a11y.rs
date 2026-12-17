use std::time::Duration;

use axp_cu_core::{A11yNode, A11ySnapshot, CuError, CuResult};
use serde::Deserialize;
use tokio::process::Command;

/// Default maximum number of accessibility nodes returned in a snapshot.
pub const DEFAULT_MAX_A11Y_NODES: usize = 120;
/// Default approximate byte budget for serialized accessibility nodes.
pub const DEFAULT_MAX_A11Y_BYTES: usize = 3_800;

const A11Y_TIMEOUT: Duration = Duration::from_secs(15);

const AT_SPI_PROBE_SCRIPT: &str = r##"
import json, sys

INTERESTING_ROLES = {
    "push button", "push-button", "toggle button", "toggle-button",
    "check box", "check-box", "radio button", "radio-button",
    "menu item", "menu-item", "check menu item", "check-menu-item",
    "radio menu item", "radio-menu-item", "text", "entry",
    "combo box", "combo-box",
    "link", "page tab", "page-tab", "tab", "list item", "list-item",
    "tree item", "tree-item", "slider", "spin button", "spin-button",
    "icon", "label", "heading", "frame", "dialog",
}

SECURE_ROLES = {"password text", "password-text", "password_text"}

def collect_with_gi():
    import gi
    gi.require_version("Atspi", "2.0")
    from gi.repository import Atspi

    desktop = Atspi.get_desktop(0)
    nodes = []
    visited = 0
    stack = []
    for i in range(desktop.get_child_count()):
        child = desktop.get_child_at_index(i)
        if child is not None:
            stack.append((child, 0))

    while stack and visited < 2500:
        acc, depth = stack.pop()
        visited += 1
        if depth > 32:
            continue
        try:
            role = " ".join((acc.get_role_name() or "").split())
            if role.lower() in SECURE_ROLES:
                continue
            name = (acc.get_name() or "").strip()
            text = ""
            try:
                ti = acc.get_text_iface()
                if ti is not None:
                    nchars = min(ti.get_character_count(), 80)
                    if nchars > 0:
                        text = (ti.get_text(0, nchars) or "").strip()
            except Exception:
                pass

            if role.lower() in INTERESTING_ROLES and (name or text):
                comp = acc.get_component_iface()
                if comp is not None:
                    rect = comp.get_extents(Atspi.CoordType.SCREEN)
                    if rect.width > 0 and rect.height > 0:
                        nodes.append({
                            "role": role.lower().replace(" ", "-"),
                            "name": name[:80],
                            "text": text[:80] if text != name else "",
                            "x": int(rect.x),
                            "y": int(rect.y),
                            "w": int(rect.width),
                            "h": int(rect.height),
                        })

            cc = acc.get_child_count()
            for idx in range(cc - 1, -1, -1):
                ch = acc.get_child_at_index(idx)
                if ch is not None:
                    stack.append((ch, depth + 1))
        except Exception:
            continue
    return nodes

def collect_with_pyatspi():
    import pyatspi

    desktop = pyatspi.Registry.getDesktop(0)
    nodes = []
    visited = 0
    stack = [(app, 0) for app in reversed(list(desktop)) if app is not None]

    while stack and visited < 2500:
        acc, depth = stack.pop()
        visited += 1
        if depth > 32:
            continue
        try:
            role = " ".join((acc.getRoleName() or "").split())
            if role.lower() in SECURE_ROLES:
                continue
            name = (acc.name or "").strip()
            text = ""
            try:
                ti = acc.queryText()
                nchars = min(ti.characterCount, 80)
                if nchars > 0:
                    text = (ti.getText(0, nchars) or "").strip()
            except Exception:
                pass

            if role.lower() in INTERESTING_ROLES and (name or text):
                comp = acc.queryComponent()
                ext = comp.getExtents(pyatspi.DESKTOP_COORDS)
                if ext.width > 0 and ext.height > 0:
                    nodes.append({
                        "role": role.lower().replace(" ", "-"),
                        "name": name[:80],
                        "text": text[:80] if text != name else "",
                        "x": int(ext.x),
                        "y": int(ext.y),
                        "w": int(ext.width),
                        "h": int(ext.height),
                    })

            children = list(acc)
            for ch in reversed(children):
                if ch is not None:
                    stack.append((ch, depth + 1))
        except Exception:
            continue
    return nodes

try:
    out = collect_with_gi()
except Exception as gi_err:
    try:
        out = collect_with_pyatspi()
    except Exception as py_err:
        sys.stderr.write(f"AT-SPI2 probe unavailable (gi: {gi_err}; pyatspi: {py_err})\n")
        sys.exit(1)

print(json.dumps(out))
"##;

#[derive(Debug, Deserialize)]
struct RawA11yNode {
    #[serde(default)]
    role: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    x: i32,
    #[serde(default)]
    y: i32,
    #[serde(default)]
    w: i32,
    #[serde(default)]
    h: i32,
}

fn strip_ax_prefix_ci(s: &str) -> &str {
    match s.get(..2) {
        Some(prefix) if prefix.eq_ignore_ascii_case("ax") => s.get(2..).unwrap_or(s),
        _ => s,
    }
}

fn is_secure_role(role: &str) -> bool {
    let mut parts = role.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    match (parts.next(), parts.next()) {
        (None, None) => {
            let normalized = strip_ax_prefix_ci(first);
            normalized.eq_ignore_ascii_case("password-text")
                || normalized.eq_ignore_ascii_case("password_text")
                || normalized.eq_ignore_ascii_case("securetextfield")
        }
        (Some(second), None) => {
            first.eq_ignore_ascii_case("password") && second.eq_ignore_ascii_case("text")
        }
        _ => false,
    }
}

/// Parses and prunes raw AT-SPI JSON output into an `A11ySnapshot` bounded by `max_nodes` and `max_bytes`.
pub fn parse_a11y_json(raw: &str, max_nodes: usize, max_bytes: usize) -> CuResult<A11ySnapshot> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CuError::Protocol(
            "AT-SPI probe returned empty JSON output".to_string(),
        ));
    }

    let raw_nodes: Vec<RawA11yNode> = serde_json::from_str(trimmed)
        .map_err(|e| CuError::Protocol(format!("invalid AT-SPI JSON: {e}")))?;

    let mut nodes = Vec::with_capacity(raw_nodes.len().min(max_nodes));
    let mut total_bytes = 0usize;
    let mut truncated = false;

    for raw_node in raw_nodes {
        let role = raw_node.role.trim();
        if role.is_empty() || is_secure_role(role) {
            continue;
        }
        let name = raw_node.name.trim();
        let text = raw_node.text.trim();

        if (name.is_empty() && text.is_empty()) || raw_node.w <= 0 || raw_node.h <= 0 {
            continue;
        }

        let clipped_name: String = name.chars().take(80).collect();
        let clipped_text: String = if !text.is_empty() && text != name {
            text.chars().take(80).collect()
        } else {
            String::new()
        };

        let approx_bytes = role.len() + clipped_name.len() + clipped_text.len() + 48;
        if nodes.len() >= max_nodes || total_bytes.saturating_add(approx_bytes) > max_bytes {
            truncated = true;
            break;
        }

        total_bytes = total_bytes.saturating_add(approx_bytes);
        nodes.push(A11yNode {
            role: role.to_string(),
            name: clipped_name,
            text: clipped_text,
            x: raw_node.x,
            y: raw_node.y,
            w: raw_node.w,
            h: raw_node.h,
            editable: false,
            focused: false,
        });
    }

    Ok(A11ySnapshot { nodes, truncated })
}

/// Reads the live AT-SPI2 accessibility tree via the `python3 -c` probe script.
pub(crate) async fn read_a11y_python() -> CuResult<A11ySnapshot> {
    let fut = Command::new("python3")
        .arg("-c")
        .arg(AT_SPI_PROBE_SCRIPT)
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(A11Y_TIMEOUT, fut)
        .await
        .map_err(|_| {
            CuError::Backend(format!(
                "AT-SPI2 probe timed out after {}s",
                A11Y_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| CuError::Backend(format!("failed to spawn python3 AT-SPI2 probe: {e}")))?;

    if !output.status.success() {
        let code = output.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(CuError::Backend(format!(
            "AT-SPI2 probe exited with {code}: {stderr}"
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_a11y_json(&stdout, DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES)
}

/// Reads the live AT-SPI2 accessibility tree via native D-Bus first, falling back to `python3 -c` on failure.
pub async fn read_a11y_tree() -> CuResult<A11ySnapshot> {
    #[cfg(target_os = "linux")]
    if let Ok(snapshot) = crate::a11y_dbus::read_a11y_dbus().await
        && !snapshot.nodes.is_empty()
    {
        return Ok(snapshot);
    }

    read_a11y_python().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_nodes_and_skips_invalid_entries() {
        let json = r#"[
            {"role": "push-button", "name": "Submit", "text": "Submit", "x": 10, "y": 20, "w": 80, "h": 30},
            {"role": "entry", "name": "Search", "text": "hello", "x": 15, "y": 60, "w": 200, "h": 28},
            {"role": "label", "name": "", "text": "", "x": 0, "y": 0, "w": 50, "h": 20},
            {"role": "label", "name": "Hidden", "text": "", "x": 0, "y": 0, "w": 0, "h": 20}
        ]"#;

        let snap = parse_a11y_json(json, DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES).unwrap();
        assert!(!snap.truncated);
        assert_eq!(snap.nodes.len(), 2);
        assert_eq!(snap.nodes[0].name, "Submit");
        assert_eq!(snap.nodes[0].text, "");
        assert_eq!(snap.nodes[1].text, "hello");
    }

    #[test]
    fn enforces_max_nodes_and_max_bytes_pruning() {
        let mut items = Vec::new();
        for i in 0..150 {
            items.push(format!(
                r#"{{"role":"push-button","name":"Btn{i}","text":"","x":{i},"y":10,"w":40,"h":20}}"#
            ));
        }
        let json = format!("[{}]", items.join(","));

        let snap_nodes = parse_a11y_json(&json, 120, 100_000).unwrap();
        assert!(snap_nodes.truncated);
        assert_eq!(snap_nodes.nodes.len(), 120);

        let snap_bytes = parse_a11y_json(&json, 120, 200).unwrap();
        assert!(snap_bytes.truncated);
        assert!(snap_bytes.nodes.len() < 10);
    }

    #[test]
    fn rejects_empty_or_malformed_json() {
        assert!(parse_a11y_json("", 120, 3_800).is_err());
        assert!(parse_a11y_json("{not valid", 120, 3_800).is_err());
        let empty = parse_a11y_json("[]", 120, 3_800).unwrap();
        assert!(empty.nodes.is_empty());
        assert!(!empty.truncated);
    }

    #[test]
    fn probe_script_excludes_and_prunes_password_roles() {
        let interesting_start = AT_SPI_PROBE_SCRIPT
            .find("INTERESTING_ROLES = {")
            .expect("INTERESTING_ROLES defined");
        let interesting_end = AT_SPI_PROBE_SCRIPT[interesting_start..]
            .find('}')
            .expect("INTERESTING_ROLES closed");
        let interesting_block =
            &AT_SPI_PROBE_SCRIPT[interesting_start..interesting_start + interesting_end];
        assert!(!interesting_block.contains("password text"));
        assert!(!interesting_block.contains("password-text"));

        assert!(
            AT_SPI_PROBE_SCRIPT
                .contains(r#"SECURE_ROLES = {"password text", "password-text", "password_text"}"#)
        );

        let (gi_body, py_body) = AT_SPI_PROBE_SCRIPT
            .split_once("def collect_with_pyatspi():")
            .expect("both collectors present");

        let gi_guard = gi_body
            .find("if role.lower() in SECURE_ROLES:")
            .expect("gi checks SECURE_ROLES");
        let gi_name = gi_body.find("acc.get_name()").expect("gi reads name");
        let gi_text = gi_body.find("ti.get_text(").expect("gi reads text");
        let gi_children = gi_body
            .find("cc = acc.get_child_count()")
            .expect("gi descends into children");
        assert!(gi_guard < gi_name);
        assert!(gi_guard < gi_text);
        assert!(gi_guard < gi_children);

        let py_guard = py_body
            .find("if role.lower() in SECURE_ROLES:")
            .expect("pyatspi checks SECURE_ROLES");
        let py_name = py_body.find("acc.name").expect("pyatspi reads name");
        let py_text = py_body.find("ti.getText(").expect("pyatspi reads text");
        let py_children = py_body
            .find("children = list(acc)")
            .expect("pyatspi descends into children");
        assert!(py_guard < py_name);
        assert!(py_guard < py_text);
        assert!(py_guard < py_children);
    }

    #[test]
    fn parse_a11y_json_strips_password_roles() {
        let json = r#"[
            {"role": "entry", "name": "Username", "text": "alice", "x": 10, "y": 10, "w": 200, "h": 28},
            {"role": "password-text", "name": "Password", "text": "secret1", "x": 10, "y": 40, "w": 200, "h": 28},
            {"role": "password text", "name": "Confirm", "text": "secret2", "x": 10, "y": 70, "w": 200, "h": 28},
            {"role": "password_text", "name": "PIN", "text": "secret3", "x": 10, "y": 100, "w": 200, "h": 28},
            {"role": "Password Text", "name": "Passphrase", "text": "secret4", "x": 10, "y": 130, "w": 200, "h": 28},
            {"role": "securetextfield", "name": "Secret", "text": "secret5", "x": 10, "y": 160, "w": 200, "h": 28},
            {"role": "AXSecureTextField", "name": "MacSecret", "text": "secret6", "x": 10, "y": 190, "w": 200, "h": 28},
            {"role": "  Password   Text \t ", "name": "SpacedSecret", "text": "secret7", "x": 10, "y": 210, "w": 200, "h": 28},
            {"role": "push-button", "name": "Sign In", "text": "", "x": 10, "y": 230, "w": 80, "h": 30}
        ]"#;

        let snap = parse_a11y_json(json, DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES).unwrap();
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["Username", "Sign In"]);
    }
}
