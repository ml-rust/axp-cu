use std::future::Future;
use std::pin::Pin;

use crate::error::{CuError, CuResult};
use crate::types::{
    A11ySnapshot, ClickButton, CursorState, ExecResult, RawFrame, Screenshot, TypeMode, WindowInfo,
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

    fn mouse_move(&self, x: i32, y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (x, y);
        Box::pin(async { Err(CuError::Unsupported("mouse_move not supported".to_string())) })
    }

    fn mouse_move_rel(&self, dx: i32, dy: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (dx, dy);
        Box::pin(async {
            Err(CuError::Unsupported(
                "mouse_move_rel not supported".to_string(),
            ))
        })
    }

    fn mouse_down(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (x, y, button);
        Box::pin(async { Err(CuError::Unsupported("mouse_down not supported".to_string())) })
    }

    fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (x, y, button);
        Box::pin(async { Err(CuError::Unsupported("mouse_up not supported".to_string())) })
    }

    #[allow(clippy::too_many_arguments)]
    fn mouse_drag(
        &self,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: ClickButton,
        duration_ms: u32,
        steps: u16,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (from_x, from_y, to_x, to_y, button, duration_ms, steps);
        Box::pin(async { Err(CuError::Unsupported("mouse_drag not supported".to_string())) })
    }

    fn key_press(&self, key: &str, hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (key, hold_ms);
        Box::pin(async { Err(CuError::Unsupported("key_press not supported".to_string())) })
    }

    fn key_down(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = key;
        Box::pin(async { Err(CuError::Unsupported("key_down not supported".to_string())) })
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = key;
        Box::pin(async { Err(CuError::Unsupported("key_up not supported".to_string())) })
    }

    fn type_text_with_mode(
        &self,
        text: &str,
        press_enter: bool,
        mode: TypeMode,
        restore_clipboard: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let _ = (mode, restore_clipboard);
        self.type_text(text, press_enter)
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async {
            Ok(ExecResult {
                status: "ok".to_string(),
                output: String::new(),
                error: String::new(),
                returncode: 0,
            })
        })
    }
}

/// Reads the desktop accessibility tree.
pub trait A11yReader: Send + Sync {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>>;
}

/// Executes shell commands in the target environment.
pub trait ShellExecutor: Send + Sync {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>>;
}
