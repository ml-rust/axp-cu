use std::collections::HashMap;
#[cfg(any(target_os = "linux", test))]
use std::ffi::OsStr;
use std::fmt;
#[cfg(any(target_os = "linux", test))]
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use axp_cu_core::{
    A11yEvent, A11yEventSubscription, A11yReader, A11ySnapshot, BoxFuture, ClickButton, Clipboard,
    CuError, CuResult, CursorState, DisplayGeometry, ExecResult, InputCoordSpace, InputInjector,
    InputState, MonitorInfo, PermissionCheck, PermissionReport, RawFrame, Rect, ScreenCapture,
    Screenshot, ShellExecutor, TypeMode, WindowInfo, WindowManager, normalize_a11y_node_id,
};

#[cfg(target_os = "linux")]
use crate::a11y::read_a11y_python;
#[cfg(not(target_os = "linux"))]
use crate::a11y::read_a11y_tree;
#[cfg(target_os = "linux")]
use crate::capture::encode_raw_frame_png;
use crate::capture::{DisplayServer, capture_screen, detect_display_server};
#[cfg(target_os = "linux")]
use crate::input::key_to_evdev_code;
use crate::input::{
    MAX_SCROLL_CLICKS, build_click_args, build_hotkey_args_with_modifiers, build_key_down_args,
    build_key_up_args, build_mouse_down_args, build_mouse_move_args, build_mouse_move_rel_args,
    build_mouse_up_args, build_mouse_up_current_args, build_scroll_args,
    build_type_args_with_modifiers, execute_input_commands, get_clipboard, normalize_x11_key,
    set_clipboard, validate_coords,
};
use crate::shell::exec_local_shell;

fn wayland_portal_input_from_env_value(val: Option<&str>) -> bool {
    val.is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn wayland_portal_input_from_env() -> bool {
    let val = std::env::var("AXP_CU_WAYLAND_PORTAL_INPUT").ok();
    wayland_portal_input_from_env_value(val.as_deref())
}

/// Native Linux desktop computer-use backend targeting X11 or Wayland.
#[derive(Clone)]
pub struct LinuxBackend {
    session: DisplayServer,
    input_lock: Arc<tokio::sync::Mutex<()>>,
    input_state: Arc<Mutex<InputState>>,
    a11y_refs: Arc<RwLock<HashMap<String, (String, String)>>>,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "wayland-portal")),
        allow(dead_code)
    )]
    portal_screenshot_failed: Arc<AtomicBool>,
    #[cfg_attr(
        not(all(target_os = "linux", feature = "wayland-portal")),
        allow(dead_code)
    )]
    wayland_portal_input_enabled: bool,
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    portal_input: Arc<tokio::sync::Mutex<Option<crate::portal::PortalInputSession>>>,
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
            input_lock: Arc::new(tokio::sync::Mutex::new(())),
            input_state: Arc::new(Mutex::new(InputState::default())),
            a11y_refs: Arc::new(RwLock::new(HashMap::new())),
            portal_screenshot_failed: Arc::new(AtomicBool::new(false)),
            wayland_portal_input_enabled: wayland_portal_input_from_env(),
            #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
            portal_input: Arc::new(tokio::sync::Mutex::new(None)),
            #[cfg(target_os = "linux")]
            x11: Arc::new(Mutex::new(None)),
        }
    }

    /// Enables or disables XDG Desktop Portal (`RemoteDesktop`) input injection on Wayland.
    #[must_use]
    pub fn with_wayland_portal_input(mut self, enabled: bool) -> Self {
        self.wayland_portal_input_enabled = enabled;
        self
    }

    /// Returns the detected or configured display server session.
    #[must_use]
    pub const fn session(&self) -> DisplayServer {
        self.session
    }

    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    async fn ensure_portal_input(
        slot: &tokio::sync::Mutex<Option<crate::portal::PortalInputSession>>,
    ) -> CuResult<tokio::sync::MutexGuard<'_, Option<crate::portal::PortalInputSession>>> {
        let mut guard = slot.lock().await;
        if guard.is_none() {
            *guard = Some(crate::portal::PortalInputSession::connect().await?);
        }
        Ok(guard)
    }

    fn has_held_modifiers(&self) -> bool {
        self.input_state
            .lock()
            .map(|st| st.has_held_modifiers())
            .unwrap_or(false)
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

    #[cfg(target_os = "linux")]
    async fn run_x11<T, F>(&self, op: F) -> CuResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut crate::x11::X11Client) -> CuResult<T> + Send + 'static,
    {
        let slot = Arc::clone(&self.x11);
        tokio::task::spawn_blocking(move || {
            let mut guard = slot
                .lock()
                .map_err(|_| CuError::Backend("X11 client mutex poisoned".to_string()))?;
            if guard.is_none() {
                *guard = Some(crate::x11::X11Client::connect()?);
            }
            let result = match guard.as_mut() {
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

    async fn mouse_move_inner(&self, x: i32, y: i32, sync: bool) -> CuResult<ExecResult> {
        #[cfg(not(target_os = "linux"))]
        let _ = sync;
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            match self
                .run_x11(move |c| {
                    if sync {
                        c.mouse_move(x, y)
                    } else {
                        c.flush_motion(x, y)?;
                        Ok(ok_exec_result())
                    }
                })
                .await
            {
                Ok(res) => return Ok(res),
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland
            && self.wayland_portal_input_enabled
            && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
            && let Some(portal) = guard.as_ref()
        {
            if portal
                .move_absolute(f64::from(x), f64::from(y))
                .await
                .is_ok()
            {
                return Ok(ok_exec_result());
            }
            *guard = None;
        }
        let cmds = build_mouse_move_args(session, x, y)?;
        execute_input_commands(session, cmds).await
    }

    async fn mouse_down_inner(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            match self.run_x11(move |c| c.mouse_down(x, y, button)).await {
                Ok(res) => {
                    self.record_button_down(button);
                    return Ok(res);
                }
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland
            && self.wayland_portal_input_enabled
            && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
            && let Some(portal) = guard.as_ref()
        {
            let res = async {
                portal.move_absolute(f64::from(x), f64::from(y)).await?;
                portal.button(button, true).await
            }
            .await;
            if res.is_ok() {
                self.record_button_down(button);
                return Ok(ok_exec_result());
            }
            *guard = None;
        }
        let cmds = build_mouse_down_args(session, x, y, button)?;
        let res = execute_input_commands(session, cmds).await?;
        self.record_button_down(button);
        Ok(res)
    }

    async fn mouse_up_inner(&self, x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            match self.run_x11(move |c| c.mouse_up(x, y, button)).await {
                Ok(res) => {
                    self.record_button_up(button);
                    return Ok(res);
                }
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland
            && self.wayland_portal_input_enabled
            && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
            && let Some(portal) = guard.as_ref()
        {
            let res = async {
                portal.move_absolute(f64::from(x), f64::from(y)).await?;
                portal.button(button, false).await
            }
            .await;
            if res.is_ok() {
                self.record_button_up(button);
                return Ok(ok_exec_result());
            }
            *guard = None;
        }
        let cmds = build_mouse_up_args(session, x, y, button)?;
        let res = execute_input_commands(session, cmds).await?;
        self.record_button_up(button);
        Ok(res)
    }

    async fn mouse_up_current_inner(&self, button: ClickButton) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            match self.run_x11(move |c| c.mouse_up_current(button)).await {
                Ok(res) => {
                    self.record_button_up(button);
                    return Ok(res);
                }
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland
            && self.wayland_portal_input_enabled
            && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
            && let Some(portal) = guard.as_ref()
        {
            if portal.button(button, false).await.is_ok() {
                self.record_button_up(button);
                return Ok(ok_exec_result());
            }
            *guard = None;
        }
        let cmds = build_mouse_up_current_args(session, button)?;
        let res = execute_input_commands(session, cmds).await?;
        self.record_button_up(button);
        Ok(res)
    }

    async fn key_down_inner(&self, key: &str) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            let key_for_x11 = key.to_string();
            match self.run_x11(move |c| c.key_down(&key_for_x11)).await {
                Ok(res) => {
                    self.record_key_down(key);
                    return Ok(res);
                }
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland && self.wayland_portal_input_enabled {
            let code = key_to_evdev_code(key)?;
            if let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
                && let Some(portal) = guard.as_ref()
            {
                if portal.key_keycode(i32::from(code), true).await.is_ok() {
                    self.record_key_down(key);
                    return Ok(ok_exec_result());
                }
                *guard = None;
            }
        }
        let cmds = build_key_down_args(session, key)?;
        let res = execute_input_commands(session, cmds).await?;
        self.record_key_down(key);
        Ok(res)
    }

    async fn key_up_inner(&self, key: &str) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            let key_for_x11 = key.to_string();
            match self.run_x11(move |c| c.key_up(&key_for_x11)).await {
                Ok(res) => {
                    self.record_key_up(key);
                    return Ok(res);
                }
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland && self.wayland_portal_input_enabled {
            let code = key_to_evdev_code(key)?;
            if let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
                && let Some(portal) = guard.as_ref()
            {
                if portal.key_keycode(i32::from(code), false).await.is_ok() {
                    self.record_key_up(key);
                    return Ok(ok_exec_result());
                }
                *guard = None;
            }
        }
        let cmds = build_key_up_args(session, key)?;
        let res = execute_input_commands(session, cmds).await?;
        self.record_key_up(key);
        Ok(res)
    }

    async fn type_text_inner(&self, text: &str, press_enter: bool) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            let text_for_x11 = text.to_string();
            match self
                .run_x11(move |c| c.type_text(&text_for_x11, press_enter))
                .await
            {
                Ok(res) => return Ok(res),
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        let clear_modifiers = !self.has_held_modifiers();
        let cmds = build_type_args_with_modifiers(session, text, press_enter, clear_modifiers)?;
        execute_input_commands(session, cmds).await
    }

    async fn hotkey_inner(&self, keys: &[String]) -> CuResult<ExecResult> {
        let session = self.session;
        #[cfg(target_os = "linux")]
        if session == DisplayServer::X11 {
            let keys_for_x11 = keys.to_vec();
            match self.run_x11(move |c| c.hotkey(&keys_for_x11)).await {
                Ok(res) => return Ok(res),
                Err(err @ CuError::InvalidInput(_)) => return Err(err),
                Err(_) => {}
            }
        }
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        if session == DisplayServer::Wayland && self.wayland_portal_input_enabled {
            let mut codes = Vec::with_capacity(keys.len());
            for key in keys {
                codes.push(key_to_evdev_code(key)?);
            }
            if let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
                && let Some(portal) = guard.as_ref()
            {
                let res = async {
                    for &code in &codes {
                        portal.key_keycode(i32::from(code), true).await?;
                    }
                    for &code in codes.iter().rev() {
                        portal.key_keycode(i32::from(code), false).await?;
                    }
                    Ok::<(), CuError>(())
                }
                .await;
                if res.is_ok() {
                    return Ok(ok_exec_result());
                }
                *guard = None;
            }
        }
        let clear_modifiers = !self.has_held_modifiers();
        let cmds = build_hotkey_args_with_modifiers(session, keys, clear_modifiers)?;
        execute_input_commands(session, cmds).await
    }
}

#[cfg(any(target_os = "linux", test))]
fn find_in_path_with(bin: &str, path_var: Option<&OsStr>) -> bool {
    let Some(path_var) = path_var else {
        return false;
    };
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(bin);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&candidate)
                .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
            {
                return true;
            }
        }
        #[cfg(not(unix))]
        if candidate.is_file() {
            return true;
        }
    }
    false
}

#[cfg(any(target_os = "linux", test))]
fn ydotool_socket_candidates(
    ydotool_socket: Option<&str>,
    xdg_runtime_dir: Option<&str>,
) -> Vec<PathBuf> {
    let mut paths = Vec::with_capacity(3);
    if let Some(sock) = ydotool_socket.map(str::trim).filter(|s| !s.is_empty()) {
        paths.push(PathBuf::from(sock));
    }
    if let Some(runtime_dir) = xdg_runtime_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(runtime_dir).join(".ydotool_socket");
        if !paths.contains(&candidate) {
            paths.push(candidate);
        }
    }
    let fallback = PathBuf::from("/tmp/.ydotool_socket");
    if !paths.contains(&fallback) {
        paths.push(fallback);
    }
    paths
}

#[cfg(target_os = "linux")]
fn env_non_empty(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| !v.trim().is_empty())
}

#[cfg(target_os = "linux")]
fn find_in_path(bin: &str) -> bool {
    find_in_path_with(bin, std::env::var_os("PATH").as_deref())
}

#[cfg(target_os = "linux")]
async fn ydotool_version_hint() -> Option<&'static str> {
    let fut = tokio::process::Command::new("ydotool")
        .arg("--version")
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(std::time::Duration::from_secs(2), fut)
        .await
        .ok()?
        .ok()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if combined.contains("0.1.") {
        Some("ydotool 0.1.x detected (incompatible with >=1.0 flags); upgrade to ydotool >= 1.0")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn probe_ydotoold_socket(
    candidates: &[PathBuf],
    version_hint: Option<&'static str>,
) -> PermissionCheck {
    use std::os::unix::fs::PermissionsExt;
    let mut denied_path: Option<&PathBuf> = None;
    for path in candidates {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => {
                let mut detail = format!(
                    "ydotool installed and ydotoold socket reachable at {}",
                    path.display()
                );
                if path == std::path::Path::new("/tmp/.ydotool_socket")
                    && let Ok(meta) = std::fs::metadata(path)
                    && (meta.permissions().mode() & 0o002) != 0
                {
                    detail.push_str(
                        "; WARNING: /tmp/.ydotool_socket is world-writable (prefer $XDG_RUNTIME_DIR/.ydotool_socket)",
                    );
                }
                if let Some(hint) = version_hint {
                    detail.push_str("; ");
                    detail.push_str(hint);
                }
                return PermissionCheck::granted(detail);
            }
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                if denied_path.is_none() {
                    denied_path = Some(path);
                }
            }
            Err(_) => {}
        }
    }
    if let Some(path) = denied_path {
        let mut detail = format!("ydotoold socket permission denied at {}", path.display());
        if let Some(hint) = version_hint {
            detail.push_str("; ");
            detail.push_str(hint);
        }
        return PermissionCheck::denied(
            detail,
            "grant read/write access to the ydotoold socket or run ydotoold under your user",
        );
    }
    let mut detail = "ydotool installed but ydotoold socket is not reachable".to_string();
    if let Some(hint) = version_hint {
        detail.push_str("; ");
        detail.push_str(hint);
    }
    PermissionCheck::unavailable(
        detail,
        "start the ydotoold daemon (e.g. `systemctl --user start ydotool` or `ydotoold`)",
    )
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
    session: DisplayServer,
    input_state: Arc<Mutex<InputState>>,
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    wayland_portal_input_enabled: bool,
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    portal_input: Arc<tokio::sync::Mutex<Option<crate::portal::PortalInputSession>>>,
    #[cfg(target_os = "linux")]
    x11: Arc<Mutex<Option<crate::x11::X11Client>>>,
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
        let session = self.session;
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        let portal_enabled = self.wayland_portal_input_enabled;
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        let portal_input = Arc::clone(&self.portal_input);
        #[cfg(target_os = "linux")]
        let x11 = Arc::clone(&self.x11);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                #[cfg(target_os = "linux")]
                if session == DisplayServer::X11 {
                    let released = tokio::task::spawn_blocking(move || {
                        if let Ok(mut guard) = x11.lock()
                            && let Some(client) = guard.as_mut()
                        {
                            return client.mouse_up_current(button).is_ok();
                        }
                        false
                    })
                    .await
                    .unwrap_or(false);
                    if released {
                        return;
                    }
                }
                #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
                if session == DisplayServer::Wayland && portal_enabled {
                    let mut guard = portal_input.lock().await;
                    if let Some(portal) = guard.as_ref() {
                        if portal.button(button, false).await.is_ok() {
                            return;
                        }
                        *guard = None;
                    }
                }
                if let Ok(cmds) = build_mouse_up_current_args(session, button) {
                    let _ = execute_input_commands(session, cmds).await;
                }
            });
        }
    }
}

struct KeyCancelGuard {
    completed: bool,
    key: String,
    session: DisplayServer,
    input_state: Arc<Mutex<InputState>>,
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    wayland_portal_input_enabled: bool,
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    portal_input: Arc<tokio::sync::Mutex<Option<crate::portal::PortalInputSession>>>,
    #[cfg(target_os = "linux")]
    x11: Arc<Mutex<Option<crate::x11::X11Client>>>,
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
        let session = self.session;
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        let portal_enabled = self.wayland_portal_input_enabled;
        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        let portal_input = Arc::clone(&self.portal_input);
        #[cfg(target_os = "linux")]
        let x11 = Arc::clone(&self.x11);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                #[cfg(target_os = "linux")]
                if session == DisplayServer::X11 {
                    let key_x11 = key.clone();
                    let released = tokio::task::spawn_blocking(move || {
                        if let Ok(mut guard) = x11.lock()
                            && let Some(client) = guard.as_mut()
                        {
                            return client.key_up(&key_x11).is_ok();
                        }
                        false
                    })
                    .await
                    .unwrap_or(false);
                    if released {
                        return;
                    }
                }
                #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
                if session == DisplayServer::Wayland
                    && portal_enabled
                    && let Ok(code) = key_to_evdev_code(&key)
                {
                    let mut guard = portal_input.lock().await;
                    if let Some(portal) = guard.as_ref() {
                        if portal.key_keycode(i32::from(code), false).await.is_ok() {
                            return;
                        }
                        *guard = None;
                    }
                }
                if let Ok(cmds) = build_key_up_args(session, &key) {
                    let _ = execute_input_commands(session, cmds).await;
                }
            });
        }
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

fn validate_key(session: DisplayServer, key: &str) -> CuResult<()> {
    match session {
        DisplayServer::X11 => {
            let _ = normalize_x11_key(key)?;
        }
        DisplayServer::Wayland => {
            #[cfg(target_os = "linux")]
            let _ = key_to_evdev_code(key)?;
            #[cfg(not(target_os = "linux"))]
            let _ = normalize_x11_key(key)?;
        }
    }
    Ok(())
}

fn validate_hotkey(session: DisplayServer, keys: &[String]) -> CuResult<()> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }
    for key in keys {
        validate_key(session, key)?;
    }
    Ok(())
}

impl ScreenCapture for LinuxBackend {
    fn subscribe_physical_input(
        &self,
        tx: tokio::sync::mpsc::Sender<axp_cu_core::PhysicalInputEvent>,
    ) -> CuResult<Option<axp_cu_core::PhysicalInputSubscription>> {
        if self.session != DisplayServer::X11 {
            return Ok(None);
        }
        crate::xi2::subscribe_xi2_physical_input(tx)
    }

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
            #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
            if session == DisplayServer::Wayland
                && !self.portal_screenshot_failed.load(Ordering::Relaxed)
            {
                match crate::portal::portal_capture_screenshot().await {
                    Ok(shot) => return Ok(shot),
                    Err(_) => {
                        self.portal_screenshot_failed.store(true, Ordering::Relaxed);
                    }
                }
            }
            capture_screen(session).await
        })
    }

    fn list_monitors(&self) -> BoxFuture<'_, CuResult<Vec<MonitorInfo>>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                return self.run_x11(|c| c.list_monitors_x11()).await;
            }

            let wayland_monitors = crate::capture::list_monitors_wayland().await;
            if !wayland_monitors.is_empty() {
                return Ok(wayland_monitors);
            }

            let shot = self.capture_screen().await?;
            let width = shot.width.unwrap_or(1920);
            let height = shot.height.unwrap_or(1080);
            Ok(vec![MonitorInfo {
                id: "monitor-0".to_string(),
                name: "Primary".to_string(),
                is_primary: true,
                geometry: DisplayGeometry {
                    origin_x: 0,
                    origin_y: 0,
                    width_pt: width,
                    height_pt: height,
                    scale_factor: 1.0,
                    physical_origin_x: 0,
                    physical_origin_y: 0,
                    physical_width: width,
                    physical_height: height,
                    input_space: InputCoordSpace::PhysicalPixels,
                },
            }])
        })
    }

    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                let id = monitor_id.to_string();
                return self
                    .run_x11(move |c| c.capture_monitor_raw_x11(&id))
                    .await
                    .map(Some);
            }
            let _ = monitor_id;
            Ok(None)
        })
    }

    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                let raw = self.capture_monitor_raw(monitor_id).await?.ok_or_else(|| {
                    CuError::Backend("X11 raw monitor capture failed".to_string())
                })?;
                return tokio::task::spawn_blocking(move || encode_raw_frame_png(&raw))
                    .await
                    .map_err(|e| CuError::Backend(format!("PNG encode task failed: {e}")))?;
            }

            let monitors = self.list_monitors().await?;
            let monitor = monitors
                .into_iter()
                .find(|m| {
                    if monitor_id == "primary" {
                        m.is_primary
                    } else {
                        m.id == monitor_id
                    }
                })
                .ok_or_else(|| {
                    CuError::InvalidInput(format!("unknown monitor id: {monitor_id}"))
                })?;

            match crate::capture::capture_monitor_wayland(&monitor.name).await {
                Ok(shot) => Ok(shot),
                Err(_) if monitor_id == "primary" || monitor.is_primary => {
                    self.capture_screen().await
                }
                Err(err) => Err(err),
            }
        })
    }

    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                let id = window_id.to_string();
                return self
                    .run_x11(move |c| c.capture_window_raw_x11(&id))
                    .await
                    .map(Some);
            }
            let _ = window_id;
            Ok(None)
        })
    }

    /// Captures a screenshot of the window identified by `window_id`.
    ///
    /// On Wayland, captures via `grim -g` using compositor-reported window bounds;
    /// XWayland windows may report coordinates offset by display scaling or compositor
    /// decoration geometry.
    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                let raw = self
                    .capture_window_raw(window_id)
                    .await?
                    .ok_or_else(|| CuError::Backend("X11 raw window capture failed".to_string()))?;
                return tokio::task::spawn_blocking(move || encode_raw_frame_png(&raw))
                    .await
                    .map_err(|e| CuError::Backend(format!("PNG encode task failed: {e}")))?;
            }

            let windows = self.list_windows().await?;
            let target = windows
                .into_iter()
                .find(|w| {
                    w.window_id
                        .as_deref()
                        .is_some_and(|wid| axp_cu_core::window_id_matches(wid, window_id))
                })
                .ok_or_else(|| CuError::InvalidInput(format!("unknown window_id: {window_id}")))?;
            let bounds = target.bounds.ok_or_else(|| {
                CuError::Backend(format!("window {window_id} has no reported bounds"))
            })?;
            let (x, y, w, h) = clamp_non_negative_rect(bounds)?;
            let geometry = format!("{x},{y} {w}x{h}");
            let output = tokio::time::timeout(
                crate::capture::CAPTURE_TIMEOUT,
                tokio::process::Command::new("grim")
                    .args(["-g", &geometry, "-t", "png", "-"])
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .map_err(|_| CuError::Backend(format!("grim timed out for window {window_id}")))?
            .map_err(|e| CuError::Unsupported(format!("grim unavailable: {e}")))?;
            if !output.status.success() {
                return Err(CuError::Backend(format!(
                    "grim failed for window {window_id}: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            let (width, height) =
                axp_cu_core::parse_image_dimensions(&output.stdout).unwrap_or((w, h));
            Ok(Screenshot {
                bytes: output.stdout,
                mime_type: "image/png".to_string(),
                width: Some(width),
                height: Some(height),
            })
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

    fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
        Box::pin(async move {
            #[cfg(not(target_os = "linux"))]
            {
                let check = PermissionCheck::unavailable(
                    "Linux desktop backend requires Linux",
                    "run on a Linux X11 or Wayland desktop session",
                );
                Ok(PermissionReport {
                    host_os: std::env::consts::OS.to_string(),
                    backend: "linux".to_string(),
                    screen_capture: check.clone(),
                    accessibility: check.clone(),
                    input_injection: check,
                    ready: false,
                })
            }

            #[cfg(target_os = "linux")]
            {
                let (screen_capture, input_injection) = match self.session {
                    DisplayServer::X11 => {
                        if !env_non_empty("DISPLAY") {
                            let msg = "DISPLAY environment variable is not set";
                            (
                                PermissionCheck::unavailable(
                                    msg,
                                    "start an X11 display server or Xvfb and set DISPLAY",
                                ),
                                PermissionCheck::unavailable(
                                    msg,
                                    "start an X11 display server or Xvfb and set DISPLAY",
                                ),
                            )
                        } else {
                            let has_capture_cli = find_in_path("scrot") || find_in_path("import");
                            let has_xdotool = find_in_path("xdotool");
                            match self.run_x11(|_| Ok(())).await {
                                Ok(()) => (
                                    PermissionCheck::granted(
                                        "X11 display reachable (native GetImage)",
                                    ),
                                    PermissionCheck::granted("X11 XTest extension available"),
                                ),
                                Err(CuError::Backend(msg)) => {
                                    let sc = if has_capture_cli {
                                        PermissionCheck::granted(
                                            "X11 display reachable and scrot/import installed",
                                        )
                                    } else {
                                        PermissionCheck::unavailable(
                                            "X11 connected without XTest and neither scrot nor import is installed",
                                            "install scrot or imagemagick (import)",
                                        )
                                    };
                                    let inp = PermissionCheck::unavailable(
                                        format!("X11 XTest extension unavailable: {msg}"),
                                        "enable the XTest extension on the X11 server",
                                    );
                                    (sc, inp)
                                }
                                Err(err) => {
                                    let cli_note = if has_capture_cli {
                                        "scrot/import present in PATH"
                                    } else {
                                        "scrot/import not found in PATH"
                                    };
                                    let xdo_note = if has_xdotool {
                                        "xdotool present in PATH"
                                    } else {
                                        "xdotool not found in PATH"
                                    };
                                    (
                                        PermissionCheck::unavailable(
                                            format!(
                                                "cannot connect to X11 display ({err}); {cli_note}"
                                            ),
                                            "verify DISPLAY points to a running X11 server or Xvfb (with scrot/import)",
                                        ),
                                        PermissionCheck::unavailable(
                                            format!(
                                                "cannot connect to X11 display ({err}); {xdo_note}"
                                            ),
                                            "verify DISPLAY points to a running X11 server with XTest and xdotool",
                                        ),
                                    )
                                }
                            }
                        }
                    }
                    DisplayServer::Wayland => {
                        #[cfg_attr(not(feature = "wayland-portal"), allow(unused_mut))]
                        let mut sc = if !env_non_empty("WAYLAND_DISPLAY") {
                            PermissionCheck::unavailable(
                                "WAYLAND_DISPLAY environment variable is not set",
                                "start a Wayland compositor and set WAYLAND_DISPLAY",
                            )
                        } else if find_in_path("grim") {
                            PermissionCheck::granted("Wayland display active and grim is installed")
                        } else {
                            PermissionCheck::unavailable(
                                "Wayland display active but grim is not installed",
                                "install grim for Wayland screen capture",
                            )
                        };
                        #[cfg(feature = "wayland-portal")]
                        {
                            let portal_note = if crate::portal::portal_desktop_available().await {
                                "xdg-desktop-portal (org.freedesktop.portal.Desktop) available"
                            } else {
                                "xdg-desktop-portal (org.freedesktop.portal.Desktop) unavailable"
                            };
                            sc.detail.push_str("; ");
                            sc.detail.push_str(portal_note);
                        }

                        let inp = if !find_in_path("ydotool") {
                            PermissionCheck::unavailable(
                                "ydotool is not installed in PATH",
                                "install ydotool and start ydotoold",
                            )
                        } else {
                            let ydotool_sock = std::env::var("YDOTOOL_SOCKET").ok();
                            let xdg_runtime = std::env::var("XDG_RUNTIME_DIR").ok();
                            let candidates = ydotool_socket_candidates(
                                ydotool_sock.as_deref(),
                                xdg_runtime.as_deref(),
                            );
                            let version_hint = ydotool_version_hint().await;
                            tokio::task::spawn_blocking(move || {
                                probe_ydotoold_socket(&candidates, version_hint)
                            })
                            .await
                            .unwrap_or_else(|err| {
                                PermissionCheck::unavailable(
                                    format!("ydotoold socket probe task failed: {err}"),
                                    "check ydotoold status and retry",
                                )
                            })
                        };

                        (sc, inp)
                    }
                };

                let accessibility = match crate::a11y_dbus::check_atspi_reachable().await {
                    Ok(detail) => PermissionCheck::granted(detail),
                    Err(err) => {
                        let py_note = if find_in_path("python3") {
                            "python3 fallback is installed in PATH"
                        } else {
                            "python3 fallback not found in PATH"
                        };
                        PermissionCheck::unavailable(
                            format!("{err}; {py_note}"),
                            "enable AT-SPI2 D-Bus (org.a11y.Bus / AT_SPI_BUS_ADDRESS) or install python3-pyatspi/gi",
                        )
                    }
                };

                let ready = screen_capture.state == axp_cu_core::PermissionState::Granted
                    && input_injection.state == axp_cu_core::PermissionState::Granted;

                Ok(PermissionReport {
                    host_os: std::env::consts::OS.to_string(),
                    backend: "linux".to_string(),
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
            #[cfg(target_os = "linux")]
            if self.session == DisplayServer::X11 {
                return Ok(self.run_x11(|c| c.is_escape_pressed()).await.ok());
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
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                match self.run_x11(move |c| c.click(x, y, button, double)).await {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
            if session == DisplayServer::Wayland
                && self.wayland_portal_input_enabled
                && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
                && let Some(portal) = guard.as_ref()
            {
                let res = async {
                    portal.click(f64::from(x), f64::from(y), button).await?;
                    if double {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        portal.button(button, true).await?;
                        portal.button(button, false).await?;
                    }
                    Ok::<(), CuError>(())
                }
                .await;
                if res.is_ok() {
                    return Ok(ok_exec_result());
                }
                *guard = None;
            }
            let cmds = build_click_args(session, x, y, button, double)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        let text = text.to_string();
        Box::pin(async move {
            validate_type_text(&text)?;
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
        let session = self.session;
        let text = text.to_string();
        Box::pin(async move {
            validate_type_text(&text)?;
            let use_clipboard = match mode {
                TypeMode::Keys => false,
                TypeMode::Clipboard => true,
                TypeMode::Auto => !is_keys_ascii(&text),
            };
            let _guard = self.input_lock.lock().await;
            if !use_clipboard {
                return self.type_text_inner(&text, press_enter).await;
            }
            let prev = if restore_clipboard {
                get_clipboard(session).await
            } else {
                None
            };
            set_clipboard(session, text.as_bytes()).await?;
            let paste_res = self
                .hotkey_inner(&["ctrl".to_string(), "v".to_string()])
                .await;
            let final_res = if paste_res.is_ok() && press_enter {
                self.hotkey_inner(&["Return".to_string()]).await
            } else {
                paste_res
            };
            if let Some(prev_bytes) = prev {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let _ = set_clipboard(session, &prev_bytes).await;
            }
            final_res
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let keys = keys.to_vec();
        Box::pin(async move {
            validate_hotkey(session, &keys)?;
            let _guard = self.input_lock.lock().await;
            self.hotkey_inner(&keys).await
        })
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        Box::pin(async move {
            validate_scroll(x, y, clicks)?;
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                match self.run_x11(move |c| c.scroll(x, y, clicks)).await {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
            if session == DisplayServer::Wayland
                && self.wayland_portal_input_enabled
                && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
                && let Some(portal) = guard.as_ref()
            {
                let res = async {
                    portal.move_absolute(f64::from(x), f64::from(y)).await?;
                    if clicks != 0 {
                        portal.scroll(0, clicks.saturating_neg()).await?;
                    }
                    Ok::<(), CuError>(())
                }
                .await;
                if res.is_ok() {
                    return Ok(ok_exec_result());
                }
                *guard = None;
            }
            let cmds = build_scroll_args(session, x, y, clicks)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn mouse_move(&self, x: i32, y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_move_inner(x, y, true).await
        })
    }

    fn mouse_move_rel(&self, dx: i32, dy: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        Box::pin(async move {
            validate_coords(dx, dy)?;
            let _guard = self.input_lock.lock().await;
            #[cfg(target_os = "linux")]
            if session == DisplayServer::X11 {
                match self.run_x11(move |c| c.mouse_move_rel(dx, dy)).await {
                    Ok(res) => return Ok(res),
                    Err(err @ CuError::InvalidInput(_)) => return Err(err),
                    Err(_) => {}
                }
            }
            #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
            if session == DisplayServer::Wayland
                && self.wayland_portal_input_enabled
                && let Ok(mut guard) = Self::ensure_portal_input(&self.portal_input).await
                && let Some(portal) = guard.as_ref()
            {
                if portal
                    .move_relative(f64::from(dx), f64::from(dy))
                    .await
                    .is_ok()
                {
                    return Ok(ok_exec_result());
                }
                *guard = None;
            }
            let cmds = build_mouse_move_rel_args(session, dx, dy)?;
            execute_input_commands(session, cmds).await
        })
    }

    fn mouse_down(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_down_inner(x, y, button).await
        })
    }

    fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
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
        let session = self.session;
        Box::pin(async move {
            validate_coords(from_x, from_y)?;
            validate_coords(to_x, to_y)?;
            let _guard = self.input_lock.lock().await;
            self.mouse_down_inner(from_x, from_y, button).await?;
            let mut cancel_guard = DragCancelGuard {
                completed: false,
                button,
                session,
                input_state: Arc::clone(&self.input_state),
                #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
                wayland_portal_input_enabled: self.wayland_portal_input_enabled,
                #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
                portal_input: Arc::clone(&self.portal_input),
                #[cfg(target_os = "linux")]
                x11: Arc::clone(&self.x11),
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
                self.mouse_move_inner(ix, iy, false).await?;
            }

            let res = self.mouse_up_inner(to_x, to_y, button).await?;
            cancel_guard.completed = true;
            Ok(res)
        })
    }

    fn key_press(&self, key: &str, hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let key = key.to_string();
        Box::pin(async move {
            validate_key(session, &key)?;
            let _guard = self.input_lock.lock().await;
            if hold_ms == 0 {
                return self.hotkey_inner(&[key]).await;
            }
            self.key_down_inner(&key).await?;
            let mut cancel_guard = KeyCancelGuard {
                completed: false,
                key: key.clone(),
                session,
                input_state: Arc::clone(&self.input_state),
                #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
                wayland_portal_input_enabled: self.wayland_portal_input_enabled,
                #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
                portal_input: Arc::clone(&self.portal_input),
                #[cfg(target_os = "linux")]
                x11: Arc::clone(&self.x11),
            };
            tokio::time::sleep(Duration::from_millis(u64::from(hold_ms))).await;
            let res = self.key_up_inner(&key).await?;
            cancel_guard.completed = true;
            Ok(res)
        })
    }

    fn key_down(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let key = key.to_string();
        Box::pin(async move {
            validate_key(session, &key)?;
            let _guard = self.input_lock.lock().await;
            self.key_down_inner(&key).await
        })
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let session = self.session;
        let key = key.to_string();
        Box::pin(async move {
            validate_key(session, &key)?;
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
                        "Linux input state mutex poisoned".to_string(),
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

impl A11yReader for LinuxBackend {
    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::A11yNode>>> {
        Box::pin(async move { Ok(self.read_a11y().await?.focused_node().cloned()) })
    }

    fn subscribe_a11y_events(
        &self,
        tx: tokio::sync::mpsc::Sender<A11yEvent>,
    ) -> CuResult<Option<A11yEventSubscription>> {
        #[cfg(target_os = "linux")]
        {
            crate::a11y_events::subscribe_a11y_events_linux(tx)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = tx;
            Ok(None)
        }
    }

    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        Box::pin(async move {
            #[cfg(target_os = "linux")]
            {
                if let Ok((snapshot, refs)) =
                    crate::a11y_dbus::read_a11y_dbus_with_node_refs().await
                    && !snapshot.nodes.is_empty()
                {
                    if let Ok(mut guard) = self.a11y_refs.write() {
                        *guard = refs;
                    }
                    return Ok(snapshot);
                }
                if let Ok(mut guard) = self.a11y_refs.write() {
                    guard.clear();
                }
                read_a11y_python().await
            }

            #[cfg(not(target_os = "linux"))]
            {
                if let Ok(mut guard) = self.a11y_refs.write() {
                    guard.clear();
                }
                read_a11y_tree().await
            }
        })
    }

    fn read_a11y_for_window<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<A11ySnapshot>> {
        Box::pin(async move {
            let windows = self.list_windows().await?;
            let target = windows
                .into_iter()
                .find(|w| {
                    w.window_id
                        .as_deref()
                        .is_some_and(|wid| axp_cu_core::window_id_matches(wid, window_id))
                })
                .ok_or_else(|| CuError::InvalidInput(format!("unknown window_id: {window_id}")))?;

            #[cfg(target_os = "linux")]
            {
                match crate::a11y_dbus::read_a11y_dbus_for_window_with_node_refs(&target).await {
                    Ok((snapshot, refs)) => {
                        if let Ok(mut guard) = self.a11y_refs.write() {
                            *guard = refs;
                        }
                        Ok(snapshot)
                    }
                    Err(err) => {
                        if let Ok(mut guard) = self.a11y_refs.write() {
                            guard.clear();
                        }
                        Err(err)
                    }
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                let _ = target;
                if let Ok(mut guard) = self.a11y_refs.write() {
                    guard.clear();
                }
                Err(CuError::Unsupported(
                    "read_a11y_for_window is only available on Linux".to_string(),
                ))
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
            #[cfg(not(target_os = "linux"))]
            {
                let _ = &self.a11y_refs;
                Err(CuError::Unsupported(
                    "focus-free AT-SPI2 D-Bus invoke is only available on Linux".to_string(),
                ))
            }
            #[cfg(target_os = "linux")]
            {
                let target = {
                    let guard = self.a11y_refs.read().map_err(|_| {
                        CuError::Backend("Linux a11y ref cache poisoned".to_string())
                    })?;
                    guard.get(&normalized).cloned()
                };
                let (bus_name, object_path) = target.ok_or_else(|| {
                    CuError::InvalidInput(format!(
                        "unknown a11y node_id {normalized:?}; call read_a11y first"
                    ))
                })?;
                crate::a11y_dbus::invoke_atspi_action(&bus_name, &object_path).await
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
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (&self.a11y_refs, &text);
                Err(CuError::Unsupported(
                    "focus-free AT-SPI2 D-Bus set_value is only available on Linux".to_string(),
                ))
            }
            #[cfg(target_os = "linux")]
            {
                let target = {
                    let guard = self.a11y_refs.read().map_err(|_| {
                        CuError::Backend("Linux a11y ref cache poisoned".to_string())
                    })?;
                    guard.get(&normalized).cloned()
                };
                let (bus_name, object_path) = target.ok_or_else(|| {
                    CuError::InvalidInput(format!(
                        "unknown a11y node_id {normalized:?}; call read_a11y first"
                    ))
                })?;
                crate::a11y_dbus::set_atspi_text_contents(&bus_name, &object_path, &text).await
            }
        })
    }
}

impl ShellExecutor for LinuxBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move { exec_local_shell(&command).await })
    }
}

impl Clipboard for LinuxBackend {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
        Box::pin(async move {
            #[cfg(not(target_os = "linux"))]
            {
                Err(CuError::Backend("axp-cu-linux requires Linux".to_string()))
            }
            #[cfg(target_os = "linux")]
            {
                match get_clipboard(self.session).await {
                    Some(bytes) if !bytes.is_empty() => {
                        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
                    }
                    _ => Ok(None),
                }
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
            #[cfg(not(target_os = "linux"))]
            {
                Err(CuError::Backend("axp-cu-linux requires Linux".to_string()))
            }
            #[cfg(target_os = "linux")]
            {
                set_clipboard(self.session, text.as_bytes()).await
            }
        })
    }
}

/// Parses `wmctrl -lGp` output into [`WindowInfo`] entries.
#[must_use]
pub fn parse_wmctrl_list(output: &str) -> Vec<WindowInfo> {
    let mut windows = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(wid) = parts.next() else { continue };
        let Some(desktop) = parts.next() else {
            continue;
        };
        let Some(pid_str) = parts.next() else {
            continue;
        };
        let Some(x_str) = parts.next() else { continue };
        let Some(y_str) = parts.next() else { continue };
        let Some(w_str) = parts.next() else { continue };
        let Some(h_str) = parts.next() else { continue };
        let Some(_host) = parts.next() else { continue };
        let title = parts.collect::<Vec<_>>().join(" ");

        let x = x_str.parse::<i32>().unwrap_or(0);
        let y = y_str.parse::<i32>().unwrap_or(0);
        let w = w_str.parse::<i32>().unwrap_or(0);
        let h = h_str.parse::<i32>().unwrap_or(0);

        if desktop == "-1" && (w <= 0 || h <= 0) {
            continue;
        }

        let bounds = if w > 0 && h > 0 {
            Some(Rect {
                x,
                y,
                width: w as u32,
                height: h as u32,
            })
        } else {
            None
        };

        windows.push(WindowInfo {
            title,
            bounds,
            focused: false,
            coord_space: InputCoordSpace::PhysicalPixels,
            window_id: Some(wid.to_string()),
            app_name: None,
            pid: pid_str.parse::<u32>().ok().filter(|&p| p > 0),
            process_start_time_ms: None,
        });
    }
    windows
}

/// Validates a Hyprland window address (`0x` followed by 1+ ASCII hex digits).
#[must_use]
pub fn is_valid_hyprland_address(id: &str) -> bool {
    id.strip_prefix("0x")
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Validates a Sway container ID (non-empty ASCII digits).
#[must_use]
pub fn is_valid_sway_con_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

/// Parses `hyprctl clients -j` output into [`WindowInfo`] entries.
pub fn parse_hyprland_clients_json(raw: &str) -> CuResult<Vec<WindowInfo>> {
    let arr: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| CuError::Protocol(format!("invalid hyprctl clients JSON: {e}")))?;
    let mut windows = Vec::new();
    for item in arr {
        let Some(addr) = item
            .get("address")
            .and_then(serde_json::Value::as_str)
            .filter(|s| is_valid_hyprland_address(s))
        else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let app_name = item
            .get("class")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pid = item
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let at = item.get("at").and_then(serde_json::Value::as_array);
        let size = item.get("size").and_then(serde_json::Value::as_array);
        let bounds = match (at, size) {
            (Some(a), Some(s)) if a.len() >= 2 && s.len() >= 2 => {
                let x = a[0]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .unwrap_or(0);
                let y = a[1]
                    .as_i64()
                    .and_then(|v| i32::try_from(v).ok())
                    .unwrap_or(0);
                let w = s[0]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                let h = s[1]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
                (w > 0 && h > 0).then_some(Rect {
                    x,
                    y,
                    width: w,
                    height: h,
                })
            }
            _ => None,
        };
        let focused = item
            .get("focusHistoryID")
            .and_then(serde_json::Value::as_i64)
            .is_some_and(|v| v == 0);
        windows.push(WindowInfo {
            window_id: Some(addr.to_string()),
            title: title.unwrap_or_default(),
            app_name,
            pid,
            process_start_time_ms: None,
            bounds,
            coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
            focused,
        });
    }
    Ok(windows)
}

fn collect_sway_nodes(node: &serde_json::Value, out: &mut Vec<WindowInfo>) {
    let is_con = matches!(
        node.get("type").and_then(serde_json::Value::as_str),
        Some("con" | "floating_con")
    );
    let has_app_or_pid = node
        .get("pid")
        .and_then(serde_json::Value::as_u64)
        .is_some()
        || node
            .get("app_id")
            .and_then(serde_json::Value::as_str)
            .is_some();
    if is_con
        && has_app_or_pid
        && let Some(id) = node.get("id").and_then(serde_json::Value::as_u64)
    {
        let title = node
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let app_name = node
            .get("app_id")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let pid = node
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let bounds = node.get("rect").and_then(|r| {
            let x = r.get("x")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
            let y = r.get("y")?.as_i64().and_then(|v| i32::try_from(v).ok())?;
            let w = r
                .get("width")?
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())?;
            let h = r
                .get("height")?
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())?;
            (w > 0 && h > 0).then_some(Rect {
                x,
                y,
                width: w,
                height: h,
            })
        });
        let focused = node
            .get("focused")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        out.push(WindowInfo {
            window_id: Some(id.to_string()),
            title: title.unwrap_or_default(),
            app_name,
            pid,
            process_start_time_ms: None,
            bounds,
            coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
            focused,
        });
    }

    for key in ["nodes", "floating_nodes"] {
        if let Some(children) = node.get(key).and_then(serde_json::Value::as_array) {
            for child in children {
                collect_sway_nodes(child, out);
            }
        }
    }
}

/// Parses `swaymsg -t get_tree` output into [`WindowInfo`] entries.
pub fn parse_sway_tree_json(raw: &str) -> CuResult<Vec<WindowInfo>> {
    let root: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| CuError::Protocol(format!("invalid sway tree JSON: {e}")))?;
    let mut windows = Vec::new();
    collect_sway_nodes(&root, &mut windows);
    Ok(windows)
}

fn clamp_non_negative_rect(bounds: Rect) -> CuResult<(i32, i32, u32, u32)> {
    let x0 = bounds.x.max(0);
    let y0 = bounds.y.max(0);
    let x1 = bounds
        .x
        .saturating_add(i32::try_from(bounds.width).unwrap_or(i32::MAX));
    let y1 = bounds
        .y
        .saturating_add(i32::try_from(bounds.height).unwrap_or(i32::MAX));
    if x1 <= x0 || y1 <= y0 {
        return Err(CuError::Backend(
            "window is off-screen or empty".to_string(),
        ));
    }
    Ok((x0, y0, (x1 - x0) as u32, (y1 - y0) as u32))
}

/// Extracts the 1-based field 22 (`starttime`, in clock ticks since boot) from
/// `/proc/<pid>/stat` content, handling process names containing spaces or nested `)`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_stat_start_ticks(stat: &str) -> Option<u64> {
    let close_paren = stat.rfind(')')?;
    let after = stat.get(close_paren + 1..)?;
    after.split_whitespace().nth(19)?.parse::<u64>().ok()
}

#[cfg(target_os = "linux")]
pub(crate) fn process_start_time_ms(pid: u32) -> Option<u64> {
    static BOOT_TIME_SECS: std::sync::LazyLock<Option<u64>> = std::sync::LazyLock::new(|| {
        let content = std::fs::read_to_string("/proc/stat").ok()?;
        content.lines().find_map(|line| {
            line.strip_prefix("btime ")
                .and_then(|s| s.trim().parse::<u64>().ok())
        })
    });
    static CLK_TCK: std::sync::LazyLock<u64> =
        std::sync::LazyLock::new(rustix::param::clock_ticks_per_second);

    let clk_tck = *CLK_TCK;
    if clk_tck == 0 {
        return None;
    }
    let btime = (*BOOT_TIME_SECS)?;

    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let starttime = parse_proc_stat_start_ticks(&stat)?;
    let offset_ms = u64::try_from(u128::from(starttime) * 1000 / u128::from(clk_tck)).ok()?;
    btime.checked_mul(1000)?.checked_add(offset_ms)
}

#[cfg(target_os = "linux")]
fn populate_process_start_times(mut windows: Vec<WindowInfo>) -> Vec<WindowInfo> {
    for w in &mut windows {
        if w.process_start_time_ms.is_none() {
            w.process_start_time_ms = w.pid.and_then(process_start_time_ms);
        }
    }
    windows
}

#[cfg(target_os = "linux")]
fn is_pure_wayland(session: DisplayServer) -> bool {
    session == DisplayServer::Wayland && std::env::var_os("DISPLAY").is_none_or(|v| v.is_empty())
}

impl WindowManager for LinuxBackend {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>> {
        Box::pin(async move {
            #[cfg(not(target_os = "linux"))]
            {
                Err(CuError::Backend("axp-cu-linux requires Linux".to_string()))
            }
            #[cfg(target_os = "linux")]
            {
                if is_pure_wayland(self.session) {
                    if let Ok(Ok(out)) = tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::process::Command::new("hyprctl")
                            .args(["clients", "-j"])
                            .kill_on_drop(true)
                            .output(),
                    )
                    .await
                        && out.status.success()
                        && let Ok(text) = std::str::from_utf8(&out.stdout)
                        && let Ok(windows) = parse_hyprland_clients_json(text)
                    {
                        return Ok(populate_process_start_times(windows));
                    }

                    if let Ok(Ok(out)) = tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::process::Command::new("swaymsg")
                            .args(["-t", "get_tree"])
                            .kill_on_drop(true)
                            .output(),
                    )
                    .await
                        && out.status.success()
                        && let Ok(text) = std::str::from_utf8(&out.stdout)
                        && let Ok(windows) = parse_sway_tree_json(text)
                    {
                        return Ok(populate_process_start_times(windows));
                    }

                    return Err(CuError::Unsupported(
                        "window enumeration requires X11, Sway, or Hyprland on Wayland".to_string(),
                    ));
                }

                if let Ok(Ok(out)) = tokio::time::timeout(
                    Duration::from_secs(2),
                    tokio::process::Command::new("wmctrl")
                        .arg("-lGp")
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                    && out.status.success()
                {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    return Ok(populate_process_start_times(parse_wmctrl_list(&stdout)));
                }

                if let Ok(Some(active)) = self.active_window().await {
                    return Ok(vec![active]);
                }

                Err(CuError::Backend(
                    "list_windows failed: wmctrl unavailable or returned non-zero".to_string(),
                ))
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
            #[cfg(not(target_os = "linux"))]
            {
                Err(CuError::Backend("axp-cu-linux requires Linux".to_string()))
            }
            #[cfg(target_os = "linux")]
            {
                let windows = self.list_windows().await?;
                let matched = axp_cu_core::match_window(&windows, id_or_title)
                    .cloned()
                    .ok_or_else(|| {
                        CuError::InvalidInput(format!("no matching window for {id_or_title:?}"))
                    })?;

                let wid = matched.window_id.as_deref().ok_or_else(|| {
                    CuError::Backend("matched window has no window_id".to_string())
                })?;

                if is_pure_wayland(self.session) {
                    if is_valid_hyprland_address(wid) {
                        let out = tokio::time::timeout(
                            Duration::from_secs(2),
                            tokio::process::Command::new("hyprctl")
                                .args(["dispatch", "focuswindow", &format!("address:{wid}")])
                                .kill_on_drop(true)
                                .output(),
                        )
                        .await
                        .map_err(|_| CuError::Backend("hyprctl focuswindow timed out".to_string()))?
                        .map_err(|e| {
                            CuError::Backend(format!("hyprctl focuswindow failed: {e}"))
                        })?;
                        if out.status.success() {
                            return Ok(matched);
                        }
                        return Err(CuError::Backend(
                            "hyprctl focuswindow returned non-zero".to_string(),
                        ));
                    }
                    if is_valid_sway_con_id(wid) {
                        let out = tokio::time::timeout(
                            Duration::from_secs(2),
                            tokio::process::Command::new("swaymsg")
                                .args([&format!("[con_id={wid}]"), "focus"])
                                .kill_on_drop(true)
                                .output(),
                        )
                        .await
                        .map_err(|_| CuError::Backend("swaymsg focus timed out".to_string()))?
                        .map_err(|e| CuError::Backend(format!("swaymsg focus failed: {e}")))?;
                        if out.status.success() {
                            return Ok(matched);
                        }
                        return Err(CuError::Backend(
                            "swaymsg focus returned non-zero".to_string(),
                        ));
                    }
                    return Err(CuError::Unsupported(
                        "window focus requires X11, Sway, or Hyprland on Wayland".to_string(),
                    ));
                }

                let wmctrl_ok = matches!(
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::process::Command::new("wmctrl")
                            .args(["-ia", wid])
                            .kill_on_drop(true)
                            .output(),
                    )
                    .await,
                    Ok(Ok(out)) if out.status.success()
                );

                if !wmctrl_ok {
                    let xdo_out = tokio::time::timeout(
                        Duration::from_secs(2),
                        tokio::process::Command::new("xdotool")
                            .args(["windowactivate", "--sync", wid])
                            .kill_on_drop(true)
                            .output(),
                    )
                    .await
                    .map_err(|_| CuError::Backend("xdotool windowactivate timed out".to_string()))?
                    .map_err(|e| CuError::Backend(format!("xdotool windowactivate failed: {e}")))?;
                    if !xdo_out.status.success() {
                        return Err(CuError::Backend(format!(
                            "failed to focus window {wid}: {}",
                            String::from_utf8_lossy(&xdo_out.stderr).trim()
                        )));
                    }
                }

                Ok(matched)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_wmctrl_list_parses_windows_and_skips_zero_sticky() {
        let sample = "\
0x01200003 -1 1001 0 0 0 0 host Top Panel
0x01a00003  0 1234 100 200 800 600 myhost Terminal - bash
0x02000001  0 5678 10 20 1280 720 myhost Mozilla Firefox
";
        let wins = parse_wmctrl_list(sample);
        assert_eq!(wins.len(), 2);
        assert_eq!(wins[0].window_id.as_deref(), Some("0x01a00003"));
        assert_eq!(wins[0].pid, Some(1234));
        assert_eq!(wins[0].title, "Terminal - bash");
        assert_eq!(
            wins[0].bounds,
            Some(Rect {
                x: 100,
                y: 200,
                width: 800,
                height: 600
            })
        );
        assert_eq!(wins[0].coord_space, InputCoordSpace::PhysicalPixels);
        assert_eq!(wins[1].title, "Mozilla Firefox");
    }

    #[test]
    fn ydotool_socket_candidates_prioritize_env_then_xdg_then_tmp() {
        let candidates = ydotool_socket_candidates(Some("/custom/yd.sock"), Some("/run/user/1000"));
        assert_eq!(
            candidates,
            vec![
                PathBuf::from("/custom/yd.sock"),
                PathBuf::from("/run/user/1000/.ydotool_socket"),
                PathBuf::from("/tmp/.ydotool_socket"),
            ]
        );

        let fallback_only = ydotool_socket_candidates(Some("   "), None);
        assert_eq!(fallback_only, vec![PathBuf::from("/tmp/.ydotool_socket")]);
    }

    #[test]
    fn find_in_path_with_handles_missing_and_present_binaries() {
        assert!(!find_in_path_with("definitely_missing_axp_bin", None));
        assert!(!find_in_path_with(
            "definitely_missing_axp_bin",
            Some(OsStr::new("/bin:/usr/bin"))
        ));
    }

    #[tokio::test]
    async fn check_permissions_returns_ok_and_wayland_skips_xtest() {
        let wayland = LinuxBackend::with_session(DisplayServer::Wayland);
        let report = wayland
            .check_permissions()
            .await
            .expect("check_permissions must never error");
        assert_eq!(report.backend, "linux");
        assert_eq!(report.host_os, std::env::consts::OS);
        assert!(!report.input_injection.detail.contains("XTest"));
        assert_eq!(
            report.ready,
            report.screen_capture.state == axp_cu_core::PermissionState::Granted
                && report.input_injection.state == axp_cu_core::PermissionState::Granted
        );
        assert_eq!(wayland.is_escape_pressed().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a11y_invoke_and_set_value_validate_inputs_and_normalize_ids() {
        let backend = LinuxBackend::with_session(DisplayServer::X11);
        assert!(matches!(
            backend.a11y_invoke("  a11y:   ").await,
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            backend.a11y_set_value("abc12345", "bad\0val").await,
            Err(CuError::InvalidInput(_))
        ));
        assert!(backend.a11y_invoke("a11y:deadbeef").await.is_err());
        assert!(backend.a11y_set_value("deadbeef", "hello").await.is_err());
    }

    #[test]
    fn wayland_window_id_validators_reject_unsafe_inputs() {
        assert!(is_valid_hyprland_address("0x55a3b2c1d0"));
        assert!(!is_valid_hyprland_address("0x"));
        assert!(!is_valid_hyprland_address("55a3b2c1d0"));
        assert!(!is_valid_hyprland_address("0x1234;rm"));

        assert!(is_valid_sway_con_id("42"));
        assert!(!is_valid_sway_con_id(""));
        assert!(!is_valid_sway_con_id("42] focus; exec"));
    }

    #[test]
    fn parse_hyprland_clients_json_extracts_windows() {
        let json = r#"[
            {"address": "0x1a2b3c", "title": "Terminal", "class": "kitty", "pid": 1234, "at": [10, 20], "size": [800, 600]},
            {"address": "invalid", "title": "SkipMe"}
        ]"#;
        let windows = parse_hyprland_clients_json(json).expect("valid hyprctl clients json");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_id.as_deref(), Some("0x1a2b3c"));
        assert_eq!(windows[0].title, "Terminal");
        assert_eq!(windows[0].app_name.as_deref(), Some("kitty"));
        assert_eq!(windows[0].pid, Some(1234));
        assert_eq!(
            windows[0].bounds,
            Some(Rect {
                x: 10,
                y: 20,
                width: 800,
                height: 600
            })
        );
    }

    #[test]
    fn parse_sway_tree_json_extracts_containers() {
        let json = r#"{
            "type": "root",
            "nodes": [
                {
                    "type": "workspace",
                    "nodes": [
                        {
                            "id": 99,
                            "type": "con",
                            "name": "Firefox",
                            "app_id": "firefox",
                            "pid": 5678,
                            "rect": {"x": 0, "y": 24, "width": 1920, "height": 1056},
                            "nodes": [],
                            "floating_nodes": []
                        }
                    ],
                    "floating_nodes": []
                }
            ],
            "floating_nodes": []
        }"#;
        let windows = parse_sway_tree_json(json).expect("valid sway tree json");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].window_id.as_deref(), Some("99"));
        assert_eq!(windows[0].title, "Firefox");
        assert_eq!(windows[0].app_name.as_deref(), Some("firefox"));
        assert_eq!(windows[0].pid, Some(5678));
    }

    #[test]
    fn wayland_portal_input_env_and_builder_work_across_targets() {
        assert!(!wayland_portal_input_from_env_value(None));
        assert!(!wayland_portal_input_from_env_value(Some("")));
        assert!(!wayland_portal_input_from_env_value(Some("0")));
        assert!(!wayland_portal_input_from_env_value(Some("false")));
        assert!(wayland_portal_input_from_env_value(Some("1")));
        assert!(wayland_portal_input_from_env_value(Some("true")));
        assert!(wayland_portal_input_from_env_value(Some("TRUE")));

        let backend =
            LinuxBackend::with_session(DisplayServer::Wayland).with_wayland_portal_input(true);
        assert!(backend.wayland_portal_input_enabled);
        let disabled = backend.with_wayland_portal_input(false);
        assert!(!disabled.wayland_portal_input_enabled);
    }

    #[test]
    fn subscribe_physical_input_returns_none_on_wayland() {
        use axp_cu_core::ScreenCapture;
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        let sub = LinuxBackend::with_session(DisplayServer::Wayland)
            .subscribe_physical_input(tx)
            .expect("Wayland subscribe_physical_input should not error");
        assert!(sub.is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn probe_ydotoold_socket_appends_version_hint_when_unreachable() {
        let missing = PathBuf::from("/tmp/axp-cu-nonexistent-ydotool-socket-test");
        let hint =
            "ydotool 0.1.x detected (incompatible with >=1.0 flags); upgrade to ydotool >= 1.0";
        let check = probe_ydotoold_socket(&[missing], Some(hint));
        assert_eq!(check.state, axp_cu_core::PermissionState::Unavailable);
        assert!(
            check.detail.contains(hint),
            "expected version hint in detail: {}",
            check.detail
        );
    }

    #[test]
    fn parse_proc_stat_start_ticks_handles_spaces_and_nested_parens() {
        let line =
            "42 (foo (bar) baz) S 1 42 42 0 -1 4194304 100 0 0 0 10 20 0 0 20 0 1 0 987654 12345";
        assert_eq!(parse_proc_stat_start_ticks(line), Some(987654));
        assert_eq!(parse_proc_stat_start_ticks("malformed"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_start_time_ms_returns_plausible_epoch_for_self() {
        let ts = process_start_time_ms(std::process::id()).expect("self start time");
        assert!(ts > 1_577_836_800_000, "unexpected start time ms: {ts}");
    }
}
