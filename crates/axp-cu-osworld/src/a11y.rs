use axp_cu_core::{A11yNode, A11ySnapshot, CuError, CuResult, Rect, WindowInfo};

const MAX_A11Y_NODES: usize = 120;
const DEFAULT_MAX_WINDOW_A11Y_BYTES: usize = 3800;

fn unescape_xml(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp..];
        if let Some(tail) = after.strip_prefix("&amp;") {
            out.push('&');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&lt;") {
            out.push('<');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&gt;") {
            out.push('>');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&quot;") {
            out.push('"');
            rest = tail;
        } else if let Some(tail) = after.strip_prefix("&apos;") {
            out.push('\'');
            rest = tail;
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

fn is_frame_or_dialog(role: &str, tag_body: &str) -> bool {
    role.eq_ignore_ascii_case("frame")
        || role.eq_ignore_ascii_case("dialog")
        || extract_attr(tag_body, "role").is_some_and(|r| {
            let trimmed = r.trim();
            trimmed.eq_ignore_ascii_case("frame") || trimmed.eq_ignore_ascii_case("dialog")
        })
}

fn intersection_area(a: Rect, b: Rect) -> i64 {
    let ax1 = i64::from(a.x);
    let ay1 = i64::from(a.y);
    let ax2 = ax1.saturating_add(i64::from(a.width));
    let ay2 = ay1.saturating_add(i64::from(a.height));

    let bx1 = i64::from(b.x);
    let by1 = i64::from(b.y);
    let bx2 = bx1.saturating_add(i64::from(b.width));
    let by2 = by1.saturating_add(i64::from(b.height));

    let ix = (ax2.min(bx2) - ax1.max(bx1)).max(0);
    let iy = (ay2.min(by2) - ay1.max(by1)).max(0);
    ix.saturating_mul(iy)
}

/// Locates the AT-SPI `<frame>` or `<dialog>` subtree matching `target` by title
/// or bounds and prunes only that window's subtree.
pub fn prune_a11y_xml_for_window(xml: &str, target: &WindowInfo) -> CuResult<A11ySnapshot> {
    struct Candidate<'a> {
        slice: &'a str,
        title: String,
        bounds: Option<Rect>,
    }

    let mut candidates = Vec::new();
    let mut pos = 0usize;
    let mut active_start: Option<usize> = None;
    let mut active_tag: Option<&str> = None;
    let mut active_depth = 0usize;
    let mut active_title = String::new();
    let mut active_bounds: Option<Rect> = None;

    while let Some(tag) = next_xml_tag(xml, &mut pos) {
        let tag_start = tag.start;

        if tag.raw.starts_with('/') {
            let close_name = tag
                .raw
                .get(1..)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            if active_depth > 1 {
                active_depth = active_depth.saturating_sub(1);
            } else if active_depth == 1
                && active_tag.is_some_and(|open| open.eq_ignore_ascii_case(close_name))
            {
                if let Some(start) = active_start.take() {
                    candidates.push(Candidate {
                        slice: &xml[start..pos],
                        title: std::mem::take(&mut active_title),
                        bounds: active_bounds.take(),
                    });
                }
                active_tag = None;
                active_depth = 0;
            }
            continue;
        }

        let self_closing = tag.closed && tag.raw.ends_with('/');
        if active_depth > 0 {
            if !self_closing {
                active_depth = active_depth.saturating_add(1);
            }
            continue;
        }

        let tag_body = if self_closing {
            tag.raw.strip_suffix('/').unwrap_or(tag.raw).trim_end()
        } else {
            tag.raw
        };
        let role = tag_body.split_whitespace().next().unwrap_or("");
        if !is_frame_or_dialog(role, tag_body) {
            continue;
        }

        let title = extract_attr(tag_body, "name")
            .map(|s| unescape_xml(s.trim()))
            .unwrap_or_default();
        let bounds = match (
            extract_attr(tag_body, "screencoord").and_then(parse_pair),
            extract_attr(tag_body, "size").and_then(parse_pair),
        ) {
            (Some((x, y)), Some((w, h))) if w > 0 && h > 0 => Some(Rect {
                x,
                y,
                width: w as u32,
                height: h as u32,
            }),
            _ => None,
        };

        if self_closing {
            candidates.push(Candidate {
                slice: &xml[tag_start..pos],
                title,
                bounds,
            });
        } else {
            active_start = Some(tag_start);
            active_tag = Some(role);
            active_depth = 1;
            active_title = title;
            active_bounds = bounds;
        }
    }

    if let Some(start) = active_start.take() {
        candidates.push(Candidate {
            slice: &xml[start..],
            title: std::mem::take(&mut active_title),
            bounds: active_bounds.take(),
        });
    }

    let target_title = target.title.trim();
    let best = candidates
        .iter()
        .filter_map(|c| {
            let tier = if !target_title.is_empty() && c.title == target_title {
                3u8
            } else if !target_title.is_empty() && c.title.eq_ignore_ascii_case(target_title) {
                2u8
            } else if let (Some(tb), Some(cb)) = (target.bounds, c.bounds) {
                let area = intersection_area(tb, cb);
                if area > 0 {
                    return Some(((1u8, area), c));
                }
                return None;
            } else {
                return None;
            };
            let area = match (target.bounds, c.bounds) {
                (Some(tb), Some(cb)) => intersection_area(tb, cb),
                _ => 0,
            };
            Some(((tier, area), c))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, c)| c);

    let Some(matched) = best else {
        return Err(CuError::Backend(format!(
            "no matching accessibility frame found for window {:?}",
            target.title
        )));
    };

    Ok(prune_a11y_xml(matched.slice, DEFAULT_MAX_WINDOW_A11Y_BYTES))
}

fn parse_pair(raw: &str) -> Option<(i32, i32)> {
    let trimmed = raw.trim().trim_start_matches('(').trim_end_matches(')');
    let (a, b) = trimmed.split_once(',')?;
    let x = a.trim().parse::<i32>().ok()?;
    let y = b.trim().parse::<i32>().ok()?;
    Some((x, y))
}

fn extract_attr<'a>(tag: &'a str, key: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let len = bytes.len();

    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_whitespace() {
            break;
        }
        i += 1;
    }

    while i < len {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if i >= len {
            break;
        }

        let name_start = i;
        while let Some(&b) = bytes.get(i) {
            if b == b'=' || b.is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        let attr_name = tag.get(name_start..i).unwrap_or("");

        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;

        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        let Some(&first) = bytes.get(i) else {
            break;
        };

        let val = if first == b'"' || first == b'\'' {
            let quote = first;
            i += 1;
            let val_start = i;
            while let Some(&b) = bytes.get(i) {
                if b == quote {
                    break;
                }
                i += 1;
            }
            let slice = tag.get(val_start..i)?;
            if bytes.get(i) == Some(&quote) {
                i += 1;
            }
            slice
        } else {
            let val_start = i;
            while let Some(&b) = bytes.get(i) {
                if b.is_ascii_whitespace() {
                    break;
                }
                i += 1;
            }
            tag.get(val_start..i)?
        };

        if attr_name == key {
            return Some(val);
        }
    }

    None
}

struct XmlTag<'a> {
    start: usize,
    raw: &'a str,
    closed: bool,
}

fn next_xml_tag<'a>(xml: &'a str, pos: &mut usize) -> Option<XmlTag<'a>> {
    let total_len = xml.len();
    while let Some(rest) = xml.get(*pos..) {
        let rel = rest.find('<')?;
        let start = *pos + rel;
        let after_lt = start + 1;
        let tail = xml.get(after_lt..)?;

        if tail.starts_with("!--") {
            if let Some(end) = tail.get(3..).and_then(|s| s.find("-->")) {
                *pos = after_lt + 3 + end + 3;
            } else {
                *pos = total_len;
            }
            continue;
        }

        if tail.starts_with("![CDATA[") {
            if let Some(end) = tail.get(8..).and_then(|s| s.find("]]>")) {
                *pos = after_lt + 8 + end + 3;
            } else {
                *pos = total_len;
            }
            continue;
        }

        if tail.starts_with('?') {
            if let Some(end) = tail.get(1..).and_then(|s| s.find("?>")) {
                *pos = after_lt + 1 + end + 2;
            } else {
                *pos = total_len;
            }
            continue;
        }

        let mut quote: Option<u8> = None;
        let mut end_idx: Option<usize> = None;
        for (idx, b) in tail.bytes().enumerate() {
            match quote {
                Some(q) if b == q => quote = None,
                Some(_) => {}
                None if b == b'"' || b == b'\'' => quote = Some(b),
                None if b == b'>' => {
                    end_idx = Some(idx);
                    break;
                }
                None => {}
            }
        }

        let (raw, closed) = match end_idx {
            Some(idx) => {
                *pos = after_lt + idx + 1;
                (tail.get(..idx).unwrap_or(""), true)
            }
            None => {
                *pos = total_len;
                (tail, false)
            }
        };

        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') {
            continue;
        }

        return Some(XmlTag {
            start,
            raw: trimmed,
            closed,
        });
    }
    None
}

fn strip_ax_prefix_ci(s: &str) -> &str {
    match s.get(..2) {
        Some(prefix) if prefix.eq_ignore_ascii_case("ax") => s.get(2..).unwrap_or(s),
        _ => s,
    }
}

fn is_secure_xml_role(role: &str) -> bool {
    let trimmed = role.trim();
    let local = trimmed.rsplit_once(':').map_or(trimmed, |(_, after)| after);
    let mut parts = local.split_whitespace();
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
    let mut secure_depth = 0usize;
    let mut secure_root_tag: Option<&str> = None;
    let mut pos = 0usize;

    while let Some(tag) = next_xml_tag(xml, &mut pos) {
        if tag.raw.starts_with('/') {
            let close_name = tag
                .raw
                .get(1..)
                .unwrap_or("")
                .split_whitespace()
                .next()
                .unwrap_or("");
            if secure_depth > 1 {
                secure_depth = secure_depth.saturating_sub(1);
            } else if secure_depth == 1
                && secure_root_tag.is_some_and(|open| open.eq_ignore_ascii_case(close_name))
            {
                secure_depth = 0;
                secure_root_tag = None;
            }
            continue;
        }

        let self_closing = tag.closed && tag.raw.ends_with('/');
        if secure_depth > 0 {
            if !self_closing {
                secure_depth = secure_depth.saturating_add(1);
            }
            continue;
        }

        let tag_body = if self_closing {
            tag.raw.strip_suffix('/').unwrap_or(tag.raw).trim_end()
        } else {
            tag.raw
        };
        let role = tag_body.split_whitespace().next().unwrap_or("");
        if is_secure_xml_role(role)
            || extract_attr(tag_body, "role").is_some_and(is_secure_xml_role)
            || extract_attr(tag_body, "subrole").is_some_and(is_secure_xml_role)
        {
            if !self_closing {
                secure_depth = 1;
                secure_root_tag = Some(role);
            }
            continue;
        }

        if !is_interesting_role(role) {
            continue;
        }

        let name = extract_attr(tag_body, "name").unwrap_or("").trim();
        let text = extract_attr(tag_body, "text").unwrap_or("").trim();
        if name.is_empty() && text.is_empty() {
            continue;
        }

        let Some(pos_raw) = extract_attr(tag_body, "screencoord") else {
            continue;
        };
        let Some(size_raw) = extract_attr(tag_body, "size") else {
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

        total_bytes = total_bytes.saturating_add(approx_bytes);
        nodes.push(A11yNode {
            role: role.to_string(),
            name: clipped_name,
            text: clipped_text,
            x,
            y,
            w,
            h,
            editable: false,
            focused: false,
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

    #[test]
    fn prunes_password_text_nodes_and_their_children() {
        let xml = r#"
<desktop>
  <entry name="Username" text="alice" screencoord="(10, 10)" size="(200, 28)"/>
  <password-text name="Password" text="top-secret" screencoord="(10, 50)" size="(200, 28)">
    <label name="nested-secret-label" text="s3cr3t" screencoord="(12, 52)" size="(100, 20)"/>
    <panel name="wrap">
      <text name="deep-secret" text="hunter2" screencoord="(12, 54)" size="(100, 20)"/>
    </panel>
  </password-text>
  <password-text name="SelfClosingPin" text="9999" screencoord="(10, 90)" size="(200, 28)"/>
  <entry role="password text" name="RoleAttrSecret" text="hidden" screencoord="(10, 130)" size="(200, 28)">
    <push-button name="nested-btn" screencoord="(12, 132)" size="(40, 20)"/>
  </entry>
  <push-button name="Login" screencoord="(10, 180)" size="(80, 30)"/>
</desktop>
"#;

        let snap = prune_a11y_xml(xml, 4096);
        assert!(!snap.truncated);
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["Username", "Login"]);
    }

    #[test]
    fn prunes_password_xml_across_quotes_comments_cdata_and_malformed_tags() {
        let xml = r#"
<desktop>
  </stray-before>
  <entry name="User" text="bob" screencoord="(1, 1)" size="(100, 20)"/>
  <password-text name="PwWithLt" text="a</b" screencoord="(1, 30)" size="(100, 20)">
    <!-- </password-text> -->
    <![CDATA[</password-text>]]>
    </stray-inside>
    <label name="leaked-inside-pw" text="s3cr3t" screencoord="(2, 32)" size="(80, 18)"/>
  </password-text>
  <entry role='password-text' name="SingleQuoted" text="sec1" screencoord="(1, 60)" size="(100, 20)"/>
  <node role = "  Password   Text  " name="SpacedRole">
    <push-button name="leaked-generic-child" screencoord="(2, 92)" size="(40, 20)"/>
  </node>
  <push-button name="Submit" screencoord="(1, 120)" size="(80, 28)"/>
  <password-text name="UnclosedAtEof">
    <label name="leaked-after-unclosed" text="sec2" screencoord="(2, 150)" size="(80, 18)"/>
"#;

        let snap = prune_a11y_xml(xml, 4096);
        assert!(!snap.truncated);
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["User", "Submit"]);
    }

    fn make_window(title: &str, bounds: Option<Rect>) -> WindowInfo {
        WindowInfo {
            title: title.to_string(),
            bounds,
            focused: true,
            coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
            window_id: Some("0x04000001".to_string()),
            app_name: None,
            pid: Some(1234),
            process_start_time_ms: None,
        }
    }

    #[test]
    fn prune_for_window_filters_to_matching_frame_and_redacts_passwords() {
        let xml = r#"
<desktop>
  <frame name="Other Window" screencoord="(0, 0)" size="(800, 600)">
    <push-button name="WrongBtn" screencoord="(10, 10)" size="(80, 30)"/>
  </frame>
  <frame name="R&amp;D &lt;Notes&gt;" screencoord="(100, 100)" size="(640, 480)">
    <entry name="Username" text="alice" screencoord="(120, 140)" size="(200, 28)"/>
    <password-text name="Secret" text="hunter2" screencoord="(120, 180)" size="(200, 28)"/>
    <push-button name="Save" screencoord="(120, 220)" size="(80, 30)"/>
  </frame>
</desktop>
"#;
        let target = make_window("R&D <Notes>", None);
        let snap = prune_a11y_xml_for_window(xml, &target).expect("should match frame");
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["R&amp;D &lt;Notes&gt;", "Username", "Save"]);
    }

    #[test]
    fn prune_for_window_returns_err_when_no_frame_matches() {
        let xml = r#"
<desktop>
  <frame name="Terminal" screencoord="(0, 0)" size="(800, 600)">
    <push-button name="Close" screencoord="(10, 10)" size="(40, 20)"/>
  </frame>
</desktop>
"#;
        let target = make_window("Browser", None);
        let err = prune_a11y_xml_for_window(xml, &target).unwrap_err();
        assert!(matches!(err, CuError::Backend(_)));
    }

    #[test]
    fn prune_for_window_handles_literal_lt_in_attribute() {
        let xml = r#"
<desktop>
  <frame name="a<b" screencoord="(100, 100)" size="(640, 480)">
    <push-button name="Ok" screencoord="(120, 220)" size="(80, 30)"/>
  </frame>
</desktop>
"#;
        let target = make_window("a<b", None);
        let snap = prune_a11y_xml_for_window(xml, &target).expect("should match frame");
        let names: Vec<&str> = snap.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, vec!["a<b", "Ok"]);
    }
}
