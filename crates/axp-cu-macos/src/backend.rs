use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuResult, ExecResult, InputInjector,
    ScreenCapture, Screenshot, ShellExecutor,
};

use crate::{a11y, capture, input, shell};

/// Native macOS computer-use backend (`screencapture`, JXA CoreGraphics, AXUIElement, `sh`).
#[derive(Debug, Clone, Copy, Default)]
pub struct MacOsBackend;

impl MacOsBackend {
    /// Creates a new native macOS computer-use backend.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ScreenCapture for MacOsBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(capture::capture_screen())
    }
}

impl InputInjector for MacOsBackend {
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

impl A11yReader for MacOsBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        Box::pin(a11y::read_a11y())
    }
}

impl ShellExecutor for MacOsBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move { shell::exec_shell(&command).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_cu_core::CuError;

    fn assert_traits<T: ScreenCapture + InputInjector + A11yReader + ShellExecutor>() {}

    #[test]
    fn implements_all_cu_traits() {
        assert_traits::<MacOsBackend>();
    }

    #[tokio::test]
    async fn rejects_empty_shell_via_trait() {
        let backend = MacOsBackend::new();
        let err = backend
            .exec_shell("")
            .await
            .expect_err("empty command must fail");
        assert!(matches!(err, CuError::InvalidInput(_)));
    }
}
