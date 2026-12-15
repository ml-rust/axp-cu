use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuResult, ExecResult, InputInjector,
    ScreenCapture, Screenshot, ShellExecutor,
};

use crate::a11y::read_a11y_tree;
use crate::capture::{DisplayServer, capture_screen, detect_display_server};
use crate::input::{
    build_click_args, build_hotkey_args, build_scroll_args, build_type_args, execute_input_commands,
};
use crate::shell::exec_local_shell;

/// Native Linux desktop computer-use backend targeting X11 or Wayland.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxBackend {
    session: DisplayServer,
}

impl LinuxBackend {
    /// Creates a backend by detecting `WAYLAND_DISPLAY` vs `DISPLAY` in the environment.
    #[must_use]
    pub fn new() -> Self {
        Self {
            session: detect_display_server(),
        }
    }

    /// Creates a backend explicitly targeting `session`.
    #[must_use]
    pub const fn with_session(session: DisplayServer) -> Self {
        Self { session }
    }

    /// Returns the detected or configured display server session.
    #[must_use]
    pub const fn session(&self) -> DisplayServer {
        self.session
    }
}

impl Default for LinuxBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenCapture for LinuxBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        let session = self.session;
        Box::pin(async move { capture_screen(session).await })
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
            let cmds = build_click_args(session, x, y, button, double)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let text = text.to_string();
        Box::pin(async move {
            let cmds = build_type_args(session, &text, press_enter)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let keys = keys.to_vec();
        Box::pin(async move {
            let cmds = build_hotkey_args(session, &keys)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        Box::pin(async move {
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
