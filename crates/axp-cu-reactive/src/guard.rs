//! Observation-aware repeat-action guard to prevent infinite action loops.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::candidates::{ActionCandidate, CandidateAction};

/// Configuration for [`RepeatGuard`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepeatGuardConfig {
    /// Maximum consecutive identical actions with an unchanged observation hash before blocking.
    pub max_unchanged_streak: u32,
    /// Maximum consecutive identical actions even when the observation hash is changing.
    pub max_changing_streak: u32,
    /// Normalized Euclidean radius in `[0.0, 1.0]` within which two pointer actions are considered the same target.
    pub spatial_radius_norm: f64,
    /// Rolling window size for observation-hash oscillation detection (disabled when `< 4`).
    pub oscillation_window: usize,
    /// Optional sliding-window rate limit `(max_count, window_ms)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_actions_per_window: Option<(u32, u64)>,
}

impl Default for RepeatGuardConfig {
    fn default() -> Self {
        Self {
            max_unchanged_streak: 3,
            max_changing_streak: 12,
            spatial_radius_norm: 0.008,
            oscillation_window: 8,
            max_actions_per_window: None,
        }
    }
}

/// Decision returned by [`RepeatGuard::check_and_record`] and [`RepeatGuard::check_graduated`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeatVerdict {
    /// Action is allowed to proceed.
    Allow,
    /// Action is one step away from blocking on an unchanged observation streak.
    Stalled {
        /// Current unchanged streak count.
        streak: u32,
        /// Human-readable reason for the stall warning.
        reason: String,
    },
    /// Action was blocked due to an oscillating observation-hash cycle.
    Oscillating {
        /// Detected cycle length (e.g. `2` or `3`).
        cycle_len: usize,
        /// Human-readable reason for escalation.
        reason: String,
    },
    /// Action was blocked because the sliding-window rate limit was exceeded.
    RateLimited {
        /// Number of actions recorded in the current window.
        count: u32,
        /// Window duration in milliseconds.
        window_ms: u64,
        /// Human-readable reason for escalation.
        reason: String,
    },
    /// Action was blocked due to a detected repeat loop.
    Blocked {
        /// Streak count that triggered the block.
        streak: u32,
        /// Human-readable reason for escalation.
        reason: String,
    },
}

impl RepeatVerdict {
    /// Returns `true` if the verdict blocks action execution.
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        matches!(
            self,
            Self::Blocked { .. } | Self::Oscillating { .. } | Self::RateLimited { .. }
        )
    }

    /// Returns the human-readable reason if the verdict is not [`RepeatVerdict::Allow`].
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Allow => None,
            Self::Stalled { reason, .. }
            | Self::Oscillating { reason, .. }
            | Self::RateLimited { reason, .. }
            | Self::Blocked { reason, .. } => Some(reason.as_str()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ActionKind {
    Click,
    Type,
    Hotkey,
    Scroll,
    Drag,
    Semantic,
}

/// Normalized action signature used by [`RepeatGuard`] to compare consecutive actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionFingerprint {
    kind: ActionKind,
    label_or_key: Option<String>,
    coords: Option<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end_coords: Option<(f64, f64)>,
}

impl ActionFingerprint {
    /// Builds an [`ActionFingerprint`] from an [`ActionCandidate`] and frame dimensions.
    #[must_use]
    pub fn from_candidate(action: &ActionCandidate, frame_w: u32, frame_h: u32) -> Self {
        let w = f64::from(frame_w.max(1));
        let h = f64::from(frame_h.max(1));
        let norm = |x: f32, y: f32| -> (f64, f64) {
            let nx = if x.is_finite() {
                (f64::from(x) / w).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ny = if y.is_finite() {
                (f64::from(y) / h).clamp(0.0, 1.0)
            } else {
                0.0
            };
            (nx, ny)
        };

        match &action.action {
            CandidateAction::Click { x, y } => Self {
                kind: ActionKind::Click,
                label_or_key: action.label.clone(),
                coords: Some(norm(*x, *y)),
                end_coords: None,
            },
            CandidateAction::Type { x, y, text } => Self {
                kind: ActionKind::Type,
                label_or_key: text.clone().or_else(|| action.label.clone()),
                coords: Some(norm(*x, *y)),
                end_coords: None,
            },
            CandidateAction::Hotkey { keys } => Self {
                kind: ActionKind::Hotkey,
                label_or_key: Some(keys.join("+")),
                coords: None,
                end_coords: None,
            },
            CandidateAction::Scroll { x, y, dx, dy } => Self {
                kind: ActionKind::Scroll,
                label_or_key: Some(format!("{dx},{dy}")),
                coords: Some(norm(*x, *y)),
                end_coords: None,
            },
            CandidateAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            } => Self {
                kind: ActionKind::Drag,
                label_or_key: action.label.clone(),
                coords: Some(norm(*from_x, *from_y)),
                end_coords: Some(norm(*to_x, *to_y)),
            },
            CandidateAction::Semantic { capability, .. } => Self {
                kind: ActionKind::Semantic,
                label_or_key: Some(capability.clone()),
                coords: None,
                end_coords: None,
            },
        }
    }

    fn matches(&self, other: &Self, spatial_radius_norm: f64) -> bool {
        if self.kind != other.kind {
            return false;
        }
        match (self.coords, other.coords) {
            (Some((ax, ay)), Some((bx, by))) => {
                let dist = (ax - bx).hypot(ay - by);
                if dist > spatial_radius_norm {
                    return false;
                }
                if let (Some((aex, aey)), Some((bex, bey))) = (self.end_coords, other.end_coords) {
                    let end_dist = (aex - bex).hypot(aey - bey);
                    if end_dist > spatial_radius_norm {
                        return false;
                    }
                } else if self.end_coords.is_some() != other.end_coords.is_some() {
                    return false;
                }
                match (&self.label_or_key, &other.label_or_key) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
            }
            (None, None) => self.label_or_key == other.label_or_key,
            _ => false,
        }
    }
}

/// Stateful, observation-aware repeat-action guard.
#[derive(Debug, Clone)]
pub struct RepeatGuard {
    config: RepeatGuardConfig,
    last_action: Option<ActionFingerprint>,
    last_obs_hash: u64,
    unchanged_streak: u32,
    changing_streak: u32,
    obs_history: VecDeque<u64>,
    action_timestamps: VecDeque<Instant>,
}

impl RepeatGuard {
    /// Creates a new [`RepeatGuard`] with the given configuration.
    #[must_use]
    pub fn new(config: RepeatGuardConfig) -> Self {
        Self {
            config,
            last_action: None,
            last_obs_hash: 0,
            unchanged_streak: 0,
            changing_streak: 0,
            obs_history: VecDeque::new(),
            action_timestamps: VecDeque::new(),
        }
    }

    /// Checks whether `action` at `(frame_w, frame_h)` with observation `obs_hash`
    /// constitutes a repeat loop, and records it.
    pub fn check_and_record(
        &mut self,
        action: &ActionCandidate,
        frame_w: u32,
        frame_h: u32,
        obs_hash: u64,
    ) -> RepeatVerdict {
        self.check_internal(action, frame_w, frame_h, obs_hash, false, Instant::now())
    }

    /// Deterministic variant of [`Self::check_and_record`] using an explicit `now` timestamp.
    pub fn check_and_record_at(
        &mut self,
        action: &ActionCandidate,
        frame_w: u32,
        frame_h: u32,
        obs_hash: u64,
        now: Instant,
    ) -> RepeatVerdict {
        self.check_internal(action, frame_w, frame_h, obs_hash, false, now)
    }

    /// Checks whether `action` constitutes a repeat loop, oscillation, or rate-limit breach,
    /// emitting [`RepeatVerdict::Stalled`] one step before [`RepeatVerdict::Blocked`].
    pub fn check_graduated(
        &mut self,
        action: &ActionCandidate,
        frame_w: u32,
        frame_h: u32,
        obs_hash: u64,
    ) -> RepeatVerdict {
        self.check_internal(action, frame_w, frame_h, obs_hash, true, Instant::now())
    }

    /// Deterministic variant of [`Self::check_graduated`] using an explicit `now` timestamp.
    pub fn check_graduated_at(
        &mut self,
        action: &ActionCandidate,
        frame_w: u32,
        frame_h: u32,
        obs_hash: u64,
        now: Instant,
    ) -> RepeatVerdict {
        self.check_internal(action, frame_w, frame_h, obs_hash, true, now)
    }

    fn check_internal(
        &mut self,
        action: &ActionCandidate,
        frame_w: u32,
        frame_h: u32,
        obs_hash: u64,
        emit_stalled: bool,
        now: Instant,
    ) -> RepeatVerdict {
        if let Some((max_count, window_ms)) = self.config.max_actions_per_window
            && max_count > 0
            && window_ms > 0
        {
            if let Some(cutoff) = now.checked_sub(Duration::from_millis(window_ms)) {
                while self
                    .action_timestamps
                    .front()
                    .is_some_and(|&ts| ts < cutoff)
                {
                    self.action_timestamps.pop_front();
                }
            }
            self.action_timestamps.push_back(now);
            let count = u32::try_from(self.action_timestamps.len()).unwrap_or(u32::MAX);
            if count > max_count {
                return RepeatVerdict::RateLimited {
                    count,
                    window_ms,
                    reason: format!(
                        "repeat guard: {count} actions in {window_ms}ms exceeded limit {max_count}"
                    ),
                };
            }
        }

        let fp = ActionFingerprint::from_candidate(action, frame_w, frame_h);

        let same_action = self
            .last_action
            .as_ref()
            .is_some_and(|prev| prev.matches(&fp, self.config.spatial_radius_norm));

        let mut stalled_verdict = None;

        if same_action {
            if obs_hash == self.last_obs_hash {
                self.unchanged_streak = self.unchanged_streak.saturating_add(1);
                if self.unchanged_streak >= self.config.max_unchanged_streak {
                    return RepeatVerdict::Blocked {
                        streak: self.unchanged_streak,
                        reason: format!(
                            "repeat guard: {} consecutive identical actions with unchanged observation",
                            self.unchanged_streak
                        ),
                    };
                }
                if emit_stalled
                    && self.config.max_unchanged_streak >= 2
                    && self.unchanged_streak == self.config.max_unchanged_streak - 1
                {
                    stalled_verdict = Some(RepeatVerdict::Stalled {
                        streak: self.unchanged_streak,
                        reason: format!(
                            "repeat guard: {} consecutive identical actions with unchanged observation (next will block)",
                            self.unchanged_streak
                        ),
                    });
                }
            } else {
                self.unchanged_streak = 0;
                self.changing_streak = self.changing_streak.saturating_add(1);
                self.last_obs_hash = obs_hash;
                if self.changing_streak >= self.config.max_changing_streak {
                    return RepeatVerdict::Blocked {
                        streak: self.changing_streak,
                        reason: format!(
                            "repeat guard: {} consecutive identical actions exceeded changing-obs cap",
                            self.changing_streak
                        ),
                    };
                }
            }
        } else {
            self.last_action = Some(fp);
            self.last_obs_hash = obs_hash;
            self.unchanged_streak = 0;
            self.changing_streak = 1;
        }

        if self.config.oscillation_window >= 4 {
            while self.obs_history.len() >= self.config.oscillation_window {
                self.obs_history.pop_front();
            }
            self.obs_history.push_back(obs_hash);

            let len = self.obs_history.len();
            if len >= 4 {
                let a = self.obs_history[len - 4];
                let b = self.obs_history[len - 3];
                let c = self.obs_history[len - 2];
                let d = self.obs_history[len - 1];
                if a == c && b == d && a != b {
                    return RepeatVerdict::Oscillating {
                        cycle_len: 2,
                        reason: "repeat guard: detected 2-step observation oscillation".to_string(),
                    };
                }
            }
            if self.config.oscillation_window >= 6 && len >= 6 {
                let a = self.obs_history[len - 6];
                let b = self.obs_history[len - 5];
                let c = self.obs_history[len - 4];
                let d = self.obs_history[len - 3];
                let e = self.obs_history[len - 2];
                let f = self.obs_history[len - 1];
                if a == d && b == e && c == f && !(a == b && b == c) {
                    return RepeatVerdict::Oscillating {
                        cycle_len: 3,
                        reason: "repeat guard: detected 3-step observation oscillation".to_string(),
                    };
                }
            }
        }

        stalled_verdict.unwrap_or(RepeatVerdict::Allow)
    }

    /// Resets all tracked streak, oscillation, and rate-limit state.
    pub fn reset(&mut self) {
        self.last_action = None;
        self.last_obs_hash = 0;
        self.unchanged_streak = 0;
        self.changing_streak = 0;
        self.obs_history.clear();
        self.action_timestamps.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidates::CandidateSource;

    fn click_candidate(id: &str, x: f32, y: f32, label: Option<&str>) -> ActionCandidate {
        ActionCandidate {
            id: id.to_string(),
            action: CandidateAction::Click { x, y },
            source: CandidateSource::A11y,
            role: Some("button".to_string()),
            label: label.map(ToString::to_string),
            bbox: None,
            prior_confidence: 1.0,
        }
    }

    #[test]
    fn blocks_after_unchanged_streak_within_radius() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig::default());
        // On a 1000x1000 frame, 4px = 0.004 <= 0.008 radius.
        let c1 = click_candidate("a", 500.0, 500.0, None);
        let c2 = click_candidate("b", 504.0, 500.0, None);

        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 42),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c2, 1000, 1000, 42),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 42),
            RepeatVerdict::Allow
        );
        match guard.check_and_record(&c2, 1000, 1000, 42) {
            RepeatVerdict::Blocked { streak, .. } => assert_eq!(streak, 3),
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn allows_changing_observation_up_to_changing_cap() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig::default());
        let stepper = click_candidate("inc", 100.0, 200.0, Some("+"));

        for step in 1..=5 {
            assert_eq!(
                guard.check_and_record(&stepper, 1000, 1000, step),
                RepeatVerdict::Allow
            );
        }
        // Continue until max_changing_streak (12) is reached.
        for step in 6..=11 {
            assert_eq!(
                guard.check_and_record(&stepper, 1000, 1000, step),
                RepeatVerdict::Allow
            );
        }
        match guard.check_and_record(&stepper, 1000, 1000, 12) {
            RepeatVerdict::Blocked { streak, .. } => assert_eq!(streak, 12),
            other => panic!("expected Blocked at cap, got {other:?}"),
        }
    }

    #[test]
    fn different_action_resets_streak() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig::default());
        let c1 = click_candidate("a", 100.0, 100.0, Some("Save"));
        let c2 = click_candidate("b", 800.0, 800.0, Some("Cancel"));

        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        // Different action resets streak.
        assert_eq!(
            guard.check_and_record(&c2, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        // Returning to c1 starts fresh.
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
    }

    #[test]
    fn same_label_at_distant_coords_does_not_collide() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig::default());
        let c1 = click_candidate("a", 100.0, 100.0, Some("Delete"));
        let c2 = click_candidate("b", 800.0, 800.0, Some("Delete"));

        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
        // Same label at distant coordinates does not continue streak.
        assert_eq!(
            guard.check_and_record(&c2, 1000, 1000, 99),
            RepeatVerdict::Allow
        );
    }

    fn drag_candidate(id: &str, from_x: f32, from_y: f32, to_x: f32, to_y: f32) -> ActionCandidate {
        ActionCandidate {
            id: id.to_string(),
            action: CandidateAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
            },
            source: CandidateSource::Visual,
            role: None,
            label: None,
            bbox: None,
            prior_confidence: 1.0,
        }
    }

    #[test]
    fn detects_two_cycle_oscillation() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig::default());
        let c1 = click_candidate("a", 100.0, 100.0, None);
        let c2 = click_candidate("b", 200.0, 200.0, None);

        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 10),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c2, 1000, 1000, 20),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&c1, 1000, 1000, 10),
            RepeatVerdict::Allow
        );
        match guard.check_and_record(&c2, 1000, 1000, 20) {
            RepeatVerdict::Oscillating { cycle_len, .. } => assert_eq!(cycle_len, 2),
            other => panic!("expected Oscillating(2), got {other:?}"),
        }
    }

    #[test]
    fn detects_three_cycle_oscillation() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig::default());
        let c1 = click_candidate("a", 100.0, 100.0, None);
        let c2 = click_candidate("b", 200.0, 200.0, None);
        let c3 = click_candidate("c", 300.0, 300.0, None);

        for (cand, hash) in [(&c1, 1), (&c2, 2), (&c3, 3), (&c1, 1), (&c2, 2)] {
            assert_eq!(
                guard.check_and_record(cand, 1000, 1000, hash),
                RepeatVerdict::Allow
            );
        }
        match guard.check_and_record(&c3, 1000, 1000, 3) {
            RepeatVerdict::Oscillating { cycle_len, .. } => assert_eq!(cycle_len, 3),
            other => panic!("expected Oscillating(3), got {other:?}"),
        }
    }

    #[test]
    fn constant_hash_is_not_oscillating() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig {
            max_unchanged_streak: 10,
            ..RepeatGuardConfig::default()
        });
        for i in 0..8 {
            let c = click_candidate("a", 100.0 + (i as f32) * 50.0, 100.0, None);
            assert_eq!(
                guard.check_and_record(&c, 1000, 1000, 42),
                RepeatVerdict::Allow
            );
        }
    }

    #[test]
    fn drag_repeat_blocked_and_different_destination_allowed() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig {
            max_unchanged_streak: 2,
            ..RepeatGuardConfig::default()
        });
        let d1 = drag_candidate("d1", 100.0, 100.0, 400.0, 400.0);
        let d_diff_end = drag_candidate("d2", 100.0, 100.0, 700.0, 700.0);

        assert_eq!(
            guard.check_and_record(&d1, 1000, 1000, 7),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&d_diff_end, 1000, 1000, 7),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&d1, 1000, 1000, 7),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_and_record(&d1, 1000, 1000, 7),
            RepeatVerdict::Allow
        );
        match guard.check_and_record(&d1, 1000, 1000, 7) {
            RepeatVerdict::Blocked { streak, .. } => assert_eq!(streak, 2),
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn rate_limit_blocks_burst_and_recovers_after_window() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig {
            max_actions_per_window: Some((10, 2000)),
            oscillation_window: 0,
            ..RepeatGuardConfig::default()
        });
        let start = Instant::now();

        for i in 0..10 {
            let c = click_candidate("a", 50.0 + (i as f32) * 20.0, 50.0, None);
            assert_eq!(
                guard.check_and_record_at(
                    &c,
                    1000,
                    1000,
                    i,
                    start + Duration::from_millis(i * 100)
                ),
                RepeatVerdict::Allow
            );
        }

        let burst = click_candidate("burst", 500.0, 500.0, None);
        match guard.check_and_record_at(&burst, 1000, 1000, 99, start + Duration::from_millis(1000))
        {
            RepeatVerdict::RateLimited {
                count, window_ms, ..
            } => {
                assert_eq!(count, 11);
                assert_eq!(window_ms, 2000);
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }

        // After the 2000ms window slides past the earlier timestamps, actions are allowed again.
        let recovered = click_candidate("ok", 600.0, 600.0, None);
        assert_eq!(
            guard.check_and_record_at(
                &recovered,
                1000,
                1000,
                100,
                start + Duration::from_millis(3100)
            ),
            RepeatVerdict::Allow
        );
    }

    #[test]
    fn check_graduated_emits_stalled_then_blocked() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig {
            max_unchanged_streak: 3,
            oscillation_window: 0,
            ..RepeatGuardConfig::default()
        });
        let c = click_candidate("a", 100.0, 100.0, None);

        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 42),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 42),
            RepeatVerdict::Allow
        );
        match guard.check_graduated(&c, 1000, 1000, 42) {
            RepeatVerdict::Stalled { streak, .. } => assert_eq!(streak, 2),
            other => panic!("expected Stalled(2), got {other:?}"),
        }
        match guard.check_graduated(&c, 1000, 1000, 42) {
            RepeatVerdict::Blocked { streak, .. } => assert_eq!(streak, 3),
            other => panic!("expected Blocked(3), got {other:?}"),
        }
    }

    #[test]
    fn check_graduated_detects_oscillation() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig {
            max_unchanged_streak: 3,
            oscillation_window: 8,
            ..RepeatGuardConfig::default()
        });
        let c = click_candidate("a", 100.0, 100.0, None);

        // Build obs_history = [10, 20, 10]
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 10),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 20),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 10),
            RepeatVerdict::Allow
        );

        match guard.check_graduated(&c, 1000, 1000, 20) {
            RepeatVerdict::Oscillating { cycle_len, .. } => assert_eq!(cycle_len, 2),
            other => panic!("expected Oscillating(2), got {other:?}"),
        }
    }

    #[test]
    fn reset_clears_streaks_oscillation_and_rate_limit_state() {
        let mut guard = RepeatGuard::new(RepeatGuardConfig {
            max_unchanged_streak: 2,
            oscillation_window: 8,
            max_actions_per_window: Some((3, 2_000)),
            ..RepeatGuardConfig::default()
        });
        let c = click_candidate("a", 100.0, 100.0, None);

        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 10),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 20),
            RepeatVerdict::Allow
        );
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 10),
            RepeatVerdict::Allow
        );

        guard.reset();

        assert_eq!(guard.unchanged_streak, 0);
        assert_eq!(guard.changing_streak, 0);
        assert!(guard.obs_history.is_empty());
        assert!(guard.action_timestamps.is_empty());
        assert_eq!(
            guard.check_graduated(&c, 1000, 1000, 20),
            RepeatVerdict::Allow
        );
    }
}
