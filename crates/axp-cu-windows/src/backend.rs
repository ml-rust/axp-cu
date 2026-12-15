use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuResult, ExecResult, InputInjector,
    ScreenCapture, Screenshot, ShellExecutor,
};

use crate::{a11y, capture, input, shell};

/// Native Windows desktop backend using PowerShell, Win32 input APIs, and UI Automation.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowsBackend;

impl WindowsBackend {
    /// Creates a new native Windows backend.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ScreenCapture for WindowsBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(capture::capture_screen())
    }
}

impl InputInjector for WindowsBackend {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(input::click(x, y, button, double))
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        let text = text.to_string();
        Box::pin(async move { input::type_text(&text, press_enter).await })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let keys = keys.to_vec();
        Box::pin(async move { input::hotkey(&keys).await })
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(input::scroll(x, y, clicks))
    }
}

impl A11yReader for WindowsBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        Box::pin(a11y::read_a11y())
    }
}

impl ShellExecutor for WindowsBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move { shell::exec_shell(&command).await })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(not(target_os = "windows"))]
    use axp_cu_core::CuError;

    use super::*;

    #[test]
    fn constructs_windows_backend() {
        let _ = WindowsBackend::new();
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn backend_trait_methods_return_windows_required_on_non_windows() {
        let backend = WindowsBackend::new();
        assert!(matches!(
            backend.capture_screen().await,
            Err(CuError::Backend(_))
        ));
        assert!(matches!(
            backend.click(10, 20, ClickButton::Left, false).await,
            Err(CuError::Backend(_))
        ));
        assert!(matches!(
            backend.type_text("hi", false).await,
            Err(CuError::Backend(_))
        ));
        assert!(matches!(
            backend.hotkey(&["ctrl".into(), "c".into()]).await,
            Err(CuError::Backend(_))
        ));
        assert!(matches!(
            backend.scroll(10, 20, 1).await,
            Err(CuError::Backend(_))
        ));
        assert!(matches!(
            backend.read_a11y().await,
            Err(CuError::Backend(_))
        ));
        assert!(matches!(
            backend.exec_shell("dir").await,
            Err(CuError::Backend(_))
        ));
    }
}
