//! Pure-Rust D-Bus AT-SPI2 accessibility tree reader for Linux.
//!
//! Pure role, state, bounds, and pruning helpers compile on all targets so unit
//! tests run everywhere; the `zbus` D-Bus transport is gated on `target_os = "linux"`.

use std::collections::HashMap;
use std::time::Duration;

use axp_cu_core::{A11yNode, A11ySnapshot, is_interactive_role, stable_node_base_id};

use crate::a11y::{DEFAULT_MAX_A11Y_BYTES, DEFAULT_MAX_A11Y_NODES};

/// Maximum AT-SPI2 traversal depth from the registry root.
pub const MAX_DBUS_DEPTH: usize = 12;
/// Maximum number of D-Bus accessible nodes visited per snapshot.
pub const MAX_DBUS_VISITED_NODES: usize = 2048;
/// Maximum number of D-Bus accessible nodes visited per application bus name.
pub const MAX_DBUS_VISITED_PER_APP: usize = 512;
/// Maximum number of children enqueued per D-Bus accessible node.
pub const MAX_CHILDREN_PER_NODE: usize = 64;
/// Overall wall-clock budget for connecting to and traversing AT-SPI2 over D-Bus.
pub const DBUS_TOTAL_TIMEOUT: Duration = Duration::from_secs(3);

/// AT-SPI state bit: `ATSPI_STATE_ACTIVE` (active window/application).
pub const ATSPI_STATE_ACTIVE: u32 = 1;
/// AT-SPI state bit: `ATSPI_STATE_DEFUNCT` (destroyed backing widget).
pub const ATSPI_STATE_DEFUNCT: u32 = 6;
/// AT-SPI state bit: `ATSPI_STATE_EDITABLE` (editable text/widget).
pub const ATSPI_STATE_EDITABLE: u32 = 7;
/// AT-SPI state bit: `ATSPI_STATE_FOCUSABLE` (widget can accept keyboard focus).
pub const ATSPI_STATE_FOCUSABLE: u32 = 11;
/// AT-SPI state bit: `ATSPI_STATE_FOCUSED` (focused widget/window).
pub const ATSPI_STATE_FOCUSED: u32 = 12;
/// AT-SPI state bit: `ATSPI_STATE_ICONIFIED` (minimized window/frame).
pub const ATSPI_STATE_ICONIFIED: u32 = 15;
/// AT-SPI state bit: `ATSPI_STATE_SENSITIVE` (reacts to user interaction; NOT a password flag).
pub const ATSPI_STATE_SENSITIVE: u32 = 24;
/// AT-SPI role enum: `ATSPI_ROLE_PASSWORD_TEXT`.
pub const ATSPI_ROLE_PASSWORD_TEXT: u32 = 40;

const MAX_TEXT_CHARS: usize = 80;
const APPROX_NODE_OVERHEAD_BYTES: usize = 48;

#[cfg(target_os = "linux")]
const DBUS_CALL_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(target_os = "linux")]
const ATSPI_REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
#[cfg(target_os = "linux")]
const ATSPI_ROOT_PATH: &str = "/org/a11y/atspi/accessible/root";

fn strip_ax_prefix_ci(s: &str) -> &str {
    match s.get(..2) {
        Some(prefix) if prefix.eq_ignore_ascii_case("ax") => s.get(2..).unwrap_or(s),
        _ => s,
    }
}

/// Normalizes an AT-SPI role name (e.g. `"Push Button"` -> `"push-button"`).
#[must_use]
pub fn normalize_atspi_role(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for word in raw.split_whitespace() {
        if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        for ch in word.chars() {
            let mapped = if ch == '_' || ch == ' ' {
                '-'
            } else {
                ch.to_ascii_lowercase()
            };
            if mapped == '-' {
                if !out.is_empty() && !prev_dash {
                    out.push('-');
                    prev_dash = true;
                }
            } else {
                out.push(mapped);
                prev_dash = false;
            }
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Returns `true` if `role` represents a password or secure text field that must never be read.
#[must_use]
pub fn is_password_role(role: &str) -> bool {
    let normalized = normalize_atspi_role(role);
    let stripped = strip_ax_prefix_ci(&normalized);
    stripped == "password-text" || stripped == "securetextfield"
}

/// Returns `true` if `normalized_role` is an interactive or semantic UI element worth emitting.
#[must_use]
pub fn is_interesting_atspi_role(normalized_role: &str) -> bool {
    matches!(
        normalized_role,
        "push-button"
            | "push-button-menu"
            | "button"
            | "toggle-button"
            | "check-box"
            | "radio-button"
            | "switch"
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

/// Maps a numeric `AtspiRole` enum ID (`org.a11y.atspi.Accessible.GetRole`) to a canonical role name.
#[must_use]
pub fn atspi_role_name_from_id(role_id: u32) -> &'static str {
    match role_id {
        7 => "check-box",
        8 => "check-menu-item",
        11 => "combo-box",
        16 => "dialog",
        23 => "frame",
        26 => "icon",
        29 => "label",
        32 => "list-item",
        35 => "menu-item",
        37 => "page-tab",
        40 => "password-text",
        43 => "push-button",
        44 => "radio-button",
        45 => "radio-menu-item",
        51 => "slider",
        52 => "spin-button",
        61 => "text",
        62 => "toggle-button",
        79 => "entry",
        83 => "heading",
        88 => "link",
        91 => "tree-item",
        129 => "push-button-menu",
        130 => "switch",
        _ => "",
    }
}

/// Checks whether `state_bit` is set in the `org.a11y.atspi.Accessible.GetState` `au` bitmask.
#[must_use]
pub fn has_atspi_state(state_words: &[u32], state_bit: u32) -> bool {
    let word_idx = (state_bit / 32) as usize;
    let bit_idx = state_bit % 32;
    state_words
        .get(word_idx)
        .is_some_and(|word| (word & (1u32 << bit_idx)) != 0)
}

/// Returns `true` if the node state indicates a defunct or minimized subtree that should be skipped.
///
/// Note: `ATSPI_STATE_SENSITIVE` (bit 24) indicates an interactive control (not greyed out) and
/// is intentionally NOT treated as a password/secret indicator; AT-SPI2 encodes password fields
/// via `ATSPI_ROLE_PASSWORD_TEXT` (`"password text"` / `"password-text"`).
#[must_use]
pub fn should_skip_atspi_state(state_words: &[u32]) -> bool {
    has_atspi_state(state_words, ATSPI_STATE_DEFUNCT)
        || has_atspi_state(state_words, ATSPI_STATE_ICONIFIED)
}

/// Returns `true` if screen extents `(x, y, w, h)` represent a non-empty on-screen rectangle.
#[must_use]
pub const fn is_valid_bounds(x: i32, y: i32, w: i32, h: i32) -> bool {
    let _ = (x, y);
    w > 0 && h > 0
}

/// Formats an `org.a11y.atspi.Value.CurrentValue` float into compact human-readable text.
#[must_use]
pub fn format_atspi_value(val: f64) -> String {
    if !val.is_finite() {
        return String::new();
    }
    if val.abs() < 1e-9 {
        return "0".to_string();
    }
    if (val - val.round()).abs() < 1e-6 && val.abs() <= 9_007_199_254_740_992.0 {
        return format!("{val:.0}");
    }
    let formatted = format!("{val:.4}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

/// Sanitizes an AT-SPI D-Bus address string.
#[must_use]
pub fn sanitize_bus_address(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    Some(trimmed.to_string())
}

/// Returns `true` when `(bus_name, object_path)` is a non-null AT-SPI2 object reference.
#[must_use]
pub fn is_valid_atspi_ref(bus_name: &str, path: &str) -> bool {
    !bus_name.trim().is_empty() && path.starts_with('/') && path != "/org/a11y/atspi/null"
}

/// Converts raw AT-SPI node attributes into an [`A11yNode`], dropping secure/password fields
/// (matching `axp-cu-linux/src/a11y.rs` password redaction rules), empty labels, and zero-area bounds.
#[must_use]
pub fn build_atspi_node(
    role: &str,
    name: &str,
    text: &str,
    bounds: (i32, i32, i32, i32),
) -> Option<A11yNode> {
    build_atspi_node_with_states(role, name, text, bounds, &[])
}

/// Converts raw AT-SPI node attributes and `GetState` bitmask words into an [`A11yNode`].
#[must_use]
pub fn build_atspi_node_with_states(
    role: &str,
    name: &str,
    text: &str,
    bounds: (i32, i32, i32, i32),
    state_words: &[u32],
) -> Option<A11yNode> {
    let normalized_role = normalize_atspi_role(role);
    if normalized_role.is_empty()
        || is_password_role(&normalized_role)
        || !is_interesting_atspi_role(&normalized_role)
    {
        return None;
    }

    let (x, y, w, h) = bounds;
    if !is_valid_bounds(x, y, w, h) {
        return None;
    }

    let trimmed_name = name.trim();
    let trimmed_text = text.trim();
    if trimmed_name.is_empty() && trimmed_text.is_empty() {
        return None;
    }

    let clipped_name: String = trimmed_name.chars().take(MAX_TEXT_CHARS).collect();
    let clipped_text: String = if !trimmed_text.is_empty() && trimmed_text != trimmed_name {
        trimmed_text.chars().take(MAX_TEXT_CHARS).collect()
    } else {
        String::new()
    };

    Some(A11yNode {
        role: normalized_role,
        name: clipped_name,
        text: clipped_text,
        x,
        y,
        w,
        h,
        editable: has_atspi_state(state_words, ATSPI_STATE_EDITABLE),
        focused: has_atspi_state(state_words, ATSPI_STATE_FOCUSED),
    })
}

/// Builds a lookup table mapping normalized compact node IDs (`<8-hex>` or `<8-hex>-2`, ...)
/// to AT-SPI2 `(bus_name, object_path)` pairs, matching [`axp_cu_core::compact_a11y_snapshot`].
#[must_use]
pub fn build_node_ref_map(
    entries: &[(A11yNode, String, String)],
) -> HashMap<String, (String, String)> {
    let mut map = HashMap::with_capacity(entries.len());
    let mut interactive_counts: HashMap<String, usize> = HashMap::new();
    let mut other_counts: HashMap<String, usize> = HashMap::new();

    for (node, bus_name, object_path) in entries {
        if !is_valid_atspi_ref(bus_name, object_path) {
            continue;
        }
        if node.name.trim().is_empty() && node.text.trim().is_empty() {
            continue;
        }
        let base = stable_node_base_id(node);
        if is_interactive_role(&node.role) {
            let count = interactive_counts.entry(base.clone()).or_insert(0);
            *count = count.saturating_add(1);
            let id = if *count == 1 {
                base
            } else {
                format!("{base}-{count}")
            };
            map.insert(id, (bus_name.clone(), object_path.clone()));
        } else {
            let count = other_counts.entry(base.clone()).or_insert(0);
            *count = count.saturating_add(1);
            let id = if *count == 1 {
                base
            } else {
                format!("{base}-{count}")
            };
            map.entry(id)
                .or_insert_with(|| (bus_name.clone(), object_path.clone()));
        }
    }

    map
}

/// Bounded accumulator for building a pruned [`A11ySnapshot`].
#[derive(Debug)]
pub struct SnapshotBuilder {
    nodes: Vec<A11yNode>,
    total_bytes: usize,
    truncated: bool,
    max_nodes: usize,
    max_bytes: usize,
}

impl SnapshotBuilder {
    /// Creates a new builder bounded by `max_nodes` and `max_bytes`.
    #[must_use]
    pub fn new(max_nodes: usize, max_bytes: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(max_nodes.min(MAX_DBUS_VISITED_NODES)),
            total_bytes: 0,
            truncated: false,
            max_nodes,
            max_bytes,
        }
    }

    /// Attempts to append `node`. Returns `false` and marks `truncated = true` if limits are exceeded.
    pub fn push(&mut self, node: A11yNode) -> bool {
        let approx_bytes =
            node.role.len() + node.name.len() + node.text.len() + APPROX_NODE_OVERHEAD_BYTES;
        if self.nodes.len() >= self.max_nodes
            || self.total_bytes.saturating_add(approx_bytes) > self.max_bytes
        {
            self.truncated = true;
            return false;
        }
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.nodes.push(node);
        true
    }

    /// Marks the snapshot as truncated due to traversal/budget caps.
    pub fn mark_truncated(&mut self) {
        self.truncated = true;
    }

    /// Consumes the builder and returns the resulting [`A11ySnapshot`].
    #[must_use]
    pub fn finish(self) -> A11ySnapshot {
        A11ySnapshot {
            nodes: self.nodes,
            truncated: self.truncated,
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux_dbus::connect_atspi_bus;

#[cfg(target_os = "linux")]
mod linux_dbus {
    use std::collections::{HashMap, HashSet, VecDeque};

    use axp_cu_core::{A11ySnapshot, CuError, CuResult};
    use zbus::Connection;
    use zbus::connection::Builder;
    use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

    use super::{
        ATSPI_REGISTRY_BUS, ATSPI_ROOT_PATH, DBUS_CALL_TIMEOUT, DBUS_TOTAL_TIMEOUT,
        MAX_CHILDREN_PER_NODE, MAX_DBUS_DEPTH, MAX_DBUS_VISITED_NODES, MAX_DBUS_VISITED_PER_APP,
        SnapshotBuilder, atspi_role_name_from_id, build_atspi_node_with_states, format_atspi_value,
        has_atspi_state, is_password_role, is_valid_atspi_ref, is_valid_bounds,
        normalize_atspi_role, sanitize_bus_address, should_skip_atspi_state,
    };

    fn remaining_call_deadline(overall: tokio::time::Instant) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        if now >= overall {
            return None;
        }
        Some((now + DBUS_CALL_TIMEOUT).min(overall))
    }

    async fn dbus_call<B, R>(
        conn: &Connection,
        dest: &str,
        path: &str,
        iface: &str,
        method: &str,
        body: &B,
        deadline: tokio::time::Instant,
    ) -> Option<R>
    where
        B: serde::Serialize + DynamicType,
        R: serde::de::DeserializeOwned + Type,
    {
        let call_deadline = remaining_call_deadline(deadline)?;
        let msg = tokio::time::timeout_at(
            call_deadline,
            conn.call_method(Some(dest), path, Some(iface), method, body),
        )
        .await
        .ok()?
        .ok()?;
        msg.body().deserialize::<R>().ok()
    }

    pub(crate) async fn connect_atspi_bus(deadline: tokio::time::Instant) -> CuResult<Connection> {
        let addr = if let Some(env_addr) = std::env::var("AT_SPI_BUS_ADDRESS")
            .ok()
            .and_then(|s| sanitize_bus_address(&s))
        {
            env_addr
        } else {
            let session = tokio::time::timeout_at(deadline, Connection::session())
                .await
                .map_err(|_| CuError::Backend("D-Bus session connect timed out".to_string()))?
                .map_err(|e| CuError::Backend(format!("D-Bus session connect failed: {e}")))?;

            let reply = tokio::time::timeout_at(
                deadline,
                session.call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.a11y.Bus"),
                    "GetAddress",
                    &(),
                ),
            )
            .await
            .map_err(|_| CuError::Backend("org.a11y.Bus.GetAddress timed out".to_string()))?
            .map_err(|e| CuError::Backend(format!("org.a11y.Bus.GetAddress failed: {e}")))?;

            let raw_addr: String = reply
                .body()
                .deserialize()
                .map_err(|e| CuError::Protocol(format!("invalid AT-SPI bus address reply: {e}")))?;

            sanitize_bus_address(&raw_addr).ok_or_else(|| {
                CuError::Backend("org.a11y.Bus.GetAddress returned empty address".to_string())
            })?
        };

        let builder = Builder::address(addr.as_str())
            .map_err(|e| CuError::Backend(format!("invalid AT-SPI D-Bus address: {e}")))?
            .method_timeout(DBUS_CALL_TIMEOUT);

        tokio::time::timeout_at(deadline, builder.build())
            .await
            .map_err(|_| CuError::Backend("AT-SPI D-Bus connect timed out".to_string()))?
            .map_err(|e| CuError::Backend(format!("AT-SPI D-Bus connect failed: {e}")))
    }

    async fn fetch_role_name(
        conn: &Connection,
        dest: &str,
        path: &str,
        deadline: tokio::time::Instant,
    ) -> Option<String> {
        if let Some(role) = dbus_call::<_, String>(
            conn,
            dest,
            path,
            "org.a11y.atspi.Accessible",
            "GetRoleName",
            &(),
            deadline,
        )
        .await
        {
            let normalized = normalize_atspi_role(&role);
            if !normalized.is_empty() {
                return Some(normalized);
            }
        }

        if let Some(role_id) = dbus_call::<_, u32>(
            conn,
            dest,
            path,
            "org.a11y.atspi.Accessible",
            "GetRole",
            &(),
            deadline,
        )
        .await
        {
            let mapped = atspi_role_name_from_id(role_id);
            if !mapped.is_empty() {
                return Some(mapped.to_string());
            }
        }

        None
    }

    async fn fetch_string_prop(
        conn: &Connection,
        dest: &str,
        path: &str,
        iface: &str,
        prop: &str,
        deadline: tokio::time::Instant,
    ) -> String {
        let Some(val) = dbus_call::<_, OwnedValue>(
            conn,
            dest,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(iface, prop),
            deadline,
        )
        .await
        else {
            return String::new();
        };
        String::try_from(val).unwrap_or_default()
    }

    async fn fetch_value_text(
        conn: &Connection,
        dest: &str,
        path: &str,
        deadline: tokio::time::Instant,
    ) -> String {
        let Some(val) = dbus_call::<_, OwnedValue>(
            conn,
            dest,
            path,
            "org.freedesktop.DBus.Properties",
            "Get",
            &("org.a11y.atspi.Value", "CurrentValue"),
            deadline,
        )
        .await
        else {
            return String::new();
        };
        f64::try_from(val)
            .map(format_atspi_value)
            .unwrap_or_default()
    }

    pub async fn check_atspi_reachable() -> Result<String, String> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let source = if let Some(env_addr) = std::env::var("AT_SPI_BUS_ADDRESS")
            .ok()
            .and_then(|s| sanitize_bus_address(&s))
        {
            let builder = Builder::address(env_addr.as_str())
                .map_err(|e| format!("invalid AT_SPI_BUS_ADDRESS: {e}"))?
                .method_timeout(DBUS_CALL_TIMEOUT);
            let _conn = tokio::time::timeout_at(deadline, builder.build())
                .await
                .map_err(|_| "AT-SPI2 D-Bus connect timed out".to_string())?
                .map_err(|e| format!("AT-SPI2 D-Bus connect failed: {e}"))?;
            "AT_SPI_BUS_ADDRESS"
        } else {
            let session = tokio::time::timeout_at(deadline, Connection::session())
                .await
                .map_err(|_| "D-Bus session connect timed out".to_string())?
                .map_err(|e| format!("D-Bus session connect failed: {e}"))?;

            let reply = tokio::time::timeout_at(
                deadline,
                session.call_method(
                    Some("org.a11y.Bus"),
                    "/org/a11y/bus",
                    Some("org.a11y.Bus"),
                    "GetAddress",
                    &(),
                ),
            )
            .await
            .map_err(|_| "org.a11y.Bus.GetAddress timed out".to_string())?
            .map_err(|e| format!("org.a11y.Bus.GetAddress failed: {e}"))?;

            let raw_addr: String = reply
                .body()
                .deserialize()
                .map_err(|e| format!("invalid AT-SPI bus address reply: {e}"))?;

            let addr = sanitize_bus_address(&raw_addr)
                .ok_or_else(|| "org.a11y.Bus.GetAddress returned empty address".to_string())?;
            let builder = Builder::address(addr.as_str())
                .map_err(|e| format!("invalid AT-SPI D-Bus address: {e}"))?
                .method_timeout(DBUS_CALL_TIMEOUT);
            let _conn = tokio::time::timeout_at(deadline, builder.build())
                .await
                .map_err(|_| "AT-SPI2 D-Bus connect timed out".to_string())?
                .map_err(|e| format!("AT-SPI2 D-Bus connect failed: {e}"))?;
            "org.a11y.Bus"
        };

        Ok(format!("AT-SPI2 D-Bus reachable via {source}"))
    }

    pub async fn invoke_atspi_action(bus_name: &str, object_path: &str) -> CuResult<()> {
        if !is_valid_atspi_ref(bus_name, object_path) {
            return Err(CuError::InvalidInput(format!(
                "invalid AT-SPI2 object reference ({bus_name:?}, {object_path:?})"
            )));
        }
        let deadline = tokio::time::Instant::now() + DBUS_TOTAL_TIMEOUT;
        let conn = connect_atspi_bus(deadline).await?;
        let call_deadline = remaining_call_deadline(deadline)
            .ok_or_else(|| CuError::Backend("AT-SPI2 DoAction deadline expired".to_string()))?;

        let reply = tokio::time::timeout_at(
            call_deadline,
            conn.call_method(
                Some(bus_name),
                object_path,
                Some("org.a11y.atspi.Action"),
                "DoAction",
                &0i32,
            ),
        )
        .await
        .map_err(|_| CuError::Backend("AT-SPI2 Action.DoAction timed out".to_string()))?
        .map_err(|e| CuError::Backend(format!("AT-SPI2 Action.DoAction failed: {e}")))?;

        let ok: bool = reply
            .body()
            .deserialize()
            .map_err(|e| CuError::Protocol(format!("invalid AT-SPI2 DoAction reply: {e}")))?;
        if !ok {
            return Err(CuError::Backend(format!(
                "AT-SPI2 Action.DoAction(0) returned false for {bus_name}:{object_path}"
            )));
        }
        Ok(())
    }

    pub async fn set_atspi_text_contents(
        bus_name: &str,
        object_path: &str,
        text: &str,
    ) -> CuResult<()> {
        if !is_valid_atspi_ref(bus_name, object_path) {
            return Err(CuError::InvalidInput(format!(
                "invalid AT-SPI2 object reference ({bus_name:?}, {object_path:?})"
            )));
        }
        let deadline = tokio::time::Instant::now() + DBUS_TOTAL_TIMEOUT;
        let conn = connect_atspi_bus(deadline).await?;
        let call_deadline = remaining_call_deadline(deadline).ok_or_else(|| {
            CuError::Backend("AT-SPI2 SetTextContents deadline expired".to_string())
        })?;

        let reply = tokio::time::timeout_at(
            call_deadline,
            conn.call_method(
                Some(bus_name),
                object_path,
                Some("org.a11y.atspi.EditableText"),
                "SetTextContents",
                &text,
            ),
        )
        .await
        .map_err(|_| {
            CuError::Backend("AT-SPI2 EditableText.SetTextContents timed out".to_string())
        })?
        .map_err(|e| {
            CuError::Backend(format!("AT-SPI2 EditableText.SetTextContents failed: {e}"))
        })?;

        let ok: bool = reply.body().deserialize().map_err(|e| {
            CuError::Protocol(format!("invalid AT-SPI2 SetTextContents reply: {e}"))
        })?;
        if !ok {
            return Err(CuError::Backend(format!(
                "AT-SPI2 EditableText.SetTextContents returned false for {bus_name}:{object_path}"
            )));
        }
        Ok(())
    }

    pub async fn read_a11y_dbus_with_limits(
        max_nodes: usize,
        max_bytes: usize,
    ) -> CuResult<A11ySnapshot> {
        let (snapshot, _) = read_a11y_dbus_with_refs(max_nodes, max_bytes).await?;
        Ok(snapshot)
    }

    pub async fn read_a11y_dbus_with_refs(
        max_nodes: usize,
        max_bytes: usize,
    ) -> CuResult<(A11ySnapshot, HashMap<String, (String, String)>)> {
        let deadline = tokio::time::Instant::now() + DBUS_TOTAL_TIMEOUT;
        let conn = connect_atspi_bus(deadline).await?;

        let root_children_msg = tokio::time::timeout_at(
            deadline,
            conn.call_method(
                Some(ATSPI_REGISTRY_BUS),
                ATSPI_ROOT_PATH,
                Some("org.a11y.atspi.Accessible"),
                "GetChildren",
                &(),
            ),
        )
        .await
        .map_err(|_| CuError::Backend("AT-SPI2 registry GetChildren timed out".to_string()))?
        .map_err(|e| CuError::Backend(format!("AT-SPI2 registry GetChildren failed: {e}")))?;

        let root_children: Vec<(String, OwnedObjectPath)> = root_children_msg
            .body()
            .deserialize()
            .map_err(|e| CuError::Protocol(format!("invalid AT-SPI2 root children: {e}")))?;

        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        let mut active_apps: Vec<(String, String)> = Vec::new();
        let mut other_apps: Vec<(String, String)> = Vec::new();

        for (bus, path) in root_children {
            let path_str = path.as_str().to_string();
            if is_valid_atspi_ref(&bus, &path_str) && seen.insert((bus.clone(), path_str.clone())) {
                let is_prioritized = if let Some(state) = dbus_call::<_, Vec<u32>>(
                    &conn,
                    &bus,
                    &path_str,
                    "org.a11y.atspi.Accessible",
                    "GetState",
                    &(),
                    deadline,
                )
                .await
                {
                    has_atspi_state(&state, super::ATSPI_STATE_ACTIVE)
                        || has_atspi_state(&state, super::ATSPI_STATE_FOCUSED)
                } else {
                    false
                };

                if is_prioritized {
                    active_apps.push((bus, path_str));
                } else {
                    other_apps.push((bus, path_str));
                }
            }
        }

        for (bus, path_str) in active_apps.into_iter().chain(other_apps) {
            queue.push_back((bus, path_str, 0));
        }

        let mut builder = SnapshotBuilder::new(max_nodes, max_bytes);
        let mut tracked_refs: Vec<(axp_cu_core::A11yNode, String, String)> = Vec::new();
        let mut visited: usize = 0;
        let mut app_visited: HashMap<String, usize> = HashMap::new();

        while let Some((dest, path, depth)) = queue.pop_front() {
            if visited >= MAX_DBUS_VISITED_NODES || tokio::time::Instant::now() >= deadline {
                builder.mark_truncated();
                break;
            }
            if depth > MAX_DBUS_DEPTH {
                continue;
            }
            let app_count = app_visited.entry(dest.clone()).or_insert(0);
            if *app_count >= MAX_DBUS_VISITED_PER_APP {
                builder.mark_truncated();
                continue;
            }
            *app_count += 1;
            visited += 1;

            // SECURITY: Inspect role first; immediately skip password/secure nodes before
            // querying Name, Text, Value, Extents, or Children.
            let role = fetch_role_name(&conn, &dest, &path, deadline)
                .await
                .unwrap_or_default();
            if is_password_role(&role) {
                continue;
            }

            let state_words = dbus_call::<_, Vec<u32>>(
                &conn,
                &dest,
                &path,
                "org.a11y.atspi.Accessible",
                "GetState",
                &(),
                deadline,
            )
            .await
            .unwrap_or_default();
            if !state_words.is_empty() && should_skip_atspi_state(&state_words) {
                continue;
            }

            if !role.is_empty() && super::is_interesting_atspi_role(&role) {
                let name = fetch_string_prop(
                    &conn,
                    &dest,
                    &path,
                    "org.a11y.atspi.Accessible",
                    "Name",
                    deadline,
                )
                .await;

                if let Some(bounds) = dbus_call::<_, (i32, i32, i32, i32)>(
                    &conn,
                    &dest,
                    &path,
                    "org.a11y.atspi.Component",
                    "GetExtents",
                    &0u32,
                    deadline,
                )
                .await
                    && is_valid_bounds(bounds.0, bounds.1, bounds.2, bounds.3)
                {
                    let mut text = if role != "frame" && role != "dialog" {
                        dbus_call::<_, String>(
                            &conn,
                            &dest,
                            &path,
                            "org.a11y.atspi.Text",
                            "GetText",
                            &(0i32, 256i32),
                            deadline,
                        )
                        .await
                        .unwrap_or_default()
                    } else {
                        String::new()
                    };

                    if text.trim().is_empty() && matches!(role.as_str(), "slider" | "spin-button") {
                        text = fetch_value_text(&conn, &dest, &path, deadline).await;
                    }

                    if let Some(node) =
                        build_atspi_node_with_states(&role, &name, &text, bounds, &state_words)
                    {
                        if !builder.push(node.clone()) {
                            break;
                        }
                        tracked_refs.push((node, dest.clone(), path.clone()));
                    }
                }
            }

            if depth < MAX_DBUS_DEPTH
                && visited + queue.len() < MAX_DBUS_VISITED_NODES
                && let Some(children) = dbus_call::<_, Vec<(String, OwnedObjectPath)>>(
                    &conn,
                    &dest,
                    &path,
                    "org.a11y.atspi.Accessible",
                    "GetChildren",
                    &(),
                    deadline,
                )
                .await
            {
                if children.len() > MAX_CHILDREN_PER_NODE {
                    builder.mark_truncated();
                }
                for (child_bus, child_path) in children.into_iter().take(MAX_CHILDREN_PER_NODE) {
                    if visited + queue.len() >= MAX_DBUS_VISITED_NODES {
                        builder.mark_truncated();
                        break;
                    }
                    let child_path_str = child_path.as_str().to_string();
                    if is_valid_atspi_ref(&child_bus, &child_path_str)
                        && seen.insert((child_bus.clone(), child_path_str.clone()))
                    {
                        queue.push_back((child_bus, child_path_str, depth + 1));
                    }
                }
            }
        }

        let snapshot = builder.finish();
        let ref_map = super::build_node_ref_map(&tracked_refs);
        Ok((snapshot, ref_map))
    }

    fn bounds_overlap_score(candidate: (i32, i32, i32, i32), target: axp_cu_core::Rect) -> i64 {
        let (cx, cy, cw, ch) = candidate;
        if cw <= 0 || ch <= 0 || target.width == 0 || target.height == 0 {
            return 0;
        }
        let x0 = i64::from(cx).max(i64::from(target.x));
        let y0 = i64::from(cy).max(i64::from(target.y));
        let x1 = (i64::from(cx) + i64::from(cw)).min(i64::from(target.x) + i64::from(target.width));
        let y1 =
            (i64::from(cy) + i64::from(ch)).min(i64::from(target.y) + i64::from(target.height));
        if x1 > x0 && y1 > y0 {
            (x1 - x0) * (y1 - y0)
        } else {
            0
        }
    }

    fn score_window_candidate(
        candidate_title: &str,
        candidate_bounds: Option<(i32, i32, i32, i32)>,
        target: &axp_cu_core::WindowInfo,
    ) -> (u8, i64) {
        let title_rank = if !target.title.is_empty() && candidate_title == target.title {
            2
        } else if !target.title.is_empty() && candidate_title.eq_ignore_ascii_case(&target.title) {
            1
        } else {
            0
        };
        let overlap = match (candidate_bounds, target.bounds) {
            (Some(cb), Some(tb)) => bounds_overlap_score(cb, tb),
            _ => 0,
        };
        (title_rank, overlap)
    }

    pub async fn read_a11y_dbus_for_window_with_refs(
        target: &axp_cu_core::WindowInfo,
        max_nodes: usize,
        max_bytes: usize,
    ) -> CuResult<(A11ySnapshot, HashMap<String, (String, String)>)> {
        let deadline = tokio::time::Instant::now() + DBUS_TOTAL_TIMEOUT;
        let conn = connect_atspi_bus(deadline).await?;

        let root_children_msg = tokio::time::timeout_at(
            deadline,
            conn.call_method(
                Some(ATSPI_REGISTRY_BUS),
                ATSPI_ROOT_PATH,
                Some("org.a11y.atspi.Accessible"),
                "GetChildren",
                &(),
            ),
        )
        .await
        .map_err(|_| CuError::Backend("AT-SPI2 registry GetChildren timed out".to_string()))?
        .map_err(|e| CuError::Backend(format!("AT-SPI2 registry GetChildren failed: {e}")))?;

        let root_children: Vec<(String, OwnedObjectPath)> = root_children_msg
            .body()
            .deserialize()
            .map_err(|e| CuError::Protocol(format!("invalid AT-SPI2 root children: {e}")))?;

        let mut all_apps: Vec<(String, String)> = Vec::new();
        let mut pid_apps: Vec<(String, String)> = Vec::new();
        let mut seen_apps: HashSet<(String, String)> = HashSet::new();

        for (bus, path) in root_children {
            let path_str = path.as_str().to_string();
            if !is_valid_atspi_ref(&bus, &path_str)
                || !seen_apps.insert((bus.clone(), path_str.clone()))
            {
                continue;
            }
            if let Some(target_pid) = target.pid
                && let Some(app_pid) = dbus_call::<_, u32>(
                    &conn,
                    "org.freedesktop.DBus",
                    "/org/freedesktop/DBus",
                    "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID",
                    &(&bus,),
                    deadline,
                )
                .await
                && app_pid == target_pid
            {
                pid_apps.push((bus.clone(), path_str.clone()));
            }
            all_apps.push((bus, path_str));
        }

        // Fall back to scanning all apps if none matches PID (e.g., Flatpak PID namespace).
        let candidate_apps = if !pid_apps.is_empty() {
            pid_apps
        } else {
            all_apps
        };

        let mut best_window: Option<((u8, i64), String, String)> = None;
        for (app_bus, app_path) in candidate_apps {
            let Some(children) = dbus_call::<_, Vec<(String, OwnedObjectPath)>>(
                &conn,
                &app_bus,
                &app_path,
                "org.a11y.atspi.Accessible",
                "GetChildren",
                &(),
                deadline,
            )
            .await
            else {
                continue;
            };
            for (child_bus, child_path) in children.into_iter().take(MAX_CHILDREN_PER_NODE) {
                let child_path_str = child_path.as_str().to_string();
                if !is_valid_atspi_ref(&child_bus, &child_path_str) {
                    continue;
                }
                let role = fetch_role_name(&conn, &child_bus, &child_path_str, deadline)
                    .await
                    .unwrap_or_default();
                if !matches!(role.as_str(), "frame" | "dialog" | "window") {
                    continue;
                }
                let name = fetch_string_prop(
                    &conn,
                    &child_bus,
                    &child_path_str,
                    "org.a11y.atspi.Accessible",
                    "Name",
                    deadline,
                )
                .await;
                let bounds = dbus_call::<_, (i32, i32, i32, i32)>(
                    &conn,
                    &child_bus,
                    &child_path_str,
                    "org.a11y.atspi.Component",
                    "GetExtents",
                    &0u32,
                    deadline,
                )
                .await;
                let score = score_window_candidate(&name, bounds, target);
                if score == (0, 0) {
                    continue;
                }
                let replace = match &best_window {
                    None => true,
                    Some((prev_score, _, _)) => score > *prev_score,
                };
                if replace {
                    best_window = Some((score, child_bus, child_path_str));
                }
            }
        }

        let Some((_, root_bus, root_path)) = best_window else {
            return Err(CuError::Backend(format!(
                "no accessibility tree found for window {:?}",
                target.window_id.as_deref().unwrap_or(&target.title)
            )));
        };

        let mut queue: VecDeque<(String, String, usize)> = VecDeque::new();
        let mut seen: HashSet<(String, String)> = HashSet::new();
        seen.insert((root_bus.clone(), root_path.clone()));
        queue.push_back((root_bus, root_path, 0));

        let mut builder = SnapshotBuilder::new(max_nodes, max_bytes);
        let mut tracked_refs: Vec<(axp_cu_core::A11yNode, String, String)> = Vec::new();
        let mut visited: usize = 0;
        let mut app_visited: HashMap<String, usize> = HashMap::new();

        while let Some((dest, path, depth)) = queue.pop_front() {
            if visited >= MAX_DBUS_VISITED_NODES || tokio::time::Instant::now() >= deadline {
                builder.mark_truncated();
                break;
            }
            if depth > MAX_DBUS_DEPTH {
                continue;
            }
            let app_count = app_visited.entry(dest.clone()).or_insert(0);
            if *app_count >= MAX_DBUS_VISITED_PER_APP {
                builder.mark_truncated();
                continue;
            }
            *app_count += 1;
            visited += 1;

            let role = fetch_role_name(&conn, &dest, &path, deadline)
                .await
                .unwrap_or_default();
            if is_password_role(&role) {
                continue;
            }

            let state_words = dbus_call::<_, Vec<u32>>(
                &conn,
                &dest,
                &path,
                "org.a11y.atspi.Accessible",
                "GetState",
                &(),
                deadline,
            )
            .await
            .unwrap_or_default();
            if !state_words.is_empty() && should_skip_atspi_state(&state_words) {
                continue;
            }

            if !role.is_empty() && super::is_interesting_atspi_role(&role) {
                let name = fetch_string_prop(
                    &conn,
                    &dest,
                    &path,
                    "org.a11y.atspi.Accessible",
                    "Name",
                    deadline,
                )
                .await;

                if let Some(bounds) = dbus_call::<_, (i32, i32, i32, i32)>(
                    &conn,
                    &dest,
                    &path,
                    "org.a11y.atspi.Component",
                    "GetExtents",
                    &0u32,
                    deadline,
                )
                .await
                    && is_valid_bounds(bounds.0, bounds.1, bounds.2, bounds.3)
                {
                    let mut text = if role != "frame" && role != "dialog" {
                        dbus_call::<_, String>(
                            &conn,
                            &dest,
                            &path,
                            "org.a11y.atspi.Text",
                            "GetText",
                            &(0i32, 256i32),
                            deadline,
                        )
                        .await
                        .unwrap_or_default()
                    } else {
                        String::new()
                    };

                    if text.trim().is_empty() && matches!(role.as_str(), "slider" | "spin-button") {
                        text = fetch_value_text(&conn, &dest, &path, deadline).await;
                    }

                    if let Some(node) =
                        build_atspi_node_with_states(&role, &name, &text, bounds, &state_words)
                    {
                        if !builder.push(node.clone()) {
                            break;
                        }
                        tracked_refs.push((node, dest.clone(), path.clone()));
                    }
                }
            }

            if depth < MAX_DBUS_DEPTH
                && visited + queue.len() < MAX_DBUS_VISITED_NODES
                && let Some(children) = dbus_call::<_, Vec<(String, OwnedObjectPath)>>(
                    &conn,
                    &dest,
                    &path,
                    "org.a11y.atspi.Accessible",
                    "GetChildren",
                    &(),
                    deadline,
                )
                .await
            {
                if children.len() > MAX_CHILDREN_PER_NODE {
                    builder.mark_truncated();
                }
                for (child_bus, child_path) in children.into_iter().take(MAX_CHILDREN_PER_NODE) {
                    if visited + queue.len() >= MAX_DBUS_VISITED_NODES {
                        builder.mark_truncated();
                        break;
                    }
                    let child_path_str = child_path.as_str().to_string();
                    if is_valid_atspi_ref(&child_bus, &child_path_str)
                        && seen.insert((child_bus.clone(), child_path_str.clone()))
                    {
                        queue.push_back((child_bus, child_path_str, depth + 1));
                    }
                }
            }
        }

        let snapshot = builder.finish();
        let ref_map = super::build_node_ref_map(&tracked_refs);
        Ok((snapshot, ref_map))
    }
}

/// Reads the live AT-SPI2 accessibility tree directly over D-Bus without Python/GI dependencies.
#[cfg(target_os = "linux")]
pub async fn read_a11y_dbus() -> axp_cu_core::CuResult<A11ySnapshot> {
    linux_dbus::read_a11y_dbus_with_limits(DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES).await
}

#[cfg(target_os = "linux")]
pub(crate) async fn read_a11y_dbus_with_node_refs()
-> axp_cu_core::CuResult<(A11ySnapshot, HashMap<String, (String, String)>)> {
    linux_dbus::read_a11y_dbus_with_refs(DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES).await
}

#[cfg(target_os = "linux")]
pub(crate) async fn read_a11y_dbus_for_window_with_node_refs(
    target: &axp_cu_core::WindowInfo,
) -> axp_cu_core::CuResult<(A11ySnapshot, HashMap<String, (String, String)>)> {
    linux_dbus::read_a11y_dbus_for_window_with_refs(
        target,
        DEFAULT_MAX_A11Y_NODES,
        DEFAULT_MAX_A11Y_BYTES,
    )
    .await
}

#[cfg(target_os = "linux")]
pub(crate) async fn check_atspi_reachable() -> Result<String, String> {
    linux_dbus::check_atspi_reachable().await
}

#[cfg(target_os = "linux")]
pub(crate) async fn invoke_atspi_action(
    bus_name: &str,
    object_path: &str,
) -> axp_cu_core::CuResult<()> {
    linux_dbus::invoke_atspi_action(bus_name, object_path).await
}

#[cfg(target_os = "linux")]
pub(crate) async fn set_atspi_text_contents(
    bus_name: &str,
    object_path: &str,
    text: &str,
) -> axp_cu_core::CuResult<()> {
    linux_dbus::set_atspi_text_contents(bus_name, object_path, text).await
}

/// Reads the live AT-SPI2 accessibility tree over D-Bus (unavailable off Linux).
#[cfg(not(target_os = "linux"))]
pub async fn read_a11y_dbus() -> axp_cu_core::CuResult<A11ySnapshot> {
    let _ = (DEFAULT_MAX_A11Y_NODES, DEFAULT_MAX_A11Y_BYTES);
    Err(axp_cu_core::CuError::Backend(
        "AT-SPI2 D-Bus reader is only supported on Linux".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_roles_consistently() {
        assert_eq!(normalize_atspi_role("push button"), "push-button");
        assert_eq!(normalize_atspi_role("  Push   Button "), "push-button");
        assert_eq!(normalize_atspi_role("password_text"), "password-text");
        assert_eq!(normalize_atspi_role("Password Text"), "password-text");
        assert_eq!(normalize_atspi_role("check menu item"), "check-menu-item");
        assert_eq!(normalize_atspi_role(""), "");
    }

    #[test]
    fn detects_password_roles_case_insensitively() {
        assert!(is_password_role("password text"));
        assert!(is_password_role("password-text"));
        assert!(is_password_role("password_text"));
        assert!(is_password_role("Password Text"));
        assert!(is_password_role("  PASSWORD   TEXT \t "));
        assert!(is_password_role("AXSecureTextField"));
        assert!(is_password_role("securetextfield"));

        assert!(!is_password_role("text"));
        assert!(!is_password_role("entry"));
        assert!(!is_password_role("push-button"));
    }

    #[test]
    fn build_atspi_node_strips_password_fields_and_validates_bounds() {
        assert!(
            build_atspi_node("password text", "Password", "hunter2", (10, 20, 200, 30)).is_none()
        );
        assert!(build_atspi_node("password-text", "PIN", "1234", (10, 20, 200, 30)).is_none());
        assert!(build_atspi_node("Password Text", "Secret", "abc", (10, 20, 200, 30)).is_none());

        assert!(build_atspi_node("push button", "Hidden", "", (0, 0, 0, 20)).is_none());
        assert!(build_atspi_node("push button", "Neg", "", (0, 0, -10, 20)).is_none());
        assert!(build_atspi_node("push button", "   ", "", (10, 20, 80, 30)).is_none());
        assert!(build_atspi_node("panel", "Container", "", (0, 0, 500, 500)).is_none());

        let btn = build_atspi_node("Push Button", "Submit", "Submit", (-100, 50, 90, 32))
            .expect("valid negative-monitor button");
        assert_eq!(btn.role, "push-button");
        assert_eq!(btn.name, "Submit");
        assert_eq!(btn.text, "");
        assert_eq!((btn.x, btn.y, btn.w, btn.h), (-100, 50, 90, 32));

        let entry = build_atspi_node("entry", "Search", "rust dbus", (10, 60, 200, 28))
            .expect("valid entry");
        assert_eq!(entry.role, "entry");
        assert_eq!(entry.text, "rust dbus");
    }

    #[test]
    fn checks_atspi_state_bits_without_misclassifying_sensitive() {
        // ATSPI_STATE_SENSITIVE (bit 24) is normal interactivity, NOT defunct/iconified/password.
        let interactive_states = [1u32 << ATSPI_STATE_SENSITIVE];
        assert!(has_atspi_state(&interactive_states, ATSPI_STATE_SENSITIVE));
        assert!(!should_skip_atspi_state(&interactive_states));

        let defunct_states = [1u32 << ATSPI_STATE_DEFUNCT];
        assert!(should_skip_atspi_state(&defunct_states));

        let iconified_states = [1u32 << ATSPI_STATE_ICONIFIED];
        assert!(should_skip_atspi_state(&iconified_states));

        // Bit >= 32 lives in word[1]
        let high_bit_states = [0u32, 1u32 << (43 - 32)];
        assert!(has_atspi_state(&high_bit_states, 43));
        assert!(!has_atspi_state(&high_bit_states, 42));
    }

    #[test]
    fn maps_atspi_role_ids_including_password() {
        assert_eq!(
            atspi_role_name_from_id(ATSPI_ROLE_PASSWORD_TEXT),
            "password-text"
        );
        assert!(is_password_role(atspi_role_name_from_id(
            ATSPI_ROLE_PASSWORD_TEXT
        )));
        assert_eq!(atspi_role_name_from_id(43), "push-button");
        assert_eq!(atspi_role_name_from_id(79), "entry");
        assert_eq!(atspi_role_name_from_id(9999), "");
    }

    #[test]
    fn formats_value_and_clips_long_text() {
        assert_eq!(format_atspi_value(42.0), "42");
        assert_eq!(format_atspi_value(-0.0), "0");
        assert_eq!(format_atspi_value(0.75), "0.75");
        assert_eq!(format_atspi_value(f64::NAN), "");
        assert_eq!(format_atspi_value(f64::INFINITY), "");

        let long_text = "x".repeat(120);
        let node = build_atspi_node("text", "Body", &long_text, (0, 0, 100, 40)).unwrap();
        assert_eq!(node.text.chars().count(), MAX_TEXT_CHARS);
    }

    #[test]
    fn snapshot_builder_enforces_node_and_byte_budgets() {
        let mut by_nodes = SnapshotBuilder::new(2, 10_000);
        for i in 0..3 {
            let n = build_atspi_node("push-button", &format!("B{i}"), "", (0, 0, 40, 20)).unwrap();
            if !by_nodes.push(n) {
                break;
            }
        }
        let snap = by_nodes.finish();
        assert!(snap.truncated);
        assert_eq!(snap.nodes.len(), 2);

        let mut by_bytes = SnapshotBuilder::new(100, 70);
        for i in 0..5 {
            let n =
                build_atspi_node("push-button", &format!("Button{i}"), "", (0, 0, 40, 20)).unwrap();
            if !by_bytes.push(n) {
                break;
            }
        }
        let snap_bytes = by_bytes.finish();
        assert!(snap_bytes.truncated);
        assert_eq!(snap_bytes.nodes.len(), 1);
    }

    #[test]
    fn validates_bus_address_and_atspi_refs() {
        assert_eq!(
            sanitize_bus_address("  unix:path=/run/user/1000/at-spi/bus_0  ").as_deref(),
            Some("unix:path=/run/user/1000/at-spi/bus_0")
        );
        assert!(sanitize_bus_address("   ").is_none());
        assert!(sanitize_bus_address("unix:path=/tmp/a\0b").is_none());

        assert!(is_valid_atspi_ref(":1.42", "/org/a11y/atspi/accessible/1"));
        assert!(!is_valid_atspi_ref("", "/org/a11y/atspi/accessible/1"));
        assert!(!is_valid_atspi_ref(":1.42", "/org/a11y/atspi/null"));
        assert!(!is_valid_atspi_ref(":1.42", "relative/path"));
    }

    #[test]
    fn traversal_caps_and_mark_truncated() {
        assert_eq!(MAX_DBUS_VISITED_NODES, 2048);
        assert_eq!(MAX_DBUS_VISITED_PER_APP, 512);
        assert_eq!(MAX_CHILDREN_PER_NODE, 64);

        let mut builder = SnapshotBuilder::new(100, 10_000);
        builder.push(build_atspi_node("push-button", "OK", "", (0, 0, 40, 20)).unwrap());
        builder.mark_truncated();
        let snap = builder.finish();
        assert!(snap.truncated);
        assert_eq!(snap.nodes.len(), 1);

        let active_words = [1u32 << ATSPI_STATE_ACTIVE];
        assert!(has_atspi_state(&active_words, ATSPI_STATE_ACTIVE));
        assert!(!has_atspi_state(&active_words, ATSPI_STATE_FOCUSED));

        let focused_words = [1u32 << ATSPI_STATE_FOCUSED];
        assert!(has_atspi_state(&focused_words, ATSPI_STATE_FOCUSED));
    }

    #[test]
    fn build_node_ref_map_matches_compact_a11y_snapshot_and_collisions() {
        let n1 = build_atspi_node("push-button", "OK", "", (10, 20, 60, 24)).unwrap();
        let n2 = build_atspi_node("push-button", "OK", "", (12, 22, 60, 24)).unwrap();
        let n3 = build_atspi_node("label", "Status", "", (10, 80, 120, 20)).unwrap();
        let n4 = build_atspi_node("entry", "Search", "abc", (20, 100, 200, 28)).unwrap();

        let entries = vec![
            (
                n1.clone(),
                ":1.10".to_string(),
                "/org/a11y/atspi/accessible/1".to_string(),
            ),
            (
                n2.clone(),
                ":1.10".to_string(),
                "/org/a11y/atspi/accessible/2".to_string(),
            ),
            (
                n3.clone(),
                ":1.10".to_string(),
                "/org/a11y/atspi/accessible/3".to_string(),
            ),
            (
                n4.clone(),
                ":1.11".to_string(),
                "/org/a11y/atspi/accessible/4".to_string(),
            ),
            (
                n1.clone(),
                "".to_string(),
                "/org/a11y/atspi/null".to_string(),
            ),
        ];

        let map = build_node_ref_map(&entries);
        let snap = A11ySnapshot {
            nodes: vec![n1, n2, n3, n4],
            truncated: false,
        };
        let compact = axp_cu_core::compact_a11y_snapshot(&snap, axp_cu_core::A11yFilter::default());
        assert_eq!(compact.nodes.len(), 3);
        assert_eq!(
            map.get(&compact.nodes[0].id),
            Some(&(
                ":1.10".to_string(),
                "/org/a11y/atspi/accessible/1".to_string()
            ))
        );
        assert_eq!(
            map.get(&compact.nodes[1].id),
            Some(&(
                ":1.10".to_string(),
                "/org/a11y/atspi/accessible/2".to_string()
            ))
        );
        assert!(compact.nodes[1].id.ends_with("-2"));
        assert_eq!(
            map.get(&compact.nodes[2].id),
            Some(&(
                ":1.11".to_string(),
                "/org/a11y/atspi/accessible/4".to_string()
            ))
        );
    }

    #[test]
    fn build_atspi_node_with_states_maps_editable_and_focused_bits() {
        let focusable_only = [1u32 << ATSPI_STATE_FOCUSABLE];
        let n_focusable =
            build_atspi_node_with_states("push-button", "OK", "", (0, 0, 40, 20), &focusable_only)
                .expect("focusable button");
        assert!(!n_focusable.editable);
        assert!(!n_focusable.focused);

        let editable_and_focused = [(1u32 << ATSPI_STATE_EDITABLE) | (1u32 << ATSPI_STATE_FOCUSED)];
        let n_edit = build_atspi_node_with_states(
            "entry",
            "Search",
            "hello",
            (0, 0, 100, 24),
            &editable_and_focused,
        )
        .expect("editable focused entry");
        assert!(n_edit.editable);
        assert!(n_edit.focused);
    }
}
