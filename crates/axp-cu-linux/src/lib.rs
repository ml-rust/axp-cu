//! Native Linux desktop computer-use backend (X11 and Wayland).
//!
//! Exposes [`LinuxBackend`], implementing screen capture, input injection,
//! AT-SPI accessibility tree reading, and shell execution on Linux desktops.

pub mod a11y;
pub mod a11y_dbus;
pub mod a11y_events;
pub mod backend;
pub mod capture;
pub mod input;
pub mod portal;
pub mod shell;
#[cfg(target_os = "linux")]
pub(crate) mod x11;
pub mod xi2;

pub use backend::LinuxBackend;
