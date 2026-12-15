//! Reactive vision and grid target detection for AXP computer-use.
//!
//! Provides [`vision`] helpers for locating UI targets on a coordinate grid
//! from raw RGB frames or encoded image bytes.
pub mod grounder;
#[cfg(feature = "onnx")]
pub mod onnx;
#[cfg(feature = "remote")]
pub mod remote;
pub mod vision;

pub use grounder::{
    BoundingBox, BoxFuture, GridGrounder, Grounder, GroundingError, GroundingIntent,
    GroundingTarget,
};
#[cfg(feature = "onnx")]
pub use onnx::{
    OnnxGrounder, OnnxGrounderConfig, OnnxOutputLayout, decode_xyxy_score, decode_yolov8,
};
#[cfg(feature = "remote")]
pub use remote::{OpenAiCompatGrounder, RemoteGrounderConfig};
pub use vision::{
    DetectedTarget, GridSpec, detect_grid_target_from_bytes, detect_grid_target_from_rgb,
};
