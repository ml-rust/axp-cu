use std::future::Future;
use std::pin::Pin;

use crate::a11y_events::{A11yEvent, A11yEventSubscription};
use crate::error::{CuError, CuResult};
use crate::permissions::{PermissionCheck, PermissionReport};
use crate::types::{
    A11yNode, A11ySnapshot, ClickButton, CursorState, ExecResult, MonitorInfo, RawFrame,
    Screenshot, TypeMode, WindowInfo,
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

    /// Probes OS permissions and prerequisites required by this backend.
    fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
        Box::pin(async {
            let check = PermissionCheck::unknown("permission check not implemented by backend");
            Ok(PermissionReport {
                host_os: std::env::consts::OS.to_string(),
                backend: "unknown".to_string(),
                screen_capture: check.clone(),
                accessibility: check.clone(),
                input_injection: check,
                ready: false,
            })
        })
    }

    /// Returns whether the Escape key is currently pressed, if supported.
    fn is_escape_pressed(&self) -> BoxFuture<'_, CuResult<Option<bool>>> {
        Box::pin(async { Ok(None) })
    }

    /// Subscribes to OS-level physical input events (filtering out synthetic/injected
    /// events where supported). Returns `Ok(None)` if not supported by this backend.
    fn subscribe_physical_input(
        &self,
        _tx: tokio::sync::mpsc::Sender<crate::takeover::PhysicalInputEvent>,
    ) -> CuResult<Option<crate::takeover::PhysicalInputSubscription>> {
        Ok(None)
    }

    /// Lists available display monitors and their geometries.
    fn list_monitors(&self) -> BoxFuture<'_, CuResult<Vec<MonitorInfo>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Captures a screenshot of the monitor identified by `monitor_id`.
    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        let _ = monitor_id;
        Box::pin(async {
            Err(CuError::Unsupported(
                "capture_monitor not supported by backend".to_string(),
            ))
        })
    }

    /// Optionally captures raw uncompressed pixels for the monitor identified by `monitor_id`.
    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        let _ = monitor_id;
        Box::pin(async { Ok(None) })
    }

    /// Captures a screenshot of the window identified by `window_id`.
    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        let _ = window_id;
        Box::pin(async {
            Err(CuError::Unsupported(
                "capture_window not supported by backend".to_string(),
            ))
        })
    }

    /// Optionally captures raw uncompressed pixels for the window identified by `window_id`.
    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        let _ = window_id;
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

    /// Releases `button` at the current cursor position without warping to `(0, 0)`.
    /// Backends may override this to avoid unnecessary pointer movement.
    fn mouse_up_current(&self, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        self.mouse_up(0, 0, button)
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

    /// Drags the mouse along a sequence of waypoints `(x, y)` with `button` held.
    ///
    /// Validates `2 <= points.len() <= 256` and caps `duration_ms` at `10_000`.
    /// Guarantees `mouse_up` is called even if an intermediate `mouse_move` fails.
    fn mouse_drag_path(
        &self,
        points: &[(i32, i32)],
        button: ClickButton,
        duration_ms: u32,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let points = points.to_vec();
        Box::pin(async move {
            if points.len() < 2 || points.len() > 256 {
                return Err(CuError::InvalidInput(format!(
                    "mouse_drag_path requires 2..=256 waypoints, got {}",
                    points.len()
                )));
            }
            let total_ms = duration_ms.min(10_000);
            let segments = (points.len() - 1) as u32;
            let per_seg_ms = total_ms.checked_div(segments).unwrap_or(0);
            let first = points[0];
            let last = points[points.len() - 1];

            self.mouse_move(first.0, first.1).await?;
            self.mouse_down(first.0, first.1, button).await?;

            let mut move_err: Option<CuError> = None;
            for pt in &points[1..] {
                if per_seg_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(u64::from(per_seg_ms)))
                        .await;
                }
                if let Err(err) = self.mouse_move(pt.0, pt.1).await {
                    move_err = Some(err);
                    break;
                }
            }

            let up_res = self.mouse_up(last.0, last.1, button).await;
            if let Some(err) = move_err {
                return Err(err);
            }
            up_res
        })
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

    /// Reads the accessibility tree scoped to the window identified by `window_id`.
    fn read_a11y_for_window<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<A11ySnapshot>> {
        let _ = window_id;
        Box::pin(async {
            Err(CuError::Unsupported(
                "read_a11y_for_window not supported by backend".to_string(),
            ))
        })
    }

    /// Invokes the default accessibility action on `node_id`.
    fn a11y_invoke(&self, _node_id: &str) -> BoxFuture<'_, CuResult<()>> {
        Box::pin(async {
            Err(CuError::Unsupported(
                "a11y_invoke not supported by backend".to_string(),
            ))
        })
    }

    /// Sets the value/text of an editable accessibility node identified by `node_id`.
    fn a11y_set_value(&self, _node_id: &str, _text: &str) -> BoxFuture<'_, CuResult<()>> {
        Box::pin(async {
            Err(CuError::Unsupported(
                "a11y_set_value not supported by backend".to_string(),
            ))
        })
    }

    /// Subscribes to OS-level accessibility change events.
    /// Returns `Ok(None)` if event push is not supported by this backend.
    fn subscribe_a11y_events(
        &self,
        _tx: tokio::sync::mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        Ok(None)
    }

    /// Returns the currently focused accessibility node, if known.
    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<A11yNode>>> {
        Box::pin(async { Ok(None) })
    }
}

/// Executes shell commands in the target environment.
pub trait ShellExecutor: Send + Sync {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>>;
}

/// Reads and writes the target desktop's system clipboard.
pub trait Clipboard: Send + Sync {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>>;

    fn write_clipboard<'a>(&'a self, text: &'a str) -> BoxFuture<'a, CuResult<()>>;
}

/// Lists and focuses windows on the target desktop.
pub trait WindowManager: Send + Sync {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>>;

    fn focus_window<'a>(&'a self, id_or_title: &'a str) -> BoxFuture<'a, CuResult<WindowInfo>>;
}
