//! Platform-agnostic host desktop backend selector.

use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, Clipboard, CuResult, CursorState, ExecResult,
    InputInjector, RawFrame, ScreenCapture, Screenshot, ShellExecutor, TypeMode, WindowInfo,
    WindowManager,
};

#[cfg(all(target_os = "linux", feature = "linux"))]
type InnerBackend = axp_cu_linux::LinuxBackend;

#[cfg(all(target_os = "macos", feature = "macos"))]
type InnerBackend = axp_cu_macos::MacOsBackend;

#[cfg(all(target_os = "windows", feature = "windows"))]
type InnerBackend = axp_cu_windows::WindowsBackend;

/// Zero-boilerplate native desktop backend for the current host OS.
///
/// Wraps [`axp_cu_linux::LinuxBackend`] on Linux, [`axp_cu_macos::MacOsBackend`]
/// on macOS, or [`axp_cu_windows::WindowsBackend`] on Windows, implementing all
/// five core computer-use traits without `#[cfg(target_os = ...)]` at call sites.
#[derive(Debug, Clone)]
pub struct HostBackend {
    inner: InnerBackend,
}

impl HostBackend {
    /// Instantiates the native backend for the current host operating system.
    pub fn new() -> CuResult<Self> {
        Ok(Self {
            inner: InnerBackend::new(),
        })
    }

    /// Returns the host platform identifier (`"linux"`, `"macos"`, or `"windows"`).
    #[must_use]
    pub const fn platform(&self) -> &'static str {
        #[cfg(target_os = "linux")]
        {
            "linux"
        }
        #[cfg(target_os = "macos")]
        {
            "macos"
        }
        #[cfg(target_os = "windows")]
        {
            "windows"
        }
    }
}

impl Default for HostBackend {
    fn default() -> Self {
        Self {
            inner: InnerBackend::new(),
        }
    }
}

impl ScreenCapture for HostBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        self.inner.capture_screen()
    }

    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        self.inner.capture_raw()
    }

    fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
        self.inner.cursor_state()
    }

    fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
        self.inner.active_window()
    }
}

impl InputInjector for HostBackend {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.click(x, y, button, double)
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.type_text(text, press_enter)
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.hotkey(keys)
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.scroll(x, y, clicks)
    }

    fn mouse_move(&self, x: i32, y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.mouse_move(x, y)
    }

    fn mouse_move_rel(&self, dx: i32, dy: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.mouse_move_rel(dx, dy)
    }

    fn mouse_down(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.mouse_down(x, y, button)
    }

    fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.mouse_up(x, y, button)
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
        self.inner
            .mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms, steps)
    }

    fn mouse_drag_path(
        &self,
        points: &[(i32, i32)],
        button: ClickButton,
        duration_ms: u32,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.mouse_drag_path(points, button, duration_ms)
    }

    fn key_press(&self, key: &str, hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.key_press(key, hold_ms)
    }

    fn key_down(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.key_down(key)
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.key_up(key)
    }

    fn type_text_with_mode(
        &self,
        text: &str,
        press_enter: bool,
        mode: TypeMode,
        restore_clipboard: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner
            .type_text_with_mode(text, press_enter, mode, restore_clipboard)
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.release_all_inputs()
    }
}

impl A11yReader for HostBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        self.inner.read_a11y()
    }
}

impl ShellExecutor for HostBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.exec_shell(command)
    }
}

impl Clipboard for HostBackend {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
        self.inner.read_clipboard()
    }

    fn write_clipboard<'a>(&'a self, text: &'a str) -> BoxFuture<'a, CuResult<()>> {
        self.inner.write_clipboard(text)
    }
}

impl WindowManager for HostBackend {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>> {
        self.inner.list_windows()
    }

    fn focus_window<'a>(&'a self, id_or_title: &'a str) -> BoxFuture<'a, CuResult<WindowInfo>> {
        self.inner.focus_window(id_or_title)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_backend_new_and_platform() {
        let backend = match HostBackend::new() {
            Ok(b) => b,
            Err(err) => panic!("HostBackend::new() failed: {err}"),
        };

        #[cfg(target_os = "linux")]
        assert_eq!(backend.platform(), "linux");
        #[cfg(target_os = "macos")]
        assert_eq!(backend.platform(), "macos");
        #[cfg(target_os = "windows")]
        assert_eq!(backend.platform(), "windows");
    }

    #[test]
    fn host_backend_is_object_safe_for_all_core_traits() {
        let backend = match HostBackend::new() {
            Ok(b) => b,
            Err(err) => panic!("HostBackend::new() failed: {err}"),
        };

        let _screen: &dyn ScreenCapture = &backend;
        let _input: &dyn InputInjector = &backend;
        let _clipboard: &dyn Clipboard = &backend;
        let _a11y: &dyn A11yReader = &backend;
        let _shell: &dyn ShellExecutor = &backend;
        let _wm: &dyn WindowManager = &backend;
        let _open: fn(&str) -> CuResult<()> = crate::open_target;
    }
}
