use std::fmt;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};

use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuError, CuResult, CursorState, ExecResult,
    InputInjector, RawFrame, ScreenCapture, Screenshot, ShellExecutor, WindowInfo,
};

use crate::a11y::read_a11y_tree;
#[cfg(target_os = "linux")]
use crate::capture::encode_raw_frame_png;
use crate::capture::{DisplayServer, capture_screen, detect_display_server};
use crate::input::{
    MAX_SCROLL_CLICKS, build_click_args, build_hotkey_args, build_scroll_args, build_type_args,
    execute_input_commands, normalize_x11_key, validate_coords,
};
use crate::shell::exec_local_shell;

/// Native Linux desktop computer-use backend targeting X11 or Wayland.
#[derive(Clone)]
pub struct LinuxBackend {
    session: DisplayServer,
    #[cfg(target_os = "linux")]
    x11: Arc<Mutex<Option<crate::x11::X11Client>>>,
}

impl fmt::Debug for LinuxBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinuxBackend")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

impl LinuxBackend {
    /// Creates a backend by detecting `WAYLAND_DISPLAY` vs `DISPLAY` in the environment.
    #[must_use]
    pub fn new() -> Self {
        Self::with_session(detect_display_server())
    }

    /// Creates a backend explicitly targeting `session`.
    #[must_use]
    pub fn with_session(session: DisplayServer) -> Self {
        Self {
            session,
            #[cfg(target_os = "linux")]
            x11: Arc::new(Mutex::new(None)),
        }
    }

    /// Returns the detected or configured display server session.
    #[must_use]
    pub const fn session(&self) -> DisplayServer {
        self.session
    }

    #[cfg(target_os = "linux")]
    async fn run_x11<T, F>(&self, op: F) -> CuResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&crate::x11::X11Client) -> CuResult<T> + Send + 'static,
    {
        let slot = Arc::clone(&self.x11);
        tokio::task::spawn_blocking(move || {
            let mut guard = slot
                .lock()
                .map_err(|_| CuError::Backend("X11 client mutex poisoned".to_string()))?;
            if guard.is_none() {
                *guard = Some(crate::x11::X11Client::connect()?);
            }
            let result = match guard.as_ref() {
                Some(client) => op(client),
                None => Err(CuError::Backend(
                    "X11 client missing after connect".to_string(),
                )),
            };
            if matches!(result, Err(CuError::Transport(_))) {
                *guard = None;
            }
            result
        })
        .await
        .map_err(|err| CuError::Backend(format!("X11 worker task failed: {err}")))?
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn validate_type_text(text: &str) -> CuResult<()> {
    if text.is_empty() {
        return Err(CuError::InvalidInput(
            "text to type must not be empty".to_string(),
        ));
    }
    if text.contains('\0') {
        return Err(CuError::InvalidInput(
            "text to type must not contain NUL bytes".to_string(),
        ));
    }
    Ok(())
}

fn validate_scroll(x: i32, y: i32, clicks: i32) -> CuResult<()> {
    validate_coords(x, y)?;
    if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
        return Err(CuError::InvalidInput(format!(
            "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
        )));
    }
    Ok(())
}

fn validate_hotkey(session: DisplayServer, keys: &[String]) -> CuResult<()> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }
    if session == DisplayServer::X11 {
        for key in keys {
            let _ = normalize_x11_key(key)?;
        }
    }
    Ok(())
}

impl ScreenCapture for LinuxBackend {
    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                return match self.run_x11(|c| c.capture_raw()).await {
                    Ok(frame) => Ok(Some(frame)),
                    Err(_) => Ok(None),
                };
            }
            Ok(None)
        })
    }

    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        let session = self.session;
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11
                && let Ok(raw) = self.run_x11(|c| c.capture_raw()).await
                && let Ok(Ok(shot)) =
                    tokio::task::spawn_blocking(move || encode_raw_frame_png(&raw)).await
            {
                return Ok(shot);
            }
            capture_screen(session).await
        })
    }

    fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                return self.run_x11(|c| c.cursor_state()).await;
            }
            Ok(None)
        })
    }

    fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                return self.run_x11(|c| c.active_window()).await;
            }
            Ok(None)
        })
    }
}

impl InputInjector for LinuxBackend {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        Box::pin(async move {
            validate_coords(x, y)?;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                match self.run_x11(move |c| c.click(x, y, button, double)).await {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            let cmds = build_click_args(session, x, y, button, double)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let text = text.to_string();
        Box::pin(async move {
            validate_type_text(&text)?;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                let text_for_x11 = text.clone();
                match self
                    .run_x11(move |c| c.type_text(&text_for_x11, press_enter))
                    .await
                {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            let cmds = build_type_args(session, &text, press_enter)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let keys = keys.to_vec();
        Box::pin(async move {
            validate_hotkey(session, &keys)?;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                let keys_for_x11 = keys.clone();
                match self.run_x11(move |c| c.hotkey(&keys_for_x11)).await {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            let cmds = build_hotkey_args(session, &keys)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        Box::pin(async move {
            validate_scroll(x, y, clicks)?;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                match self.run_x11(move |c| c.scroll(x, y, clicks)).await {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            let cmds = build_scroll_args(session, x, y, clicks)?;
            execute_input_commands(session, cmds).await
        })
    }
}

impl A11yReader for LinuxBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        Box::pin(async move { read_a11y_tree().await })
    }
}

impl ShellExecutor for LinuxBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move { exec_local_shell(&command).await })
    }
}
