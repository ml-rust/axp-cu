//! Compact accessibility tree snapshots, stable node IDs, and incremental deltas.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::types::{A11yNode, A11ySnapshot};

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;
const COARSE_BUCKET_PX: i32 = 64;
const DEFAULT_MAX_TEXT_LEN: usize = 80;

static COMPACT_SNAPSHOT_GEN: AtomicU64 = AtomicU64::new(1);

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

/// Compact accessibility tree node with a deterministic short ID and bounding box.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactA11yNode {
    /// Deterministic short node identifier unique within a snapshot and stable across frames.
    pub id: String,
    /// Accessibility role name (e.g. `push-button`, `text`, `AXButton`).
    pub role: String,
    /// Accessible label or name; omitted from JSON when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Visible or editable text content (truncated to `max_text_len`); omitted when empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Screen bounding rectangle `[x, y, width, height]`.
    pub bounds: [i32; 4],
    /// Whether this node is an editable text input.
    #[serde(default, skip_serializing_if = "is_false")]
    pub editable: bool,
    /// Whether this node currently has keyboard focus.
    #[serde(default, skip_serializing_if = "is_false")]
    pub focused: bool,
}

/// Filtering and compaction rules applied when converting an [`A11ySnapshot`]
/// into a [`CompactA11ySnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yFilter {
    /// When `true`, retain only interactive control roles.
    pub interactive_only: bool,
    /// When `true`, drop nodes whose `name` and `text` are both empty or whitespace-only.
    pub drop_empty_labels: bool,
    /// Maximum number of Unicode scalar values (`char`s) kept in `text`.
    pub max_text_len: usize,
    /// Optional upper bound on retained nodes; marks the snapshot `truncated` when exceeded.
    pub max_nodes: Option<usize>,
}

impl Default for A11yFilter {
    fn default() -> Self {
        Self {
            interactive_only: true,
            drop_empty_labels: true,
            max_text_len: DEFAULT_MAX_TEXT_LEN,
            max_nodes: None,
        }
    }
}

impl A11yFilter {
    /// Returns a permissive filter that keeps all roles, empty labels, full text, and all nodes.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            interactive_only: false,
            drop_empty_labels: false,
            max_text_len: usize::MAX,
            max_nodes: None,
        }
    }
}

/// Filtered, token-compact accessibility tree snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactA11ySnapshot {
    /// Retained compact accessibility nodes.
    pub nodes: Vec<CompactA11yNode>,
    /// `true` when the raw tree or `max_nodes` filter truncated the node list.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// Total number of nodes in this compact snapshot (`nodes.len()`).
    pub total_nodes: usize,
    /// Monotonic generation counter assigned when the compact snapshot is built.
    #[serde(
        rename = "gen",
        alias = "generation",
        default,
        skip_serializing_if = "is_zero_u64"
    )]
    pub generation: u64,
}

impl CompactA11ySnapshot {
    /// Compares snapshot contents (`truncated`, `total_nodes`, `nodes`), ignoring `gen`.
    #[must_use]
    pub fn content_eq(&self, other: &Self) -> bool {
        self.truncated == other.truncated
            && self.total_nodes == other.total_nodes
            && self.nodes == other.nodes
    }

    /// Looks up a node by ID, normalizing any `"a11y:"` prefix.
    #[must_use]
    pub fn node_by_id(&self, id: &str) -> Option<&CompactA11yNode> {
        let normalized = normalize_a11y_node_id(id);
        self.nodes.iter().find(|n| n.id == normalized)
    }

    /// Returns the smallest-area node whose bounding box contains `(x, y)`.
    #[must_use]
    pub fn hit_test(&self, x: i32, y: i32) -> Option<&CompactA11yNode> {
        let (px, py) = (i64::from(x), i64::from(y));
        let mut best: Option<(&CompactA11yNode, u64)> = None;
        for node in &self.nodes {
            let [nx, ny, nw, nh] = node.bounds;
            if nw <= 0 || nh <= 0 {
                continue;
            }
            let (x0, y0) = (i64::from(nx), i64::from(ny));
            let x1 = x0 + i64::from(nw);
            let y1 = y0 + i64::from(nh);
            if px < x0 || px >= x1 || py < y0 || py >= y1 {
                continue;
            }
            let area = (i64::from(nw) as u64).saturating_mul(i64::from(nh) as u64);
            if best.is_none_or(|(_, best_area)| area <= best_area) {
                best = Some((node, area));
            }
        }
        best.map(|(node, _)| node)
    }
}

/// Incremental accessibility delta between a prior snapshot (`since_seq`) and `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yDelta {
    /// Sequence number of the current snapshot.
    pub seq: u64,
    /// Sequence number requested by the caller, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_seq: Option<u64>,
    /// `true` when no nodes were added, changed, or removed since `since_seq`.
    pub unchanged: bool,
    /// `true` when no baseline snapshot was available and `added` contains the full tree.
    #[serde(default, skip_serializing_if = "is_false")]
    pub full_reset: bool,
    /// Nodes present in the current snapshot but absent from the baseline (or all nodes on `full_reset`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<CompactA11yNode>,
    /// Nodes whose ID exists in both snapshots but whose role, name, text, bounds, editable, or focused changed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<CompactA11yNode>,
    /// IDs of nodes present in the baseline that are absent from the current snapshot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    /// Total number of nodes in the current compact snapshot.
    pub total_nodes: usize,
}

fn fnv1a_update_bytes(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

fn fnv1a_update_u64(hash: u64, value: u64) -> u64 {
    fnv1a_update_bytes(hash, &value.to_le_bytes())
}

fn fnv1a_update_str(hash: u64, s: &str) -> u64 {
    let hash = fnv1a_update_u64(hash, s.len() as u64);
    fnv1a_update_bytes(hash, s.as_bytes())
}

fn strip_role_prefix(trimmed: &str) -> &str {
    if trimmed
        .get(..12)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("controltype."))
    {
        return trimmed.get(12..).unwrap_or("");
    }
    if trimmed
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ax"))
    {
        return trimmed.get(2..).unwrap_or("");
    }
    trimmed
}

/// Returns `true` if `role` represents an interactive UI control across AT-SPI,
/// macOS Accessibility (`AX*`), or Windows UI Automation (`ControlType.*`).
#[must_use]
pub fn is_interactive_role(role: &str) -> bool {
    let trimmed = role.trim();
    if trimmed.is_empty() || !trimmed.is_ascii() {
        return false;
    }
    let stripped = strip_role_prefix(trimmed);
    let bytes = stripped.as_bytes();
    let mut buf = [0u8; 32];
    if bytes.is_empty() || bytes.len() > buf.len() {
        return false;
    }
    for (slot, &b) in buf.iter_mut().zip(bytes.iter()) {
        *slot = match b {
            b' ' | b'_' => b'-',
            other => other.to_ascii_lowercase(),
        };
    }
    let Some(normalized) = buf
        .get(..bytes.len())
        .and_then(|s| std::str::from_utf8(s).ok())
    else {
        return false;
    };

    matches!(
        normalized,
        "button"
            | "push-button"
            | "pushbutton"
            | "toggle-button"
            | "togglebutton"
            | "popup-button"
            | "popupbutton"
            | "split-button"
            | "splitbutton"
            | "menu-button"
            | "menubutton"
            | "check-box"
            | "checkbox"
            | "radio-button"
            | "radiobutton"
            | "switch"
            | "menu-item"
            | "menuitem"
            | "menu-bar-item"
            | "menubaritem"
            | "check-menu-item"
            | "radio-menu-item"
            | "text"
            | "entry"
            | "edit"
            | "text-field"
            | "textfield"
            | "text-area"
            | "textarea"
            | "password-text"
            | "passwordtext"
            | "secure-text-field"
            | "securetextfield"
            | "search-field"
            | "searchfield"
            | "search-box"
            | "searchbox"
            | "combo-box"
            | "combobox"
            | "drop-down"
            | "dropdown"
            | "link"
            | "hyperlink"
            | "page-tab"
            | "pagetab"
            | "tab"
            | "tab-item"
            | "tabitem"
            | "list-item"
            | "listitem"
            | "tree-item"
            | "treeitem"
            | "data-item"
            | "dataitem"
            | "row"
            | "cell"
            | "slider"
            | "spin-button"
            | "spinbutton"
            | "spinner"
            | "incrementor"
            | "icon"
    )
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 || s.is_empty() {
        return String::new();
    }
    if s.len() <= max_chars {
        return s.to_owned();
    }
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s.get(..idx).unwrap_or(s).to_owned(),
        None => s.to_owned(),
    }
}

fn base_node_hash(node: &A11yNode) -> u32 {
    let mut hash = FNV1A_OFFSET_BASIS;
    hash = fnv1a_update_str(hash, node.role.trim());
    hash = fnv1a_update_str(hash, node.name.trim());
    let bucket_x = node.x.div_euclid(COARSE_BUCKET_PX);
    let bucket_y = node.y.div_euclid(COARSE_BUCKET_PX);
    hash = fnv1a_update_bytes(hash, &bucket_x.to_le_bytes());
    hash = fnv1a_update_bytes(hash, &bucket_y.to_le_bytes());
    (hash ^ (hash >> 32)) as u32
}

/// Computes the deterministic 8-hex-digit base ID for `node`, matching the
/// FNV-1a logic used by [`compact_a11y_snapshot`].
#[must_use]
pub fn stable_node_base_id(node: &A11yNode) -> String {
    format!("{:08x}", base_node_hash(node))
}

/// Strips an optional `"a11y:"` prefix and surrounding whitespace from a node ID.
#[must_use]
pub fn normalize_a11y_node_id(node_id: &str) -> &str {
    let trimmed = node_id.trim();
    trimmed.strip_prefix("a11y:").unwrap_or(trimmed)
}

/// Filters and compacts a raw [`A11ySnapshot`] according to `filter`, assigning
/// deterministic short stable IDs with `-2`, `-3`, ... collision disambiguation.
#[must_use]
pub fn compact_a11y_snapshot(raw: &A11ySnapshot, filter: A11yFilter) -> CompactA11ySnapshot {
    let mut nodes = Vec::new();
    let mut id_counts: HashMap<u32, usize> = HashMap::new();
    let mut truncated = raw.truncated;

    for node in &raw.nodes {
        if filter.interactive_only && !is_interactive_role(&node.role) {
            continue;
        }
        if filter.drop_empty_labels && node.name.trim().is_empty() && node.text.trim().is_empty() {
            continue;
        }
        if filter.max_nodes.is_some_and(|limit| nodes.len() >= limit) {
            truncated = true;
            break;
        }

        let base = base_node_hash(node);
        let count = id_counts.entry(base).or_insert(0);
        *count = count.saturating_add(1);
        let id = if *count == 1 {
            format!("{base:08x}")
        } else {
            format!("{base:08x}-{count}")
        };

        nodes.push(CompactA11yNode {
            id,
            role: node.role.clone(),
            name: node.name.clone(),
            text: truncate_chars(&node.text, filter.max_text_len),
            bounds: [node.x, node.y, node.w, node.h],
            editable: node.editable,
            focused: node.focused,
        });
    }

    let total_nodes = nodes.len();
    CompactA11ySnapshot {
        nodes,
        truncated,
        total_nodes,
        generation: COMPACT_SNAPSHOT_GEN.fetch_add(1, Ordering::Relaxed),
    }
}

/// Computes a deterministic 64-bit FNV-1a content hash of a [`CompactA11ySnapshot`].
#[must_use]
pub fn hash_a11y_snapshot(snapshot: &CompactA11ySnapshot) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    hash = fnv1a_update_u64(hash, u64::from(snapshot.truncated));
    hash = fnv1a_update_u64(hash, snapshot.total_nodes as u64);
    hash = fnv1a_update_u64(hash, snapshot.nodes.len() as u64);
    for node in &snapshot.nodes {
        hash = fnv1a_update_str(hash, &node.id);
        hash = fnv1a_update_str(hash, &node.role);
        hash = fnv1a_update_str(hash, &node.name);
        hash = fnv1a_update_str(hash, &node.text);
        for coord in node.bounds {
            hash = fnv1a_update_bytes(hash, &coord.to_le_bytes());
        }
        hash = fnv1a_update_u64(hash, u64::from(node.editable));
        hash = fnv1a_update_u64(hash, u64::from(node.focused));
    }
    hash
}

/// Computes an incremental [`A11yDelta`] from an optional baseline `prev` to `curr`.
///
/// When `prev` is `None`, returns a full reset (`full_reset = true`) with all current
/// nodes in `added`.
#[must_use]
pub fn compute_a11y_delta(
    prev: Option<&CompactA11ySnapshot>,
    curr: &CompactA11ySnapshot,
    seq: u64,
    since_seq: Option<u64>,
) -> A11yDelta {
    let Some(prev) = prev else {
        return A11yDelta {
            seq,
            since_seq,
            unchanged: false,
            full_reset: true,
            added: curr.nodes.clone(),
            changed: Vec::new(),
            removed: Vec::new(),
            total_nodes: curr.nodes.len(),
        };
    };

    if std::ptr::eq(prev, curr) || prev.content_eq(curr) {
        return A11yDelta {
            seq,
            since_seq,
            unchanged: true,
            full_reset: false,
            added: Vec::new(),
            changed: Vec::new(),
            removed: Vec::new(),
            total_nodes: curr.nodes.len(),
        };
    }

    let mut prev_map: HashMap<&str, &CompactA11yNode> = HashMap::with_capacity(prev.nodes.len());
    for node in &prev.nodes {
        prev_map.insert(node.id.as_str(), node);
    }

    let mut curr_ids: HashSet<&str> = HashSet::with_capacity(curr.nodes.len());
    let mut added = Vec::new();
    let mut changed = Vec::new();

    for node in &curr.nodes {
        curr_ids.insert(node.id.as_str());
        match prev_map.get(node.id.as_str()) {
            None => added.push(node.clone()),
            Some(&prev_node) => {
                if prev_node != node {
                    changed.push(node.clone());
                }
            }
        }
    }

    let mut removed = Vec::new();
    for node in &prev.nodes {
        if !curr_ids.contains(node.id.as_str()) && prev_map.remove(node.id.as_str()).is_some() {
            removed.push(node.id.clone());
        }
    }

    let unchanged = added.is_empty() && changed.is_empty() && removed.is_empty();
    A11yDelta {
        seq,
        since_seq,
        unchanged,
        full_reset: false,
        added,
        changed,
        removed,
        total_nodes: curr.nodes.len(),
    }
}

fn sanitize_line_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' | '\t' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn sanitize_role(role: &str) -> String {
    role.chars()
        .map(|ch| {
            if ch.is_whitespace() || ch.is_control() {
                '_'
            } else {
                ch
            }
        })
        .collect()
}

fn format_node_line(node: &CompactA11yNode) -> String {
    use std::fmt::Write as _;

    let mut line = String::new();
    let _ = write!(line, "{} {}", node.id, sanitize_role(&node.role));
    if !node.name.is_empty() {
        let _ = write!(line, " \"{}\"", sanitize_line_value(&node.name));
    }
    let [x, y, w, h] = node.bounds;
    let _ = write!(line, " [{x},{y},{w},{h}]");
    if !node.text.is_empty() {
        let _ = write!(line, " v=\"{}\"", sanitize_line_value(&node.text));
    }
    line
}

/// Formats a [`CompactA11ySnapshot`] as a compact, line-delimited text representation.
#[must_use]
pub fn format_compact_lines(snap: &CompactA11ySnapshot) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = write!(
        out,
        "#total={} kept={} truncated={}",
        snap.total_nodes,
        snap.nodes.len(),
        snap.truncated
    );
    for node in &snap.nodes {
        out.push('\n');
        out.push_str(&format_node_line(node));
    }
    out
}

/// Formats an [`A11yDelta`] as a compact, line-delimited text representation.
///
/// When `delta.unchanged` is `true`, only the single header line is emitted.
#[must_use]
pub fn format_delta_lines(delta: &A11yDelta) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let base = delta
        .since_seq
        .map_or_else(|| "none".to_string(), |s| s.to_string());
    let _ = write!(
        out,
        "#seq={} base={} unchanged={} full={} +{} ~{} -{}",
        delta.seq,
        base,
        delta.unchanged,
        delta.full_reset,
        delta.added.len(),
        delta.changed.len(),
        delta.removed.len()
    );

    if delta.unchanged {
        return out;
    }

    if delta.full_reset {
        for node in &delta.added {
            out.push('\n');
            out.push_str(&format_node_line(node));
        }
        return out;
    }

    for node in &delta.added {
        out.push_str("\n+ ");
        out.push_str(&format_node_line(node));
    }
    for node in &delta.changed {
        out.push_str("\n~ ");
        out.push_str(&format_node_line(node));
    }
    if !delta.removed.is_empty() {
        out.push_str("\n- ");
        out.push_str(&delta.removed.join(" "));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_node(role: &str, name: &str, text: &str, x: i32, y: i32, w: i32, h: i32) -> A11yNode {
        A11yNode {
            role: role.to_string(),
            name: name.to_string(),
            text: text.to_string(),
            x,
            y,
            w,
            h,
            editable: false,
            focused: false,
        }
    }

    #[test]
    fn interactive_filtering_keeps_cross_platform_controls_and_drops_passive_nodes() {
        let raw = A11ySnapshot {
            nodes: vec![
                raw_node("push-button", "Save", "", 10, 20, 80, 30),
                raw_node("AXButton", "Cancel", "", 100, 20, 80, 30),
                raw_node(
                    "ControlType.Edit",
                    "Address",
                    "https://example.com",
                    10,
                    70,
                    300,
                    24,
                ),
                raw_node("label", "Status", "Ready", 10, 120, 100, 20),
                raw_node("AXStaticText", "Title", "Doc", 10, 150, 100, 20),
                raw_node("ControlType.Pane", "Workspace", "", 0, 0, 1280, 720),
                raw_node("frame", "Window", "", 0, 0, 1280, 720),
            ],
            truncated: false,
        };

        let compact = compact_a11y_snapshot(&raw, A11yFilter::default());
        assert!(!compact.truncated);
        assert_eq!(compact.total_nodes, 3);
        assert_eq!(compact.nodes.len(), 3);
        let roles: Vec<&str> = compact.nodes.iter().map(|n| n.role.as_str()).collect();
        assert_eq!(roles, vec!["push-button", "AXButton", "ControlType.Edit"]);

        let all = compact_a11y_snapshot(&raw, A11yFilter::all());
        assert_eq!(all.total_nodes, 7);
        assert_eq!(all.nodes.len(), 7);
    }

    #[test]
    fn drop_empty_labels_filters_unlabeled_nodes_and_max_nodes_truncates() {
        let raw = A11ySnapshot {
            nodes: vec![
                raw_node("push-button", "", "   ", 10, 10, 40, 20),
                raw_node("push-button", "OK", "", 60, 10, 40, 20),
                raw_node("entry", "", "typed", 120, 10, 100, 20),
                raw_node("link", "Docs", "", 240, 10, 60, 20),
            ],
            truncated: false,
        };

        let compact = compact_a11y_snapshot(&raw, A11yFilter::default());
        assert_eq!(compact.total_nodes, 3);
        assert!(!compact.truncated);
        assert_eq!(compact.nodes[0].name, "OK");
        assert_eq!(compact.nodes[1].text, "typed");

        let keep_empty = compact_a11y_snapshot(
            &raw,
            A11yFilter {
                drop_empty_labels: false,
                ..A11yFilter::default()
            },
        );
        assert_eq!(keep_empty.total_nodes, 4);

        let capped = compact_a11y_snapshot(
            &raw,
            A11yFilter {
                max_nodes: Some(2),
                ..A11yFilter::default()
            },
        );
        assert!(capped.truncated);
        assert_eq!(capped.total_nodes, 2);
        assert_eq!(capped.nodes.len(), 2);
    }

    #[test]
    fn utf8_safe_text_truncation_respects_char_boundaries() {
        let emoji_text = "😀é中a".repeat(30); // 120 chars, multi-byte UTF-8
        let raw = A11ySnapshot {
            nodes: vec![raw_node("text", "Editor", &emoji_text, 10, 10, 400, 200)],
            truncated: false,
        };

        let compact = compact_a11y_snapshot(
            &raw,
            A11yFilter {
                max_text_len: 10,
                ..A11yFilter::default()
            },
        );
        assert_eq!(compact.nodes.len(), 1);
        assert_eq!(compact.nodes[0].text.chars().count(), 10);
        assert_eq!(compact.nodes[0].text, "😀é中a😀é中a😀é");

        let zero_len = compact_a11y_snapshot(
            &raw,
            A11yFilter {
                max_text_len: 0,
                ..A11yFilter::default()
            },
        );
        assert!(zero_len.nodes[0].text.is_empty());
        // Empty text is omitted during JSON serialization.
        let json = serde_json::to_value(&zero_len.nodes[0]).expect("serialize compact node");
        assert!(json.get("text").is_none());
        assert!(json.get("name").is_some());
    }

    #[test]
    fn ids_are_deterministic_unique_on_collision_and_stable_across_frames() {
        let frame1 = A11ySnapshot {
            nodes: vec![
                raw_node("push-button", "Delete", "", 10, 10, 40, 20),
                raw_node("push-button", "Delete", "", 20, 10, 40, 20),
                raw_node("push-button", "Delete", "", 30, 10, 40, 20),
                raw_node("entry", "Search", "foo", 130, 200, 200, 24),
            ],
            truncated: false,
        };
        let frame2 = A11ySnapshot {
            nodes: vec![
                raw_node("push-button", "Delete", "", 12, 11, 40, 20),
                raw_node("push-button", "Delete", "", 22, 11, 40, 20),
                raw_node("push-button", "Delete", "", 32, 11, 40, 20),
                raw_node("entry", "Search", "foobar", 135, 205, 200, 24),
            ],
            truncated: false,
        };

        let c1 = compact_a11y_snapshot(&frame1, A11yFilter::default());
        let c2 = compact_a11y_snapshot(&frame2, A11yFilter::default());

        assert_eq!(c1.nodes[0].id.len(), 8);
        assert!(c1.nodes[0].id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(c1.nodes[1].id, format!("{}-2", c1.nodes[0].id));
        assert_eq!(c1.nodes[2].id, format!("{}-3", c1.nodes[0].id));

        let unique: HashSet<&str> = c1.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(unique.len(), 4);

        let ids1: Vec<&str> = c1.nodes.iter().map(|n| n.id.as_str()).collect();
        let ids2: Vec<&str> = c2.nodes.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ids1, ids2);
    }

    #[test]
    fn compute_delta_handles_full_reset_unchanged_and_incremental_diff() {
        let s1 = compact_a11y_snapshot(
            &A11ySnapshot {
                nodes: vec![
                    raw_node("push-button", "Save", "", 10, 10, 60, 24),
                    raw_node("entry", "Input", "abc", 10, 100, 200, 24),
                    raw_node("push-button", "Close", "", 300, 10, 60, 24),
                ],
                truncated: false,
            },
            A11yFilter::default(),
        );

        // Full reset when prev is None.
        let reset = compute_a11y_delta(None, &s1, 1, None);
        assert!(reset.full_reset);
        assert!(!reset.unchanged);
        assert_eq!(reset.seq, 1);
        assert_eq!(reset.since_seq, None);
        assert_eq!(reset.added.len(), 3);
        assert!(reset.changed.is_empty());
        assert!(reset.removed.is_empty());
        assert_eq!(reset.total_nodes, 3);

        // Unchanged when snapshots match.
        let same = compute_a11y_delta(Some(&s1), &s1, 1, Some(1));
        assert!(same.unchanged);
        assert!(!same.full_reset);
        assert_eq!(same.since_seq, Some(1));
        assert!(same.added.is_empty());
        assert!(same.changed.is_empty());
        assert!(same.removed.is_empty());
        assert_eq!(same.total_nodes, 3);
        let same_json = serde_json::to_value(&same).expect("serialize unchanged delta");
        assert!(same_json.get("added").is_none());
        assert!(same_json.get("changed").is_none());
        assert!(same_json.get("removed").is_none());
        assert!(same_json.get("full_reset").is_none());

        // Incremental diff: Save unchanged, Input text changed, Close removed, Open added.
        let s2 = compact_a11y_snapshot(
            &A11ySnapshot {
                nodes: vec![
                    raw_node("push-button", "Save", "", 10, 10, 60, 24),
                    raw_node("entry", "Input", "abcdef", 10, 100, 200, 24),
                    raw_node("push-button", "Open", "", 500, 10, 60, 24),
                ],
                truncated: false,
            },
            A11yFilter::default(),
        );

        assert_ne!(hash_a11y_snapshot(&s1), hash_a11y_snapshot(&s2));
        let diff = compute_a11y_delta(Some(&s1), &s2, 2, Some(1));
        assert!(!diff.unchanged);
        assert!(!diff.full_reset);
        assert_eq!(diff.seq, 2);
        assert_eq!(diff.since_seq, Some(1));
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].name, "Open");
        assert_eq!(diff.changed.len(), 1);
        assert_eq!(diff.changed[0].name, "Input");
        assert_eq!(diff.changed[0].text, "abcdef");
        assert_eq!(diff.removed, vec![s1.nodes[2].id.clone()]);
        assert_eq!(diff.total_nodes, 3);
    }

    #[test]
    fn negative_coordinates_bucket_consistently_with_div_euclid() {
        let raw = A11ySnapshot {
            nodes: vec![
                raw_node("push-button", "Btn", "", -64, -64, 40, 20),
                raw_node("push-button", "Btn", "", -1, -1, 40, 20),
                raw_node("push-button", "Btn", "", -65, -65, 40, 20),
                raw_node("push-button", "Btn", "", 0, 0, 40, 20),
                raw_node("push-button", "Min", "", i32::MIN, i32::MIN, 40, 20),
            ],
            truncated: false,
        };

        let compact = compact_a11y_snapshot(&raw, A11yFilter::default());
        assert_eq!(compact.nodes.len(), 5);
        // -64 and -1 fall in bucket -1, so the second collides with -2 suffix.
        assert_eq!(compact.nodes[1].id, format!("{}-2", compact.nodes[0].id));
        // -65 (bucket -2) and 0 (bucket 0) do not collide with bucket -1 or each other.
        assert_ne!(compact.nodes[2].id, compact.nodes[0].id);
        assert_ne!(compact.nodes[3].id, compact.nodes[0].id);
        assert_ne!(compact.nodes[2].id, compact.nodes[3].id);
    }

    #[test]
    fn compute_delta_deduplicates_removed_when_prev_has_duplicate_ids() {
        let dup = CompactA11yNode {
            id: "deadbeef".to_string(),
            role: "push-button".to_string(),
            name: "Dup".to_string(),
            text: String::new(),
            bounds: [0, 0, 10, 10],
            editable: false,
            focused: false,
        };
        let prev = CompactA11ySnapshot {
            nodes: vec![dup.clone(), dup],
            truncated: false,
            total_nodes: 2,
            generation: 1,
        };
        let curr = CompactA11ySnapshot {
            nodes: Vec::new(),
            truncated: false,
            total_nodes: 0,
            generation: 2,
        };

        let delta = compute_a11y_delta(Some(&prev), &curr, 2, Some(1));
        assert_eq!(delta.removed, vec!["deadbeef".to_string()]);
    }

    #[test]
    fn format_compact_lines_escapes_and_omits_empty_fields() {
        let snap = CompactA11ySnapshot {
            nodes: vec![
                CompactA11yNode {
                    id: "a1".to_string(),
                    role: "push-button".to_string(),
                    name: "Save\n\"Now\"".to_string(),
                    text: "val\r\n1".to_string(),
                    bounds: [10, 20, 80, 30],
                    editable: false,
                    focused: false,
                },
                CompactA11yNode {
                    id: "b2".to_string(),
                    role: "text".to_string(),
                    name: String::new(),
                    text: String::new(),
                    bounds: [0, 0, 100, 20],
                    editable: false,
                    focused: false,
                },
            ],
            truncated: false,
            total_nodes: 2,
            generation: 0,
        };

        let formatted = format_compact_lines(&snap);
        let lines: Vec<&str> = formatted.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], "#total=2 kept=2 truncated=false");
        assert_eq!(
            lines[1],
            "a1 push-button \"Save \\\"Now\\\"\" [10,20,80,30] v=\"val  1\""
        );
        assert_eq!(lines[2], "b2 text [0,0,100,20]");
    }

    #[test]
    fn format_delta_lines_unchanged_is_single_line() {
        let delta = A11yDelta {
            seq: 5,
            since_seq: Some(4),
            unchanged: true,
            full_reset: false,
            added: Vec::new(),
            changed: Vec::new(),
            removed: Vec::new(),
            total_nodes: 12,
        };

        let formatted = format_delta_lines(&delta);
        assert_eq!(
            formatted,
            "#seq=5 base=4 unchanged=true full=false +0 ~0 -0"
        );
        assert!(!formatted.contains('\n'));
    }

    #[test]
    fn format_delta_lines_incremental_and_full_reset() {
        let added_node = CompactA11yNode {
            id: "n1".to_string(),
            role: "push-button".to_string(),
            name: "OK".to_string(),
            text: String::new(),
            bounds: [1, 2, 3, 4],
            editable: false,
            focused: false,
        };
        let changed_node = CompactA11yNode {
            id: "n2".to_string(),
            role: "text".to_string(),
            name: "Input".to_string(),
            text: "abc".to_string(),
            bounds: [5, 6, 7, 8],
            editable: false,
            focused: false,
        };

        let inc = A11yDelta {
            seq: 3,
            since_seq: Some(2),
            unchanged: false,
            full_reset: false,
            added: vec![added_node.clone()],
            changed: vec![changed_node],
            removed: vec!["old1".to_string(), "old2".to_string()],
            total_nodes: 2,
        };
        let inc_str = format_delta_lines(&inc);
        let inc_lines: Vec<&str> = inc_str.lines().collect();
        assert_eq!(
            inc_lines,
            vec![
                "#seq=3 base=2 unchanged=false full=false +1 ~1 -2",
                "+ n1 push-button \"OK\" [1,2,3,4]",
                "~ n2 text \"Input\" [5,6,7,8] v=\"abc\"",
                "- old1 old2",
            ]
        );

        let full = A11yDelta {
            seq: 1,
            since_seq: None,
            unchanged: false,
            full_reset: true,
            added: vec![added_node],
            changed: Vec::new(),
            removed: Vec::new(),
            total_nodes: 1,
        };
        let full_str = format_delta_lines(&full);
        let full_lines: Vec<&str> = full_str.lines().collect();
        assert_eq!(
            full_lines,
            vec![
                "#seq=1 base=none unchanged=false full=true +1 ~0 -0",
                "n1 push-button \"OK\" [1,2,3,4]",
            ]
        );
    }

    #[test]
    fn format_lines_escapes_backslashes_and_sanitizes_role() {
        let snap = CompactA11ySnapshot {
            total_nodes: 1,
            truncated: false,
            generation: 0,
            nodes: vec![CompactA11yNode {
                id: "n1".to_string(),
                role: "push\nbutton\t1".to_string(),
                name: r"C:\Users\".to_string(),
                text: "a\\b\t\"c\"\nd".to_string(),
                bounds: [0, 0, 10, 10],
                editable: false,
                focused: false,
            }],
        };
        let out = format_compact_lines(&snap);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines,
            vec![
                "#total=1 kept=1 truncated=false",
                r#"n1 push_button_1 "C:\\Users\\" [0,0,10,10] v="a\\b \"c\" d""#,
            ]
        );
    }

    #[test]
    fn stable_node_base_id_matches_compact_snapshot_and_normalize_strips_prefix() {
        let node = A11yNode {
            role: "push-button".to_string(),
            name: "Submit".to_string(),
            text: String::new(),
            x: 100,
            y: 200,
            w: 80,
            h: 32,
            editable: false,
            focused: false,
        };
        let raw = A11ySnapshot {
            nodes: vec![node.clone()],
            truncated: false,
        };
        let compact = compact_a11y_snapshot(&raw, A11yFilter::default());
        assert_eq!(compact.nodes.len(), 1);
        assert_eq!(stable_node_base_id(&node), compact.nodes[0].id);

        assert_eq!(normalize_a11y_node_id("a11y:deadbeef"), "deadbeef");
        assert_eq!(normalize_a11y_node_id("deadbeef-2"), "deadbeef-2");
        assert_eq!(normalize_a11y_node_id("  a11y:deadbeef  "), "deadbeef");
    }

    #[test]
    fn compact_snapshot_gen_monotonic_content_eq_and_delta_unchanged() {
        let raw = A11ySnapshot {
            nodes: vec![raw_node("push-button", "OK", "", 10, 20, 80, 30)],
            truncated: false,
        };
        let s1 = compact_a11y_snapshot(&raw, A11yFilter::default());
        let s2 = compact_a11y_snapshot(&raw, A11yFilter::default());
        assert!(s2.generation > s1.generation);
        assert!(s1.content_eq(&s2));
        assert_eq!(hash_a11y_snapshot(&s1), hash_a11y_snapshot(&s2));

        let delta = compute_a11y_delta(Some(&s1), &s2, 2, Some(1));
        assert!(delta.unchanged);
        assert!(delta.added.is_empty());
        assert!(delta.changed.is_empty());
        assert!(delta.removed.is_empty());
    }

    #[test]
    fn compact_snapshot_json_compactness_and_legacy_deserialization() {
        let legacy_json =
            r#"{"nodes":[{"id":"a1","role":"push-button","bounds":[0,0,10,10]}],"total_nodes":1}"#;
        let decoded: CompactA11ySnapshot =
            serde_json::from_str(legacy_json).expect("deserialize legacy");
        assert_eq!(decoded.generation, 0);
        assert!(!decoded.truncated);
        assert!(!decoded.nodes[0].editable);
        assert!(!decoded.nodes[0].focused);

        let serialized = serde_json::to_string(&decoded).expect("serialize");
        assert!(!serialized.contains("editable"));
        assert!(!serialized.contains("focused"));
        assert!(!serialized.contains("\"gen\""));
    }

    #[test]
    fn compact_snapshot_node_by_id_and_hit_test() {
        let snap = CompactA11ySnapshot {
            nodes: vec![
                CompactA11yNode {
                    id: "parent".to_string(),
                    role: "panel".to_string(),
                    name: "Container".to_string(),
                    text: String::new(),
                    bounds: [0, 0, 200, 200],
                    editable: false,
                    focused: false,
                },
                CompactA11yNode {
                    id: "child".to_string(),
                    role: "push-button".to_string(),
                    name: "Click".to_string(),
                    text: String::new(),
                    bounds: [10, 10, 50, 30],
                    editable: false,
                    focused: false,
                },
                CompactA11yNode {
                    id: "zero".to_string(),
                    role: "push-button".to_string(),
                    name: "Zero".to_string(),
                    text: String::new(),
                    bounds: [15, 15, 0, 10],
                    editable: false,
                    focused: false,
                },
            ],
            truncated: false,
            total_nodes: 3,
            generation: 1,
        };

        assert_eq!(
            snap.node_by_id("a11y:child").map(|n| n.id.as_str()),
            Some("child")
        );
        assert_eq!(
            snap.node_by_id("parent").map(|n| n.id.as_str()),
            Some("parent")
        );
        assert!(snap.node_by_id("missing").is_none());

        assert_eq!(snap.hit_test(15, 15).map(|n| n.id.as_str()), Some("child"));
        assert_eq!(
            snap.hit_test(150, 150).map(|n| n.id.as_str()),
            Some("parent")
        );
        assert!(snap.hit_test(200, 200).is_none());
    }
}
