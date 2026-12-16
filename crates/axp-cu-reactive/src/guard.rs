//! Observation-aware repeat-action guard to prevent infinite action loops.

use serde::{Deserialize, Serialize};

use crate::candidates::{ActionCandidate, CandidateAction};

/// Configuration for [`RepeatGuard`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepeatGuardConfig {
    /// Maximum consecutive identical actions with an unchanged observation hash before blocking.
    pub max_unchanged_streak: u32,
    /// Maximum consecutive identical actions even when the observation hash is changing.
    pub max_changing_streak: u32,
    /// Normalized Euclidean radius in `[0.0, 1.0]` within which two pointer actions are considered the same target.
    pub spatial_radius_norm: f64,
}

impl Default for RepeatGuardConfig {
    fn default() -> Self {
        Self {
            max_unchanged_streak: 3,
            max_changing_streak: 12,
            spatial_radius_norm: 0.008,
        }
    }
}

/// Decision returned by [`RepeatGuard::check_and_record`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeatVerdict {
    /// Action is allowed to proceed.
    Allow,
    /// Action was blocked due to a detected repeat loop.
    Blocked {
        /// Streak count that triggered the block.
        streak: u32,
        /// Human-readable reason for escalation.
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ActionKind {
    Click,
    Type,
    Hotkey,
    Scroll,
    Semantic,
}

/// Normalized action signature used by [`RepeatGuard`] to compare consecutive actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionFingerprint {
    kind: ActionKind,
    label_or_key: Option<String>,
    coords: Option<(f64, f64)>,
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
            },
            CandidateAction::Type { x, y, text } => Self {
                kind: ActionKind::Type,
                label_or_key: text.clone().or_else(|| action.label.clone()),
                coords: Some(norm(*x, *y)),
            },
            CandidateAction::Hotkey { keys } => Self {
                kind: ActionKind::Hotkey,
                label_or_key: Some(keys.join("+")),
                coords: None,
            },
            CandidateAction::Scroll { x, y, dx, dy } => Self {
                kind: ActionKind::Scroll,
                label_or_key: Some(format!("{dx},{dy}")),
                coords: Some(norm(*x, *y)),
            },
            CandidateAction::Semantic { capability, .. } => Self {
                kind: ActionKind::Semantic,
                label_or_key: Some(capability.clone()),
                coords: None,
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
        let fp = ActionFingerprint::from_candidate(action, frame_w, frame_h);

        let same_action = self
            .last_action
            .as_ref()
            .is_some_and(|prev| prev.matches(&fp, self.config.spatial_radius_norm));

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

        RepeatVerdict::Allow
    }

    /// Resets all tracked streak state.
    pub fn reset(&mut self) {
        self.last_action = None;
        self.last_obs_hash = 0;
        self.unchanged_streak = 0;
        self.changing_streak = 0;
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
}
