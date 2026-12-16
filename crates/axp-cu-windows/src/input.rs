use std::fmt::Write as _;

use axp_cu_core::{ClickButton, CuError, CuResult, ExecResult};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

#[cfg(not(target_os = "windows"))]
use crate::shell::WINDOWS_ONLY_ERROR;

const MAX_SCREEN_COORD: i32 = 32_767;
const PS_DPI_PREAMBLE: &str = "Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class AxpDpi { [DllImport(\"user32.dll\")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value); }' -ErrorAction SilentlyContinue | Out-Null\ntry { [void][AxpDpi]::SetProcessDpiAwarenessContext([IntPtr](-4)) } catch {}\n";
pub(crate) const MAX_SCROLL_CLICKS: u32 = 1_000;
const WHEEL_DELTA: i32 = 120;

#[cfg(target_os = "windows")]
const INPUT_TIMEOUT_SECS: u64 = 15;

const USER32_MOUSE_PREAMBLE: &str = concat!(
    "Add-Type -TypeDefinition @'\n",
    "using System;\n",
    "using System.Runtime.InteropServices;\n",
    "public static class AxpMouse {\n",
    "    [DllImport(\"user32.dll\")]\n",
    "    public static extern bool SetCursorPos(int X, int Y);\n",
    "    [DllImport(\"user32.dll\")]\n",
    "    public static extern void mouse_event(uint dwFlags, int dx, int dy, int dwData, UIntPtr dwExtraInfo);\n",
    "}\n",
    "'@\n",
);

pub(crate) fn validate_coords(x: i32, y: i32) -> CuResult<()> {
    if !(-32_768..=MAX_SCREEN_COORD).contains(&x) || !(-32_768..=MAX_SCREEN_COORD).contains(&y) {
        return Err(CuError::InvalidInput(format!(
            "coordinates ({x}, {y}) out of range [-32768, {MAX_SCREEN_COORD}]"
        )));
    }
    Ok(())
}

fn is_ps_single_quote(ch: char) -> bool {
    matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}')
}

/// Escapes single quotes (including Unicode curly single quotes recognized by PowerShell's lexer)
/// for embedding inside a PowerShell single-quoted string (`'...'`).
#[must_use]
pub fn escape_ps_single_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_ps_single_quote(ch) {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
    }
    out
}

/// Escapes special `System.Windows.Forms.SendKeys` characters (`+`, `^`, `%`, `~`, `(`, `)`, `{`, `}`, `[`, `]`)
/// and converts newlines/tabs into `{ENTER}` / `{TAB}`.
#[must_use]
pub fn escape_sendkeys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '+' | '^' | '%' | '~' | '(' | ')' | '{' | '}' | '[' | ']' => {
                out.push('{');
                out.push(ch);
                out.push('}');
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push_str("{ENTER}");
            }
            '\n' => out.push_str("{ENTER}"),
            '\t' => out.push_str("{TAB}"),
            other => out.push(other),
        }
    }
    out
}

/// Builds a PowerShell script that moves the cursor to `(x, y)` and performs a mouse click via `user32.dll`.
#[must_use]
pub fn build_click_ps(x: i32, y: i32, button: ClickButton, double: bool) -> String {
    let (down_flag, up_flag) = match button {
        ClickButton::Left => ("0x0002", "0x0004"),
        ClickButton::Right => ("0x0008", "0x0010"),
        ClickButton::Middle => ("0x0020", "0x0040"),
    };

    let mut script = String::from(USER32_MOUSE_PREAMBLE);
    let _ = writeln!(script, "[AxpMouse]::SetCursorPos({x}, {y}) | Out-Null");
    let clicks = if double { 2 } else { 1 };
    for i in 0..clicks {
        if i > 0 {
            script.push_str("Start-Sleep -Milliseconds 30\n");
        }
        let _ = writeln!(
            script,
            "[AxpMouse]::mouse_event({down_flag}, 0, 0, 0, [UIntPtr]::Zero)"
        );
        let _ = writeln!(
            script,
            "[AxpMouse]::mouse_event({up_flag}, 0, 0, 0, [UIntPtr]::Zero)"
        );
    }
    script
}

/// Builds a PowerShell script that types `text` using `System.Windows.Forms.SendKeys`.
#[must_use]
pub fn build_type_ps(text: &str, press_enter: bool) -> String {
    let mut payload = escape_sendkeys(text);
    if press_enter {
        payload.push_str("{ENTER}");
    }
    if payload
        .chars()
        .any(|c| matches!(c, '\u{2018}'..='\u{201B}') || c.is_control())
    {
        let b64 = STANDARD.encode(payload.as_bytes());
        return format!(
            "{PS_DPI_PREAMBLE}\
             Add-Type -AssemblyName System.Windows.Forms\n\
             $payload = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))\n\
             [System.Windows.Forms.SendKeys]::SendWait($payload)\n"
        );
    }
    let ps_literal = escape_ps_single_quoted(&payload);
    format!(
        "{PS_DPI_PREAMBLE}Add-Type -AssemblyName System.Windows.Forms\n[System.Windows.Forms.SendKeys]::SendWait('{ps_literal}')\n"
    )
}

fn map_sendkeys_token(key: &str) -> CuResult<(&'static str, Option<String>)> {
    if key == " " {
        return Ok(("", Some(" ".to_string())));
    }
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey key name must not be empty".to_string(),
        ));
    }

    let lower = trimmed.to_ascii_lowercase();
    let modifier = match lower.as_str() {
        "ctrl" | "control" | "lctrl" | "rctrl" => Some("^"),
        "alt" | "lalt" | "ralt" => Some("%"),
        "shift" | "lshift" | "rshift" => Some("+"),
        _ => None,
    };
    if let Some(m) = modifier {
        return Ok((m, None));
    }

    let named = match lower.as_str() {
        "enter" | "return" => Some("{ENTER}".to_string()),
        "tab" => Some("{TAB}".to_string()),
        "esc" | "escape" => Some("{ESC}".to_string()),
        "backspace" | "back" => Some("{BACKSPACE}".to_string()),
        "delete" | "del" => Some("{DELETE}".to_string()),
        "insert" | "ins" => Some("{INSERT}".to_string()),
        "home" => Some("{HOME}".to_string()),
        "end" => Some("{END}".to_string()),
        "pageup" | "page_up" | "pgup" => Some("{PGUP}".to_string()),
        "pagedown" | "page_down" | "pgdn" => Some("{PGDN}".to_string()),
        "up" => Some("{UP}".to_string()),
        "down" => Some("{DOWN}".to_string()),
        "left" => Some("{LEFT}".to_string()),
        "right" => Some("{RIGHT}".to_string()),
        "space" | "spacebar" => Some(" ".to_string()),
        "capslock" | "caps_lock" => Some("{CAPSLOCK}".to_string()),
        "numlock" | "num_lock" => Some("{NUMLOCK}".to_string()),
        "scrolllock" | "scroll_lock" => Some("{SCROLLLOCK}".to_string()),
        "printscreen" | "prtsc" | "print_screen" => Some("{PRTSC}".to_string()),
        "f1" => Some("{F1}".to_string()),
        "f2" => Some("{F2}".to_string()),
        "f3" => Some("{F3}".to_string()),
        "f4" => Some("{F4}".to_string()),
        "f5" => Some("{F5}".to_string()),
        "f6" => Some("{F6}".to_string()),
        "f7" => Some("{F7}".to_string()),
        "f8" => Some("{F8}".to_string()),
        "f9" => Some("{F9}".to_string()),
        "f10" => Some("{F10}".to_string()),
        "f11" => Some("{F11}".to_string()),
        "f12" => Some("{F12}".to_string()),
        "f13" => Some("{F13}".to_string()),
        "f14" => Some("{F14}".to_string()),
        "f15" => Some("{F15}".to_string()),
        "f16" => Some("{F16}".to_string()),
        _ => None,
    };
    if let Some(tok) = named {
        return Ok(("", Some(tok)));
    }

    if trimmed.chars().count() == 1 {
        let ch = trimmed.chars().next().unwrap_or(' ');
        if ch.is_ascii_graphic() {
            return Ok(("", Some(escape_sendkeys(trimmed))));
        }
    }

    Err(CuError::InvalidInput(format!(
        "unsupported Windows hotkey key: {key:?}"
    )))
}

/// Validates a hotkey key sequence before dispatching to native or PowerShell backends.
pub(crate) fn validate_hotkey_keys(keys: &[String]) -> CuResult<()> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut has_target = false;
    for key in keys {
        let (_, target) = map_sendkeys_token(key)?;
        if target.is_some() {
            has_target = true;
        }
    }

    if !has_target {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one non-modifier key".to_string(),
        ));
    }

    Ok(())
}

/// Builds a PowerShell `SendKeys` script for a hotkey combination (e.g. `["ctrl", "c"]`).
pub fn build_hotkey_ps(keys: &[String]) -> CuResult<String> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    let mut modifiers = String::new();
    let mut targets = Vec::new();
    for key in keys {
        let (mod_prefix, target) = map_sendkeys_token(key)?;
        if !mod_prefix.is_empty() {
            modifiers.push_str(mod_prefix);
        }
        if let Some(t) = target {
            targets.push(t);
        }
    }

    if targets.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one non-modifier key".to_string(),
        ));
    }

    let combo = if modifiers.is_empty() {
        targets.concat()
    } else if targets.len() == 1 {
        format!("{modifiers}{}", targets.concat())
    } else {
        format!("{modifiers}({})", targets.concat())
    };

    let ps_literal = escape_ps_single_quoted(&combo);
    Ok(format!(
        "{PS_DPI_PREAMBLE}Add-Type -AssemblyName System.Windows.Forms\n[System.Windows.Forms.SendKeys]::SendWait('{ps_literal}')\n"
    ))
}

/// Builds a PowerShell script that moves the cursor to `(x, y)` and scrolls the mouse wheel via `user32.dll`.
#[must_use]
pub fn build_scroll_ps(x: i32, y: i32, clicks: i32) -> String {
    let delta = clicks.saturating_mul(WHEEL_DELTA);
    let mut script = String::from(USER32_MOUSE_PREAMBLE);
    let _ = writeln!(script, "[AxpMouse]::SetCursorPos({x}, {y}) | Out-Null");
    if delta != 0 {
        let _ = writeln!(
            script,
            "[AxpMouse]::mouse_event(0x0800, 0, 0, {delta}, [UIntPtr]::Zero)"
        );
    }
    script
}

#[cfg(target_os = "windows")]
async fn run_input_script(script: String) -> CuResult<ExecResult> {
    crate::shell::run_powershell(&script, INPUT_TIMEOUT_SECS).await
}

/// Executes a mouse click at `(x, y)` on Windows.
pub async fn click(x: i32, y: i32, button: ClickButton, double: bool) -> CuResult<ExecResult> {
    validate_coords(x, y)?;

    #[cfg(target_os = "windows")]
    {
        run_input_script(build_click_ps(x, y, button, double)).await
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (button, double);
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

/// Types `text` on Windows, optionally pressing Enter afterward.
pub async fn type_text(text: &str, press_enter: bool) -> CuResult<ExecResult> {
    if text.contains('\0') {
        return Err(CuError::InvalidInput(
            "text must not contain NUL bytes".to_string(),
        ));
    }

    #[cfg(target_os = "windows")]
    {
        run_input_script(build_type_ps(text, press_enter)).await
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = press_enter;
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

/// Presses a keyboard shortcut combination on Windows.
pub async fn hotkey(keys: &[String]) -> CuResult<ExecResult> {
    let script = build_hotkey_ps(keys)?;

    #[cfg(target_os = "windows")]
    {
        run_input_script(script).await
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = script;
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

/// Scrolls the mouse wheel at `(x, y)` on Windows.
pub async fn scroll(x: i32, y: i32, clicks: i32) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
        return Err(CuError::InvalidInput(format!(
            "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
        )));
    }

    #[cfg(target_os = "windows")]
    {
        run_input_script(build_scroll_ps(x, y, clicks)).await
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_all_sendkeys_metacharacters() {
        assert_eq!(
            escape_sendkeys("+^%~(){}[]"),
            "{+}{^}{%}{~}{(}{)}{{}{}}{[}{]}"
        );
        assert_eq!(escape_sendkeys("a+b\r\nc\td"), "a{+}b{ENTER}c{TAB}d");
        assert_eq!(escape_sendkeys("plain 123"), "plain 123");
    }

    #[test]
    fn escapes_powershell_single_quotes() {
        assert_eq!(escape_ps_single_quoted("it's 'ok'"), "it''s ''ok''");
        assert_eq!(
            escape_ps_single_quoted("it\u{2019}s \u{2018}ok\u{201A}\u{201B}"),
            "it\u{2019}\u{2019}s \u{2018}\u{2018}ok\u{201A}\u{201A}\u{201B}\u{201B}"
        );
    }

    #[test]
    fn builds_click_scripts_with_user32_and_flags() {
        let left_single = build_click_ps(120, 340, ClickButton::Left, false);
        assert!(left_single.contains("user32.dll"));
        assert!(left_single.contains("SetCursorPos(120, 340)"));
        assert!(left_single.contains("mouse_event(0x0002, 0, 0, 0"));
        assert!(left_single.contains("mouse_event(0x0004, 0, 0, 0"));
        assert!(!left_single.contains("Start-Sleep"));

        let right_double = build_click_ps(50, 60, ClickButton::Right, true);
        assert_eq!(right_double.matches("0x0008").count(), 2);
        assert_eq!(right_double.matches("0x0010").count(), 2);
        assert!(right_double.contains("Start-Sleep -Milliseconds 30"));

        let middle = build_click_ps(10, 20, ClickButton::Middle, false);
        assert!(middle.contains("0x0020"));
        assert!(middle.contains("0x0040"));
    }

    #[test]
    fn builds_type_script_escaping_sendkeys_and_quotes() {
        let script = build_type_ps("echo 'hi'+[1]", true);
        assert!(script.contains("SendWait('echo ''hi''{+}{[}1{]}{ENTER}')"));

        let no_enter = build_type_ps("plain", false);
        assert!(no_enter.contains("SendWait('plain')"));

        let curly = build_type_ps("foo\u{2019}); Start-Process calc; #", false);
        assert!(curly.contains("FromBase64String("));
        assert!(!curly.contains("Start-Process"));
    }

    #[test]
    fn builds_hotkey_scripts_and_rejects_invalid_keys() {
        let copy = build_hotkey_ps(&["ctrl".into(), "c".into()]).expect("ctrl+c valid");
        assert!(copy.contains("SendWait('^c')"));

        let close = build_hotkey_ps(&["alt".into(), "F4".into()]).expect("alt+f4 valid");
        assert!(close.contains("SendWait('%{F4}')"));

        let plus = build_hotkey_ps(&["ctrl".into(), "+".into()]).expect("ctrl++ valid");
        assert!(plus.contains("SendWait('^{+}')"));

        assert!(matches!(
            build_hotkey_ps(&[]),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            build_hotkey_ps(&["ctrl".into()]),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            build_hotkey_ps(&["unknown_key".into()]),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn builds_scroll_script_with_wheel_delta() {
        let down = build_scroll_ps(300, 400, -3);
        assert!(down.contains("SetCursorPos(300, 400)"));
        assert!(down.contains("mouse_event(0x0800, 0, 0, -360"));

        let up = build_scroll_ps(10, 20, 2);
        assert!(up.contains("mouse_event(0x0800, 0, 0, 240"));
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn non_windows_input_returns_backend_error() {
        assert!(matches!(
            &click(10, 20, ClickButton::Left, false).await,
            Err(CuError::Backend(m)) if m == WINDOWS_ONLY_ERROR
        ));
        assert!(matches!(
            &type_text("hi", false).await,
            Err(CuError::Backend(m)) if m == WINDOWS_ONLY_ERROR
        ));
        assert!(matches!(
            &hotkey(&["ctrl".into(), "c".into()]).await,
            Err(CuError::Backend(m)) if m == WINDOWS_ONLY_ERROR
        ));
        assert!(matches!(
            &scroll(10, 20, 1).await,
            Err(CuError::Backend(m)) if m == WINDOWS_ONLY_ERROR
        ));
    }
}
