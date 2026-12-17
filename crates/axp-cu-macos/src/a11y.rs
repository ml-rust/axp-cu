use axp_cu_core::{A11yNode, A11ySnapshot, CuError, CuResult};
use serde_json::Value;

pub const DEFAULT_MAX_A11Y_NODES: usize = 120;
pub const DEFAULT_MAX_A11Y_BYTES: usize = 3_800;

/// Builds the JXA System Events / AXUIElement JSON probe script.
#[must_use]
pub fn build_ax_probe_jxa(max_nodes: usize) -> String {
    format!(
        "const se = Application('System Events');\n\
         const procs = se.processes.whose({{ frontmost: true }});\n\
         const out = [];\n\
         function isSecureRole(raw) {{\n\
           const s = String(raw || '').trim().replace(/\\s+/g, ' ').toLowerCase().replace(/^ax/, '');\n\
           return s === 'securetextfield' || s === 'password-text' || s === 'password text' || s === 'password_text';\n\
         }}\n\
         if (procs.length > 0) {{\n\
           const proc = procs[0];\n\
           function walk(el, depth) {{\n\
             if (out.length >= {max_nodes} || depth > 8) return;\n\
             try {{\n\
               const role = String(el.role() || '');\n\
               let subrole = '';\n\
               try {{ subrole = String(el.subrole() || ''); }} catch (e) {{}}\n\
               if (role === 'AXSecureTextField' || subrole === 'AXSecureTextField' || isSecureRole(role) || isSecureRole(subrole)) return;\n\
               try {{\n\
                 let name = '';\n\
                 try {{ name = String(el.name() || ''); }} catch (e) {{}}\n\
                 if (!name) {{ try {{ name = String(el.title() || ''); }} catch (e) {{}} }}\n\
                 let text = '';\n\
                 try {{\n\
                   const val = el.value();\n\
                   text = (val === null || val === undefined) ? '' : String(val);\n\
                 }} catch (e) {{}}\n\
                 const pos = el.position();\n\
                 const sz = el.size();\n\
                 if (pos && sz && pos.length >= 2 && sz.length >= 2) {{\n\
                   out.push({{\n\
                     role: role,\n\
                     name: name,\n\
                     text: text,\n\
                     x: Math.round(pos[0]),\n\
                     y: Math.round(pos[1]),\n\
                     w: Math.round(sz[0]),\n\
                     h: Math.round(sz[1])\n\
                   }});\n\
                 }}\n\
               }} catch (e) {{}}\n\
               const children = el.uiElements();\n\
               for (let i = 0; i < children.length && out.length < {max_nodes}; i++) {{\n\
                 walk(children[i], depth + 1);\n\
               }}\n\
             }} catch (e) {{}}\n\
           }}\n\
           const wins = proc.windows();\n\
           for (let i = 0; i < wins.length && out.length < {max_nodes}; i++) {{\n\
             walk(wins[i], 0);\n\
           }}\n\
         }}\n\
         JSON.stringify(out);"
    )
}

fn strip_ax_prefix_ci(s: &str) -> &str {
    match s.get(..2) {
        Some(prefix) if prefix.eq_ignore_ascii_case("ax") => s.get(2..).unwrap_or(s),
        _ => s,
    }
}

fn is_secure_ax_role(role: &str) -> bool {
    let mut parts = role.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    match (parts.next(), parts.next()) {
        (None, None) => {
            let normalized = strip_ax_prefix_ci(first);
            normalized.eq_ignore_ascii_case("securetextfield")
                || normalized.eq_ignore_ascii_case("password-text")
                || normalized.eq_ignore_ascii_case("password_text")
        }
        (Some(second), None) => {
            first.eq_ignore_ascii_case("password") && second.eq_ignore_ascii_case("text")
        }
        _ => false,
    }
}

fn has_secure_ax_field(obj: &serde_json::Map<String, Value>) -> bool {
    ["role", "AXRole", "subrole", "AXSubrole"]
        .iter()
        .filter_map(|key| obj.get(*key).and_then(Value::as_str))
        .any(is_secure_ax_role)
}

pub(crate) fn is_interesting_ax_role(role: &str) -> bool {
    let trimmed = role.trim();
    let lowered = trimmed.to_ascii_lowercase();
    let normalized = lowered.strip_prefix("ax").unwrap_or(&lowered);
    matches!(
        normalized,
        "button"
            | "push-button"
            | "toggle-button"
            | "checkbox"
            | "check-box"
            | "radiobutton"
            | "radio-button"
            | "menuitem"
            | "menu-item"
            | "menubaritem"
            | "check-menu-item"
            | "radio-menu-item"
            | "textfield"
            | "textarea"
            | "searchfield"
            | "text"
            | "entry"
            | "combobox"
            | "combo-box"
            | "popupbutton"
            | "link"
            | "tab"
            | "page-tab"
            | "listitem"
            | "list-item"
            | "row"
            | "cell"
            | "treeitem"
            | "tree-item"
            | "slider"
            | "incrementor"
            | "spin-button"
            | "statictext"
            | "label"
            | "heading"
            | "window"
            | "frame"
            | "dialog"
            | "sheet"
            | "toolbar"
            | "icon"
            | "image"
            | "menu"
            | "menubar"
            | "disclosuretriangle"
    )
}

fn str_field<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> &'a str {
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            return s;
        }
    }
    ""
}

fn value_as_i32(val: &Value) -> Option<i32> {
    if let Some(n) = val.as_i64() {
        return i32::try_from(n).ok();
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= f64::from(i32::MIN)
        && f <= f64::from(i32::MAX)
    {
        return Some(f.round() as i32);
    }
    None
}

fn int_field(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<i32> {
    for key in keys {
        if let Some(n) = obj.get(*key).and_then(value_as_i32) {
            return Some(n);
        }
    }
    None
}

fn extract_pair_from_value(val: &Value, x_keys: &[&str], y_keys: &[&str]) -> Option<(i32, i32)> {
    match val {
        Value::Array(arr) => {
            let a = arr.first().and_then(value_as_i32)?;
            let b = arr.get(1).and_then(value_as_i32)?;
            Some((a, b))
        }
        Value::Object(map) => {
            let a = int_field(map, x_keys)?;
            let b = int_field(map, y_keys)?;
            Some((a, b))
        }
        _ => None,
    }
}

fn extract_bounds(obj: &serde_json::Map<String, Value>) -> Option<(i32, i32, i32, i32)> {
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        int_field(obj, &["x"]),
        int_field(obj, &["y"]),
        int_field(obj, &["w", "width"]),
        int_field(obj, &["h", "height"]),
    ) {
        return Some((x, y, w, h));
    }

    let pos_val = obj.get("position").or_else(|| obj.get("AXPosition"))?;
    let size_val = obj.get("size").or_else(|| obj.get("AXSize"))?;
    let (x, y) = extract_pair_from_value(pos_val, &["x"], &["y"])?;
    let (w, h) = extract_pair_from_value(size_val, &["w", "width"], &["h", "height"])?;
    Some((x, y, w, h))
}

/// Parses and prunes an AXUIElement JSON payload into an [`A11ySnapshot`].
pub fn parse_ax_json(json_str: &str, max_nodes: usize, max_bytes: usize) -> CuResult<A11ySnapshot> {
    let trimmed = json_str.trim();
    if trimmed.is_empty() {
        return Ok(A11ySnapshot {
            nodes: Vec::new(),
            truncated: false,
        });
    }

    let root: Value = serde_json::from_str(trimmed)
        .map_err(|e| CuError::Protocol(format!("invalid AX JSON: {e}")))?;

    let mut stack: Vec<&Value> = match &root {
        Value::Array(arr) => arr.iter().rev().collect(),
        Value::Object(map) => {
            if let Some(Value::Array(arr)) = map.get("nodes") {
                arr.iter().rev().collect()
            } else {
                vec![&root]
            }
        }
        _ => {
            return Err(CuError::Protocol(
                "AX JSON root must be an array or object".to_string(),
            ));
        }
    };

    let mut nodes = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    while let Some(item) = stack.pop() {
        let Some(obj) = item.as_object() else {
            continue;
        };

        if has_secure_ax_field(obj) {
            continue;
        }

        if let Some(Value::Array(children)) = obj
            .get("children")
            .or_else(|| obj.get("AXChildren"))
            .or_else(|| obj.get("uiElements"))
        {
            for child in children.iter().rev() {
                stack.push(child);
            }
        }

        let role = str_field(obj, &["role", "AXRole"]).trim();
        if !is_interesting_ax_role(role) {
            continue;
        }

        let name = str_field(obj, &["name", "title", "AXTitle", "AXDescription"]).trim();
        let text = str_field(obj, &["text", "value", "AXValue"]).trim();
        if name.is_empty() && text.is_empty() {
            continue;
        }

        let Some((x, y, w, h)) = extract_bounds(obj) else {
            continue;
        };
        if w <= 0 || h <= 0 {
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
            x,
            y,
            w,
            h,
            editable: crate::a11y_native::is_editable_macos_role(role),
            focused: false,
        });
    }

    Ok(A11ySnapshot { nodes, truncated })
}

/// Reads the frontmost macOS window accessibility tree via JXA System Events.
pub async fn read_a11y() -> CuResult<A11ySnapshot> {
    #[cfg(target_os = "macos")]
    {
        read_a11y_macos().await
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CuError::Backend("axp-cu-macos requires macOS".into()))
    }
}

#[cfg(target_os = "macos")]
async fn read_a11y_macos() -> CuResult<A11ySnapshot> {
    use std::time::Duration;
    use tokio::process::Command;

    let script = build_ax_probe_jxa(DEFAULT_MAX_A11Y_NODES);
    let fut = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", &script])
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(15), fut)
        .await
        .map_err(|_| CuError::Backend("osascript a11y probe timed out after 15s".into()))?
        .map_err(|e| CuError::Backend(format!("failed to invoke osascript for a11y: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CuError::Backend(format!(
            "osascript a11y probe failed with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let raw_json = String::from_utf8_lossy(&output.stdout);
    parse_ax_json(&raw_json, DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_ax_probe_jxa_script() {
        let script = build_ax_probe_jxa(120);
        assert!(script.contains("Application('System Events')"));
        assert!(script.contains("out.length >= 120"));
        assert!(script.contains("JSON.stringify(out)"));
    }

    #[test]
    fn probe_script_checks_secure_field_before_reading_value_or_children() {
        let script = build_ax_probe_jxa(120);
        let subrole_pos = script
            .find("el.subrole()")
            .expect("probe must inspect subrole");
        let secure_guard_pos = script
            .find("AXSecureTextField")
            .expect("probe must check AXSecureTextField");
        let name_pos = script.find("el.name()").expect("probe reads name");
        let value_pos = script.find("el.value()").expect("probe reads value");
        let children_pos = script
            .find("el.uiElements()")
            .expect("probe reads children");

        assert!(subrole_pos < secure_guard_pos);
        assert!(secure_guard_pos < name_pos);
        assert!(secure_guard_pos < value_pos);
        assert!(secure_guard_pos < children_pos);
    }

    #[test]
    fn probe_script_isolates_attribute_errors_from_child_traversal() {
        let script = build_ax_probe_jxa(120);
        let value_pos = script.find("el.value()").expect("probe reads value");
        let children_pos = script
            .find("el.uiElements()")
            .expect("probe reads children");
        let between = &script[value_pos..children_pos];
        assert!(
            between.contains("catch"),
            "attribute read errors must not abort child traversal"
        );
    }

    #[test]
    fn parse_ax_json_drops_secure_fields_and_nested_children() {
        let payload = r#"{
            "AXRole": "AXWindow",
            "AXTitle": "Sign In",
            "AXPosition": [0, 0],
            "AXSize": [800, 600],
            "AXChildren": [
                {
                    "AXRole": "AXTextField",
                    "AXTitle": "Username",
                    "AXValue": "alice",
                    "AXPosition": [10, 20],
                    "AXSize": [200, 24]
                },
                {
                    "AXRole": "AXSecureTextField",
                    "AXTitle": "Password",
                    "AXValue": "super-secret-1",
                    "AXPosition": [10, 50],
                    "AXSize": [200, 24],
                    "AXChildren": [
                        {
                            "AXRole": "AXStaticText",
                            "AXTitle": "nested-secret-1",
                            "AXPosition": [12, 52],
                            "AXSize": [100, 20]
                        }
                    ]
                },
                {
                    "role": "password-text",
                    "name": "PIN",
                    "text": "9999",
                    "x": 10,
                    "y": 80,
                    "w": 200,
                    "h": 24,
                    "children": [
                        {
                            "role": "AXButton",
                            "name": "nested-secret-2",
                            "x": 12,
                            "y": 82,
                            "w": 50,
                            "h": 20
                        }
                    ]
                },
                {
                    "AXRole": "AXTextField",
                    "AXSubrole": "AXSecureTextField",
                    "AXTitle": "Token",
                    "AXValue": "tok_secret_3",
                    "AXPosition": [10, 110],
                    "AXSize": [200, 24],
                    "uiElements": [
                        {
                            "role": "AXStaticText",
                            "name": "nested-secret-3",
                            "x": 12,
                            "y": 112,
                            "w": 100,
                            "h": 20
                        }
                    ]
                },
                {
                    "role": "AXTextField",
                    "subrole": "",
                    "AXSubrole": "  axSecureTextField  ",
                    "AXTitle": "MaskedAlias",
                    "AXValue": "alias_secret_4",
                    "AXPosition": [10, 125],
                    "AXSize": [200, 24],
                    "AXChildren": [
                        {
                            "role": "AXStaticText",
                            "name": "nested-secret-4",
                            "x": 12,
                            "y": 127,
                            "w": 100,
                            "h": 20
                        }
                    ]
                },
                {
                    "role": "  Password   Text \t ",
                    "name": "MultiSpaceSecret",
                    "text": "space_secret_5",
                    "x": 10,
                    "y": 135,
                    "w": 200,
                    "h": 24
                },
                {
                    "AXRole": "AXButton",
                    "AXTitle": "Submit",
                    "AXPosition": [10, 150],
                    "AXSize": [80, 28]
                }
            ]
        }"#;

        let snap = parse_ax_json(payload, 50, 4096).expect("valid AX JSON");
        assert!(!snap.truncated);
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["Sign In", "Username", "Submit"]);
        for node in &snap.nodes {
            assert!(!node.name.contains("secret"));
            assert!(!node.text.contains("secret"));
            assert_ne!(node.name, "Password");
            assert_ne!(node.name, "PIN");
            assert_ne!(node.name, "Token");
        }
    }

    #[test]
    fn parses_and_prunes_nested_ax_json() {
        let payload = r#"{
            "AXRole": "AXApplication",
            "AXTitle": "TextEdit",
            "AXChildren": [
                {
                    "AXRole": "AXWindow",
                    "AXTitle": "Untitled",
                    "AXPosition": [10, 20],
                    "AXSize": [800, 600],
                    "AXChildren": [
                        {
                            "role": "AXGroup",
                            "name": "Container",
                            "x": 10,
                            "y": 40,
                            "w": 100,
                            "h": 50,
                            "children": [
                                {
                                    "role": "AXButton",
                                    "name": "Save",
                                    "text": "",
                                    "x": 20,
                                    "y": 50,
                                    "w": 80,
                                    "h": 24
                                },
                                {
                                    "role": "AXTextField",
                                    "name": "Filename",
                                    "text": "notes.txt",
                                    "x": 110,
                                    "y": 50,
                                    "w": 200,
                                    "h": 24
                                },
                                {
                                    "role": "AXButton",
                                    "name": "Hidden",
                                    "x": 0,
                                    "y": 0,
                                    "w": 0,
                                    "h": 20
                                }
                            ]
                        }
                    ]
                }
            ]
        }"#;

        let snap = parse_ax_json(payload, 50, 4096).expect("valid AX JSON");
        assert!(!snap.truncated);
        assert_eq!(snap.nodes.len(), 3);
        assert_eq!(snap.nodes[0].role, "AXWindow");
        assert_eq!(snap.nodes[0].name, "Untitled");
        assert_eq!(snap.nodes[1].role, "AXButton");
        assert_eq!(snap.nodes[1].name, "Save");
        assert_eq!(snap.nodes[2].role, "AXTextField");
        assert_eq!(snap.nodes[2].text, "notes.txt");
    }

    #[test]
    fn enforces_max_nodes_and_max_bytes_truncation() {
        let payload = r#"[
            {"role": "AXButton", "name": "One", "text": "", "x": 1, "y": 1, "w": 10, "h": 10},
            {"role": "AXButton", "name": "Two", "text": "", "x": 2, "y": 2, "w": 10, "h": 10},
            {"role": "AXButton", "name": "Three", "text": "", "x": 3, "y": 3, "w": 10, "h": 10}
        ]"#;

        let by_nodes = parse_ax_json(payload, 2, 10_000).expect("node limit");
        assert!(by_nodes.truncated);
        assert_eq!(by_nodes.nodes.len(), 2);

        let by_bytes = parse_ax_json(payload, 100, 70).expect("byte limit");
        assert!(by_bytes.truncated);
        assert_eq!(by_bytes.nodes.len(), 1);
    }

    #[test]
    fn handles_empty_and_invalid_ax_json() {
        let empty = parse_ax_json("   ", 10, 1000).expect("empty string");
        assert!(empty.nodes.is_empty());
        assert!(!empty.truncated);

        assert!(matches!(
            parse_ax_json("{not json", 10, 1000),
            Err(CuError::Protocol(_))
        ));
        assert!(matches!(
            parse_ax_json("42", 10, 1000),
            Err(CuError::Protocol(_))
        ));
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn read_a11y_returns_backend_error_off_macos() {
        let err = read_a11y().await.expect_err("a11y should fail off macOS");
        assert!(matches!(err, CuError::Backend(msg) if msg == "axp-cu-macos requires macOS"));
    }
}
