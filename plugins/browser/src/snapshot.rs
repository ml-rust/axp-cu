//! Accessibility tree pruning, password redaction, and DOM snapshot capture
//! over Chrome DevTools Protocol (CDP).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::time::Duration;

use axp_cu_core::{CuError, CuResult};
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use crate::cdp::CdpSession;

const INTERACTIVE_ROLES: [&str; 15] = [
    "button",
    "link",
    "textbox",
    "searchbox",
    "combobox",
    "checkbox",
    "radio",
    "switch",
    "tab",
    "menuitem",
    "slider",
    "spinbutton",
    "option",
    "heading",
    "img",
];

const MAX_BOX_MODEL_ENRICHMENTS: usize = 32;

struct ByteCounter(usize);

impl Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Prunes a CDP `Accessibility.getFullAXTree` response into a compact list of
/// interactive accessibility nodes with sequential `#N` ref IDs.
///
/// Enforces password redaction (`"[REDACTED]"`), suppresses nested children of
/// password fields, and respects `max_nodes` and `max_bytes` caps. Returns
/// `(nodes, truncated)`.
pub fn prune_ax_tree(
    ax_response: &Value,
    max_nodes: usize,
    max_bytes: usize,
) -> (Vec<Value>, bool) {
    let Some(nodes) = ax_response.get("nodes").and_then(Value::as_array) else {
        return (Vec::new(), false);
    };

    let mut children_by_id: HashMap<&str, Vec<&str>> = HashMap::with_capacity(nodes.len());
    let mut password_roots: Vec<&str> = Vec::new();

    for node in nodes {
        let node_id = node.get("nodeId").and_then(Value::as_str);
        if let Some(id) = node_id {
            if let Some(child_ids) = node.get("childIds").and_then(Value::as_array) {
                let entry = children_by_id.entry(id).or_default();
                entry.extend(child_ids.iter().filter_map(Value::as_str));
            }
            if let Some(parent_id) = node.get("parentId").and_then(Value::as_str)
                && parent_id != id
            {
                children_by_id.entry(parent_id).or_default().push(id);
            }

            let role_lower = extract_role(node).to_ascii_lowercase();
            if is_password_node(node, &role_lower) {
                password_roots.push(id);
            }
        }
    }

    // Collect all descendants of password nodes so nested StaticText / value
    // nodes can never leak secret characters.
    let mut suppressed_descendants: HashSet<&str> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    for root in password_roots {
        if let Some(children) = children_by_id.get(root) {
            for &child in children {
                if suppressed_descendants.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }
    while let Some(curr) = queue.pop_front() {
        if let Some(children) = children_by_id.get(curr) {
            for &child in children {
                if suppressed_descendants.insert(child) {
                    queue.push_back(child);
                }
            }
        }
    }

    let mut out = Vec::new();
    let mut used_bytes: usize = 2; // "[]"
    let mut truncated = false;

    for node in nodes {
        if let Some(id) = node.get("nodeId").and_then(Value::as_str)
            && suppressed_descendants.contains(id)
        {
            continue;
        }

        if node.get("ignored").and_then(Value::as_bool) == Some(true) {
            continue;
        }

        let role = extract_role(node);
        let role_lower = role.to_ascii_lowercase();
        let is_password = is_password_node(node, &role_lower);

        if !is_password && !is_interactive_role(&role_lower) {
            continue;
        }

        if out.len() >= max_nodes {
            truncated = true;
            break;
        }

        let name = extract_ax_string(node, "name").unwrap_or("");
        let value = if is_password {
            Some("[REDACTED]")
        } else {
            extract_ax_string(node, "value")
        };

        let mut entry = Map::new();
        entry.insert(
            "ref_id".into(),
            Value::String(format!("#{}", out.len() + 1)),
        );
        if let Some(backend_id) = node.get("backendDOMNodeId").and_then(Value::as_i64) {
            entry.insert("backend_node_id".into(), json!(backend_id));
        }
        entry.insert("role".into(), Value::String(role.to_string()));
        entry.insert("name".into(), Value::String(name.to_string()));
        if let Some(val) = value {
            entry.insert("value".into(), Value::String(val.to_string()));
        }

        let entry_val = Value::Object(entry);
        let mut counter = ByteCounter(0);
        let entry_bytes = if serde_json::to_writer(&mut counter, &entry_val).is_ok() {
            counter.0
        } else {
            0
        };
        let added = if out.is_empty() {
            entry_bytes
        } else {
            entry_bytes.saturating_add(1)
        };

        if used_bytes.saturating_add(added) > max_bytes {
            truncated = true;
            break;
        }

        used_bytes = used_bytes.saturating_add(added);
        out.push(entry_val);
    }

    (out, truncated)
}

/// Captures a pruned accessibility DOM snapshot from an active [`CdpSession`],
/// enriching up to 32 nodes with best-effort bounding boxes via `DOM.getBoxModel`.
pub async fn capture_dom_snapshot(
    session: &mut CdpSession,
    max_nodes: usize,
    max_bytes: usize,
    timeout: Duration,
) -> CuResult<Value> {
    let deadline = Instant::now() + timeout;

    let rem = deadline.saturating_duration_since(Instant::now());
    if !rem.is_zero() {
        let _ = session.call("Accessibility.enable", json!({}), rem).await;
    }
    let rem = deadline.saturating_duration_since(Instant::now());
    if !rem.is_zero() {
        let _ = session.call("DOM.enable", json!({}), rem).await;
    }

    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(CuError::Transport(format!(
            "timed out capturing DOM snapshot after {}ms",
            timeout.as_millis()
        )));
    }

    let ax_response = session
        .call("Accessibility.getFullAXTree", json!({}), rem)
        .await?;

    let (mut nodes, truncated) = prune_ax_tree(&ax_response, max_nodes, max_bytes);

    let mut enriched = 0usize;
    for node in &mut nodes {
        if enriched >= MAX_BOX_MODEL_ENRICHMENTS {
            break;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let Some(backend_node_id) = node.get("backend_node_id").and_then(Value::as_i64) else {
            continue;
        };
        enriched += 1;

        let Ok(box_resp) = session
            .call(
                "DOM.getBoxModel",
                json!({ "backendNodeId": backend_node_id }),
                rem,
            )
            .await
        else {
            continue;
        };

        if let Some(bbox) = extract_bbox(&box_resp)
            && let Some(obj) = node.as_object_mut()
        {
            obj.insert("bbox".into(), bbox);
        }
    }

    let count = nodes.len();
    Ok(json!({
        "nodes": nodes,
        "count": count,
        "truncated": truncated,
    }))
}

fn extract_role(node: &Value) -> &str {
    extract_ax_string(node, "role").unwrap_or("")
}

fn extract_ax_string<'a>(node: &'a Value, field: &str) -> Option<&'a str> {
    node.get(field)
        .and_then(|v| v.get("value"))
        .and_then(Value::as_str)
}

fn is_interactive_role(role_lower: &str) -> bool {
    INTERACTIVE_ROLES.contains(&role_lower)
}

fn is_password_node(node: &Value, role_lower: &str) -> bool {
    if matches!(
        role_lower,
        "password"
            | "passwordtext"
            | "password-text"
            | "password_text"
            | "passwordfield"
            | "passwordbox"
    ) {
        return true;
    }

    if let Some(props) = node.get("properties").and_then(Value::as_array) {
        for prop in props {
            let Some(name) = prop.get("name").and_then(Value::as_str) else {
                continue;
            };
            let val = prop.get("value").and_then(|v| v.get("value"));
            if (name.eq_ignore_ascii_case("inputType") || name.eq_ignore_ascii_case("type"))
                && val
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("password"))
            {
                return true;
            }
            if name.eq_ignore_ascii_case("protected") && val.and_then(Value::as_bool) == Some(true)
            {
                return true;
            }
        }
    }

    if let Some(attrs) = node.get("attributes").and_then(Value::as_object)
        && attrs.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("type")
                && v.as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("password"))
        })
    {
        return true;
    }

    false
}

fn extract_bbox(box_resp: &Value) -> Option<Value> {
    let quad = box_resp
        .get("model")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)?;

    let x0 = quad.first()?.as_f64()?;
    let y0 = quad.get(1)?.as_f64()?;
    let x1 = quad.get(2)?.as_f64()?;
    let y2 = quad.get(5)?.as_f64()?;

    Some(json!({
        "x": x0,
        "y": y0,
        "width": (x1 - x0).max(0.0),
        "height": (y2 - y0).max(0.0),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_ax_tree_redacts_passwords_and_numbers_refs() {
        let ax = json!({
            "nodes": [
                {
                    "nodeId": "1",
                    "ignored": true,
                    "role": { "value": "button" },
                    "name": { "value": "Hidden" }
                },
                {
                    "nodeId": "2",
                    "ignored": false,
                    "backendDOMNodeId": 101,
                    "role": { "value": "button" },
                    "name": { "value": "Submit" }
                },
                {
                    "nodeId": "3",
                    "ignored": false,
                    "backendDOMNodeId": 102,
                    "role": { "value": "textbox" },
                    "name": { "value": "Password" },
                    "value": { "value": "super-secret-123" },
                    "properties": [
                        { "name": "inputType", "value": { "value": "password" } }
                    ],
                    "childIds": ["4"]
                },
                {
                    "nodeId": "4",
                    "ignored": false,
                    "role": { "value": "textbox" },
                    "name": { "value": "super-secret-123" },
                    "value": { "value": "super-secret-123" }
                },
                {
                    "nodeId": "5",
                    "ignored": false,
                    "backendDOMNodeId": 103,
                    "role": { "value": "link" },
                    "name": { "value": "Forgot password?" }
                }
            ]
        });

        let (nodes, truncated) = prune_ax_tree(&ax, 50, 16_384);
        assert!(!truncated);
        assert_eq!(nodes.len(), 3);

        assert_eq!(nodes[0]["ref_id"], "#1");
        assert_eq!(nodes[0]["role"], "button");
        assert_eq!(nodes[0]["backend_node_id"], 101);

        assert_eq!(nodes[1]["ref_id"], "#2");
        assert_eq!(nodes[1]["value"], "[REDACTED]");
        let serialized = serde_json::to_string(&nodes).expect("serialize");
        assert!(!serialized.contains("super-secret-123"));

        assert_eq!(nodes[2]["ref_id"], "#3");
        assert_eq!(nodes[2]["role"], "link");
    }

    #[test]
    fn prune_ax_tree_enforces_max_nodes_and_max_bytes() {
        let ax = json!({
            "nodes": [
                { "nodeId": "1", "role": { "value": "button" }, "name": { "value": "One" } },
                { "nodeId": "2", "role": { "value": "button" }, "name": { "value": "Two" } },
                { "nodeId": "3", "role": { "value": "button" }, "name": { "value": "Three" } }
            ]
        });

        let (nodes, truncated) = prune_ax_tree(&ax, 2, 16_384);
        assert!(truncated);
        assert_eq!(nodes.len(), 2);

        let (nodes_small, truncated_bytes) = prune_ax_tree(&ax, 10, 70);
        assert!(truncated_bytes);
        assert!(nodes_small.len() < 3);
    }

    #[test]
    fn prune_ax_tree_redacts_password_variants_and_parent_id_children() {
        let ax = json!({
            "nodes": [
                {
                    "nodeId": "10",
                    "role": { "value": "Password" },
                    "name": { "value": "PIN" },
                    "value": { "value": "pin-secret-1" }
                },
                {
                    "nodeId": "11",
                    "parentId": "10",
                    "role": { "value": "textbox" },
                    "name": { "value": "pin-secret-1" },
                    "value": { "value": "pin-secret-1" }
                },
                {
                    "nodeId": "20",
                    "role": { "value": "textbox" },
                    "name": { "value": "Token" },
                    "value": { "value": "tok-secret-2" },
                    "properties": [
                        { "name": "Protected", "value": { "value": true } }
                    ]
                },
                {
                    "nodeId": "30",
                    "role": { "value": "textbox" },
                    "name": { "value": "Passphrase" },
                    "value": { "value": "attr-secret-3" },
                    "attributes": { "TYPE": "Password" }
                }
            ]
        });

        let (nodes, truncated) = prune_ax_tree(&ax, 50, 16_384);
        assert!(!truncated);
        assert_eq!(nodes.len(), 3);
        for node in &nodes {
            assert_eq!(node["value"], "[REDACTED]");
        }
        let serialized = serde_json::to_string(&nodes).expect("serialize");
        assert!(!serialized.contains("pin-secret-1"));
        assert!(!serialized.contains("tok-secret-2"));
        assert!(!serialized.contains("attr-secret-3"));
    }
}
