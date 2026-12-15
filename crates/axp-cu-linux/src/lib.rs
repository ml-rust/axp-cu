//! Native Linux desktop computer-use backend (X11 and Wayland).

pub mod a11y;
pub mod backend;
pub mod capture;
pub mod input;
pub mod shell;

pub use backend::LinuxBackend;
