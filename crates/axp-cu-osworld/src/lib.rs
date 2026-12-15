//! OSWorld guest VM HTTP backend for `axp-cu-core`.
//!
//! Exposes [`OsWorldBackend`], which implements screen capture, input
//! injection, accessibility tree reading, and shell execution against an
//! OSWorld guest VM HTTP server.

pub mod a11y;
pub mod client;
mod http;

pub use client::OsWorldBackend;
