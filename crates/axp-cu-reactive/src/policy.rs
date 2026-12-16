//! Model-agnostic System-1 [`ActionPolicy`] trait, decision types, and [`LabelMatchPolicy`].

use serde::{Deserialize, Serialize};

use crate::candidates::{ActionCandidate, PolicyState, sanitize_prob};
use crate::grounder::{BoxFuture, GroundingError};

/// Single scored candidate action produced by an [`ActionPolicy`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoredAction {
    /// Identifier of the scored [`ActionCandidate`].
    pub candidate_id: String,
    /// Policy probability in `[0.0, 1.0]`.
    pub probability: f32,
    /// Optional predicted probability of step success in `[0.0, 1.0]`.
    pub predicted_success: Option<f32>,
}

/// Output of an [`ActionPolicy::decide`] call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyDecision {
    /// Candidate actions ranked by descending probability.
    pub ranked_actions: Vec<ScoredAction>,
    /// Estimated probability that the goal is already completed, in `[0.0, 1.0]`.
    pub goal_completed: f32,
    /// Estimated probability that the controller should escalate, in `[0.0, 1.0]`.
    pub escalate_prob: f32,
    /// Inference/evaluation latency in milliseconds.
    pub latency_ms: u64,
}

impl PolicyDecision {
    /// Sanitizes all probabilities and sorts `ranked_actions` descending by `probability`.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.goal_completed = sanitize_prob(self.goal_completed);
        self.escalate_prob = sanitize_prob(self.escalate_prob);
        for action in &mut self.ranked_actions {
            action.probability = sanitize_prob(action.probability);
            if let Some(pred) = action.predicted_success {
                action.predicted_success = Some(sanitize_prob(pred));
            }
        }
        self.ranked_actions
            .sort_by(|a, b| b.probability.total_cmp(&a.probability));
        self
    }

    /// Returns the highest-ranked action, if any.
    #[must_use]
    pub fn top_action(&self) -> Option<&ScoredAction> {
        self.ranked_actions.first()
    }

    /// Returns `true` if `escalate_prob >= max_escalate_prob`, no top action exists,
    /// or `top.probability < min_action_prob` (after sanitizing thresholds).
    #[must_use]
    pub fn should_escalate(&self, min_action_prob: f32, max_escalate_prob: f32) -> bool {
        let min_prob = sanitize_prob(min_action_prob);
        let max_esc = sanitize_prob(max_escalate_prob);
        if sanitize_prob(self.escalate_prob) >= max_esc {
            return true;
        }
        match self.top_action() {
            Some(top) => sanitize_prob(top.probability) < min_prob,
            None => true,
        }
    }
}

/// Model-agnostic System-1 action policy.
pub trait ActionPolicy: Send + Sync {
    /// Ranks `candidates` for the current `state` and estimates completion/escalation.
    fn decide<'a>(
        &'a self,
        state: &'a PolicyState<'a>,
        candidates: &'a [ActionCandidate],
    ) -> BoxFuture<'a, Result<PolicyDecision, GroundingError>>;
}

/// Lightweight Tier-0 deterministic rule policy matching candidate labels or roles against the goal.
#[derive(Debug, Clone, Default)]
pub struct LabelMatchPolicy;

impl LabelMatchPolicy {
    /// Creates a new [`LabelMatchPolicy`].
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl ActionPolicy for LabelMatchPolicy {
    fn decide<'a>(
        &'a self,
        state: &'a PolicyState<'a>,
        candidates: &'a [ActionCandidate],
    ) -> BoxFuture<'a, Result<PolicyDecision, GroundingError>> {
        Box::pin(async move {
            let goal_lower = state.goal.trim().to_ascii_lowercase();
            if goal_lower.is_empty() || candidates.is_empty() {
                return Ok(PolicyDecision {
                    ranked_actions: Vec::new(),
                    goal_completed: 0.0,
                    escalate_prob: 1.0,
                    latency_ms: 0,
                });
            }

            const TIE_MARGIN: f32 = 0.05;

            let mut scored_matches: Vec<(&ActionCandidate, f32)> = Vec::new();
            for c in candidates {
                let label_match = c.label.as_deref().is_some_and(|l| {
                    let l_lower = l.trim().to_ascii_lowercase();
                    !l_lower.is_empty()
                        && (goal_lower.contains(&l_lower) || l_lower.contains(&goal_lower))
                });
                let role_match = c.role.as_deref().is_some_and(|r| {
                    let r_lower = r.trim().to_ascii_lowercase();
                    !r_lower.is_empty() && goal_lower == r_lower
                });
                if label_match || role_match {
                    let prior = sanitize_prob(c.prior_confidence);
                    let score = sanitize_prob(0.25 + 0.75 * prior);
                    scored_matches.push((c, score));
                }
            }

            if scored_matches.is_empty() {
                return Ok(PolicyDecision {
                    ranked_actions: Vec::new(),
                    goal_completed: 0.0,
                    escalate_prob: 1.0,
                    latency_ms: 0,
                });
            }

            scored_matches.sort_by(|a, b| b.1.total_cmp(&a.1));

            let decisive = scored_matches.len() == 1
                || (scored_matches[0].1 - scored_matches[1].1) >= TIE_MARGIN;

            if decisive {
                let ranked_actions = scored_matches
                    .into_iter()
                    .map(|(c, score)| ScoredAction {
                        candidate_id: c.id.clone(),
                        probability: score,
                        predicted_success: Some(score),
                    })
                    .collect();
                Ok(PolicyDecision {
                    ranked_actions,
                    goal_completed: 0.0,
                    escalate_prob: 0.0,
                    latency_ms: 0,
                })
            } else {
                Ok(PolicyDecision {
                    ranked_actions: Vec::new(),
                    goal_completed: 0.0,
                    escalate_prob: 1.0,
                    latency_ms: 0,
                })
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidates::{CandidateAction, CandidateSource};

    fn make_candidate(id: &str, role: Option<&str>, label: Option<&str>) -> ActionCandidate {
        ActionCandidate {
            id: id.to_string(),
            action: CandidateAction::Click { x: 10.0, y: 10.0 },
            source: CandidateSource::A11y,
            role: role.map(str::to_string),
            label: label.map(str::to_string),
            bbox: None,
            prior_confidence: 1.0,
        }
    }

    #[test]
    fn sanitized_clamps_non_finite_and_sorts_descending() {
        let decision = PolicyDecision {
            ranked_actions: vec![
                ScoredAction {
                    candidate_id: "a".to_string(),
                    probability: 0.2,
                    predicted_success: Some(f32::NAN),
                },
                ScoredAction {
                    candidate_id: "b".to_string(),
                    probability: 1.4,
                    predicted_success: Some(-0.5),
                },
                ScoredAction {
                    candidate_id: "c".to_string(),
                    probability: f32::INFINITY,
                    predicted_success: None,
                },
            ],
            goal_completed: f32::NAN,
            escalate_prob: -1.0,
            latency_ms: 3,
        }
        .sanitized();

        assert_eq!(decision.goal_completed, 0.0);
        assert_eq!(decision.escalate_prob, 0.0);
        assert_eq!(decision.ranked_actions[0].candidate_id, "b");
        assert_eq!(decision.ranked_actions[0].probability, 1.0);
        assert_eq!(decision.ranked_actions[0].predicted_success, Some(0.0));
        assert_eq!(decision.ranked_actions[1].candidate_id, "a");
        assert_eq!(decision.ranked_actions[1].predicted_success, Some(0.0));
        assert_eq!(decision.ranked_actions[2].candidate_id, "c");
        assert_eq!(decision.ranked_actions[2].probability, 0.0);
    }

    #[test]
    fn should_escalate_checks_thresholds() {
        let decision = PolicyDecision {
            ranked_actions: vec![ScoredAction {
                candidate_id: "a".to_string(),
                probability: 0.7,
                predicted_success: None,
            }],
            goal_completed: 0.0,
            escalate_prob: 0.2,
            latency_ms: 0,
        };
        assert!(!decision.should_escalate(0.65, 0.35));
        assert!(decision.should_escalate(0.75, 0.35));
        assert!(decision.should_escalate(0.65, 0.2));
    }

    #[test]
    fn label_match_policy_unique_vs_ambiguous() {
        tokio_or_block_on(async {
            let policy = LabelMatchPolicy::new();
            let candidates = vec![
                make_candidate("a11y:1", Some("button"), Some("Submit")),
                make_candidate("a11y:2", Some("button"), Some("Cancel")),
            ];

            let state = PolicyState::new("Click Submit");
            let dec = policy.decide(&state, &candidates).await.expect("decide");
            assert_eq!(dec.escalate_prob, 0.0);
            assert_eq!(
                dec.top_action().map(|a| a.candidate_id.as_str()),
                Some("a11y:1")
            );

            let ambig_state = PolicyState::new("Click button");
            let ambig_candidates = vec![
                make_candidate("a11y:1", Some("button"), Some("Save")),
                make_candidate("a11y:2", Some("button"), Some("Save As")),
            ];
            let ambig_dec = policy
                .decide(&ambig_state, &ambig_candidates)
                .await
                .expect("decide");
            assert_eq!(ambig_dec.escalate_prob, 1.0);
            assert!(ambig_dec.ranked_actions.is_empty());
        });
    }

    #[test]
    fn label_match_policy_breaks_ties_using_prior_confidence() {
        tokio_or_block_on(async {
            let policy = LabelMatchPolicy::new();
            let mut dimmed = make_candidate("ocr:bg", None, Some("New Game"));
            dimmed.prior_confidence = 0.25;
            let mut modal = make_candidate("ocr:modal", None, Some("Start New Game"));
            modal.prior_confidence = 0.95;

            let state = PolicyState::new("Start New Game");
            let dec = policy
                .decide(&state, &[dimmed, modal])
                .await
                .expect("decide");
            assert_eq!(dec.escalate_prob, 0.0);
            assert_eq!(
                dec.top_action().map(|a| a.candidate_id.as_str()),
                Some("ocr:modal")
            );
            assert!(
                dec.top_action().map(|a| a.probability).unwrap_or(0.0) > 0.9,
                "expected high confidence for modal winner"
            );

            // Equal prior_confidence candidates still escalate as ambiguous.
            let equal_a = make_candidate("a11y:1", Some("button"), Some("Save"));
            let equal_b = make_candidate("a11y:2", Some("button"), Some("Save As"));
            let tie_state = PolicyState::new("Save");
            let tie_dec = policy
                .decide(&tie_state, &[equal_a, equal_b])
                .await
                .expect("decide");
            assert_eq!(tie_dec.escalate_prob, 1.0);
            assert!(tie_dec.ranked_actions.is_empty());
        });
    }

    fn tokio_or_block_on<F: Future>(fut: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut fut = std::pin::pin!(fut);
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("test future unexpectedly returned Pending"),
        }
    }
}
