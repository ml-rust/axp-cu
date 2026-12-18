//! Platform-agnostic host desktop backend selector.

use axp_cu_core::{
    A11yEvent, A11yEventSubscription, A11yNode, A11yReader, A11ySnapshot, BoxFuture, ClickButton,
    Clipboard, CuResult, CursorState, ExecResult, InputInjector, MonitorInfo, PermissionReport,
    RawFrame, ScreenCapture, Screenshot, ShellExecutor, TypeMode, WindowInfo, WindowManager,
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
/// six core computer-use traits without `#[cfg(target_os = ...)]` at call sites.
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

    fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
        self.inner.check_permissions()
    }

    fn is_escape_pressed(&self) -> BoxFuture<'_, CuResult<Option<bool>>> {
        self.inner.is_escape_pressed()
    }

    fn subscribe_physical_input(
        &self,
        tx: tokio::sync::mpsc::Sender<axp_cu_core::PhysicalInputEvent>,
    ) -> CuResult<Option<axp_cu_core::PhysicalInputSubscription>> {
        self.inner.subscribe_physical_input(tx)
    }

    fn list_monitors(&self) -> BoxFuture<'_, CuResult<Vec<MonitorInfo>>> {
        self.inner.list_monitors()
    }

    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        self.inner.capture_monitor(monitor_id)
    }

    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        self.inner.capture_monitor_raw(monitor_id)
    }

    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        self.inner.capture_window(window_id)
    }

    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        self.inner.capture_window_raw(window_id)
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

    fn mouse_up_current(&self, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.inner.mouse_up_current(button)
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

    fn read_a11y_for_window<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<A11ySnapshot>> {
        self.inner.read_a11y_for_window(window_id)
    }

    fn a11y_invoke(&self, node_id: &str) -> BoxFuture<'_, CuResult<()>> {
        self.inner.a11y_invoke(node_id)
    }

    fn a11y_set_value(&self, node_id: &str, text: &str) -> BoxFuture<'_, CuResult<()>> {
        self.inner.a11y_set_value(node_id, text)
    }

    fn subscribe_a11y_events(
        &self,
        tx: tokio::sync::mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        self.inner.subscribe_a11y_events(tx)
    }

    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<A11yNode>>> {
        self.inner.focused_node()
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

    #[test]
    fn crate_reexports_unit_1_apis() {
        let _verify: fn(
            &crate::RawFrame,
            &crate::RawFrame,
            u32,
            u32,
            crate::PatchVerifyConfig,
        ) -> crate::CuResult<crate::PatchVerifyResult> = crate::verify_patch;
        let _state = crate::PermissionState::Unknown;
        let _check = crate::PermissionCheck::unknown("test");
        let _report_type: Option<crate::PermissionReport> = None;
        let _stream_cfg = crate::ScreenStreamConfig::default();
        let _stream_frame: Option<crate::StreamFrame> = None;
        let _stream_type: Option<crate::ScreenStream> = None;
        let _reason = crate::TakeoverReason::DoubleEscape;
        let _event: Option<crate::TakeoverEvent> = None;
        let _takeover_cfg = crate::TakeoverConfig::default();
        let _monitor_type: Option<crate::UserTakeoverMonitor> = None;
    }

    #[tokio::test]
    async fn host_backend_check_permissions_and_escape_probe() {
        let backend = HostBackend::new().expect("HostBackend::new");
        let report = backend
            .check_permissions()
            .await
            .expect("check_permissions must succeed");
        assert_eq!(report.backend, backend.platform());
        assert_eq!(report.host_os, std::env::consts::OS);
        assert_eq!(
            report.ready,
            report.screen_capture.state == crate::PermissionState::Granted
                && report.input_injection.state == crate::PermissionState::Granted
        );
        let _ = backend
            .is_escape_pressed()
            .await
            .expect("is_escape_pressed should not fail");
    }

    #[tokio::test]
    async fn host_backend_a11y_invoke_and_set_value_error_and_normalization() {
        let backend = HostBackend::new().expect("HostBackend::new");
        assert!(matches!(
            backend.a11y_invoke("  a11y:   ").await,
            Err(crate::CuError::InvalidInput(_))
        ));
        assert!(matches!(
            backend.a11y_set_value("deadbeef", "bad\0val").await,
            Err(crate::CuError::InvalidInput(_))
        ));

        let invoke_res = backend.a11y_invoke("a11y:deadbeef").await;
        let set_res = backend.a11y_set_value("a11y:deadbeef", "hello").await;
        #[cfg(target_os = "linux")]
        {
            assert!(
                matches!(invoke_res, Err(crate::CuError::InvalidInput(msg)) if msg.contains("deadbeef") && !msg.contains("a11y:"))
            );
            assert!(
                matches!(set_res, Err(crate::CuError::InvalidInput(msg)) if msg.contains("deadbeef") && !msg.contains("a11y:"))
            );
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            assert!(matches!(
                invoke_res,
                Err(crate::CuError::InvalidInput(_) | crate::CuError::Backend(_))
            ));
            assert!(matches!(
                set_res,
                Err(crate::CuError::InvalidInput(_) | crate::CuError::Backend(_))
            ));
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        {
            assert!(matches!(invoke_res, Err(crate::CuError::Unsupported(_))));
            assert!(matches!(set_res, Err(crate::CuError::Unsupported(_))));
        }
    }
}
