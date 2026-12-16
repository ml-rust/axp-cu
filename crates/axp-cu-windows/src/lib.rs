//! Native Windows desktop backend for AXP computer-use.
//!
//! Exposes [`WindowsBackend`], implementing screen capture, input injection,
//! UI Automation accessibility tree reading, and shell execution on Windows.

pub mod a11y;
pub mod backend;
pub mod capture;
pub mod input;
#[cfg(target_os = "windows")]
mod native;
pub mod shell;
mod uia_native;

pub use backend::WindowsBackend;
