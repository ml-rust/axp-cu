//! Core types, errors, coherence primitives, and backend traits for AXP computer-use.
//!
//! This crate defines the platform-agnostic abstractions shared across all
//! `axp-cu` backends:
//!
//! - [`traits`]: Async traits for [`ScreenCapture`], [`InputInjector`],
//!   [`A11yReader`], and [`ShellExecutor`].
//! - [`types`]: [`Screenshot`], [`A11ySnapshot`], [`A11yNode`],
//!   [`ClickButton`], and [`ExecResult`].
//! - [`coherence`]: Resource ownership, sync strategy, and 4-stage postcondition
//!   verification primitives.
//! - [`a11y_delta`]: Compact accessibility snapshots, stable node IDs, and incremental deltas.
//! - [`frame_delta`]: Tile-based frame delta computation and FNV-1a hashing.
//! - [`plugin`]: Layer-3 [`CuPlugin`] extension trait and [`PluginRegistry`].
//! - [`error`]: [`CuError`] and [`CuResult`].

pub mod a11y_delta;
pub mod a11y_events;
pub mod coherence;
pub mod coords;
pub mod crop;
pub mod error;
pub mod frame_delta;
pub mod input_guard;
pub mod launcher;
pub mod media_encode;
pub mod permissions;
pub mod plugin;
pub mod settle;
pub mod stream;
pub mod takeover;
pub mod traits;
pub mod types;
pub mod verify;

pub use a11y_delta::{
    A11yDelta, A11yFilter, CompactA11yNode, CompactA11ySnapshot, compact_a11y_snapshot,
    compute_a11y_delta, format_compact_lines, format_delta_lines, hash_a11y_snapshot,
    is_interactive_role, normalize_a11y_node_id, stable_node_base_id,
};
pub use a11y_events::{A11yEvent, A11yEventKind, A11yEventSubscription};
pub use coherence::{
    CoherenceVerification, CompletionStage, DEFAULT_POSTCONDITION_POLL_MS,
    DEFAULT_POSTCONDITION_TIMEOUT_MS, MAX_POSTCONDITION_OUTPUT_BYTES, MAX_POSTCONDITION_POLL_MS,
    MAX_POSTCONDITION_TIMEOUT_MS, MIN_POSTCONDITION_POLL_MS, PostconditionReport,
    PostconditionSpec, ResourceOwner, ResourceState, SyncStrategy, is_known_document_app,
    known_app_family, recommend_sync_strategy,
};
pub use coords::map_window_norm_to_input;
pub use crop::{
    CropError, CropFormat, CropRequest, CropResult, GUTTER_PX, crop_frame, render_echo_crop,
};
pub use error::{CuError, CuResult};
pub use frame_delta::{
    DEFAULT_LUMA_THRESHOLD, DirtyRect, FrameDelta, FrameDeltaConfig, LUMA_GRID_HEIGHT,
    LUMA_GRID_WIDTH, LumaGrid, PatchVerifyConfig, PatchVerifyResult, PixelFormat,
    compute_frame_delta, convert_and_hash_rgb8, convert_to_rgb8, hash_frame, verify_patch,
};
pub use input_guard::OwnedInputGuard;
pub use launcher::{open_target, validate_open_target};
pub use media_encode::{
    EncodedImage, capture_jpeg, encode_image_bytes_to_jpeg, encode_resized_jpeg,
};
pub use permissions::{PermissionCheck, PermissionReport, PermissionState};
pub use plugin::{CuPlugin, PluginCapabilitySpec, PluginMetadata, PluginRegistry};
pub use settle::{SettleOptions, SettleOutcome, wait_for_frame_settle};
pub use stream::{ScreenStream, ScreenStreamConfig, StreamFrame};
pub use takeover::{
    PhysicalInputEvent, PhysicalInputSubscription, TakeoverConfig, TakeoverEvent, TakeoverReason,
    UserTakeoverMonitor,
};
pub use traits::{
    A11yReader, BoxFuture, Clipboard, InputInjector, ScreenCapture, ShellExecutor, WindowManager,
};
pub use types::{
    A11yNode, A11ySnapshot, ClickButton, CoordSpace, CursorShape, CursorState, DisplayGeometry,
    ExecResult, HeldInput, InputCoordSpace, InputState, MonitorInfo, RawFrame, Rect, Screenshot,
    StaleMode, TypeMode, VisualDiff, WindowInfo, match_window, parse_image_dimensions,
    parse_window_id_u64, window_id_matches,
};
pub use verify::{
    PostActionCheck, PreActionSnapshot, ProbeTarget, VerifyOutcome, capture_pre_action,
    verify_post_action,
};
