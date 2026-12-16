use thiserror::Error;

/// Errors returned by computer-use backends.
#[derive(Debug, Error)]
pub enum CuError {
    #[error("transport error: {0}")]
    Transport(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("backend error: {0}")]
    Backend(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
}

/// Convenience result alias for computer-use operations.
pub type CuResult<T> = Result<T, CuError>;
