//! Native macOS Accessibility (`AXUIElement`) tree reader, actions, and event push.
//!
//! Pure role redaction, node-ID mapping, and focus-transition helpers compile on all
//! targets so unit tests run everywhere; `accessibility-ng` IPC is gated on
//! `target_os = "macos"`.

use std::collections::HashMap;

use axp_cu_core::{A11yEvent, A11yEventKind, A11yNode, is_interactive_role, stable_node_base_id};

use crate::a11y::{DEFAULT_MAX_A11Y_BYTES, DEFAULT_MAX_A11Y_NODES};

/// Maximum number of accessibility nodes emitted per native macOS snapshot.
pub const MAX_A11Y_NODES: usize = DEFAULT_MAX_A11Y_NODES;
/// Maximum approximate serialized byte budget per native macOS snapshot.
pub const MAX_BYTES: usize = DEFAULT_MAX_A11Y_BYTES;
/// Maximum BFS traversal depth from an application's window/root element.
pub const MAX_DEPTH: usize = 12;

/// Returns `true` when either `AXRole` or `AXSubrole` identifies a password or secure text field.
#[must_use]
pub fn is_sensitive_macos_role(role: &str, subrole: Option<&str>) -> bool {
    fn matches_sensitive(raw: &str) -> bool {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return false;
        }
        lower.contains("securetextfield")
            || lower.contains("axsecuretextfield")
            || lower.contains("password")
    }

    matches_sensitive(role) || subrole.is_some_and(matches_sensitive)
}

/// Returns `true` when `role` is an editable macOS accessibility role.
#[must_use]
pub fn is_editable_macos_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

/// Builds a lookup table mapping normalized compact node IDs (`<8-hex>` or `<8-hex>-2`, ...)
/// to backend element handles, matching [`axp_cu_core::compact_a11y_snapshot`] and
/// `axp-cu-linux`'s `build_node_ref_map`.
#[must_use]
pub fn build_node_ref_map<T: Clone>(entries: &[(A11yNode, T)]) -> HashMap<String, T> {
    let mut map = HashMap::with_capacity(entries.len());
    let mut interactive_counts: HashMap<String, usize> = HashMap::new();
    let mut other_counts: HashMap<String, usize> = HashMap::new();

    for (node, handle) in entries {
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
            map.insert(id, handle.clone());
        } else {
            let count = other_counts.entry(base.clone()).or_insert(0);
            *count = count.saturating_add(1);
            let id = if *count == 1 {
                base
            } else {
                format!("{base}-{count}")
            };
            map.entry(id).or_insert_with(|| handle.clone());
        }
    }

    map
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const fn is_stale_ax_error_code(code: i32) -> bool {
    // kAXErrorInvalidUIElement (-25202) and kAXErrorCannotComplete (-25204).
    matches!(code, -25202 | -25204)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) const fn is_unsupported_ax_error_code(code: i32) -> bool {
    // kAXErrorAttributeUnsupported (-25205), kAXErrorActionUnsupported (-25206),
    // kAXErrorNotImplemented (-25208).
    matches!(code, -25205 | -25206 | -25208)
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) struct FocusSnapshot {
    pub app_pid: Option<i32>,
    pub app_name: Option<String>,
    pub window_title: Option<String>,
    pub element_role: Option<String>,
    pub element_title: Option<String>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn classify_focus_transition(
    prev: Option<&FocusSnapshot>,
    curr: &FocusSnapshot,
) -> Option<A11yEventKind> {
    let prev = prev?;
    if prev.app_pid != curr.app_pid || prev.window_title != curr.window_title {
        return Some(A11yEventKind::WindowActivated);
    }
    if prev.element_role != curr.element_role || prev.element_title != curr.element_title {
        return Some(A11yEventKind::FocusChanged);
    }
    None
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn build_a11y_event(
    kind: A11yEventKind,
    curr: &FocusSnapshot,
    timestamp_ms: u64,
) -> A11yEvent {
    let detail = match kind {
        A11yEventKind::WindowActivated => curr.window_title.clone(),
        A11yEventKind::FocusChanged => match (&curr.element_role, &curr.element_title) {
            (Some(role), Some(title)) if !title.is_empty() => Some(format!("{role}:{title}")),
            (Some(role), _) => Some(role.clone()),
            (None, Some(title)) if !title.is_empty() => Some(title.clone()),
            _ => None,
        },
        A11yEventKind::TreeChanged | A11yEventKind::StateChanged => None,
    };

    A11yEvent {
        kind,
        timestamp_ms,
        app_name: curr.app_name.clone(),
        detail,
    }
}

#[cfg(target_os = "macos")]
mod macos_native {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Condvar, Mutex, RwLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use accessibility_ng::{AXAttribute, AXUIElement, AXUIElementAttributes, Error as AxError};
    use axp_cu_core::{
        A11yEvent, A11yEventSubscription, A11yNode, A11ySnapshot, CuError, CuResult,
        normalize_a11y_node_id,
    };
    use core_foundation_09::base::{CFType, TCFType};
    use core_foundation_09::boolean::CFBoolean;
    use core_foundation_09::number::CFNumber;
    use core_foundation_09::string::CFString;
    use core_graphics_types_01::geometry::{CGPoint, CGSize};
    use macos_accessibility_client::accessibility::application_is_trusted;
    use tokio::sync::mpsc;

    use super::{
        FocusSnapshot, MAX_A11Y_NODES, MAX_BYTES, MAX_DEPTH, build_a11y_event, build_node_ref_map,
        classify_focus_transition, is_editable_macos_role, is_sensitive_macos_role,
        is_stale_ax_error_code, is_unsupported_ax_error_code,
    };
    use crate::a11y::is_interesting_ax_role;

    const AX_MESSAGING_TIMEOUT_SECS: f32 = 1.0;
    const AX_WATCHER_TIMEOUT_SECS: f32 = 0.25;
    const MAX_VISITED_NODES: usize = 2048;
    const MAX_CHILDREN_PER_NODE: usize = 128;
    const MAX_TEXT_CHARS: usize = 80;
    const APPROX_NODE_OVERHEAD_BYTES: usize = 48;
    const WATCHER_POLL_INTERVAL: Duration = Duration::from_millis(150);

    /// Thread-safe cache mapping compact node IDs to live native `AXUIElement` handles.
    pub type NativeA11yCache = Arc<RwLock<HashMap<String, AXUIElement>>>;

    /// Creates a new empty [`NativeA11yCache`].
    #[must_use]
    pub fn new_native_a11y_cache() -> NativeA11yCache {
        Arc::new(RwLock::new(HashMap::new()))
    }

    /// Returns `true` when the current process is trusted for macOS Accessibility APIs.
    #[must_use]
    pub fn is_accessibility_trusted() -> bool {
        application_is_trusted()
    }

    fn permission_denied_error() -> CuError {
        CuError::Backend(
            "macOS Accessibility permission denied; enable Accessibility for this application in System Settings > Privacy & Security > Accessibility"
                .to_string(),
        )
    }

    fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn cf_type_to_string(val: &CFType) -> String {
        if let Some(s) = val.downcast::<CFString>() {
            return s.to_string();
        }
        if let Some(b) = val.downcast::<CFBoolean>() {
            return if bool::from(b) { "true" } else { "false" }.to_string();
        }
        if let Some(n) = val.downcast::<CFNumber>() {
            if let Some(i) = n.to_i64() {
                return i.to_string();
            }
            if let Some(f) = n.to_f64()
                && f.is_finite()
            {
                return f.to_string();
            }
        }
        String::new()
    }

    fn read_element_name(el: &AXUIElement) -> String {
        for s in [el.title(), el.description(), el.label_value()]
            .into_iter()
            .flatten()
        {
            let text = s.to_string();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        String::new()
    }

    fn read_element_bounds(el: &AXUIElement) -> Option<(i32, i32, i32, i32)> {
        let pos_val = el.position().ok()?;
        let size_val = el.size().ok()?;
        let pos = pos_val.get_value::<CGPoint>().ok()?;
        let size = size_val.get_value::<CGSize>().ok()?;

        if !pos.x.is_finite()
            || !pos.y.is_finite()
            || !size.width.is_finite()
            || !size.height.is_finite()
        {
            return None;
        }

        let x = pos.x.round() as i32;
        let y = pos.y.round() as i32;
        let w = size.width.round() as i32;
        let h = size.height.round() as i32;
        if w <= 0 || h <= 0 {
            return None;
        }

        Some((x, y, w, h))
    }

    fn read_element_focused(el: &AXUIElement) -> bool {
        let attr = AXAttribute::new(&CFString::new("AXFocused"));
        el.attribute(&attr)
            .ok()
            .and_then(|v| v.downcast::<CFBoolean>())
            .is_some_and(bool::from)
    }

    fn rect_overlap_area(a: (i32, i32, i32, i32), b: axp_cu_core::Rect) -> u64 {
        let ax2 = i64::from(a.0) + i64::from(a.2);
        let ay2 = i64::from(a.1) + i64::from(a.3);
        let bx2 = i64::from(b.x) + i64::from(b.width);
        let by2 = i64::from(b.y) + i64::from(b.height);
        let ix = (ax2.min(bx2) - i64::from(a.0).max(i64::from(b.x))).max(0);
        let iy = (ay2.min(by2) - i64::from(a.1).max(i64::from(b.y))).max(0);
        (ix as u64).saturating_mul(iy as u64)
    }

    fn read_a11y_from_seeds(
        seeds: Vec<AXUIElement>,
        cache: &NativeA11yCache,
    ) -> CuResult<A11ySnapshot> {
        let mut queue: VecDeque<(AXUIElement, usize)> =
            seeds.into_iter().map(|el| (el, 0)).collect();
        let mut entries: Vec<(A11yNode, AXUIElement)> = Vec::new();
        let mut total_bytes = 0usize;
        let mut visited = 0usize;
        let mut truncated = false;

        while let Some((el, depth)) = queue.pop_front() {
            if visited >= MAX_VISITED_NODES {
                truncated = true;
                break;
            }
            visited += 1;
            let _ = el.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);

            let role = el
                .role()
                .ok()
                .map(|s| s.to_string().trim().to_string())
                .unwrap_or_default();
            let subrole = el.subrole().ok().map(|s| s.to_string());

            if is_sensitive_macos_role(&role, subrole.as_deref()) {
                // Never read AXValue or descend into nested children of secure fields.
                if is_interesting_ax_role(&role)
                    && let Some((x, y, w, h)) = read_element_bounds(&el)
                {
                    let name = read_element_name(&el);
                    if !name.is_empty() {
                        let clipped_name: String = name.chars().take(MAX_TEXT_CHARS).collect();
                        let approx_bytes =
                            role.len() + clipped_name.len() + APPROX_NODE_OVERHEAD_BYTES;
                        if entries.len() >= MAX_A11Y_NODES
                            || total_bytes.saturating_add(approx_bytes) > MAX_BYTES
                        {
                            truncated = true;
                            break;
                        }
                        total_bytes = total_bytes.saturating_add(approx_bytes);
                        let focused = read_element_focused(&el);
                        let editable = is_editable_macos_role(&role);
                        entries.push((
                            A11yNode {
                                role,
                                name: clipped_name,
                                text: String::new(),
                                x,
                                y,
                                w,
                                h,
                                editable,
                                focused,
                            },
                            el,
                        ));
                    }
                }
                continue;
            }

            if depth < MAX_DEPTH
                && let Ok(children) = el.children()
            {
                for child in children.iter().take(MAX_CHILDREN_PER_NODE) {
                    queue.push_back(((*child).clone(), depth + 1));
                }
            }

            if !is_interesting_ax_role(&role) {
                continue;
            }

            let name = read_element_name(&el);
            let text = el
                .value()
                .ok()
                .map(|v| cf_type_to_string(&v).trim().to_string())
                .unwrap_or_default();
            if name.is_empty() && text.is_empty() {
                continue;
            }

            let Some((x, y, w, h)) = read_element_bounds(&el) else {
                continue;
            };

            let clipped_name: String = name.chars().take(MAX_TEXT_CHARS).collect();
            let clipped_text: String = if !text.is_empty() && text != name {
                text.chars().take(MAX_TEXT_CHARS).collect()
            } else {
                String::new()
            };

            let approx_bytes =
                role.len() + clipped_name.len() + clipped_text.len() + APPROX_NODE_OVERHEAD_BYTES;
            if entries.len() >= MAX_A11Y_NODES
                || total_bytes.saturating_add(approx_bytes) > MAX_BYTES
            {
                truncated = true;
                break;
            }

            total_bytes = total_bytes.saturating_add(approx_bytes);
            let focused = read_element_focused(&el);
            let editable = is_editable_macos_role(&role);
            entries.push((
                A11yNode {
                    role,
                    name: clipped_name,
                    text: clipped_text,
                    x,
                    y,
                    w,
                    h,
                    editable,
                    focused,
                },
                el,
            ));
        }

        let new_map = build_node_ref_map(&entries);
        if let Ok(mut guard) = cache.write() {
            *guard = new_map;
        }
        let nodes = entries.into_iter().map(|(node, _)| node).collect();
        Ok(A11ySnapshot { nodes, truncated })
    }

    fn read_a11y_blocking(cache: &NativeA11yCache) -> CuResult<A11ySnapshot> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }

        let system = AXUIElement::system_wide();
        let _ = system.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
        let focused_app_attr = AXAttribute::new(&CFString::new("AXFocusedApplication"));
        let app_cf = system.attribute(&focused_app_attr).map_err(|err| {
            CuError::Backend(format!("failed to query AXFocusedApplication: {err}"))
        })?;
        let app = app_cf.downcast_into::<AXUIElement>().ok_or_else(|| {
            CuError::Backend("AXFocusedApplication attribute was not an AXUIElement".to_string())
        })?;
        let _ = app.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);

        let mut seeds: Vec<AXUIElement> = Vec::new();
        if let Ok(focused_win) = app.focused_window() {
            seeds.push(focused_win);
        }
        if let Ok(windows) = app.windows() {
            for win_ref in &windows {
                let win = (*win_ref).clone();
                if !seeds.iter().any(|existing| existing == &win) {
                    seeds.push(win);
                }
            }
        }
        if seeds.is_empty() {
            if let Ok(children) = app.children() {
                for child in children.iter().take(MAX_CHILDREN_PER_NODE) {
                    seeds.push((*child).clone());
                }
            } else {
                seeds.push(app);
            }
        }

        read_a11y_from_seeds(seeds, cache)
    }

    /// Reads the accessibility tree scoped to a specific window belonging to `pid`.
    pub fn read_a11y_for_window(
        cache: &NativeA11yCache,
        pid: i32,
        title: &str,
        bounds: Option<axp_cu_core::Rect>,
    ) -> CuResult<A11ySnapshot> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }

        let app = AXUIElement::application(pid);
        let _ = app.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
        let windows = app.windows().map_err(|err| {
            CuError::Backend(format!("failed to query AX windows for pid {pid}: {err}"))
        })?;

        let target_title_lower = title.to_ascii_lowercase();
        let mut best: Option<((u8, u64), AXUIElement)> = None;
        for win_ref in &windows {
            let win = (*win_ref).clone();
            let _ = win.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
            let win_title = read_element_name(&win);
            let tier = if !title.is_empty() && win_title == title {
                3u8
            } else if !title.is_empty() && win_title.to_ascii_lowercase() == target_title_lower {
                2u8
            } else {
                0u8
            };
            let overlap = match (bounds, read_element_bounds(&win)) {
                (Some(target_b), Some(win_b)) => rect_overlap_area(win_b, target_b),
                _ => 0,
            };
            let effective_tier = if tier > 0 {
                tier
            } else if overlap > 0 {
                1u8
            } else {
                0u8
            };
            if effective_tier == 0 {
                continue;
            }
            let score = (effective_tier, overlap);
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, win));
            }
        }

        let Some((_, best_win)) = best else {
            return Err(CuError::Backend(format!(
                "no matching AX window found for pid {pid} title {title:?}"
            )));
        };

        read_a11y_from_seeds(vec![best_win], cache)
    }

    fn focused_node_blocking() -> CuResult<Option<A11yNode>> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }

        let system = AXUIElement::system_wide();
        let _ = system.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
        let focused_app_attr = AXAttribute::new(&CFString::new("AXFocusedApplication"));
        let app_cf = system.attribute(&focused_app_attr).map_err(|err| {
            CuError::Backend(format!("failed to query AXFocusedApplication: {err}"))
        })?;
        let app = app_cf.downcast_into::<AXUIElement>().ok_or_else(|| {
            CuError::Backend("AXFocusedApplication attribute was not an AXUIElement".to_string())
        })?;
        let _ = app.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);

        let focused_ui_attr = AXAttribute::new(&CFString::new("AXFocusedUIElement"));
        let Ok(el_cf) = app.attribute(&focused_ui_attr) else {
            return Ok(None);
        };
        let Some(el) = el_cf.downcast_into::<AXUIElement>() else {
            return Ok(None);
        };
        let _ = el.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);

        let role = el
            .role()
            .ok()
            .map(|s| s.to_string().trim().to_string())
            .unwrap_or_default();
        let subrole = el.subrole().ok().map(|s| s.to_string());
        let name = read_element_name(&el);
        let clipped_name: String = name.chars().take(MAX_TEXT_CHARS).collect();
        let clipped_text: String = if is_sensitive_macos_role(&role, subrole.as_deref()) {
            // Never read AXValue on secure/password fields.
            String::new()
        } else {
            let text = el
                .value()
                .ok()
                .map(|v| cf_type_to_string(&v).trim().to_string())
                .unwrap_or_default();
            if !text.is_empty() && text != name {
                text.chars().take(MAX_TEXT_CHARS).collect()
            } else {
                String::new()
            }
        };
        let (x, y, w, h) = read_element_bounds(&el).unwrap_or((0, 0, 0, 0));
        let editable = is_editable_macos_role(&role);

        Ok(Some(A11yNode {
            role,
            name: clipped_name,
            text: clipped_text,
            x,
            y,
            w,
            h,
            editable,
            focused: true,
        }))
    }

    /// Reads the currently focused macOS UI element via native `AXUIElement` IPC.
    pub async fn focused_node_native() -> CuResult<Option<A11yNode>> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }
        tokio::task::spawn_blocking(focused_node_blocking)
            .await
            .map_err(|err| CuError::Backend(format!("focused_node_native task panicked: {err}")))?
    }

    /// Reads the focused macOS application accessibility tree via native `AXUIElement` IPC.
    pub async fn read_a11y_native(cache: &NativeA11yCache) -> CuResult<A11ySnapshot> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }
        let cache = Arc::clone(cache);
        tokio::task::spawn_blocking(move || read_a11y_blocking(&cache))
            .await
            .map_err(|err| CuError::Backend(format!("read_a11y_native task panicked: {err}")))?
    }

    async fn resolve_cached_element(
        cache: &NativeA11yCache,
        normalized_id: &str,
    ) -> CuResult<AXUIElement> {
        if let Ok(guard) = cache.read()
            && let Some(el) = guard.get(normalized_id)
        {
            return Ok(el.clone());
        }

        let _ = read_a11y_native(cache).await?;
        let guard = cache
            .read()
            .map_err(|_| CuError::Backend("macOS a11y cache lock poisoned".to_string()))?;
        guard.get(normalized_id).cloned().ok_or_else(|| {
            CuError::InvalidInput(format!(
                "unknown a11y node_id {normalized_id:?}; call read_a11y first"
            ))
        })
    }

    /// Invokes `AXPress` on the cached native `AXUIElement` for `node_id` without stealing focus.
    pub async fn a11y_invoke_native(cache: &NativeA11yCache, node_id: &str) -> CuResult<()> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }
        let normalized = normalize_a11y_node_id(node_id).to_string();
        if normalized.is_empty() {
            return Err(CuError::InvalidInput(
                "a11y node_id must not be empty".to_string(),
            ));
        }

        let el = resolve_cached_element(cache, &normalized).await?;
        let cache_for_evict = Arc::clone(cache);
        tokio::task::spawn_blocking(move || {
            let _ = el.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
            match el.perform_action(&CFString::new("AXPress")) {
                Ok(()) => Ok(()),
                Err(AxError::Ax(code)) if is_stale_ax_error_code(code) => {
                    if let Ok(mut guard) = cache_for_evict.write() {
                        guard.remove(&normalized);
                    }
                    Err(CuError::Backend(format!(
                        "stale element ({code}) — re-read a11y"
                    )))
                }
                Err(AxError::Ax(code)) if is_unsupported_ax_error_code(code) => {
                    Err(CuError::Unsupported(format!(
                        "AXUIElement AXPress unsupported for node {normalized:?} (AXError {code})"
                    )))
                }
                Err(err) => Err(CuError::Backend(format!(
                    "AXUIElement AXPress failed for node {normalized:?}: {err}"
                ))),
            }
        })
        .await
        .map_err(|err| CuError::Backend(format!("a11y_invoke_native task panicked: {err}")))?
    }

    /// Sets `AXValue` on the cached native `AXUIElement` for `node_id` without stealing focus.
    pub async fn a11y_set_value_native(
        cache: &NativeA11yCache,
        node_id: &str,
        value: &str,
    ) -> CuResult<()> {
        if !application_is_trusted() {
            return Err(permission_denied_error());
        }
        let normalized = normalize_a11y_node_id(node_id).to_string();
        if normalized.is_empty() {
            return Err(CuError::InvalidInput(
                "a11y node_id must not be empty".to_string(),
            ));
        }
        if value.contains('\0') {
            return Err(CuError::InvalidInput(
                "a11y_set_value text must not contain NUL bytes".to_string(),
            ));
        }

        let el = resolve_cached_element(cache, &normalized).await?;
        let value = value.to_string();
        let cache_for_evict = Arc::clone(cache);
        tokio::task::spawn_blocking(move || {
            let _ = el.set_messaging_timeout(AX_MESSAGING_TIMEOUT_SECS);
            let cf_val = CFString::new(&value).as_CFType();
            match el.set_attribute(&AXAttribute::value(), cf_val) {
                Ok(()) => Ok(()),
                Err(AxError::Ax(code)) if is_stale_ax_error_code(code) => {
                    if let Ok(mut guard) = cache_for_evict.write() {
                        guard.remove(&normalized);
                    }
                    Err(CuError::Backend(format!(
                        "stale element ({code}) — re-read a11y"
                    )))
                }
                Err(AxError::Ax(code)) if is_unsupported_ax_error_code(code) => {
                    Err(CuError::Unsupported(format!(
                        "AXUIElement AXValue unsupported for node {normalized:?} (AXError {code})"
                    )))
                }
                Err(err) => Err(CuError::Backend(format!(
                    "AXUIElement set AXValue failed for node {normalized:?}: {err}"
                ))),
            }
        })
        .await
        .map_err(|err| CuError::Backend(format!("a11y_set_value_native task panicked: {err}")))?
    }

    fn poll_focus_snapshot() -> Option<FocusSnapshot> {
        let system = AXUIElement::system_wide();
        let _ = system.set_messaging_timeout(AX_WATCHER_TIMEOUT_SECS);
        let focused_app_attr = AXAttribute::new(&CFString::new("AXFocusedApplication"));
        let app = system
            .attribute(&focused_app_attr)
            .ok()?
            .downcast_into::<AXUIElement>()?;
        let _ = app.set_messaging_timeout(AX_WATCHER_TIMEOUT_SECS);

        let app_pid = app.pid().ok();
        let app_name = app
            .title()
            .ok()
            .map(|s| s.to_string().trim().to_string())
            .filter(|s| !s.is_empty());

        let window_title = app
            .focused_window()
            .ok()
            .and_then(|win| {
                let _ = win.set_messaging_timeout(AX_WATCHER_TIMEOUT_SECS);
                win.title().ok()
            })
            .map(|s| s.to_string().trim().to_string())
            .filter(|s| !s.is_empty());

        let (element_role, element_title) = match app.focused_uielement() {
            Ok(el) => {
                let _ = el.set_messaging_timeout(AX_WATCHER_TIMEOUT_SECS);
                let role = el
                    .role()
                    .ok()
                    .map(|s| s.to_string().trim().to_string())
                    .filter(|s| !s.is_empty());
                let subrole = el.subrole().ok().map(|s| s.to_string());
                let title =
                    if is_sensitive_macos_role(role.as_deref().unwrap_or(""), subrole.as_deref()) {
                        None
                    } else {
                        let name = read_element_name(&el);
                        if name.is_empty() { None } else { Some(name) }
                    };
                (role, title)
            }
            Err(_) => (None, None),
        };

        Some(FocusSnapshot {
            app_pid,
            app_name,
            window_title,
            element_role,
            element_title,
        })
    }

    /// Subscribes to macOS focus and active-window transitions using an in-process AX watcher thread.
    pub fn subscribe_a11y_events_native(
        tx: mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        if !application_is_trusted() {
            return Ok(None);
        }

        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_thread = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("axp-cu-macos-a11y-events".to_string())
            .spawn(move || {
                let mut prev = poll_focus_snapshot();
                let (lock, cvar) = &*stop_thread;

                loop {
                    if tx.is_closed() {
                        break;
                    }
                    let guard = match lock.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if *guard {
                        break;
                    }
                    let (guard, _) = match cvar.wait_timeout(guard, WATCHER_POLL_INTERVAL) {
                        Ok(res) => res,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if *guard || tx.is_closed() {
                        break;
                    }
                    drop(guard);

                    if let Some(curr) = poll_focus_snapshot() {
                        if let Some(kind) = classify_focus_transition(prev.as_ref(), &curr) {
                            let event = build_a11y_event(kind, &curr, now_unix_ms());
                            if tx.try_send(event).is_err() && tx.is_closed() {
                                break;
                            }
                        }
                        prev = Some(curr);
                    }
                }
            })
            .map_err(|err| {
                CuError::Backend(format!("failed to spawn macOS a11y event thread: {err}"))
            })?;

        let mut handle_opt = Some(handle);
        Ok(Some(A11yEventSubscription::new(Box::new(move || {
            let (lock, cvar) = &*stop;
            let mut guard = match lock.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            *guard = true;
            cvar.notify_all();
            drop(guard);
            if let Some(h) = handle_opt.take() {
                let _ = h.join();
            }
        }))))
    }
}

#[cfg(target_os = "macos")]
pub use macos_native::{
    NativeA11yCache, a11y_invoke_native, a11y_set_value_native, focused_node_native,
    is_accessibility_trusted, new_native_a11y_cache, read_a11y_for_window, read_a11y_native,
    subscribe_a11y_events_native,
};

#[cfg(test)]
mod tests {
    use super::*;
    use axp_cu_core::{A11yFilter, A11ySnapshot, compact_a11y_snapshot};

    fn sample_node(role: &str, name: &str, text: &str, x: i32, y: i32) -> A11yNode {
        A11yNode {
            role: role.to_string(),
            name: name.to_string(),
            text: text.to_string(),
            x,
            y,
            w: 80,
            h: 24,
            editable: false,
            focused: false,
        }
    }

    #[test]
    fn detects_sensitive_macos_roles_and_subroles_case_insensitively() {
        assert!(is_sensitive_macos_role("AXSecureTextField", None));
        assert!(is_sensitive_macos_role("securetextfield", None));
        assert!(is_sensitive_macos_role("  AxSecureTextField  ", None));
        assert!(is_sensitive_macos_role(
            "AXTextField",
            Some("AXSecureTextField")
        ));
        assert!(is_sensitive_macos_role(
            "AXTextField",
            Some("securetextfield")
        ));
        assert!(is_sensitive_macos_role("AXTextField", Some("Password")));
        assert!(is_sensitive_macos_role("password-text", None));
        assert!(is_sensitive_macos_role("AXPasswordField", None));

        assert!(!is_sensitive_macos_role("AXTextField", None));
        assert!(!is_sensitive_macos_role("AXTextField", Some("")));
        assert!(!is_sensitive_macos_role("AXButton", Some("AXCloseButton")));
        assert!(!is_sensitive_macos_role(
            "AXSearchField",
            Some("AXSearchField")
        ));
    }

    #[test]
    fn build_node_ref_map_matches_compact_a11y_snapshot_ids_and_collisions() {
        let btn1 = sample_node("AXButton", "Save", "", 10, 10);
        let btn2 = sample_node("AXButton", "Save", "", 12, 12);
        let label = sample_node("AXStaticText", "Status", "Ready", 10, 50);
        let empty = sample_node("AXButton", "   ", "", 20, 20);

        let snap = A11ySnapshot {
            nodes: vec![btn1.clone(), btn2.clone(), label.clone(), empty.clone()],
            truncated: false,
        };
        let compact = compact_a11y_snapshot(
            &snap,
            A11yFilter {
                interactive_only: false,
                ..A11yFilter::default()
            },
        );
        assert_eq!(compact.nodes.len(), 3);

        let map = build_node_ref_map(&[
            (btn1, "el-save-1"),
            (btn2, "el-save-2"),
            (label, "el-status"),
            (empty, "el-empty"),
        ]);

        assert_eq!(map.len(), 3);
        assert_eq!(map.get(&compact.nodes[0].id), Some(&"el-save-1"));
        assert_eq!(map.get(&compact.nodes[1].id), Some(&"el-save-2"));
        assert_eq!(map.get(&compact.nodes[2].id), Some(&"el-status"));
        assert!(compact.nodes[1].id.ends_with("-2"));
    }

    #[test]
    fn classifies_ax_error_codes_and_focus_transitions() {
        assert!(is_stale_ax_error_code(-25204));
        assert!(is_stale_ax_error_code(-25202));
        assert!(!is_stale_ax_error_code(-25206));

        assert!(is_unsupported_ax_error_code(-25205));
        assert!(is_unsupported_ax_error_code(-25206));
        assert!(is_unsupported_ax_error_code(-25208));
        assert!(!is_unsupported_ax_error_code(-25204));

        let base = FocusSnapshot {
            app_pid: Some(100),
            app_name: Some("Notes".to_string()),
            window_title: Some("Draft".to_string()),
            element_role: Some("AXTextArea".to_string()),
            element_title: Some("Body".to_string()),
        };
        assert_eq!(classify_focus_transition(None, &base), None);
        assert_eq!(classify_focus_transition(Some(&base), &base), None);

        let element_moved = FocusSnapshot {
            element_role: Some("AXButton".to_string()),
            element_title: Some("Share".to_string()),
            ..base.clone()
        };
        assert_eq!(
            classify_focus_transition(Some(&base), &element_moved),
            Some(A11yEventKind::FocusChanged)
        );
        let focus_ev = build_a11y_event(A11yEventKind::FocusChanged, &element_moved, 1234);
        assert_eq!(focus_ev.detail.as_deref(), Some("AXButton:Share"));
        assert_eq!(focus_ev.app_name.as_deref(), Some("Notes"));

        let window_changed = FocusSnapshot {
            app_pid: Some(200),
            app_name: Some("Terminal".to_string()),
            window_title: Some("zsh".to_string()),
            ..base.clone()
        };
        assert_eq!(
            classify_focus_transition(Some(&base), &window_changed),
            Some(A11yEventKind::WindowActivated)
        );
        let win_ev = build_a11y_event(A11yEventKind::WindowActivated, &window_changed, 5678);
        assert_eq!(win_ev.detail.as_deref(), Some("zsh"));
    }

    #[test]
    fn editable_macos_roles_match_expected_set() {
        assert!(is_editable_macos_role("AXTextField"));
        assert!(is_editable_macos_role("AXTextArea"));
        assert!(is_editable_macos_role("AXComboBox"));
        assert!(is_editable_macos_role("AXSearchField"));

        assert!(!is_editable_macos_role("AXStaticText"));
        assert!(!is_editable_macos_role("AXButton"));
        assert!(!is_editable_macos_role("AXSlider"));
    }
}
