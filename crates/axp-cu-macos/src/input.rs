use std::fmt::Write as _;
#[cfg(target_os = "macos")]
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::time::Duration;

use axp_cu_core::{ClickButton, CuError, CuResult, ExecResult};
#[cfg(target_os = "macos")]
use tokio::io::AsyncWriteExt;
#[cfg(target_os = "macos")]
use tokio::process::Command;

const MAX_SCREEN_COORD: i32 = 32_767;
pub(crate) const MAX_SCROLL_CLICKS: u32 = 1_000;

pub(crate) fn validate_coords(x: i32, y: i32) -> CuResult<()> {
    if !(-32_768..=MAX_SCREEN_COORD).contains(&x) || !(-32_768..=MAX_SCREEN_COORD).contains(&y) {
        return Err(CuError::InvalidInput(format!(
            "coordinates ({x}, {y}) out of range [-32768, {MAX_SCREEN_COORD}]"
        )));
    }
    Ok(())
}

fn escape_jxa_string(s: &str) -> String {
    match serde_json::to_string(s) {
        Ok(escaped) => escaped
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029"),
        Err(_) => "\"\"".to_string(),
    }
}

fn modifier_flag(key: &str) -> Option<&'static str> {
    match key.trim().to_ascii_lowercase().as_str() {
        "cmd" | "command" | "meta" | "super" | "win" | "windows" | "os" | "primary" | "super_l"
        | "meta_l" | "super_r" | "meta_r" | "rcommand" | "rcmd" => {
            Some("$.kCGEventFlagMaskCommand")
        }
        "shift" | "lshift" | "shift_l" | "rshift" | "shift_r" => Some("$.kCGEventFlagMaskShift"),
        "alt" | "option" | "opt" | "lalt" | "alt_l" | "ralt" | "alt_r" | "roption" | "altgr"
        | "altgraph" => Some("$.kCGEventFlagMaskAlternate"),
        "ctrl" | "control" | "lctrl" | "ctrl_l" | "control_l" | "rctrl" | "ctrl_r"
        | "control_r" => Some("$.kCGEventFlagMaskControl"),
        _ => None,
    }
}

pub(crate) fn validate_hotkey(keys: &[String]) -> CuResult<()> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }
    let mut has_non_modifier = false;
    for key in keys {
        if modifier_flag(key).is_some() {
            continue;
        }
        if map_macos_keycode(key).is_some() {
            has_non_modifier = true;
        } else {
            return Err(CuError::InvalidInput(format!(
                "unsupported macOS key: {key:?}"
            )));
        }
    }
    if !has_non_modifier {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one non-modifier key".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_key(key: &str) -> CuResult<u16> {
    map_macos_keycode(key)
        .ok_or_else(|| CuError::InvalidInput(format!("unsupported macOS key: {key:?}")))
}

/// Splits `text` into valid UTF-8 chunks each occupying at most `max_units` UTF-16 code units,
/// never splitting a surrogate pair.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn chunk_utf16_str(text: &str, max_units: usize) -> Vec<String> {
    if text.is_empty() || max_units == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let ch_units = ch.len_utf16();
        if units > 0 && units + ch_units > max_units {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(ch);
        units += ch_units;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

pub(crate) fn map_macos_keycode(key: &str) -> Option<u16> {
    if key == " " {
        return Some(49);
    }
    match key.trim().to_ascii_lowercase().as_str() {
        "a" => Some(0),
        "s" => Some(1),
        "d" => Some(2),
        "f" => Some(3),
        "h" => Some(4),
        "g" => Some(5),
        "z" => Some(6),
        "x" => Some(7),
        "c" => Some(8),
        "v" => Some(9),
        "b" => Some(11),
        "q" => Some(12),
        "w" => Some(13),
        "e" => Some(14),
        "r" => Some(15),
        "y" => Some(16),
        "t" => Some(17),
        "1" => Some(18),
        "2" => Some(19),
        "3" => Some(20),
        "4" => Some(21),
        "6" => Some(22),
        "5" => Some(23),
        "=" | "equal" | "equals" => Some(24),
        "9" => Some(25),
        "7" => Some(26),
        "-" | "minus" => Some(27),
        "8" => Some(28),
        "0" => Some(29),
        "]" | "bracketright" => Some(30),
        "o" => Some(31),
        "u" => Some(32),
        "[" | "bracketleft" => Some(33),
        "i" => Some(34),
        "p" => Some(35),
        "return" | "enter" | "kp_enter" => Some(36),
        "l" => Some(37),
        "j" => Some(38),
        "'" | "quote" | "apostrophe" => Some(39),
        "k" => Some(40),
        ";" | "semicolon" => Some(41),
        "\\" | "backslash" => Some(42),
        "," | "comma" => Some(43),
        "/" | "slash" => Some(44),
        "n" => Some(45),
        "m" => Some(46),
        "." | "period" => Some(47),
        "tab" => Some(48),
        "space" | "spacebar" | " " => Some(49),
        "`" | "grave" | "backquote" => Some(50),
        "backspace" | "bs" | "back" => Some(51),
        "esc" | "escape" => Some(53),
        "numlock" | "num_lock" | "clear" => Some(71),
        "f5" => Some(96),
        "f6" => Some(97),
        "f7" => Some(98),
        "f3" => Some(99),
        "f8" => Some(100),
        "f9" => Some(101),
        "f11" => Some(103),
        "printscreen" | "print_screen" | "prtsc" | "print" | "sysrq" | "f13" => Some(105),
        "scrolllock" | "scroll_lock" | "f14" => Some(107),
        "f10" => Some(109),
        "contextmenu" | "context_menu" | "menu" | "apps" => Some(110),
        "f12" => Some(111),
        "pause" | "break" | "f15" => Some(113),
        "insert" | "ins" | "help" => Some(114),
        "home" => Some(115),
        "pageup" | "page_up" | "pgup" | "prior" => Some(116),
        "forwarddelete" | "delete" | "del" => Some(117),
        "f4" => Some(118),
        "end" => Some(119),
        "f2" => Some(120),
        "pagedown" | "page_down" | "pgdn" | "next" => Some(121),
        "f1" => Some(122),
        "left" | "arrowleft" => Some(123),
        "right" | "arrowright" => Some(124),
        "down" | "arrowdown" => Some(125),
        "up" | "arrowup" => Some(126),
        "cmd" | "command" | "meta" | "super" | "win" | "windows" | "os" | "primary" | "super_l"
        | "meta_l" => Some(55),
        "super_r" | "meta_r" | "rcommand" | "rcmd" => Some(54),
        "shift" | "lshift" | "shift_l" => Some(56),
        "rshift" | "shift_r" => Some(60),
        "capslock" | "caps_lock" => Some(57),
        "alt" | "option" | "opt" | "lalt" | "alt_l" => Some(58),
        "ralt" | "alt_r" | "roption" | "altgr" | "altgraph" => Some(61),
        "ctrl" | "control" | "lctrl" | "ctrl_l" | "control_l" => Some(59),
        "rctrl" | "ctrl_r" | "control_r" => Some(62),
        _ => None,
    }
}

/// Builds a JXA (`osascript -l JavaScript`) script that clicks at `(x, y)`.
#[must_use]
pub fn build_click_jxa(x: i32, y: i32, button: ClickButton, double: bool) -> String {
    let (down_ev, up_ev, cg_btn) = match button {
        ClickButton::Left => (
            "$.kCGEventLeftMouseDown",
            "$.kCGEventLeftMouseUp",
            "$.kCGMouseButtonLeft",
        ),
        ClickButton::Right => (
            "$.kCGEventRightMouseDown",
            "$.kCGEventRightMouseUp",
            "$.kCGMouseButtonRight",
        ),
        ClickButton::Middle => (
            "$.kCGEventOtherMouseDown",
            "$.kCGEventOtherMouseUp",
            "$.kCGMouseButtonCenter",
        ),
    };
    let clicks = if double { 2 } else { 1 };
    format!(
        "ObjC.import('CoreGraphics');\n\
         const pt = {{ x: {x}, y: {y} }};\n\
         const moveEv = $.CGEventCreateMouseEvent(null, $.kCGEventMouseMoved, pt, $.kCGMouseButtonLeft);\n\
         $.CGEventPost($.kCGHIDEventTap, moveEv);\n\
         for (let i = 1; i <= {clicks}; i++) {{\n\
           const downEv = $.CGEventCreateMouseEvent(null, {down_ev}, pt, {cg_btn});\n\
           $.CGEventSetIntegerValueField(downEv, $.kCGMouseEventClickState, i);\n\
           $.CGEventPost($.kCGHIDEventTap, downEv);\n\
           const upEv = $.CGEventCreateMouseEvent(null, {up_ev}, pt, {cg_btn});\n\
           $.CGEventSetIntegerValueField(upEv, $.kCGMouseEventClickState, i);\n\
           $.CGEventPost($.kCGHIDEventTap, upEv);\n\
         }}"
    )
}

/// Builds a JXA (`osascript -l JavaScript`) script that types `text` and optionally presses Return.
#[must_use]
pub fn build_type_jxa(text: &str, press_enter: bool) -> String {
    let escaped = escape_jxa_string(text);
    let mut script = format!(
        "ObjC.import('CoreGraphics');\n\
         const text = {escaped};\n\
         if (text.length > 0) {{\n\
           Application('System Events').keystroke(text);\n\
         }}"
    );
    if press_enter {
        script.push_str(
            "\nconst retDown = $.CGEventCreateKeyboardEvent(null, 36, true);\n\
             $.CGEventPost($.kCGHIDEventTap, retDown);\n\
             const retUp = $.CGEventCreateKeyboardEvent(null, 36, false);\n\
             $.CGEventPost($.kCGHIDEventTap, retUp);",
        );
    }
    script
}

/// Builds a JXA (`osascript -l JavaScript`) script for a keyboard shortcut combination.
pub fn build_hotkey_jxa(keys: &[String]) -> CuResult<String> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut flags: Vec<&'static str> = Vec::new();
    let mut keycodes: Vec<u16> = Vec::new();

    for key in keys {
        if let Some(flag) = modifier_flag(key) {
            if !flags.contains(&flag) {
                flags.push(flag);
            }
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

    let flags_expr = if flags.is_empty() {
        "0".to_string()
    } else {
        flags.join(" | ")
    };

    let mut script = format!("ObjC.import('CoreGraphics');\nconst flags = {flags_expr};\n");
    for (idx, code) in keycodes.iter().enumerate() {
        let _ = writeln!(
            script,
            "const down_{idx} = $.CGEventCreateKeyboardEvent(null, {code}, true);\n\
             $.CGEventSetFlags(down_{idx}, flags);\n\
             $.CGEventPost($.kCGHIDEventTap, down_{idx});"
        );
    }
    for (idx, code) in keycodes.iter().enumerate().rev() {
        let _ = writeln!(
            script,
            "const up_{idx} = $.CGEventCreateKeyboardEvent(null, {code}, false);\n\
             $.CGEventSetFlags(up_{idx}, flags);\n\
             $.CGEventPost($.kCGHIDEventTap, up_{idx});"
        );
    }
    Ok(script)
}

/// Builds a JXA (`osascript -l JavaScript`) script that moves to `(x, y)` and scrolls `clicks`.
#[must_use]
pub fn build_scroll_jxa(x: i32, y: i32, clicks: i32) -> String {
    format!(
        "ObjC.import('CoreGraphics');\n\
         const pt = {{ x: {x}, y: {y} }};\n\
         const moveEv = $.CGEventCreateMouseEvent(null, $.kCGEventMouseMoved, pt, $.kCGMouseButtonLeft);\n\
         $.CGEventPost($.kCGHIDEventTap, moveEv);\n\
         const scrollEv = $.CGEventCreateScrollWheelEvent(null, $.kCGScrollEventUnitLine, 1, {clicks});\n\
         $.CGEventPost($.kCGHIDEventTap, scrollEv);"
    )
}

pub async fn click(x: i32, y: i32, button: ClickButton, double: bool) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    let script = build_click_jxa(x, y, button, double);
    run_jxa(&script).await
}

pub async fn type_text(text: &str, press_enter: bool) -> CuResult<ExecResult> {
    if text.contains('\0') {
        return Err(CuError::InvalidInput(
            "text to type must not contain NUL bytes".to_string(),
        ));
    }
    let script = build_type_jxa(text, press_enter);
    run_jxa(&script).await
}

pub async fn hotkey(keys: &[String]) -> CuResult<ExecResult> {
    let script = build_hotkey_jxa(keys)?;
    run_jxa(&script).await
}

pub async fn scroll(x: i32, y: i32, clicks: i32) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
        return Err(CuError::InvalidInput(format!(
            "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
        )));
    }
    let script = build_scroll_jxa(x, y, clicks);
    run_jxa(&script).await
}

/// Builds a JXA script that moves the pointer to `(x, y)`.
#[must_use]
pub fn build_mouse_move_jxa(x: i32, y: i32, held_button: Option<ClickButton>) -> String {
    let (ev_type, cg_btn) = match held_button {
        Some(ClickButton::Left) => ("$.kCGEventLeftMouseDragged", "$.kCGMouseButtonLeft"),
        Some(ClickButton::Right) => ("$.kCGEventRightMouseDragged", "$.kCGMouseButtonRight"),
        Some(ClickButton::Middle) => ("$.kCGEventOtherMouseDragged", "$.kCGMouseButtonCenter"),
        None => ("$.kCGEventMouseMoved", "$.kCGMouseButtonLeft"),
    };
    format!(
        "ObjC.import('CoreGraphics');\n\
         const pt = {{ x: {x}, y: {y} }};\n\
         const ev = $.CGEventCreateMouseEvent(null, {ev_type}, pt, {cg_btn});\n\
         $.CGEventPost($.kCGHIDEventTap, ev);"
    )
}

/// Builds a JXA script that presses or releases a mouse button at `(x, y)`.
#[must_use]
pub fn build_mouse_button_jxa(x: i32, y: i32, button: ClickButton, down: bool) -> String {
    let (ev_type, cg_btn) = match (button, down) {
        (ClickButton::Left, true) => ("$.kCGEventLeftMouseDown", "$.kCGMouseButtonLeft"),
        (ClickButton::Left, false) => ("$.kCGEventLeftMouseUp", "$.kCGMouseButtonLeft"),
        (ClickButton::Right, true) => ("$.kCGEventRightMouseDown", "$.kCGMouseButtonRight"),
        (ClickButton::Right, false) => ("$.kCGEventRightMouseUp", "$.kCGMouseButtonRight"),
        (ClickButton::Middle, true) => ("$.kCGEventOtherMouseDown", "$.kCGMouseButtonCenter"),
        (ClickButton::Middle, false) => ("$.kCGEventOtherMouseUp", "$.kCGMouseButtonCenter"),
    };
    format!(
        "ObjC.import('CoreGraphics');\n\
         const pt = {{ x: {x}, y: {y} }};\n\
         const ev = $.CGEventCreateMouseEvent(null, {ev_type}, pt, {cg_btn});\n\
         $.CGEventSetIntegerValueField(ev, $.kCGMouseEventClickState, 1);\n\
         $.CGEventPost($.kCGHIDEventTap, ev);"
    )
}

pub async fn mouse_move(x: i32, y: i32, held_button: Option<ClickButton>) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    run_jxa(&build_mouse_move_jxa(x, y, held_button)).await
}

pub async fn mouse_move_rel(
    dx: i32,
    dy: i32,
    held_button: Option<ClickButton>,
) -> CuResult<ExecResult> {
    validate_coords(dx, dy)?;
    let (ev_type, cg_btn) = match held_button {
        Some(ClickButton::Left) => ("$.kCGEventLeftMouseDragged", "$.kCGMouseButtonLeft"),
        Some(ClickButton::Right) => ("$.kCGEventRightMouseDragged", "$.kCGMouseButtonRight"),
        Some(ClickButton::Middle) => ("$.kCGEventOtherMouseDragged", "$.kCGMouseButtonCenter"),
        None => ("$.kCGEventMouseMoved", "$.kCGMouseButtonLeft"),
    };
    let script = format!(
        "ObjC.import('CoreGraphics');\n\
         const cur = $.CGEventGetLocation($.CGEventCreate(null));\n\
         const pt = {{ x: cur.x + {dx}, y: cur.y + {dy} }};\n\
         const ev = $.CGEventCreateMouseEvent(null, {ev_type}, pt, {cg_btn});\n\
         $.CGEventSetIntegerValueField(ev, $.kCGMouseEventDeltaX, {dx});\n\
         $.CGEventSetIntegerValueField(ev, $.kCGMouseEventDeltaY, {dy});\n\
         $.CGEventPost($.kCGHIDEventTap, ev);"
    );
    run_jxa(&script).await
}

pub async fn mouse_down(x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    run_jxa(&build_mouse_button_jxa(x, y, button, true)).await
}

pub async fn mouse_up(x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    run_jxa(&build_mouse_button_jxa(x, y, button, false)).await
}

pub async fn key_down(key: &str) -> CuResult<ExecResult> {
    let code = validate_key(key)?;
    let script = format!(
        "ObjC.import('CoreGraphics');\n\
         const ev = $.CGEventCreateKeyboardEvent(null, {code}, true);\n\
         $.CGEventPost($.kCGHIDEventTap, ev);"
    );
    run_jxa(&script).await
}

pub async fn key_up(key: &str) -> CuResult<ExecResult> {
    let code = validate_key(key)?;
    let script = format!(
        "ObjC.import('CoreGraphics');\n\
         const ev = $.CGEventCreateKeyboardEvent(null, {code}, false);\n\
         $.CGEventPost($.kCGHIDEventTap, ev);"
    );
    run_jxa(&script).await
}

pub async fn set_clipboard(bytes: &[u8]) -> CuResult<()> {
    #[cfg(target_os = "macos")]
    {
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| CuError::Backend(format!("failed to spawn pbcopy: {e}")))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(bytes)
                .await
                .map_err(|e| CuError::Backend(format!("failed to write to pbcopy stdin: {e}")))?;
            drop(stdin);
        }

        let status = tokio::time::timeout(Duration::from_secs(2), child.wait())
            .await
            .map_err(|_| CuError::Backend("pbcopy timed out after 2s".into()))?
            .map_err(|e| CuError::Backend(format!("pbcopy wait failed: {e}")))?;

        if !status.success() {
            return Err(CuError::Backend(format!("pbcopy exited with {status}")));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bytes;
        Err(CuError::Backend("axp-cu-macos requires macOS".into()))
    }
}

pub async fn get_clipboard() -> Option<Vec<u8>> {
    #[cfg(target_os = "macos")]
    {
        let fut = Command::new("pbpaste").kill_on_drop(true).output();
        let out = tokio::time::timeout(Duration::from_secs(1), fut)
            .await
            .ok()?
            .ok()?;
        if out.status.success() {
            Some(out.stdout)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

async fn run_jxa(script: &str) -> CuResult<ExecResult> {
    #[cfg(target_os = "macos")]
    {
        run_jxa_macos(script).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = script;
        Err(CuError::Backend("axp-cu-macos requires macOS".into()))
    }
}

#[cfg(target_os = "macos")]
async fn run_jxa_macos(script: &str) -> CuResult<ExecResult> {
    use std::time::Duration;
    use tokio::process::Command;

    let fut = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", script])
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(15), fut)
        .await
        .map_err(|_| CuError::Backend("osascript input timed out after 15s".into()))?
        .map_err(|e| CuError::Backend(format!("failed to invoke osascript: {e}")))?;

    let returncode = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        return Err(CuError::Backend(format!(
            "osascript exited with {returncode}: {}",
            stderr.trim()
        )));
    }

    Ok(ExecResult {
        status: "ok".to_string(),
        output: stdout,
        error: stderr,
        returncode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_click_jxa_for_buttons_and_double_click() {
        let left = build_click_jxa(100, 200, ClickButton::Left, false);
        assert!(left.contains("ObjC.import('CoreGraphics')"));
        assert!(left.contains("{ x: 100, y: 200 }"));
        assert!(left.contains("kCGEventLeftMouseDown"));
        assert!(left.contains("kCGMouseButtonLeft"));
        assert!(left.contains("i <= 1"));

        let right_dbl = build_click_jxa(50, 75, ClickButton::Right, true);
        assert!(right_dbl.contains("kCGEventRightMouseDown"));
        assert!(right_dbl.contains("kCGMouseButtonRight"));
        assert!(right_dbl.contains("i <= 2"));

        let middle = build_click_jxa(10, 20, ClickButton::Middle, false);
        assert!(middle.contains("kCGEventOtherMouseDown"));
        assert!(middle.contains("kCGMouseButtonCenter"));
    }

    #[test]
    fn builds_type_jxa_with_safe_quote_and_newline_escaping() {
        let text = "say \"hi\", 'world' \\\nnext\tline";
        let script = build_type_jxa(text, true);
        assert!(script.contains("ObjC.import('CoreGraphics')"));
        assert!(script.contains(r#"const text = "say \"hi\", 'world' \\\nnext\tline";"#));
        assert!(script.contains("CGEventCreateKeyboardEvent(null, 36, true)"));

        let no_enter = build_type_jxa("plain", false);
        assert!(!no_enter.contains("CGEventCreateKeyboardEvent(null, 36"));
    }

    #[test]
    fn builds_hotkey_jxa_with_modifiers_and_keycodes() {
        let keys = vec![
            "cmd".to_string(),
            "shift".to_string(),
            "alt".to_string(),
            "ctrl".to_string(),
            "c".to_string(),
        ];
        let script = build_hotkey_jxa(&keys).expect("valid hotkey");
        assert!(script.contains("ObjC.import('CoreGraphics')"));
        assert!(script.contains("kCGEventFlagMaskCommand"));
        assert!(script.contains("kCGEventFlagMaskShift"));
        assert!(script.contains("kCGEventFlagMaskAlternate"));
        assert!(script.contains("kCGEventFlagMaskControl"));
        assert!(script.contains("CGEventCreateKeyboardEvent(null, 8, true)"));
        assert!(script.contains("CGEventCreateKeyboardEvent(null, 8, false)"));

        let aliases = vec![
            "Command".to_string(),
            "Option".to_string(),
            "Control".to_string(),
            "enter".to_string(),
        ];
        let alias_script = build_hotkey_jxa(&aliases).expect("valid aliases");
        assert!(alias_script.contains("kCGEventFlagMaskCommand"));
        assert!(alias_script.contains("kCGEventFlagMaskAlternate"));
        assert!(alias_script.contains("kCGEventFlagMaskControl"));
        assert!(alias_script.contains("CGEventCreateKeyboardEvent(null, 36, true)"));

        let meta_script =
            build_hotkey_jxa(&["meta".to_string(), " ".to_string()]).expect("meta+space");
        assert!(meta_script.contains("kCGEventFlagMaskCommand"));
        assert!(meta_script.contains("CGEventCreateKeyboardEvent(null, 49, true)"));

        let dup_script =
            build_hotkey_jxa(&["a".to_string(), "a".to_string()]).expect("duplicate keys");
        assert!(dup_script.contains("down_0"));
        assert!(dup_script.contains("down_1"));
        assert!(dup_script.contains("up_1"));
        assert!(dup_script.contains("up_0"));
    }

    #[test]
    fn rejects_invalid_hotkeys() {
        assert!(matches!(
            build_hotkey_jxa(&[]),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            build_hotkey_jxa(&["cmd".to_string()]),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            build_hotkey_jxa(&["cmd".to_string(), "nonexistent_key".to_string()]),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn builds_scroll_jxa() {
        let script = build_scroll_jxa(400, 300, -5);
        assert!(script.contains("ObjC.import('CoreGraphics')"));
        assert!(script.contains("{ x: 400, y: 300 }"));
        assert!(script.contains("kCGScrollEventUnitLine, 1, -5"));
    }

    #[test]
    fn chunks_utf16_ascii_multibyte_and_emoji_surrogate_pairs() {
        assert!(chunk_utf16_str("", 20).is_empty());
        assert!(chunk_utf16_str("abc", 0).is_empty());

        let ascii = "abcdefghijklmnopqrstuvwxyz";
        let ascii_chunks = chunk_utf16_str(ascii, 10);
        assert_eq!(ascii_chunks, vec!["abcdefghij", "klmnopqrst", "uvwxyz"]);

        let multibyte = "héllo 世界 café";
        let mb_chunks = chunk_utf16_str(multibyte, 5);
        assert_eq!(mb_chunks.concat(), multibyte);
        assert!(mb_chunks.iter().all(|c| c.encode_utf16().count() <= 5));

        // 19 ASCII units + 1 emoji (2 UTF-16 units) must split before the emoji so
        // no chunk exceeds 20 UTF-16 units and surrogate pairs stay intact.
        let boundary = format!("{}🚀✨", "a".repeat(19));
        let emoji_chunks = chunk_utf16_str(&boundary, 20);
        assert_eq!(emoji_chunks.len(), 2);
        assert_eq!(emoji_chunks[0], "a".repeat(19));
        assert_eq!(emoji_chunks[1], "🚀✨");
        assert!(emoji_chunks.iter().all(|c| c.encode_utf16().count() <= 20));
    }

    #[test]
    fn w3c_and_llm_key_parity_for_macos() {
        let keycode_cases = [
            ("ArrowUp", 126),
            ("arrowdown", 125),
            ("ArrowLeft", 123),
            ("ARROWRIGHT", 124),
            ("Up", 126),
            ("Down", 125),
            ("Left", 123),
            ("Right", 124),
            ("Enter", 36),
            ("Return", 36),
            ("Escape", 53),
            ("Esc", 53),
            ("Tab", 48),
            ("Backspace", 51),
            ("Delete", 117),
            ("Del", 117),
            ("Insert", 114),
            ("Ins", 114),
            ("Home", 115),
            ("End", 119),
            ("PageUp", 116),
            ("PageDown", 121),
            (" ", 49),
            ("Space", 49),
            ("Spacebar", 49),
            ("Control", 59),
            ("Ctrl", 59),
            ("Shift", 56),
            ("Alt", 58),
            ("AltGraph", 61),
            ("Meta", 55),
            ("Super", 55),
            ("Win", 55),
            ("Command", 55),
            ("Cmd", 55),
            ("OS", 55),
            ("primary", 55),
            ("CapsLock", 57),
            ("NumLock", 71),
            ("ScrollLock", 107),
            ("PrintScreen", 105),
            ("Pause", 113),
            ("ContextMenu", 110),
            ("Menu", 110),
            ("F1", 122),
            ("F12", 111),
        ];

        for (input, expected) in keycode_cases {
            assert_eq!(
                map_macos_keycode(input),
                Some(expected),
                "keycode mismatch for {input:?}"
            );
        }

        // primary maps to Command on macOS, while Control maps to Control
        let primary_copy = build_hotkey_jxa(&["primary".to_string(), "c".to_string()]).unwrap();
        assert!(primary_copy.contains("kCGEventFlagMaskCommand"));
        assert!(!primary_copy.contains("kCGEventFlagMaskControl"));

        let ctrl_copy = build_hotkey_jxa(&["Control".to_string(), "c".to_string()]).unwrap();
        assert!(ctrl_copy.contains("kCGEventFlagMaskControl"));

        let meta_space = build_hotkey_jxa(&["OS".to_string(), "Spacebar".to_string()]).unwrap();
        assert!(meta_space.contains("kCGEventFlagMaskCommand"));
        assert!(meta_space.contains("CGEventCreateKeyboardEvent(null, 49, true)"));

        let altgr_a = build_hotkey_jxa(&["AltGraph".to_string(), "a".to_string()]).unwrap();
        assert!(altgr_a.contains("kCGEventFlagMaskAlternate"));

        assert!(validate_hotkey(&["primary".to_string(), "ArrowUp".to_string()]).is_ok());
        assert!(validate_hotkey(&["ContextMenu".to_string()]).is_ok());
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn input_returns_backend_error_off_macos() {
        let err = click(10, 10, ClickButton::Left, false)
            .await
            .expect_err("click should fail off macOS");
        assert!(matches!(err, CuError::Backend(msg) if msg == "axp-cu-macos requires macOS"));
    }
}
