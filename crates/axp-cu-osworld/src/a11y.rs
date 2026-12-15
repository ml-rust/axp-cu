use axp_cu_core::{A11yNode, A11ySnapshot};

const MAX_A11Y_NODES: usize = 120;

fn parse_pair(raw: &str) -> Option<(i32, i32)> {
    let trimmed = raw.trim().trim_start_matches('(').trim_end_matches(')');
    let (a, b) = trimmed.split_once(',')?;
    let x = a.trim().parse::<i32>().ok()?;
    let y = b.trim().parse::<i32>().ok()?;
    Some((x, y))
}

fn extract_attr<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let pattern = format!("{key}=\"");
    let mut offset = 0usize;
    while let Some(rel) = tag[offset..].find(&pattern) {
        let match_start = offset + rel;
        let preceded_by_ws =
            match_start == 0 || tag.as_bytes()[match_start - 1].is_ascii_whitespace();
        let val_start = match_start + pattern.len();
        if preceded_by_ws {
            let rest = &tag[val_start..];
            let end = rest.find('"')?;
            return Some(&rest[..end]);
        }
        offset = val_start;
    }
    None
}

fn slice_until_tag_end(chunk: &str) -> &str {
    let mut quote: Option<u8> = None;
    for (idx, b) in chunk.bytes().enumerate() {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return &chunk[..idx],
            None => {}
        }
    }
    chunk
}

fn is_interesting_role(role: &str) -> bool {
    matches!(
        role,
        "push-button"
            | "toggle-button"
            | "check-box"
            | "radio-button"
            | "menu-item"
            | "check-menu-item"
            | "radio-menu-item"
            | "text"
            | "entry"
            | "password-text"
            | "combo-box"
            | "link"
            | "page-tab"
            | "tab"
            | "list-item"
            | "tree-item"
            | "slider"
            | "spin-button"
            | "icon"
            | "label"
            | "heading"
            | "frame"
            | "dialog"
    )
}

/// Prunes an AT-SPI accessibility XML tree into interactive nodes within a byte budget.
#[must_use]
pub fn prune_a11y_xml(xml: &str, max_bytes: usize) -> A11ySnapshot {
    let mut nodes = Vec::new();
    let mut total_bytes = 0usize;
    let mut truncated = false;

    for chunk in xml.split('<') {
        let tag = slice_until_tag_end(chunk).trim();
        if tag.is_empty() || tag.starts_with('/') || tag.starts_with('?') || tag.starts_with('!') {
            continue;
        }

        let role = tag.split_whitespace().next().unwrap_or("");
        if !is_interesting_role(role) {
            continue;
        }

        let name = extract_attr(tag, "name").unwrap_or("").trim();
        let text = extract_attr(tag, "text").unwrap_or("").trim();
        if name.is_empty() && text.is_empty() {
            continue;
        }

        let Some(pos_raw) = extract_attr(tag, "screencoord") else {
            continue;
        };
        let Some(size_raw) = extract_attr(tag, "size") else {
            continue;
        };
        let Some((x, y)) = parse_pair(pos_raw) else {
            continue;
        };
        let Some((w, h)) = parse_pair(size_raw) else {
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
        if nodes.len() >= MAX_A11Y_NODES || total_bytes.saturating_add(approx_bytes) > max_bytes {
            truncated = true;
            break;
        }

        total_bytes += approx_bytes;
        nodes.push(A11yNode {
            role: role.to_string(),
            name: clipped_name,
            text: clipped_text,
            x,
            y,
            w,
            h,
        });
    }

    A11ySnapshot { nodes, truncated }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prunes_interactive_nodes_and_respects_budget() {
        let xml = r#"
<desktop>
  <panel name="ignored" screencoord="(0, 0)" size="(1920, 24)"/>
  <push-button name="Save" screencoord="(100, 200)" size="(80, 30)"/>
  <text name="Editor" text="hello" screencoord="(10, 50)" size="(400, 300)"/>
  <push-button name="Zero" screencoord="(0, 0)" size="(0, 10)"/>
</desktop>
"#;
        let full = prune_a11y_xml(xml, 4096);
        assert!(!full.truncated);
        assert_eq!(full.nodes.len(), 2);
        assert_eq!(full.nodes[0].role, "push-button");
        assert_eq!(full.nodes[0].name, "Save");
        assert_eq!(full.nodes[0].x, 100);
        assert_eq!(full.nodes[0].y, 200);
        assert_eq!(full.nodes[1].text, "hello");

        let tight = prune_a11y_xml(xml, 70);
        assert!(tight.truncated);
        assert_eq!(tight.nodes.len(), 1);
    }

    #[test]
    fn handles_empty_xml() {
        let snap = prune_a11y_xml("", 3800);
        assert!(snap.nodes.is_empty());
        assert!(!snap.truncated);
    }
}
