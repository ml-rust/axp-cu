use std::collections::VecDeque;

use axp_cu_core::{A11yNode, A11ySnapshot, CuError, CuResult};
use serde_json::{Map, Value};

#[cfg(not(target_os = "windows"))]
use crate::shell::WINDOWS_ONLY_ERROR;

/// Default maximum number of nodes returned in a snapshot.
pub const DEFAULT_MAX_A11Y_NODES: usize = 120;
/// Default approximate byte budget for a pruned accessibility snapshot.
pub const DEFAULT_MAX_A11Y_BYTES: usize = 3_800;

#[cfg(target_os = "windows")]
const A11Y_TIMEOUT_SECS: u64 = 15;

/// Builds the PowerShell `UIAutomationClient` JSON probe script.
#[must_use]
pub fn build_a11y_ps() -> &'static str {
    concat!(
        "Add-Type -AssemblyName UIAutomationClient\n",
        "Add-Type -AssemblyName UIAutomationTypes\n",
        "$walker = [System.Windows.Automation.TreeWalker]::ControlViewWalker\n",
        "$root = [System.Windows.Automation.AutomationElement]::RootElement\n",
        "$queue = New-Object System.Collections.Generic.Queue[System.Windows.Automation.AutomationElement]\n",
        "$child = $walker.GetFirstChild($root)\n",
        "while ($null -ne $child) {\n",
        "    $queue.Enqueue($child)\n",
        "    $child = $walker.GetNextSibling($child)\n",
        "}\n",
        "$nodes = New-Object System.Collections.Generic.List[object]\n",
        "$visited = 0\n",
        "while ($queue.Count -gt 0 -and $nodes.Count -lt 400 -and $visited -lt 1500) {\n",
        "    $el = $queue.Dequeue()\n",
        "    $visited++\n",
        "    try {\n",
        "        $cur = $el.Current\n",
        "        if ($cur.IsPassword) { continue }\n",
        "        $rect = $cur.BoundingRectangle\n",
        "        if (-not [double]::IsNaN($rect.X) -and -not [double]::IsNaN($rect.Y) -and -not [double]::IsInfinity($rect.Width) -and -not [double]::IsInfinity($rect.Height)) {\n",
        "            $w = [int][Math]::Round($rect.Width)\n",
        "            $h = [int][Math]::Round($rect.Height)\n",
        "            $name = if ($null -ne $cur.Name) { [string]$cur.Name } else { '' }\n",
        "            $text = ''\n",
        "            $vp = $null\n",
        "            if ($el.TryGetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern, [ref]$vp)) {\n",
        "                if ($null -ne $vp.Current.Value) { $text = [string]$vp.Current.Value }\n",
        "            }\n",
        "            if ($w -gt 0 -and $h -gt 0 -and ($name.Length -gt 0 -or $text.Length -gt 0)) {\n",
        "                $nodes.Add([PSCustomObject]@{\n",
        "                    role = $cur.ControlType.ProgrammaticName\n",
        "                    name = $name\n",
        "                    text = $text\n",
        "                    x = [int][Math]::Round($rect.X)\n",
        "                    y = [int][Math]::Round($rect.Y)\n",
        "                    w = $w\n",
        "                    h = $h\n",
        "                })\n",
        "            }\n",
        "        }\n",
        "        $next = $walker.GetFirstChild($el)\n",
        "        while ($null -ne $next) {\n",
        "            $queue.Enqueue($next)\n",
        "            $next = $walker.GetNextSibling($next)\n",
        "        }\n",
        "    } catch {}\n",
        "}\n",
        "ConvertTo-Json -InputObject @($nodes) -Compress -Depth 3\n",
    )
}

fn get_str<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    for key in keys {
        if let Some(Value::String(s)) = obj.get(*key) {
            return Some(s.as_str());
        }
    }
    None
}

fn get_i32(obj: &Map<String, Value>, keys: &[&str]) -> Option<i32> {
    for key in keys {
        if let Some(val) = obj.get(*key) {
            if let Some(n) = val.as_i64() {
                return i32::try_from(n).ok();
            }
            if let Some(f) = val.as_f64()
                && f.is_finite()
            {
                let rounded = f.round();
                if rounded >= f64::from(i32::MIN) && rounded <= f64::from(i32::MAX) {
                    return Some(rounded as i32);
                }
            }
        }
    }
    None
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> &'a str {
    match s.get(..prefix.len()) {
        Some(head) if head.eq_ignore_ascii_case(prefix) => s.get(prefix.len()..).unwrap_or(s),
        _ => s,
    }
}

fn normalize_role(raw: &str) -> String {
    let lower = strip_ascii_prefix_ci(raw.trim(), "controltype.").to_ascii_lowercase();
    if lower == "text" {
        "static-text".to_string()
    } else {
        lower
    }
}

fn is_password_flag(obj: &Map<String, Value>) -> bool {
    ["is_password", "IsPassword", "isPassword"]
        .iter()
        .any(|key| obj.get(*key).and_then(Value::as_bool) == Some(true))
}

fn is_secure_uia_role(raw: &str) -> bool {
    let stripped = strip_ascii_prefix_ci(raw.trim(), "controltype.");
    let mut parts = stripped.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    match (parts.next(), parts.next()) {
        (None, None) => {
            let normalized = strip_ascii_prefix_ci(first, "ax");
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

fn has_secure_uia_role(obj: &Map<String, Value>) -> bool {
    ["role", "control_type", "ControlType"]
        .iter()
        .filter_map(|key| obj.get(*key).and_then(Value::as_str))
        .any(is_secure_uia_role)
}

fn extract_bounds(obj: &Map<String, Value>) -> Option<(i32, i32, i32, i32)> {
    let source = obj
        .get("rect")
        .or_else(|| obj.get("bounds"))
        .or_else(|| obj.get("BoundingRectangle"))
        .and_then(Value::as_object)
        .unwrap_or(obj);

    let x = get_i32(source, &["x", "X"])?;
    let y = get_i32(source, &["y", "Y"])?;
    let w = get_i32(source, &["w", "width", "Width"])?;
    let h = get_i32(source, &["h", "height", "Height"])?;
    Some((x, y, w, h))
}

/// Parses and prunes UI Automation JSON into an [`A11ySnapshot`] within `max_nodes` and `max_bytes`.
pub fn parse_uia_json(raw: &str, max_nodes: usize, max_bytes: usize) -> CuResult<A11ySnapshot> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Ok(A11ySnapshot {
            nodes: Vec::new(),
            truncated: false,
        });
    }

    let root: Value = serde_json::from_str(trimmed)
        .map_err(|e| CuError::Protocol(format!("invalid UIA JSON payload: {e}")))?;

    let mut queue: VecDeque<&Value> = VecDeque::new();
    match &root {
        Value::Array(items) => {
            for item in items {
                queue.push_back(item);
            }
        }
        Value::Object(obj) => {
            if let Some(Value::Array(items)) = obj
                .get("nodes")
                .or_else(|| obj.get("elements"))
                .or_else(|| obj.get("value"))
            {
                for item in items {
                    queue.push_back(item);
                }
            } else {
                queue.push_back(&root);
            }
        }
        Value::Null => {
            return Ok(A11ySnapshot {
                nodes: Vec::new(),
                truncated: false,
            });
        }
        _ => {
            return Err(CuError::Protocol(
                "UIA JSON root must be an array or object".to_string(),
            ));
        }
    }

    let mut nodes = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    while let Some(item) = queue.pop_front() {
        let Some(obj) = item.as_object() else {
            continue;
        };

        if is_password_flag(obj) || has_secure_uia_role(obj) {
            continue;
        }

        if let Some(Value::Array(children)) = obj.get("children").or_else(|| obj.get("Children")) {
            for child in children {
                queue.push_back(child);
            }
        }

        let role_raw = get_str(obj, &["role", "control_type", "ControlType"]).unwrap_or("");
        let role = normalize_role(role_raw);
        if role.is_empty() {
            continue;
        }

        let name = get_str(obj, &["name", "Name"]).unwrap_or("").trim();
        let text = get_str(obj, &["text", "Text", "value", "Value"])
            .unwrap_or("")
            .trim();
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
        let editable = crate::uia_native::is_editable_uia_node(&role, None);
        nodes.push(A11yNode {
            role,
            name: clipped_name,
            text: clipped_text,
            x,
            y,
            w,
            h,
            editable,
            focused: false,
        });
    }

    Ok(A11ySnapshot { nodes, truncated })
}

/// Captures and prunes the Windows UI Automation tree.
pub async fn read_a11y() -> CuResult<A11ySnapshot> {
    #[cfg(target_os = "windows")]
    {
        let res = crate::shell::run_powershell(build_a11y_ps(), A11Y_TIMEOUT_SECS).await?;
        if res.returncode != 0 {
            return Err(CuError::Backend(format!(
                "UIA read failed (exit {}): {}",
                res.returncode,
                res.error.trim()
            )));
        }
        parse_uia_json(&res.output, DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES)
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_script_references_ui_automation_client() {
        let script = build_a11y_ps();
        assert!(script.contains("UIAutomationClient"));
        assert!(script.contains("ConvertTo-Json"));
        assert!(script.contains("BoundingRectangle"));
    }

    #[test]
    fn probe_script_skips_password_elements_before_reading_or_descending() {
        let script = build_a11y_ps();
        let cur_pos = script.find("$cur = $el.Current").expect("reads Current");
        let pw_pos = script
            .find("if ($cur.IsPassword) { continue }")
            .expect("guards IsPassword");
        let name_pos = script.find("$cur.Name").expect("reads Name");
        let value_pos = script.find("ValuePattern").expect("reads ValuePattern");
        let child_pos = script
            .find("$walker.GetFirstChild($el)")
            .expect("walks children");

        assert!(cur_pos < pw_pos);
        assert!(pw_pos < name_pos);
        assert!(pw_pos < value_pos);
        assert!(pw_pos < child_pos);
    }

    #[test]
    fn parse_uia_json_drops_password_nodes_and_their_children() {
        let json = r#"[
            {
                "role": "ControlType.Edit",
                "name": "Username",
                "text": "alice",
                "IsPassword": false,
                "x": 10,
                "y": 10,
                "w": 200,
                "h": 28
            },
            {
                "role": "ControlType.Edit",
                "name": "Password",
                "text": "secret-pw",
                "IsPassword": true,
                "x": 10,
                "y": 50,
                "w": 200,
                "h": 28,
                "children": [
                    {
                        "role": "ControlType.Text",
                        "name": "nested-pw-child",
                        "text": "secret-child-1",
                        "x": 12,
                        "y": 52,
                        "w": 100,
                        "h": 20
                    }
                ]
            },
            {
                "role": "ControlType.Edit",
                "name": "PIN",
                "text": "1234",
                "is_password": true,
                "x": 10,
                "y": 90,
                "w": 200,
                "h": 28,
                "children": [
                    {
                        "role": "ControlType.Button",
                        "name": "nested-pin-child",
                        "x": 12,
                        "y": 92,
                        "w": 40,
                        "h": 20
                    }
                ]
            },
            {
                "role": "password-text",
                "name": "SecretRole",
                "text": "secret-role-val",
                "x": 10,
                "y": 130,
                "w": 200,
                "h": 28,
                "children": [
                    {
                        "role": "ControlType.Text",
                        "name": "nested-role-child",
                        "x": 12,
                        "y": 132,
                        "w": 100,
                        "h": 20
                    }
                ]
            },
            {
                "role": "ControlType.Edit",
                "name": "CamelSecret",
                "text": "camel-pw",
                "isPassword": true,
                "x": 10,
                "y": 150,
                "w": 200,
                "h": 28,
                "Children": [
                    {
                        "role": "ControlType.Text",
                        "name": "nested-camel-child",
                        "x": 12,
                        "y": 152,
                        "w": 100,
                        "h": 20
                    }
                ]
            },
            {
                "role": "",
                "ControlType": "CONTROLTYPE.Password  Text",
                "name": "AliasSecret",
                "text": "alias-pw",
                "x": 10,
                "y": 165,
                "w": 200,
                "h": 28
            },
            {
                "role": "ControlType.Button",
                "name": "Sign In",
                "text": "",
                "x": 10,
                "y": 180,
                "w": 80,
                "h": 30
            }
        ]"#;

        let snap = parse_uia_json(json, 50, 4096).expect("valid UIA JSON");
        assert!(!snap.truncated);
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["Username", "Sign In"]);
    }

    #[test]
    fn parses_and_prunes_uia_json_array() {
        let json = r#"[
            {"role": "ControlType.Pane", "name": "", "text": "", "x": 0, "y": 0, "w": 1920, "h": 1080},
            {"role": "ControlType.Button", "name": "Save", "text": "Save", "x": 100, "y": 200, "w": 80, "h": 30},
            {"role": "ControlType.Edit", "name": "Address", "text": "https://example.com", "x": 10, "y": 50, "w": 400, "h": 28},
            {"role": "ControlType.Button", "name": "Zero", "text": "", "x": 0, "y": 0, "w": 0, "h": 20}
        ]"#;

        let snap = parse_uia_json(json, 10, 4096).expect("valid UIA JSON");
        assert!(!snap.truncated);
        assert_eq!(snap.nodes.len(), 2);
        assert_eq!(snap.nodes[0].role, "button");
        assert_eq!(snap.nodes[0].name, "Save");
        assert_eq!(snap.nodes[0].text, "");
        assert_eq!(snap.nodes[1].role, "edit");
        assert_eq!(snap.nodes[1].text, "https://example.com");
    }

    #[test]
    fn respects_max_nodes_and_max_bytes() {
        let json = r#"[
            {"role": "ControlType.Button", "name": "One", "text": "", "x": 1, "y": 2, "w": 50, "h": 20},
            {"role": "ControlType.Button", "name": "Two", "text": "", "x": 1, "y": 30, "w": 50, "h": 20},
            {"role": "ControlType.Button", "name": "Three", "text": "", "x": 1, "y": 60, "w": 50, "h": 20}
        ]"#;

        let capped_nodes = parse_uia_json(json, 2, 4096).expect("valid JSON");
        assert!(capped_nodes.truncated);
        assert_eq!(capped_nodes.nodes.len(), 2);

        let capped_bytes = parse_uia_json(json, 100, 70).expect("valid JSON");
        assert!(capped_bytes.truncated);
        assert_eq!(capped_bytes.nodes.len(), 1);
    }

    #[test]
    fn handles_single_object_empty_and_invalid_json() {
        let empty = parse_uia_json("  \n", 10, 1024).expect("empty is ok");
        assert!(empty.nodes.is_empty());
        assert!(!empty.truncated);

        let single =
            r#"{"role": "Button", "name": "OK", "x": 10.4, "y": 20.6, "width": 60, "height": 24}"#;
        let snap = parse_uia_json(single, 10, 1024).expect("single object ok");
        assert_eq!(snap.nodes.len(), 1);
        assert_eq!(snap.nodes[0].x, 10);
        assert_eq!(snap.nodes[0].y, 21);

        assert!(matches!(
            parse_uia_json("{bad json", 10, 1024),
            Err(CuError::Protocol(_))
        ));
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn non_windows_read_a11y_returns_backend_error() {
        let err = read_a11y().await.unwrap_err();
        assert!(matches!(err, CuError::Backend(msg) if msg == WINDOWS_ONLY_ERROR));
    }
}
