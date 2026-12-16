use std::future::Future;
use std::pin::Pin;

use crate::error::CuResult;
use crate::types::{
    A11ySnapshot, ClickButton, CursorState, ExecResult, RawFrame, Screenshot, WindowInfo,
};

/// Boxed `Send` future used for object-safe async traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Captures screenshots from the target desktop.
pub trait ScreenCapture: Send + Sync {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>>;

    /// Optionally captures raw uncompressed pixels directly, bypassing PNG encode/decode.
    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        Box::pin(async { Ok(None) })
    }

    /// Returns the current cursor position and optional shape, if supported.
    fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
        Box::pin(async { Ok(None) })
    }

    /// Returns the currently focused window metadata, if supported.
    fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
        Box::pin(async { Ok(None) })
    }
}

/// Injects mouse and keyboard input into the target desktop.
pub trait InputInjector: Send + Sync {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>>;

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>>;

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>>;

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>>;
}

/// Reads the desktop accessibility tree.
pub trait A11yReader: Send + Sync {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>>;
}

/// Executes shell commands in the target environment.
pub trait ShellExecutor: Send + Sync {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>>;
}
