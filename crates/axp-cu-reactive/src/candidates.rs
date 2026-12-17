//! Action candidates, policy state, and trajectory records for System-1 policies.

use axp_cu_core::{CompactA11ySnapshot, DisplayGeometry, RawFrame, WindowInfo};
use serde::{Deserialize, Serialize};

use crate::grounder::BoundingBox;
use crate::tiered::ExecutionTier;

/// Source that produced an [`ActionCandidate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateSource {
    /// Accessibility tree node.
    A11y,
    /// Browser DOM element.
    BrowserDom,
    /// Semantic capability or tool action.
    Semantic,
    /// Visual detector or grounder proposal.
    Visual,
    /// Custom candidate source.
    Custom(String),
}

/// Concrete action payload associated with an [`ActionCandidate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CandidateAction {
    /// Pointer click at `(x, y)` in physical/target coordinates.
    Click { x: f32, y: f32 },
    /// Focus/click at `(x, y)` and type optional text.
    Type {
        x: f32,
        y: f32,
        text: Option<String>,
    },
    /// Keyboard shortcut chord.
    Hotkey { keys: Vec<String> },
    /// Scroll at `(x, y)` by `(dx, dy)`.
    Scroll { x: f32, y: f32, dx: i32, dy: i32 },
    /// Pointer drag from `(from_x, from_y)` to `(to_x, to_y)`.
    Drag {
        from_x: f32,
        from_y: f32,
        to_x: f32,
        to_y: f32,
    },
    /// Structured semantic capability invocation.
    Semantic {
        capability: String,
        params: serde_json::Value,
    },
}

/// Model-agnostic candidate action presented to an [`ActionPolicy`](crate::policy::ActionPolicy).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionCandidate {
    /// Unique, namespaced candidate identifier (e.g. `"a11y:42"`).
    pub id: String,
    /// Action to execute if this candidate is selected.
    pub action: CandidateAction,
    /// Origin of this candidate.
    pub source: CandidateSource,
    /// Optional UI role (e.g. `"button"`, `"textbox"`).
    pub role: Option<String>,
    /// Optional human-readable label.
    pub label: Option<String>,
    /// Optional bounding box in target coordinates.
    pub bbox: Option<BoundingBox>,
    /// Prior confidence in `[0.0, 1.0]`.
    pub prior_confidence: f32,
}

/// Sanitizes a probability value: returns `0.0` if non-finite, else clamps to `[0.0, 1.0]`.
#[must_use]
pub fn sanitize_prob(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Converts a [`CompactA11ySnapshot`] into [`ActionCandidate`]s, applying optional HiDPI scaling.
#[must_use]
pub fn candidates_from_a11y(
    snapshot: &CompactA11ySnapshot,
    display: Option<&DisplayGeometry>,
) -> Vec<ActionCandidate> {
    let raw_scale = display.map_or(1.0, DisplayGeometry::effective_scale);
    let scale = if raw_scale.is_finite() && raw_scale > 0.0 {
        raw_scale
    } else {
        1.0
    };

    let mut out = Vec::with_capacity(snapshot.nodes.len());
    for node in &snapshot.nodes {
        let [x, y, w, h] = node.bounds;
        if w <= 0 || h <= 0 {
            continue;
        }

        let fx = x as f32 * scale;
        let fy = y as f32 * scale;
        let fw = w as f32 * scale;
        let fh = h as f32 * scale;
        let cx = (x as f32 + w as f32 * 0.5) * scale;
        let cy = (y as f32 + h as f32 * 0.5) * scale;

        let label = if !node.name.is_empty() {
            Some(node.name.clone())
        } else if !node.text.is_empty() {
            Some(node.text.clone())
        } else {
            None
        };

        let is_text_input = node.editable
            || [
                "textbox",
                "text",
                "text field",
                "entry",
                "searchbox",
                "combobox",
                "edit",
            ]
            .iter()
            .any(|r| node.role.eq_ignore_ascii_case(r));
        let action = if is_text_input {
            CandidateAction::Type {
                x: cx,
                y: cy,
                text: None,
            }
        } else {
            CandidateAction::Click { x: cx, y: cy }
        };

        out.push(ActionCandidate {
            id: format!("a11y:{}", node.id),
            action,
            source: CandidateSource::A11y,
            role: Some(node.role.clone()),
            label,
            bbox: Some(BoundingBox {
                x: fx,
                y: fy,
                width: fw,
                height: fh,
            }),
            prior_confidence: 1.0,
        });
    }
    out
}

/// Borrowed observation state passed to an [`ActionPolicy`](crate::policy::ActionPolicy).
#[derive(Debug, Clone)]
pub struct PolicyState<'a> {
    /// Current task or step goal.
    pub goal: &'a str,
    /// Optional raw screen frame.
    pub frame: Option<&'a RawFrame>,
    /// Optional compact accessibility snapshot.
    pub a11y: Option<&'a CompactA11ySnapshot>,
    /// Optional active window metadata.
    pub active_window: Option<&'a WindowInfo>,
}

impl<'a> PolicyState<'a> {
    /// Creates a new [`PolicyState`] with only a goal.
    #[must_use]
    pub fn new(goal: &'a str) -> Self {
        Self {
            goal,
            frame: None,
            a11y: None,
            active_window: None,
        }
    }

    /// Attaches a raw frame reference.
    #[must_use]
    pub fn with_frame(mut self, frame: &'a RawFrame) -> Self {
        self.frame = Some(frame);
        self
    }

    /// Attaches a compact accessibility snapshot reference.
    #[must_use]
    pub fn with_a11y(mut self, a11y: &'a CompactA11ySnapshot) -> Self {
        self.a11y = Some(a11y);
        self
    }

    /// Attaches active window metadata.
    #[must_use]
    pub fn with_active_window(mut self, active_window: &'a WindowInfo) -> Self {
        self.active_window = Some(active_window);
        self
    }
}

/// Compact trajectory log entry for a single controller step (stores frame hash, never raw bytes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryRecord {
    /// Monotonic step index.
    pub step: u64,
    /// Goal string for this step.
    pub goal: String,
    /// Hash of the frame bytes via `axp_cu_core::hash_frame`, if a frame was present.
    pub frame_hash: Option<u64>,
    /// Frame `(width, height)` in pixels, if a frame was present.
    pub frame_dims: Option<(u32, u32)>,
    /// Candidate actions considered at this step.
    pub candidates: Vec<ActionCandidate>,
    /// Chosen candidate ID, if an action was selected.
    pub chosen_id: Option<String>,
    /// Execution tier that produced the outcome.
    pub tier: ExecutionTier,
    /// Whether the step escalated to Tier 2.
    pub escalated: bool,
    /// Optional post-action frame change flag.
    pub changed: Option<bool>,
    /// Optional post-action changed pixel ratio.
    pub changed_ratio: Option<f32>,
    /// Policy evaluation latency in milliseconds.
    pub latency_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_cu_core::CompactA11yNode;

    #[test]
    fn sanitize_prob_handles_non_finite_and_out_of_range() {
        assert_eq!(sanitize_prob(f32::NAN), 0.0);
        assert_eq!(sanitize_prob(f32::INFINITY), 0.0);
        assert_eq!(sanitize_prob(f32::NEG_INFINITY), 0.0);
        assert_eq!(sanitize_prob(-0.25), 0.0);
        assert_eq!(sanitize_prob(1.5), 1.0);
        assert_eq!(sanitize_prob(0.42), 0.42);
    }

    #[test]
    fn candidates_from_a11y_scales_hidpi_and_filters_empty_bounds() {
        let snapshot = CompactA11ySnapshot {
            nodes: vec![
                CompactA11yNode {
                    id: "1".to_string(),
                    role: "button".to_string(),
                    name: "Submit".to_string(),
                    text: String::new(),
                    bounds: [10, 20, 40, 20],
                    editable: false,
                    focused: false,
                },
                CompactA11yNode {
                    id: "2".to_string(),
                    role: "SearchBox".to_string(),
                    name: String::new(),
                    text: "Query".to_string(),
                    bounds: [100, 50, 200, 30],
                    editable: false,
                    focused: false,
                },
                CompactA11yNode {
                    id: "3".to_string(),
                    role: "button".to_string(),
                    name: "Hidden".to_string(),
                    text: String::new(),
                    bounds: [0, 0, 0, 10],
                    editable: false,
                    focused: false,
                },
            ],
            truncated: false,
            total_nodes: 3,
            generation: 0,
        };

        let editable_snap = CompactA11ySnapshot {
            nodes: vec![CompactA11yNode {
                id: "ax-1".to_string(),
                role: "AXTextField".to_string(),
                name: "Search".to_string(),
                text: String::new(),
                bounds: [10, 10, 120, 28],
                editable: true,
                focused: true,
            }],
            truncated: false,
            total_nodes: 1,
            generation: 0,
        };
        let editable_cands = candidates_from_a11y(&editable_snap, None);
        assert_eq!(editable_cands.len(), 1);
        assert!(matches!(
            editable_cands[0].action,
            CandidateAction::Type { .. }
        ));

        let display = DisplayGeometry {
            scale_factor: 2.0,
            ..DisplayGeometry::default()
        };

        let candidates = candidates_from_a11y(&snapshot, Some(&display));
        assert_eq!(candidates.len(), 2);

        assert_eq!(candidates[0].id, "a11y:1");
        assert_eq!(candidates[0].label.as_deref(), Some("Submit"));
        assert_eq!(
            candidates[0].action,
            CandidateAction::Click { x: 60.0, y: 60.0 }
        );
        assert_eq!(
            candidates[0].bbox,
            Some(BoundingBox {
                x: 20.0,
                y: 40.0,
                width: 80.0,
                height: 40.0,
            })
        );

        assert_eq!(candidates[1].id, "a11y:2");
        assert_eq!(candidates[1].label.as_deref(), Some("Query"));
        assert_eq!(
            candidates[1].action,
            CandidateAction::Type {
                x: 400.0,
                y: 130.0,
                text: None,
            }
        );
    }

    #[test]
    fn trajectory_record_json_round_trip() {
        let record = TrajectoryRecord {
            step: 7,
            goal: "Click Submit".to_string(),
            frame_hash: Some(0xdead_beef_cafe_babe),
            frame_dims: Some((1920, 1080)),
            candidates: vec![ActionCandidate {
                id: "a11y:1".to_string(),
                action: CandidateAction::Click { x: 10.0, y: 20.0 },
                source: CandidateSource::A11y,
                role: Some("button".to_string()),
                label: Some("Submit".to_string()),
                bbox: None,
                prior_confidence: 1.0,
            }],
            chosen_id: Some("a11y:1".to_string()),
            tier: ExecutionTier::Tier0Rule,
            escalated: false,
            changed: Some(true),
            changed_ratio: Some(0.12),
            latency_ms: 1,
        };

        let json = serde_json::to_string(&record).expect("serialize");
        let decoded: TrajectoryRecord = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, record);
    }
}
