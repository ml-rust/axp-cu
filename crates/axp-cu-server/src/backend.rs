use axp_cu_core::{
    A11yEvent, A11yEventSubscription, A11yNode, A11yReader, A11ySnapshot, BoxFuture, ClickButton,
    Clipboard, CuError, CuResult, CursorState, ExecResult, InputInjector, MonitorInfo,
    PermissionReport, PhysicalInputEvent, PhysicalInputSubscription, RawFrame, ScreenCapture,
    Screenshot, ShellExecutor, TypeMode, WindowInfo, WindowManager,
};
use axp_cu_linux::LinuxBackend;
use axp_cu_macos::MacOsBackend;
use axp_cu_osworld::OsWorldBackend;
use axp_cu_windows::WindowsBackend;
use clap::ValueEnum;

pub const DEFAULT_VM_URL: &str = "http://127.0.0.1:5000";

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendArg {
    Auto,
    Osworld,
    Linux,
    Macos,
    Windows,
}

pub enum CuBackend {
    OsWorld(OsWorldBackend),
    Linux(LinuxBackend),
    MacOs(MacOsBackend),
    Windows(WindowsBackend),
}

impl CuBackend {
    pub fn label(&self) -> &'static str {
        match self {
            Self::OsWorld(_) => "osworld",
            Self::Linux(_) => "linux",
            Self::MacOs(_) => "macos",
            Self::Windows(_) => "windows",
        }
    }

    pub fn resolve(arg: BackendArg, vm_url: Option<&str>, host_os: &str) -> CuResult<Self> {
        match arg {
            BackendArg::Osworld => {
                let url = vm_url.unwrap_or(DEFAULT_VM_URL);
                Ok(Self::OsWorld(OsWorldBackend::new(url.to_string())?))
            }
            BackendArg::Linux => Ok(Self::Linux(LinuxBackend::new())),
            BackendArg::Macos => Ok(Self::MacOs(MacOsBackend::new())),
            BackendArg::Windows => Ok(Self::Windows(WindowsBackend::new())),
            BackendArg::Auto => {
                if let Some(url) = vm_url {
                    return Ok(Self::OsWorld(OsWorldBackend::new(url.to_string())?));
                }
                match host_os {
                    "linux" => Ok(Self::Linux(LinuxBackend::new())),
                    "macos" => Ok(Self::MacOs(MacOsBackend::new())),
                    "windows" => Ok(Self::Windows(WindowsBackend::new())),
                    other => Err(CuError::Backend(format!(
                        "unsupported host OS for auto backend: {other}"
                    ))),
                }
            }
        }
    }
}

impl ScreenCapture for CuBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        match self {
            Self::OsWorld(b) => b.capture_screen(),
            Self::Linux(b) => b.capture_screen(),
            Self::MacOs(b) => b.capture_screen(),
            Self::Windows(b) => b.capture_screen(),
        }
    }

    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        match self {
            Self::OsWorld(b) => b.capture_raw(),
            Self::Linux(b) => b.capture_raw(),
            Self::MacOs(b) => b.capture_raw(),
            Self::Windows(b) => b.capture_raw(),
        }
    }

    fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
        match self {
            Self::OsWorld(b) => b.cursor_state(),
            Self::Linux(b) => b.cursor_state(),
            Self::MacOs(b) => b.cursor_state(),
            Self::Windows(b) => b.cursor_state(),
        }
    }

    fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
        match self {
            Self::OsWorld(b) => b.active_window(),
            Self::Linux(b) => b.active_window(),
            Self::MacOs(b) => b.active_window(),
            Self::Windows(b) => b.active_window(),
        }
    }

    fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
        match self {
            Self::OsWorld(b) => b.check_permissions(),
            Self::Linux(b) => b.check_permissions(),
            Self::MacOs(b) => b.check_permissions(),
            Self::Windows(b) => b.check_permissions(),
        }
    }

    fn is_escape_pressed(&self) -> BoxFuture<'_, CuResult<Option<bool>>> {
        match self {
            Self::OsWorld(b) => b.is_escape_pressed(),
            Self::Linux(b) => b.is_escape_pressed(),
            Self::MacOs(b) => b.is_escape_pressed(),
            Self::Windows(b) => b.is_escape_pressed(),
        }
    }

    fn list_monitors(&self) -> BoxFuture<'_, CuResult<Vec<MonitorInfo>>> {
        match self {
            Self::OsWorld(b) => b.list_monitors(),
            Self::Linux(b) => b.list_monitors(),
            Self::MacOs(b) => b.list_monitors(),
            Self::Windows(b) => b.list_monitors(),
        }
    }

    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        match self {
            Self::OsWorld(b) => b.capture_monitor(monitor_id),
            Self::Linux(b) => b.capture_monitor(monitor_id),
            Self::MacOs(b) => b.capture_monitor(monitor_id),
            Self::Windows(b) => b.capture_monitor(monitor_id),
        }
    }

    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        match self {
            Self::OsWorld(b) => b.capture_monitor_raw(monitor_id),
            Self::Linux(b) => b.capture_monitor_raw(monitor_id),
            Self::MacOs(b) => b.capture_monitor_raw(monitor_id),
            Self::Windows(b) => b.capture_monitor_raw(monitor_id),
        }
    }

    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        match self {
            Self::OsWorld(b) => b.capture_window(window_id),
            Self::Linux(b) => b.capture_window(window_id),
            Self::MacOs(b) => b.capture_window(window_id),
            Self::Windows(b) => b.capture_window(window_id),
        }
    }

    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        match self {
            Self::OsWorld(b) => b.capture_window_raw(window_id),
            Self::Linux(b) => b.capture_window_raw(window_id),
            Self::MacOs(b) => b.capture_window_raw(window_id),
            Self::Windows(b) => b.capture_window_raw(window_id),
        }
    }

    fn subscribe_physical_input(
        &self,
        tx: tokio::sync::mpsc::Sender<PhysicalInputEvent>,
    ) -> CuResult<Option<PhysicalInputSubscription>> {
        match self {
            Self::OsWorld(b) => b.subscribe_physical_input(tx),
            Self::Linux(b) => b.subscribe_physical_input(tx),
            Self::MacOs(b) => b.subscribe_physical_input(tx),
            Self::Windows(b) => b.subscribe_physical_input(tx),
        }
    }
}

impl InputInjector for CuBackend {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.click(x, y, button, double),
            Self::Linux(b) => b.click(x, y, button, double),
            Self::MacOs(b) => b.click(x, y, button, double),
            Self::Windows(b) => b.click(x, y, button, double),
        }
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.type_text(text, press_enter),
            Self::Linux(b) => b.type_text(text, press_enter),
            Self::MacOs(b) => b.type_text(text, press_enter),
            Self::Windows(b) => b.type_text(text, press_enter),
        }
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.hotkey(keys),
            Self::Linux(b) => b.hotkey(keys),
            Self::MacOs(b) => b.hotkey(keys),
            Self::Windows(b) => b.hotkey(keys),
        }
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.scroll(x, y, clicks),
            Self::Linux(b) => b.scroll(x, y, clicks),
            Self::MacOs(b) => b.scroll(x, y, clicks),
            Self::Windows(b) => b.scroll(x, y, clicks),
        }
    }

    fn mouse_move(&self, x: i32, y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.mouse_move(x, y),
            Self::Linux(b) => b.mouse_move(x, y),
            Self::MacOs(b) => b.mouse_move(x, y),
            Self::Windows(b) => b.mouse_move(x, y),
        }
    }

    fn mouse_move_rel(&self, dx: i32, dy: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.mouse_move_rel(dx, dy),
            Self::Linux(b) => b.mouse_move_rel(dx, dy),
            Self::MacOs(b) => b.mouse_move_rel(dx, dy),
            Self::Windows(b) => b.mouse_move_rel(dx, dy),
        }
    }

    fn mouse_down(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.mouse_down(x, y, button),
            Self::Linux(b) => b.mouse_down(x, y, button),
            Self::MacOs(b) => b.mouse_down(x, y, button),
            Self::Windows(b) => b.mouse_down(x, y, button),
        }
    }

    fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.mouse_up(x, y, button),
            Self::Linux(b) => b.mouse_up(x, y, button),
            Self::MacOs(b) => b.mouse_up(x, y, button),
            Self::Windows(b) => b.mouse_up(x, y, button),
        }
    }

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
        match self {
            Self::OsWorld(b) => {
                b.mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms, steps)
            }
            Self::Linux(b) => b.mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms, steps),
            Self::MacOs(b) => b.mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms, steps),
            Self::Windows(b) => {
                b.mouse_drag(from_x, from_y, to_x, to_y, button, duration_ms, steps)
            }
        }
    }

    fn mouse_drag_path(
        &self,
        points: &[(i32, i32)],
        button: ClickButton,
        duration_ms: u32,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.mouse_drag_path(points, button, duration_ms),
            Self::Linux(b) => b.mouse_drag_path(points, button, duration_ms),
            Self::MacOs(b) => b.mouse_drag_path(points, button, duration_ms),
            Self::Windows(b) => b.mouse_drag_path(points, button, duration_ms),
        }
    }

    fn key_press(&self, key: &str, hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.key_press(key, hold_ms),
            Self::Linux(b) => b.key_press(key, hold_ms),
            Self::MacOs(b) => b.key_press(key, hold_ms),
            Self::Windows(b) => b.key_press(key, hold_ms),
        }
    }

    fn key_down(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.key_down(key),
            Self::Linux(b) => b.key_down(key),
            Self::MacOs(b) => b.key_down(key),
            Self::Windows(b) => b.key_down(key),
        }
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.key_up(key),
            Self::Linux(b) => b.key_up(key),
            Self::MacOs(b) => b.key_up(key),
            Self::Windows(b) => b.key_up(key),
        }
    }

    fn type_text_with_mode(
        &self,
        text: &str,
        press_enter: bool,
        mode: TypeMode,
        restore_clipboard: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.type_text_with_mode(text, press_enter, mode, restore_clipboard),
            Self::Linux(b) => b.type_text_with_mode(text, press_enter, mode, restore_clipboard),
            Self::MacOs(b) => b.type_text_with_mode(text, press_enter, mode, restore_clipboard),
            Self::Windows(b) => b.type_text_with_mode(text, press_enter, mode, restore_clipboard),
        }
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.release_all_inputs(),
            Self::Linux(b) => b.release_all_inputs(),
            Self::MacOs(b) => b.release_all_inputs(),
            Self::Windows(b) => b.release_all_inputs(),
        }
    }
}

impl A11yReader for CuBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        match self {
            Self::OsWorld(b) => b.read_a11y(),
            Self::Linux(b) => b.read_a11y(),
            Self::MacOs(b) => b.read_a11y(),
            Self::Windows(b) => b.read_a11y(),
        }
    }

    fn read_a11y_for_window<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<A11ySnapshot>> {
        match self {
            Self::OsWorld(b) => b.read_a11y_for_window(window_id),
            Self::Linux(b) => b.read_a11y_for_window(window_id),
            Self::MacOs(b) => b.read_a11y_for_window(window_id),
            Self::Windows(b) => b.read_a11y_for_window(window_id),
        }
    }

    fn a11y_invoke(&self, node_id: &str) -> BoxFuture<'_, CuResult<()>> {
        match self {
            Self::OsWorld(b) => b.a11y_invoke(node_id),
            Self::Linux(b) => b.a11y_invoke(node_id),
            Self::MacOs(b) => b.a11y_invoke(node_id),
            Self::Windows(b) => b.a11y_invoke(node_id),
        }
    }

    fn a11y_set_value(&self, node_id: &str, text: &str) -> BoxFuture<'_, CuResult<()>> {
        match self {
            Self::OsWorld(b) => b.a11y_set_value(node_id, text),
            Self::Linux(b) => b.a11y_set_value(node_id, text),
            Self::MacOs(b) => b.a11y_set_value(node_id, text),
            Self::Windows(b) => b.a11y_set_value(node_id, text),
        }
    }

    fn subscribe_a11y_events(
        &self,
        tx: tokio::sync::mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        match self {
            Self::OsWorld(b) => b.subscribe_a11y_events(tx),
            Self::Linux(b) => b.subscribe_a11y_events(tx),
            Self::MacOs(b) => b.subscribe_a11y_events(tx),
            Self::Windows(b) => b.subscribe_a11y_events(tx),
        }
    }

    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<A11yNode>>> {
        match self {
            Self::OsWorld(b) => b.focused_node(),
            Self::Linux(b) => b.focused_node(),
            Self::MacOs(b) => b.focused_node(),
            Self::Windows(b) => b.focused_node(),
        }
    }
}

impl ShellExecutor for CuBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        match self {
            Self::OsWorld(b) => b.exec_shell(command),
            Self::Linux(b) => b.exec_shell(command),
            Self::MacOs(b) => b.exec_shell(command),
            Self::Windows(b) => b.exec_shell(command),
        }
    }
}

impl Clipboard for CuBackend {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
        match self {
            Self::OsWorld(b) => b.read_clipboard(),
            Self::Linux(b) => b.read_clipboard(),
            Self::MacOs(b) => b.read_clipboard(),
            Self::Windows(b) => b.read_clipboard(),
        }
    }

    fn write_clipboard<'a>(&'a self, text: &'a str) -> BoxFuture<'a, CuResult<()>> {
        match self {
            Self::OsWorld(b) => b.write_clipboard(text),
            Self::Linux(b) => b.write_clipboard(text),
            Self::MacOs(b) => b.write_clipboard(text),
            Self::Windows(b) => b.write_clipboard(text),
        }
    }
}

impl WindowManager for CuBackend {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>> {
        match self {
            Self::OsWorld(b) => b.list_windows(),
            Self::Linux(b) => b.list_windows(),
            Self::MacOs(b) => b.list_windows(),
            Self::Windows(b) => b.list_windows(),
        }
    }

    fn focus_window<'a>(&'a self, id_or_title: &'a str) -> BoxFuture<'a, CuResult<WindowInfo>> {
        match self {
            Self::OsWorld(b) => b.focus_window(id_or_title),
            Self::Linux(b) => b.focus_window(id_or_title),
            Self::MacOs(b) => b.focus_window(id_or_title),
            Self::Windows(b) => b.focus_window(id_or_title),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_backend_resolves_vm_url_to_osworld_and_host_os_otherwise() {
        let with_url = CuBackend::resolve(BackendArg::Auto, Some("http://127.0.0.1:5000"), "linux")
            .expect("auto with vm_url");
        assert_eq!(with_url.label(), "osworld");

        let linux = CuBackend::resolve(BackendArg::Auto, None, "linux").expect("auto linux");
        assert_eq!(linux.label(), "linux");

        let macos = CuBackend::resolve(BackendArg::Auto, None, "macos").expect("auto macos");
        assert_eq!(macos.label(), "macos");

        let windows = CuBackend::resolve(BackendArg::Auto, None, "windows").expect("auto windows");
        assert_eq!(windows.label(), "windows");
    }
}
