use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use axp_cu_core::{
    ClickButton, CuError, CuResult, CursorState, ExecResult, InputCoordSpace, InputState,
    MonitorInfo, PixelFormat, RawFrame, Rect, WindowInfo, parse_window_id_u64,
};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use xcap::{Monitor, Window};

const MONITOR_CACHE_TTL: Duration = Duration::from_secs(2);
const WINDOW_CACHE_TTL: Duration = Duration::from_millis(300);

type MonitorCache = Mutex<Option<(Instant, Vec<Monitor>)>>;
type WindowCache = Mutex<Option<(Instant, Option<WindowInfo>)>>;

fn monitor_cache() -> &'static MonitorCache {
    static CACHE: OnceLock<MonitorCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn window_cache() -> &'static WindowCache {
    static CACHE: OnceLock<WindowCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub(crate) fn invalidate_window_cache() {
    let mut guard = window_cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

fn cached_monitors() -> CuResult<Vec<Monitor>> {
    let mut guard = monitor_cache()
        .lock()
        .map_err(|_| CuError::Backend("monitor cache lock poisoned".to_string()))?;
    if let Some((ts, monitors)) = guard.as_ref()
        && ts.elapsed() < MONITOR_CACHE_TTL
    {
        return Ok(monitors.clone());
    }
    let monitors = Monitor::all()
        .map_err(|err| CuError::Backend(format!("xcap Monitor::all failed: {err}")))?;
    *guard = Some((Instant::now(), monitors.clone()));
    Ok(monitors)
}

fn invalidate_monitor_cache() {
    if let Ok(mut guard) = monitor_cache().lock() {
        *guard = None;
    }
}

use crate::input::{MAX_SCROLL_CLICKS, chunk_utf16_str, map_macos_keycode, validate_coords};

const RETURN_KEYCODE: u16 = 36;
const DOUBLE_CLICK_DELAY: Duration = Duration::from_millis(30);
const UTF16_CHUNK_LIMIT: usize = 20;

fn ok_exec_result() -> ExecResult {
    ExecResult {
        status: "ok".to_string(),
        output: String::new(),
        error: String::new(),
        returncode: 0,
    }
}

fn new_event_source() -> CuResult<CGEventSource> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| CuError::Backend("failed to create macOS CGEventSource".to_string()))
}

fn modifier_cg_flag(key: &str) -> Option<CGEventFlags> {
    match key.trim().to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" | "win" | "windows" | "os" | "primary" | "super_l"
        | "meta_l" | "super_r" | "meta_r" | "rcommand" | "rcmd" => {
            Some(CGEventFlags::CGEventFlagCommand)
        }
        "shift" | "lshift" | "shift_l" | "rshift" | "shift_r" => {
            Some(CGEventFlags::CGEventFlagShift)
        }
        "alt" | "option" | "opt" | "lalt" | "alt_l" | "ralt" | "alt_r" | "roption" | "altgr"
        | "altgraph" => Some(CGEventFlags::CGEventFlagAlternate),
        "ctrl" | "control" | "lctrl" | "ctrl_l" | "control_l" | "rctrl" | "ctrl_r"
        | "control_r" => Some(CGEventFlags::CGEventFlagControl),
        _ => None,
    }
}

/// Computes combined CoreGraphics modifier flags from `InputState`'s currently held keys.
pub(crate) fn held_cg_flags(state: &InputState) -> CGEventFlags {
    let mut flags = CGEventFlags::CGEventFlagNull;
    for key in state.held_keys() {
        if let Some(flag) = modifier_cg_flag(&key) {
            flags |= flag;
        }
    }
    flags
}

pub(crate) fn cursor_state() -> CuResult<Option<CursorState>> {
    let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .map_err(|_| CuError::Backend("failed to create CGEventSource".to_string()))?;
    let event = CGEvent::new(source)
        .map_err(|_| CuError::Backend("failed to create CGEvent".to_string()))?;
    let loc = event.location();
    Ok(Some(CursorState {
        x: loc.x.round() as i32,
        y: loc.y.round() as i32,
        coord_space: InputCoordSpace::LogicalPoints,
        shape: None,
    }))
}

/// Looks up Unix epoch start times (ms) for a batch of PIDs using `sysinfo`.
pub(crate) fn process_start_times_ms(pids: &[u32]) -> HashMap<u32, u64> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    if pids.is_empty() {
        return HashMap::new();
    }
    let sys_pids: Vec<Pid> = pids.iter().copied().map(Pid::from_u32).collect();
    let Ok(mut sys) = System::new() else {
        return HashMap::new();
    };
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&sys_pids),
        false,
        ProcessRefreshKind::nothing(),
    );
    let mut out = HashMap::with_capacity(pids.len());
    for &pid in pids {
        if let Some(proc_info) = sys.process(Pid::from_u32(pid)) {
            let secs = proc_info.start_time();
            if secs != 0
                && let Some(ms) = secs.checked_mul(1000)
            {
                out.insert(pid, ms);
            }
        }
    }
    out
}

/// Looks up the Unix epoch start time (ms) for a single PID using `sysinfo`.
pub(crate) fn process_start_time_ms(pid: u32) -> Option<u64> {
    process_start_times_ms(&[pid]).remove(&pid)
}

pub(crate) fn active_window() -> CuResult<Option<WindowInfo>> {
    if let Ok(guard) = window_cache().lock()
        && let Some((ts, cached)) = guard.as_ref()
        && ts.elapsed() < WINDOW_CACHE_TTL
    {
        return Ok(cached.clone());
    }

    let windows =
        Window::all().map_err(|err| CuError::Backend(format!("xcap Window::all failed: {err}")))?;
    let mut fallback = None;
    let mut selected = None;
    for w in windows {
        if w.is_minimized().unwrap_or(false) {
            continue;
        }
        if w.is_focused().unwrap_or(false) {
            selected = Some(w);
            break;
        }
        if fallback.is_none() && w.title().is_ok_and(|t| !t.is_empty()) {
            fallback = Some(w);
        }
    }
    let info = selected.or(fallback).map(|w| {
        let title = w.title().unwrap_or_default();
        let bounds = match (w.x(), w.y(), w.width(), w.height()) {
            (Ok(x), Ok(y), Ok(width), Ok(height)) => Some(Rect {
                x,
                y,
                width,
                height,
            }),
            _ => None,
        };
        let pid = w.pid().ok().filter(|&p| p > 0);
        WindowInfo {
            title,
            bounds,
            focused: w.is_focused().unwrap_or(false),
            coord_space: axp_cu_core::InputCoordSpace::LogicalPoints,
            window_id: w.id().ok().map(|id| id.to_string()),
            app_name: w.app_name().ok().filter(|s| !s.trim().is_empty()),
            pid,
            process_start_time_ms: pid.and_then(process_start_time_ms),
        }
    });

    if let Ok(mut guard) = window_cache().lock() {
        *guard = Some((Instant::now(), info.clone()));
    }
    Ok(info)
}

/// Captures the primary macOS display directly into an uncompressed RGBA8 [`RawFrame`].
pub(crate) fn capture_raw() -> CuResult<RawFrame> {
    let monitors = cached_monitors()?;
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .ok_or_else(|| CuError::Backend("no macOS displays found".to_string()))?;

    let img = monitor.capture_image().map_err(|err| {
        invalidate_monitor_cache();
        CuError::Backend(format!("xcap capture_image failed: {err}"))
    })?;
    let width = img.width();
    let height = img.height();

    let display = match (
        monitor.x(),
        monitor.y(),
        monitor.width(),
        monitor.height(),
        monitor.scale_factor(),
    ) {
        (Ok(origin_x), Ok(origin_y), Ok(width_pt), Ok(height_pt), Ok(scale_factor)) => {
            let mut geom = crate::backend::monitor_geometry_macos(
                origin_x,
                origin_y,
                width_pt,
                height_pt,
                scale_factor,
            );
            geom.physical_width = width;
            geom.physical_height = height;
            Some(geom)
        }
        _ => None,
    };

    Ok(RawFrame {
        width,
        height,
        format: PixelFormat::Rgba8,
        bytes: img.into_raw(),
        display,
    })
}

/// Lists all macOS displays via `xcap::Monitor::all()`.
pub(crate) fn list_monitors() -> CuResult<Vec<MonitorInfo>> {
    let monitors = cached_monitors()?;
    let mut out = Vec::with_capacity(monitors.len());
    for m in monitors {
        let id = m
            .id()
            .map_err(|err| CuError::Backend(format!("xcap monitor.id failed: {err}")))?;
        let name = m
            .name()
            .map_err(|err| CuError::Backend(format!("xcap monitor.name failed: {err}")))?;
        let is_primary = m
            .is_primary()
            .map_err(|err| CuError::Backend(format!("xcap monitor.is_primary failed: {err}")))?;
        let x = m
            .x()
            .map_err(|err| CuError::Backend(format!("xcap monitor.x failed: {err}")))?;
        let y = m
            .y()
            .map_err(|err| CuError::Backend(format!("xcap monitor.y failed: {err}")))?;
        let w = m
            .width()
            .map_err(|err| CuError::Backend(format!("xcap monitor.width failed: {err}")))?;
        let h = m
            .height()
            .map_err(|err| CuError::Backend(format!("xcap monitor.height failed: {err}")))?;
        let scale = m
            .scale_factor()
            .map_err(|err| CuError::Backend(format!("xcap monitor.scale_factor failed: {err}")))?;
        out.push(MonitorInfo {
            id: format!("monitor-{id}"),
            name,
            is_primary,
            geometry: crate::backend::monitor_geometry_macos(x, y, w, h, scale),
        });
    }
    Ok(out)
}

/// Captures a specific macOS monitor by ID (`"monitor-<id>"` or `"primary"`) into [`RawFrame`].
pub(crate) fn capture_monitor_raw(monitor_id: &str) -> CuResult<RawFrame> {
    let monitors = cached_monitors()?;
    let monitor = if monitor_id == "primary" {
        monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
    } else {
        monitors.iter().find(|m| {
            m.id()
                .ok()
                .is_some_and(|id| format!("monitor-{id}") == monitor_id)
        })
    }
    .ok_or_else(|| CuError::InvalidInput(format!("unknown monitor id: {monitor_id}")))?;

    let img = monitor.capture_image().map_err(|err| {
        invalidate_monitor_cache();
        CuError::Backend(format!("xcap capture_image failed: {err}"))
    })?;
    let width = img.width();
    let height = img.height();

    let display = match (
        monitor.x(),
        monitor.y(),
        monitor.width(),
        monitor.height(),
        monitor.scale_factor(),
    ) {
        (Ok(x), Ok(y), Ok(w), Ok(h), Ok(scale)) => {
            let mut geom = crate::backend::monitor_geometry_macos(x, y, w, h, scale);
            geom.physical_width = width;
            geom.physical_height = height;
            Some(geom)
        }
        _ => None,
    };

    Ok(RawFrame {
        width,
        height,
        format: PixelFormat::Rgba8,
        bytes: img.into_raw(),
        display,
    })
}

/// Captures a specific macOS window by ID into an uncompressed RGBA8 [`RawFrame`].
pub(crate) fn capture_window_raw(window_id: &str) -> CuResult<RawFrame> {
    let raw_id = parse_window_id_u64(window_id)
        .filter(|&id| id != 0)
        .ok_or_else(|| CuError::InvalidInput(format!("invalid window id: {window_id}")))?;
    let target_id = u32::try_from(raw_id)
        .map_err(|_| CuError::InvalidInput(format!("window id out of u32 range: {window_id}")))?;

    let windows =
        Window::all().map_err(|err| CuError::Backend(format!("xcap Window::all failed: {err}")))?;
    let win = windows
        .into_iter()
        .find(|w| w.id().ok() == Some(target_id))
        .ok_or_else(|| CuError::InvalidInput(format!("unknown window id: {window_id}")))?;

    let img = win
        .capture_image()
        .map_err(|err| CuError::Backend(format!("xcap window capture_image failed: {err}")))?;
    let physical_width = img.width();
    let physical_height = img.height();

    // Derive scale factor from the window's monitor rather than shadow-padded image dimensions.
    let scale_factor = win
        .current_monitor()
        .ok()
        .and_then(|m| m.scale_factor().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    let scale_f64 = f64::from(scale_factor);
    let origin_x = win.x().unwrap_or(0);
    let origin_y = win.y().unwrap_or(0);
    let width_pt = (f64::from(physical_width) / scale_f64).round().max(1.0) as u32;
    let height_pt = (f64::from(physical_height) / scale_f64).round().max(1.0) as u32;
    let physical_origin_x = (f64::from(origin_x) * scale_f64).round() as i32;
    let physical_origin_y = (f64::from(origin_y) * scale_f64).round() as i32;

    Ok(RawFrame {
        width: physical_width,
        height: physical_height,
        format: PixelFormat::Rgba8,
        bytes: img.into_raw(),
        display: Some(axp_cu_core::DisplayGeometry {
            origin_x,
            origin_y,
            width_pt,
            height_pt,
            physical_origin_x,
            physical_origin_y,
            physical_width,
            physical_height,
            scale_factor,
            input_space: InputCoordSpace::LogicalPoints,
        }),
    })
}

/// RAII guard that releases any pressed macOS virtual keycodes in reverse order on drop.
struct PressedKeysGuard {
    source: CGEventSource,
    flags: CGEventFlags,
    pressed: Vec<u16>,
}

impl PressedKeysGuard {
    fn new(source: CGEventSource, flags: CGEventFlags, capacity: usize) -> Self {
        Self {
            source,
            flags,
            pressed: Vec::with_capacity(capacity),
        }
    }

    fn press(&mut self, keycode: u16) -> CuResult<()> {
        let event = CGEvent::new_keyboard_event(self.source.clone(), keycode, true)
            .map_err(|()| CuError::Backend(format!("failed to create key-down for {keycode}")))?;
        event.set_flags(self.flags);
        event.post(CGEventTapLocation::HID);
        self.pressed.push(keycode);
        Ok(())
    }

    fn release_all(&mut self) {
        while let Some(keycode) = self.pressed.pop() {
            if let Ok(event) = CGEvent::new_keyboard_event(self.source.clone(), keycode, false) {
                event.set_flags(self.flags);
                event.post(CGEventTapLocation::HID);
            }
        }
    }
}

impl Drop for PressedKeysGuard {
    fn drop(&mut self) {
        self.release_all();
    }
}

fn move_event_kind(held_buttons: &[ClickButton]) -> (CGEventType, CGMouseButton) {
    if held_buttons.contains(&ClickButton::Left) {
        (CGEventType::LeftMouseDragged, CGMouseButton::Left)
    } else if held_buttons.contains(&ClickButton::Right) {
        (CGEventType::RightMouseDragged, CGMouseButton::Right)
    } else if held_buttons.contains(&ClickButton::Middle) {
        (CGEventType::OtherMouseDragged, CGMouseButton::Center)
    } else {
        (CGEventType::MouseMoved, CGMouseButton::Left)
    }
}

fn mouse_button_mapping(button: ClickButton) -> (CGMouseButton, CGEventType, CGEventType) {
    match button {
        ClickButton::Left => (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
        ),
        ClickButton::Right => (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
        ),
        ClickButton::Middle => (
            CGMouseButton::Center,
            CGEventType::OtherMouseDown,
            CGEventType::OtherMouseUp,
        ),
    }
}

fn post_mouse_move(
    source: &CGEventSource,
    point: CGPoint,
    held_buttons: &[ClickButton],
    flags: CGEventFlags,
) -> CuResult<()> {
    let (ev_type, cg_btn) = move_event_kind(held_buttons);
    let event = CGEvent::new_mouse_event(source.clone(), ev_type, point, cg_btn)
        .map_err(|()| CuError::Backend("failed to create mouse move CGEvent".to_string()))?;
    event.set_flags(flags);
    event.post(CGEventTapLocation::HID);
    Ok(())
}

fn post_mouse_click(
    source: &CGEventSource,
    point: CGPoint,
    button: CGMouseButton,
    down_type: CGEventType,
    up_type: CGEventType,
    click_state: i64,
    flags: CGEventFlags,
) -> CuResult<()> {
    let down = CGEvent::new_mouse_event(source.clone(), down_type, point, button)
        .map_err(|()| CuError::Backend("failed to create mouse-down CGEvent".to_string()))?;
    down.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    down.set_flags(flags);
    down.post(CGEventTapLocation::HID);

    let up = CGEvent::new_mouse_event(source.clone(), up_type, point, button)
        .map_err(|()| CuError::Backend("failed to create mouse-up CGEvent".to_string()))?;
    up.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    up.set_flags(flags);
    up.post(CGEventTapLocation::HID);
    Ok(())
}

/// Moves the pointer to `(x, y)` (emitting `*MouseDragged` when a button is held).
pub(crate) fn mouse_move(
    x: i32,
    y: i32,
    held_buttons: &[ClickButton],
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    post_mouse_move(&source, point, held_buttons, flags)?;
    Ok(ok_exec_result())
}

/// Moves the pointer relative by `(dx, dy)` using `MOUSE_EVENT_DELTA_{X,Y}`.
pub(crate) fn mouse_move_rel(
    dx: i32,
    dy: i32,
    held_buttons: &[ClickButton],
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    validate_coords(dx, dy)?;
    let cur = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .and_then(CGEvent::new)
        .map(|ev| ev.location())
        .map_err(|()| CuError::Backend("failed to query current cursor location".to_string()))?;
    let point = CGPoint::new(cur.x + f64::from(dx), cur.y + f64::from(dy));
    let source = new_event_source()?;
    let (ev_type, cg_btn) = move_event_kind(held_buttons);
    let event = CGEvent::new_mouse_event(source, ev_type, point, cg_btn)
        .map_err(|()| CuError::Backend("failed to create relative mouse CGEvent".to_string()))?;
    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, i64::from(dx));
    event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, i64::from(dy));
    event.set_flags(flags);
    event.post(CGEventTapLocation::HID);
    Ok(ok_exec_result())
}

/// Moves to `(x, y)` and presses `button` via CoreGraphics `CGEvent`.
pub(crate) fn mouse_down(
    x: i32,
    y: i32,
    button: ClickButton,
    held_buttons: &[ClickButton],
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    let (cg_button, down_type, _) = mouse_button_mapping(button);
    post_mouse_move(&source, point, held_buttons, flags)?;
    let down = CGEvent::new_mouse_event(source, down_type, point, cg_button)
        .map_err(|()| CuError::Backend("failed to create mouse-down CGEvent".to_string()))?;
    down.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
    down.set_flags(flags);
    down.post(CGEventTapLocation::HID);
    Ok(ok_exec_result())
}

/// Releases `button` at `(x, y)` via CoreGraphics `CGEvent`.
pub(crate) fn mouse_up(
    x: i32,
    y: i32,
    button: ClickButton,
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    let (cg_button, _, up_type) = mouse_button_mapping(button);
    let up = CGEvent::new_mouse_event(source, up_type, point, cg_button)
        .map_err(|()| CuError::Backend("failed to create mouse-up CGEvent".to_string()))?;
    up.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
    up.set_flags(flags);
    up.post(CGEventTapLocation::HID);
    Ok(ok_exec_result())
}

/// Releases `button` at the current cursor location via CoreGraphics `CGEvent`.
pub(crate) fn mouse_up_current(button: ClickButton, flags: CGEventFlags) -> CuResult<ExecResult> {
    let point = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
        .and_then(CGEvent::new)
        .map(|ev| ev.location())
        .map_err(|()| CuError::Backend("failed to query current cursor location".to_string()))?;
    let source = new_event_source()?;
    let (cg_button, _, up_type) = mouse_button_mapping(button);
    let up = CGEvent::new_mouse_event(source, up_type, point, cg_button)
        .map_err(|()| CuError::Backend("failed to create mouse-up CGEvent".to_string()))?;
    up.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, 1);
    up.set_flags(flags);
    up.post(CGEventTapLocation::HID);
    Ok(ok_exec_result())
}

/// Presses and holds `key` with `flags` via CoreGraphics `CGEvent`.
pub(crate) fn key_down(key: &str, flags: CGEventFlags) -> CuResult<ExecResult> {
    let code = map_macos_keycode(key)
        .ok_or_else(|| CuError::InvalidInput(format!("unsupported macOS key: {key:?}")))?;
    let source = new_event_source()?;
    let event = CGEvent::new_keyboard_event(source, code, true)
        .map_err(|()| CuError::Backend(format!("failed to create key-down for {key:?}")))?;
    event.set_flags(flags);
    event.post(CGEventTapLocation::HID);
    Ok(ok_exec_result())
}

/// Releases `key` with `flags` via CoreGraphics `CGEvent`.
pub(crate) fn key_up(key: &str, flags: CGEventFlags) -> CuResult<ExecResult> {
    let code = map_macos_keycode(key)
        .ok_or_else(|| CuError::InvalidInput(format!("unsupported macOS key: {key:?}")))?;
    let source = new_event_source()?;
    let event = CGEvent::new_keyboard_event(source, code, false)
        .map_err(|()| CuError::Backend(format!("failed to create key-up for {key:?}")))?;
    event.set_flags(flags);
    event.post(CGEventTapLocation::HID);
    Ok(ok_exec_result())
}

/// Injects a native macOS mouse click at `(x, y)` via CoreGraphics `CGEvent`.
pub(crate) fn click(
    x: i32,
    y: i32,
    button: ClickButton,
    double: bool,
    held_buttons: &[ClickButton],
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    let (cg_button, down_type, up_type) = mouse_button_mapping(button);

    post_mouse_move(&source, point, held_buttons, flags)?;
    post_mouse_click(&source, point, cg_button, down_type, up_type, 1, flags)?;
    if double {
        thread::sleep(DOUBLE_CLICK_DELAY);
        post_mouse_click(&source, point, cg_button, down_type, up_type, 2, flags)?;
    }

    Ok(ok_exec_result())
}

/// Injects Unicode text on macOS via chunked `CGEvent` keyboard string events.
pub(crate) fn type_text(
    text: &str,
    press_enter: bool,
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    if text.contains('\0') {
        return Err(CuError::InvalidInput(
            "text to type must not contain NUL bytes".to_string(),
        ));
    }
    let source = new_event_source()?;

    for chunk in chunk_utf16_str(text, UTF16_CHUNK_LIMIT) {
        let down = CGEvent::new_keyboard_event(source.clone(), 0, true)
            .map_err(|()| CuError::Backend("failed to create text key-down CGEvent".to_string()))?;
        down.set_string(&chunk);
        down.set_flags(flags);
        down.post(CGEventTapLocation::HID);

        let up = CGEvent::new_keyboard_event(source.clone(), 0, false)
            .map_err(|()| CuError::Backend("failed to create text key-up CGEvent".to_string()))?;
        up.set_string(&chunk);
        up.set_flags(flags);
        up.post(CGEventTapLocation::HID);
    }

    if press_enter {
        let down =
            CGEvent::new_keyboard_event(source.clone(), RETURN_KEYCODE, true).map_err(|()| {
                CuError::Backend("failed to create Return key-down CGEvent".to_string())
            })?;
        down.set_flags(flags);
        down.post(CGEventTapLocation::HID);

        let up = CGEvent::new_keyboard_event(source, RETURN_KEYCODE, false)
            .map_err(|()| CuError::Backend("failed to create Return key-up CGEvent".to_string()))?;
        up.set_flags(flags);
        up.post(CGEventTapLocation::HID);
    }

    Ok(ok_exec_result())
}

/// Injects a keyboard shortcut combination on macOS with RAII key-up release.
pub(crate) fn hotkey(keys: &[String], held_flags: CGEventFlags) -> CuResult<ExecResult> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut flags = held_flags;
    let mut keycodes: Vec<u16> = Vec::new();
    for key in keys {
        if let Some(flag) = modifier_cg_flag(key) {
            flags |= flag;
        } else if let Some(code) = map_macos_keycode(key) {
            keycodes.push(code);
        } else {
            return Err(CuError::InvalidInput(format!(
                "unsupported macOS key: {key:?}"
            )));
        }
    }

    if keycodes.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one non-modifier key".to_string(),
        ));
    }

    let source = new_event_source()?;
    let mut guard = PressedKeysGuard::new(source, flags, keycodes.len());
    for code in keycodes {
        guard.press(code)?;
    }
    guard.release_all();

    Ok(ok_exec_result())
}

/// Moves the cursor to `(x, y)` and injects a native macOS line scroll event.
pub(crate) fn scroll(
    x: i32,
    y: i32,
    clicks: i32,
    held_buttons: &[ClickButton],
    flags: CGEventFlags,
) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
        return Err(CuError::InvalidInput(format!(
            "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
        )));
    }

    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    post_mouse_move(&source, point, held_buttons, flags)?;

    if clicks != 0 {
        let scroll_event =
            CGEvent::new_scroll_event(source, ScrollEventUnit::LINE, 1, clicks, 0, 0)
                .map_err(|()| CuError::Backend("failed to create scroll CGEvent".to_string()))?;
        scroll_event.set_flags(flags);
        scroll_event.post(CGEventTapLocation::HID);
    }

    Ok(ok_exec_result())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_cg_flag_maps_w3c_and_primary() {
        assert_eq!(
            modifier_cg_flag("primary"),
            Some(CGEventFlags::CGEventFlagCommand)
        );
        assert_eq!(
            modifier_cg_flag("OS"),
            Some(CGEventFlags::CGEventFlagCommand)
        );
        assert_eq!(
            modifier_cg_flag("Meta"),
            Some(CGEventFlags::CGEventFlagCommand)
        );
        assert_eq!(
            modifier_cg_flag("Control"),
            Some(CGEventFlags::CGEventFlagControl)
        );
        assert_eq!(
            modifier_cg_flag("AltGraph"),
            Some(CGEventFlags::CGEventFlagAlternate)
        );
        assert_eq!(
            modifier_cg_flag("Shift"),
            Some(CGEventFlags::CGEventFlagShift)
        );
    }
}
