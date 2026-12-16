use std::process::Stdio;
use std::time::Duration;

use axp_cu_core::{ClickButton, CuError, CuResult, ExecResult};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::capture::DisplayServer;

/// Maximum valid screen coordinate on either axis.
pub const MAX_SCREEN_COORD: i32 = 32_767;
/// Maximum absolute scroll click count per action.
pub const MAX_SCROLL_CLICKS: u32 = 1_000;

const INPUT_TIMEOUT: Duration = Duration::from_secs(15);

/// Returns the CLI tool name used for input injection on `session`.
#[must_use]
pub const fn input_tool(session: DisplayServer) -> &'static str {
    match session {
        DisplayServer::Wayland => "ydotool",
        DisplayServer::X11 => "xdotool",
    }
}

/// Validates that `(x, y)` lies within `-32_768..=32_767`.
pub fn validate_coords(x: i32, y: i32) -> CuResult<()> {
    if !(-32_768..=MAX_SCREEN_COORD).contains(&x) || !(-32_768..=MAX_SCREEN_COORD).contains(&y) {
        return Err(CuError::InvalidInput(format!(
            "coordinates ({x}, {y}) out of range [-32768, {MAX_SCREEN_COORD}]"
        )));
    }
    Ok(())
}

/// Normalizes a human-friendly key name into an X11 keysym (e.g. `"ctrl"` -> `"Control_L"`).
pub fn normalize_x11_key(key: &str) -> CuResult<String> {
    if key == " " {
        return Ok("space".to_string());
    }
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "key name must not be empty".to_string(),
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CuError::InvalidInput(format!(
            "invalid key name containing whitespace or control character: {key:?}"
        )));
    }

    let mapped = match trimmed.to_ascii_lowercase().as_str() {
        "ctrl" | "control" | "primary" | "lctrl" | "ctrl_l" | "control_l" => "Control_L",
        "rctrl" | "ctrl_r" | "control_r" => "Control_R",
        "alt" | "lalt" | "alt_l" | "option" | "opt" => "Alt_L",
        "ralt" | "alt_r" | "altgr" | "altgraph" | "iso_level3_shift" => "Alt_R",
        "shift" | "lshift" | "shift_l" => "Shift_L",
        "rshift" | "shift_r" => "Shift_R",
        "super" | "win" | "windows" | "meta" | "cmd" | "command" | "os" | "super_l" | "meta_l" => {
            "Super_L"
        }
        "super_r" | "meta_r" => "Super_R",
        "enter" | "return" | "kp_enter" => "Return",
        "esc" | "escape" => "Escape",
        "tab" => "Tab",
        "space" | "spacebar" => "space",
        "backspace" | "bs" | "back" => "BackSpace",
        "del" | "delete" => "Delete",
        "ins" | "insert" => "Insert",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" | "pgup" | "prior" => "Prior",
        "pagedown" | "page_down" | "pgdn" | "next" => "Next",
        "up" | "arrowup" => "Up",
        "down" | "arrowdown" => "Down",
        "left" | "arrowleft" => "Left",
        "right" | "arrowright" => "Right",
        "capslock" | "caps_lock" => "Caps_Lock",
        "numlock" | "num_lock" => "Num_Lock",
        "scrolllock" | "scroll_lock" => "Scroll_Lock",
        "print" | "printscreen" | "print_screen" | "prtsc" | "sysrq" => "Print",
        "pause" | "break" => "Pause",
        "menu" | "contextmenu" | "context_menu" | "apps" => "Menu",
        "f1" => "F1",
        "f2" => "F2",
        "f3" => "F3",
        "f4" => "F4",
        "f5" => "F5",
        "f6" => "F6",
        "f7" => "F7",
        "f8" => "F8",
        "f9" => "F9",
        "f10" => "F10",
        "f11" => "F11",
        "f12" => "F12",
        "-" => "minus",
        "=" | "equals" => "equal",
        "+" => "plus",
        "[" => "bracketleft",
        "]" => "bracketright",
        "\\" => "backslash",
        ";" => "semicolon",
        "'" | "quote" => "apostrophe",
        "," => "comma",
        "." => "period",
        "/" => "slash",
        "`" | "backquote" => "grave",
        _ => {
            if trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Ok(trimmed.to_string());
            }
            return Err(CuError::InvalidInput(format!(
                "unsupported key name: {key:?}"
            )));
        }
    };

    Ok(mapped.to_string())
}

/// Maps a key name to its Linux evdev keycode for `ydotool`.
pub fn key_to_evdev_code(key: &str) -> CuResult<u16> {
    let normalized = normalize_x11_key(key)?;
    let code = match normalized.as_str() {
        "Escape" => 1,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "minus" => 12,
        "equal" => 13,
        "BackSpace" => 14,
        "Tab" => 15,
        "bracketleft" => 26,
        "bracketright" => 27,
        "Return" => 28,
        "Control_L" => 29,
        "semicolon" => 39,
        "apostrophe" => 40,
        "grave" => 41,
        "Shift_L" => 42,
        "backslash" => 43,
        "comma" => 51,
        "period" => 52,
        "slash" => 53,
        "Shift_R" => 54,
        "Alt_L" => 56,
        "space" => 57,
        "Caps_Lock" => 58,
        "F1" => 59,
        "F2" => 60,
        "F3" => 61,
        "F4" => 62,
        "F5" => 63,
        "F6" => 64,
        "F7" => 65,
        "F8" => 66,
        "F9" => 67,
        "F10" => 68,
        "Num_Lock" => 69,
        "Scroll_Lock" => 70,
        "F11" => 87,
        "F12" => 88,
        "Control_R" => 97,
        "Print" => 99,
        "Alt_R" => 100,
        "Home" => 102,
        "Up" => 103,
        "Prior" => 104,
        "Left" => 105,
        "Right" => 106,
        "End" => 107,
        "Down" => 108,
        "Next" => 109,
        "Insert" => 110,
        "Delete" => 111,
        "Pause" => 119,
        "Super_L" => 125,
        "Super_R" => 126,
        "Menu" => 139,
        other if other.len() == 1 => {
            let Some(ch) = other.as_bytes().first().map(u8::to_ascii_lowercase) else {
                return Err(CuError::InvalidInput(format!(
                    "unsupported key for ydotool: {key:?}"
                )));
            };
            match ch {
                b'q' => 16,
                b'w' => 17,
                b'e' => 18,
                b'r' => 19,
                b't' => 20,
                b'y' => 21,
                b'u' => 22,
                b'i' => 23,
                b'o' => 24,
                b'p' => 25,
                b'a' => 30,
                b's' => 31,
                b'd' => 32,
                b'f' => 33,
                b'g' => 34,
                b'h' => 35,
                b'j' => 36,
                b'k' => 37,
                b'l' => 38,
                b'z' => 44,
                b'x' => 45,
                b'c' => 46,
                b'v' => 47,
                b'b' => 48,
                b'n' => 49,
                b'm' => 50,
                _ => {
                    return Err(CuError::InvalidInput(format!(
                        "unsupported key for ydotool: {key:?}"
                    )));
                }
            }
        }
        _ => {
            return Err(CuError::InvalidInput(format!(
                "unsupported key for ydotool: {key:?}"
            )));
        }
    };
    Ok(code)
}

/// Builds argument vectors for `xdotool` (X11) or `ydotool` (Wayland) to click at `(x, y)`.
pub fn build_click_args(
    session: DisplayServer,
    x: i32,
    y: i32,
    button: ClickButton,
    double: bool,
) -> CuResult<Vec<Vec<String>>> {
    validate_coords(x, y)?;
    let xs = x.to_string();
    let ys = y.to_string();

    match session {
        DisplayServer::X11 => {
            let btn = match button {
                ClickButton::Left => "1",
                ClickButton::Middle => "2",
                ClickButton::Right => "3",
            };
            let mut args = vec![
                "mousemove".to_string(),
                "--sync".to_string(),
                xs,
                ys,
                "click".to_string(),
            ];
            if double {
                args.push("--repeat".to_string());
                args.push("2".to_string());
                args.push("--delay".to_string());
                args.push("50".to_string());
            }
            args.push(btn.to_string());
            Ok(vec![args])
        }
        DisplayServer::Wayland => {
            let btn = match button {
                ClickButton::Left => "0xC0",
                ClickButton::Right => "0xC1",
                ClickButton::Middle => "0xC2",
            };
            let move_args = vec![
                "mousemove".to_string(),
                "--absolute".to_string(),
                "-x".to_string(),
                xs,
                "-y".to_string(),
                ys,
            ];
            let mut click_args = vec!["click".to_string()];
            if double {
                click_args.push("--repeat".to_string());
                click_args.push("2".to_string());
                click_args.push("--next-delay".to_string());
                click_args.push("50".to_string());
            }
            click_args.push(btn.to_string());
            Ok(vec![move_args, click_args])
        }
    }
}

/// Builds argument vectors for `xdotool` (X11) or `ydotool` (Wayland) to type `text`.
pub fn build_type_args(
    session: DisplayServer,
    text: &str,
    press_enter: bool,
) -> CuResult<Vec<Vec<String>>> {
    build_type_args_with_modifiers(session, text, press_enter, true)
}

/// Builds argument vectors for typing `text`, optionally omitting `--clearmodifiers`.
pub fn build_type_args_with_modifiers(
    session: DisplayServer,
    text: &str,
    press_enter: bool,
    clear_modifiers: bool,
) -> CuResult<Vec<Vec<String>>> {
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

    match session {
        DisplayServer::X11 => {
            let mut type_cmd = vec!["type".to_string()];
            if clear_modifiers {
                type_cmd.push("--clearmodifiers".to_string());
            }
            type_cmd.extend([
                "--delay".to_string(),
                "12".to_string(),
                "--".to_string(),
                text.to_string(),
            ]);
            let mut cmds = vec![type_cmd];
            if press_enter {
                let mut enter_cmd = vec!["key".to_string()];
                if clear_modifiers {
                    enter_cmd.push("--clearmodifiers".to_string());
                }
                enter_cmd.push("Return".to_string());
                cmds.push(enter_cmd);
            }
            Ok(cmds)
        }
        DisplayServer::Wayland => {
            let mut cmds = vec![vec!["type".to_string(), "--".to_string(), text.to_string()]];
            if press_enter {
                cmds.push(vec![
                    "key".to_string(),
                    "28:1".to_string(),
                    "28:0".to_string(),
                ]);
            }
            Ok(cmds)
        }
    }
}

/// Builds argument vectors for `xdotool` (X11) or `ydotool` (Wayland) to press a key chord.
pub fn build_hotkey_args(session: DisplayServer, keys: &[String]) -> CuResult<Vec<Vec<String>>> {
    build_hotkey_args_with_modifiers(session, keys, true)
}

/// Builds argument vectors for pressing a key chord, optionally omitting `--clearmodifiers`.
pub fn build_hotkey_args_with_modifiers(
    session: DisplayServer,
    keys: &[String],
    clear_modifiers: bool,
) -> CuResult<Vec<Vec<String>>> {
    if keys.is_empty() {
        return Err(CuError::InvalidInput(
            "hotkey requires at least one key".to_string(),
        ));
    }

    match session {
        DisplayServer::X11 => {
            let mut normalized = Vec::with_capacity(keys.len());
            for key in keys {
                normalized.push(normalize_x11_key(key)?);
            }
            let mut cmd = vec!["key".to_string()];
            if clear_modifiers {
                cmd.push("--clearmodifiers".to_string());
            }
            cmd.push(normalized.join("+"));
            Ok(vec![cmd])
        }
        DisplayServer::Wayland => {
            let mut codes = Vec::with_capacity(keys.len());
            for key in keys {
                codes.push(key_to_evdev_code(key)?);
            }
            let mut args = Vec::with_capacity(1 + codes.len() * 2);
            args.push("key".to_string());
            for &code in &codes {
                args.push(format!("{code}:1"));
            }
            for &code in codes.iter().rev() {
                args.push(format!("{code}:0"));
            }
            Ok(vec![args])
        }
    }
}

fn xdotool_button_str(button: ClickButton) -> &'static str {
    match button {
        ClickButton::Left => "1",
        ClickButton::Middle => "2",
        ClickButton::Right => "3",
    }
}

fn ydotool_button_hex(button: ClickButton, down: bool) -> &'static str {
    match (button, down) {
        (ClickButton::Left, true) => "0x40",
        (ClickButton::Right, true) => "0x41",
        (ClickButton::Middle, true) => "0x42",
        (ClickButton::Left, false) => "0x80",
        (ClickButton::Right, false) => "0x81",
        (ClickButton::Middle, false) => "0x82",
    }
}

/// Builds argument vectors to move the pointer to absolute `(x, y)`.
pub fn build_mouse_move_args(session: DisplayServer, x: i32, y: i32) -> CuResult<Vec<Vec<String>>> {
    validate_coords(x, y)?;
    let xs = x.to_string();
    let ys = y.to_string();
    Ok(match session {
        DisplayServer::X11 => vec![vec!["mousemove".into(), "--sync".into(), xs, ys]],
        DisplayServer::Wayland => vec![vec![
            "mousemove".into(),
            "--absolute".into(),
            "-x".into(),
            xs,
            "-y".into(),
            ys,
        ]],
    })
}

/// Builds argument vectors for relative pointer motion `(dx, dy)`.
pub fn build_mouse_move_rel_args(
    session: DisplayServer,
    dx: i32,
    dy: i32,
) -> CuResult<Vec<Vec<String>>> {
    validate_coords(dx, dy)?;
    let dxs = dx.to_string();
    let dys = dy.to_string();
    Ok(match session {
        DisplayServer::X11 => vec![vec!["mousemove_relative".into(), "--".into(), dxs, dys]],
        DisplayServer::Wayland => {
            vec![vec!["mousemove".into(), "-x".into(), dxs, "-y".into(), dys]]
        }
    })
}

/// Builds argument vectors to move to `(x, y)` and press `button`.
pub fn build_mouse_down_args(
    session: DisplayServer,
    x: i32,
    y: i32,
    button: ClickButton,
) -> CuResult<Vec<Vec<String>>> {
    validate_coords(x, y)?;
    let xs = x.to_string();
    let ys = y.to_string();
    Ok(match session {
        DisplayServer::X11 => vec![vec![
            "mousemove".into(),
            "--sync".into(),
            xs,
            ys,
            "mousedown".into(),
            xdotool_button_str(button).into(),
        ]],
        DisplayServer::Wayland => vec![
            vec![
                "mousemove".into(),
                "--absolute".into(),
                "-x".into(),
                xs,
                "-y".into(),
                ys,
            ],
            vec!["click".into(), ydotool_button_hex(button, true).into()],
        ],
    })
}

/// Builds argument vectors to move to `(x, y)` and release `button`.
pub fn build_mouse_up_args(
    session: DisplayServer,
    x: i32,
    y: i32,
    button: ClickButton,
) -> CuResult<Vec<Vec<String>>> {
    validate_coords(x, y)?;
    let xs = x.to_string();
    let ys = y.to_string();
    Ok(match session {
        DisplayServer::X11 => vec![vec![
            "mousemove".into(),
            "--sync".into(),
            xs,
            ys,
            "mouseup".into(),
            xdotool_button_str(button).into(),
        ]],
        DisplayServer::Wayland => vec![
            vec![
                "mousemove".into(),
                "--absolute".into(),
                "-x".into(),
                xs,
                "-y".into(),
                ys,
            ],
            vec!["click".into(), ydotool_button_hex(button, false).into()],
        ],
    })
}

/// Builds argument vectors to release `button` at the current pointer location.
pub fn build_mouse_up_current_args(
    session: DisplayServer,
    button: ClickButton,
) -> CuResult<Vec<Vec<String>>> {
    Ok(match session {
        DisplayServer::X11 => vec![vec!["mouseup".into(), xdotool_button_str(button).into()]],
        DisplayServer::Wayland => vec![vec![
            "click".into(),
            ydotool_button_hex(button, false).into(),
        ]],
    })
}

/// Builds argument vectors to press and hold `key`.
pub fn build_key_down_args(session: DisplayServer, key: &str) -> CuResult<Vec<Vec<String>>> {
    Ok(match session {
        DisplayServer::X11 => vec![vec!["keydown".into(), normalize_x11_key(key)?]],
        DisplayServer::Wayland => {
            vec![vec!["key".into(), format!("{}:1", key_to_evdev_code(key)?)]]
        }
    })
}

/// Builds argument vectors to release `key`.
pub fn build_key_up_args(session: DisplayServer, key: &str) -> CuResult<Vec<Vec<String>>> {
    Ok(match session {
        DisplayServer::X11 => vec![vec!["keyup".into(), normalize_x11_key(key)?]],
        DisplayServer::Wayland => {
            vec![vec!["key".into(), format!("{}:0", key_to_evdev_code(key)?)]]
        }
    })
}

/// Builds argument vectors for `xdotool` (X11) or `ydotool` (Wayland) to scroll at `(x, y)`.
pub fn build_scroll_args(
    session: DisplayServer,
    x: i32,
    y: i32,
    clicks: i32,
) -> CuResult<Vec<Vec<String>>> {
    validate_coords(x, y)?;
    if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
        return Err(CuError::InvalidInput(format!(
            "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
        )));
    }
    let xs = x.to_string();
    let ys = y.to_string();

    match session {
        DisplayServer::X11 => {
            let mut args = vec!["mousemove".to_string(), "--sync".to_string(), xs, ys];
            if clicks != 0 {
                let button = if clicks > 0 { "4" } else { "5" };
                args.push("click".to_string());
                args.push("--repeat".to_string());
                args.push(clicks.unsigned_abs().to_string());
                args.push(button.to_string());
            }
            Ok(vec![args])
        }
        DisplayServer::Wayland => {
            let mut cmds = vec![vec![
                "mousemove".to_string(),
                "--absolute".to_string(),
                "-x".to_string(),
                xs,
                "-y".to_string(),
                ys,
            ]];
            if clicks != 0 {
                cmds.push(vec![
                    "mousemove".to_string(),
                    "-w".to_string(),
                    "--".to_string(),
                    "0".to_string(),
                    clicks.to_string(),
                ]);
            }
            Ok(cmds)
        }
    }
}

/// Executes prepared input tool invocations sequentially.
pub async fn execute_input_commands(
    session: DisplayServer,
    commands: Vec<Vec<String>>,
) -> CuResult<ExecResult> {
    let tool = input_tool(session);
    let mut combined_out = String::new();
    let mut combined_err = String::new();

    for args in commands {
        let fut = Command::new(tool).args(&args).kill_on_drop(true).output();
        let output = tokio::time::timeout(INPUT_TIMEOUT, fut)
            .await
            .map_err(|_| {
                CuError::Backend(format!(
                    "{tool} timed out after {}s",
                    INPUT_TIMEOUT.as_secs()
                ))
            })?
            .map_err(|e| CuError::Backend(format!("failed to execute {tool}: {e}")))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stdout.is_empty() {
            combined_out.push_str(&stdout);
        }
        if !stderr.is_empty() {
            combined_err.push_str(&stderr);
        }

        if !output.status.success() {
            let returncode = output.status.code().unwrap_or(-1);
            return Ok(ExecResult {
                status: "error".to_string(),
                output: combined_out,
                error: combined_err,
                returncode,
            });
        }
    }

    Ok(ExecResult {
        status: "ok".to_string(),
        output: combined_out,
        error: combined_err,
        returncode: 0,
    })
}

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);

/// Writes `bytes` into the system clipboard (`xclip` on X11, `wl-copy` on Wayland).
///
/// Spawns without `kill_on_drop` and with null stdout/stderr so background selection
/// owners can detach cleanly after reading stdin.
pub async fn set_clipboard(session: DisplayServer, bytes: &[u8]) -> CuResult<()> {
    let (tool, args): (&str, &[&str]) = match session {
        DisplayServer::X11 => ("xclip", &["-selection", "clipboard", "-i"]),
        DisplayServer::Wayland => ("wl-copy", &[]),
    };

    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| CuError::Backend(format!("failed to spawn {tool}: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(bytes)
            .await
            .map_err(|e| CuError::Backend(format!("failed to write to {tool} stdin: {e}")))?;
        drop(stdin);
    }

    let status = tokio::time::timeout(CLIPBOARD_TIMEOUT, child.wait())
        .await
        .map_err(|_| CuError::Backend(format!("{tool} timed out after 2s")))?
        .map_err(|e| CuError::Backend(format!("{tool} wait failed: {e}")))?;

    if !status.success() {
        return Err(CuError::Backend(format!("{tool} exited with {status}")));
    }
    Ok(())
}

/// Best-effort read of the current system clipboard contents.
pub async fn get_clipboard(session: DisplayServer) -> Option<Vec<u8>> {
    let (tool, args): (&str, &[&str]) = match session {
        DisplayServer::X11 => ("xclip", &["-selection", "clipboard", "-o"]),
        DisplayServer::Wayland => ("wl-paste", &["-n"]),
    };
    let fut = Command::new(tool).args(args).kill_on_drop(true).output();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_screen_coordinates() {
        assert!(validate_coords(0, 0).is_ok());
        assert!(validate_coords(-32_768, -32_768).is_ok());
        assert!(validate_coords(32_767, 32_767).is_ok());
        assert!(validate_coords(-32_769, 0).is_err());
        assert!(validate_coords(0, 32_768).is_err());
    }

    #[test]
    fn normalizes_common_key_names() {
        assert_eq!(normalize_x11_key("ctrl").unwrap(), "Control_L");
        assert_eq!(normalize_x11_key("Enter").unwrap(), "Return");
        assert_eq!(normalize_x11_key("esc").unwrap(), "Escape");
        assert_eq!(normalize_x11_key("alt").unwrap(), "Alt_L");
        assert_eq!(normalize_x11_key("shift").unwrap(), "Shift_L");
        assert_eq!(normalize_x11_key("super").unwrap(), "Super_L");
        assert_eq!(normalize_x11_key("pgup").unwrap(), "Prior");
        assert_eq!(normalize_x11_key("f5").unwrap(), "F5");
        assert_eq!(normalize_x11_key(" ").unwrap(), "space");
        assert_eq!(normalize_x11_key("apps").unwrap(), "Menu");
        assert_eq!(normalize_x11_key("equals").unwrap(), "equal");
        assert_eq!(normalize_x11_key("quote").unwrap(), "apostrophe");
        assert_eq!(normalize_x11_key("backquote").unwrap(), "grave");
        assert!(normalize_x11_key("").is_err());
        assert!(normalize_x11_key("bad key").is_err());
    }

    #[test]
    fn builds_x11_and_wayland_click_args() {
        let x11 = build_click_args(DisplayServer::X11, 100, 200, ClickButton::Right, true).unwrap();
        assert_eq!(
            x11,
            vec![vec![
                "mousemove",
                "--sync",
                "100",
                "200",
                "click",
                "--repeat",
                "2",
                "--delay",
                "50",
                "3"
            ]]
        );

        let wl =
            build_click_args(DisplayServer::Wayland, 100, 200, ClickButton::Left, false).unwrap();
        assert_eq!(
            wl,
            vec![
                vec!["mousemove", "--absolute", "-x", "100", "-y", "200"],
                vec!["click", "0xC0"],
            ]
        );

        assert!(build_click_args(DisplayServer::X11, -1, 10, ClickButton::Left, false).is_ok());
        assert!(
            build_click_args(DisplayServer::X11, -32_769, 10, ClickButton::Left, false).is_err()
        );
    }

    #[test]
    fn builds_type_args_and_rejects_empty_text() {
        assert!(build_type_args(DisplayServer::X11, "", false).is_err());
        assert!(build_type_args(DisplayServer::Wayland, "", true).is_err());

        let x11 = build_type_args(DisplayServer::X11, "hello", true).unwrap();
        assert_eq!(
            x11,
            vec![
                vec!["type", "--clearmodifiers", "--delay", "12", "--", "hello"],
                vec!["key", "--clearmodifiers", "Return"],
            ]
        );

        let wl = build_type_args(DisplayServer::Wayland, "hello", true).unwrap();
        assert_eq!(
            wl,
            vec![vec!["type", "--", "hello"], vec!["key", "28:1", "28:0"],]
        );
    }

    #[test]
    fn builds_hotkey_args_for_x11_and_wayland() {
        let empty: Vec<String> = Vec::new();
        assert!(build_hotkey_args(DisplayServer::X11, &empty).is_err());

        let keys = vec!["ctrl".to_string(), "c".to_string()];
        let x11 = build_hotkey_args(DisplayServer::X11, &keys).unwrap();
        assert_eq!(x11, vec![vec!["key", "--clearmodifiers", "Control_L+c"]]);

        let wl = build_hotkey_args(DisplayServer::Wayland, &keys).unwrap();
        assert_eq!(wl, vec![vec!["key", "29:1", "46:1", "46:0", "29:0"]]);
    }

    #[test]
    fn builds_scroll_args_for_x11_and_wayland() {
        let up = build_scroll_args(DisplayServer::X11, 50, 60, 3).unwrap();
        assert_eq!(
            up,
            vec![vec![
                "mousemove",
                "--sync",
                "50",
                "60",
                "click",
                "--repeat",
                "3",
                "4"
            ]]
        );

        let down = build_scroll_args(DisplayServer::X11, 50, 60, -2).unwrap();
        assert_eq!(
            down,
            vec![vec![
                "mousemove",
                "--sync",
                "50",
                "60",
                "click",
                "--repeat",
                "2",
                "5"
            ]]
        );

        let wl = build_scroll_args(DisplayServer::Wayland, 50, 60, -4).unwrap();
        assert_eq!(
            wl,
            vec![
                vec!["mousemove", "--absolute", "-x", "50", "-y", "60"],
                vec!["mousemove", "-w", "--", "0", "-4"],
            ]
        );

        assert!(build_scroll_args(DisplayServer::X11, 50, 60, 1_001).is_err());
    }

    #[test]
    fn omits_clearmodifiers_when_held_modifiers_present() {
        let keys = vec!["ctrl".to_string(), "c".to_string()];
        assert_eq!(
            build_hotkey_args_with_modifiers(DisplayServer::X11, &keys, false).unwrap(),
            vec![vec!["key", "Control_L+c"]]
        );
        assert_eq!(
            build_type_args_with_modifiers(DisplayServer::X11, "hi", true, false).unwrap(),
            vec![
                vec!["type", "--delay", "12", "--", "hi"],
                vec!["key", "Return"],
            ]
        );
    }

    #[test]
    fn builds_relative_move_and_button_key_hold_args() {
        assert_eq!(
            build_mouse_move_rel_args(DisplayServer::X11, -15, 25).unwrap(),
            vec![vec!["mousemove_relative", "--", "-15", "25"]]
        );
        assert_eq!(
            build_mouse_move_rel_args(DisplayServer::Wayland, -15, 25).unwrap(),
            vec![vec!["mousemove", "-x", "-15", "-y", "25"]]
        );
        assert_eq!(
            build_mouse_down_args(DisplayServer::X11, 10, 20, ClickButton::Right).unwrap(),
            vec![vec!["mousemove", "--sync", "10", "20", "mousedown", "3"]]
        );
        assert_eq!(
            build_mouse_up_args(DisplayServer::Wayland, 10, 20, ClickButton::Left).unwrap(),
            vec![
                vec!["mousemove", "--absolute", "-x", "10", "-y", "20"],
                vec!["click", "0x80"],
            ]
        );
        assert_eq!(
            build_key_down_args(DisplayServer::X11, "shift").unwrap(),
            vec![vec!["keydown", "Shift_L"]]
        );
        assert_eq!(
            build_key_up_args(DisplayServer::Wayland, "shift").unwrap(),
            vec![vec!["key", "42:0"]]
        );
    }

    #[test]
    fn w3c_and_llm_key_parity_for_x11_and_wayland() {
        let cases = [
            ("ArrowUp", "Up", 103),
            ("arrowdown", "Down", 108),
            ("ArrowLeft", "Left", 105),
            ("ARROWRIGHT", "Right", 106),
            ("Up", "Up", 103),
            ("Down", "Down", 108),
            ("Left", "Left", 105),
            ("Right", "Right", 106),
            ("Enter", "Return", 28),
            ("Return", "Return", 28),
            ("Escape", "Escape", 1),
            ("Esc", "Escape", 1),
            ("Tab", "Tab", 15),
            ("Backspace", "BackSpace", 14),
            ("Delete", "Delete", 111),
            ("Del", "Delete", 111),
            ("Insert", "Insert", 110),
            ("Ins", "Insert", 110),
            ("Home", "Home", 102),
            ("End", "End", 107),
            ("PageUp", "Prior", 104),
            ("PageDown", "Next", 109),
            (" ", "space", 57),
            ("Space", "space", 57),
            ("Spacebar", "space", 57),
            ("Control", "Control_L", 29),
            ("Ctrl", "Control_L", 29),
            ("primary", "Control_L", 29),
            ("Shift", "Shift_L", 42),
            ("Alt", "Alt_L", 56),
            ("AltGraph", "Alt_R", 100),
            ("Meta", "Super_L", 125),
            ("Super", "Super_L", 125),
            ("Win", "Super_L", 125),
            ("Command", "Super_L", 125),
            ("Cmd", "Super_L", 125),
            ("OS", "Super_L", 125),
            ("CapsLock", "Caps_Lock", 58),
            ("NumLock", "Num_Lock", 69),
            ("ScrollLock", "Scroll_Lock", 70),
            ("PrintScreen", "Print", 99),
            ("Pause", "Pause", 119),
            ("ContextMenu", "Menu", 139),
            ("Menu", "Menu", 139),
            ("F1", "F1", 59),
            ("f12", "F12", 88),
        ];

        for (input, expected_x11, expected_evdev) in cases {
            assert_eq!(
                normalize_x11_key(input).unwrap(),
                expected_x11,
                "x11 mismatch for {input:?}"
            );
            assert_eq!(
                key_to_evdev_code(input).unwrap(),
                expected_evdev,
                "evdev mismatch for {input:?}"
            );
        }
    }
}
