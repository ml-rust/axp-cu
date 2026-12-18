use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axp_cu_core::{
    A11yEvent, A11yEventSubscription, A11yReader, A11ySnapshot, BoxFuture, ClickButton, Clipboard,
    CuError, CuResult, CursorState, DisplayGeometry, ExecResult, InputCoordSpace, InputInjector,
    InputState, MonitorInfo, PermissionCheck, PermissionReport, RawFrame, ScreenCapture,
    Screenshot, ShellExecutor, TypeMode, WindowInfo, WindowManager, normalize_a11y_node_id,
};

use crate::uia_native::UiaWorker;
use crate::{a11y, capture, input, shell};

/// Converts Windows `xcap::Monitor` physical-pixel geometry and scale factor into [`DisplayGeometry`].
#[must_use]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn monitor_geometry_windows(
    x_px: i32,
    y_px: i32,
    w_px: u32,
    h_px: u32,
    scale: f32,
) -> DisplayGeometry {
    let scale_factor = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let s = f64::from(scale_factor);
    DisplayGeometry {
        origin_x: (f64::from(x_px) / s).round() as i32,
        origin_y: (f64::from(y_px) / s).round() as i32,
        width_pt: (f64::from(w_px) / s).round() as u32,
        height_pt: (f64::from(h_px) / s).round() as u32,
        scale_factor,
        physical_origin_x: x_px,
        physical_origin_y: y_px,
        physical_width: w_px,
        physical_height: h_px,
        input_space: InputCoordSpace::PhysicalPixels,
    }
}

/// Native Windows desktop backend using PowerShell, Win32 input APIs, and UI Automation.
#[derive(Clone)]
pub struct WindowsBackend {
    input_lock: Arc<tokio::sync::Mutex<()>>,
    input_state: Arc<Mutex<InputState>>,
    uia: Arc<UiaWorker>,
    #[cfg(target_os = "windows")]
    enigo: Arc<Mutex<Option<enigo::Enigo>>>,
}

impl fmt::Debug for WindowsBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowsBackend").finish_non_exhaustive()
    }
}

impl WindowsBackend {
    /// Creates a new native Windows backend.
    #[must_use]
    pub fn new() -> Self {
        Self {
            input_lock: Arc::new(tokio::sync::Mutex::new(())),
            input_state: Arc::new(Mutex::new(InputState::default())),
            uia: Arc::new(UiaWorker::new()),
            #[cfg(target_os = "windows")]
            enigo: Arc::new(Mutex::new(None)),
        }
    }

    fn record_button_down(&self, button: ClickButton) {
        if let Ok(mut st) = self.input_state.lock() {
            st.set_button_down(button);
        }
    }

    fn record_button_up(&self, button: ClickButton) {
        if let Ok(mut st) = self.input_state.lock() {
            st.set_button_up(button);
        }
    }

    fn record_key_down(&self, key: &str) {
        if let Ok(mut st) = self.input_state.lock() {
            st.set_key_down(key);
        }
    }

    fn record_key_up(&self, key: &str) {
        if let Ok(mut st) = self.input_state.lock() {
            st.set_key_up(key);
        }
    }

    async fn mouse_move_inner(&self, x: i32, y: i32) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            match tokio::task::spawn_blocking(move || crate::native::mouse_move(&enigo, x, y)).await
            {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        input::mouse_move(x, y).await
    }

    async fn mouse_down_inner(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            match tokio::task::spawn_blocking(move || {
                crate::native::mouse_down(&enigo, x, y, button)
            })
            .await
            {
                Ok(Ok(res)) => {
                    self.record_button_down(button);
                    return Ok(res);
                }
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        let res = input::mouse_down(x, y, button).await?;
        self.record_button_down(button);
        Ok(res)
    }

    async fn mouse_up_inner(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            match tokio::task::spawn_blocking(move || crate::native::mouse_up(&enigo, x, y, button))
                .await
            {
                Ok(Ok(res)) => {
                    self.record_button_up(button);
                    return Ok(res);
                }
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        let res = input::mouse_up(x, y, button).await?;
        self.record_button_up(button);
        Ok(res)
    }

    async fn mouse_up_current_inner(&self, button: ClickButton) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            match tokio::task::spawn_blocking(move || {
                crate::native::mouse_up_current(&enigo, button)
            })
            .await
            {
                Ok(Ok(res)) => {
                    self.record_button_up(button);
                    return Ok(res);
                }
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        let res = input::mouse_up_current(button).await?;
        self.record_button_up(button);
        Ok(res)
    }

    async fn key_down_inner(&self, key: &str) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            let key_native = key.to_string();
            match tokio::task::spawn_blocking(move || crate::native::key_down(&enigo, &key_native))
                .await
            {
                Ok(Ok(res)) => {
                    self.record_key_down(key);
                    return Ok(res);
                }
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        let res = input::key_down(key).await?;
        self.record_key_down(key);
        Ok(res)
    }

    async fn key_up_inner(&self, key: &str) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            let key_native = key.to_string();
            match tokio::task::spawn_blocking(move || crate::native::key_up(&enigo, &key_native))
                .await
            {
                Ok(Ok(res)) => {
                    self.record_key_up(key);
                    return Ok(res);
                }
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        let res = input::key_up(key).await?;
        self.record_key_up(key);
        Ok(res)
    }

    async fn type_text_inner(&self, text: &str, press_enter: bool) -> CuResult<ExecResult> {
        #[cfg(target_os = "windows")]
        {
            let enigo = Arc::clone(&self.enigo);
            let text_for_native = text.to_string();
            match tokio::task::spawn_blocking(move || {
                crate::native::type_text(&enigo, &text_for_native, press_enter)
            })
            .await
            {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        input::type_text(text, press_enter).await
    }
}

impl Default for WindowsBackend {
    fn default() -> Self {
        Self::new()
    }
}

fn ok_exec_result() -> ExecResult {
    ExecResult {
        status: "ok".to_string(),
        output: String::new(),
        error: String::new(),
        returncode: 0,
    }
}

fn is_keys_ascii(text: &str) -> bool {
    text.chars()
        .all(|c| matches!(c, ' '..='~' | '\n' | '\r' | '\t'))
}

struct DragCancelGuard {
    completed: bool,
    button: ClickButton,
    input_state: Arc<Mutex<InputState>>,
    #[cfg(target_os = "windows")]
    enigo: Arc<Mutex<Option<enigo::Enigo>>>,
}

impl Drop for DragCancelGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if let Ok(mut st) = self.input_state.lock() {
            st.set_button_up(self.button);
        }
        let button = self.button;
        #[cfg(target_os = "windows")]
        let enigo = Arc::clone(&self.enigo);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                #[cfg(target_os = "windows")]
                if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || {
                    crate::native::mouse_up_current(&enigo, button)
                })
                .await
                {
                    return;
                }
                let _ = input::mouse_up_current(button).await;
            });
        }
    }
}

struct KeyCancelGuard {
    completed: bool,
    key: String,
    input_state: Arc<Mutex<InputState>>,
    #[cfg(target_os = "windows")]
    enigo: Arc<Mutex<Option<enigo::Enigo>>>,
}

impl Drop for KeyCancelGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        if let Ok(mut st) = self.input_state.lock() {
            st.set_key_up(&self.key);
        }
        let key = std::mem::take(&mut self.key);
        #[cfg(target_os = "windows")]
        let enigo = Arc::clone(&self.enigo);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                #[cfg(target_os = "windows")]
                {
                    let key_native = key.clone();
                    if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || {
                        crate::native::key_up(&enigo, &key_native)
                    })
                    .await
                    {
                        return;
                    }
                }
                let _ = input::key_up(&key).await;
            });
        }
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

    fn list_monitors(&self) -> BoxFuture<'_, CuResult<Vec<MonitorInfo>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                tokio::task::spawn_blocking(crate::native::list_monitors)
                    .await
                    .map_err(|err| {
                        CuError::Backend(format!("list_monitors task panicked: {err}"))
                    })?
            }
            #[cfg(not(target_os = "windows"))]
            {
                Ok(Vec::new())
            }
        })
    }

    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                let id = monitor_id.to_string();
                let raw =
                    tokio::task::spawn_blocking(move || crate::native::capture_monitor_raw(&id))
                        .await
                        .map_err(|err| {
                            CuError::Backend(format!("capture_monitor task panicked: {err}"))
                        })??;
                tokio::task::spawn_blocking(move || capture::encode_raw_frame_png(&raw))
                    .await
                    .map_err(|err| {
                        CuError::Backend(format!("encode_raw_frame_png task panicked: {err}"))
                    })?
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = monitor_id;
                Err(CuError::Unsupported(
                    "capture_monitor is only supported on Windows".to_string(),
                ))
            }
        })
    }

    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                let id = monitor_id.to_string();
                let raw =
                    tokio::task::spawn_blocking(move || crate::native::capture_monitor_raw(&id))
                        .await
                        .map_err(|err| {
                            CuError::Backend(format!("capture_monitor_raw task panicked: {err}"))
                        })??;
                Ok(Some(raw))
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = monitor_id;
                Ok(None)
            }
        })
    }

    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                let id = window_id.to_string();
                let raw =
                    tokio::task::spawn_blocking(move || crate::native::capture_window_raw(&id))
                        .await
                        .map_err(|err| {
                            CuError::Backend(format!("capture_window task panicked: {err}"))
                        })??;
                tokio::task::spawn_blocking(move || capture::encode_raw_frame_png(&raw))
                    .await
                    .map_err(|err| {
                        CuError::Backend(format!("encode_raw_frame_png task panicked: {err}"))
                    })?
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = window_id;
                Err(CuError::Unsupported(
                    "capture_window is only supported on Windows".to_string(),
                ))
            }
        })
    }

    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                let id = window_id.to_string();
                let raw =
                    tokio::task::spawn_blocking(move || crate::native::capture_window_raw(&id))
                        .await
                        .map_err(|err| {
                            CuError::Backend(format!("capture_window_raw task panicked: {err}"))
                        })??;
                Ok(Some(raw))
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = window_id;
                Ok(None)
            }
        })
    }

    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                if let Ok(Some(raw)) = self.capture_raw().await
                    && let Ok(Ok(shot)) =
                        tokio::task::spawn_blocking(move || capture::encode_raw_frame_png(&raw))
                            .await
                {
                    return Ok(shot);
                }
            }
            capture::capture_screen().await
        })
    }

    fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                let enigo = Arc::clone(&self.enigo);
                if let Ok(res) =
                    tokio::task::spawn_blocking(move || crate::native::cursor_state(&enigo)).await
                {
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

    fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
        Box::pin(async move {
            #[cfg(not(target_os = "windows"))]
            {
                let check = PermissionCheck::unavailable(
                    crate::shell::WINDOWS_ONLY_ERROR,
                    "run on Windows",
                );
                Ok(PermissionReport {
                    host_os: std::env::consts::OS.to_string(),
                    backend: "windows".to_string(),
                    screen_capture: check.clone(),
                    accessibility: check.clone(),
                    input_injection: check,
                    ready: false,
                })
            }

            #[cfg(target_os = "windows")]
            {
                let enigo_slot = Arc::clone(&self.enigo);
                let sc_fut =
                    tokio::task::spawn_blocking(|| xcap::Monitor::all().map(|ms| ms.len()));
                let a11y_fut = shell::run_powershell(
                    "Add-Type -AssemblyName UIAutomationClient; [void][System.Windows.Automation.AutomationElement]::RootElement",
                    2,
                );
                let inp_fut = tokio::task::spawn_blocking(move || {
                    crate::native::with_enigo(&enigo_slot, |_| Ok(()))
                });

                let (sc_res, a11y_res, inp_res) = tokio::join!(sc_fut, a11y_fut, inp_fut);

                let screen_capture = match sc_res {
                    Ok(Ok(count)) if count > 0 => PermissionCheck::granted(format!(
                        "{count} Windows display(s) available via xcap"
                    )),
                    Ok(Ok(_)) => PermissionCheck::unavailable(
                        "no Windows monitors reported by xcap",
                        "ensure an interactive Windows desktop session is active",
                    ),
                    Ok(Err(err)) => PermissionCheck::unavailable(
                        format!("xcap::Monitor::all failed: {err}"),
                        "ensure an interactive Windows desktop session is active",
                    ),
                    Err(err) => PermissionCheck::unavailable(
                        format!("xcap::Monitor::all task failed: {err}"),
                        "ensure an interactive Windows desktop session is active",
                    ),
                };

                let accessibility = match a11y_res {
                    Ok(res) if res.returncode == 0 => PermissionCheck::granted(
                        "Windows UIAutomationClient available via PowerShell",
                    ),
                    Ok(res) => PermissionCheck::unavailable(
                        format!(
                            "PowerShell UIA probe failed (exit {}): {}",
                            res.returncode,
                            res.error.trim()
                        ),
                        "ensure PowerShell and .NET UIAutomationClient are available",
                    ),
                    Err(err) => PermissionCheck::unavailable(
                        format!("PowerShell UIA probe failed: {err}"),
                        "ensure powershell.exe and .NET UIAutomationClient are available",
                    ),
                };

                let input_injection = match inp_res {
                    Ok(Ok(())) => {
                        PermissionCheck::granted("Windows Enigo Win32 input injector available")
                    }
                    Ok(Err(err)) => PermissionCheck::unavailable(
                        format!("Enigo initialization failed: {err}"),
                        "ensure an interactive Windows desktop session is active for Win32 input",
                    ),
                    Err(err) => PermissionCheck::unavailable(
                        format!("Enigo probe task failed: {err}"),
                        "ensure an interactive Windows desktop session is active for Win32 input",
                    ),
                };

                let ready = screen_capture.state == axp_cu_core::PermissionState::Granted
                    && input_injection.state == axp_cu_core::PermissionState::Granted;

                Ok(PermissionReport {
                    host_os: std::env::consts::OS.to_string(),
                    backend: "windows".to_string(),
                    screen_capture,
                    accessibility,
                    input_injection,
                    ready,
                })
            }
        })
    }

    fn is_escape_pressed(&self) -> BoxFuture<'_, CuResult<Option<bool>>> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            {
                let pressed = tokio::task::spawn_blocking(|| {
                    use device_query::{DeviceQuery, DeviceState, Keycode};
                    let state = DeviceState::new();
                    state.get_keys().contains(&Keycode::Escape)
                })
                .await
                .map_err(|err| CuError::Backend(format!("escape key probe task failed: {err}")))?;
                Ok(Some(pressed))
            }
            #[cfg(not(target_os = "windows"))]
            {
                Ok(None)
            }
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
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "windows")]
            {
                let enigo = Arc::clone(&self.enigo);
                match tokio::task::spawn_blocking(move || {
                    crate::native::click(&enigo, x, y, button, double)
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
            let _guard = self.input_lock.lock().await;
            self.type_text_inner(&text, press_enter).await
        })
    }

    fn type_text_with_mode(
        &self,
        text: &str,
        press_enter: bool,
        mode: TypeMode,
        restore_clipboard: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let text = text.to_string();
        Box::pin(async move {
            if text.contains('\0') {
                return Err(CuError::InvalidInput(
                    "text must not contain NUL bytes".to_string(),
                ));
            }
            let use_clipboard = match mode {
                TypeMode::Keys => false,
                TypeMode::Clipboard => true,
                TypeMode::Auto => !is_keys_ascii(&text),
            };
            let _guard = self.input_lock.lock().await;
            if use_clipboard {
                input::type_text_clipboard(&text, press_enter, restore_clipboard).await
            } else {
                self.type_text_inner(&text, press_enter).await
            }
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let keys = keys.to_vec();
        Box::pin(async move {
            input::validate_hotkey_keys(&keys)?;
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "windows")]
            {
                let enigo = Arc::clone(&self.enigo);
                let keys_for_native = keys.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::native::hotkey(&enigo, &keys_for_native)
                })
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
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "windows")]
            {
                let enigo = Arc::clone(&self.enigo);
                match tokio::task::spawn_blocking(move || {
                    crate::native::scroll(&enigo, x, y, clicks)
                })
                .await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::scroll(x, y, clicks).await
        })
    }

    fn mouse_move(&self, x: i32, y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            input::validate_coords(x, y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_move_inner(x, y).await
        })
    }

    fn mouse_move_rel(&self, dx: i32, dy: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            input::validate_coords(dx, dy)?;
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "windows")]
            {
                let enigo = Arc::clone(&self.enigo);
                match tokio::task::spawn_blocking(move || {
                    crate::native::mouse_move_rel(&enigo, dx, dy)
                })
                .await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::mouse_move_rel(dx, dy).await
        })
    }

    fn mouse_down(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            input::validate_coords(x, y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_down_inner(x, y, button).await
        })
    }

    fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            input::validate_coords(x, y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_up_inner(x, y, button).await
        })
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
        Box::pin(async move {
            input::validate_coords(from_x, from_y)?;
            input::validate_coords(to_x, to_y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_down_inner(from_x, from_y, button).await?;
            let mut cancel_guard = DragCancelGuard {
                completed: false,
                button,
                input_state: Arc::clone(&self.input_state),
                #[cfg(target_os = "windows")]
                enigo: Arc::clone(&self.enigo),
            };

            let steps = steps.max(1);
            let step_delay = if duration_ms > 0 {
                Duration::from_millis(u64::from(duration_ms)) / u32::from(steps)
            } else {
                Duration::ZERO
            };

            for step in 1..=steps {
                if !step_delay.is_zero() {
                    tokio::time::sleep(step_delay).await;
                }
                let (ix, iy) = if step == steps {
                    (to_x, to_y)
                } else {
                    let t = f64::from(step) / f64::from(steps);
                    (
                        (f64::from(from_x) + f64::from(to_x - from_x) * t).round() as i32,
                        (f64::from(from_y) + f64::from(to_y - from_y) * t).round() as i32,
                    )
                };
                self.mouse_move_inner(ix, iy).await?;
            }

            let res = self.mouse_up_inner(to_x, to_y, button).await?;
            cancel_guard.completed = true;
            Ok(res)
        })
    }

    fn key_press(&self, key: &str, hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            let _ = input::map_windows_vk(&key)?;
            let _guard = self.input_lock.lock().await;
            self.key_down_inner(&key).await?;
            let mut cancel_guard = KeyCancelGuard {
                completed: false,
                key: key.clone(),
                input_state: Arc::clone(&self.input_state),
                #[cfg(target_os = "windows")]
                enigo: Arc::clone(&self.enigo),
            };
            if hold_ms > 0 {
                tokio::time::sleep(Duration::from_millis(u64::from(hold_ms))).await;
            }
            let res = self.key_up_inner(&key).await?;
            cancel_guard.completed = true;
            Ok(res)
        })
    }

    fn key_down(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            let _ = input::map_windows_vk(&key)?;
            let _guard = self.input_lock.lock().await;
            self.key_down_inner(&key).await
        })
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            let _ = input::map_windows_vk(&key)?;
            let _guard = self.input_lock.lock().await;
            self.key_up_inner(&key).await
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            let _guard = self.input_lock.lock().await;
            let (buttons, keys) = match self.input_state.lock() {
                Ok(mut st) => st.take_all_held(),
                Err(_) => {
                    return Err(CuError::Backend(
                        "Windows input state mutex poisoned".to_string(),
                    ));
                }
            };
            let mut first_err: Option<CuError> = None;
            for button in buttons {
                if let Err(err) = self.mouse_up_current_inner(button).await
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }
            for key in keys.into_iter().rev() {
                if let Err(err) = self.key_up_inner(&key).await
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(ok_exec_result())
        })
    }
}

impl A11yReader for WindowsBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        let uia = Arc::clone(&self.uia);
        Box::pin(async move {
            if let Ok(snapshot) = uia.read_tree().await {
                return Ok(snapshot);
            }
            a11y::read_a11y().await
        })
    }

    fn read_a11y_for_window<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<A11ySnapshot>> {
        let uia = Arc::clone(&self.uia);
        let window_id = window_id.to_string();
        Box::pin(async move {
            let raw_id = axp_cu_core::parse_window_id_u64(&window_id)
                .filter(|&id| id != 0)
                .ok_or_else(|| {
                    CuError::InvalidInput(format!("invalid window id: {window_id:?}"))
                })?;
            let hwnd = isize::try_from(raw_id).map_err(|_| {
                CuError::InvalidInput(format!("window id {window_id:?} exceeds isize::MAX"))
            })?;
            uia.read_tree_for_window(hwnd).await
        })
    }

    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::A11yNode>>> {
        let uia = Arc::clone(&self.uia);
        Box::pin(async move {
            match uia.focused_node().await {
                Ok(node) => Ok(node),
                Err(CuError::Unsupported(_)) => {
                    Ok(a11y::read_a11y().await?.focused_node().cloned())
                }
                Err(err) => Err(err),
            }
        })
    }

    fn a11y_invoke(&self, node_id: &str) -> BoxFuture<'_, CuResult<()>> {
        let normalized = normalize_a11y_node_id(node_id).to_string();
        let uia = Arc::clone(&self.uia);
        Box::pin(async move {
            if normalized.is_empty() {
                return Err(CuError::InvalidInput(
                    "a11y node_id must not be empty".to_string(),
                ));
            }
            uia.invoke(normalized).await
        })
    }

    fn a11y_set_value(&self, node_id: &str, text: &str) -> BoxFuture<'_, CuResult<()>> {
        let normalized = normalize_a11y_node_id(node_id).to_string();
        let text = text.to_string();
        let uia = Arc::clone(&self.uia);
        Box::pin(async move {
            if normalized.is_empty() {
                return Err(CuError::InvalidInput(
                    "a11y node_id must not be empty".to_string(),
                ));
            }
            if text.contains('\0') {
                return Err(CuError::InvalidInput(
                    "a11y_set_value text must not contain NUL bytes".to_string(),
                ));
            }
            uia.set_value(normalized, text).await
        })
    }

    fn subscribe_a11y_events(
        &self,
        tx: tokio::sync::mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        self.uia.subscribe_focus(tx)
    }
}

impl ShellExecutor for WindowsBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move { shell::exec_shell(&command).await })
    }
}

impl Clipboard for WindowsBackend {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
        Box::pin(async move { input::read_clipboard().await })
    }

    fn write_clipboard<'a>(&'a self, text: &'a str) -> BoxFuture<'a, CuResult<()>> {
        Box::pin(async move { input::write_clipboard(text).await })
    }
}

fn encode_utf16le_base64(s: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bytes = Vec::with_capacity(s.len() * 2);
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(TABLE[b0 >> 2] as char);
        out.push(TABLE[((b0 & 0x03) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((b1 & 0x0f) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Builds a UTF-16LE base64-encoded PowerShell `-EncodedCommand` payload to focus `pid`.
#[must_use]
pub fn build_windows_focus_ps(pid: u32) -> String {
    let script =
        format!("if (-not (New-Object -ComObject WScript.Shell).AppActivate({pid})) {{ exit 1 }}");
    encode_utf16le_base64(&script)
}

impl WindowManager for WindowsBackend {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>> {
        Box::pin(async move {
            #[cfg(not(target_os = "windows"))]
            {
                Err(CuError::Backend(
                    crate::shell::WINDOWS_ONLY_ERROR.to_string(),
                ))
            }
            #[cfg(target_os = "windows")]
            {
                let wins = tokio::task::spawn_blocking(|| {
                    let list = xcap::Window::all()
                        .map_err(|e| CuError::Backend(format!("xcap::Window::all failed: {e}")))?;
                    let mut out = Vec::new();
                    for w in list {
                        if w.is_minimized().unwrap_or(false) {
                            continue;
                        }
                        let width = w.width().unwrap_or(0);
                        let height = w.height().unwrap_or(0);
                        if width == 0 || height == 0 {
                            continue;
                        }
                        let bounds = match (w.x(), w.y()) {
                            (Ok(x), Ok(y)) => Some(axp_cu_core::Rect {
                                x,
                                y,
                                width,
                                height,
                            }),
                            _ => None,
                        };
                        out.push(WindowInfo {
                            title: w.title().unwrap_or_default(),
                            bounds,
                            focused: w.is_focused().unwrap_or(false),
                            coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
                            window_id: w.id().ok().map(|id| id.to_string()),
                            app_name: w.app_name().ok(),
                            pid: w.pid().ok().filter(|&p| p > 0),
                            process_start_time_ms: None,
                        });
                    }
                    let pids: Vec<u32> = out.iter().filter_map(|w| w.pid).collect();
                    let start_times = crate::native::process_start_times_ms(&pids);
                    for w in &mut out {
                        w.process_start_time_ms =
                            w.pid.and_then(|pid| start_times.get(&pid).copied());
                    }
                    Ok::<_, CuError>(out)
                })
                .await
                .map_err(|e| CuError::Backend(format!("list_windows task panicked: {e}")))??;

                Ok(wins)
            }
        })
    }

    fn focus_window<'a>(&'a self, id_or_title: &'a str) -> BoxFuture<'a, CuResult<WindowInfo>> {
        Box::pin(async move {
            if id_or_title.trim().is_empty()
                || id_or_title.chars().any(|c| c == '\0' || c.is_control())
            {
                return Err(CuError::InvalidInput(
                    "window id_or_title must not be empty or contain control characters"
                        .to_string(),
                ));
            }
            #[cfg(not(target_os = "windows"))]
            {
                Err(CuError::Backend(
                    crate::shell::WINDOWS_ONLY_ERROR.to_string(),
                ))
            }
            #[cfg(target_os = "windows")]
            {
                let windows = self.list_windows().await?;
                let matched = axp_cu_core::match_window(&windows, id_or_title)
                    .cloned()
                    .ok_or_else(|| {
                        CuError::InvalidInput(format!("no matching window for {id_or_title:?}"))
                    })?;

                let pid = matched
                    .pid
                    .ok_or_else(|| CuError::Backend("matched window has no pid".to_string()))?;
                let encoded = build_windows_focus_ps(pid);

                let out = tokio::time::timeout(
                    Duration::from_secs(2),
                    tokio::process::Command::new("powershell")
                        .args([
                            "-NoProfile",
                            "-NonInteractive",
                            "-WindowStyle",
                            "Hidden",
                            "-EncodedCommand",
                            &encoded,
                        ])
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .map_err(|_| CuError::Backend("powershell AppActivate timed out".to_string()))?
                .map_err(|e| CuError::Backend(format!("powershell AppActivate failed: {e}")))?;

                if !out.status.success() {
                    return Err(CuError::Backend(format!(
                        "powershell AppActivate failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )));
                }

                crate::native::invalidate_window_cache();
                Ok(matched)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructs_windows_backend() {
        let backend = WindowsBackend::default();
        let _cloned = backend.clone();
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

    #[test]
    fn build_windows_focus_ps_produces_valid_base64() {
        let encoded = build_windows_focus_ps(4242);
        assert!(!encoded.is_empty());
        assert_eq!(encoded.len() % 4, 0);
        assert!(
            encoded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
        );
    }

    #[tokio::test]
    async fn check_permissions_and_a11y_actions_behave_cleanly() {
        let backend = WindowsBackend::new();
        let report = backend
            .check_permissions()
            .await
            .expect("check_permissions must never error");
        assert_eq!(report.backend, "windows");
        assert_eq!(report.host_os, std::env::consts::OS);
        #[cfg(not(target_os = "windows"))]
        {
            use axp_cu_core::PermissionState;
            assert_eq!(report.screen_capture.state, PermissionState::Unavailable);
            assert_eq!(report.accessibility.state, PermissionState::Unavailable);
            assert_eq!(report.input_injection.state, PermissionState::Unavailable);
            assert!(!report.ready);
        }

        assert!(matches!(
            backend.a11y_invoke("a11y:   ").await,
            Err(CuError::InvalidInput(_))
        ));
        #[cfg(target_os = "windows")]
        {
            assert!(matches!(
                backend.a11y_invoke("a11y:deadbeef").await,
                Err(CuError::InvalidInput(_) | CuError::Backend(_))
            ));
            assert!(matches!(
                backend.a11y_set_value("deadbeef", "ok").await,
                Err(CuError::InvalidInput(_) | CuError::Backend(_))
            ));
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert!(matches!(
                backend.a11y_invoke("a11y:deadbeef").await,
                Err(CuError::Unsupported(_))
            ));
            assert!(matches!(
                backend.a11y_set_value("deadbeef", "ok").await,
                Err(CuError::Unsupported(_))
            ));
        }
        assert!(matches!(
            backend.a11y_set_value("deadbeef", "bad\0").await,
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn windows_monitor_geometry_scales_physical_to_logical() {
        let geom = monitor_geometry_windows(-3840, 0, 3840, 2160, 1.5);
        assert_eq!(geom.physical_width, 3840);
        assert_eq!(geom.physical_height, 2160);
        assert_eq!(geom.width_pt, 2560);
        assert_eq!(geom.height_pt, 1440);
        assert_eq!(geom.physical_origin_x, -3840);
        assert_eq!(geom.physical_origin_y, 0);
        assert_eq!(geom.origin_x, -2560);
        assert_eq!(geom.origin_y, 0);
        assert_eq!(geom.scale_factor, 1.5);
        assert_eq!(geom.input_space, InputCoordSpace::PhysicalPixels);
    }
}
