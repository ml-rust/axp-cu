use std::thread;
use std::time::Duration;

use axp_cu_core::{
    ClickButton, CuError, CuResult, DisplayGeometry, ExecResult, PixelFormat, RawFrame,
};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use xcap::Monitor;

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
        "cmd" | "command" | "meta" | "super" | "win" => Some(CGEventFlags::CGEventFlagCommand),
        "shift" => Some(CGEventFlags::CGEventFlagShift),
        "alt" | "option" | "opt" => Some(CGEventFlags::CGEventFlagAlternate),
        "ctrl" | "control" => Some(CGEventFlags::CGEventFlagControl),
        _ => None,
    }
}

/// Captures the primary macOS display directly into an uncompressed RGBA8 [`RawFrame`].
pub(crate) fn capture_raw() -> CuResult<RawFrame> {
    let monitors = Monitor::all()
        .map_err(|err| CuError::Backend(format!("xcap Monitor::all failed: {err}")))?;
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .ok_or_else(|| CuError::Backend("no macOS displays found".to_string()))?;

    let img = monitor
        .capture_image()
        .map_err(|err| CuError::Backend(format!("xcap capture_image failed: {err}")))?;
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
            let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
                scale_factor
            } else {
                1.0
            };
            Some(DisplayGeometry {
                origin_x,
                origin_y,
                width_pt,
                height_pt,
                scale_factor,
            })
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

fn post_mouse_move(source: &CGEventSource, point: CGPoint) -> CuResult<()> {
    let event = CGEvent::new_mouse_event(
        source.clone(),
        CGEventType::MouseMoved,
        point,
        CGMouseButton::Left,
    )
    .map_err(|()| CuError::Backend("failed to create MouseMoved CGEvent".to_string()))?;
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
) -> CuResult<()> {
    let down = CGEvent::new_mouse_event(source.clone(), down_type, point, button)
        .map_err(|()| CuError::Backend("failed to create mouse-down CGEvent".to_string()))?;
    down.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    down.post(CGEventTapLocation::HID);

    let up = CGEvent::new_mouse_event(source.clone(), up_type, point, button)
        .map_err(|()| CuError::Backend("failed to create mouse-up CGEvent".to_string()))?;
    up.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    up.post(CGEventTapLocation::HID);
    Ok(())
}

/// Injects a native macOS mouse click at `(x, y)` via CoreGraphics `CGEvent`.
pub(crate) fn click(x: i32, y: i32, button: ClickButton, double: bool) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    let (cg_button, down_type, up_type) = match button {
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
    };

    post_mouse_move(&source, point)?;
    post_mouse_click(&source, point, cg_button, down_type, up_type, 1)?;
    if double {
        thread::sleep(DOUBLE_CLICK_DELAY);
        post_mouse_click(&source, point, cg_button, down_type, up_type, 2)?;
    }

    Ok(ok_exec_result())
}

/// Injects Unicode text on macOS via chunked `CGEvent` keyboard string events.
pub(crate) fn type_text(text: &str, press_enter: bool) -> CuResult<ExecResult> {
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
        down.post(CGEventTapLocation::HID);

        let up = CGEvent::new_keyboard_event(source.clone(), 0, false)
            .map_err(|()| CuError::Backend("failed to create text key-up CGEvent".to_string()))?;
        up.set_string(&chunk);
        up.post(CGEventTapLocation::HID);
    }

    if press_enter {
        let down =
            CGEvent::new_keyboard_event(source.clone(), RETURN_KEYCODE, true).map_err(|()| {
                CuError::Backend("failed to create Return key-down CGEvent".to_string())
            })?;
        down.post(CGEventTapLocation::HID);

        let up = CGEvent::new_keyboard_event(source, RETURN_KEYCODE, false)
            .map_err(|()| CuError::Backend("failed to create Return key-up CGEvent".to_string()))?;
        up.post(CGEventTapLocation::HID);
    }

    Ok(ok_exec_result())
}

/// Injects a keyboard shortcut combination on macOS with RAII key-up release.
pub(crate) fn hotkey(keys: &[String]) -> CuResult<ExecResult> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut flags = CGEventFlags::CGEventFlagNull;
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
pub(crate) fn scroll(x: i32, y: i32, clicks: i32) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
        return Err(CuError::InvalidInput(format!(
            "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
        )));
    }

    let source = new_event_source()?;
    let point = CGPoint::new(f64::from(x), f64::from(y));
    post_mouse_move(&source, point)?;

    if clicks != 0 {
        let scroll_event =
            CGEvent::new_scroll_event(source, ScrollEventUnit::LINE, 1, clicks, 0, 0)
                .map_err(|()| CuError::Backend("failed to create scroll CGEvent".to_string()))?;
        scroll_event.post(CGEventTapLocation::HID);
    }

    Ok(ok_exec_result())
}
