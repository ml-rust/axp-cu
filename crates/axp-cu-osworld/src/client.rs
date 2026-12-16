use std::fmt::Write as _;

use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, CuError, CuResult, ExecResult, InputInjector,
    ScreenCapture, Screenshot, ShellExecutor,
};
use serde_json::{Value, json};

use crate::a11y::prune_a11y_xml;
use crate::http::{build_client, get_accessibility, get_screenshot, post_execute};

const DEFAULT_MAX_A11Y_BYTES: usize = 3800;
const MAX_SCREEN_COORD: i32 = 32_767;
const MAX_SCROLL_CLICKS: u32 = 1_000;

const PYAUTOGUI_NAMED_KEYS: &[&str] = &[
    "accept",
    "add",
    "alt",
    "altleft",
    "altright",
    "apps",
    "backspace",
    "browserback",
    "browserfavorites",
    "browserforward",
    "browserhome",
    "browserrefresh",
    "browsersearch",
    "browserstop",
    "capslock",
    "clear",
    "command",
    "convert",
    "ctrl",
    "ctrlleft",
    "ctrlright",
    "decimal",
    "del",
    "delete",
    "divide",
    "down",
    "end",
    "enter",
    "esc",
    "escape",
    "execute",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "f13",
    "f14",
    "f15",
    "f16",
    "f17",
    "f18",
    "f19",
    "f20",
    "f21",
    "f22",
    "f23",
    "f24",
    "final",
    "fn",
    "hanguel",
    "hangul",
    "hanja",
    "help",
    "home",
    "insert",
    "junja",
    "kana",
    "kanji",
    "launchapp1",
    "launchapp2",
    "launchmail",
    "launchmediaselect",
    "left",
    "modechange",
    "multiply",
    "nexttrack",
    "nonconvert",
    "num0",
    "num1",
    "num2",
    "num3",
    "num4",
    "num5",
    "num6",
    "num7",
    "num8",
    "num9",
    "numlock",
    "option",
    "optionleft",
    "optionright",
    "pagedown",
    "pageup",
    "pause",
    "pgdn",
    "pgup",
    "playpause",
    "prevtrack",
    "print",
    "printscreen",
    "prntscrn",
    "prtsc",
    "prtscr",
    "return",
    "right",
    "scrolllock",
    "select",
    "separator",
    "shift",
    "shiftleft",
    "shiftright",
    "sleep",
    "space",
    "stop",
    "subtract",
    "tab",
    "up",
    "volumedown",
    "volumemute",
    "volumeup",
    "win",
    "winleft",
    "winright",
    "yen",
];

fn python_str_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_graphic() || c == ' ' => out.push(c),
            c if (c as u32) <= 0xff => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if (c as u32) <= 0xffff => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => {
                let _ = write!(out, "\\U{:08x}", c as u32);
            }
        }
    }
    out.push('"');
    out
}

fn is_valid_pyautogui_key(key: &str) -> bool {
    if key.len() == 1 {
        return key.as_bytes()[0].is_ascii_graphic();
    }
    PYAUTOGUI_NAMED_KEYS.contains(&key)
}

fn validate_coords(x: i32, y: i32) -> CuResult<()> {
    if !(-32_768..=MAX_SCREEN_COORD).contains(&x) || !(-32_768..=MAX_SCREEN_COORD).contains(&y) {
        return Err(CuError::InvalidInput(format!(
            "coordinates ({x}, {y}) out of range [-32768, {MAX_SCREEN_COORD}]"
        )));
    }
    Ok(())
}

/// OSWorld guest VM HTTP backend.
#[derive(Debug, Clone)]
pub struct OsWorldBackend {
    vm_url: String,
    client: reqwest::Client,
}

impl OsWorldBackend {
    /// Creates a new backend targeting `vm_url` (e.g. `http://127.0.0.1:5000`).
    pub fn new(vm_url: impl Into<String>) -> CuResult<Self> {
        let vm_url = vm_url.into();
        let trimmed = vm_url.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"));
        if rest.is_none_or(|r| r.trim_matches('/').is_empty()) {
            return Err(CuError::InvalidInput(format!(
                "invalid vm_url `{vm_url}`: expected http:// or https:// URL"
            )));
        }
        Ok(Self {
            vm_url: trimmed.to_string(),
            client: build_client()?,
        })
    }

    fn py_execute_payload(py_code: &str) -> Value {
        let full = format!("import pyautogui; pyautogui.FAILSAFE = False; {py_code}");
        json!({
            "command": ["python", "-c", full],
            "shell": false
        })
    }
}

impl ScreenCapture for OsWorldBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(async move {
            let bytes = get_screenshot(&self.client, &self.vm_url).await?;
            Ok(Screenshot {
                mime_type: "image/png".to_string(),
                bytes,
            })
        })
    }
}

impl InputInjector for OsWorldBackend {
    fn click(
        &self,
        x: i32,
        y: i32,
        button: ClickButton,
        double: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
            let clicks = if double { 2 } else { 1 };
            let btn_lit = python_str_literal(button.as_str());
            let code = format!("pyautogui.click(x={x}, y={y}, clicks={clicks}, button={btn_lit})");
            let payload = Self::py_execute_payload(&code);
            post_execute(&self.client, &self.vm_url, &payload).await
        })
    }

    fn type_text(&self, text: &str, press_enter: bool) -> BoxFuture<'_, CuResult<ExecResult>> {
        let text = text.to_string();
        Box::pin(async move {
            let text_lit = python_str_literal(&text);
            let code = if press_enter {
                format!("pyautogui.write({text_lit}, interval=0.02); pyautogui.press('enter')")
            } else {
                format!("pyautogui.write({text_lit}, interval=0.02)")
            };
            let payload = Self::py_execute_payload(&code);
            post_execute(&self.client, &self.vm_url, &payload).await
        })
    }

    fn hotkey(&self, keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
        let keys = keys.to_vec();
        Box::pin(async move {
            if keys.is_empty() {
                return Err(CuError::InvalidInput(
                    "hotkey requires at least one key".to_string(),
                ));
            }
            let mut args = Vec::with_capacity(keys.len());
            for k in &keys {
                if !is_valid_pyautogui_key(k) {
                    return Err(CuError::InvalidInput(format!(
                        "invalid pyautogui key name: {k:?}"
                    )));
                }
                args.push(python_str_literal(k));
            }
            let code = format!("pyautogui.hotkey({})", args.join(", "));
            let payload = Self::py_execute_payload(&code);
            post_execute(&self.client, &self.vm_url, &payload).await
        })
    }

    fn scroll(&self, x: i32, y: i32, clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
            if clicks.unsigned_abs() > MAX_SCROLL_CLICKS {
                return Err(CuError::InvalidInput(format!(
                    "scroll clicks {clicks} out of range [-{MAX_SCROLL_CLICKS}, {MAX_SCROLL_CLICKS}]"
                )));
            }
            let code = format!("pyautogui.scroll({clicks}, x={x}, y={y})");
            let payload = Self::py_execute_payload(&code);
            post_execute(&self.client, &self.vm_url, &payload).await
        })
    }
}

impl A11yReader for OsWorldBackend {
    fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
        Box::pin(async move {
            let xml = get_accessibility(&self.client, &self.vm_url).await?;
            Ok(prune_a11y_xml(&xml, DEFAULT_MAX_A11Y_BYTES))
        })
    }
}

impl ShellExecutor for OsWorldBackend {
    fn exec_shell(&self, command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let command = command.to_string();
        Box::pin(async move {
            if command.trim().is_empty() {
                return Err(CuError::InvalidInput(
                    "shell command must not be empty".to_string(),
                ));
            }
            let payload = json!({
                "command": command,
                "shell": true
            });
            post_execute(&self.client, &self.vm_url, &payload).await
        })
    }
}
