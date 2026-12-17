//! Native macOS computer-use backend (`screencapture`, JXA CoreGraphics, `AXUIElement`, `sh`).
//!
//! Exposes [`MacOsBackend`], implementing screen capture, input injection,
//! accessibility tree reading, and shell execution on macOS desktops.

pub mod a11y;
pub mod a11y_native;
pub mod backend;
pub mod capture;
pub mod input;
#[cfg(target_os = "macos")]
mod native;
pub mod shell;

pub use backend::MacOsBackend;
