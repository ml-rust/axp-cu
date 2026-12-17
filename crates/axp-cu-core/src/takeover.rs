//! User-takeover detection via cursor drift and double-Escape polling.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, watch};

use crate::error::{CuError, CuResult};
use crate::traits::ScreenCapture;
use crate::types::InputCoordSpace;

/// Hardware-level physical input event (with synthetic/injected events filtered out).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PhysicalInputEvent {
    MouseMove {
        dx: f64,
        dy: f64,
    },
    MouseButton {
        button: u8,
        pressed: bool,
    },
    Key {
        keycode: u32,
        pressed: bool,
        is_escape: bool,
    },
}

/// RAII subscription handle for OS-level physical input monitoring.
///
/// Dropping this handle invokes the backend stop closure so background threads
/// wake and join cleanly.
pub struct PhysicalInputSubscription {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl PhysicalInputSubscription {
    /// Creates a new subscription with a stop closure invoked on [`Drop`].
    #[must_use]
    pub fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self {
            stop: Some(Box::new(stop)),
        }
    }
}

impl fmt::Debug for PhysicalInputSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PhysicalInputSubscription")
            .field("active", &self.stop.is_some())
            .finish()
    }
}

impl Drop for PhysicalInputSubscription {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

/// Cause of an automatic or manual user-takeover pause event.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq)]
pub enum TakeoverReason {
    CursorMoved {
        expected: (f64, f64),
        observed: (f64, f64),
        distance_px: f64,
    },
    DoubleEscape,
    UserMouseMoved,
    UserKeyPressed,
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
    suspended: bool,
    in_flight_motions: usize,
    in_flight_synthetic_escapes: usize,
    escape_suppressed_until: Option<Instant>,
    expected_cursor: Option<ExpectedCursor>,
    grace_until: Option<Instant>,
    last_escape_pressed: bool,
    last_escape_rise: Option<Instant>,
    accumulated_dx: f64,
    accumulated_dy: f64,
    last_phys_move: Option<Instant>,
}

/// Monitors cursor drift and double-Escape key presses to pause agent automation
/// when a human user takes over control.
pub struct UserTakeoverMonitor {
    config: TakeoverConfig,
    state: Arc<Mutex<TakeoverState>>,
    generation_id: Arc<AtomicU64>,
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
        let generation_id = Arc::new(AtomicU64::new(1));
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());

        let loop_state = Arc::clone(&state);
        let loop_gen = Arc::clone(&generation_id);
        let loop_tx = event_tx.clone();
        let loop_stopped = Arc::clone(&stopped);
        let loop_notify = Arc::clone(&stop_notify);

        handle.spawn(async move {
            run_takeover_loop(
                backend,
                config,
                loop_state,
                loop_gen,
                loop_tx,
                loop_stopped,
                loop_notify,
            )
            .await;
        });

        Ok(Self {
            config,
            state,
            generation_id,
            event_tx,
            event_rx,
            stopped,
            stop_notify,
        })
    }

    /// Returns the current monotonic generation ID (starts at `1`).
    #[must_use]
    pub fn generation_id(&self) -> u64 {
        self.generation_id.load(Ordering::Acquire)
    }

    /// Returns `true` if `expected_gen` no longer matches the current generation ID.
    #[must_use]
    pub fn is_stale(&self, expected_gen: u64) -> bool {
        self.generation_id() != expected_gen
    }

    /// Increments and returns the new generation ID.
    pub fn bump_generation(&self) -> u64 {
        self.generation_id.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Processes a hardware-level [`PhysicalInputEvent`], returning `Some(TakeoverEvent)`
    /// if the event triggered a takeover pause.
    pub fn record_physical_event(&self, ev: PhysicalInputEvent) -> Option<TakeoverEvent> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        record_physical_event_locked(
            &mut guard,
            &self.generation_id,
            &self.event_tx,
            self.config,
            ev,
        )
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
        guard.accumulated_dx = 0.0;
        guard.accumulated_dy = 0.0;
        guard.last_phys_move = None;
        if x.is_finite() && y.is_finite() {
            guard.expected_cursor = Some(ExpectedCursor { x, y, coord_space });
            guard.grace_until =
                Some(Instant::now() + Duration::from_millis(self.config.agent_grace_ms));
        } else {
            guard.expected_cursor = None;
            guard.grace_until = None;
        }
    }

    /// Records the expected cursor position `(x, y)` in `coord_space` after an
    /// instantaneous agent pointer action and starts the grace window.
    pub fn notify_agent_cursor(&self, x: f64, y: f64, coord_space: InputCoordSpace) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.accumulated_dx = 0.0;
        guard.accumulated_dy = 0.0;
        guard.last_phys_move = None;
        if x.is_finite() && y.is_finite() {
            guard.expected_cursor = Some(ExpectedCursor { x, y, coord_space });
            guard.grace_until =
                Some(Instant::now() + Duration::from_millis(self.config.agent_grace_ms));
        } else {
            guard.expected_cursor = None;
            guard.grace_until = None;
        }
    }

    /// Suppresses Escape takeover detection for at least `duration` from now.
    pub fn suppress_escape_for(&self, duration: Duration) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let deadline = Instant::now() + duration;
        guard.escape_suppressed_until = Some(
            guard
                .escape_suppressed_until
                .map_or(deadline, |existing| existing.max(deadline)),
        );
        guard.last_escape_rise = None;
    }

    /// Marks the start of a synthetic Escape key sequence.
    pub fn begin_synthetic_escape(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.in_flight_synthetic_escapes = guard.in_flight_synthetic_escapes.saturating_add(1);
        guard.last_escape_rise = None;
    }

    /// Marks the end of a synthetic Escape key sequence and extends the
    /// suppression window by `agent_grace_ms`.
    pub fn end_synthetic_escape(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.in_flight_synthetic_escapes = guard.in_flight_synthetic_escapes.saturating_sub(1);
        let deadline = Instant::now() + Duration::from_millis(self.config.agent_grace_ms);
        guard.escape_suppressed_until = Some(
            guard
                .escape_suppressed_until
                .map_or(deadline, |existing| existing.max(deadline)),
        );
        guard.last_escape_rise = None;
    }

    /// Clears expected cursor and accumulated physical move state without
    /// modifying `paused`, `suspended`, `generation_id`, or `event_tx`.
    pub fn clear_expected_cursor(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.expected_cursor = None;
        guard.grace_until = None;
        guard.accumulated_dx = 0.0;
        guard.accumulated_dy = 0.0;
        guard.last_phys_move = None;
    }

    /// Disarms expected-cursor polling drift (`CursorMoved`, e.g. while waiting
    /// on an LLM round-trip) without stopping the monitor or disarming
    /// `DoubleEscape`. Hardware `UserMouseMoved` events on
    /// `subscribe_physical_input` backends remain governed by `set_suspended`.
    pub fn disarm_cursor_drift(&self) {
        self.clear_expected_cursor();
    }

    /// Suspends or resumes takeover detection without altering `paused` or
    /// `last_escape_pressed`.
    pub fn set_suspended(&self, suspended: bool) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.suspended = suspended;
        guard.expected_cursor = None;
        guard.grace_until = None;
        guard.accumulated_dx = 0.0;
        guard.accumulated_dy = 0.0;
        guard.last_phys_move = None;
        guard.last_escape_rise = None;
    }

    /// Returns `true` if takeover detection is currently suspended.
    #[must_use]
    pub fn is_suspended(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .suspended
    }

    /// Feeds the current Escape key state into the rising-edge (`false -> true`)
    /// double-Escape detector.
    pub fn record_escape_state(&self, pressed: bool) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        record_escape_locked(
            &mut guard,
            &self.generation_id,
            &self.event_tx,
            self.config,
            pressed,
        );
    }

    /// Manually pauses the monitor with [`TakeoverReason::Manual`].
    pub fn trigger_manual(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        emit_takeover_locked(
            &mut guard,
            &self.generation_id,
            &self.event_tx,
            TakeoverReason::Manual,
        );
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
    generation_id: &AtomicU64,
    tx: &watch::Sender<Option<TakeoverEvent>>,
    reason: TakeoverReason,
) -> Option<TakeoverEvent> {
    if state.paused {
        return None;
    }
    state.paused = true;
    state.accumulated_dx = 0.0;
    state.accumulated_dy = 0.0;
    generation_id.fetch_add(1, Ordering::AcqRel);
    let event = TakeoverEvent {
        reason,
        at: Instant::now(),
    };
    let _ = tx.send(Some(event.clone()));
    Some(event)
}

fn record_escape_locked(
    state: &mut TakeoverState,
    generation_id: &AtomicU64,
    tx: &watch::Sender<Option<TakeoverEvent>>,
    config: TakeoverConfig,
    pressed: bool,
) -> Option<TakeoverEvent> {
    let rising_edge = pressed && !state.last_escape_pressed;
    state.last_escape_pressed = pressed;
    if state.paused || state.suspended {
        return None;
    }
    let suppressed = state.in_flight_synthetic_escapes > 0
        || state
            .escape_suppressed_until
            .is_some_and(|deadline| Instant::now() < deadline);
    if suppressed {
        state.last_escape_rise = None;
        return None;
    }
    if !rising_edge {
        return None;
    }

    let now = Instant::now();
    let window = Duration::from_millis(config.double_escape_window_ms);
    if let Some(prev_rise) = state.last_escape_rise
        && now.saturating_duration_since(prev_rise) <= window
    {
        state.last_escape_rise = None;
        return emit_takeover_locked(state, generation_id, tx, TakeoverReason::DoubleEscape);
    }
    state.last_escape_rise = Some(now);
    None
}

fn record_physical_event_locked(
    state: &mut TakeoverState,
    generation_id: &AtomicU64,
    tx: &watch::Sender<Option<TakeoverEvent>>,
    config: TakeoverConfig,
    ev: PhysicalInputEvent,
) -> Option<TakeoverEvent> {
    if state.paused || state.suspended {
        return None;
    }

    match ev {
        PhysicalInputEvent::MouseMove { dx, dy } => {
            if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
                return None;
            }
            let now = Instant::now();
            if state
                .last_phys_move
                .is_some_and(|prev| now.duration_since(prev) > Duration::from_millis(500))
            {
                state.accumulated_dx = 0.0;
                state.accumulated_dy = 0.0;
            }
            state.last_phys_move = Some(now);
            if dx.hypot(dy) >= config.drift_threshold_px {
                return emit_takeover_locked(
                    state,
                    generation_id,
                    tx,
                    TakeoverReason::UserMouseMoved,
                );
            }
            state.accumulated_dx += dx;
            state.accumulated_dy += dy;
            if state.accumulated_dx.hypot(state.accumulated_dy) >= config.drift_threshold_px {
                return emit_takeover_locked(
                    state,
                    generation_id,
                    tx,
                    TakeoverReason::UserMouseMoved,
                );
            }
            None
        }
        PhysicalInputEvent::MouseButton { pressed: true, .. } => {
            emit_takeover_locked(state, generation_id, tx, TakeoverReason::UserMouseMoved)
        }
        PhysicalInputEvent::MouseButton { pressed: false, .. } => None,
        PhysicalInputEvent::Key {
            pressed, is_escape, ..
        } => {
            if is_escape {
                record_escape_locked(state, generation_id, tx, config, pressed)
            } else if pressed {
                emit_takeover_locked(state, generation_id, tx, TakeoverReason::UserKeyPressed)
            } else {
                None
            }
        }
    }
}

async fn run_takeover_loop<B: ScreenCapture + ?Sized + 'static>(
    backend: Arc<B>,
    config: TakeoverConfig,
    state: Arc<Mutex<TakeoverState>>,
    generation_id: Arc<AtomicU64>,
    event_tx: watch::Sender<Option<TakeoverEvent>>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
) {
    let (phys_tx, mut phys_rx) = tokio::sync::mpsc::channel(128);
    if let Ok(Some(_sub)) = backend.subscribe_physical_input(phys_tx) {
        loop {
            if stopped.load(Ordering::Acquire) {
                return;
            }
            tokio::select! {
                biased;
                _ = stop_notify.notified() => return,
                maybe_ev = phys_rx.recv() => {
                    match maybe_ev {
                        Some(ev) => {
                            let mut guard = state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            record_physical_event_locked(
                                &mut guard,
                                &generation_id,
                                &event_tx,
                                config,
                                ev,
                            );
                        }
                        None => break,
                    }
                }
            }
        }
    }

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
                && !guard.suspended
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
                        &generation_id,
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
            record_escape_locked(&mut guard, &generation_id, &event_tx, config, pressed);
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

    #[tokio::test]
    async fn generation_id_fencing_and_physical_events() {
        let backend = Arc::new(MockInputBackend::new(None, false));
        let monitor = UserTakeoverMonitor::start(
            backend,
            TakeoverConfig {
                drift_threshold_px: 10.0,
                double_escape_window_ms: 500,
                ..TakeoverConfig::default()
            },
        )
        .expect("start monitor");

        assert_eq!(monitor.generation_id(), 1);
        assert!(!monitor.is_stale(1));
        assert!(monitor.is_stale(0));

        // Zero movement is ignored.
        assert!(
            monitor
                .record_physical_event(PhysicalInputEvent::MouseMove { dx: 0.0, dy: 0.0 })
                .is_none()
        );
        assert_eq!(monitor.generation_id(), 1);

        // Small movement accumulates, then triggers on threshold.
        assert!(
            monitor
                .record_physical_event(PhysicalInputEvent::MouseMove { dx: 6.0, dy: 0.0 })
                .is_none()
        );
        let ev = monitor
            .record_physical_event(PhysicalInputEvent::MouseMove { dx: 6.0, dy: 0.0 })
            .expect("should trigger on accumulated distance");
        assert_eq!(ev.reason, TakeoverReason::UserMouseMoved);
        assert_eq!(monitor.generation_id(), 2);
        assert!(monitor.is_stale(1));

        // Reset allows new events; physical key press triggers UserKeyPressed.
        monitor.reset();
        let ev = monitor
            .record_physical_event(PhysicalInputEvent::Key {
                keycode: 30,
                pressed: true,
                is_escape: false,
            })
            .expect("should trigger on physical key press");
        assert_eq!(ev.reason, TakeoverReason::UserKeyPressed);
        assert_eq!(monitor.generation_id(), 3);

        // bump_generation increments monotonically.
        assert_eq!(monitor.bump_generation(), 4);
        assert_eq!(monitor.generation_id(), 4);
        monitor.stop();
    }

    #[test]
    fn physical_input_subscription_calls_stop_on_drop() {
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);
        let sub = PhysicalInputSubscription::new(move || {
            called_clone.store(true, Ordering::SeqCst);
        });
        assert!(!called.load(Ordering::SeqCst));
        drop(sub);
        assert!(called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn suppress_escape_for_blocks_double_escape_during_window() {
        let backend = Arc::new(MockInputBackend::new(None, false));
        let monitor = UserTakeoverMonitor::start(
            backend,
            TakeoverConfig {
                poll_interval_ms: 5,
                double_escape_window_ms: 500,
                ..Default::default()
            },
        )
        .unwrap();

        monitor.suppress_escape_for(Duration::from_millis(80));
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        assert!(!monitor.is_paused());

        tokio::time::sleep(Duration::from_millis(100)).await;
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        assert!(monitor.is_paused());
        monitor.stop();
    }

    #[tokio::test]
    async fn synthetic_escape_bracket_suppresses_and_extends_grace() {
        let backend = Arc::new(MockInputBackend::new(None, false));
        let monitor = UserTakeoverMonitor::start(
            backend,
            TakeoverConfig {
                poll_interval_ms: 5,
                agent_grace_ms: 60,
                double_escape_window_ms: 500,
                ..Default::default()
            },
        )
        .unwrap();

        monitor.begin_synthetic_escape();
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        assert!(!monitor.is_paused());

        monitor.end_synthetic_escape();
        // Still within agent_grace_ms tail.
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        assert!(!monitor.is_paused());

        tokio::time::sleep(Duration::from_millis(80)).await;
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        assert!(monitor.is_paused());
        monitor.stop();
    }

    #[tokio::test]
    async fn set_suspended_ignores_events_and_preserves_held_escape_state() {
        let backend = Arc::new(MockInputBackend::new(
            Some(crate::types::CursorState {
                x: 100,
                y: 100,
                coord_space: InputCoordSpace::LogicalPoints,
                shape: None,
            }),
            false,
        ));
        let monitor = UserTakeoverMonitor::start(
            Arc::clone(&backend),
            TakeoverConfig {
                poll_interval_ms: 5,
                drift_threshold_px: 10.0,
                agent_grace_ms: 0,
                double_escape_window_ms: 500,
            },
        )
        .unwrap();

        monitor.notify_agent_cursor(100.0, 100.0, InputCoordSpace::LogicalPoints);
        monitor.set_suspended(true);
        assert!(monitor.is_suspended());

        // Cursor drift and physical events are ignored while suspended.
        backend.set_cursor(Some(crate::types::CursorState {
            x: 500,
            y: 500,
            coord_space: InputCoordSpace::PhysicalPixels,
            shape: None,
        }));
        assert!(
            monitor
                .record_physical_event(PhysicalInputEvent::Key {
                    keycode: 30,
                    pressed: true,
                    is_escape: false,
                })
                .is_none()
        );
        // Escape held down while suspended.
        monitor.record_escape_state(true);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!monitor.is_paused());

        // Resuming while Escape is still held must not fabricate a rising edge.
        monitor.set_suspended(false);
        assert!(!monitor.is_suspended());
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        // Only one rising edge after release should not trigger DoubleEscape.
        monitor.record_escape_state(true);
        assert!(!monitor.is_paused());
        monitor.stop();
    }

    #[tokio::test]
    async fn clear_expected_cursor_preserves_paused_and_end_motion_handles_non_finite() {
        let backend = Arc::new(MockInputBackend::new(None, false));
        let monitor = UserTakeoverMonitor::start(backend, TakeoverConfig::default()).unwrap();

        monitor.trigger_manual();
        assert!(monitor.is_paused());
        monitor.clear_expected_cursor();
        assert!(monitor.is_paused());
        monitor.reset();

        monitor.begin_agent_motion();
        monitor.end_agent_motion(10.0, 20.0, InputCoordSpace::LogicalPoints);
        monitor.begin_agent_motion();
        monitor.end_agent_motion(f64::NAN, 30.0, InputCoordSpace::PhysicalPixels);
        assert!(!monitor.is_paused());
        monitor.stop();
    }

    #[tokio::test]
    async fn disarm_cursor_drift_suppresses_cursor_moved_while_keeping_double_escape() {
        let backend = Arc::new(MockInputBackend::new(
            Some(crate::types::CursorState {
                x: 100,
                y: 100,
                coord_space: InputCoordSpace::PhysicalPixels,
                shape: None,
            }),
            true,
        ));
        let monitor = UserTakeoverMonitor::start(
            Arc::clone(&backend),
            TakeoverConfig {
                poll_interval_ms: 5,
                drift_threshold_px: 18.0,
                agent_grace_ms: 10,
                double_escape_window_ms: 500,
            },
        )
        .unwrap();

        monitor.notify_agent_cursor(100.0, 100.0, InputCoordSpace::PhysicalPixels);
        monitor.disarm_cursor_drift();

        backend.set_cursor(Some(crate::types::CursorState {
            x: 300,
            y: 300,
            coord_space: InputCoordSpace::PhysicalPixels,
            shape: None,
        }));
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(
            !monitor.is_paused(),
            "cursor drift after disarm_cursor_drift must not trigger CursorMoved"
        );

        // DoubleEscape must still trigger takeover.
        monitor.record_escape_state(true);
        monitor.record_escape_state(false);
        monitor.record_escape_state(true);
        let ev = monitor.latest().expect("DoubleEscape event");
        assert_eq!(ev.reason, TakeoverReason::DoubleEscape);
        assert!(monitor.is_paused());
        monitor.stop();
    }
}
