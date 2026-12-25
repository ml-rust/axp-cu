use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axp_cu_core::{
    ClickButton, CuError, CuResult, CursorState, DisplayGeometry, ExecResult, InputCoordSpace,
    MonitorInfo, PixelFormat, RawFrame, Rect, WindowInfo, parse_window_id_u64,
};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use xcap::{Monitor, Window};

const DOUBLE_CLICK_DELAY: Duration = Duration::from_millis(30);
const MONITOR_CACHE_TTL: Duration = Duration::from_secs(2);
const WINDOW_CACHE_TTL: Duration = Duration::from_millis(300);

type WindowCache = Mutex<Option<(Instant, Option<WindowInfo>)>>;

thread_local! {
    static MONITOR_CACHE: RefCell<Option<(Instant, Vec<Monitor>)>> = const { RefCell::new(None) };
}
static WINDOW_CACHE: LazyLock<WindowCache> = LazyLock::new(|| Mutex::new(None));

pub(crate) fn invalidate_window_cache() {
    let mut guard = WINDOW_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    *guard = None;
}

fn cached_monitors() -> CuResult<Vec<Monitor>> {
    MONITOR_CACHE.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some((ts, monitors)) = guard.as_ref()
            && ts.elapsed() < MONITOR_CACHE_TTL
        {
            return Ok(monitors.clone());
        }
        let monitors = Monitor::all()
            .map_err(|err| CuError::Backend(format!("xcap Monitor::all failed: {err}")))?;
        *guard = Some((Instant::now(), monitors.clone()));
        Ok(monitors)
    })
}

fn invalidate_monitor_cache() {
    MONITOR_CACHE.with(|cell| {
        *cell.borrow_mut() = None;
    });
}

fn ok_exec_result() -> ExecResult {
    ExecResult {
        status: "ok".to_string(),
        output: String::new(),
        error: String::new(),
        returncode: 0,
    }
}

/// Runs `op` with the shared input injector.
///
/// [`CuError::Unsupported`] means that nothing was sent, so the caller may use the PowerShell
/// fallback. Every other error must be returned: the fallback would repeat input that was already
/// sent, and it cannot tell whether Windows accepted it, for example on a locked screen.
pub(crate) fn with_enigo<T>(
    slot: &Mutex<Option<Enigo>>,
    op: impl FnOnce(&mut Enigo) -> CuResult<T>,
) -> CuResult<T> {
    let mut guard = slot
        .lock()
        .map_err(|_| CuError::Backend("enigo mutex poisoned".to_string()))?;
    if guard.is_none() {
        let instance = Enigo::new(&Settings {
            release_keys_when_dropped: false,
            ..Settings::default()
        })
        .map_err(|err| CuError::Unsupported(format!("enigo initialization failed: {err}")))?;
        *guard = Some(instance);
    }
    match guard.as_mut() {
        Some(enigo) => op(enigo),
        None => Err(CuError::Backend("enigo missing after init".to_string())),
    }
}

fn select_primary(monitors: Vec<Monitor>) -> CuResult<Monitor> {
    if let Some(pos) = monitors
        .iter()
        .position(|m| m.is_primary().unwrap_or(false))
    {
        return monitors
            .into_iter()
            .nth(pos)
            .ok_or_else(|| CuError::Backend("no Windows displays found".to_string()));
    }
    monitors
        .into_iter()
        .next()
        .ok_or_else(|| CuError::Backend("no Windows displays found".to_string()))
}

/// Queries the current cursor position via `enigo`.
pub(crate) fn cursor_state(slot: &Mutex<Option<Enigo>>) -> CuResult<Option<CursorState>> {
    with_enigo(slot, |enigo| {
        let (x, y) = enigo
            .location()
            .map_err(|err| CuError::Backend(format!("enigo mouse location failed: {err}")))?;
        Ok(Some(CursorState {
            x,
            y,
            coord_space: InputCoordSpace::PhysicalPixels,
            shape: None,
        }))
    })
}

/// Returns Unix epoch start timestamps in milliseconds for the given PIDs using `sysinfo`.
pub(crate) fn process_start_times_ms(pids: &[u32]) -> HashMap<u32, u64> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let sys_pids: Vec<Pid> = pids.iter().map(|&pid| Pid::from_u32(pid)).collect();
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

/// Returns the Unix epoch start timestamp in milliseconds for a single PID, if available.
pub(crate) fn process_start_time_ms(pid: u32) -> Option<u64> {
    process_start_times_ms(&[pid]).remove(&pid)
}

pub(crate) fn active_window() -> CuResult<Option<WindowInfo>> {
    if let Ok(guard) = WINDOW_CACHE.lock()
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
            coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
            window_id: w.id().ok().map(|id| id.to_string()),
            app_name: w.app_name().ok().filter(|s| !s.trim().is_empty()),
            pid,
            process_start_time_ms: pid.and_then(process_start_time_ms),
        }
    });

    if let Ok(mut guard) = WINDOW_CACHE.lock() {
        *guard = Some((Instant::now(), info.clone()));
    }
    Ok(info)
}

pub(crate) fn capture_raw() -> CuResult<RawFrame> {
    let monitors = cached_monitors()?;
    let mut monitor = select_primary(monitors)?;

    let img = match monitor.capture_image() {
        Ok(img) => img,
        Err(_) => {
            invalidate_monitor_cache();
            let retry_monitors = cached_monitors()?;
            monitor = select_primary(retry_monitors)?;
            monitor
                .capture_image()
                .map_err(|err| CuError::Backend(format!("xcap capture_image failed: {err}")))?
        }
    };

    let width = img.width();
    let height = img.height();

    let scale_factor = monitor
        .scale_factor()
        .ok()
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    let width_pt = ((f64::from(width) / f64::from(scale_factor))
        .round()
        .max(1.0)) as u32;
    let height_pt = ((f64::from(height) / f64::from(scale_factor))
        .round()
        .max(1.0)) as u32;
    let origin_x = monitor.x().unwrap_or(0);
    let origin_y = monitor.y().unwrap_or(0);

    Ok(RawFrame {
        width,
        height,
        format: PixelFormat::Rgba8,
        bytes: img.into_raw(),
        display: Some(DisplayGeometry {
            origin_x,
            origin_y,
            width_pt,
            height_pt,
            scale_factor,
            physical_origin_x: origin_x,
            physical_origin_y: origin_y,
            physical_width: width,
            physical_height: height,
            input_space: InputCoordSpace::PhysicalPixels,
        }),
    })
}

/// Lists all Windows displays via `xcap::Monitor::all()`.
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
        let x_px = m
            .x()
            .map_err(|err| CuError::Backend(format!("xcap monitor.x failed: {err}")))?;
        let y_px = m
            .y()
            .map_err(|err| CuError::Backend(format!("xcap monitor.y failed: {err}")))?;
        let w_px = m
            .width()
            .map_err(|err| CuError::Backend(format!("xcap monitor.width failed: {err}")))?;
        let h_px = m
            .height()
            .map_err(|err| CuError::Backend(format!("xcap monitor.height failed: {err}")))?;
        let scale = m
            .scale_factor()
            .map_err(|err| CuError::Backend(format!("xcap monitor.scale_factor failed: {err}")))?;
        out.push(MonitorInfo {
            id: format!("monitor-{id}"),
            name,
            is_primary,
            geometry: crate::backend::monitor_geometry_windows(x_px, y_px, w_px, h_px, scale),
        });
    }
    Ok(out)
}

/// Captures a specific Windows monitor by ID (`"monitor-<id>"` or `"primary"`) into [`RawFrame`].
pub(crate) fn capture_monitor_raw(monitor_id: &str) -> CuResult<RawFrame> {
    let monitors = cached_monitors()?;
    let monitor = if monitor_id == "primary" {
        monitors
            .into_iter()
            .find(|m| m.is_primary().unwrap_or(false))
    } else {
        monitors.into_iter().find(|m| {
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

    let display = match (monitor.x(), monitor.y(), monitor.scale_factor()) {
        (Ok(x_px), Ok(y_px), Ok(scale)) => Some(crate::backend::monitor_geometry_windows(
            x_px, y_px, width, height, scale,
        )),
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

/// Captures a specific Windows window by HWND ID into [`RawFrame`].
///
/// Note: `xcap 0.8` represents window IDs as `u32`, truncating 64-bit HWNDs above `u32::MAX`.
/// IDs that are `0` or exceed `u32::MAX` are rejected with [`CuError::InvalidInput`].
pub(crate) fn capture_window_raw(window_id: &str) -> CuResult<RawFrame> {
    let raw_id = parse_window_id_u64(window_id)
        .filter(|&id| id != 0)
        .ok_or_else(|| CuError::InvalidInput(format!("invalid window id: {window_id:?}")))?;
    let target_id = u32::try_from(raw_id).map_err(|_| {
        CuError::InvalidInput(format!(
            "window id {window_id:?} exceeds u32::MAX (xcap 0.8 truncates HWNDs to u32)"
        ))
    })?;

    let windows =
        Window::all().map_err(|err| CuError::Backend(format!("xcap Window::all failed: {err}")))?;
    let window = windows
        .into_iter()
        .find(|w| w.id().ok() == Some(target_id))
        .ok_or_else(|| CuError::InvalidInput(format!("unknown window id: {window_id:?}")))?;

    let img = window
        .capture_image()
        .map_err(|err| CuError::Backend(format!("xcap capture_image failed: {err}")))?;
    let width = img.width();
    let height = img.height();
    let origin_x = window.x().unwrap_or(0);
    let origin_y = window.y().unwrap_or(0);
    let scale_factor = window
        .current_monitor()
        .ok()
        .and_then(|m| m.scale_factor().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(1.0);
    Ok(RawFrame {
        width,
        height,
        format: PixelFormat::Rgba8,
        bytes: img.into_raw(),
        display: Some(crate::backend::monitor_geometry_windows(
            origin_x,
            origin_y,
            width,
            height,
            scale_factor,
        )),
    })
}

fn map_enigo_button(button: ClickButton) -> Button {
    match button {
        ClickButton::Left => Button::Left,
        ClickButton::Right => Button::Right,
        ClickButton::Middle => Button::Middle,
    }
}

fn map_enigo_key(key: &str) -> CuResult<Key> {
    if key == " " {
        return Ok(Key::Space);
    }

    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput("empty hotkey key".to_string()));
    }

    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "ctrl" | "control" | "primary" | "lctrl" | "rctrl" | "ctrl_l" | "ctrl_r" | "control_l"
        | "control_r" => Some(Key::Control),
        "alt" | "lalt" | "ralt" | "alt_l" | "alt_r" | "option" | "opt" | "altgr" | "altgraph" => {
            Some(Key::Alt)
        }
        "shift" | "lshift" | "rshift" | "shift_l" | "shift_r" => Some(Key::Shift),
        "win" | "windows" | "meta" | "super" | "cmd" | "command" | "os" | "super_l" | "super_r"
        | "meta_l" | "meta_r" => Some(Key::Meta),
        "enter" | "return" | "kp_enter" => Some(Key::Return),
        "tab" => Some(Key::Tab),
        "esc" | "escape" => Some(Key::Escape),
        "space" | "spacebar" => Some(Key::Space),
        "backspace" | "back" | "bs" => Some(Key::Backspace),
        "delete" | "del" => Some(Key::Delete),
        "insert" | "ins" => Some(Key::Insert),
        "capslock" | "caps_lock" => Some(Key::CapsLock),
        "printscreen" | "print_screen" | "prtsc" | "print" => Some(Key::PrintScr),
        "numlock" | "num_lock" => Some(Key::Numlock),
        "scrolllock" | "scroll_lock" => Some(Key::Scroll),
        "pause" | "break" => Some(Key::Pause),
        "contextmenu" | "context_menu" | "menu" | "apps" => Some(Key::Apps),
        "up" | "arrowup" => Some(Key::UpArrow),
        "down" | "arrowdown" => Some(Key::DownArrow),
        "left" | "arrowleft" => Some(Key::LeftArrow),
        "right" | "arrowright" => Some(Key::RightArrow),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" | "page_up" | "pgup" | "prior" => Some(Key::PageUp),
        "pagedown" | "page_down" | "pgdn" | "next" => Some(Key::PageDown),
        "minus" => Some(Key::Unicode('-')),
        "equal" | "equals" => Some(Key::Unicode('=')),
        "plus" => Some(Key::Unicode('+')),
        "bracketleft" => Some(Key::Unicode('[')),
        "bracketright" => Some(Key::Unicode(']')),
        "backslash" => Some(Key::Unicode('\\')),
        "semicolon" => Some(Key::Unicode(';')),
        "apostrophe" | "quote" => Some(Key::Unicode('\'')),
        "comma" => Some(Key::Unicode(',')),
        "period" => Some(Key::Unicode('.')),
        "slash" => Some(Key::Unicode('/')),
        "grave" | "backquote" => Some(Key::Unicode('`')),
        "f1" => Some(Key::F1),
        "f2" => Some(Key::F2),
        "f3" => Some(Key::F3),
        "f4" => Some(Key::F4),
        "f5" => Some(Key::F5),
        "f6" => Some(Key::F6),
        "f7" => Some(Key::F7),
        "f8" => Some(Key::F8),
        "f9" => Some(Key::F9),
        "f10" => Some(Key::F10),
        "f11" => Some(Key::F11),
        "f12" => Some(Key::F12),
        _ => None,
    };

    if let Some(k) = mapped {
        return Ok(k);
    }

    let mut chars = trimmed.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        return Ok(match ch {
            'a'..='z' | 'A'..='Z' => Key::Other(u32::from(ch.to_ascii_uppercase())),
            '0'..='9' => Key::Other(u32::from(ch)),
            _ => Key::Unicode(ch),
        });
    }

    Err(CuError::Unsupported(format!(
        "unsupported Windows native hotkey key: {key:?}"
    )))
}

pub(crate) fn mouse_move(slot: &Mutex<Option<Enigo>>, x: i32, y: i32) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|err| CuError::Backend(format!("enigo move_mouse failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

pub(crate) fn mouse_move_rel(
    slot: &Mutex<Option<Enigo>>,
    dx: i32,
    dy: i32,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .move_mouse(dx, dy, Coordinate::Rel)
            .map_err(|err| CuError::Backend(format!("enigo relative move_mouse failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

pub(crate) fn mouse_down(
    slot: &Mutex<Option<Enigo>>,
    x: i32,
    y: i32,
    button: ClickButton,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|err| CuError::Backend(format!("enigo move_mouse failed: {err}")))?;
        enigo
            .button(map_enigo_button(button), Direction::Press)
            .map_err(|err| CuError::Backend(format!("enigo button press failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

pub(crate) fn mouse_up(
    slot: &Mutex<Option<Enigo>>,
    x: i32,
    y: i32,
    button: ClickButton,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|err| CuError::Backend(format!("enigo move_mouse failed: {err}")))?;
        enigo
            .button(map_enigo_button(button), Direction::Release)
            .map_err(|err| CuError::Backend(format!("enigo button release failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

pub(crate) fn mouse_up_current(
    slot: &Mutex<Option<Enigo>>,
    button: ClickButton,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .button(map_enigo_button(button), Direction::Release)
            .map_err(|err| CuError::Backend(format!("enigo button release failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

pub(crate) fn key_down(slot: &Mutex<Option<Enigo>>, key: &str) -> CuResult<ExecResult> {
    let mapped = map_enigo_key(key)?;
    with_enigo(slot, |enigo| {
        enigo
            .key(mapped, Direction::Press)
            .map_err(|err| CuError::Backend(format!("enigo key press failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

pub(crate) fn key_up(slot: &Mutex<Option<Enigo>>, key: &str) -> CuResult<ExecResult> {
    let mapped = map_enigo_key(key)?;
    with_enigo(slot, |enigo| {
        enigo
            .key(mapped, Direction::Release)
            .map_err(|err| CuError::Backend(format!("enigo key release failed: {err}")))?;
        Ok(ok_exec_result())
    })
}

/// Injects a mouse click at `(x, y)` via Win32 `SendInput`.
pub(crate) fn click(
    slot: &Mutex<Option<Enigo>>,
    x: i32,
    y: i32,
    button: ClickButton,
    double: bool,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|err| CuError::Backend(format!("enigo move_mouse failed: {err}")))?;
        let btn = map_enigo_button(button);
        enigo
            .button(btn, Direction::Click)
            .map_err(|err| CuError::Backend(format!("enigo click failed: {err}")))?;
        if double {
            thread::sleep(DOUBLE_CLICK_DELAY);
            enigo
                .button(btn, Direction::Click)
                .map_err(|err| CuError::Backend(format!("enigo double-click failed: {err}")))?;
        }
        Ok(ok_exec_result())
    })
}

/// Types `text` via Win32 `SendInput`, optionally pressing Enter afterward.
pub(crate) fn type_text(
    slot: &Mutex<Option<Enigo>>,
    text: &str,
    press_enter: bool,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        if !text.is_empty() {
            enigo
                .text(text)
                .map_err(|err| CuError::Backend(format!("enigo text failed: {err}")))?;
        }
        if press_enter {
            enigo
                .key(Key::Return, Direction::Click)
                .map_err(|err| CuError::Backend(format!("enigo enter failed: {err}")))?;
        }
        Ok(ok_exec_result())
    })
}

/// Presses a keyboard shortcut combination via Win32 `SendInput` with crash-safe key release.
pub(crate) fn hotkey(slot: &Mutex<Option<Enigo>>, keys: &[String]) -> CuResult<ExecResult> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut mapped = Vec::with_capacity(keys.len());
    for key in keys {
        mapped.push(map_enigo_key(key)?);
    }

    with_enigo(slot, |enigo| press_and_release(enigo, &mapped))
}

fn press_and_release(keyboard: &mut impl Keyboard, keys: &[Key]) -> CuResult<ExecResult> {
    let mut pressed = Vec::with_capacity(keys.len());
    let mut first_err = None;
    for &key in keys {
        if let Err(err) = keyboard.key(key, Direction::Press) {
            first_err = Some(CuError::Backend(format!("enigo key press failed: {err}")));
            break;
        }
        pressed.push(key);
    }
    // Release every key even if one release fails, so that no modifier stays held down.
    for &key in pressed.iter().rev() {
        if let Err(err) = keyboard.key(key, Direction::Release) {
            first_err.get_or_insert(CuError::Backend(format!("enigo key release failed: {err}")));
        }
    }
    first_err.map_or_else(|| Ok(ok_exec_result()), Err)
}

/// Moves the cursor to `(x, y)` and scrolls the vertical mouse wheel via Win32 `SendInput`.
pub(crate) fn scroll(
    slot: &Mutex<Option<Enigo>>,
    x: i32,
    y: i32,
    clicks: i32,
) -> CuResult<ExecResult> {
    with_enigo(slot, |enigo| {
        enigo
            .move_mouse(x, y, Coordinate::Abs)
            .map_err(|err| CuError::Backend(format!("enigo move_mouse failed: {err}")))?;
        if clicks != 0 {
            // enigo 0.6.1 negates vertical `length` when computing Win32 `WHEEL_DELTA`
            // (positive scrolls down, negative scrolls up), whereas AXP uses positive = up.
            enigo
                .scroll(clicks.saturating_neg(), Axis::Vertical)
                .map_err(|err| CuError::Backend(format!("enigo scroll failed: {err}")))?;
        }
        Ok(ok_exec_result())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records key events and fails the release of one key.
    struct FakeKeyboard {
        fail_release_of: Key,
        events: Vec<(Key, Direction)>,
    }

    impl Keyboard for FakeKeyboard {
        fn fast_text(&mut self, _text: &str) -> enigo::InputResult<Option<()>> {
            Ok(None)
        }

        fn text(&mut self, _text: &str) -> enigo::InputResult<()> {
            Ok(())
        }

        fn key(&mut self, key: Key, direction: Direction) -> enigo::InputResult<()> {
            self.events.push((key, direction));
            if direction == Direction::Release && key == self.fail_release_of {
                return Err(enigo::InputError::Simulate("blocked"));
            }
            Ok(())
        }

        fn raw(&mut self, _keycode: u16, _direction: Direction) -> enigo::InputResult<()> {
            Ok(())
        }
    }

    #[test]
    fn hotkey_releases_every_key_when_one_release_fails() {
        let mut keyboard = FakeKeyboard {
            fail_release_of: Key::Delete,
            events: Vec::new(),
        };
        let keys = [Key::Control, Key::Shift, Key::Delete];
        assert!(press_and_release(&mut keyboard, &keys).is_err());
        for key in keys {
            assert!(
                keyboard.events.contains(&(key, Direction::Release)),
                "{key:?}"
            );
        }
    }

    #[test]
    fn only_an_unknown_key_may_use_the_fallback() {
        assert!(matches!(map_enigo_key("f13"), Err(CuError::Unsupported(_))));
        assert!(matches!(
            map_enigo_key(" \t"),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn map_enigo_key_aliases_and_space() {
        assert_eq!(map_enigo_key(" ").unwrap(), Key::Space);
        assert_eq!(map_enigo_key("spacebar").unwrap(), Key::Space);
        assert_eq!(map_enigo_key("Right").unwrap(), Key::RightArrow);
        assert_eq!(map_enigo_key("kp_enter").unwrap(), Key::Return);
        assert_eq!(map_enigo_key("bs").unwrap(), Key::Backspace);
        assert_eq!(map_enigo_key("ins").unwrap(), Key::Insert);
        assert_eq!(map_enigo_key("caps_lock").unwrap(), Key::CapsLock);
        assert_eq!(map_enigo_key("minus").unwrap(), Key::Unicode('-'));
        assert_eq!(map_enigo_key("equals").unwrap(), Key::Unicode('='));
        assert_eq!(map_enigo_key("grave").unwrap(), Key::Unicode('`'));
        assert!(map_enigo_key("   ").is_err());
    }

    #[test]
    fn w3c_and_llm_key_parity_for_enigo() {
        assert_eq!(map_enigo_key("ArrowUp").unwrap(), Key::UpArrow);
        assert_eq!(map_enigo_key("ArrowDown").unwrap(), Key::DownArrow);
        assert_eq!(map_enigo_key("ArrowLeft").unwrap(), Key::LeftArrow);
        assert_eq!(map_enigo_key("ArrowRight").unwrap(), Key::RightArrow);
        assert_eq!(map_enigo_key("Enter").unwrap(), Key::Return);
        assert_eq!(map_enigo_key("Escape").unwrap(), Key::Escape);
        assert_eq!(map_enigo_key("Spacebar").unwrap(), Key::Space);
        assert_eq!(map_enigo_key(" ").unwrap(), Key::Space);
        assert_eq!(map_enigo_key("PageUp").unwrap(), Key::PageUp);
        assert_eq!(map_enigo_key("PageDown").unwrap(), Key::PageDown);
        assert_eq!(map_enigo_key("ContextMenu").unwrap(), Key::Apps);
        assert_eq!(map_enigo_key("Control").unwrap(), Key::Control);
        assert_eq!(map_enigo_key("primary").unwrap(), Key::Control);
        assert_eq!(map_enigo_key("Meta").unwrap(), Key::Meta);
        assert_eq!(map_enigo_key("OS").unwrap(), Key::Meta);
        assert_eq!(map_enigo_key("AltGraph").unwrap(), Key::Alt);
    }
}
