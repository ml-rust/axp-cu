//! Native Windows desktop backend for AXP computer-use.

pub mod a11y;
pub mod backend;
pub mod capture;
pub mod input;
pub mod shell;

pub use backend::WindowsBackend;
