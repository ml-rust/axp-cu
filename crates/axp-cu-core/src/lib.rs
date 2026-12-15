//! Core types, errors, and backend traits for AXP computer-use.

pub mod coherence;
pub mod error;
pub mod traits;
pub mod types;

pub use coherence::{
    CoherenceVerification, ResourceOwner, ResourceState, SyncStrategy, is_known_document_app,
    known_app_family, recommend_sync_strategy,
};
pub use error::{CuError, CuResult};
pub use traits::{A11yReader, BoxFuture, InputInjector, ScreenCapture, ShellExecutor};
pub use types::{A11yNode, A11ySnapshot, ClickButton, ExecResult, Screenshot};
