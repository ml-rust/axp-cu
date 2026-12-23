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
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use axp_cu_core::{A11yEvent, A11yEventKind, A11yEventSubscription, CuError, CuResult};
    use tokio::sync::{Notify, mpsc};
    use zbus::export::futures_core::Stream;
    use zbus::zvariant::OwnedValue;

    use super::{ATSPI_EVENTS, classify_atspi_signal};

    const ATSPI_REGISTRY_BUS: &str = "org.a11y.atspi.Registry";
    const ATSPI_REGISTRY_PATH: &str = "/org/a11y/atspi/registry";
    const ATSPI_REGISTRY_IFACE: &str = "org.a11y.atspi.Registry";
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
    /// Wait before the first retry when the accessibility bus is slow, missing, or lost.
    const RETRY_DELAY: Duration = Duration::from_secs(1);
    /// Upper bound for the wait, which doubles after every failed attempt.
    const RETRY_DELAY_MAX: Duration = Duration::from_secs(30);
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

    /// Why one listening attempt ended.
    #[derive(Clone, Copy)]
    enum ListenEnd {
        /// The subscription was cancelled or nobody receives events anymore.
        Stopped,
        /// The bus could not be reached or did not accept the registration.
        NotRegistered,
        /// Events were flowing until the bus connection closed.
        Disconnected,
    }

    /// Repeats `listen` until it reports [`ListenEnd::Stopped`] or `stop` is notified.
    async fn keep_listening<F: Future<Output = ListenEnd>>(
        stop: &Notify,
        mut listen: impl FnMut() -> F,
        first_delay: Duration,
        max_delay: Duration,
    ) {
        let mut delay = first_delay;
        loop {
            match listen().await {
                ListenEnd::Stopped => return,
                ListenEnd::NotRegistered => {}
                ListenEnd::Disconnected => delay = first_delay,
            }
            tokio::select! {
                () = stop.notified() => return,
                () = tokio::time::sleep(delay) => {}
            }
            delay = (delay * 2).min(max_delay);
        }
    }

    async fn connect_and_register() -> Result<zbus::Connection, String> {
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        let conn = crate::a11y_dbus::connect_atspi_bus(deadline)
            .await
            .map_err(|e| e.to_string())?;
        register_events(&conn).await?;
        Ok(conn)
    }

    /// Forwards accessibility events to `tx` until cancelled or disconnected.
    async fn listen(tx: &mpsc::Sender<A11yEvent>, stop: &Notify) -> ListenEnd {
        if tx.is_closed() {
            return ListenEnd::Stopped;
        }
        let conn = tokio::select! {
            () = stop.notified() => return ListenEnd::Stopped,
            conn = connect_and_register() => match conn {
                Ok(conn) => conn,
                Err(_) => return ListenEnd::NotRegistered,
            },
        };
        let mut stream = zbus::MessageStream::from(&conn);

        // Changes made before the registration were not reported, so ask for one refresh.
        let _ = tx.try_send(A11yEvent {
            kind: A11yEventKind::TreeChanged,
            timestamp_ms: now_unix_ms(),
            app_name: None,
            detail: None,
        });

        let end = loop {
            let next_msg = tokio::select! {
                () = stop.notified() => break ListenEnd::Stopped,
                item = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)) => item,
            };

            let Some(msg_res) = next_msg else {
                break ListenEnd::Disconnected;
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
            let Some(kind) = classify_atspi_signal(iface, member, detail.as_deref()) else {
                continue;
            };

            let event = A11yEvent {
                kind,
                timestamp_ms: now_unix_ms(),
                app_name: None,
                detail,
            };
            if tx.try_send(event).is_err() && tx.is_closed() {
                break ListenEnd::Stopped;
            }
        };

        if matches!(end, ListenEnd::Stopped) {
            deregister_events(&conn).await;
        }
        end
    }

    /// Starts a background listener that registers with the AT-SPI2 registry.
    ///
    /// Returns without waiting for the registry: it can be slow or absent while the
    /// desktop starts, so the listener keeps trying for as long as the subscription lives.
    pub(crate) fn subscribe_a11y_events_linux(
        tx: mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| CuError::Backend(format!("tokio runtime build failed: {e}")))?;
        let stop = Arc::new(Notify::new());
        let thread_stop = Arc::clone(&stop);

        let handle = std::thread::Builder::new()
            .name("axp-cu-atspi-events".to_string())
            .spawn(move || {
                rt.block_on(keep_listening(
                    &thread_stop,
                    || listen(&tx, &thread_stop),
                    RETRY_DELAY,
                    RETRY_DELAY_MAX,
                ));
            })
            .map_err(|e| CuError::Backend(format!("failed to spawn AT-SPI event thread: {e}")))?;

        let mut handle_opt = Some(handle);
        Ok(Some(A11yEventSubscription::new(Box::new(move || {
            stop.notify_one();
            if let Some(h) = handle_opt.take() {
                let _ = h.join();
            }
        }))))
    }

    #[cfg(test)]
    mod tests {
        use std::cell::Cell;

        use super::*;

        const TICK: Duration = Duration::from_millis(5);

        /// Runs `keep_listening` over scripted attempts and returns how many were made.
        async fn attempts(script: &[ListenEnd]) -> usize {
            let stop = Notify::new();
            let made = Cell::new(0);
            let run = keep_listening(
                &stop,
                || {
                    let end = script[made.get()];
                    made.set(made.get() + 1);
                    std::future::ready(end)
                },
                TICK,
                TICK * 2,
            );
            tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .expect("listener ends once an attempt reports Stopped");
            made.get()
        }

        #[tokio::test]
        async fn listener_retries_until_the_registry_answers() {
            use ListenEnd::{NotRegistered, Stopped};
            let script = [NotRegistered, NotRegistered, NotRegistered, Stopped];
            assert_eq!(attempts(&script).await, 4);
        }

        #[tokio::test]
        async fn listener_reconnects_after_the_bus_connection_closes() {
            use ListenEnd::{Disconnected, Stopped};
            assert_eq!(attempts(&[Disconnected, Disconnected, Stopped]).await, 3);
        }

        #[tokio::test]
        async fn cancelling_ends_the_wait_between_attempts() {
            let stop = Notify::new();
            stop.notify_one();
            let hour = Duration::from_secs(3600);
            let run = keep_listening(
                &stop,
                || std::future::ready(ListenEnd::NotRegistered),
                hour,
                hour,
            );
            tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .expect("cancelling must not wait for the retry delay");
        }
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
