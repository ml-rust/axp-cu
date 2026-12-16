use std::time::Duration;

use axp_cu_core::{CuError, CuResult, RawFrame, Screenshot, convert_to_rgb8};
use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use tokio::process::Command;

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);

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

    Err(CuError::Backend(format!(
        "all screenshot capture commands failed for {session:?}: {}",
        errors.join("; ")
    )))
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
}
