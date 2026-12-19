use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axp_cu_core::{
    CuError, CuResult, DisplayGeometry, InputCoordSpace, MonitorInfo, RawFrame, Screenshot,
    convert_to_rgb8,
};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use tokio::process::Command;

pub(crate) const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

/// Active Linux display server session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayServer {
    Wayland,
    X11,
}

/// Command specification for capturing a PNG screenshot to stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureCommand {
    pub program: &'static str,
    pub args: Vec<String>,
}

/// Detects the active display server from environment variable values.
#[must_use]
pub fn detect_display_server_from_env(
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
    display: Option<&str>,
) -> DisplayServer {
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        return DisplayServer::Wayland;
    }
    let has_x11_display = display.is_some_and(|v| !v.trim().is_empty());
    if !has_x11_display
        && xdg_session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"))
    {
        return DisplayServer::Wayland;
    }
    DisplayServer::X11
}

/// Detects the active Linux display server from the process environment.
#[must_use]
pub fn detect_display_server() -> DisplayServer {
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let session_type = std::env::var("XDG_SESSION_TYPE").ok();
    let display = std::env::var("DISPLAY").ok();
    detect_display_server_from_env(
        wayland.as_deref(),
        session_type.as_deref(),
        display.as_deref(),
    )
}

/// Builds candidate screenshot capture commands for the given display server and optional X11 display.
#[must_use]
pub fn build_capture_commands_for_display(
    session: DisplayServer,
    x11_display: Option<&str>,
) -> Vec<CaptureCommand> {
    match session {
        DisplayServer::Wayland => vec![CaptureCommand {
            program: "grim",
            args: vec!["-t".to_string(), "png".to_string(), "-".to_string()],
        }],
        DisplayServer::X11 => {
            let display_target = x11_display
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(":0");
            vec![
                CaptureCommand {
                    program: "scrot",
                    args: vec!["-o".to_string(), "-".to_string()],
                },
                CaptureCommand {
                    program: "import",
                    args: vec![
                        "-window".to_string(),
                        "root".to_string(),
                        "png:-".to_string(),
                    ],
                },
                CaptureCommand {
                    program: "ffmpeg",
                    args: vec![
                        "-hide_banner".to_string(),
                        "-loglevel".to_string(),
                        "error".to_string(),
                        "-f".to_string(),
                        "x11grab".to_string(),
                        "-i".to_string(),
                        display_target.to_string(),
                        "-frames:v".to_string(),
                        "1".to_string(),
                        "-f".to_string(),
                        "image2".to_string(),
                        "-vcodec".to_string(),
                        "png".to_string(),
                        "-".to_string(),
                    ],
                },
            ]
        }
    }
}

/// Builds candidate screenshot capture commands using default display settings.
#[must_use]
pub fn build_capture_commands(session: DisplayServer) -> Vec<CaptureCommand> {
    build_capture_commands_for_display(session, None)
}

/// Captures a PNG screenshot using the first available tool for `session`.
pub async fn capture_screen(session: DisplayServer) -> CuResult<Screenshot> {
    let x11_display = match session {
        DisplayServer::X11 => std::env::var("DISPLAY").ok(),
        DisplayServer::Wayland => None,
    };
    let candidates = build_capture_commands_for_display(session, x11_display.as_deref());
    let mut errors = Vec::with_capacity(candidates.len());

    for cmd in candidates {
        let fut = Command::new(cmd.program)
            .args(&cmd.args)
            .kill_on_drop(true)
            .output();

        match tokio::time::timeout(CAPTURE_TIMEOUT, fut).await {
            Ok(Ok(output)) if output.status.success() && !output.stdout.is_empty() => {
                let dims = axp_cu_core::parse_image_dimensions(&output.stdout);
                return Ok(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes: output.stdout,
                    width: dims.map(|d| d.0),
                    height: dims.map(|d| d.1),
                });
            }
            Ok(Ok(output)) => {
                let code = output.status.code().unwrap_or(-1);
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
                if stderr.is_empty() {
                    errors.push(format!("{} exited with {code} (empty output)", cmd.program));
                } else {
                    errors.push(format!("{} exited with {code}: {stderr}", cmd.program));
                }
            }
            Ok(Err(err)) => {
                errors.push(format!("{} failed: {err}", cmd.program));
            }
            Err(_) => {
                errors.push(format!(
                    "{} timed out after {}s",
                    cmd.program,
                    CAPTURE_TIMEOUT.as_secs()
                ));
            }
        }
    }

    if session == DisplayServer::Wayland {
        for (program, flag) in [("spectacle", "-o"), ("gnome-screenshot", "-f")] {
            let Some(tmp) = TempShotDir::create(program) else {
                errors.push(format!("{program}: failed to create private temp dir"));
                continue;
            };
            let path_str = tmp.file.to_string_lossy().into_owned();
            let args: Vec<&str> = if program == "spectacle" {
                vec!["-b", "-n", flag, &path_str]
            } else {
                vec![flag, &path_str]
            };
            if let Some(shot) = capture_via_temp_file(program, &args, &tmp.file, &mut errors).await
            {
                return Ok(shot);
            }
        }
    }

    Err(CuError::Backend(format!(
        "all screenshot capture commands failed for {session:?}: {}",
        errors.join("; ")
    )))
}

struct TempShotDir {
    dir: PathBuf,
    file: PathBuf,
}

impl TempShotDir {
    fn create(prefix: &str) -> Option<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for _ in 0..8 {
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("axp-cu-{prefix}-{pid}-{nanos}-{seq}"));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            if builder.create(&dir).is_ok() {
                let file = dir.join("shot.png");
                return Some(Self { dir, file });
            }
        }
        None
    }
}

impl Drop for TempShotDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

async fn capture_via_temp_file(
    program: &str,
    args: &[&str],
    path: &std::path::Path,
    errors: &mut Vec<String>,
) -> Option<Screenshot> {
    let fut = Command::new(program).args(args).kill_on_drop(true).output();
    match tokio::time::timeout(CAPTURE_TIMEOUT, fut).await {
        Ok(Ok(output)) if output.status.success() => match tokio::fs::read(path).await {
            Ok(bytes) if !bytes.is_empty() => {
                let dims = axp_cu_core::parse_image_dimensions(&bytes);
                Some(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes,
                    width: dims.map(|d| d.0),
                    height: dims.map(|d| d.1),
                })
            }
            Ok(_) => {
                errors.push(format!("{program} wrote empty file"));
                None
            }
            Err(err) => {
                errors.push(format!("{program} temp read failed: {err}"));
                None
            }
        },
        Ok(Ok(output)) => {
            let code = output.status.code().unwrap_or(-1);
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            if stderr.is_empty() {
                errors.push(format!("{program} exited with {code}"));
            } else {
                errors.push(format!("{program} exited with {code}: {stderr}"));
            }
            None
        }
        Ok(Err(err)) => {
            errors.push(format!("{program} failed: {err}"));
            None
        }
        Err(_) => {
            errors.push(format!(
                "{program} timed out after {}s",
                CAPTURE_TIMEOUT.as_secs()
            ));
            None
        }
    }
}

/// Validates a Wayland output name before passing it to `grim -o`.
#[must_use]
pub fn is_valid_wayland_output_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

#[allow(clippy::too_many_arguments)]
fn monitor_from_rect(
    idx: usize,
    name: String,
    is_primary: bool,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
) -> MonitorInfo {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    MonitorInfo {
        id: format!("monitor-{idx}"),
        name,
        is_primary,
        geometry: DisplayGeometry {
            origin_x: x,
            origin_y: y,
            width_pt: width,
            height_pt: height,
            scale_factor: scale as f32,
            physical_origin_x: x,
            physical_origin_y: y,
            physical_width: width,
            physical_height: height,
            input_space: InputCoordSpace::PhysicalPixels,
        },
    }
}

fn ensure_primary_monitor(monitors: &mut [MonitorInfo]) {
    if !monitors.is_empty() && !monitors.iter().any(|m| m.is_primary) {
        monitors[0].is_primary = true;
    }
}

/// Parses `wlr-randr --json` output into [`MonitorInfo`] entries.
pub fn parse_wlr_randr_json(raw: &str) -> CuResult<Vec<MonitorInfo>> {
    let arr: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| CuError::Protocol(format!("invalid wlr-randr JSON: {e}")))?;

    let mut monitors = Vec::new();
    for item in arr {
        if item.get("enabled").and_then(serde_json::Value::as_bool) == Some(false) {
            continue;
        }
        let Some(name) = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let pos = item.get("position");
        let x = pos
            .and_then(|p| p.get("x"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let y = pos
            .and_then(|p| p.get("y"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let current_mode = item
            .get("modes")
            .and_then(serde_json::Value::as_array)
            .and_then(|modes| {
                modes
                    .iter()
                    .find(|m| m.get("current").and_then(serde_json::Value::as_bool) == Some(true))
                    .or_else(|| modes.first())
            });
        let width = current_mode
            .and_then(|m| m.get("width"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let height = current_mode
            .and_then(|m| m.get("height"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        if width == 0 || height == 0 {
            continue;
        }
        let scale = item
            .get("scale")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        let idx = monitors.len();
        monitors.push(monitor_from_rect(
            idx, name, false, x, y, width, height, scale,
        ));
    }
    ensure_primary_monitor(&mut monitors);
    Ok(monitors)
}

/// Parses `hyprctl monitors -j` output into [`MonitorInfo`] entries.
pub fn parse_hyprctl_monitors_json(raw: &str) -> CuResult<Vec<MonitorInfo>> {
    let arr: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| CuError::Protocol(format!("invalid hyprctl monitors JSON: {e}")))?;

    let mut monitors = Vec::new();
    for item in arr {
        if item.get("disabled").and_then(serde_json::Value::as_bool) == Some(true) {
            continue;
        }
        let Some(name) = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let x = item
            .get("x")
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let y = item
            .get("y")
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let width = item
            .get("width")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let height = item
            .get("height")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        if width == 0 || height == 0 {
            continue;
        }
        let scale = item
            .get("scale")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        let is_primary = item
            .get("focused")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let idx = monitors.len();
        monitors.push(monitor_from_rect(
            idx, name, is_primary, x, y, width, height, scale,
        ));
    }
    ensure_primary_monitor(&mut monitors);
    Ok(monitors)
}

/// Parses `swaymsg -t get_outputs` output into [`MonitorInfo`] entries.
pub fn parse_sway_outputs_json(raw: &str) -> CuResult<Vec<MonitorInfo>> {
    let arr: Vec<serde_json::Value> = serde_json::from_str(raw)
        .map_err(|e| CuError::Protocol(format!("invalid sway outputs JSON: {e}")))?;

    let mut monitors = Vec::new();
    for item in arr {
        if item.get("active").and_then(serde_json::Value::as_bool) == Some(false) {
            continue;
        }
        let Some(name) = item
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let rect = item.get("rect");
        let x = rect
            .and_then(|r| r.get("x"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let y = rect
            .and_then(|r| r.get("y"))
            .and_then(serde_json::Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        let width = rect
            .and_then(|r| r.get("width"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let height = rect
            .and_then(|r| r.get("height"))
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        if width == 0 || height == 0 {
            continue;
        }
        let scale = item
            .get("scale")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(1.0);
        let is_primary = item
            .get("primary")
            .and_then(serde_json::Value::as_bool)
            .or_else(|| item.get("focused").and_then(serde_json::Value::as_bool))
            .unwrap_or(false);
        let idx = monitors.len();
        monitors.push(monitor_from_rect(
            idx, name, is_primary, x, y, width, height, scale,
        ));
    }
    ensure_primary_monitor(&mut monitors);
    Ok(monitors)
}

/// Lists Wayland monitors by probing `wlr-randr --json`, `hyprctl monitors -j`, or `swaymsg -t get_outputs`.
pub(crate) async fn list_monitors_wayland() -> Vec<MonitorInfo> {
    type MonitorProbe = (
        &'static str,
        &'static [&'static str],
        fn(&str) -> CuResult<Vec<MonitorInfo>>,
    );
    let probes: [MonitorProbe; 3] = [
        ("wlr-randr", &["--json"], parse_wlr_randr_json),
        ("hyprctl", &["monitors", "-j"], parse_hyprctl_monitors_json),
        ("swaymsg", &["-t", "get_outputs"], parse_sway_outputs_json),
    ];

    for (program, args, parser) in probes {
        let fut = Command::new(program).args(args).kill_on_drop(true).output();
        if let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(3), fut).await
            && output.status.success()
            && let Ok(text) = std::str::from_utf8(&output.stdout)
            && let Ok(monitors) = parser(text)
            && !monitors.is_empty()
        {
            return monitors;
        }
    }
    Vec::new()
}

/// Captures a specific Wayland output via `grim -o <output_name> -t png -`.
pub(crate) async fn capture_monitor_wayland(output_name: &str) -> CuResult<Screenshot> {
    if !is_valid_wayland_output_name(output_name) {
        return Err(CuError::InvalidInput(format!(
            "invalid Wayland output name: {output_name}"
        )));
    }
    let fut = Command::new("grim")
        .args(["-o", output_name, "-t", "png", "-"])
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(CAPTURE_TIMEOUT, fut).await {
        Ok(Ok(output)) if output.status.success() && !output.stdout.is_empty() => {
            let dims = axp_cu_core::parse_image_dimensions(&output.stdout);
            Ok(Screenshot {
                mime_type: "image/png".to_string(),
                bytes: output.stdout,
                width: dims.map(|d| d.0),
                height: dims.map(|d| d.1),
            })
        }
        Ok(Ok(output)) => {
            let code = output.status.code().unwrap_or(-1);
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(CuError::Backend(format!(
                "grim -o {output_name} exited with {code}: {stderr}"
            )))
        }
        Ok(Err(err)) => Err(CuError::Backend(format!("grim failed: {err}"))),
        Err(_) => Err(CuError::Backend(format!(
            "grim timed out after {}s",
            CAPTURE_TIMEOUT.as_secs()
        ))),
    }
}

/// Encodes a [`RawFrame`] into an opaque RGB8 PNG [`Screenshot`].
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn encode_raw_frame_png(frame: &RawFrame) -> CuResult<Screenshot> {
    let rgb = convert_to_rgb8(&frame.bytes, frame.width, frame.height, frame.format)?;
    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
        .map_err(|err| CuError::Backend(format!("PNG encoding failed: {err}")))?;
    Ok(Screenshot {
        mime_type: "image/png".to_string(),
        bytes: png_bytes,
        width: Some(frame.width),
        height: Some(frame.height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wayland_from_wayland_display() {
        assert_eq!(
            detect_display_server_from_env(Some("wayland-0"), None, Some(":0")),
            DisplayServer::Wayland
        );
    }

    #[test]
    fn detects_wayland_from_xdg_session_type_without_x11_display() {
        assert_eq!(
            detect_display_server_from_env(None, Some("wayland"), None),
            DisplayServer::Wayland
        );
        assert_eq!(
            detect_display_server_from_env(Some(""), Some("Wayland"), Some("")),
            DisplayServer::Wayland
        );
    }

    #[test]
    fn detects_x11_when_display_set_or_empty_env() {
        assert_eq!(
            detect_display_server_from_env(None, Some("x11"), Some(":0")),
            DisplayServer::X11
        );
        assert_eq!(
            detect_display_server_from_env(None, None, None),
            DisplayServer::X11
        );
    }

    #[test]
    fn builds_wayland_capture_command() {
        let cmds = build_capture_commands(DisplayServer::Wayland);
        assert_eq!(
            cmds,
            vec![CaptureCommand {
                program: "grim",
                args: vec!["-t".into(), "png".into(), "-".into()],
            }]
        );
    }

    #[test]
    fn builds_x11_capture_commands_in_priority_order() {
        let cmds = build_capture_commands_for_display(DisplayServer::X11, Some(":1"));
        assert_eq!(cmds.len(), 3);
        assert_eq!(cmds[0].program, "scrot");
        assert_eq!(cmds[0].args, vec!["-o", "-"]);
        assert_eq!(cmds[1].program, "import");
        assert_eq!(cmds[1].args, vec!["-window", "root", "png:-"]);
        assert_eq!(cmds[2].program, "ffmpeg");
        assert!(cmds[2].args.windows(2).any(|w| w == ["-f", "x11grab"]));
        assert!(cmds[2].args.windows(2).any(|w| w == ["-i", ":1"]));
    }

    #[test]
    fn parse_wlr_randr_json_extracts_enabled_monitors() {
        let json = r#"[
            {
                "name": "DP-1",
                "enabled": true,
                "position": {"x": 0, "y": 0},
                "scale": 1.0,
                "modes": [{"width": 1920, "height": 1080, "current": true}]
            },
            {
                "name": "HDMI-A-1",
                "enabled": false,
                "position": {"x": 1920, "y": 0},
                "modes": [{"width": 1280, "height": 720, "current": true}]
            },
            {
                "name": "DP-2",
                "enabled": true,
                "position": {"x": -1920, "y": 0},
                "scale": 2.0,
                "modes": [{"width": 3840, "height": 2160, "current": true}]
            }
        ]"#;
        let monitors = parse_wlr_randr_json(json).expect("valid wlr-randr json");
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[0].id, "monitor-0");
        assert_eq!(monitors[0].name, "DP-1");
        assert!(monitors[0].is_primary);
        assert_eq!(monitors[1].id, "monitor-1");
        assert_eq!(monitors[1].name, "DP-2");
        assert_eq!(monitors[1].geometry.origin_x, -1920);
        assert!((monitors[1].geometry.scale_factor - 2.0).abs() < f32::EPSILON);
    }

    #[test]
    fn parse_hyprctl_monitors_json_respects_focused_primary() {
        let json = r#"[
            {"name": "eDP-1", "x": 0, "y": 0, "width": 1920, "height": 1080, "scale": 1.5, "focused": false, "disabled": false},
            {"name": "DP-1", "x": 1920, "y": 0, "width": 2560, "height": 1440, "scale": 1.0, "focused": true, "disabled": false}
        ]"#;
        let monitors = parse_hyprctl_monitors_json(json).expect("valid hyprctl json");
        assert_eq!(monitors.len(), 2);
        assert!(!monitors[0].is_primary);
        assert!(monitors[1].is_primary);
        assert_eq!(monitors[1].name, "DP-1");
        assert_eq!(monitors[1].geometry.origin_x, 1920);
    }

    #[test]
    fn parse_sway_outputs_json_filters_inactive_and_preserves_primary() {
        let json = r#"[
            {"name": "eDP-1", "active": true, "primary": false, "scale": 1.0, "rect": {"x": 0, "y": 0, "width": 1920, "height": 1080}},
            {"name": "HDMI-A-1", "active": false, "primary": false, "rect": {"x": 1920, "y": 0, "width": 1920, "height": 1080}},
            {"name": "DP-1", "active": true, "primary": true, "scale": 1.25, "rect": {"x": 1920, "y": 0, "width": 2560, "height": 1440}}
        ]"#;
        let monitors = parse_sway_outputs_json(json).expect("valid sway json");
        assert_eq!(monitors.len(), 2);
        assert_eq!(monitors[1].name, "DP-1");
        assert!(monitors[1].is_primary);
    }

    #[test]
    fn wayland_output_name_validation_rejects_flags_and_spaces() {
        assert!(is_valid_wayland_output_name("DP-1"));
        assert!(is_valid_wayland_output_name("HDMI-A-1"));
        assert!(!is_valid_wayland_output_name(""));
        assert!(!is_valid_wayland_output_name("-o"));
        assert!(!is_valid_wayland_output_name("--help"));
        assert!(!is_valid_wayland_output_name("DP-1;rm"));
    }
}
