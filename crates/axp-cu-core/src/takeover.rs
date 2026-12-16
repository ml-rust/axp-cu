//! User-takeover detection via cursor drift and double-Escape polling.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, watch};

use crate::error::{CuError, CuResult};
use crate::traits::ScreenCapture;
use crate::types::InputCoordSpace;

/// Cause of an automatic or manual user-takeover pause event.
#[derive(Debug, Clone, PartialEq)]
pub enum TakeoverReason {
    CursorMoved {
        expected: (f64, f64),
        observed: (f64, f64),
        distance_px: f64,
    },
    DoubleEscape,
    Manual,
}

/// Emitted when [`UserTakeoverMonitor`] detects user intervention.
#[derive(Debug, Clone)]
pub struct TakeoverEvent {
    pub reason: TakeoverReason,
    pub at: Instant,
}

/// Configuration for [`UserTakeoverMonitor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TakeoverConfig {
    /// Background polling interval in milliseconds.
    pub poll_interval_ms: u64,
    /// Minimum Euclidean cursor drift in backend native coordinates to trigger takeover.
    pub drift_threshold_px: f64,
    /// Grace period after an agent cursor motion completes before drift checks resume.
    pub agent_grace_ms: u64,
    /// Maximum interval between two Escape rising edges to trigger `DoubleEscape`.
    pub double_escape_window_ms: u64,
}

impl Default for TakeoverConfig {
    fn default() -> Self {
        Self {
            poll_interval_ms: 40,
            drift_threshold_px: 18.0,
            agent_grace_ms: 150,
            double_escape_window_ms: 500,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ExpectedCursor {
    x: f64,
    y: f64,
    coord_space: InputCoordSpace,
}

#[derive(Debug, Default)]
struct TakeoverState {
    paused: bool,
    in_flight_motions: usize,
    expected_cursor: Option<ExpectedCursor>,
    grace_until: Option<Instant>,
    last_escape_pressed: bool,
    last_escape_rise: Option<Instant>,
}

/// Monitors cursor drift and double-Escape key presses to pause agent automation
/// when a human user takes over control.
pub struct UserTakeoverMonitor {
    config: TakeoverConfig,
    state: Arc<Mutex<TakeoverState>>,
    event_tx: watch::Sender<Option<TakeoverEvent>>,
    event_rx: watch::Receiver<Option<TakeoverEvent>>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
}

impl UserTakeoverMonitor {
    /// Starts background cursor and Escape polling against `backend`.
    ///
    /// # Errors
    ///
    /// Returns [`CuError::Backend`] if called outside an active Tokio runtime.
    pub fn start<B: ScreenCapture + ?Sized + 'static>(
        backend: Arc<B>,
        config: TakeoverConfig,
    ) -> CuResult<Self> {
        let handle = tokio::runtime::Handle::try_current().map_err(|err| {
            CuError::Backend(format!(
                "UserTakeoverMonitor::start requires an active Tokio runtime: {err}"
            ))
        })?;

        let (event_tx, event_rx) = watch::channel(None);
        let state = Arc::new(Mutex::new(TakeoverState::default()));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());

        let loop_state = Arc::clone(&state);
        let loop_tx = event_tx.clone();
        let loop_stopped = Arc::clone(&stopped);
        let loop_notify = Arc::clone(&stop_notify);

        handle.spawn(async move {
            run_takeover_loop(
                backend,
                config,
                loop_state,
                loop_tx,
                loop_stopped,
                loop_notify,
            )
            .await;
        });

        Ok(Self {
            config,
            state,
            event_tx,
            event_rx,
            stopped,
            stop_notify,
        })
    }

    /// Marks the beginning of an agent-driven pointer motion, suppressing
    /// cursor-drift takeover detection until [`Self::end_agent_motion`] is called.
    pub fn begin_agent_motion(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.in_flight_motions = guard.in_flight_motions.saturating_add(1);
    }

    /// Completes an agent-driven pointer motion at `(x, y)` in `coord_space`
    /// and starts the post-motion grace window.
    pub fn end_agent_motion(&self, x: f64, y: f64, coord_space: InputCoordSpace) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.in_flight_motions = guard.in_flight_motions.saturating_sub(1);
        if x.is_finite() && y.is_finite() {
            guard.expected_cursor = Some(ExpectedCursor { x, y, coord_space });
            guard.grace_until =
                Some(Instant::now() + Duration::from_millis(self.config.agent_grace_ms));
        }
    }

    /// Records the expected cursor position `(x, y)` in `coord_space` after an
    /// instantaneous agent pointer action and starts the grace window.
    pub fn notify_agent_cursor(&self, x: f64, y: f64, coord_space: InputCoordSpace) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if x.is_finite() && y.is_finite() {
            guard.expected_cursor = Some(ExpectedCursor { x, y, coord_space });
            guard.grace_until =
                Some(Instant::now() + Duration::from_millis(self.config.agent_grace_ms));
        }
    }

    /// Feeds the current Escape key state into the rising-edge (`false -> true`)
    /// double-Escape detector.
    pub fn record_escape_state(&self, pressed: bool) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        record_escape_locked(&mut guard, &self.event_tx, self.config, pressed);
    }

    /// Manually pauses the monitor with [`TakeoverReason::Manual`].
    pub fn trigger_manual(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        emit_takeover_locked(&mut guard, &self.event_tx, TakeoverReason::Manual);
    }

    /// Clears the paused state, resets the expected cursor and Escape detector,
    /// and clears the latest event.
    pub fn reset(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.paused = false;
        guard.expected_cursor = None;
        guard.grace_until = None;
        guard.last_escape_rise = None;
        let _ = self.event_tx.send(None);
    }

    /// Returns `true` if a takeover event has paused the monitor.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paused
    }

    /// Returns the active [`TakeoverEvent`], if any.
    #[must_use]
    pub fn latest(&self) -> Option<TakeoverEvent> {
        self.event_rx.borrow().clone()
    }

    /// Subscribes to takeover event changes.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Option<TakeoverEvent>> {
        self.event_rx.clone()
    }

    /// Signals the background polling loop to stop.
    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.stop_notify.notify_one();
        }
    }
}

impl Drop for UserTakeoverMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn emit_takeover_locked(
    state: &mut TakeoverState,
    tx: &watch::Sender<Option<TakeoverEvent>>,
    reason: TakeoverReason,
) {
    if state.paused {
        return;
    }
    state.paused = true;
    let event = TakeoverEvent {
        reason,
        at: Instant::now(),
    };
    let _ = tx.send(Some(event));
}

fn record_escape_locked(
    state: &mut TakeoverState,
    tx: &watch::Sender<Option<TakeoverEvent>>,
    config: TakeoverConfig,
    pressed: bool,
) {
    let rising_edge = pressed && !state.last_escape_pressed;
    state.last_escape_pressed = pressed;
    if !rising_edge || state.paused {
        return;
    }

    let now = Instant::now();
    let window = Duration::from_millis(config.double_escape_window_ms);
    if let Some(prev_rise) = state.last_escape_rise
        && now.saturating_duration_since(prev_rise) <= window
    {
        state.last_escape_rise = None;
        emit_takeover_locked(state, tx, TakeoverReason::DoubleEscape);
        return;
    }
    state.last_escape_rise = Some(now);
}

async fn run_takeover_loop<B: ScreenCapture + ?Sized + 'static>(
    backend: Arc<B>,
    config: TakeoverConfig,
    state: Arc<Mutex<TakeoverState>>,
    event_tx: watch::Sender<Option<TakeoverEvent>>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
) {
    loop {
        if stopped.load(Ordering::Acquire) {
            break;
        }

        let cursor_res = tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            res = backend.cursor_state() => res,
        };

        if stopped.load(Ordering::Acquire) {
            break;
        }

        if let Ok(Some(cs)) = cursor_res {
            let mut guard = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.paused
                && guard.in_flight_motions == 0
                && let Some(expected) = guard.expected_cursor
                && expected.coord_space == cs.coord_space
                && guard
                    .grace_until
                    .is_none_or(|deadline| Instant::now() >= deadline)
            {
                let obs = (f64::from(cs.x), f64::from(cs.y));
                let dist = (obs.0 - expected.x).hypot(obs.1 - expected.y);
                if dist > config.drift_threshold_px {
                    emit_takeover_locked(
                        &mut guard,
                        &event_tx,
                        TakeoverReason::CursorMoved {
                            expected: (expected.x, expected.y),
                            observed: obs,
                            distance_px: dist,
                        },
                    );
                }
            }
        }

        let esc_res = tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            res = backend.is_escape_pressed() => res,
        };

        if stopped.load(Ordering::Acquire) {
            break;
        }

        if let Ok(Some(pressed)) = esc_res {
            let mut guard = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            record_escape_locked(&mut guard, &event_tx, config, pressed);
        }

        if config.poll_interval_ms > 0 {
            tokio::select! {
                biased;
                _ = stop_notify.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(config.poll_interval_ms)) => {}
            }
        } else {
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::BoxFuture;
    use crate::types::{CursorState, Screenshot};

    struct MockInputBackend {
        cursor: Mutex<Option<CursorState>>,
        escape_pressed: AtomicBool,
        escape_supported: bool,
    }

    impl MockInputBackend {
        fn new(cursor: Option<CursorState>, escape_supported: bool) -> Self {
            Self {
                cursor: Mutex::new(cursor),
                escape_pressed: AtomicBool::new(false),
                escape_supported,
            }
        }

        fn set_cursor(&self, state: Option<CursorState>) {
            *self
                .cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = state;
        }
    }

    impl ScreenCapture for MockInputBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Unsupported("unused".into())) })
        }

        fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
            let cs = *self
                .cursor
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Box::pin(async move { Ok(cs) })
        }

        fn is_escape_pressed(&self) -> BoxFuture<'_, CuResult<Option<bool>>> {
            let val = if self.escape_supported {
                Some(self.escape_pressed.load(Ordering::SeqCst))
            } else {
                None
            };
            Box::pin(async move { Ok(val) })
        }
    }

    #[test]
    fn start_outside_tokio_runtime_returns_error() {
        let backend = Arc::new(MockInputBackend::new(None, false));
        let res = UserTakeoverMonitor::start(backend, TakeoverConfig::default());
        assert!(matches!(res, Err(CuError::Backend(_))));
    }

    #[tokio::test]
    async fn none_cursor_and_unsupported_escape_never_false_trigger() {
        let backend = Arc::new(MockInputBackend::new(None, false));
        let monitor = UserTakeoverMonitor::start(
            backend,
            TakeoverConfig {
                poll_interval_ms: 5,
                ..TakeoverConfig::default()
            },
        )
        .expect("start monitor");

        monitor.notify_agent_cursor(100.0, 100.0, InputCoordSpace::PhysicalPixels);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!monitor.is_paused());
        assert!(monitor.latest().is_none());
        monitor.stop();
    }

    #[tokio::test]
    async fn in_flight_motion_suppresses_drift_until_ended_and_grace_expires() {
        let backend = Arc::new(MockInputBackend::new(
            Some(CursorState {
                x: 100,
                y: 100,
                coord_space: InputCoordSpace::PhysicalPixels,
                shape: None,
            }),
            false,
        ));
        let monitor = UserTakeoverMonitor::start(
            Arc::clone(&backend),
            TakeoverConfig {
                poll_interval_ms: 5,
                drift_threshold_px: 15.0,
                agent_grace_ms: 30,
                double_escape_window_ms: 500,
            },
        )
        .expect("start monitor");

        monitor.notify_agent_cursor(100.0, 100.0, InputCoordSpace::PhysicalPixels);
        monitor.begin_agent_motion();
        // Move cursor far away while drag is in flight — must NOT trigger takeover.
        backend.set_cursor(Some(CursorState {
            x: 500,
            y: 500,
            coord_space: InputCoordSpace::PhysicalPixels,
            shape: None,
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!monitor.is_paused());

        // End drag at (500, 500) -> grace starts; still must not trigger.
        monitor.end_agent_motion(500.0, 500.0, InputCoordSpace::PhysicalPixels);
        tokio::time::sleep(Duration::from_millis(45)).await;
        assert!(!monitor.is_paused());

        // Now user moves cursor 50px away after grace expires -> triggers CursorMoved.
        backend.set_cursor(Some(CursorState {
            x: 550,
            y: 500,
            coord_space: InputCoordSpace::PhysicalPixels,
            shape: None,
        }));
        let mut rx = monitor.subscribe();
        rx.wait_for(|opt| opt.is_some())
            .await
            .expect("takeover event");

        assert!(monitor.is_paused());
        let ev = monitor.latest().expect("latest");
        assert!(matches!(
            ev.reason,
            TakeoverReason::CursorMoved {
                expected: (500.0, 500.0),
                observed: (550.0, 500.0),
                distance_px,
            } if (distance_px - 50.0).abs() < 1e-6
        ));

        monitor.reset();
        assert!(!monitor.is_paused());
        assert!(monitor.latest().is_none());
        monitor.stop();
    }

    #[tokio::test]
    async fn mismatched_coord_space_does_not_false_trigger() {
        let backend = Arc::new(MockInputBackend::new(
            Some(CursorState {
                x: 200,
                y: 200,
                coord_space: InputCoordSpace::LogicalPoints,
                shape: None,
            }),
            false,
        ));
        let monitor = UserTakeoverMonitor::start(
            backend,
            TakeoverConfig {
                poll_interval_ms: 5,
                agent_grace_ms: 0,
                ..TakeoverConfig::default()
            },
        )
        .expect("start monitor");

        monitor.notify_agent_cursor(400.0, 400.0, InputCoordSpace::PhysicalPixels);
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(!monitor.is_paused());
        monitor.stop();
    }

    #[tokio::test]
    async fn rising_edge_double_escape_triggers_but_held_escape_does_not() {
        let backend = Arc::new(MockInputBackend::new(None, true));
        let monitor = UserTakeoverMonitor::start(
            backend,
            TakeoverConfig {
                poll_interval_ms: 5,
                double_escape_window_ms: 400,
                ..TakeoverConfig::default()
            },
        )
        .expect("start monitor");

        // Holding Escape across multiple polls is a single rising edge -> no trigger.
        monitor.record_escape_state(true);
        monitor.record_escape_state(true);
        monitor.record_escape_state(true);
        assert!(!monitor.is_paused());

        // Release and press again within window -> triggers DoubleEscape.
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        assert!(monitor.is_paused());
        assert_eq!(
            monitor.latest().expect("latest").reason,
            TakeoverReason::DoubleEscape
        );

        monitor.reset();
        assert!(!monitor.is_paused());
        monitor.trigger_manual();
        assert!(monitor.is_paused());
        assert_eq!(
            monitor.latest().expect("latest").reason,
            TakeoverReason::Manual
        );
        monitor.stop();
    }
}
