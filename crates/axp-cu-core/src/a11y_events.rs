//! Event-driven OS accessibility push types and RAII subscription handle.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Category of an OS accessibility event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum A11yEventKind {
    /// Keyboard/input focus moved to a different accessibility element.
    FocusChanged,
    /// A top-level window was activated or brought to the foreground.
    WindowActivated,
    /// The accessibility tree structure changed (children added or removed).
    TreeChanged,
    /// An accessibility element's state changed (e.g. focused, active, showing).
    StateChanged,
}

/// An OS accessibility change event emitted by a backend listener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct A11yEvent {
    /// Event category.
    pub kind: A11yEventKind,
    /// Event timestamp in milliseconds since the Unix epoch.
    pub timestamp_ms: u64,
    /// Name of the application that emitted the event, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// Optional backend-specific detail or element summary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// RAII subscription handle for OS-level accessibility event monitoring.
///
/// Dropping this handle invokes the backend cancel closure so background
/// listeners wake, deregister, and join cleanly.
pub struct A11yEventSubscription {
    cancel: Option<Box<dyn FnOnce() + Send>>,
}

impl A11yEventSubscription {
    /// Creates a new subscription with a cancel closure invoked on [`Drop`].
    #[must_use]
    pub fn new(cancel: Box<dyn FnOnce() + Send>) -> Self {
        Self {
            cancel: Some(cancel),
        }
    }
}

impl fmt::Debug for A11yEventSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("A11yEventSubscription")
            .field("active", &self.cancel.is_some())
            .finish()
    }
}

impl Drop for A11yEventSubscription {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn a11y_event_serde_round_trip() {
        let events = [
            A11yEvent {
                kind: A11yEventKind::FocusChanged,
                timestamp_ms: 1_700_000_000_000,
                app_name: Some("firefox".to_string()),
                detail: Some("Address Bar".to_string()),
            },
            A11yEvent {
                kind: A11yEventKind::WindowActivated,
                timestamp_ms: 1_700_000_000_100,
                app_name: None,
                detail: None,
            },
            A11yEvent {
                kind: A11yEventKind::TreeChanged,
                timestamp_ms: 1_700_000_000_200,
                app_name: Some("code".to_string()),
                detail: None,
            },
            A11yEvent {
                kind: A11yEventKind::StateChanged,
                timestamp_ms: 1_700_000_000_300,
                app_name: None,
                detail: Some("focused=true".to_string()),
            },
        ];

        for event in events {
            let json = serde_json::to_string(&event).expect("serialize A11yEvent");
            let decoded: A11yEvent = serde_json::from_str(&json).expect("deserialize A11yEvent");
            assert_eq!(decoded, event);
        }

        let json_minimal = r#"{"kind":"focus_changed","timestamp_ms":42}"#;
        let decoded: A11yEvent = serde_json::from_str(json_minimal).expect("deserialize minimal");
        assert_eq!(decoded.kind, A11yEventKind::FocusChanged);
        assert_eq!(decoded.timestamp_ms, 42);
        assert_eq!(decoded.app_name, None);
        assert_eq!(decoded.detail, None);
    }

    #[test]
    fn a11y_event_subscription_drop_invokes_cancel_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);

        let sub = A11yEventSubscription::new(Box::new(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(format!("{sub:?}").contains("active: true"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        drop(sub);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
