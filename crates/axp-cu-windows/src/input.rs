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

const USER32_KEY_PREAMBLE: &str = concat!(
    "Add-Type -TypeDefinition @'\n",
    "using System;\n",
    "using System.Runtime.InteropServices;\n",
    "public static class AxpKey {\n",
    "    [DllImport(\"user32.dll\")]\n",
    "    public static extern void keybd_event(byte bVk, byte bScan, uint dwFlags, UIntPtr dwExtraInfo);\n",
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

fn is_windows_modifier(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "ctrl"
            | "control"
            | "primary"
            | "lctrl"
            | "rctrl"
            | "ctrl_l"
            | "ctrl_r"
            | "control_l"
            | "control_r"
            | "alt"
            | "lalt"
            | "ralt"
            | "alt_l"
            | "alt_r"
            | "option"
            | "opt"
            | "altgr"
            | "altgraph"
            | "shift"
            | "lshift"
            | "rshift"
            | "shift_l"
            | "shift_r"
            | "win"
            | "windows"
            | "meta"
            | "super"
            | "cmd"
            | "command"
            | "os"
            | "super_l"
            | "super_r"
            | "meta_l"
            | "meta_r"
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
        "ctrl" | "control" | "primary" | "lctrl" | "rctrl" | "ctrl_l" | "ctrl_r" | "control_l"
        | "control_r" => Some("^"),
        "alt" | "lalt" | "ralt" | "alt_l" | "alt_r" | "option" | "opt" | "altgr" | "altgraph" => {
            Some("%")
        }
        "shift" | "lshift" | "rshift" | "shift_l" | "shift_r" => Some("+"),
        _ => None,
    };
    if let Some(m) = modifier {
        return Ok((m, None));
    }

    let named = match lower.as_str() {
        "enter" | "return" | "kp_enter" => Some("{ENTER}".to_string()),
        "tab" => Some("{TAB}".to_string()),
        "esc" | "escape" => Some("{ESC}".to_string()),
        "backspace" | "back" | "bs" => Some("{BACKSPACE}".to_string()),
        "delete" | "del" => Some("{DELETE}".to_string()),
        "insert" | "ins" => Some("{INSERT}".to_string()),
        "home" => Some("{HOME}".to_string()),
        "end" => Some("{END}".to_string()),
        "pageup" | "page_up" | "pgup" | "prior" => Some("{PGUP}".to_string()),
        "pagedown" | "page_down" | "pgdn" | "next" => Some("{PGDN}".to_string()),
        "up" | "arrowup" => Some("{UP}".to_string()),
        "down" | "arrowdown" => Some("{DOWN}".to_string()),
        "left" | "arrowleft" => Some("{LEFT}".to_string()),
        "right" | "arrowright" => Some("{RIGHT}".to_string()),
        "space" | "spacebar" => Some(" ".to_string()),
        "capslock" | "caps_lock" => Some("{CAPSLOCK}".to_string()),
        "numlock" | "num_lock" => Some("{NUMLOCK}".to_string()),
        "scrolllock" | "scroll_lock" => Some("{SCROLLLOCK}".to_string()),
        "printscreen" | "prtsc" | "print_screen" | "print" => Some("{PRTSC}".to_string()),
        "pause" | "break" => Some("{BREAK}".to_string()),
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
            if ch.is_ascii_uppercase() {
                let lower = ch.to_ascii_lowercase().to_string();
                return Ok(("", Some(escape_sendkeys(&lower))));
            }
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
        if key != " " && key.trim().is_empty() {
            return Err(CuError::InvalidInput(
                "hotkey key name must not be empty".to_string(),
            ));
        }
        if map_sendkeys_token(key).is_err() && map_windows_vk(key).is_err() {
            return Err(CuError::InvalidInput(format!(
                "unsupported Windows hotkey key: {key:?}"
            )));
        }
        if !is_windows_modifier(key) {
            has_target = true;
        }
    }

    if !has_target {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one non-modifier key".to_string(),
        ));
    }

    if keys.iter().any(|k| map_sendkeys_token(k).is_err()) {
        for key in keys {
            if map_windows_vk(key).is_err() {
                return Err(CuError::InvalidInput(format!(
                    "hotkey mixes keybd_event-only key with key unsupported by VK mapping: {key:?}"
                )));
            }
        }
    }

    Ok(())
}

/// Maps a key name to a Windows Virtual-Key code (`VK_*`).
pub(crate) fn map_windows_vk(key: &str) -> CuResult<u8> {
    if key == " " {
        return Ok(0x20);
    }
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "key name must not be empty".to_string(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "ctrl" | "control" | "primary" | "lctrl" | "ctrl_l" | "control_l" => 0xA2,
        "rctrl" | "ctrl_r" | "control_r" => 0xA3,
        "shift" | "lshift" | "shift_l" => 0xA0,
        "rshift" | "shift_r" => 0xA1,
        "alt" | "lalt" | "alt_l" | "option" | "opt" => 0xA4,
        "ralt" | "alt_r" | "altgr" | "altgraph" => 0xA5,
        "win" | "windows" | "meta" | "super" | "cmd" | "command" | "os" | "super_l" | "meta_l" => {
            0x5B
        }
        "super_r" | "meta_r" => 0x5C,
        "contextmenu" | "context_menu" | "menu" | "apps" => 0x5D,
        "enter" | "return" | "kp_enter" => 0x0D,
        "tab" => 0x09,
        "esc" | "escape" => 0x1B,
        "space" | "spacebar" => 0x20,
        "backspace" | "back" | "bs" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" | "ins" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "page_up" | "pgup" | "prior" => 0x21,
        "pagedown" | "page_down" | "pgdn" | "next" => 0x22,
        "left" | "arrowleft" => 0x25,
        "up" | "arrowup" => 0x26,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "capslock" | "caps_lock" => 0x14,
        "numlock" | "num_lock" => 0x90,
        "scrolllock" | "scroll_lock" => 0x91,
        "printscreen" | "prtsc" | "print_screen" | "print" => 0x2C,
        "pause" | "break" => 0x13,
        "f1" => 0x70,
        "f2" => 0x71,
        "f3" => 0x72,
        "f4" => 0x73,
        "f5" => 0x74,
        "f6" => 0x75,
        "f7" => 0x76,
        "f8" => 0x77,
        "f9" => 0x78,
        "f10" => 0x79,
        "f11" => 0x7A,
        "f12" => 0x7B,
        ";" | "semicolon" => 0xBA,
        "=" | "equal" | "equals" | "+" | "plus" => 0xBB,
        "," | "comma" => 0xBC,
        "-" | "minus" => 0xBD,
        "." | "period" => 0xBE,
        "/" | "slash" => 0xBF,
        "`" | "grave" | "backquote" => 0xC0,
        "[" | "bracketleft" => 0xDB,
        "\\" | "backslash" => 0xDC,
        "]" | "bracketright" => 0xDD,
        "'" | "quote" | "apostrophe" => 0xDE,
        _ => {
            let mut chars = trimmed.chars();
            if let (Some(ch), None) = (chars.next(), chars.next()) {
                match ch {
                    'a'..='z' | 'A'..='Z' => return Ok(ch.to_ascii_uppercase() as u8),
                    '0'..='9' => return Ok(ch as u8),
                    _ => {}
                }
            }
            return Err(CuError::InvalidInput(format!(
                "unsupported Windows key: {key:?}"
            )));
        }
    };
    Ok(vk)
}

/// Builds a PowerShell `SendKeys` (or `keybd_event` for `Win`/`Meta`/`ContextMenu`) script
/// for a hotkey combination (e.g. `["ctrl", "c"]`).
pub fn build_hotkey_ps(keys: &[String]) -> CuResult<String> {
    validate_hotkey_keys(keys)?;

    let mut modifiers = String::new();
    let mut targets = Vec::new();
    let mut all_sendkeys = true;
    for key in keys {
        match map_sendkeys_token(key) {
            Ok((mod_prefix, target)) => {
                if !mod_prefix.is_empty() {
                    modifiers.push_str(mod_prefix);
                }
                if let Some(t) = target {
                    targets.push(t);
                }
            }
            Err(_) => {
                all_sendkeys = false;
                break;
            }
        }
    }

    if all_sendkeys {
        let combo = if modifiers.is_empty() {
            targets.concat()
        } else if targets.len() == 1 {
            format!("{modifiers}{}", targets.concat())
        } else {
            format!("{modifiers}({})", targets.concat())
        };

        let ps_literal = escape_ps_single_quoted(&combo);
        return Ok(format!(
            "{PS_DPI_PREAMBLE}Add-Type -AssemblyName System.Windows.Forms\n[System.Windows.Forms.SendKeys]::SendWait('{ps_literal}')\n"
        ));
    }

    let mut vks = Vec::with_capacity(keys.len());
    for key in keys {
        vks.push(map_windows_vk(key)?);
    }
    let mut script = String::from(USER32_KEY_PREAMBLE);
    for &vk in &vks {
        let flags = if is_extended_vk(vk) { "0x0001" } else { "0" };
        let _ = writeln!(
            script,
            "[AxpKey]::keybd_event({vk}, 0, {flags}, [UIntPtr]::Zero)"
        );
    }
    for &vk in vks.iter().rev() {
        let flags = if is_extended_vk(vk) {
            "0x0003"
        } else {
            "0x0002"
        };
        let _ = writeln!(
            script,
            "[AxpKey]::keybd_event({vk}, 0, {flags}, [UIntPtr]::Zero)"
        );
    }
    Ok(script)
}

const fn is_extended_vk(vk: u8) -> bool {
    matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D
    )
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

fn mouse_flags(button: ClickButton) -> (&'static str, &'static str) {
    match button {
        ClickButton::Left => ("0x0002", "0x0004"),
        ClickButton::Right => ("0x0008", "0x0010"),
        ClickButton::Middle => ("0x0020", "0x0040"),
    }
}

/// Builds a PowerShell script to move the cursor to `(x, y)`.
#[must_use]
pub fn build_mouse_move_ps(x: i32, y: i32) -> String {
    format!("{USER32_MOUSE_PREAMBLE}[AxpMouse]::SetCursorPos({x}, {y}) | Out-Null\n")
}

/// Builds a PowerShell script for relative mouse motion `(dx, dy)`.
#[must_use]
pub fn build_mouse_move_rel_ps(dx: i32, dy: i32) -> String {
    format!(
        "{USER32_MOUSE_PREAMBLE}[AxpMouse]::mouse_event(0x0001, {dx}, {dy}, 0, [UIntPtr]::Zero)\n"
    )
}

/// Builds a PowerShell script to move to `(x, y)` and press or release `button`.
#[must_use]
pub fn build_mouse_button_ps(x: i32, y: i32, button: ClickButton, down: bool) -> String {
    let (down_flag, up_flag) = mouse_flags(button);
    let flag = if down { down_flag } else { up_flag };
    format!(
        "{USER32_MOUSE_PREAMBLE}\
         [AxpMouse]::SetCursorPos({x}, {y}) | Out-Null\n\
         [AxpMouse]::mouse_event({flag}, 0, 0, 0, [UIntPtr]::Zero)\n"
    )
}

/// Builds a PowerShell script to release `button` at the current cursor position.
#[must_use]
pub fn build_mouse_up_current_ps(button: ClickButton) -> String {
    let (_, up_flag) = mouse_flags(button);
    format!("{USER32_MOUSE_PREAMBLE}[AxpMouse]::mouse_event({up_flag}, 0, 0, 0, [UIntPtr]::Zero)\n")
}

/// Builds a PowerShell script to press or release a key via `keybd_event`.
pub fn build_key_ps(key: &str, down: bool) -> CuResult<String> {
    let vk = map_windows_vk(key)?;
    let flags = match (down, is_extended_vk(vk)) {
        (true, true) => "0x0001",
        (true, false) => "0",
        (false, true) => "0x0003",
        (false, false) => "0x0002",
    };
    Ok(format!(
        "{USER32_KEY_PREAMBLE}[AxpKey]::keybd_event({vk}, 0, {flags}, [UIntPtr]::Zero)\n"
    ))
}

/// Builds a PowerShell script that sets the clipboard, checks that it holds `text`, and pastes it.
///
/// Any failure before the paste ends the script with an error: pasting anyway would insert, and
/// with `press_enter` send, whatever the clipboard held before.
///
/// Clipboard managers open the clipboard right after every change. While one has it open, reading
/// it back finds nothing and a paste is lost, so the check is repeated and the paste waits a moment.
///
/// Empty text leaves the clipboard alone: there is nothing to paste, and an empty clipboard cannot
/// be told from a busy one.
#[must_use]
pub fn build_clipboard_type_ps(text: &str, press_enter: bool, restore_clipboard: bool) -> String {
    if text.is_empty() {
        return build_type_ps(text, press_enter);
    }
    let b64 = STANDARD.encode(text.as_bytes());
    let mut script = format!(
        "{PS_DPI_PREAMBLE}\
         $ErrorActionPreference = 'Stop'\n\
         Add-Type -AssemblyName System.Windows.Forms\n\
         $prev = $null\n"
    );
    if restore_clipboard {
        script.push_str("try { $prev = Get-Clipboard -Raw } catch {}\n");
    }
    let _ = writeln!(
        script,
        "$payload = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{b64}'))\n\
         try {{\n\
         $written = $false\n\
         $ok = $false\n\
         $until = (Get-Date).AddSeconds(2)\n\
         while (-not $ok -and (Get-Date) -lt $until) {{\n\
         try {{\n\
         if (-not $written) {{ Set-Clipboard -Value $payload; $written = $true }}\n\
         $ok = [string](Get-Clipboard -Raw) -ceq $payload\n\
         }} catch {{}}\n\
         if (-not $ok) {{ Start-Sleep -Milliseconds 50 }}\n\
         }}\n\
         if (-not $ok) {{ throw 'the clipboard does not hold the text' }}\n\
         Start-Sleep -Milliseconds 300\n\
         [System.Windows.Forms.SendKeys]::SendWait('^v')"
    );
    if press_enter {
        script.push_str("[System.Windows.Forms.SendKeys]::SendWait('{ENTER}')\n");
    }
    // The program needs time to read the clipboard before the old content returns.
    // A failed restore is not reported: the text is already typed, and a retry would repeat it.
    script.push_str(
        "if ($null -ne $prev) { Start-Sleep -Milliseconds 1000 }\n\
         } finally {\n\
         if ($null -ne $prev) { try { Set-Clipboard -Value $prev } catch {} }\n\
         }\n",
    );
    script
}

pub async fn mouse_move(x: i32, y: i32) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    #[cfg(target_os = "windows")]
    {
        run_input_script(build_mouse_move_ps(x, y)).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

pub async fn mouse_move_rel(dx: i32, dy: i32) -> CuResult<ExecResult> {
    validate_coords(dx, dy)?;
    #[cfg(target_os = "windows")]
    {
        run_input_script(build_mouse_move_rel_ps(dx, dy)).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

pub async fn mouse_down(x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    #[cfg(target_os = "windows")]
    {
        run_input_script(build_mouse_button_ps(x, y, button, true)).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = button;
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

pub async fn mouse_up(x: i32, y: i32, button: ClickButton) -> CuResult<ExecResult> {
    validate_coords(x, y)?;
    #[cfg(target_os = "windows")]
    {
        run_input_script(build_mouse_button_ps(x, y, button, false)).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = button;
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

pub async fn mouse_up_current(button: ClickButton) -> CuResult<ExecResult> {
    #[cfg(target_os = "windows")]
    {
        run_input_script(build_mouse_up_current_ps(button)).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = button;
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

pub async fn key_down(key: &str) -> CuResult<ExecResult> {
    let script = build_key_ps(key, true)?;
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

pub async fn key_up(key: &str) -> CuResult<ExecResult> {
    let script = build_key_ps(key, false)?;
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

pub async fn type_text_clipboard(
    text: &str,
    press_enter: bool,
    restore_clipboard: bool,
) -> CuResult<ExecResult> {
    if text.contains('\0') {
        return Err(CuError::InvalidInput(
            "text must not contain NUL bytes".to_string(),
        ));
    }
    #[cfg(target_os = "windows")]
    {
        let res = run_input_script(build_clipboard_type_ps(
            text,
            press_enter,
            restore_clipboard,
        ))
        .await?;
        if res.returncode != 0 {
            return Err(CuError::Backend(format!(
                "typing through the clipboard failed (rc={}): {}",
                res.returncode,
                res.error.trim()
            )));
        }
        Ok(res)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (press_enter, restore_clipboard);
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

/// Builds a PowerShell script that reads the clipboard as raw UTF-8 and prints base64 to stdout.
#[must_use]
pub fn build_read_clipboard_ps() -> String {
    "$val = Get-Clipboard -Raw\nif (-not [string]::IsNullOrEmpty($val)) { [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($val)) }".to_string()
}

/// Builds a PowerShell script that writes UTF-8 text to the clipboard via base64.
#[must_use]
pub fn build_write_clipboard_ps(text: &str) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    format!(
        "$payload = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}'))\nSet-Clipboard -Value $payload"
    )
}

/// Reads the Windows system clipboard as UTF-8 text.
pub async fn read_clipboard() -> CuResult<Option<String>> {
    #[cfg(target_os = "windows")]
    {
        let script = build_read_clipboard_ps();
        let encoded = crate::shell::encode_utf16le_base64(&script);
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(INPUT_TIMEOUT_SECS),
            crate::shell::powershell_command()
                .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| CuError::Backend("Windows clipboard read timed out".to_string()))?
        .map_err(|e| CuError::Backend(format!("failed to spawn powershell: {e}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(CuError::Backend(format!(
                "PowerShell clipboard read failed: {}",
                stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let bytes = STANDARD
            .decode(trimmed)
            .map_err(|e| CuError::Backend(format!("invalid clipboard base64: {e}")))?;
        if bytes.is_empty() {
            Ok(None)
        } else {
            Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

/// Writes UTF-8 text to the Windows system clipboard.
pub async fn write_clipboard(text: &str) -> CuResult<()> {
    if text.contains('\0') {
        return Err(CuError::InvalidInput(
            "clipboard text must not contain NUL bytes".to_string(),
        ));
    }
    #[cfg(target_os = "windows")]
    {
        let res = run_input_script(build_write_clipboard_ps(text)).await?;
        if res.returncode != 0 {
            return Err(CuError::Backend(format!(
                "Windows clipboard write failed (rc={}): {}",
                res.returncode,
                if !res.error.is_empty() {
                    &res.error
                } else {
                    &res.output
                }
            )));
        }
        Ok(())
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

    #[test]
    fn builds_relative_move_key_hold_and_clipboard_scripts() {
        let rel = build_mouse_move_rel_ps(-20, 35);
        assert!(rel.contains("mouse_event(0x0001, -20, 35, 0"));

        let down = build_key_ps("shift", true).unwrap();
        assert!(down.contains("keybd_event(160, 0, 0"));
        let up = build_key_ps("shift", false).unwrap();
        assert!(up.contains("keybd_event(160, 0, 0x0002"));

        let clip = build_clipboard_type_ps("héllo 🚀", true, true);
        assert!(clip.contains("Set-Clipboard"));
        assert!(clip.contains("Get-Clipboard"));
        assert!(clip.contains("SendWait('^v')"));
        assert!(clip.contains("SendWait('{ENTER}')"));
    }

    #[test]
    fn w3c_and_llm_key_parity_for_windows() {
        let vk_cases = [
            ("ArrowUp", 0x26),
            ("arrowdown", 0x28),
            ("ArrowLeft", 0x25),
            ("ARROWRIGHT", 0x27),
            ("Up", 0x26),
            ("Down", 0x28),
            ("Left", 0x25),
            ("Right", 0x27),
            ("Enter", 0x0D),
            ("Return", 0x0D),
            ("Escape", 0x1B),
            ("Esc", 0x1B),
            ("Tab", 0x09),
            ("Backspace", 0x08),
            ("Delete", 0x2E),
            ("Del", 0x2E),
            ("Insert", 0x2D),
            ("Ins", 0x2D),
            ("Home", 0x24),
            ("End", 0x23),
            ("PageUp", 0x21),
            ("PageDown", 0x22),
            (" ", 0x20),
            ("Space", 0x20),
            ("Spacebar", 0x20),
            ("Control", 0xA2),
            ("Ctrl", 0xA2),
            ("primary", 0xA2),
            ("Shift", 0xA0),
            ("Alt", 0xA4),
            ("AltGraph", 0xA5),
            ("Meta", 0x5B),
            ("Super", 0x5B),
            ("Win", 0x5B),
            ("Command", 0x5B),
            ("Cmd", 0x5B),
            ("OS", 0x5B),
            ("CapsLock", 0x14),
            ("NumLock", 0x90),
            ("ScrollLock", 0x91),
            ("PrintScreen", 0x2C),
            ("Pause", 0x13),
            ("ContextMenu", 0x5D),
            ("Menu", 0x5D),
            ("F1", 0x70),
            ("F12", 0x7B),
        ];

        for (input, expected_vk) in vk_cases {
            assert_eq!(
                map_windows_vk(input).unwrap(),
                expected_vk,
                "VK mismatch for {input:?}"
            );
        }

        // SendKeys hotkeys + primary -> Control (^)
        assert!(
            build_hotkey_ps(&["primary".into(), "c".into()])
                .unwrap()
                .contains("SendWait('^c')")
        );
        assert!(
            build_hotkey_ps(&["Control".into(), "ArrowUp".into()])
                .unwrap()
                .contains("SendWait('^{UP}')")
        );
        assert!(
            build_hotkey_ps(&["Escape".into()])
                .unwrap()
                .contains("SendWait('{ESC}')")
        );
        assert!(
            build_hotkey_ps(&["Spacebar".into()])
                .unwrap()
                .contains("SendWait(' ')")
        );
        assert!(
            build_hotkey_ps(&[" ".into()])
                .unwrap()
                .contains("SendWait(' ')")
        );
        assert!(
            build_hotkey_ps(&["PageUp".into()])
                .unwrap()
                .contains("SendWait('{PGUP}')")
        );
        assert!(
            build_hotkey_ps(&["PageDown".into()])
                .unwrap()
                .contains("SendWait('{PGDN}')")
        );

        // Meta/Win/OS and ContextMenu fall back to keybd_event via VK codes (with extended-key flags)
        let meta_r = build_hotkey_ps(&["Meta".into(), "r".into()]).unwrap();
        assert!(meta_r.contains("keybd_event(91, 0, 0x0001"));
        assert!(meta_r.contains("keybd_event(82, 0, 0"));
        assert!(meta_r.contains("keybd_event(91, 0, 0x0003"));

        let ctx = build_hotkey_ps(&["ContextMenu".into()]).unwrap();
        assert!(ctx.contains("keybd_event(93, 0, 0x0001"));
        assert!(ctx.contains("keybd_event(93, 0, 0x0003"));

        assert!(validate_hotkey_keys(&["Meta".into()]).is_err());
        assert!(validate_hotkey_keys(&["OS".into()]).is_err());
        assert!(validate_hotkey_keys(&["primary".into()]).is_err());
        assert!(validate_hotkey_keys(&["ContextMenu".into()]).is_ok());

        // Uppercase single ASCII letter in SendKeys is lowercased so Shift is not added
        assert!(
            build_hotkey_ps(&["ctrl".into(), "C".into()])
                .unwrap()
                .contains("SendWait('^c')")
        );

        // Mixed hotkey combining keybd_event-only key with key unsupported by VK mapping is rejected
        assert!(validate_hotkey_keys(&["win".into(), "nonexistent_key".into()]).is_err());

        // Extended keys use KEYEVENTF_EXTENDEDKEY (0x0001) on down and 0x0003 on up
        let arrow_down = build_key_ps("ArrowUp", true).unwrap();
        assert!(arrow_down.contains("keybd_event(38, 0, 0x0001"));
        let arrow_up = build_key_ps("ArrowUp", false).unwrap();
        assert!(arrow_up.contains("keybd_event(38, 0, 0x0003"));
    }

    #[test]
    fn clipboard_typing_stops_before_pasting_when_the_clipboard_is_busy() {
        let script = build_clipboard_type_ps("h\u{e9}llo", true, false);
        let stop = script
            .find("$ErrorActionPreference = 'Stop'")
            .expect("errors must stop the script");
        let set = script.find("Set-Clipboard").expect("sets the clipboard");
        let check = script.find("-ceq $payload").expect("reads it back");
        let paste = script.find("'^v'").expect("pastes");
        let enter = script.find("{ENTER}").expect("presses Enter");
        let give_up = script.find("if (-not $ok) { throw").expect("gives up");
        assert!(stop < set && set < check && check < give_up);
        assert!(give_up < paste && paste < enter);
    }

    #[test]
    fn clipboard_typing_of_empty_text_leaves_the_clipboard_alone() {
        for restore in [false, true] {
            let script = build_clipboard_type_ps("", true, restore);
            assert!(!script.contains("Clipboard"), "{script}");
            assert!(!script.contains("^v"), "{script}");
            assert!(script.contains("SendWait('{ENTER}')"), "{script}");
            assert!(!build_clipboard_type_ps("", false, restore).contains("{ENTER}"));
        }
    }

    #[test]
    fn builds_clipboard_powershell_scripts() {
        let read_ps = build_read_clipboard_ps();
        assert!(read_ps.contains("Get-Clipboard -Raw"));
        assert!(read_ps.contains("ToBase64String"));

        let write_ps = build_write_clipboard_ps("hello 🌍");
        let expected_b64 = STANDARD.encode("hello 🌍".as_bytes());
        assert!(write_ps.contains(&expected_b64));
        assert!(write_ps.contains("Set-Clipboard -Value $payload"));
    }

    #[tokio::test]
    async fn write_clipboard_rejects_nul_bytes() {
        let err = write_clipboard("bad\0text").await.unwrap_err();
        assert!(matches!(err, CuError::InvalidInput(_)));
    }
}
