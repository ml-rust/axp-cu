use std::sync::{LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use axp_cu_core::{
    ClickButton, CuError, CuResult, CursorState, DisplayGeometry, ExecResult, InputCoordSpace,
    PixelFormat, RawFrame, Rect, WindowInfo,
};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use xcap::{Monitor, Window};

const DOUBLE_CLICK_DELAY: Duration = Duration::from_millis(30);
const MONITOR_CACHE_TTL: Duration = Duration::from_secs(2);
const WINDOW_CACHE_TTL: Duration = Duration::from_millis(300);

static MONITOR_CACHE: LazyLock<Mutex<Option<(Instant, Vec<Monitor>)>>> =
    LazyLock::new(|| Mutex::new(None));
static WINDOW_CACHE: LazyLock<Mutex<Option<(Instant, Option<WindowInfo>)>>> =
    LazyLock::new(|| Mutex::new(None));

fn cached_monitors() -> CuResult<Vec<Monitor>> {
    let mut guard = MONITOR_CACHE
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
    if let Ok(mut guard) = MONITOR_CACHE.lock() {
        *guard = None;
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

fn new_enigo() -> CuResult<Enigo> {
    Enigo::new(&Settings {
        release_keys_when_dropped: true,
        ..Settings::default()
    })
    .map_err(|err| CuError::Backend(format!("enigo initialization failed: {err}")))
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

/// Captures the primary Windows display directly into an uncompressed RGBA8 [`RawFrame`].
pub(crate) fn cursor_state() -> CuResult<Option<CursorState>> {
    let enigo = new_enigo()?;
    let (x, y) = enigo
        .location()
        .map_err(|err| CuError::Backend(format!("enigo mouse location failed: {err}")))?;
    Ok(Some(CursorState {
        x,
        y,
        coord_space: InputCoordSpace::PhysicalPixels,
        shape: None,
    }))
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
    let info = windows
        .into_iter()
        .find(|w| !w.is_minimized().unwrap_or(false) && w.title().is_ok_and(|t| !t.is_empty()))
        .map(|w| {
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
            WindowInfo {
                title,
                bounds,
                focused: true,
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

fn map_enigo_button(button: ClickButton) -> Button {
    match button {
        ClickButton::Left => Button::Left,
        ClickButton::Right => Button::Right,
        ClickButton::Middle => Button::Middle,
    }
}

fn map_enigo_key(key: &str) -> CuResult<Key> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput("empty hotkey key".to_string()));
    }

    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "rctrl" => Some(Key::Control),
        "alt" | "lalt" | "ralt" => Some(Key::Alt),
        "shift" | "lshift" | "rshift" => Some(Key::Shift),
        "win" | "meta" | "super" | "cmd" => Some(Key::Meta),
        "enter" | "return" => Some(Key::Return),
        "tab" => Some(Key::Tab),
        "esc" | "escape" => Some(Key::Escape),
        "space" | "spacebar" => Some(Key::Space),
        "backspace" | "back" => Some(Key::Backspace),
        "delete" | "del" => Some(Key::Delete),
        "up" => Some(Key::UpArrow),
        "down" => Some(Key::DownArrow),
        "left" => Some(Key::LeftArrow),
        "right" => Some(Key::RightArrow),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" | "page_up" | "pgup" => Some(Key::PageUp),
        "pagedown" | "page_down" | "pgdn" => Some(Key::PageDown),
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

    Err(CuError::Backend(format!(
        "unsupported Windows native hotkey key: {key:?}"
    )))
}

/// Injects a mouse click at `(x, y)` via Win32 `SendInput`.
pub(crate) fn click(x: i32, y: i32, button: ClickButton, double: bool) -> CuResult<ExecResult> {
    let mut enigo = new_enigo()?;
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
}

/// Types `text` via Win32 `SendInput`, optionally pressing Enter afterward.
pub(crate) fn type_text(text: &str, press_enter: bool) -> CuResult<ExecResult> {
    let mut enigo = new_enigo()?;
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
}

/// Presses a keyboard shortcut combination via Win32 `SendInput` with crash-safe key release.
pub(crate) fn hotkey(keys: &[String]) -> CuResult<ExecResult> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut mapped = Vec::with_capacity(keys.len());
    for key in keys {
        mapped.push(map_enigo_key(key)?);
    }

    let mut enigo = new_enigo()?;
    for &key in &mapped {
        enigo
            .key(key, Direction::Press)
            .map_err(|err| CuError::Backend(format!("enigo key press failed: {err}")))?;
    }
    for &key in mapped.iter().rev() {
        enigo
            .key(key, Direction::Release)
            .map_err(|err| CuError::Backend(format!("enigo key release failed: {err}")))?;
    }
    Ok(ok_exec_result())
}

/// Moves the cursor to `(x, y)` and scrolls the vertical mouse wheel via Win32 `SendInput`.
pub(crate) fn scroll(x: i32, y: i32, clicks: i32) -> CuResult<ExecResult> {
    let mut enigo = new_enigo()?;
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
}
