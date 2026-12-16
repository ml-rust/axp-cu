#![forbid(unsafe_code)]

//! Reactive vision and grid target detection for AXP computer-use.
//!
//! Provides [`vision`] helpers for locating UI targets on a coordinate grid
//! from raw RGB frames or encoded image bytes.
pub mod candidates;
pub mod grounder;
pub mod guard;
pub mod ocr;
#[cfg(feature = "onnx")]
pub mod onnx;
pub mod policy;
#[cfg(feature = "remote")]
pub mod remote;
pub mod scene;
pub mod tiered;
pub mod vision;

pub use candidates::{
    ActionCandidate, CandidateAction, CandidateSource, PolicyState, TrajectoryRecord,
    candidates_from_a11y, sanitize_prob,
};
pub use grounder::{
    BoundingBox, BoxFuture, GridGrounder, Grounder, GroundingError, GroundingIntent,
    GroundingTarget,
};
pub use guard::{RepeatGuard, RepeatGuardConfig, RepeatVerdict};
pub use ocr::{
    OcrBox, OcrEngine, candidates_from_frame_ocr, candidates_from_ocr, extract_and_merge_ocr,
    merge_candidates,
};
#[cfg(feature = "ocr")]
pub use ocr::{QppOcrConfig, QppOcrEngine, QppOcrPreset, QppOcrTier};
#[cfg(feature = "onnx")]
pub use onnx::{
    OnnxGrounder, OnnxGrounderConfig, OnnxOutputLayout, decode_xyxy_score, decode_yolov8,
};
pub use policy::{ActionPolicy, LabelMatchPolicy, PolicyDecision, ScoredAction};
#[cfg(feature = "remote")]
pub use remote::{OpenAiCompatGrounder, RemoteGrounderConfig};
pub use scene::{RegionKind, SceneConfig, SceneInput, UiRegion, UiScene, analyze_scene};
pub use tiered::{EscalationReason, ExecutionTier, TieredConfig, TieredController, TieredOutcome};
pub use vision::{
    DetectedTarget, GridSpec, detect_grid_target_from_bytes, detect_grid_target_from_rgb,
};
