/// Returns `true` when a Windows UIA node is editable based on its normalized role
/// and optional `Value.IsReadOnly` property.
#[must_use]
pub fn is_editable_uia_node(role: &str, is_read_only: Option<bool>) -> bool {
    matches!(role, "edit" | "document") && !is_read_only.unwrap_or(false)
}

/// Builds a lookup table mapping normalized compact node IDs (`<8-hex>` or `<8-hex>-2`, ...)
/// to backend element handles, matching [`axp_cu_core::compact_a11y_snapshot`].
#[must_use]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_node_ref_map<T: Clone>(
    entries: &[(axp_cu_core::A11yNode, T)],
) -> std::collections::HashMap<String, T> {
    let mut map = std::collections::HashMap::with_capacity(entries.len());
    let mut interactive_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut other_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();

    for (node, handle) in entries {
        let label = if !node.name.is_empty() {
            &node.name
        } else {
            &node.text
        };
        if label.trim().is_empty() {
            continue;
        }
        let base = axp_cu_core::stable_node_base_id(node);
        let counts = if axp_cu_core::is_interactive_role(&node.role) {
            &mut interactive_counts
        } else {
            &mut other_counts
        };
        let count = counts.entry(base.clone()).or_insert(0);
        *count += 1;
        let id = if *count == 1 {
            base
        } else {
            format!("{base}-{count}")
        };
        map.insert(id, handle.clone());
    }

    map
}

#[cfg(not(target_os = "windows"))]
use axp_cu_core::{A11ySnapshot, CuError, CuResult};

/// Maps a Windows UI Automation `ControlType` name to a normalized lowercase role string.
#[must_use]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn map_control_type_name(name: &str) -> &'static str {
    let trimmed = name.trim();
    let stripped = trimmed
        .strip_prefix("ControlType.")
        .or_else(|| trimmed.strip_prefix("controltype."))
        .unwrap_or(trimmed);

    if stripped.eq_ignore_ascii_case("Button") {
        "button"
    } else if stripped.eq_ignore_ascii_case("Edit") {
        "edit"
    } else if stripped.eq_ignore_ascii_case("Text") {
        "static-text"
    } else if stripped.eq_ignore_ascii_case("CheckBox") {
        "checkbox"
    } else if stripped.eq_ignore_ascii_case("RadioButton") {
        "radiobutton"
    } else if stripped.eq_ignore_ascii_case("ComboBox") {
        "combobox"
    } else if stripped.eq_ignore_ascii_case("List") {
        "list"
    } else if stripped.eq_ignore_ascii_case("ListItem") {
        "listitem"
    } else if stripped.eq_ignore_ascii_case("Menu") {
        "menu"
    } else if stripped.eq_ignore_ascii_case("MenuItem") {
        "menuitem"
    } else if stripped.eq_ignore_ascii_case("MenuBar") {
        "menubar"
    } else if stripped.eq_ignore_ascii_case("Tab") {
        "tab"
    } else if stripped.eq_ignore_ascii_case("TabItem") {
        "tabitem"
    } else if stripped.eq_ignore_ascii_case("Tree") {
        "tree"
    } else if stripped.eq_ignore_ascii_case("TreeItem") {
        "treeitem"
    } else if stripped.eq_ignore_ascii_case("Window") {
        "window"
    } else if stripped.eq_ignore_ascii_case("Pane") {
        "pane"
    } else if stripped.eq_ignore_ascii_case("Document") {
        "document"
    } else if stripped.eq_ignore_ascii_case("Hyperlink") {
        "hyperlink"
    } else if stripped.eq_ignore_ascii_case("Image") {
        "image"
    } else if stripped.eq_ignore_ascii_case("ScrollBar") {
        "scrollbar"
    } else if stripped.eq_ignore_ascii_case("Slider") {
        "slider"
    } else if stripped.eq_ignore_ascii_case("Spinner") {
        "spinner"
    } else if stripped.eq_ignore_ascii_case("StatusBar") {
        "statusbar"
    } else if stripped.eq_ignore_ascii_case("ToolBar") {
        "toolbar"
    } else if stripped.eq_ignore_ascii_case("ToolTip") {
        "tooltip"
    } else if stripped.eq_ignore_ascii_case("Group") {
        "group"
    } else if stripped.eq_ignore_ascii_case("Table") {
        "table"
    } else if stripped.eq_ignore_ascii_case("DataGrid") {
        "datagrid"
    } else if stripped.eq_ignore_ascii_case("DataItem") {
        "dataitem"
    } else if stripped.eq_ignore_ascii_case("Header") {
        "header"
    } else if stripped.eq_ignore_ascii_case("HeaderItem") {
        "headeritem"
    } else if stripped.eq_ignore_ascii_case("ProgressBar") {
        "progressbar"
    } else if stripped.eq_ignore_ascii_case("Custom") {
        "custom"
    } else {
        "unknown"
    }
}

/// Ordinary words that contain "pin" and do not make a control a PIN field.
const ORDINARY_PIN_WORDS: [&str; 9] = [
    "shipping",
    "shopping",
    "mapping",
    "opinion",
    "typing",
    "spinner",
    "pinterest",
    "pineapple",
    "pinned",
];

/// Returns `true` if the control is a password or secure input field whose value must be redacted.
///
/// `control_name` is the control type or the label. "pin" counts at the start or end of a word
/// ("PIN", "userpin", "PinCode"), except in [`ORDINARY_PIN_WORDS`], so that `Spinner` controls
/// and labels such as "Shipping" keep their values.
#[must_use]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn is_password_control(is_password: bool, control_name: &str) -> bool {
    if is_password {
        return true;
    }
    let lower = control_name.to_ascii_lowercase();
    lower.contains("password") || lower.contains("passcode") || contains_pin_word(control_name)
}

/// Returns `true` for an edit field that holds 4 to 8 digits and has "pin" anywhere in its
/// label, apart from [`ORDINARY_PIN_WORDS`].
///
/// UI Automation does not expose which input a field accepts, so the value itself is checked.
#[must_use]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn is_pin_like_value(role: &str, name: &str, value: &str) -> bool {
    role == "edit"
        && (4..=8).contains(&value.len())
        && value.bytes().all(|b| b.is_ascii_digit())
        && words(name).any(|word| without_ordinary_words(word).contains("pin"))
}

fn words(name: &str) -> impl Iterator<Item = &str> {
    name.split(|c: char| !c.is_alphabetic())
}

/// Lower-cases `word` and replaces the ordinary words in it with spaces.
fn without_ordinary_words(word: &str) -> String {
    let word = word.to_lowercase();
    // Only as a whole word: "userspin" is more likely a PIN than a spin.
    if word == "spin" {
        return String::new();
    }
    ORDINARY_PIN_WORDS
        .iter()
        .fold(word, |rest, ordinary| rest.replace(ordinary, " "))
}

/// Looks for a PIN word in `name`, split at non-letters and at camel-case boundaries.
fn contains_pin_word(name: &str) -> bool {
    let is_pin = |word: &str| {
        without_ordinary_words(word)
            .split(' ')
            .any(|part| part.starts_with("pin") || part.ends_with("pin"))
    };
    words(name).any(|word| {
        let chars: Vec<char> = word.chars().collect();
        let starts_word = |i: usize| {
            chars[i].is_uppercase()
                && (chars[i - 1].is_lowercase()
                    || chars.get(i + 1).is_some_and(|next| next.is_lowercase()))
        };
        let mut start = 0;
        for i in 1..chars.len() {
            if starts_word(i) {
                if is_pin(&chars[start..i].iter().collect::<String>()) {
                    return true;
                }
                start = i;
            }
        }
        is_pin(word) || is_pin(&chars[start..].iter().collect::<String>())
    })
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::HashMap;
    use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
    use std::time::Duration;

    use axp_cu_core::{A11yNode, A11ySnapshot, CuError, CuResult};
    use uiautomation::patterns::{
        UIInvokePattern, UISelectionItemPattern, UITogglePattern, UIValuePattern,
    };
    use uiautomation::types::{TreeScope, UIProperty};
    use uiautomation::{UIAutomation, UIElement};

    use super::{
        build_node_ref_map, is_editable_uia_node, is_password_control, is_pin_like_value,
        map_control_type_name,
    };
    use crate::a11y::{DEFAULT_MAX_A11Y_BYTES, DEFAULT_MAX_A11Y_NODES};

    const WORKER_CHANNEL_CAP: usize = 8;
    const WORKER_TIMEOUT: Duration = Duration::from_secs(5);
    const MAX_NATIVE_NODES: usize = 256;

    struct FocusHandler {
        tx: tokio::sync::mpsc::Sender<axp_cu_core::A11yEvent>,
    }

    impl uiautomation::events::CustomFocusChangedEventHandler for FocusHandler {
        fn handle(&self, _sender: &UIElement) -> uiautomation::Result<()> {
            let timestamp_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let _ = self.tx.try_send(axp_cu_core::A11yEvent {
                kind: axp_cu_core::A11yEventKind::FocusChanged,
                timestamp_ms,
                app_name: None,
                detail: None,
            });
            Ok(())
        }
    }

    enum UiaRequest {
        ReadTree {
            max_nodes: usize,
            reply: mpsc::SyncSender<CuResult<A11ySnapshot>>,
        },
        ReadTreeForWindow {
            hwnd: isize,
            max_nodes: usize,
            reply: mpsc::SyncSender<CuResult<A11ySnapshot>>,
        },
        FocusedNode {
            reply: mpsc::SyncSender<CuResult<Option<axp_cu_core::A11yNode>>>,
        },
        Invoke {
            node_id: String,
            reply: mpsc::SyncSender<CuResult<()>>,
        },
        SetValue {
            node_id: String,
            text: String,
            reply: mpsc::SyncSender<CuResult<()>>,
        },
        SubscribeFocus {
            tx: tokio::sync::mpsc::Sender<axp_cu_core::A11yEvent>,
            reply: mpsc::SyncSender<CuResult<u64>>,
        },
        UnsubscribeFocus {
            id: u64,
        },
    }

    pub struct UiaWorker {
        tx: Option<SyncSender<UiaRequest>>,
    }

    impl UiaWorker {
        #[must_use]
        pub fn new() -> Self {
            let (tx, rx) = mpsc::sync_channel::<UiaRequest>(WORKER_CHANNEL_CAP);
            let spawned = std::thread::Builder::new()
                .name("axp-cu-uia".to_string())
                .spawn(move || run_worker(rx));

            match spawned {
                Ok(_) => Self { tx: Some(tx) },
                Err(_) => Self { tx: None },
            }
        }

        pub async fn read_tree(&self) -> CuResult<A11ySnapshot> {
            let Some(tx) = self.tx.clone() else {
                return Err(CuError::Backend(
                    "UIA worker thread unavailable".to_string(),
                ));
            };
            tokio::task::spawn_blocking(move || {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                tx.send(UiaRequest::ReadTree {
                    max_nodes: MAX_NATIVE_NODES,
                    reply: reply_tx,
                })
                .map_err(|_| CuError::Backend("UIA worker channel closed".to_string()))?;

                match reply_rx.recv_timeout(WORKER_TIMEOUT) {
                    Ok(res) => res,
                    Err(RecvTimeoutError::Timeout) => Err(CuError::Backend(
                        "native UIA read_tree timed out".to_string(),
                    )),
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(CuError::Backend("UIA worker disconnected".to_string()))
                    }
                }
            })
            .await
            .map_err(|err| CuError::Backend(format!("UIA spawn_blocking failed: {err}")))?
        }

        pub async fn read_tree_for_window(&self, hwnd: isize) -> CuResult<A11ySnapshot> {
            let Some(tx) = self.tx.clone() else {
                return Err(CuError::Backend(
                    "UIA worker thread unavailable".to_string(),
                ));
            };
            tokio::task::spawn_blocking(move || {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                tx.send(UiaRequest::ReadTreeForWindow {
                    hwnd,
                    max_nodes: MAX_NATIVE_NODES,
                    reply: reply_tx,
                })
                .map_err(|_| CuError::Backend("UIA worker channel closed".to_string()))?;

                match reply_rx.recv_timeout(WORKER_TIMEOUT) {
                    Ok(res) => res,
                    Err(RecvTimeoutError::Timeout) => Err(CuError::Backend(
                        "native UIA read_tree_for_window timed out".to_string(),
                    )),
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(CuError::Backend("UIA worker disconnected".to_string()))
                    }
                }
            })
            .await
            .map_err(|err| CuError::Backend(format!("UIA spawn_blocking failed: {err}")))?
        }

        pub async fn focused_node(&self) -> CuResult<Option<axp_cu_core::A11yNode>> {
            let Some(tx) = self.tx.clone() else {
                return Err(CuError::Backend(
                    "UIA worker thread unavailable".to_string(),
                ));
            };
            tokio::task::spawn_blocking(move || {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                tx.send(UiaRequest::FocusedNode { reply: reply_tx })
                    .map_err(|_| CuError::Backend("UIA worker channel closed".to_string()))?;

                match reply_rx.recv_timeout(WORKER_TIMEOUT) {
                    Ok(res) => res,
                    Err(RecvTimeoutError::Timeout) => Err(CuError::Backend(
                        "native UIA focused_node timed out".to_string(),
                    )),
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(CuError::Backend("UIA worker disconnected".to_string()))
                    }
                }
            })
            .await
            .map_err(|err| CuError::Backend(format!("UIA spawn_blocking failed: {err}")))?
        }

        pub async fn invoke(&self, node_id: String) -> CuResult<()> {
            let Some(tx) = self.tx.clone() else {
                return Err(CuError::Backend(
                    "UIA worker thread unavailable".to_string(),
                ));
            };
            tokio::task::spawn_blocking(move || {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                tx.send(UiaRequest::Invoke {
                    node_id,
                    reply: reply_tx,
                })
                .map_err(|_| CuError::Backend("UIA worker channel closed".to_string()))?;

                match reply_rx.recv_timeout(WORKER_TIMEOUT) {
                    Ok(res) => res,
                    Err(RecvTimeoutError::Timeout) => {
                        Err(CuError::Backend("native UIA invoke timed out".to_string()))
                    }
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(CuError::Backend("UIA worker disconnected".to_string()))
                    }
                }
            })
            .await
            .map_err(|err| CuError::Backend(format!("UIA spawn_blocking failed: {err}")))?
        }

        pub fn subscribe_focus(
            &self,
            tx: tokio::sync::mpsc::Sender<axp_cu_core::A11yEvent>,
        ) -> CuResult<Option<axp_cu_core::A11yEventSubscription>> {
            let Some(worker_tx) = self.tx.clone() else {
                return Ok(None);
            };
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            worker_tx
                .send(UiaRequest::SubscribeFocus {
                    tx,
                    reply: reply_tx,
                })
                .map_err(|_| CuError::Backend("UIA worker channel closed".to_string()))?;

            let id = match reply_rx.recv_timeout(WORKER_TIMEOUT) {
                Ok(Ok(id)) => id,
                Ok(Err(err)) => return Err(err),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(CuError::Backend(
                        "native UIA subscribe_focus timed out".to_string(),
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(CuError::Backend("UIA worker disconnected".to_string()));
                }
            };

            Ok(Some(axp_cu_core::A11yEventSubscription::new(Box::new(
                move || {
                    let _ = worker_tx.try_send(UiaRequest::UnsubscribeFocus { id });
                },
            ))))
        }

        pub async fn set_value(&self, node_id: String, text: String) -> CuResult<()> {
            let Some(tx) = self.tx.clone() else {
                return Err(CuError::Backend(
                    "UIA worker thread unavailable".to_string(),
                ));
            };
            tokio::task::spawn_blocking(move || {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                tx.send(UiaRequest::SetValue {
                    node_id,
                    text,
                    reply: reply_tx,
                })
                .map_err(|_| CuError::Backend("UIA worker channel closed".to_string()))?;

                match reply_rx.recv_timeout(WORKER_TIMEOUT) {
                    Ok(res) => res,
                    Err(RecvTimeoutError::Timeout) => Err(CuError::Backend(
                        "native UIA set_value timed out".to_string(),
                    )),
                    Err(RecvTimeoutError::Disconnected) => {
                        Err(CuError::Backend("UIA worker disconnected".to_string()))
                    }
                }
            })
            .await
            .map_err(|err| CuError::Backend(format!("UIA spawn_blocking failed: {err}")))?
        }
    }

    fn run_worker(rx: mpsc::Receiver<UiaRequest>) {
        let Ok(automation) = UIAutomation::new() else {
            while let Ok(req) = rx.recv() {
                let err = CuError::Backend("UIAutomation::new() failed".to_string());
                match req {
                    UiaRequest::ReadTree { reply, .. }
                    | UiaRequest::ReadTreeForWindow { reply, .. } => {
                        let _ = reply.send(Err(err));
                    }
                    UiaRequest::FocusedNode { reply } => {
                        let _ = reply.send(Err(err));
                    }
                    UiaRequest::Invoke { reply, .. } | UiaRequest::SetValue { reply, .. } => {
                        let _ = reply.send(Err(err));
                    }
                    UiaRequest::SubscribeFocus { reply, .. } => {
                        let _ = reply.send(Err(err));
                    }
                    UiaRequest::UnsubscribeFocus { .. } => {}
                }
            }
            return;
        };

        let mut elements: HashMap<String, UIElement> = HashMap::new();
        let mut focus_handlers: HashMap<u64, uiautomation::events::UIFocusChangedEventHandler> =
            HashMap::new();
        let mut next_focus_id: u64 = 1;

        while let Ok(req) = rx.recv() {
            match req {
                UiaRequest::ReadTree { max_nodes, reply } => {
                    let res = read_tree_native(&automation, max_nodes, &mut elements);
                    let _ = reply.send(res);
                }
                UiaRequest::ReadTreeForWindow {
                    hwnd,
                    max_nodes,
                    reply,
                } => {
                    let res =
                        read_tree_for_window_native(&automation, hwnd, max_nodes, &mut elements);
                    let _ = reply.send(res);
                }
                UiaRequest::FocusedNode { reply } => {
                    let res = focused_node_native(&automation);
                    let _ = reply.send(res);
                }
                UiaRequest::Invoke { node_id, reply } => {
                    let res = invoke_native(&elements, &node_id);
                    let _ = reply.send(res);
                }
                UiaRequest::SetValue {
                    node_id,
                    text,
                    reply,
                } => {
                    let res = set_value_native(&elements, &node_id, &text);
                    let _ = reply.send(res);
                }
                UiaRequest::SubscribeFocus { tx, reply } => {
                    let handler =
                        uiautomation::events::UIFocusChangedEventHandler::from(FocusHandler { tx });
                    match automation.add_focus_changed_event_handler(None, &handler) {
                        Ok(()) => {
                            let id = next_focus_id;
                            next_focus_id = next_focus_id.wrapping_add(1);
                            focus_handlers.insert(id, handler);
                            let _ = reply.send(Ok(id));
                        }
                        Err(err) => {
                            let _ = reply.send(Err(CuError::Backend(format!(
                                "UIA add_focus_changed_event_handler failed: {err}"
                            ))));
                        }
                    }
                }
                UiaRequest::UnsubscribeFocus { id } => {
                    if let Some(handler) = focus_handlers.remove(&id) {
                        let _ = automation.remove_focus_changed_event_handler(&handler);
                    }
                }
            }
        }
    }

    fn focused_node_native(automation: &UIAutomation) -> CuResult<Option<A11yNode>> {
        let Ok(elem) = automation.get_focused_element() else {
            return Ok(None);
        };
        if elem.is_offscreen().unwrap_or(false) {
            return Ok(None);
        }

        let control_name = elem
            .get_control_type()
            .map(|ct| format!("{ct:?}"))
            .unwrap_or_default();
        let role = map_control_type_name(&control_name).to_string();
        let name = elem
            .get_name()
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let is_pwd = elem.is_password().unwrap_or(false);
        let redact = is_password_control(is_pwd, &control_name)
            || (!name.is_empty() && is_password_control(false, &name));
        let mut text = if redact {
            String::new()
        } else {
            elem.get_property_value(UIProperty::ValueValue)
                .ok()
                .and_then(|v| v.get_string().ok())
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        if is_pin_like_value(&role, &name, &text) {
            text.clear();
        }
        let (x, y, w, h) = elem
            .get_bounding_rectangle()
            .ok()
            .map(|r| {
                (
                    r.get_left(),
                    r.get_top(),
                    r.get_width().max(0),
                    r.get_height().max(0),
                )
            })
            .unwrap_or((0, 0, 0, 0));
        let is_read_only = elem
            .get_property_value(UIProperty::ValueIsReadOnly)
            .ok()
            .and_then(|v| TryInto::<bool>::try_into(v).ok());
        let editable = is_editable_uia_node(&role, is_read_only);

        Ok(Some(A11yNode {
            role,
            name,
            text,
            x,
            y,
            w,
            h,
            editable,
            focused: true,
        }))
    }

    fn read_tree_native(
        automation: &UIAutomation,
        max_nodes: usize,
        elements: &mut HashMap<String, UIElement>,
    ) -> CuResult<A11ySnapshot> {
        elements.clear();
        let desktop_root = automation
            .get_root_element()
            .map_err(|err| CuError::Backend(format!("UIA root element failed: {err}")))?;

        let desktop_root_id = desktop_root.get_runtime_id().ok();
        let root = match (
            automation.get_focused_element(),
            automation.get_control_view_walker(),
        ) {
            (Ok(focused), Ok(walker)) => {
                let mut curr = focused;
                for _ in 0..64 {
                    match walker.get_parent(&curr) {
                        Ok(parent)
                            if desktop_root_id.is_some()
                                && parent.get_runtime_id().ok() == desktop_root_id =>
                        {
                            break;
                        }
                        Ok(parent) => curr = parent,
                        Err(_) => break,
                    }
                }
                curr
            }
            _ => desktop_root,
        };

        read_tree_from_root(automation, root, max_nodes, elements)
    }

    fn read_tree_for_window_native(
        automation: &UIAutomation,
        hwnd: isize,
        max_nodes: usize,
        elements: &mut HashMap<String, UIElement>,
    ) -> CuResult<A11ySnapshot> {
        elements.clear();
        let root = automation
            .element_from_handle(uiautomation::types::Handle::from(hwnd))
            .map_err(|err| {
                CuError::Backend(format!("UIA element_from_handle({hwnd}) failed: {err}"))
            })?;
        read_tree_from_root(automation, root, max_nodes, elements)
    }

    fn read_tree_from_root(
        automation: &UIAutomation,
        root: UIElement,
        max_nodes: usize,
        elements: &mut HashMap<String, UIElement>,
    ) -> CuResult<A11ySnapshot> {
        elements.clear();

        let cache_req = automation
            .create_cache_request()
            .map_err(|err| CuError::Backend(format!("UIA create_cache_request failed: {err}")))?;
        for prop in [
            UIProperty::ControlType,
            UIProperty::Name,
            UIProperty::BoundingRectangle,
            UIProperty::IsPassword,
            UIProperty::IsEnabled,
            UIProperty::IsOffscreen,
            UIProperty::ValueValue,
            UIProperty::HasKeyboardFocus,
            UIProperty::ValueIsReadOnly,
        ] {
            let _ = cache_req.add_property(prop);
        }

        let cond = automation
            .create_true_condition()
            .map_err(|err| CuError::Backend(format!("UIA create_true_condition failed: {err}")))?;

        let found = root
            .find_all_build_cache(TreeScope::Subtree, &cond, &cache_req)
            .map_err(|err| CuError::Backend(format!("UIA find_all_build_cache failed: {err}")))?;

        let max_nodes = max_nodes.min(DEFAULT_MAX_A11Y_NODES);
        let mut entries: Vec<(A11yNode, UIElement)> = Vec::new();
        let mut approx_bytes = 0usize;
        let mut truncated = false;

        for elem in found {
            if entries.len() >= max_nodes || approx_bytes >= DEFAULT_MAX_A11Y_BYTES {
                truncated = true;
                break;
            }

            let control_name = elem
                .get_cached_control_type()
                .map(|ct| format!("{ct:?}"))
                .unwrap_or_default();
            let role = map_control_type_name(&control_name).to_string();

            let is_offscreen = elem.is_cached_offscreen().unwrap_or(false);
            if is_offscreen {
                continue;
            }

            let name = elem
                .get_cached_name()
                .ok()
                .map(|s| s.trim().to_string())
                .unwrap_or_default();

            let is_pwd = elem.is_cached_password().unwrap_or(false);
            let redact = is_password_control(is_pwd, &control_name)
                || (!name.is_empty() && is_password_control(false, &name));

            let mut text = if redact {
                String::new()
            } else {
                elem.get_cached_property_value(UIProperty::ValueValue)
                    .ok()
                    .and_then(|v| v.get_string().ok())
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            if is_pin_like_value(&role, &name, &text) {
                text.clear();
            }

            let (x, y, w, h) = elem
                .get_cached_bounding_rectangle()
                .ok()
                .map(|r| {
                    (
                        r.get_left(),
                        r.get_top(),
                        r.get_width().max(0),
                        r.get_height().max(0),
                    )
                })
                .unwrap_or((0, 0, 0, 0));

            let _ = elem.is_cached_enabled().unwrap_or(true);
            let focused = elem.has_cached_keyboard_focus().unwrap_or(false);
            let is_read_only = elem
                .get_cached_property_value(UIProperty::ValueIsReadOnly)
                .ok()
                .and_then(|v| TryInto::<bool>::try_into(v).ok());
            let editable = is_editable_uia_node(&role, is_read_only);

            let node = A11yNode {
                role,
                name,
                text,
                x,
                y,
                w,
                h,
                editable,
                focused,
            };

            approx_bytes += node.role.len() + node.name.len() + node.text.len() + 32;
            entries.push((node, elem));
        }

        *elements = build_node_ref_map(&entries);
        let nodes = entries.into_iter().map(|(node, _)| node).collect();

        Ok(A11ySnapshot { nodes, truncated })
    }

    fn invoke_native(elements: &HashMap<String, UIElement>, node_id: &str) -> CuResult<()> {
        let normalized_id = axp_cu_core::normalize_a11y_node_id(node_id);
        let elem = elements.get(normalized_id).ok_or_else(|| {
            CuError::InvalidInput(format!(
                "UIA node '{node_id}' not found in current snapshot"
            ))
        })?;

        if let Ok(pattern) = elem.get_pattern::<UIInvokePattern>() {
            return pattern
                .invoke()
                .map_err(|err| CuError::Backend(format!("UIA invoke failed: {err}")));
        }
        if let Ok(pattern) = elem.get_pattern::<UITogglePattern>() {
            return pattern
                .toggle()
                .map_err(|err| CuError::Backend(format!("UIA toggle failed: {err}")));
        }
        if let Ok(pattern) = elem.get_pattern::<UISelectionItemPattern>() {
            return pattern
                .select()
                .map_err(|err| CuError::Backend(format!("UIA select failed: {err}")));
        }

        Err(CuError::Unsupported(format!(
            "UIA node '{node_id}' does not support Invoke, Toggle, or SelectionItem"
        )))
    }

    fn set_value_native(
        elements: &HashMap<String, UIElement>,
        node_id: &str,
        text: &str,
    ) -> CuResult<()> {
        let normalized_id = axp_cu_core::normalize_a11y_node_id(node_id);
        let elem = elements.get(normalized_id).ok_or_else(|| {
            CuError::InvalidInput(format!(
                "UIA node '{node_id}' not found in current snapshot"
            ))
        })?;

        let pattern = elem.get_pattern::<UIValuePattern>().map_err(|err| {
            CuError::Unsupported(format!(
                "UIA node '{node_id}' does not support ValuePattern: {err}"
            ))
        })?;
        pattern
            .set_value(text)
            .map_err(|err| CuError::Backend(format!("UIA set_value failed: {err}")))
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::{A11ySnapshot, CuError, CuResult};

    pub struct UiaWorker;

    impl UiaWorker {
        #[must_use]
        pub fn new() -> Self {
            Self
        }

        pub async fn read_tree(&self) -> CuResult<A11ySnapshot> {
            Err(CuError::Unsupported(
                "native Windows UIA is only available on Windows".to_string(),
            ))
        }

        pub async fn read_tree_for_window(&self, _hwnd: isize) -> CuResult<A11ySnapshot> {
            Err(CuError::Unsupported(
                "native Windows UIA is only available on Windows".to_string(),
            ))
        }

        pub async fn focused_node(&self) -> CuResult<Option<axp_cu_core::A11yNode>> {
            Err(CuError::Unsupported(
                "native Windows UIA is only available on Windows".to_string(),
            ))
        }

        pub async fn invoke(&self, _node_id: String) -> CuResult<()> {
            Err(CuError::Unsupported(
                "native Windows UIA is only available on Windows".to_string(),
            ))
        }

        pub async fn set_value(&self, _node_id: String, _text: String) -> CuResult<()> {
            Err(CuError::Unsupported(
                "native Windows UIA is only available on Windows".to_string(),
            ))
        }

        pub fn subscribe_focus(
            &self,
            _tx: tokio::sync::mpsc::Sender<axp_cu_core::A11yEvent>,
        ) -> CuResult<Option<axp_cu_core::A11yEventSubscription>> {
            Ok(None)
        }
    }
}

pub(crate) use imp::UiaWorker;

#[cfg(test)]
mod tests {
    use axp_cu_core::A11yNode;

    use super::{
        build_node_ref_map, is_editable_uia_node, is_password_control, is_pin_like_value,
        map_control_type_name,
    };

    #[test]
    fn maps_control_type_names_with_or_without_prefix() {
        assert_eq!(map_control_type_name("ControlType.Button"), "button");
        assert_eq!(map_control_type_name("controltype.Edit"), "edit");
        assert_eq!(map_control_type_name("ControlType.Text"), "static-text");
        assert_eq!(map_control_type_name("CheckBox"), "checkbox");
        assert_eq!(map_control_type_name("  TabItem  "), "tabitem");
        assert_eq!(map_control_type_name("SomethingElse"), "unknown");
    }

    #[test]
    fn detects_password_controls() {
        assert!(is_password_control(true, "Edit"));
        assert!(is_password_control(false, "PasswordBox"));
        assert!(is_password_control(false, "Enter PIN"));
        assert!(!is_password_control(false, "Username"));
    }

    #[test]
    fn pin_is_only_redacted_as_a_word() {
        for name in [
            "PIN",
            "Pin:",
            "6-digit pin",
            "PIN code",
            "PinCode",
            "PinBox",
            "PinEntry",
            "UserPin",
            "card_pin2",
            "userpin",
            "userspin",
            "cardpin",
            "atmpin",
            "newpin",
            "oldpin",
            "mypin",
            "loginpin",
            "confirmpin",
            "debitpin",
            "nombor pin",
            "no pin",
            "kod pin",
            "Shipping PIN",
            "shippingpin",
        ] {
            for name in [name.to_string(), name.to_uppercase(), name.to_lowercase()] {
                assert!(is_password_control(false, &name), "{name}");
            }
        }
        assert!(is_password_control(false, "UserPinEntry"));
    }

    #[test]
    fn ordinary_words_with_pin_are_not_redacted() {
        for name in [
            "Spinner",
            "Spin",
            "Shipping",
            "Shipping address",
            "Shopping",
            "Mapping",
            "Opinion",
            "Typing",
            "Typing speed",
            "Pinterest",
            "Pineapple",
            "Pinned",
        ] {
            for name in [name.to_string(), name.to_uppercase(), name.to_lowercase()] {
                assert!(!is_password_control(false, &name), "{name}");
                assert!(!is_pin_like_value("edit", &name, "50480"), "{name}");
            }
        }
    }

    #[test]
    fn short_digit_values_are_redacted_in_pin_edit_fields() {
        for value in ["1234", "123456", "12345678"] {
            assert!(is_pin_like_value("edit", "userpinentry", value), "{value}");
            assert!(
                is_pin_like_value("edit", "shippingpincode", value),
                "{value}"
            );
        }
        for value in ["", "123", "123456789", "12a4"] {
            assert!(!is_pin_like_value("edit", "userpinentry", value), "{value}");
        }
        assert!(!is_pin_like_value("static-text", "userpinentry", "1234"));
        assert!(!is_pin_like_value("edit", "Postcode", "50480"));
    }

    #[test]
    fn editable_uia_node_respects_role_and_read_only() {
        assert!(is_editable_uia_node("edit", None));
        assert!(is_editable_uia_node("edit", Some(false)));
        assert!(!is_editable_uia_node("edit", Some(true)));
        assert!(is_editable_uia_node("document", None));
        assert!(!is_editable_uia_node("document", Some(true)));
        assert!(!is_editable_uia_node("button", None));
        assert!(!is_editable_uia_node("static-text", Some(false)));
    }

    #[test]
    fn build_node_ref_map_uses_dash_suffix_for_duplicates() {
        let mk = |role: &str, name: &str| A11yNode {
            role: role.to_string(),
            name: name.to_string(),
            text: String::new(),
            x: 10,
            y: 20,
            w: 100,
            h: 30,
            editable: false,
            focused: false,
        };
        let n1 = mk("button", "Save");
        let n2 = mk("button", "Save");
        let n3 = mk("button", "Save");
        let base = axp_cu_core::stable_node_base_id(&n1);
        let map = build_node_ref_map(&[(n1, 1usize), (n2, 2usize), (n3, 3usize)]);
        assert_eq!(map.get(&base), Some(&1));
        assert_eq!(map.get(&format!("{base}-2")), Some(&2));
        assert_eq!(map.get(&format!("{base}-3")), Some(&3));
        assert!(!map.contains_key(&format!("{base}#2")));
    }
}
