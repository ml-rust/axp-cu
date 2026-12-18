use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axp_cu_core::{
    A11yReader, A11ySnapshot, BoxFuture, ClickButton, Clipboard, CuError, CuResult,
    DisplayGeometry, ExecResult, InputCoordSpace, InputInjector, InputState, MonitorInfo,
    PermissionCheck, PermissionReport, PermissionState, RawFrame, Rect, ScreenCapture, Screenshot,
    ShellExecutor, TypeMode, WindowInfo, WindowManager, match_window, parse_image_dimensions,
    parse_window_id_u64, window_id_matches,
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::a11y::{prune_a11y_xml, prune_a11y_xml_for_window};
use crate::http::{build_client, get_accessibility, get_screenshot, post_execute, probe_endpoint};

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

fn normalize_pyautogui_key(key: &str) -> CuResult<String> {
    if key == " " {
        return Ok("space".to_string());
    }
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "pyautogui key name must not be empty".to_string(),
        ));
    }
    if trimmed.len() == 1 && trimmed.as_bytes()[0].is_ascii_graphic() {
        let ch = trimmed.as_bytes()[0] as char;
        return Ok(ch.to_ascii_lowercase().to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "control" | "primary" | "control_l" | "lctrl" | "ctrl_l" => "ctrl",
        "control_r" | "rctrl" | "ctrl_r" => "ctrlright",
        "shift_l" | "lshift" => "shift",
        "shift_r" | "rshift" => "shiftright",
        "alt_l" | "lalt" | "option_l" | "opt" => "alt",
        "alt_r" | "ralt" | "option_r" | "altgr" | "altgraph" => "altright",
        "meta" | "super" | "super_l" | "meta_l" | "cmd" | "command" | "windows" | "os" => "win",
        "super_r" | "meta_r" => "winright",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "return" | "kp_enter" => "enter",
        "escape" => "esc",
        "spacebar" => "space",
        "page_up" | "prior" => "pageup",
        "page_down" | "next" => "pagedown",
        "caps_lock" => "capslock",
        "num_lock" => "numlock",
        "scroll_lock" => "scrolllock",
        "print_screen" => "printscreen",
        "break" => "pause",
        "back" | "bs" => "backspace",
        "ins" => "insert",
        "contextmenu" | "context_menu" | "menu" => "apps",
        "minus" => "-",
        "equal" | "equals" => "=",
        "plus" => "+",
        "bracketleft" => "[",
        "bracketright" => "]",
        "backslash" => "\\",
        "semicolon" => ";",
        "apostrophe" | "quote" => "'",
        "comma" => ",",
        "period" => ".",
        "slash" => "/",
        "grave" | "backquote" => "`",
        other if PYAUTOGUI_NAMED_KEYS.contains(&other) => other,
        _ => {
            return Err(CuError::InvalidInput(format!(
                "invalid pyautogui key name: {key:?}"
            )));
        }
    };
    Ok(mapped.to_string())
}

fn is_keys_ascii(text: &str) -> bool {
    text.chars()
        .all(|c| matches!(c, ' '..='~' | '\n' | '\r' | '\t'))
}

fn build_mouse_drag_script(
    from_x: i32,
    from_y: i32,
    to_x: i32,
    to_y: i32,
    button: ClickButton,
    duration_ms: u32,
    steps: u16,
) -> String {
    let btn_lit = python_str_literal(button.as_str());
    let steps = steps.max(1);
    if steps == 1 {
        let dur_sec = f64::from(duration_ms) / 1000.0;
        return format!(
            "pyautogui.moveTo(x={from_x}, y={from_y})\n\
             pyautogui.mouseDown(x={from_x}, y={from_y}, button={btn_lit})\n\
             try:\n\
             \x20   pyautogui.moveTo(x={to_x}, y={to_y}, duration={dur_sec:.3})\n\
             finally:\n\
             \x20   pyautogui.mouseUp(x={to_x}, y={to_y}, button={btn_lit})"
        );
    }
    let step_delay = f64::from(duration_ms) / 1000.0 / f64::from(steps);
    format!(
        "import time\n\
         pyautogui.moveTo(x={from_x}, y={from_y})\n\
         pyautogui.mouseDown(x={from_x}, y={from_y}, button={btn_lit})\n\
         try:\n\
         \x20   for _i in range(1, {steps} + 1):\n\
         \x20       _t = _i / {steps}\n\
         \x20       _ix = round({from_x} + ({to_x} - {from_x}) * _t)\n\
         \x20       _iy = round({from_y} + ({to_y} - {from_y}) * _t)\n\
         \x20       if {step_delay:.6} > 0:\n\
         \x20           time.sleep({step_delay:.6})\n\
         \x20       pyautogui.moveTo(x=_ix, y=_iy)\n\
         finally:\n\
         \x20   pyautogui.mouseUp(x={to_x}, y={to_y}, button={btn_lit})"
    )
}

fn build_key_press_script(py_key: &str, hold_ms: u32) -> String {
    let key_lit = python_str_literal(py_key);
    if hold_ms == 0 {
        return format!("pyautogui.press({key_lit})");
    }
    let hold_sec = f64::from(hold_ms) / 1000.0;
    format!(
        "import time\n\
         pyautogui.keyDown({key_lit})\n\
         try:\n\
         \x20   time.sleep({hold_sec:.6})\n\
         finally:\n\
         \x20   pyautogui.keyUp({key_lit})"
    )
}

fn build_clipboard_type_script(text: &str, press_enter: bool, restore_clipboard: bool) -> String {
    let text_lit = python_str_literal(text);
    let enter_py = if press_enter { "True" } else { "False" };
    let restore_py = if restore_clipboard { "True" } else { "False" };
    format!(
        "import shutil, subprocess, time\n\
         _txt = {text_lit}\n\
         if shutil.which('xclip'):\n\
         \x20   _prev = None\n\
         \x20   if {restore_py}:\n\
         \x20       try:\n\
         \x20           _r = subprocess.run(['xclip', '-selection', 'clipboard', '-o'], capture_output=True, timeout=1)\n\
         \x20           if _r.returncode == 0:\n\
         \x20               _prev = _r.stdout\n\
         \x20       except Exception:\n\
         \x20           pass\n\
         \x20   subprocess.run(['xclip', '-selection', 'clipboard', '-i'], input=_txt.encode('utf-8'), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2, check=True)\n\
         \x20   pyautogui.hotkey('ctrl', 'v')\n\
         \x20   if {enter_py}:\n\
         \x20       pyautogui.press('enter')\n\
         \x20   if _prev is not None:\n\
         \x20       time.sleep(0.05)\n\
         \x20       try:\n\
         \x20           subprocess.run(['xclip', '-selection', 'clipboard', '-i'], input=_prev, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=2)\n\
         \x20       except Exception:\n\
         \x20           pass\n\
         else:\n\
         \x20   pyautogui.write(_txt, interval=0.02)\n\
         \x20   if {enter_py}:\n\
         \x20       pyautogui.press('enter')"
    )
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
    input_state: Arc<Mutex<InputState>>,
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
            input_state: Arc::new(Mutex::new(InputState::default())),
        })
    }

    fn py_execute_payload(py_code: &str) -> Value {
        let full = format!("import pyautogui\npyautogui.FAILSAFE = False\n{py_code}");
        json!({
            "command": ["python", "-c", full],
            "shell": false
        })
    }
}

fn build_permission_report(
    vm_url: &str,
    screenshot_probe: Result<String, String>,
    a11y_probe: Result<String, String>,
) -> PermissionReport {
    let screen_capture = match screenshot_probe {
        Ok(detail) => PermissionCheck::granted(detail),
        Err(err) => PermissionCheck::unavailable(
            err,
            format!("ensure OSWorld VM server is running and reachable at {vm_url}"),
        ),
    };
    let accessibility = match a11y_probe {
        Ok(detail) => PermissionCheck::granted(detail),
        Err(err) => PermissionCheck::unavailable(
            err,
            format!("ensure OSWorld VM AT-SPI /accessibility endpoint is enabled at {vm_url}"),
        ),
    };
    let input_injection = if screen_capture.state == PermissionState::Granted {
        PermissionCheck::granted(format!(
            "OSWorld VM HTTP execution endpoint reachable at {vm_url}"
        ))
    } else {
        PermissionCheck::unavailable(
            format!("OSWorld VM server unreachable at {vm_url}"),
            format!("start OSWorld guest VM server at {vm_url}"),
        )
    };
    let ready = screen_capture.state == PermissionState::Granted
        && input_injection.state == PermissionState::Granted;
    PermissionReport {
        host_os: std::env::consts::OS.to_string(),
        backend: "osworld".to_string(),
        screen_capture,
        accessibility,
        input_injection,
        ready,
    }
}

fn check_exec_result(res: ExecResult) -> CuResult<ExecResult> {
    if res.status.eq_ignore_ascii_case("error") || res.returncode != 0 {
        let msg = if !res.error.is_empty() {
            res.error
        } else if !res.output.is_empty() {
            res.output
        } else {
            format!(
                "guest execution failed (status={}, returncode={})",
                res.status, res.returncode
            )
        };
        return Err(CuError::Backend(msg));
    }
    Ok(res)
}

impl ScreenCapture for OsWorldBackend {
    fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
        Box::pin(async move {
            let bytes = get_screenshot(&self.client, &self.vm_url).await?;
            let dims = axp_cu_core::parse_image_dimensions(&bytes);
            Ok(Screenshot {
                mime_type: "image/png".to_string(),
                bytes,
                width: dims.map(|d| d.0),
                height: dims.map(|d| d.1),
            })
        })
    }

    fn list_monitors(&self) -> BoxFuture<'_, CuResult<Vec<MonitorInfo>>> {
        Box::pin(async move {
            let shot = self.capture_screen().await?;
            let width = shot.width.unwrap_or(0);
            let height = shot.height.unwrap_or(0);
            Ok(vec![MonitorInfo {
                id: "primary".to_string(),
                name: "OSWorld Primary".to_string(),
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
                    input_space: InputCoordSpace::LogicalPoints,
                },
            }])
        })
    }

    fn capture_monitor<'a>(&'a self, monitor_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            if monitor_id == "primary" {
                self.capture_screen().await
            } else {
                Err(CuError::InvalidInput(format!(
                    "unknown monitor id: {monitor_id}"
                )))
            }
        })
    }

    fn capture_monitor_raw<'a>(
        &'a self,
        monitor_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        Box::pin(async move {
            if monitor_id == "primary" {
                Ok(None)
            } else {
                Err(CuError::InvalidInput(format!(
                    "unknown monitor id: {monitor_id}"
                )))
            }
        })
    }

    fn capture_window<'a>(&'a self, window_id: &'a str) -> BoxFuture<'a, CuResult<Screenshot>> {
        Box::pin(async move {
            let wid = parse_window_id_u64(window_id)
                .filter(|&id| id != 0)
                .ok_or_else(|| {
                    CuError::InvalidInput(format!("invalid window_id: {window_id:?}"))
                })?;

            let code = format!(
                concat!(
                    "import base64, json, subprocess\n",
                    "wid = {wid}\n",
                    "try:\n",
                    "    p = subprocess.run(['import', '-window', f'0x{{wid:x}}', 'png:-'], capture_output=True, timeout=5)\n",
                    "    if p.returncode == 0 and p.stdout:\n",
                    "        print(json.dumps({{'png_b64': base64.b64encode(p.stdout).decode('ascii')}}))\n",
                    "        raise SystemExit(0)\n",
                    "except Exception:\n",
                    "    pass\n",
                    "geom = subprocess.check_output(['xdotool', 'getwindowgeometry', '--shell', str(wid)], text=True, timeout=5)\n",
                    "kv = dict(line.split('=', 1) for line in geom.splitlines() if '=' in line)\n",
                    "print(json.dumps({{'x': int(kv['X']), 'y': int(kv['Y']), 'w': int(kv['WIDTH']), 'h': int(kv['HEIGHT'])}}))\n",
                ),
                wid = wid
            );
            let payload = Self::py_execute_payload(&code);
            let res = check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)?;
            let v: Value = serde_json::from_str(res.output.trim()).map_err(|e| {
                CuError::Backend(format!("failed to parse capture_window response: {e}"))
            })?;

            if let Some(b64) = v.get("png_b64").and_then(Value::as_str) {
                let bytes = STANDARD
                    .decode(b64)
                    .map_err(|e| CuError::Backend(format!("invalid window PNG base64: {e}")))?;
                let (width, height) = parse_image_dimensions(&bytes)
                    .map(|(w, h)| (Some(w), Some(h)))
                    .unwrap_or((None, None));
                return Ok(Screenshot {
                    bytes,
                    mime_type: "image/png".to_string(),
                    width,
                    height,
                });
            }

            let x = v
                .get("x")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| CuError::Backend("missing window x geometry".to_string()))?;
            let y = v
                .get("y")
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or_else(|| CuError::Backend("missing window y geometry".to_string()))?;
            let w = v
                .get("w")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| CuError::Backend("invalid window width geometry".to_string()))?;
            let h = v
                .get("h")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| CuError::Backend("invalid window height geometry".to_string()))?;

            let full_bytes = get_screenshot(&self.client, &self.vm_url).await?;
            let img = image::load_from_memory(&full_bytes)
                .map_err(|e| CuError::Backend(format!("failed to decode VM screenshot: {e}")))?;
            let img_w = img.width();
            let img_h = img.height();

            let x0 = x.max(0) as u32;
            let y0 = y.max(0) as u32;
            let x1 = (i64::from(x) + i64::from(w)).clamp(0, i64::from(img_w)) as u32;
            let y1 = (i64::from(y) + i64::from(h)).clamp(0, i64::from(img_h)) as u32;
            if x1 <= x0 || y1 <= y0 {
                return Err(CuError::Backend(format!(
                    "window {window_id} is outside screenshot bounds ({img_w}x{img_h})"
                )));
            }

            let cropped = img.crop_imm(x0, y0, x1 - x0, y1 - y0);
            let mut out = std::io::Cursor::new(Vec::new());
            cropped
                .write_to(&mut out, image::ImageFormat::Png)
                .map_err(|e| CuError::Backend(format!("failed to encode cropped PNG: {e}")))?;
            let bytes = out.into_inner();
            let (width, height) = parse_image_dimensions(&bytes).unwrap_or((x1 - x0, y1 - y0));
            Ok(Screenshot {
                bytes,
                mime_type: "image/png".to_string(),
                width: Some(width),
                height: Some(height),
            })
        })
    }

    fn capture_window_raw<'a>(
        &'a self,
        window_id: &'a str,
    ) -> BoxFuture<'a, CuResult<Option<RawFrame>>> {
        let _ = window_id;
        Box::pin(async { Ok(None) })
    }

    fn active_window(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::WindowInfo>>> {
        Box::pin(async move {
            let code = concat!(
                "import json, os, subprocess\n",
                "def _proc_start_ms(pid):\n",
                "    try:\n",
                "        clk = os.sysconf('SC_CLK_TCK')\n",
                "        if not clk:\n",
                "            return None\n",
                "        btime = None\n",
                "        with open('/proc/stat', 'r') as f:\n",
                "            for line in f:\n",
                "                if line.startswith('btime '):\n",
                "                    btime = int(line.split()[1])\n",
                "                    break\n",
                "        if btime is None:\n",
                "            return None\n",
                "        with open(f'/proc/{pid}/stat', 'r') as f:\n",
                "            stat = f.read()\n",
                "        idx = stat.rfind(')')\n",
                "        if idx < 0:\n",
                "            return None\n",
                "        after = stat[idx + 1:].split()\n",
                "        starttime = int(after[19])\n",
                "        return btime * 1000 + (starttime * 1000) // clk\n",
                "    except Exception:\n",
                "        return None\n",
                "try:\n",
                "    wid = subprocess.check_output(['xdotool', 'getactivewindow'], text=True, timeout=2).strip()\n",
                "    wid_hex = f'0x{int(wid):08x}'\n",
                "    title = subprocess.check_output(['xdotool', 'getwindowname', wid], text=True, timeout=2).rstrip('\\n')\n",
                "    geom = subprocess.check_output(['xdotool', 'getwindowgeometry', '--shell', wid], text=True, timeout=2)\n",
                "    kv = dict(line.split('=', 1) for line in geom.splitlines() if '=' in line)\n",
                "    pid = None\n",
                "    start_ms = None\n",
                "    try:\n",
                "        pid_s = subprocess.check_output(['xdotool', 'getwindowpid', wid], text=True, timeout=2).strip()\n",
                "        pid_v = int(pid_s)\n",
                "        if pid_v > 0:\n",
                "            pid = pid_v\n",
                "            start_ms = _proc_start_ms(pid_v)\n",
                "    except Exception:\n",
                "        pass\n",
                "    print(json.dumps({'window_id': wid_hex, 'title': title, 'pid': pid, 'process_start_time_ms': start_ms, 'x': int(kv['X']), 'y': int(kv['Y']), 'w': int(kv['WIDTH']), 'h': int(kv['HEIGHT'])}))\n",
                "except Exception:\n",
                "    print('')\n",
            );
            let payload = Self::py_execute_payload(code);
            let Ok(res) = post_execute(&self.client, &self.vm_url, &payload).await else {
                return Ok(None);
            };
            if res.returncode != 0 {
                return Ok(None);
            }
            let trimmed = res.output.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                return Ok(None);
            };
            let title = v["title"].as_str().unwrap_or_default().to_string();
            let window_id = v["window_id"].as_str().map(ToString::to_string);
            let pid = v["pid"].as_u64().and_then(|p| u32::try_from(p).ok());
            let process_start_time_ms = v["process_start_time_ms"].as_u64();
            let bounds = match (
                v["x"].as_i64(),
                v["y"].as_i64(),
                v["w"].as_u64(),
                v["h"].as_u64(),
            ) {
                (Some(x), Some(y), Some(w), Some(h)) => Some(axp_cu_core::Rect {
                    x: x as i32,
                    y: y as i32,
                    width: w as u32,
                    height: h as u32,
                }),
                _ => None,
            };
            Ok(Some(axp_cu_core::WindowInfo {
                title,
                bounds,
                focused: true,
                coord_space: axp_cu_core::InputCoordSpace::PhysicalPixels,
                window_id,
                app_name: None,
                pid,
                process_start_time_ms,
            }))
        })
    }

    fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
        Box::pin(async move {
            let screenshot_probe = probe_endpoint(&self.client, &self.vm_url, "screenshot").await;
            let a11y_probe = probe_endpoint(&self.client, &self.vm_url, "accessibility").await;
            Ok(build_permission_report(
                &self.vm_url,
                screenshot_probe,
                a11y_probe,
            ))
        })
    }
}

impl InputInjector for OsWorldBackend {
    fn mouse_drag_path(
        &self,
        points: &[(i32, i32)],
        button: ClickButton,
        duration_ms: u32,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let points = points.to_vec();
        Box::pin(async move {
            if points.len() < 2 || points.len() > 256 {
                return Err(CuError::InvalidInput(format!(
                    "mouse_drag_path requires 2..=256 waypoints, got {}",
                    points.len()
                )));
            }
            for &(x, y) in &points {
                validate_coords(x, y)?;
            }
            let total_ms = duration_ms.min(10_000);
            let segments = (points.len() - 1) as f64;
            let seg_dur = (f64::from(total_ms) / 1000.0) / segments;
            let btn_lit = python_str_literal(button.as_str());
            let pts_lit: Vec<String> = points.iter().map(|(x, y)| format!("({x}, {y})")).collect();
            let pts_arr = format!("[{}]", pts_lit.join(", "));
            let code = format!(
                "pts = {pts_arr}\npyautogui.moveTo(pts[0][0], pts[0][1])\npyautogui.mouseDown(button={btn_lit})\ntry:\n    for px, py in pts[1:]:\n        pyautogui.moveTo(px, py, duration={seg_dur:.4})\nfinally:\n    pyautogui.mouseUp(button={btn_lit})\n"
            );
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
        })
    }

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
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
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
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
        })
    }

    fn type_text_with_mode(
        &self,
        text: &str,
        press_enter: bool,
        mode: TypeMode,
        restore_clipboard: bool,
    ) -> BoxFuture<'_, CuResult<ExecResult>> {
        let text = text.to_string();
        Box::pin(async move {
            if text.contains('\0') {
                return Err(CuError::InvalidInput(
                    "text must not contain NUL bytes".to_string(),
                ));
            }
            let use_clipboard = match mode {
                TypeMode::Keys => false,
                TypeMode::Clipboard => true,
                TypeMode::Auto => !is_keys_ascii(&text),
            };
            if !use_clipboard {
                return self.type_text(&text, press_enter).await;
            }
            let code = build_clipboard_type_script(&text, press_enter, restore_clipboard);
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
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
                let py_key = normalize_pyautogui_key(k)?;
                args.push(python_str_literal(&py_key));
            }
            let code = format!("pyautogui.hotkey({})", args.join(", "));
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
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
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
        })
    }

    fn mouse_move(&self, x: i32, y: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
            let code = format!("pyautogui.moveTo(x={x}, y={y})");
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
        })
    }

    fn mouse_move_rel(&self, dx: i32, dy: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(dx, dy)?;
            let code = format!("pyautogui.moveRel(xOffset={dx}, yOffset={dy})");
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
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
            let btn_lit = python_str_literal(button.as_str());
            let code = format!("pyautogui.mouseDown(x={x}, y={y}, button={btn_lit})");
            let payload = Self::py_execute_payload(&code);
            let res = check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)?;
            if let Ok(mut st) = self.input_state.lock() {
                st.set_button_down(button);
            }
            Ok(res)
        })
    }

    fn mouse_up(&self, x: i32, y: i32, button: ClickButton) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            validate_coords(x, y)?;
            let btn_lit = python_str_literal(button.as_str());
            let code = format!("pyautogui.mouseUp(x={x}, y={y}, button={btn_lit})");
            let payload = Self::py_execute_payload(&code);
            let res = check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)?;
            if let Ok(mut st) = self.input_state.lock() {
                st.set_button_up(button);
            }
            Ok(res)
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
        Box::pin(async move {
            validate_coords(from_x, from_y)?;
            validate_coords(to_x, to_y)?;
            let code =
                build_mouse_drag_script(from_x, from_y, to_x, to_y, button, duration_ms, steps);
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
        })
    }

    fn key_press(&self, key: &str, hold_ms: u32) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            if hold_ms > 25_000 {
                return Err(CuError::InvalidInput(format!(
                    "hold_ms {hold_ms} exceeds maximum 25000ms"
                )));
            }
            let py_key = normalize_pyautogui_key(&key)?;
            let code = build_key_press_script(&py_key, hold_ms);
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
        })
    }

    fn key_down(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            let py_key = normalize_pyautogui_key(&key)?;
            let key_lit = python_str_literal(&py_key);
            let code = format!("pyautogui.keyDown({key_lit})");
            let payload = Self::py_execute_payload(&code);
            let res = check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)?;
            if let Ok(mut st) = self.input_state.lock() {
                st.set_key_down(&key);
            }
            Ok(res)
        })
    }

    fn key_up(&self, key: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
        let key = key.to_string();
        Box::pin(async move {
            let py_key = normalize_pyautogui_key(&key)?;
            let key_lit = python_str_literal(&py_key);
            let code = format!("pyautogui.keyUp({key_lit})");
            let payload = Self::py_execute_payload(&code);
            let res = check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)?;
            if let Ok(mut st) = self.input_state.lock() {
                st.set_key_up(&key);
            }
            Ok(res)
        })
    }

    fn release_all_inputs(&self) -> BoxFuture<'_, CuResult<ExecResult>> {
        Box::pin(async move {
            let (buttons, keys) = match self.input_state.lock() {
                Ok(mut st) => st.take_all_held(),
                Err(_) => {
                    return Err(CuError::Backend(
                        "OSWorld input state mutex poisoned".to_string(),
                    ));
                }
            };
            if buttons.is_empty() && keys.is_empty() {
                return Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                });
            }
            let mut lines = Vec::with_capacity(buttons.len() + keys.len());
            for button in buttons {
                lines.push(format!(
                    "pyautogui.mouseUp(button={})",
                    python_str_literal(button.as_str())
                ));
            }
            for key in keys.into_iter().rev() {
                if let Ok(py_key) = normalize_pyautogui_key(&key) {
                    lines.push(format!("pyautogui.keyUp({})", python_str_literal(&py_key)));
                }
            }
            if lines.is_empty() {
                return Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                });
            }
            let code = lines.join("\n");
            let payload = Self::py_execute_payload(&code);
            check_exec_result(post_execute(&self.client, &self.vm_url, &payload).await?)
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
                        .is_some_and(|wid| window_id_matches(wid, window_id))
                })
                .ok_or_else(|| {
                    CuError::InvalidInput(format!("unknown window_id: {window_id:?}"))
                })?;
            let xml = get_accessibility(&self.client, &self.vm_url).await?;
            prune_a11y_xml_for_window(&xml, &target)
        })
    }

    fn focused_node(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::A11yNode>>> {
        Box::pin(async move { Ok(self.read_a11y().await?.focused_node().cloned()) })
    }
}

impl OsWorldBackend {
    /// Validates `target` and launches it detached inside the OSWorld guest VM
    /// via `nohup xdg-open ... >/dev/null 2>&1 &`.
    pub async fn open_target(&self, target: &str) -> CuResult<ExecResult> {
        let validated = axp_cu_core::validate_open_target(target)?;
        let escaped = validated.replace('\'', "'\\''");
        let cmd = format!("nohup xdg-open '{escaped}' >/dev/null 2>&1 &");
        self.exec_shell(&cmd).await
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

/// Builds a Python script that reads the X11 clipboard via `xclip` and prints `B64:<encoded>`.
#[must_use]
pub fn build_read_clipboard_script() -> String {
    concat!(
        "import base64, subprocess\n",
        "try:\n",
        "    proc = subprocess.run(['xclip', '-selection', 'clipboard', '-o'], capture_output=True)\n",
        "except FileNotFoundError as exc:\n",
        "    raise RuntimeError('xclip is not installed') from exc\n",
        "if proc.returncode == 0 and proc.stdout:\n",
        "    print('B64:' + base64.b64encode(proc.stdout).decode('ascii'))\n",
    )
    .to_string()
}

/// Builds a Python script that writes UTF-8 text to the X11 clipboard via `xclip`.
#[must_use]
pub fn build_write_clipboard_script(text: &str) -> String {
    let encoded = STANDARD.encode(text.as_bytes());
    format!(
        "import base64, subprocess\n\
         data = base64.b64decode('{encoded}')\n\
         try:\n\
             subprocess.run(['xclip', '-selection', 'clipboard', '-i'], input=data, check=True)\n\
         except FileNotFoundError as exc:\n\
             raise RuntimeError('xclip is not installed') from exc\n"
    )
}

impl Clipboard for OsWorldBackend {
    fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
        Box::pin(async move {
            let script = build_read_clipboard_script();
            let escaped = script.replace('\'', "'\"'\"'");
            let cmd = format!("python3 -c '{escaped}'");
            let res = self.exec_shell(&cmd).await?;
            if res.returncode != 0 {
                return Err(CuError::Backend(format!(
                    "osworld clipboard read failed (rc={}): {}",
                    res.returncode,
                    if !res.error.is_empty() {
                        &res.error
                    } else {
                        &res.output
                    }
                )));
            }
            for line in res.output.lines() {
                if let Some(b64) = line.trim().strip_prefix("B64:") {
                    if b64.is_empty() {
                        return Ok(None);
                    }
                    let bytes = STANDARD
                        .decode(b64)
                        .map_err(|e| CuError::Backend(format!("invalid clipboard base64: {e}")))?;
                    if bytes.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
            }
            Ok(None)
        })
    }

    fn write_clipboard<'a>(&'a self, text: &'a str) -> BoxFuture<'a, CuResult<()>> {
        Box::pin(async move {
            if text.contains('\0') {
                return Err(CuError::InvalidInput(
                    "clipboard text must not contain NUL bytes".to_string(),
                ));
            }
            let script = build_write_clipboard_script(text);
            let escaped = script.replace('\'', "'\"'\"'");
            let cmd = format!("python3 -c '{escaped}'");
            let res = self.exec_shell(&cmd).await?;
            if res.returncode != 0 {
                return Err(CuError::Backend(format!(
                    "osworld clipboard write failed (rc={}): {}",
                    res.returncode,
                    if !res.error.is_empty() {
                        &res.error
                    } else {
                        &res.output
                    }
                )));
            }
            Ok(())
        })
    }
}

/// Builds a Python script that lists windows via `wmctrl -lGp` and prints JSON to stdout.
#[must_use]
pub fn build_list_windows_script() -> String {
    r#"import json, os, subprocess
_btime = None
_clk = None
try:
    _clk = os.sysconf("SC_CLK_TCK")
    with open("/proc/stat", "r") as _f:
        for _line in _f:
            if _line.startswith("btime "):
                _btime = int(_line.split()[1])
                break
except Exception:
    pass
def _proc_start_ms(pid):
    if not _clk or _btime is None or pid <= 0:
        return None
    try:
        with open(f"/proc/{pid}/stat", "r") as _f:
            stat = _f.read()
        idx = stat.rfind(")")
        if idx < 0:
            return None
        after = stat[idx + 1:].split()
        starttime = int(after[19])
        return _btime * 1000 + (starttime * 1000) // _clk
    except Exception:
        return None
out = subprocess.check_output(["wmctrl", "-lGp"], text=True)
wins = []
for line in out.splitlines():
    parts = line.split(None, 8)
    if len(parts) < 9:
        continue
    wid, desktop, pid, x, y, w, h, _host, title = parts
    x, y, w, h = int(x), int(y), int(w), int(h)
    if desktop == "-1" and (w <= 0 or h <= 0):
        continue
    pid_v = int(pid)
    wins.append({
        "window_id": wid,
        "pid": pid_v if pid_v > 0 else None,
        "process_start_time_ms": _proc_start_ms(pid_v) if pid_v > 0 else None,
        "bounds": {"x": x, "y": y, "width": w, "height": h} if (w > 0 and h > 0) else None,
        "title": title,
    })
print(json.dumps(wins))"#
        .to_string()
}

/// Builds a Python script that focuses `window_id` via `wmctrl -ia` with `xdotool windowactivate` fallback.
#[must_use]
pub fn build_focus_window_script(window_id: &str) -> String {
    let wid_json = serde_json::to_string(window_id).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"import json, subprocess, sys
wid = {wid_json}
r = subprocess.run(["wmctrl", "-ia", wid], capture_output=True, text=True)
if r.returncode != 0:
    r2 = subprocess.run(["xdotool", "windowactivate", "--sync", wid], capture_output=True, text=True)
    if r2.returncode != 0:
        sys.stderr.write(r2.stderr or r.stderr)
        sys.exit(r2.returncode)
print(json.dumps({{"ok": True}}))"#
    )
}

impl WindowManager for OsWorldBackend {
    fn list_windows(&self) -> BoxFuture<'_, CuResult<Vec<WindowInfo>>> {
        Box::pin(async move {
            let script = build_list_windows_script();
            let res = post_execute(
                &self.client,
                &self.vm_url,
                &json!({ "command": ["python3", "-c", script] }),
            )
            .await?;
            if res.returncode != 0 {
                return Err(CuError::Backend(format!(
                    "osworld list_windows failed (rc={}): {}",
                    res.returncode,
                    if !res.error.is_empty() {
                        &res.error
                    } else {
                        &res.output
                    }
                )));
            }
            let parsed: Vec<Value> = serde_json::from_str(res.output.trim())
                .map_err(|e| CuError::Backend(format!("failed to parse list_windows JSON: {e}")))?;
            let mut windows = Vec::with_capacity(parsed.len());
            for item in parsed {
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let window_id = item
                    .get("window_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                let pid = item
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok());
                let process_start_time_ms =
                    item.get("process_start_time_ms").and_then(Value::as_u64);
                let bounds = item.get("bounds").and_then(|b| {
                    let x = i32::try_from(b.get("x").and_then(Value::as_i64)?).ok()?;
                    let y = i32::try_from(b.get("y").and_then(Value::as_i64)?).ok()?;
                    let width = u32::try_from(b.get("width").and_then(Value::as_u64)?).ok()?;
                    let height = u32::try_from(b.get("height").and_then(Value::as_u64)?).ok()?;
                    Some(Rect {
                        x,
                        y,
                        width,
                        height,
                    })
                });
                windows.push(WindowInfo {
                    title,
                    bounds,
                    focused: false,
                    coord_space: InputCoordSpace::PhysicalPixels,
                    window_id,
                    app_name: None,
                    pid,
                    process_start_time_ms,
                });
            }
            Ok(windows)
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
            let windows = self.list_windows().await?;
            let matched = match_window(&windows, id_or_title)
                .cloned()
                .ok_or_else(|| {
                    CuError::InvalidInput(format!("no matching window for {id_or_title:?}"))
                })?;
            let wid = matched
                .window_id
                .as_deref()
                .ok_or_else(|| CuError::Backend("matched window has no window_id".to_string()))?;
            let script = build_focus_window_script(wid);
            let res = post_execute(
                &self.client,
                &self.vm_url,
                &json!({ "command": ["python3", "-c", script] }),
            )
            .await?;
            if res.returncode != 0 {
                return Err(CuError::Backend(format!(
                    "osworld focus_window failed (rc={}): {}",
                    res.returncode,
                    if !res.error.is_empty() {
                        &res.error
                    } else {
                        &res.output
                    }
                )));
            }
            Ok(matched)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_pyautogui_keys_and_builds_atomic_scripts() {
        assert_eq!(normalize_pyautogui_key("Right").unwrap(), "right");
        assert_eq!(normalize_pyautogui_key("Return").unwrap(), "enter");
        assert_eq!(normalize_pyautogui_key("Escape").unwrap(), "esc");
        assert_eq!(normalize_pyautogui_key("Page_Up").unwrap(), "pageup");
        assert_eq!(normalize_pyautogui_key("Prior").unwrap(), "pageup");
        assert_eq!(normalize_pyautogui_key("Next").unwrap(), "pagedown");
        assert_eq!(normalize_pyautogui_key("Shift_L").unwrap(), "shift");
        assert_eq!(normalize_pyautogui_key("Control_L").unwrap(), "ctrl");
        assert_eq!(normalize_pyautogui_key("Shift_R").unwrap(), "shiftright");
        assert_eq!(normalize_pyautogui_key("Meta").unwrap(), "win");
        assert_eq!(normalize_pyautogui_key(" ").unwrap(), "space");
        assert_eq!(normalize_pyautogui_key("spacebar").unwrap(), "space");
        assert_eq!(normalize_pyautogui_key("a").unwrap(), "a");
        assert_eq!(normalize_pyautogui_key("A").unwrap(), "a");
        assert_eq!(normalize_pyautogui_key("kp_enter").unwrap(), "enter");
        assert_eq!(normalize_pyautogui_key("bs").unwrap(), "backspace");
        assert_eq!(normalize_pyautogui_key("ins").unwrap(), "insert");
        assert_eq!(normalize_pyautogui_key("menu").unwrap(), "apps");
        assert_eq!(normalize_pyautogui_key("minus").unwrap(), "-");
        assert_eq!(normalize_pyautogui_key("equals").unwrap(), "=");
        assert_eq!(normalize_pyautogui_key("grave").unwrap(), "`");
        assert!(normalize_pyautogui_key("bad key").is_err());

        let drag = build_mouse_drag_script(10, 20, 110, 220, ClickButton::Left, 200, 5);
        assert!(drag.contains("pyautogui.mouseDown(x=10, y=20, button=\"left\")"));
        assert!(drag.contains("finally:"));
        assert!(drag.contains("pyautogui.mouseUp(x=110, y=220, button=\"left\")"));

        let hold = build_key_press_script("w", 150);
        assert!(hold.contains("pyautogui.keyDown(\"w\")"));
        assert!(hold.contains("time.sleep(0.150000)"));
        assert!(hold.contains("pyautogui.keyUp(\"w\")"));

        let clip = build_clipboard_type_script("café 🚀", true, true);
        assert!(clip.contains("shutil.which('xclip')"));
        assert!(clip.contains("pyautogui.hotkey('ctrl', 'v')"));
        assert!(clip.contains("pyautogui.write(_txt, interval=0.02)"));
    }

    #[test]
    fn w3c_and_llm_key_parity_for_osworld() {
        let cases = [
            ("ArrowUp", "up"),
            ("arrowdown", "down"),
            ("ArrowLeft", "left"),
            ("ARROWRIGHT", "right"),
            ("Up", "up"),
            ("Down", "down"),
            ("Left", "left"),
            ("Right", "right"),
            ("Enter", "enter"),
            ("Return", "enter"),
            ("Escape", "esc"),
            ("Esc", "esc"),
            ("Tab", "tab"),
            ("Backspace", "backspace"),
            ("Delete", "delete"),
            ("Del", "del"),
            ("Insert", "insert"),
            ("Ins", "insert"),
            ("Home", "home"),
            ("End", "end"),
            ("PageUp", "pageup"),
            ("PageDown", "pagedown"),
            (" ", "space"),
            ("Space", "space"),
            ("Spacebar", "space"),
            ("Control", "ctrl"),
            ("Ctrl", "ctrl"),
            ("primary", "ctrl"),
            ("Shift", "shift"),
            ("Alt", "alt"),
            ("AltGraph", "altright"),
            ("Meta", "win"),
            ("Super", "win"),
            ("Win", "win"),
            ("Command", "win"),
            ("Cmd", "win"),
            ("OS", "win"),
            ("CapsLock", "capslock"),
            ("NumLock", "numlock"),
            ("ScrollLock", "scrolllock"),
            ("PrintScreen", "printscreen"),
            ("Pause", "pause"),
            ("ContextMenu", "apps"),
            ("Menu", "apps"),
            ("F1", "f1"),
            ("F12", "f12"),
        ];

        for (input, expected) in cases {
            assert_eq!(
                normalize_pyautogui_key(input).unwrap(),
                expected,
                "pyautogui mismatch for {input:?}"
            );
        }
    }

    #[test]
    fn builds_clipboard_scripts() {
        let read_script = build_read_clipboard_script();
        assert!(read_script.contains("xclip"));
        assert!(read_script.contains("B64:"));

        let write_script = build_write_clipboard_script("hello 🌍");
        let expected_b64 = STANDARD.encode("hello 🌍".as_bytes());
        assert!(write_script.contains(&expected_b64));
        assert!(write_script.contains("xclip"));
    }

    #[test]
    fn write_clipboard_rejects_nul_bytes() {
        use std::task::{Context, Poll, Waker};
        let backend = OsWorldBackend::new("http://127.0.0.1:5000").expect("backend");
        let mut fut = backend.write_clipboard("bad\0text");
        let mut cx = Context::from_waker(Waker::noop());
        let res = match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => val,
            Poll::Pending => panic!("expected immediate NUL rejection"),
        };
        assert!(matches!(res, Err(CuError::InvalidInput(_))));
    }

    #[test]
    fn builds_window_manager_scripts() {
        let list_script = build_list_windows_script();
        assert!(list_script.contains("wmctrl"));
        assert!(list_script.contains("-lGp"));
        assert!(list_script.contains("json.dumps"));

        let focus_script = build_focus_window_script("0x01a00003");
        assert!(focus_script.contains("wmctrl"));
        assert!(focus_script.contains("xdotool"));
        assert!(focus_script.contains("0x01a00003"));
    }

    #[test]
    fn focus_window_rejects_empty_and_nul() {
        use std::task::{Context, Poll, Waker};
        let backend = OsWorldBackend::new("http://127.0.0.1:5000").expect("backend");
        let mut cx = Context::from_waker(Waker::noop());
        for bad in ["", "   ", "bad\0id", "bad\nid"] {
            let mut fut = backend.focus_window(bad);
            let res = match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("expected immediate InvalidInput for {bad:?}"),
            };
            assert!(matches!(res, Err(CuError::InvalidInput(_))));
        }
    }

    #[test]
    fn build_permission_report_maps_probe_results() {
        let ok = build_permission_report(
            "http://127.0.0.1:5000",
            Ok("GET /screenshot responded HTTP 200 OK".to_string()),
            Err("GET /accessibility returned HTTP 500".to_string()),
        );
        assert_eq!(ok.backend, "osworld");
        assert_eq!(ok.screen_capture.state, PermissionState::Granted);
        assert_eq!(ok.accessibility.state, PermissionState::Unavailable);
        assert_eq!(ok.input_injection.state, PermissionState::Granted);
        assert!(ok.ready);

        let down = build_permission_report(
            "http://127.0.0.1:5000",
            Err("connection refused".to_string()),
            Err("connection refused".to_string()),
        );
        assert_eq!(down.screen_capture.state, PermissionState::Unavailable);
        assert_eq!(down.input_injection.state, PermissionState::Unavailable);
        assert!(!down.ready);
    }

    #[tokio::test]
    async fn check_permissions_handles_unreachable_and_live_vm_without_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let dead_addr = listener.local_addr().expect("local_addr");
        drop(listener);

        let dead_backend =
            OsWorldBackend::new(format!("http://{dead_addr}")).expect("valid vm url");
        let dead_report = dead_backend
            .check_permissions()
            .await
            .expect("check_permissions must never return Err");
        assert_eq!(dead_report.backend, "osworld");
        assert_eq!(
            dead_report.screen_capture.state,
            PermissionState::Unavailable
        );
        assert_eq!(
            dead_report.accessibility.state,
            PermissionState::Unavailable
        );
        assert!(!dead_report.ready);

        let server = std::net::TcpListener::bind("127.0.0.1:0").expect("bind live test server");
        let live_addr = server.local_addr().expect("live addr");
        let srv_handle = std::thread::spawn(move || {
            use std::io::{Read, Write};
            for _ in 0..2 {
                if let Ok((mut sock, _)) = server.accept() {
                    let mut buf = [0u8; 512];
                    let _ = sock.read(&mut buf);
                    let _ = sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    );
                    let _ = sock.flush();
                }
            }
        });

        let live_backend =
            OsWorldBackend::new(format!("http://{live_addr}")).expect("valid live vm url");
        let live_report = live_backend
            .check_permissions()
            .await
            .expect("check_permissions against live server");
        assert_eq!(live_report.screen_capture.state, PermissionState::Granted);
        assert_eq!(live_report.accessibility.state, PermissionState::Granted);
        assert_eq!(live_report.input_injection.state, PermissionState::Granted);
        assert!(live_report.ready);
        let _ = srv_handle.join();
    }

    #[tokio::test]
    async fn osworld_monitor_unknown_id_returns_invalid_input() {
        let backend = OsWorldBackend::new("http://127.0.0.1:5000").expect("valid vm url");
        assert!(matches!(
            backend.capture_monitor("monitor-1").await,
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            backend.capture_monitor_raw("monitor-1").await,
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            backend.capture_monitor_raw("primary").await,
            Ok(None)
        ));
    }
}
