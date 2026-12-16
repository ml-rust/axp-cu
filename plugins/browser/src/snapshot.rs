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

/// Compact JavaScript DOM walker that recursively traverses normal child
/// elements and open `el.shadowRoot` subtrees to extract interactive Shadow DOM
/// elements (e.g. `chrome://settings` toggles, buttons, inputs, dialogs) with
/// `getBoundingClientRect()` coordinates and accessible labels/text.
pub const SHADOW_DOM_SNAPSHOT_JS: &str = r#"((maxN)=>{const R=new Set(["button","link","textbox","searchbox","combobox","checkbox","radio","switch","tab","menuitem","slider","spinbutton","option","dialog","alertdialog","heading"]);const T=new Set(["A","BUTTON","INPUT","SELECT","TEXTAREA","SUMMARY","DIALOG","OPTION","CR-TOGGLE","CR-BUTTON","CR-ICON-BUTTON","CR-INPUT","CR-CHECKBOX","CR-RADIO-BUTTON","CR-SLIDER","CR-DIALOG","SETTINGS-TOGGLE-BUTTON"]);const seen=new Set(),out=[];const txt=e=>{if(!e)return"";const a=e.getAttribute("aria-label")||e.getAttribute("label")||e.getAttribute("title")||e.getAttribute("placeholder")||e.getAttribute("alt");if(a&&a.trim())return a.trim().slice(0,120);const lb=e.getAttribute("aria-labelledby");if(lb){const root=e.getRootNode();const s=lb.split(/\s+/).map(id=>(root.getElementById?root.getElementById(id):document.getElementById(id))?.textContent?.trim()||"").filter(Boolean).join(" ");if(s)return s.slice(0,120);}return(e.innerText||e.textContent||"").replace(/\s+/g," ").trim().slice(0,120);};const roleOf=(e,tag)=>{const r=(e.getAttribute("role")||"").toLowerCase();if(r)return r;if(tag==="A")return"link";if(tag==="BUTTON"||tag==="CR-BUTTON"||tag==="CR-ICON-BUTTON"||tag==="SUMMARY")return"button";if(tag==="CR-TOGGLE"||tag==="SETTINGS-TOGGLE-BUTTON")return"switch";if(tag==="CR-CHECKBOX")return"checkbox";if(tag==="CR-RADIO-BUTTON")return"radio";if(tag==="CR-SLIDER")return"slider";if(tag==="CR-DIALOG"||tag==="DIALOG")return"dialog";if(tag==="SELECT")return"combobox";if(tag==="OPTION")return"option";if(tag==="TEXTAREA"||tag==="CR-INPUT")return"textbox";if(tag==="INPUT"){const tp=(e.type||"text").toLowerCase();if(tp==="checkbox")return"checkbox";if(tp==="radio")return"radio";if(tp==="range")return"slider";if(tp==="submit"||tp==="button"||tp==="reset")return"button";if(tp==="search")return"searchbox";return"textbox";}return"";};const walk=(node,inShadow)=>{if(!node||out.length>=maxN)return;if(node.nodeType===1){if(seen.has(node))return;seen.add(node);const tag=node.tagName;const role=roleOf(node,tag);const inter=inShadow&&(T.has(tag)||R.has(role)||(tag==="A"&&node.hasAttribute("href"))||node.isContentEditable||(node.tabIndex>=0&&role!==""));if(inter){const st=getComputedStyle(node);if(st.display!=="none"&&st.visibility!=="hidden"){const r=node.getBoundingClientRect();if(r.width>0&&r.height>0){const item={tag:tag.toLowerCase(),role:role||tag.toLowerCase(),name:txt(node),bbox:{x:Math.round(r.x*100)/100,y:Math.round(r.y*100)/100,width:Math.round(r.width*100)/100,height:Math.round(r.height*100)/100}};const tp=(node.type||(node.getAttribute&&node.getAttribute("type"))||"").toLowerCase();if(tp==="password")item.value="[REDACTED]";else if(node.checked!==undefined&&(role==="checkbox"||role==="radio"||role==="switch"))item.value=String(Boolean(node.checked));else if(node.hasAttribute("aria-checked"))item.value=node.getAttribute("aria-checked");else if(typeof node.value==="string"&&node.value.length>0)item.value=node.value.slice(0,120);out.push(item);}}}if(node.shadowRoot)walk(node.shadowRoot,true);}const kids=node.children;if(kids)for(let i=0;i<kids.length;i++)walk(kids[i],inShadow);};walk(document.documentElement,false);return out;})"#;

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

    let (mut nodes, mut truncated) = prune_ax_tree(&ax_response, max_nodes, max_bytes);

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

    let rem = deadline.saturating_duration_since(Instant::now());
    if !truncated && nodes.len() < max_nodes && !rem.is_zero() {
        let remaining_nodes = max_nodes.saturating_sub(nodes.len());
        let expr = format!("{SHADOW_DOM_SNAPSHOT_JS}({remaining_nodes})");
        if let Ok(eval_resp) = session
            .call(
                "Runtime.evaluate",
                json!({ "expression": expr, "returnByValue": true }),
                rem,
            )
            .await
            && let Some(shadow_nodes) = eval_resp
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_array)
        {
            append_shadow_nodes(
                &mut nodes,
                shadow_nodes,
                max_nodes,
                max_bytes,
                &mut truncated,
            );
        }
    }

    let count = nodes.len();
    Ok(json!({
        "nodes": nodes,
        "count": count,
        "truncated": truncated,
    }))
}

fn append_shadow_nodes(
    nodes: &mut Vec<Value>,
    shadow_nodes: &[Value],
    max_nodes: usize,
    max_bytes: usize,
    truncated: &mut bool,
) {
    let mut counter = ByteCounter(0);
    let mut used_bytes = if serde_json::to_writer(&mut counter, nodes).is_ok() {
        counter.0
    } else {
        2
    };

    for snode in shadow_nodes {
        if nodes.len() >= max_nodes {
            *truncated = true;
            break;
        }
        let Some(obj) = snode.as_object() else {
            continue;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("generic");
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        let bbox = obj.get("bbox");

        if is_duplicate_node(nodes, role, name, bbox) {
            continue;
        }

        let mut entry = Map::new();
        entry.insert(
            "ref_id".into(),
            Value::String(format!("#{}", nodes.len() + 1)),
        );
        entry.insert("role".into(), Value::String(role.to_string()));
        entry.insert("name".into(), Value::String(name.to_string()));
        if let Some(tag) = obj.get("tag").and_then(Value::as_str) {
            entry.insert("tag".into(), Value::String(tag.to_string()));
        }
        if let Some(val) = obj.get("value").and_then(Value::as_str) {
            entry.insert("value".into(), Value::String(val.to_string()));
        }
        if let Some(b) = bbox {
            entry.insert("bbox".into(), b.clone());
        }
        entry.insert("shadow".into(), Value::Bool(true));

        let entry_val = Value::Object(entry);
        let mut entry_counter = ByteCounter(0);
        let entry_bytes = if serde_json::to_writer(&mut entry_counter, &entry_val).is_ok() {
            entry_counter.0
        } else {
            0
        };
        let added = if nodes.is_empty() {
            entry_bytes
        } else {
            entry_bytes.saturating_add(1)
        };

        if used_bytes.saturating_add(added) > max_bytes {
            *truncated = true;
            break;
        }

        used_bytes = used_bytes.saturating_add(added);
        nodes.push(entry_val);
    }
}

fn is_duplicate_node(nodes: &[Value], role: &str, name: &str, bbox: Option<&Value>) -> bool {
    let Some(b) = bbox else {
        return false;
    };
    let (Some(x), Some(y)) = (
        b.get("x").and_then(Value::as_f64),
        b.get("y").and_then(Value::as_f64),
    ) else {
        return false;
    };
    nodes.iter().any(|existing| {
        existing.get("role").and_then(Value::as_str) == Some(role)
            && existing.get("name").and_then(Value::as_str) == Some(name)
            && existing.get("bbox").is_some_and(|eb| {
                eb.get("x")
                    .and_then(Value::as_f64)
                    .is_some_and(|ex| (ex - x).abs() <= 2.0)
                    && eb
                        .get("y")
                        .and_then(Value::as_f64)
                        .is_some_and(|ey| (ey - y).abs() <= 2.0)
            })
    })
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

    #[test]
    fn shadow_dom_snapshot_js_traverses_shadow_root_and_stays_compact() {
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("shadowRoot"));
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("getBoundingClientRect"));
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("aria-label"));
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("CR-TOGGLE"));
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("[REDACTED]"));
        assert!(
            SHADOW_DOM_SNAPSHOT_JS.len() < 4096,
            "snapshot JS should stay compact, got {} bytes",
            SHADOW_DOM_SNAPSHOT_JS.len()
        );
    }

    #[test]
    fn append_shadow_nodes_merges_dedups_and_respects_caps() {
        let mut nodes = vec![json!({
            "ref_id": "#1",
            "role": "button",
            "name": "Existing",
            "bbox": { "x": 10.0, "y": 20.0, "width": 80.0, "height": 30.0 }
        })];
        let shadow_nodes = vec![
            json!({
                "tag": "cr-button",
                "role": "button",
                "name": "Existing",
                "bbox": { "x": 10.5, "y": 20.0, "width": 80.0, "height": 30.0 }
            }),
            json!({
                "tag": "cr-toggle",
                "role": "switch",
                "name": "Dark mode",
                "value": "true",
                "bbox": { "x": 40.0, "y": 90.0, "width": 34.0, "height": 18.0 }
            }),
        ];
        let mut truncated = false;
        append_shadow_nodes(&mut nodes, &shadow_nodes, 10, 16_384, &mut truncated);
        assert!(!truncated);
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[1]["ref_id"], "#2");
        assert_eq!(nodes[1]["role"], "switch");
        assert_eq!(nodes[1]["name"], "Dark mode");
        assert_eq!(nodes[1]["shadow"], true);
    }

    #[test]
    fn shadow_dom_js_redacts_password_attribute() {
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("node.getAttribute(\"type\")"));
        assert!(SHADOW_DOM_SNAPSHOT_JS.contains("[REDACTED]"));
    }
}
