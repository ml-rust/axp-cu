//! Tiered System-0 / System-1 / System-2 escalation controller.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axp_cu_core::hash_frame;
use serde::{Deserialize, Serialize};

use crate::candidates::{ActionCandidate, PolicyState, TrajectoryRecord, sanitize_prob};
use crate::grounder::GroundingError;
use crate::guard::{RepeatGuard, RepeatGuardConfig, RepeatVerdict};
use crate::policy::{ActionPolicy, PolicyDecision};

/// Execution tier that handled a controller step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionTier {
    /// Deterministic Tier-0 rule policy.
    Tier0Rule,
    /// Learned or heuristic Tier-1 System-1 policy.
    Tier1Policy,
    /// Escalated to Tier-2 planner/VLM.
    Tier2Escalate,
}

/// Reason a step escalated to Tier 2.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EscalationReason {
    /// No candidates were available and no policy signaled completion.
    EmptyCandidates,
    /// Policy's `escalate_prob` met or exceeded `max_escalate_prob`.
    HighEscalationProb,
    /// Top action's `probability` was below `min_action_prob`.
    LowActionConfidence,
    /// Policy returned a `candidate_id` not present in the input `candidates`.
    UnknownCandidateId,
    /// Policy returned an error and `escalate_on_error` was enabled.
    PolicyError(String),
    /// Repeat-action guard detected a stuck or looping action sequence.
    RepeatLoopDetected(String),
    /// Takeover generation changed while evaluating the step (user takeover).
    FencedStaleGeneration,
}

/// Configuration thresholds for [`TieredController`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TieredConfig {
    /// Minimum top-action probability required to act without escalating.
    pub min_action_prob: f32,
    /// Maximum `escalate_prob` allowed before escalating.
    pub max_escalate_prob: f32,
    /// Minimum `goal_completed` probability required to return [`TieredOutcome::Done`].
    pub goal_completed_threshold: f32,
    /// Whether policy errors escalate to the next tier / Tier 2 instead of failing the step.
    pub escalate_on_error: bool,
}

impl Default for TieredConfig {
    fn default() -> Self {
        Self {
            min_action_prob: 0.65,
            max_escalate_prob: 0.35,
            goal_completed_threshold: 0.85,
            escalate_on_error: true,
        }
    }
}

/// Outcome of a single [`TieredController::step`] evaluation.
#[derive(Debug, Clone, PartialEq)]
pub enum TieredOutcome {
    /// Execute the selected candidate action.
    Act {
        tier: ExecutionTier,
        candidate: ActionCandidate,
        probability: f32,
        predicted_success: Option<f32>,
        decision: PolicyDecision,
    },
    /// Goal is already completed.
    Done {
        tier: ExecutionTier,
        goal_completed: f32,
        decision: PolicyDecision,
    },
    /// Escalate to Tier 2.
    Escalate {
        reason: EscalationReason,
        last_decision: Option<PolicyDecision>,
    },
}

/// Controller that evaluates Tier-0 rules, then Tier-1 policy, escalating to Tier 2 when needed.
pub struct TieredController {
    tier0: Option<Arc<dyn ActionPolicy>>,
    tier1: Option<Arc<dyn ActionPolicy>>,
    config: TieredConfig,
    repeat_guard: Mutex<RepeatGuard>,
    generation_source: Option<Arc<AtomicU64>>,
}

impl TieredController {
    /// Creates a new [`TieredController`] with no policies attached.
    #[must_use]
    pub fn new(config: TieredConfig) -> Self {
        Self {
            tier0: None,
            tier1: None,
            config,
            repeat_guard: Mutex::new(RepeatGuard::new(RepeatGuardConfig::default())),
            generation_source: None,
        }
    }

    /// Attaches a Tier-0 deterministic rule policy.
    #[must_use]
    pub fn with_tier0(mut self, policy: Arc<dyn ActionPolicy>) -> Self {
        self.tier0 = Some(policy);
        self
    }

    /// Attaches a Tier-1 System-1 policy.
    #[must_use]
    pub fn with_tier1(mut self, policy: Arc<dyn ActionPolicy>) -> Self {
        self.tier1 = Some(policy);
        self
    }

    /// Configures the observation-aware [`RepeatGuard`].
    #[must_use]
    pub fn with_repeat_guard(mut self, config: RepeatGuardConfig) -> Self {
        self.repeat_guard = Mutex::new(RepeatGuard::new(config));
        self
    }

    /// Attaches a shared takeover generation counter for generation fencing.
    #[must_use]
    pub fn with_generation_source(mut self, source: Arc<AtomicU64>) -> Self {
        self.generation_source = Some(source);
        self
    }

    /// Resets the internal [`RepeatGuard`] streak state.
    pub fn reset_repeat_guard(&self) {
        self.repeat_guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset();
    }

    /// Evaluates configured tiers in order and returns a [`TieredOutcome`].
    pub async fn step(
        &self,
        state: &PolicyState<'_>,
        candidates: &[ActionCandidate],
    ) -> Result<TieredOutcome, GroundingError> {
        let start_gen = self
            .generation_source
            .as_ref()
            .map(|g| g.load(Ordering::Acquire));

        let min_action_prob = sanitize_prob(self.config.min_action_prob);
        let max_escalate_prob = sanitize_prob(self.config.max_escalate_prob);
        let goal_completed_threshold = sanitize_prob(self.config.goal_completed_threshold);

        let tiers: [(ExecutionTier, Option<&Arc<dyn ActionPolicy>>); 2] = [
            (ExecutionTier::Tier0Rule, self.tier0.as_ref()),
            (ExecutionTier::Tier1Policy, self.tier1.as_ref()),
        ];

        let mut last_reason: Option<EscalationReason> = None;
        let mut last_decision: Option<PolicyDecision> = None;

        for (tier, maybe_policy) in tiers {
            let Some(policy) = maybe_policy else {
                continue;
            };

            let raw_decision = match policy.decide(state, candidates).await {
                Ok(d) => d,
                Err(e) => {
                    if self.config.escalate_on_error {
                        last_reason = Some(EscalationReason::PolicyError(e.to_string()));
                        last_decision = None;
                        continue;
                    }
                    return Err(e);
                }
            };

            let decision = raw_decision.sanitized();

            if let (Some(expected), Some(src)) = (start_gen, self.generation_source.as_ref())
                && src.load(Ordering::Acquire) != expected
            {
                return Ok(TieredOutcome::Escalate {
                    reason: EscalationReason::FencedStaleGeneration,
                    last_decision: Some(decision),
                });
            }

            if decision.goal_completed >= goal_completed_threshold {
                return Ok(TieredOutcome::Done {
                    tier,
                    goal_completed: decision.goal_completed,
                    decision,
                });
            }

            if candidates.is_empty() {
                last_reason = Some(EscalationReason::EmptyCandidates);
                last_decision = Some(decision);
                continue;
            }

            if decision.escalate_prob >= max_escalate_prob {
                last_reason = Some(EscalationReason::HighEscalationProb);
                last_decision = Some(decision);
                continue;
            }

            let Some(top) = decision.top_action() else {
                last_reason = Some(EscalationReason::LowActionConfidence);
                last_decision = Some(decision);
                continue;
            };

            let top_probability = top.probability;
            let top_predicted_success = top.predicted_success;

            if top_probability < min_action_prob {
                last_reason = Some(EscalationReason::LowActionConfidence);
                last_decision = Some(decision);
                continue;
            }

            let Some(candidate) = candidates
                .iter()
                .find(|c| c.id == top.candidate_id)
                .cloned()
            else {
                last_reason = Some(EscalationReason::UnknownCandidateId);
                last_decision = Some(decision);
                continue;
            };

            let (frame_w, frame_h) = state.frame.map_or((1, 1), |f| (f.width, f.height));
            let obs_hash = state.frame.map_or(0, |f| hash_frame(&f.bytes));
            let verdict = {
                let mut guard = self
                    .repeat_guard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.check_and_record(&candidate, frame_w, frame_h, obs_hash)
            };
            if let RepeatVerdict::Blocked { reason, .. }
            | RepeatVerdict::Oscillating { reason, .. }
            | RepeatVerdict::RateLimited { reason, .. } = verdict
            {
                return Ok(TieredOutcome::Escalate {
                    reason: EscalationReason::RepeatLoopDetected(reason),
                    last_decision: Some(decision),
                });
            }

            return Ok(TieredOutcome::Act {
                tier,
                candidate,
                probability: top_probability,
                predicted_success: top_predicted_success,
                decision,
            });
        }

        let reason = if candidates.is_empty() && last_reason.is_none() {
            EscalationReason::EmptyCandidates
        } else {
            last_reason.unwrap_or(EscalationReason::LowActionConfidence)
        };

        Ok(TieredOutcome::Escalate {
            reason,
            last_decision,
        })
    }

    /// Builds a [`TrajectoryRecord`] from a step's inputs and [`TieredOutcome`].
    ///
    /// Uses `axp_cu_core::hash_frame` when a frame is present and never stores raw image bytes.
    #[must_use]
    pub fn build_trajectory_record(
        step: u64,
        state: &PolicyState<'_>,
        candidates: &[ActionCandidate],
        outcome: &TieredOutcome,
        changed: Option<bool>,
        changed_ratio: Option<f32>,
    ) -> TrajectoryRecord {
        let frame_hash = state.frame.map(|f| hash_frame(&f.bytes));
        let frame_dims = state.frame.map(|f| (f.width, f.height));

        let (tier, chosen_id, escalated, latency_ms) = match outcome {
            TieredOutcome::Act {
                tier,
                candidate,
                decision,
                ..
            } => (
                *tier,
                Some(candidate.id.clone()),
                false,
                decision.latency_ms,
            ),
            TieredOutcome::Done { tier, decision, .. } => (*tier, None, false, decision.latency_ms),
            TieredOutcome::Escalate { last_decision, .. } => (
                ExecutionTier::Tier2Escalate,
                None,
                true,
                last_decision.as_ref().map_or(0, |d| d.latency_ms),
            ),
        };

        TrajectoryRecord {
            step,
            goal: state.goal.to_string(),
            frame_hash,
            frame_dims,
            candidates: candidates.to_vec(),
            chosen_id,
            tier,
            escalated,
            changed,
            changed_ratio,
            latency_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidates::{CandidateAction, CandidateSource};
    use crate::grounder::BoxFuture;
    use crate::policy::{LabelMatchPolicy, ScoredAction};
    use axp_cu_core::{PixelFormat, RawFrame};

    struct FixedPolicy(Result<PolicyDecision, GroundingError>);

    impl ActionPolicy for FixedPolicy {
        fn decide<'a>(
            &'a self,
            _state: &'a PolicyState<'a>,
            _candidates: &'a [ActionCandidate],
        ) -> BoxFuture<'a, Result<PolicyDecision, GroundingError>> {
            Box::pin(async move {
                match &self.0 {
                    Ok(d) => Ok(d.clone()),
                    Err(e) => Err(GroundingError::Inference(e.to_string())),
                }
            })
        }
    }

    fn block_on<F: Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }

    fn sample_candidate(id: &str, label: &str) -> ActionCandidate {
        ActionCandidate {
            id: id.to_string(),
            action: CandidateAction::Click { x: 10.0, y: 20.0 },
            source: CandidateSource::A11y,
            role: Some("button".to_string()),
            label: Some(label.to_string()),
            bbox: None,
            prior_confidence: 1.0,
        }
    }

    #[test]
    fn tier0_hit_acts_without_calling_tier1() {
        let controller = TieredController::new(TieredConfig::default())
            .with_tier0(Arc::new(LabelMatchPolicy::new()))
            .with_tier1(Arc::new(FixedPolicy(Err(GroundingError::Inference(
                "should not run".to_string(),
            )))));

        let candidates = vec![sample_candidate("a11y:1", "Submit")];
        let state = PolicyState::new("Submit");
        let outcome = block_on(controller.step(&state, &candidates)).expect("step");

        match outcome {
            TieredOutcome::Act {
                tier, candidate, ..
            } => {
                assert_eq!(tier, ExecutionTier::Tier0Rule);
                assert_eq!(candidate.id, "a11y:1");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn tier0_fallthrough_to_tier1_and_escalate() {
        let tier1 = FixedPolicy(Ok(PolicyDecision {
            ranked_actions: vec![ScoredAction {
                candidate_id: "a11y:1".to_string(),
                probability: 0.9,
                predicted_success: Some(0.85),
            }],
            goal_completed: 0.0,
            escalate_prob: 0.1,
            latency_ms: 5,
        }));
        let controller = TieredController::new(TieredConfig::default())
            .with_tier0(Arc::new(LabelMatchPolicy::new()))
            .with_tier1(Arc::new(tier1));

        let candidates = vec![sample_candidate("a11y:1", "Next")];
        let state = PolicyState::new("Advance");
        let outcome = block_on(controller.step(&state, &candidates)).expect("step");
        assert!(matches!(
            outcome,
            TieredOutcome::Act {
                tier: ExecutionTier::Tier1Policy,
                ..
            }
        ));

        let low_conf_controller = TieredController::new(TieredConfig::default()).with_tier1(
            Arc::new(FixedPolicy(Ok(PolicyDecision {
                ranked_actions: vec![ScoredAction {
                    candidate_id: "a11y:1".to_string(),
                    probability: 0.4,
                    predicted_success: None,
                }],
                goal_completed: 0.0,
                escalate_prob: 0.1,
                latency_ms: 4,
            }))),
        );
        let esc = block_on(low_conf_controller.step(&state, &candidates)).expect("step");
        assert!(matches!(
            esc,
            TieredOutcome::Escalate {
                reason: EscalationReason::LowActionConfidence,
                ..
            }
        ));
    }

    #[test]
    fn done_signal_even_with_empty_candidates() {
        let controller = TieredController::new(TieredConfig::default()).with_tier1(Arc::new(
            FixedPolicy(Ok(PolicyDecision {
                ranked_actions: Vec::new(),
                goal_completed: 0.95,
                escalate_prob: 0.0,
                latency_ms: 2,
            })),
        ));
        let state = PolicyState::new("Done");
        let outcome = block_on(controller.step(&state, &[])).expect("step");
        assert!(matches!(
            outcome,
            TieredOutcome::Done {
                tier: ExecutionTier::Tier1Policy,
                ..
            }
        ));
    }

    #[test]
    fn unknown_candidate_id_escalates() {
        let controller = TieredController::new(TieredConfig::default()).with_tier1(Arc::new(
            FixedPolicy(Ok(PolicyDecision {
                ranked_actions: vec![ScoredAction {
                    candidate_id: "a11y:missing".to_string(),
                    probability: 0.99,
                    predicted_success: None,
                }],
                goal_completed: 0.0,
                escalate_prob: 0.0,
                latency_ms: 1,
            })),
        ));
        let candidates = vec![sample_candidate("a11y:1", "Submit")];
        let state = PolicyState::new("Submit");
        let outcome = block_on(controller.step(&state, &candidates)).expect("step");
        assert!(matches!(
            outcome,
            TieredOutcome::Escalate {
                reason: EscalationReason::UnknownCandidateId,
                ..
            }
        ));
    }

    #[test]
    fn escalate_on_error_true_vs_false() {
        let err_policy = Arc::new(FixedPolicy(Err(GroundingError::Inference(
            "boom".to_string(),
        ))));
        let candidates = vec![sample_candidate("a11y:1", "Submit")];
        let state = PolicyState::new("Submit");

        let esc_ctrl = TieredController::new(TieredConfig {
            escalate_on_error: true,
            ..TieredConfig::default()
        })
        .with_tier1(err_policy.clone());
        let outcome = block_on(esc_ctrl.step(&state, &candidates)).expect("escalates");
        assert!(matches!(
            outcome,
            TieredOutcome::Escalate {
                reason: EscalationReason::PolicyError(_),
                ..
            }
        ));

        let err_ctrl = TieredController::new(TieredConfig {
            escalate_on_error: false,
            ..TieredConfig::default()
        })
        .with_tier1(err_policy);
        let res = block_on(err_ctrl.step(&state, &candidates));
        assert!(res.is_err());
    }

    #[test]
    fn build_trajectory_record_hashes_frame() {
        let frame = RawFrame {
            width: 2,
            height: 2,
            format: PixelFormat::Rgb8,
            bytes: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
            display: None,
        };
        let state = PolicyState::new("Submit").with_frame(&frame);
        let candidates = vec![sample_candidate("a11y:1", "Submit")];
        let outcome = TieredOutcome::Escalate {
            reason: EscalationReason::EmptyCandidates,
            last_decision: None,
        };
        let record = TieredController::build_trajectory_record(
            3,
            &state,
            &candidates,
            &outcome,
            Some(false),
            Some(0.0),
        );
        assert_eq!(record.step, 3);
        assert_eq!(record.frame_hash, Some(hash_frame(&frame.bytes)));
        assert_eq!(record.frame_dims, Some((2, 2)));
        assert!(record.escalated);
        assert_eq!(record.tier, ExecutionTier::Tier2Escalate);
    }

    #[test]
    fn generation_fencing_escalates_on_stale_generation() {
        struct TakeoverBumpPolicy {
            gen_source: Arc<AtomicU64>,
        }

        impl ActionPolicy for TakeoverBumpPolicy {
            fn decide<'a>(
                &'a self,
                _state: &'a PolicyState<'a>,
                _candidates: &'a [ActionCandidate],
            ) -> BoxFuture<'a, Result<PolicyDecision, GroundingError>> {
                Box::pin(async move {
                    self.gen_source.fetch_add(1, Ordering::Release);
                    Ok(PolicyDecision {
                        ranked_actions: vec![ScoredAction {
                            candidate_id: "a11y:1".to_string(),
                            probability: 0.95,
                            predicted_success: None,
                        }],
                        goal_completed: 0.0,
                        escalate_prob: 0.0,
                        latency_ms: 1,
                    })
                })
            }
        }

        let gen_source = Arc::new(AtomicU64::new(1));
        let controller = TieredController::new(TieredConfig::default())
            .with_generation_source(Arc::clone(&gen_source))
            .with_tier1(Arc::new(TakeoverBumpPolicy {
                gen_source: Arc::clone(&gen_source),
            }));

        let candidates = vec![sample_candidate("a11y:1", "Submit")];
        let state = PolicyState::new("Submit");
        let outcome = block_on(controller.step(&state, &candidates)).expect("step");

        match outcome {
            TieredOutcome::Escalate { reason, .. } => {
                assert_eq!(reason, EscalationReason::FencedStaleGeneration);
            }
            other => panic!("expected FencedStaleGeneration, got {other:?}"),
        }
    }

    #[test]
    fn repeat_guard_escalates_on_unchanged_loop() {
        let controller = TieredController::new(TieredConfig::default())
            .with_tier0(Arc::new(LabelMatchPolicy::new()))
            .with_repeat_guard(RepeatGuardConfig {
                max_unchanged_streak: 2,
                max_changing_streak: 10,
                spatial_radius_norm: 0.008,
                ..RepeatGuardConfig::default()
            });

        let frame = RawFrame {
            width: 100,
            height: 100,
            format: PixelFormat::Rgb8,
            bytes: vec![7; 100 * 100 * 3],
            display: None,
        };
        let candidates = vec![sample_candidate("a11y:1", "Submit")];
        let state = PolicyState::new("Submit").with_frame(&frame);

        // Initial action + 1st repeat are allowed; 2nd repeat hits max_unchanged_streak = 2.
        for _ in 0..2 {
            let outcome = block_on(controller.step(&state, &candidates)).expect("step");
            assert!(matches!(outcome, TieredOutcome::Act { .. }));
        }

        let outcome = block_on(controller.step(&state, &candidates)).expect("step");
        match outcome {
            TieredOutcome::Escalate {
                reason: EscalationReason::RepeatLoopDetected(msg),
                ..
            } => {
                assert!(msg.contains("repeat guard"));
            }
            other => panic!("expected RepeatLoopDetected, got {other:?}"),
        }
    }

    #[test]
    fn repeat_guard_escalates_on_oscillating_and_rate_limited() {
        let controller = TieredController::new(TieredConfig::default())
            .with_tier0(Arc::new(LabelMatchPolicy::new()))
            .with_repeat_guard(RepeatGuardConfig {
                max_unchanged_streak: 10,
                max_changing_streak: 10,
                oscillation_window: 8,
                ..RepeatGuardConfig::default()
            });

        let frame_a = RawFrame {
            width: 100,
            height: 100,
            format: PixelFormat::Rgb8,
            bytes: vec![1; 100 * 100 * 3],
            display: None,
        };
        let frame_b = RawFrame {
            width: 100,
            height: 100,
            format: PixelFormat::Rgb8,
            bytes: vec![2; 100 * 100 * 3],
            display: None,
        };
        let candidates = vec![sample_candidate("a11y:1", "Submit")];

        for frame in [&frame_a, &frame_b, &frame_a] {
            let state = PolicyState::new("Submit").with_frame(frame);
            let outcome = block_on(controller.step(&state, &candidates)).expect("step");
            assert!(matches!(outcome, TieredOutcome::Act { .. }));
        }

        let state_b = PolicyState::new("Submit").with_frame(&frame_b);
        match block_on(controller.step(&state_b, &candidates)).expect("step") {
            TieredOutcome::Escalate {
                reason: EscalationReason::RepeatLoopDetected(msg),
                ..
            } => assert!(msg.contains("oscillation"), "got: {msg}"),
            other => panic!("expected RepeatLoopDetected(oscillation), got {other:?}"),
        }

        let rate_controller = TieredController::new(TieredConfig::default())
            .with_tier0(Arc::new(LabelMatchPolicy::new()))
            .with_repeat_guard(RepeatGuardConfig {
                max_actions_per_window: Some((1, 60_000)),
                oscillation_window: 0,
                ..RepeatGuardConfig::default()
            });
        let state_a = PolicyState::new("Submit").with_frame(&frame_a);
        assert!(matches!(
            block_on(rate_controller.step(&state_a, &candidates)).expect("step"),
            TieredOutcome::Act { .. }
        ));
        match block_on(rate_controller.step(&state_a, &candidates)).expect("step") {
            TieredOutcome::Escalate {
                reason: EscalationReason::RepeatLoopDetected(msg),
                ..
            } => assert!(msg.contains("exceeded limit"), "got: {msg}"),
            other => panic!("expected RepeatLoopDetected(rate limit), got {other:?}"),
        }
    }
}
