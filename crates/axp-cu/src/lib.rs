//! Hybrid computer-use engine built on the Agent Execution Protocol (AXP).
//!
//! `axp-cu` is the umbrella crate for the AXP computer-use workspace. It
//! re-exports [`axp_cu_core`] unconditionally and exposes optional vision
//! helpers and platform backends behind Cargo feature flags.
//!
//! # Feature Flags
//!
//! - `reactive` *(default)*: Enables [`reactive`] (`axp-cu-reactive`) for
//!   vision-based grid target detection, System-1 policies, and grounding.
//! - `reactive-ocr` *(default)*: Enables local `qppocr` OCR support in
//!   [`reactive::ocr`].
//! - `reactive-remote`: Enables remote OpenAI-compatible VLM grounding in
//!   [`reactive::remote`].
//! - `reactive-onnx`: Enables local ONNX Runtime grounding in
//!   [`reactive::onnx`].
//! - `osworld` *(default)*: Enables [`osworld`] (`axp-cu-osworld`) for the
//!   OSWorld guest VM HTTP backend.
//! - `native` *(default)*: Enables `linux`, `macos`, and `windows` and exposes
//!   [`HostBackend`] for zero-boilerplate native desktop automation.
//! - `linux`: Enables [`linux`] (`axp-cu-linux`) for native X11/Wayland
//!   desktop automation.
//! - `macos`: Enables [`macos`] (`axp-cu-macos`) for native macOS desktop
//!   automation.
//! - `windows`: Enables [`windows`] (`axp-cu-windows`) for native Windows
//!   desktop automation.
//! - `voice`: Enables [`voice`] (`axp-cu-plugin-voice`) for voice/audio automation helpers.
//! - `voice-whisper`: Enables local Whisper ASR within [`voice`].
//! - `voice-tts`: Enables VITS/MMS-TTS synthesis within [`voice`].
//! - `voice-kokoro`: Enables Kokoro-82M TTS synthesis within [`voice`].
//! - `voice-voxcpm`: Enables VoxCPM2 zero-shot and reference-cloned TTS within [`voice`].
//! - `voice-tts-all`: Enables all TTS backends (`tts`, `kokoro`, `voxcpm`) within [`voice`].
//! - `voice-vad`: Enables voice activity detection (VAD) within [`voice`].
//! - `voice-smart-turn`: Enables Smart Turn v3 semantic end-of-turn detection within [`voice`].
//! - `voice-wgpu`: Enables `wgpu` GPU acceleration (with CPU fallback) within [`voice`].
//! - `voice-all`: Enables `voice-whisper`, `voice-tts-all`, `voice-vad`, and `voice-smart-turn`.
//! - `smart-turn`: Backwards-compatible alias for `voice-smart-turn` (0.15.0).
//! - `all-backends`: Enables `osworld`, `linux`, `macos`, and `windows`.
//!
//! # Quick Example
//!
//! ```no_run
//! use axp_cu::osworld::OsWorldBackend;
//! use axp_cu::{ScreenCapture, ShellExecutor};
//!
//! # async fn run() -> axp_cu::CuResult<()> {
//! let backend = OsWorldBackend::new("http://127.0.0.1:5000")?;
//! let shot = backend.capture_screen().await?;
//! let exec = backend.exec_shell("uname -a").await?;
//! println!("{}, {} bytes, exit={}", shot.mime_type, shot.bytes.len(), exec.returncode);
//! # Ok(())
//! # }
//! ```

pub use axp_cu_core as core;
pub use axp_cu_core::*;
pub use axp_cu_core::{
    A11yEvent, A11yEventKind, A11yEventSubscription, HeldInput, MonitorInfo, OwnedInputGuard,
    PatchVerifyConfig, PatchVerifyResult, PermissionCheck, PermissionReport, PermissionState,
    PhysicalInputEvent, PhysicalInputSubscription, PostActionCheck, PreActionSnapshot, ProbeTarget,
    ScreenStream, ScreenStreamConfig, StreamFrame, TakeoverConfig, TakeoverEvent, TakeoverReason,
    UserTakeoverMonitor, VerifyOutcome, capture_pre_action, verify_patch, verify_post_action,
};

#[cfg(feature = "reactive")]
pub use axp_cu_reactive as reactive;
#[cfg(feature = "reactive")]
pub use axp_cu_reactive::{RepeatGuard, RepeatGuardConfig, RepeatVerdict};

#[cfg(feature = "osworld")]
pub use axp_cu_osworld as osworld;

#[cfg(feature = "linux")]
pub use axp_cu_linux as linux;

#[cfg(feature = "macos")]
pub use axp_cu_macos as macos;

#[cfg(feature = "windows")]
pub use axp_cu_windows as windows;

#[cfg(feature = "voice")]
pub use axp_cu_plugin_voice as voice;

#[cfg(any(
    all(target_os = "linux", feature = "linux"),
    all(target_os = "macos", feature = "macos"),
    all(target_os = "windows", feature = "windows"),
))]
pub mod host;

#[cfg(any(
    all(target_os = "linux", feature = "linux"),
    all(target_os = "macos", feature = "macos"),
    all(target_os = "windows", feature = "windows"),
))]
pub use host::HostBackend;
