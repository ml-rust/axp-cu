//! Core types, errors, and backend traits for AXP computer-use.

pub mod error;
pub mod traits;
pub mod types;

pub use error::{CuError, CuResult};
pub use traits::{A11yReader, BoxFuture, InputInjector, ScreenCapture, ShellExecutor};
pub use types::{A11yNode, A11ySnapshot, ClickButton, ExecResult, Screenshot};
