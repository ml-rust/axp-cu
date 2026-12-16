use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuError, CuResult, CursorState, ExecResult,
    InputInjector, RawFrame, ScreenCapture, Screenshot, ShellExecutor, WindowInfo,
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
    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                if let Ok(Ok(raw)) = tokio::task::spawn_blocking(crate::native::capture_raw).await {
                    return Ok(Some(raw));
                }
            }
            Ok(None)
        })
    }

    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                if let Ok(Some(raw)) = self.capture_raw().await {
                    if let Ok(Ok(shot)) =
                        tokio::task::spawn_blocking(move || capture::encode_raw_frame_png(&raw))
                            .await
                    {
                        return Ok(shot);
                    }
                }
            }
            capture::capture_screen().await
        })
    }

    fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                if let Ok(res) = tokio::task::spawn_blocking(crate::native::cursor_state).await {
                    return res;
                }
            }
            Ok(None)
        })
    }

    fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                if let Ok(res) = tokio::task::spawn_blocking(crate::native::active_window).await {
                    return res;
                }
            }
            Ok(None)
        })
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
        Box::pin(async move {
            input::validate_coords(x, y)?;
            #[cfg(target_os = "windows")]
            {
                match tokio::task::spawn_blocking(move || {
                    crate::native::click(x, y, button, double)
                })
                .await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::click(x, y, button, double).await
        })
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        let text = text.to_string();
        Box::pin(async move {
            if text.contains('\0') {
                return Err(CuError::InvalidInput(
                    "text must not contain NUL bytes".to_string(),
                ));
            }
            #[cfg(target_os = "windows")]
            {
                let text_for_native = text.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::native::type_text(&text_for_native, press_enter)
                })
                .await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::type_text(&text, press_enter).await
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let keys = keys.to_vec();
        Box::pin(async move {
            input::validate_hotkey_keys(&keys)?;
            #[cfg(target_os = "windows")]
            {
                let keys_for_native = keys.clone();
                match tokio::task::spawn_blocking(move || crate::native::hotkey(&keys_for_native))
                    .await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::hotkey(&keys).await
        })
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            input::validate_coords(x, y)?;
            if clicks.unsigned_abs() > input::MAX_SCROLL_CLICKS {
                return Err(CuError::InvalidInput(format!(
                    "scroll clicks {clicks} out of range [-{}, {}]",
                    input::MAX_SCROLL_CLICKS,
                    input::MAX_SCROLL_CLICKS
                )));
            }
            #[cfg(target_os = "windows")]
            {
                match tokio::task::spawn_blocking(move || crate::native::scroll(x, y, clicks)).await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::scroll(x, y, clicks).await
        })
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
