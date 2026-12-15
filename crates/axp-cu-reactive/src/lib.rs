//! Reactive vision and grid target detection for AXP computer-use.
//!
//! Provides [`vision`] helpers for locating UI targets on a coordinate grid
//! from raw RGB frames or encoded image bytes.
pub mod vision;

pub use vision::{
    DetectedTarget, GridSpec, detect_grid_target_from_bytes, detect_grid_target_from_rgb,
};
