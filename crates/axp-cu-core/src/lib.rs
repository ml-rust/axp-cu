//! Core types, errors, coherence primitives, and backend traits for AXP computer-use.
//!
//! This crate defines the platform-agnostic abstractions shared across all
//! `axp-cu` backends:
//!
//! - [`traits`]: Async traits for [`ScreenCapture`], [`InputInjector`],
//!   [`A11yReader`], and [`ShellExecutor`].
//! - [`types`]: [`Screenshot`], [`A11ySnapshot`], [`A11yNode`],
//!   [`ClickButton`], and [`ExecResult`].
//! - [`coherence`]: Resource ownership and sync strategy helpers for
//!   document-centric applications.
//! - [`error`]: [`CuError`] and [`CuResult`].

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
