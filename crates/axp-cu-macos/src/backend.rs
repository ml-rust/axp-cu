use std::sync::{Arc, Mutex};
use std::time::Duration;

use axp_cu_core::{
    A11yEvent, A11yEventSubscription, A11yReader, A11ySnapshot, BoxFuture, ClickButton, Clipboard,
    CuError, CuResult, CursorState, DisplayGeometry, ExecResult, InputCoordSpace, InputInjector,
    InputState, MonitorInfo, PermissionCheck, PermissionReport, RawFrame, ScreenCapture,
    Screenshot, ShellExecutor, TypeMode, WindowInfo, WindowManager, normalize_a11y_node_id,
};

use crate::{a11y, capture, input, shell};

/// Converts macOS `xcap::Monitor` logical-point geometry and scale factor into [`DisplayGeometry`].
#[must_use]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn monitor_geometry_macos(
    x_pt: i32,
    y_pt: i32,
    w_pt: u32,
    h_pt: u32,
    scale: f32,
) -> DisplayGeometry {
    let scale_factor = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let s = f64::from(scale_factor);
    DisplayGeometry {
        origin_x: x_pt,
        origin_y: y_pt,
        width_pt: w_pt,
        height_pt: h_pt,
        scale_factor,
        physical_origin_x: (f64::from(x_pt) * s).round() as i32,
        physical_origin_y: (f64::from(y_pt) * s).round() as i32,
        physical_width: (f64::from(w_pt) * s).round() as u32,
        physical_height: (f64::from(h_pt) * s).round() as u32,
        input_space: InputCoordSpace::LogicalPoints,
    }
}

/// Native macOS computer-use backend (`screencapture`, JXA CoreGraphics, AXUIElement, `sh`).
#[derive(Debug, Clone)]
pub struct MacOsBackend {
    input_lock: Arc<tokio::sync::Mutex<()>>,
    input_state: Arc<Mutex<InputState>>,
    #[cfg(target_os = "macos")]
    a11y_cache: crate::a11y_native::NativeA11yCache,
}

impl MacOsBackend {
    /// Creates a new native macOS computer-use backend.
    #[must_use]
    pub fn new() -> Self {
        Self {
            input_lock: Arc::new(tokio::sync::Mutex::new(())),
            input_state: Arc::new(Mutex::new(InputState::default())),
            #[cfg(target_os = "macos")]
            a11y_cache: crate::a11y_native::new_native_a11y_cache(),
        }
    }

    fn held_buttons_snapshot(&self) -> Vec<ClickButton> {
        self.input_state
            .lock()
            .map(|st| st.held_buttons())
            .unwrap_or_default()
    }

    #[cfg(target_os = "macos")]
    fn held_cg_flags_snapshot(&self) -> core_graphics::event::CGEventFlags {
        self.input_state
            .lock()
            .map(|st| crate::native::held_cg_flags(&st))
            .unwrap_or(core_graphics::event::CGEventFlags::CGEventFlagNull)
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
        let held_buttons = self.held_buttons_snapshot();
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            let buttons_for_native = held_buttons.clone();
            match tokio::task::spawn_blocking(move || {
                crate::native::mouse_move(x, y, &buttons_for_native, flags)
            })
            .await
            {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        input::mouse_move(x, y, held_buttons.first().copied()).await
    }

    async fn mouse_down_inner(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        #[cfg(target_os = "macos")]
        let held_buttons = self.held_buttons_snapshot();
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            match tokio::task::spawn_blocking(move || {
                crate::native::mouse_down(x, y, button, &held_buttons, flags)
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
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            match tokio::task::spawn_blocking(move || crate::native::mouse_up(x, y, button, flags))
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
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            match tokio::task::spawn_blocking(move || {
                crate::native::mouse_up_current(button, flags)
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
        let res = input::mouse_up(0, 0, button).await?;
        self.record_button_up(button);
        Ok(res)
    }

    async fn key_down_inner(&self, key: &str) -> CuResult<ExecResult> {
        self.record_key_down(key);
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            let key_native = key.to_string();
            match tokio::task::spawn_blocking(move || crate::native::key_down(&key_native, flags))
                .await
            {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(err @ CuError::InvalidInput(_))) => {
                    self.record_key_up(key);
                    return Err(err);
                }
                _ => {}
            }
        }
        match input::key_down(key).await {
            Ok(res) => Ok(res),
            Err(err) => {
                self.record_key_up(key);
                Err(err)
            }
        }
    }

    async fn key_up_inner(&self, key: &str) -> CuResult<ExecResult> {
        self.record_key_up(key);
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            let key_native = key.to_string();
            match tokio::task::spawn_blocking(move || crate::native::key_up(&key_native, flags))
                .await
            {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        input::key_up(key).await
    }

    async fn type_text_inner(&self, text: &str, press_enter: bool) -> CuResult<ExecResult> {
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            let text_for_native = text.to_string();
            match tokio::task::spawn_blocking(move || {
                crate::native::type_text(&text_for_native, press_enter, flags)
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

    async fn hotkey_inner(&self, keys: &[String]) -> CuResult<ExecResult> {
        #[cfg(target_os = "macos")]
        {
            let flags = self.held_cg_flags_snapshot();
            let keys_for_native = keys.to_vec();
            match tokio::task::spawn_blocking(move || {
                crate::native::hotkey(&keys_for_native, flags)
            })
            .await
            {
                Ok(Ok(res)) => return Ok(res),
                Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                _ => {}
            }
        }
        input::hotkey(keys).await
    }
}

impl Default for MacOsBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_accessibility_probe(
    success: bool,
    code: Option<i32>,
    stdout: &str,
    stderr: &str,
) -> PermissionCheck {
    let out = stdout.trim();
    let err = stderr.trim();
    let err_lower = err.to_ascii_lowercase();
    if err_lower.contains("-25211")
        || err_lower.contains("-1719")
        || err_lower.contains("not allowed assistive access")
    {
        return PermissionCheck::denied(
            format!("macOS Accessibility permission denied: {err}"),
            "enable Accessibility for this application in System Settings > Privacy & Security > Accessibility",
        );
    }
    if success && out.eq_ignore_ascii_case("true") {
        return PermissionCheck::granted(
            "macOS Accessibility (System Events UI elements) is enabled",
        );
    }
    if success && out.eq_ignore_ascii_case("false") {
        return PermissionCheck::denied(
            "macOS Accessibility permission disabled (UI elements enabled = false)",
            "enable Accessibility for this application in System Settings > Privacy & Security > Accessibility",
        );
    }
    PermissionCheck::unavailable(
        format!("macOS Accessibility probe failed (exit {code:?}): {err}"),
        "verify System Events is accessible and enable Accessibility in System Settings > Privacy & Security > Accessibility",
    )
}

#[cfg(any(target_os = "macos", test))]
fn parse_macos_screencapture_probe(
    success: bool,
    has_bytes: bool,
    code: Option<i32>,
    stderr: &str,
) -> PermissionCheck {
    let err = stderr.trim();
    let err_lower = err.to_ascii_lowercase();
    if success && has_bytes {
        return PermissionCheck::granted(
            "macOS Screen Recording available (xcap displays found and screencapture succeeded)",
        );
    }
    if err_lower.contains("could not create image")
        || err_lower.contains("not permitted")
        || err_lower.contains("denied")
    {
        return PermissionCheck::denied(
            format!("macOS Screen Recording denied: {err}"),
            "enable Screen Recording for this application in System Settings > Privacy & Security > Screen Recording",
        );
    }
    PermissionCheck::unavailable(
        format!("macOS screencapture probe failed (exit {code:?}): {err}"),
        "enable Screen Recording for this application in System Settings > Privacy & Security > Screen Recording",
    )
}

#[cfg(target_os = "macos")]
struct ProbeFileGuard(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Drop for ProbeFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "macos")]
async fn probe_macos_accessibility() -> PermissionCheck {
    if macos_accessibility_client::accessibility::application_is_trusted() {
        return PermissionCheck::granted("macOS Accessibility trusted (AXIsProcessTrusted)");
    }
    let fut = tokio::process::Command::new("osascript")
        .args([
            "-e",
            "tell application \"System Events\" to get UI elements enabled",
        ])
        .kill_on_drop(true)
        .output();

    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(Ok(out)) => parse_macos_accessibility_probe(
            out.status.success(),
            out.status.code(),
            &String::from_utf8_lossy(&out.stdout),
            &String::from_utf8_lossy(&out.stderr),
        ),
        Ok(Err(err)) => PermissionCheck::unavailable(
            format!("failed to execute osascript Accessibility probe: {err}"),
            "enable Accessibility in System Settings > Privacy & Security > Accessibility",
        ),
        Err(_) => PermissionCheck::unavailable(
            "osascript Accessibility probe timed out after 2s",
            "enable Accessibility in System Settings > Privacy & Security > Accessibility",
        ),
    }
}

#[cfg(target_os = "macos")]
async fn probe_macos_screen_capture() -> PermissionCheck {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

    match tokio::task::spawn_blocking(xcap::Monitor::all).await {
        Ok(Ok(monitors)) if !monitors.is_empty() => {}
        Ok(Ok(_)) => {
            return PermissionCheck::unavailable(
                "no macOS displays reported by xcap::Monitor::all",
                "connect a display and grant Screen Recording in System Settings > Privacy & Security > Screen Recording",
            );
        }
        Ok(Err(err)) => {
            return PermissionCheck::unavailable(
                format!("xcap::Monitor::all failed: {err}"),
                "grant Screen Recording in System Settings > Privacy & Security > Screen Recording",
            );
        }
        Err(err) => {
            return PermissionCheck::unavailable(
                format!("xcap::Monitor::all task failed: {err}"),
                "grant Screen Recording in System Settings > Privacy & Security > Screen Recording",
            );
        }
    }

    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "axp-cu-perm-probe-{}-{seq}.png",
        std::process::id()
    ));
    let Some(path_str) = path.to_str().map(ToOwned::to_owned) else {
        return PermissionCheck::unavailable(
            "non-UTF-8 temp directory path for screencapture probe",
            "grant Screen Recording in System Settings > Privacy & Security > Screen Recording",
        );
    };
    let _guard = ProbeFileGuard(path.clone());
    let args = capture::build_screencapture_args(&path_str);

    let fut = tokio::process::Command::new("screencapture")
        .args(&args)
        .kill_on_drop(true)
        .output();

    match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(Ok(out)) => {
            let has_bytes = std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
            parse_macos_screencapture_probe(
                out.status.success(),
                has_bytes,
                out.status.code(),
                &String::from_utf8_lossy(&out.stderr),
            )
        }
        Ok(Err(err)) => PermissionCheck::unavailable(
            format!("failed to execute screencapture probe: {err}"),
            "grant Screen Recording in System Settings > Privacy & Security > Screen Recording",
        ),
        Err(_) => PermissionCheck::unavailable(
            "screencapture probe timed out after 2s",
            "grant Screen Recording in System Settings > Privacy & Security > Screen Recording",
        ),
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

struct DragCancelGuard {
    completed: bool,
    button: ClickButton,
    input_state: Arc<Mutex<InputState>>,
}

impl Drop for DragCancelGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        #[cfg(target_os = "macos")]
        let flags = if let Ok(mut st) = self.input_state.lock() {
            st.set_button_up(self.button);
            crate::native::held_cg_flags(&st)
        } else {
            core_graphics::event::CGEventFlags::CGEventFlagNull
        };
        #[cfg(not(target_os = "macos"))]
        if let Ok(mut st) = self.input_state.lock() {
            st.set_button_up(self.button);
        }
        let button = self.button;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                #[cfg(target_os = "macos")]
                if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || {
                    crate::native::mouse_up_current(button, flags)
                })
                .await
                {
                    return;
                }
                let _ = input::mouse_up(0, 0, button).await;
            });
        }
    }
}

struct KeyCancelGuard {
    completed: bool,
    key: String,
    input_state: Arc<Mutex<InputState>>,
}

impl Drop for KeyCancelGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        #[cfg(target_os = "macos")]
        let flags = if let Ok(mut st) = self.input_state.lock() {
            st.set_key_up(&self.key);
            crate::native::held_cg_flags(&st)
        } else {
            core_graphics::event::CGEventFlags::CGEventFlagNull
        };
        #[cfg(not(target_os = "macos"))]
        if let Ok(mut st) = self.input_state.lock() {
            st.set_key_up(&self.key);
        }
        let key = std::mem::take(&mut self.key);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                #[cfg(target_os = "macos")]
                {
                    let key_native = key.clone();
                    if let Ok(Ok(_)) = tokio::task::spawn_blocking(move || {
                        crate::native::key_up(&key_native, flags)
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

impl ScreenCapture for MacOsBackend {
    fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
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
            #[cfg(target_os = "macos")]
            {
                tokio::task::spawn_blocking(crate::native::list_monitors)
                    .await
                    .map_err(|err| {
                        CuError::Backend(format!("list_monitors task panicked: {err}"))
                    })?
            }
            #[cfg(not(target_os = "macos"))]
            {
                Ok(Vec::new())
            }
        })
    }

    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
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
            #[cfg(not(target_os = "macos"))]
            {
                let _ = monitor_id;
                Err(CuError::Unsupported(
                    "capture_monitor is only supported on macOS".to_string(),
                ))
            }
        })
    }

    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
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
            #[cfg(not(target_os = "macos"))]
            {
                let _ = monitor_id;
                Ok(None)
            }
        })
    }

    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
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
                        CuError::Backend(format!("capture_window encode task panicked: {err}"))
                    })?
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = window_id;
                Err(CuError::Unsupported(
                    "capture_window is only supported on macOS".to_string(),
                ))
            }
        })
    }

    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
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
            #[cfg(not(target_os = "macos"))]
            {
                let _ = window_id;
                Ok(None)
            }
        })
    }

    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                if let Ok(Ok(raw)) = tokio::task::spawn_blocking(crate::native::capture_raw).await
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
            #[cfg(target_os = "macos")]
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
            #[cfg(target_os = "macos")]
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
            #[cfg(not(target_os = "macos"))]
            {
                let check = PermissionCheck::unavailable(
                    "macOS desktop backend requires macOS",
                    "run on macOS",
                );
                Ok(PermissionReport {
                    host_os: std::env::consts::OS.to_string(),
                    backend: "macos".to_string(),
                    screen_capture: check.clone(),
                    accessibility: check.clone(),
                    input_injection: check,
                    ready: false,
                })
            }

            #[cfg(target_os = "macos")]
            {
                let (screen_capture, accessibility) =
                    tokio::join!(probe_macos_screen_capture(), probe_macos_accessibility());
                let input_injection = match accessibility.state {
                    axp_cu_core::PermissionState::Granted => PermissionCheck::granted(
                        "macOS Accessibility granted for CGEvent/System Events input injection",
                    ),
                    axp_cu_core::PermissionState::Denied => PermissionCheck::denied(
                        "macOS Accessibility permission denied for input injection",
                        "enable Accessibility for this application in System Settings > Privacy & Security > Accessibility",
                    ),
                    axp_cu_core::PermissionState::Unavailable
                    | axp_cu_core::PermissionState::Unknown => PermissionCheck::unavailable(
                        "input injection availability unknown because Accessibility probe failed",
                        "enable Accessibility for this application in System Settings > Privacy & Security > Accessibility",
                    ),
                };
                let ready = screen_capture.state == axp_cu_core::PermissionState::Granted
                    && input_injection.state == axp_cu_core::PermissionState::Granted;
                Ok(PermissionReport {
                    host_os: std::env::consts::OS.to_string(),
                    backend: "macos".to_string(),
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
            #[cfg(target_os = "macos")]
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
            #[cfg(not(target_os = "macos"))]
            {
                Ok(None)
            }
        })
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
        Box::pin(async move {
            input::validate_coords(x, y)?;
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "macos")]
            {
                let held_buttons = self.held_buttons_snapshot();
                let flags = self.held_cg_flags_snapshot();
                match tokio::task::spawn_blocking(move || {
                    crate::native::click(x, y, button, double, &held_buttons, flags)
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
                    "text to type must not contain NUL bytes".to_string(),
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
                    "text to type must not contain NUL bytes".to_string(),
                ));
            }
            let _guard = self.input_lock.lock().await;
            if mode != TypeMode::Clipboard {
                return self.type_text_inner(&text, press_enter).await;
            }
            if text.is_empty() && !press_enter {
                return Ok(ok_exec_result());
            }
            let prev = if restore_clipboard {
                input::get_clipboard().await
            } else {
                None
            };
            input::set_clipboard(text.as_bytes()).await?;
            let paste_res = self
                .hotkey_inner(&["cmd".to_string(), "v".to_string()])
                .await;
            let final_res = if paste_res.is_ok() && press_enter {
                self.hotkey_inner(&["return".to_string()]).await
            } else {
                paste_res
            };
            if let Some(prev_bytes) = prev {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = input::set_clipboard(&prev_bytes).await;
            }
            final_res
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let keys = keys.to_vec();
        Box::pin(async move {
            input::validate_hotkey(&keys)?;
            let _guard = self.input_lock.lock().await;
            self.hotkey_inner(&keys).await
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
            #[cfg(target_os = "macos")]
            {
                let held_buttons = self.held_buttons_snapshot();
                let flags = self.held_cg_flags_snapshot();
                match tokio::task::spawn_blocking(move || {
                    crate::native::scroll(x, y, clicks, &held_buttons, flags)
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
            let held_buttons = self.held_buttons_snapshot();
            #[cfg(target_os = "macos")]
            {
                let flags = self.held_cg_flags_snapshot();
                let buttons_native = held_buttons.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::native::mouse_move_rel(dx, dy, &buttons_native, flags)
                })
                .await
                {
                    Ok(Ok(res)) => return Ok(res),
                    Ok(Err(err @ CuError::InvalidInput(_))) => return Err(err),
                    _ => {}
                }
            }
            input::mouse_move_rel(dx, dy, held_buttons.first().copied()).await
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
            let _ = input::validate_key(&key)?;
            let _guard = self.input_lock.lock().await;
            self.key_down_inner(&key).await?;
            let mut cancel_guard = KeyCancelGuard {
                completed: false,
                key: key.clone(),
                input_state: Arc::clone(&self.input_state),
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
            let _ = input::validate_key(&key)?;
            let _guard = self.input_lock.lock().await;
            self.key_down_inner(&key).await
        })
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            let _ = input::validate_key(&key)?;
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
                        "macOS input state mutex poisoned".to_string(),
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

impl A11yReader for MacOsBackend {
    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::A11yNode>>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                if crate::a11y_native::is_accessibility_trusted()
                    && let Ok(node) = crate::a11y_native::focused_node_native().await
                {
                    return Ok(node);
                }
            }
            Ok(self.read_a11y().await?.focused_node().cloned())
        })
    }

    fn subscribe_a11y_events(
        &self,
        tx: tokio::sync::mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        #[cfg(target_os = "macos")]
        {
            crate::a11y_native::subscribe_a11y_events_native(tx)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = tx;
            Ok(None)
        }
    }

    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                if !crate::a11y_native::is_accessibility_trusted() {
                    return Err(CuError::Backend(
                        "macOS Accessibility permission denied; enable Accessibility for this application in System Settings > Privacy & Security > Accessibility"
                            .to_string(),
                    ));
                }
                match crate::a11y_native::read_a11y_native(&self.a11y_cache).await {
                    Ok(snapshot) => return Ok(snapshot),
                    Err(_) => {
                        if let Ok(mut guard) = self.a11y_cache.write() {
                            guard.clear();
                        }
                    }
                }
            }
            a11y::read_a11y().await
        })
    }

    fn read_a11y_for_window<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<A11ySnapshot>> {
        Box::pin(async move {
            #[cfg(not(target_os = "macos"))]
            {
                let _ = window_id;
                Err(CuError::Unsupported(
                    "read_a11y_for_window is only supported on macOS".to_string(),
                ))
            }
            #[cfg(target_os = "macos")]
            {
                let windows = self.list_windows().await?;
                let target = windows
                    .into_iter()
                    .find(|w| {
                        w.window_id
                            .as_deref()
                            .is_some_and(|wid| axp_cu_core::window_id_matches(wid, window_id))
                    })
                    .ok_or_else(|| {
                        CuError::InvalidInput(format!("unknown window id: {window_id}"))
                    })?;
                let pid = target
                    .pid
                    .and_then(|p| i32::try_from(p).ok())
                    .ok_or_else(|| {
                        CuError::Backend(format!("target window {window_id} has no valid PID"))
                    })?;
                let title = target.title;
                let bounds = target.bounds;
                let cache = Arc::clone(&self.a11y_cache);
                tokio::task::spawn_blocking(move || {
                    crate::a11y_native::read_a11y_for_window(&cache, pid, &title, bounds)
                })
                .await
                .map_err(|err| {
                    CuError::Backend(format!("read_a11y_for_window task panicked: {err}"))
                })?
            }
        })
    }

    fn a11y_invoke(&self, node_id: &str) -> BoxFuture<'_, CuResult<()>> {
        let normalized = normalize_a11y_node_id(node_id).to_string();
        Box::pin(async move {
            if normalized.is_empty() {
                return Err(CuError::InvalidInput(
                    "a11y node_id must not be empty".to_string(),
                ));
            }
            #[cfg(target_os = "macos")]
            {
                crate::a11y_native::a11y_invoke_native(&self.a11y_cache, &normalized).await
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(CuError::Unsupported(
                    "focus-free macOS AX invoke requires native AXUIElement handle".to_string(),
                ))
            }
        })
    }

    fn a11y_set_value(&self, node_id: &str, text: &str) -> BoxFuture<'_, CuResult<()>> {
        let normalized = normalize_a11y_node_id(node_id).to_string();
        let text = text.to_string();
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
            #[cfg(target_os = "macos")]
            {
                crate::a11y_native::a11y_set_value_native(&self.a11y_cache, &normalized, &text)
                    .await
            }
            #[cfg(not(target_os = "macos"))]
            {
                let _ = &text;
                Err(CuError::Unsupported(
                    "focus-free macOS AX set_value requires native AXUIElement handle".to_string(),
                ))
            }
        })
    }
}

impl ShellExecutor for MacOsBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move { shell::exec_shell(&command).await })
    }
}

impl Clipboard for MacOsBackend {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
        Box::pin(async move {
            #[cfg(target_os = "macos")]
            {
                match input::get_clipboard().await {
                    Some(bytes) if !bytes.is_empty() => {
                        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                    }
                    _ => Ok(None),
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(CuError::Backend("axp-cu-macos requires macOS".to_string()))
            }
        })
    }

    fn write_clipboard<'a>(&'a self, text: &'a str) -> BoxFuture<'a, CuResult<()>> {
        Box::pin(async move {
            if text.contains('\0') {
                return Err(CuError::InvalidInput(
                    "clipboard text must not contain NUL bytes".to_string(),
                ));
            }
            #[cfg(target_os = "macos")]
            {
                input::set_clipboard(text.as_bytes()).await
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(CuError::Backend("axp-cu-macos requires macOS".to_string()))
            }
        })
    }
}

/// Builds an AppleScript snippet to activate `app_name`, escaping `\` and `"`.
pub fn build_macos_activate_applescript(app_name: &str) -> CuResult<String> {
    if app_name.trim().is_empty() || app_name.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(CuError::InvalidInput(
            "app_name must not be empty or contain control characters".to_string(),
        ));
    }
    let escaped = app_name.replace('\\', "\\\\").replace('"', "\\\"");
    Ok(format!("tell application \"{escaped}\" to activate"))
}

impl WindowManager for MacOsBackend {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>> {
        Box::pin(async move {
            #[cfg(not(target_os = "macos"))]
            {
                Err(CuError::Backend("axp-cu-macos requires macOS".to_string()))
            }
            #[cfg(target_os = "macos")]
            {
                let wins = tokio::task::spawn_blocking(|| {
                    let list = xcap::Window::all()
                        .map_err(|e| CuError::Backend(format!("xcap::Window::all failed: {e}")))?;
                    let mut out = Vec::new();
                    let mut pids = Vec::new();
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
                        let pid = w.pid().ok().filter(|&p| p > 0);
                        if let Some(p) = pid {
                            pids.push(p);
                        }
                        out.push(WindowInfo {
                            title: w.title().unwrap_or_default(),
                            bounds,
                            focused: w.is_focused().unwrap_or(false),
                            coord_space: axp_cu_core::InputCoordSpace::LogicalPoints,
                            window_id: w.id().ok().map(|id| id.to_string()),
                            app_name: w.app_name().ok(),
                            pid,
                            process_start_time_ms: None,
                        });
                    }
                    let start_times = crate::native::process_start_times_ms(&pids);
                    for w in &mut out {
                        w.process_start_time_ms = w.pid.and_then(|p| start_times.get(&p).copied());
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
            #[cfg(not(target_os = "macos"))]
            {
                Err(CuError::Backend("axp-cu-macos requires macOS".to_string()))
            }
            #[cfg(target_os = "macos")]
            {
                let windows = self.list_windows().await?;
                let matched = axp_cu_core::match_window(&windows, id_or_title)
                    .cloned()
                    .ok_or_else(|| {
                        CuError::InvalidInput(format!("no matching window for {id_or_title:?}"))
                    })?;

                let target_app = matched
                    .app_name
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&matched.title);
                let script = build_macos_activate_applescript(target_app)?;

                let out = tokio::time::timeout(
                    Duration::from_secs(2),
                    tokio::process::Command::new("osascript")
                        .args(["-e", &script])
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .map_err(|_| CuError::Backend("osascript activate timed out".to_string()))?
                .map_err(|e| CuError::Backend(format!("osascript activate failed: {e}")))?;

                if !out.status.success() {
                    return Err(CuError::Backend(format!(
                        "osascript activate failed: {}",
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
    use axp_cu_core::CuError;

    fn assert_traits<
        T: ScreenCapture + InputInjector + A11yReader + ShellExecutor + WindowManager,
    >() {
    }

    #[test]
    fn build_macos_activate_applescript_escapes_and_rejects_control() {
        let script = build_macos_activate_applescript(r#"My "App"\Name"#).expect("valid");
        assert_eq!(script, r#"tell application "My \"App\"\\Name" to activate"#);
        assert!(build_macos_activate_applescript("").is_err());
        assert!(build_macos_activate_applescript("bad\0app").is_err());
        assert!(build_macos_activate_applescript("bad\napp").is_err());
    }

    #[test]
    fn implements_all_cu_traits() {
        assert_traits::<MacOsBackend>();
        let backend = MacOsBackend::default();
        let _cloned = backend.clone();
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

    #[test]
    fn parses_macos_accessibility_and_screencapture_probes() {
        use axp_cu_core::PermissionState;
        let denied_25211 = parse_macos_accessibility_probe(
            false,
            Some(1),
            "",
            "execution error: System Events got an error: osascript is not allowed assistive access. (-25211)",
        );
        assert_eq!(denied_25211.state, PermissionState::Denied);
        assert!(
            denied_25211
                .remediation
                .as_deref()
                .is_some_and(|r| r.contains("System Settings > Privacy & Security > Accessibility"))
        );

        let denied_1719 = parse_macos_accessibility_probe(
            false,
            Some(1),
            "",
            "execution error: System Events got an error: (-1719)",
        );
        assert_eq!(denied_1719.state, PermissionState::Denied);

        let granted = parse_macos_accessibility_probe(true, Some(0), "true\n", "");
        assert_eq!(granted.state, PermissionState::Granted);

        let disabled = parse_macos_accessibility_probe(true, Some(0), "false\n", "");
        assert_eq!(disabled.state, PermissionState::Denied);

        let sc_ok = parse_macos_screencapture_probe(true, true, Some(0), "");
        assert_eq!(sc_ok.state, PermissionState::Granted);

        let sc_denied = parse_macos_screencapture_probe(
            false,
            false,
            Some(1),
            "could not create image from display",
        );
        assert_eq!(sc_denied.state, PermissionState::Denied);
    }

    #[tokio::test]
    async fn check_permissions_and_a11y_actions_behave_cleanly() {
        #[cfg(not(target_os = "macos"))]
        use axp_cu_core::PermissionState;
        let backend = MacOsBackend::new();
        let report = backend
            .check_permissions()
            .await
            .expect("check_permissions must never error");
        assert_eq!(report.backend, "macos");
        assert_eq!(report.host_os, std::env::consts::OS);
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(report.screen_capture.state, PermissionState::Unavailable);
            assert_eq!(report.accessibility.state, PermissionState::Unavailable);
            assert_eq!(report.input_injection.state, PermissionState::Unavailable);
            assert!(!report.ready);
        }

        assert!(matches!(
            backend.a11y_invoke("a11y:   ").await,
            Err(CuError::InvalidInput(_))
        ));
        #[cfg(not(target_os = "macos"))]
        {
            assert!(matches!(
                backend.a11y_invoke("a11y:deadbeef").await,
                Err(CuError::Unsupported(msg))
                    if msg == "focus-free macOS AX invoke requires native AXUIElement handle"
            ));
            assert!(matches!(
                backend.a11y_set_value("deadbeef", "ok").await,
                Err(CuError::Unsupported(_))
            ));
            let (tx, _rx) = tokio::sync::mpsc::channel(4);
            assert!(
                backend
                    .subscribe_a11y_events(tx)
                    .expect("subscribe_a11y_events off macOS")
                    .is_none()
            );
        }
        #[cfg(target_os = "macos")]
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
        assert!(matches!(
            backend.a11y_set_value("deadbeef", "bad\0").await,
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn macos_monitor_geometry_scales_logical_to_physical() {
        let geom = monitor_geometry_macos(-1440, 0, 1440, 900, 2.0);
        assert_eq!(geom.width_pt, 1440);
        assert_eq!(geom.height_pt, 900);
        assert_eq!(geom.physical_width, 2880);
        assert_eq!(geom.physical_height, 1800);
        assert_eq!(geom.origin_x, -1440);
        assert_eq!(geom.origin_y, 0);
        assert_eq!(geom.physical_origin_x, -2880);
        assert_eq!(geom.physical_origin_y, 0);
        assert_eq!(geom.scale_factor, 2.0);
        assert_eq!(geom.input_space, InputCoordSpace::LogicalPoints);
    }
}
