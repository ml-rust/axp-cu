//! Native D-Bus AT-SPI2 accessibility event push listener for Linux.
//!
//! Pure signal classification helpers compile on all targets so unit tests run
//! everywhere; the `zbus` D-Bus listener is gated on `target_os = "linux"`.

use axp_cu_core::A11yEventKind;

/// AT-SPI2 event names registered with `org.a11y.atspi.Registry.RegisterEvent`.
///
/// Deliberately excludes unfiltered `object:text-changed` and unfiltered
/// `object:state-changed` to prevent blinking-cursor, clock, or terminal storms.
pub const ATSPI_EVENTS: &[&str] = &[
    "focus:",
    "window:activate",
    "object:children-changed",
    "object:state-changed:focused",
    "object:state-changed:active",
    "object:state-changed:showing",
];

/// Classifies an AT-SPI2 D-Bus signal into an [`A11yEventKind`], if relevant.
#[must_use]
pub fn classify_atspi_signal(
    interface: &str,
    member: &str,
    detail: Option<&str>,
) -> Option<A11yEventKind> {
    match interface {
        "org.a11y.atspi.Event.Focus" => Some(A11yEventKind::FocusChanged),
        "org.a11y.atspi.Event.Window" if member == "Activate" => {
            Some(A11yEventKind::WindowActivated)
        }
        "org.a11y.atspi.Event.Object" => match member {
            "ChildrenChanged" => Some(A11yEventKind::TreeChanged),
            "StateChanged" => match detail {
                Some("focused") => Some(A11yEventKind::FocusChanged),
                Some("active" | "showing") => Some(A11yEventKind::StateChanged),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

#[cfg(target_os = "linux")]
mod linux_events {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axp_cu_core::{A11yEvent, A11yEventSubscription, CuError, CuResult};
    use tokio::sync::{Notify, mpsc};
    use zbus::export::futures_core::Stream;
    use zbus::zvariant::OwnedValue;

    use super::{ATSPI_EVENTS, classify_atspi_signal};

    const ATSPI_REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
    const ATSPI_REGISTRY_PATH: &str = "/org/a11y/atspi/registry";
    const ATSPI_REGISTRY_IFACE: &str = "org.a11y.atspi.Registry";
    const STARTUP_TIMEOUT: Duration = Duration::from_secs(2);
    const EVENT_INTERFACES: &[&str] = &[
        "org.a11y.atspi.Event.Focus",
        "org.a11y.atspi.Event.Window",
        "org.a11y.atspi.Event.Object",
    ];

    fn now_unix_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    fn extract_detail(msg: &zbus::Message) -> Option<String> {
        msg.body()
            .deserialize::<(String, i32, i32, OwnedValue, HashMap<String, OwnedValue>)>()
            .ok()
            .map(|(detail, _, _, _, _)| detail)
            .filter(|s| !s.is_empty())
    }

    async fn register_events(conn: &zbus::Connection) -> Result<(), String> {
        let empty_props: &[&str] = &[];
        for &event in ATSPI_EVENTS {
            conn.call_method(
                Some(ATSPI_REGISTRY_BUS),
                ATSPI_REGISTRY_PATH,
                Some(ATSPI_REGISTRY_IFACE),
                "RegisterEvent",
                &(event, empty_props, ""),
            )
            .await
            .map_err(|e| format!("RegisterEvent({event}) failed: {e}"))?;
        }

        let dbus = zbus::fdo::DBusProxy::new(conn)
            .await
            .map_err(|e| format!("DBusProxy::new failed: {e}"))?;
        for &iface in EVENT_INTERFACES {
            let rule = zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .interface(iface)
                .map_err(|e| format!("MatchRule interface({iface}) failed: {e}"))?
                .build();
            dbus.add_match_rule(rule)
                .await
                .map_err(|e| format!("add_match_rule({iface}) failed: {e}"))?;
        }
        Ok(())
    }

    async fn deregister_events(conn: &zbus::Connection) {
        for &event in ATSPI_EVENTS {
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                conn.call_method(
                    Some(ATSPI_REGISTRY_BUS),
                    ATSPI_REGISTRY_PATH,
                    Some(ATSPI_REGISTRY_IFACE),
                    "DeregisterEvent",
                    &(event,),
                ),
            )
            .await;
        }
    }

    pub(crate) fn subscribe_a11y_events_linux(
        tx: mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(Notify::new());
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let thread_shutdown = Arc::clone(&shutdown);
        let thread_notify = Arc::clone(&notify);

        let handle = std::thread::Builder::new()
            .name("axp-cu-atspi-events".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("tokio runtime build failed: {e}")));
                        return;
                    }
                };

                rt.block_on(async move {
                    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
                    let conn = match crate::a11y_dbus::connect_atspi_bus(deadline).await {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = ready_tx.send(Err(e.to_string()));
                            return;
                        }
                    };

                    if let Err(e) = register_events(&conn).await {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }

                    let _ = ready_tx.send(Ok(()));

                    let mut stream = zbus::MessageStream::from(&conn);
                    loop {
                        if thread_shutdown.load(Ordering::Acquire) || tx.is_closed() {
                            break;
                        }

                        let next_msg = tokio::select! {
                            () = thread_notify.notified() => break,
                            item = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)) => item,
                        };

                        let Some(msg_res) = next_msg else {
                            break;
                        };
                        let Ok(msg) = msg_res else {
                            continue;
                        };
                        let header = msg.header();
                        let Some(iface) = header.interface().map(|i| i.as_str()) else {
                            continue;
                        };
                        let Some(member) = header.member().map(|m| m.as_str()) else {
                            continue;
                        };

                        let detail = extract_detail(&msg);
                        let Some(kind) = classify_atspi_signal(iface, member, detail.as_deref())
                        else {
                            continue;
                        };

                        let event = A11yEvent {
                            kind,
                            timestamp_ms: now_unix_ms(),
                            app_name: None,
                            detail,
                        };
                        if tx.try_send(event).is_err() && tx.is_closed() {
                            break;
                        }
                    }

                    deregister_events(&conn).await;
                });
            })
            .map_err(|e| CuError::Backend(format!("failed to spawn AT-SPI event thread: {e}")))?;

        match ready_rx.recv_timeout(STARTUP_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(_)) | Err(_) => {
                shutdown.store(true, Ordering::Release);
                notify.notify_one();
                return Ok(None);
            }
        }

        let mut handle_opt = Some(handle);
        Ok(Some(A11yEventSubscription::new(Box::new(move || {
            shutdown.store(true, Ordering::Release);
            notify.notify_one();
            if let Some(h) = handle_opt.take() {
                let _ = h.join();
            }
        }))))
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux_events::subscribe_a11y_events_linux;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atspi_events_excludes_stormy_unfiltered_signals() {
        assert!(!ATSPI_EVENTS.contains(&"object:text-changed"));
        assert!(!ATSPI_EVENTS.contains(&"object:state-changed"));
        assert_eq!(ATSPI_EVENTS.len(), 6);
    }

    #[test]
    fn classify_atspi_signal_maps_expected_events() {
        assert_eq!(
            classify_atspi_signal("org.a11y.atspi.Event.Focus", "Focus", None),
            Some(A11yEventKind::FocusChanged)
        );
        assert_eq!(
            classify_atspi_signal("org.a11y.atspi.Event.Window", "Activate", None),
            Some(A11yEventKind::WindowActivated)
        );
        assert_eq!(
            classify_atspi_signal("org.a11y.atspi.Event.Window", "Deactivate", None),
            None
        );
        assert_eq!(
            classify_atspi_signal(
                "org.a11y.atspi.Event.Object",
                "ChildrenChanged",
                Some("add")
            ),
            Some(A11yEventKind::TreeChanged)
        );
        assert_eq!(
            classify_atspi_signal(
                "org.a11y.atspi.Event.Object",
                "StateChanged",
                Some("focused")
            ),
            Some(A11yEventKind::FocusChanged)
        );
        assert_eq!(
            classify_atspi_signal(
                "org.a11y.atspi.Event.Object",
                "StateChanged",
                Some("active")
            ),
            Some(A11yEventKind::StateChanged)
        );
        assert_eq!(
            classify_atspi_signal(
                "org.a11y.atspi.Event.Object",
                "StateChanged",
                Some("showing")
            ),
            Some(A11yEventKind::StateChanged)
        );
        assert_eq!(
            classify_atspi_signal(
                "org.a11y.atspi.Event.Object",
                "StateChanged",
                Some("enabled")
            ),
            None
        );
        assert_eq!(
            classify_atspi_signal("org.a11y.atspi.Event.Object", "TextChanged", Some("insert")),
            None
        );
    }
}
