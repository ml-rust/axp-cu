//! Wayland XDG Desktop Portal integration (`Screenshot`, `RemoteDesktop`, `ScreenCast`).
//!
//! Pure URI parsing, temp-path cleanup guards, and evdev button mapping helpers
//! compile and run unit tests on every target OS. The `ashpd` / `zbus` portal
//! transport is gated on `all(target_os = "linux", feature = "wayland-portal")`.

use std::path::{Component, Path, PathBuf};
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
use std::time::Duration;

use axp_cu_core::{ClickButton, CuError, CuResult};
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
use axp_cu_core::{Screenshot, parse_image_dimensions};

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a `file://` URI returned by the XDG Screenshot portal into a local [`PathBuf`].
///
/// Rejects non-`file://` schemes, non-`localhost` authorities, invalid percent escapes,
/// non-UTF-8 sequences, NUL bytes, and `..` path traversal components.
pub fn parse_file_uri(uri: &str) -> CuResult<PathBuf> {
    let rest = uri.strip_prefix("file://").ok_or_else(|| {
        CuError::Protocol(format!(
            "portal screenshot URI must use file:// scheme: {uri:?}"
        ))
    })?;

    let Some(slash_idx) = rest.find('/') else {
        return Err(CuError::Protocol(format!(
            "portal screenshot URI missing path component: {uri:?}"
        )));
    };
    let authority = &rest[..slash_idx];
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return Err(CuError::Protocol(format!(
            "portal screenshot URI has non-local authority {authority:?}"
        )));
    }

    let encoded_path = &rest[slash_idx..];
    let bytes = encoded_path.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(CuError::Protocol(format!(
                    "portal screenshot URI has truncated percent escape: {uri:?}"
                )));
            }
            let hi = hex_nibble(bytes[i + 1]).ok_or_else(|| {
                CuError::Protocol(format!(
                    "portal screenshot URI has invalid percent escape: {uri:?}"
                ))
            })?;
            let lo = hex_nibble(bytes[i + 2]).ok_or_else(|| {
                CuError::Protocol(format!(
                    "portal screenshot URI has invalid percent escape: {uri:?}"
                ))
            })?;
            decoded_bytes.push((hi << 4) | lo);
            i += 3;
        } else {
            decoded_bytes.push(bytes[i]);
            i += 1;
        }
    }

    let decoded = String::from_utf8(decoded_bytes).map_err(|_| {
        CuError::Protocol("portal screenshot URI path is not valid UTF-8".to_string())
    })?;
    if decoded.contains('\0') {
        return Err(CuError::Protocol(
            "portal screenshot URI path must not contain NUL bytes".to_string(),
        ));
    }

    let path = PathBuf::from(&decoded);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(CuError::Protocol(format!(
            "portal screenshot URI path must not contain '..' traversal: {decoded:?}"
        )));
    }

    Ok(path)
}

fn is_safe_temp_cleanup_path_with(
    path: &Path,
    temp_dir: &Path,
    xdg_runtime_dir: Option<&Path>,
) -> bool {
    if path.file_name().is_none() {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let Ok(canon_parent) = std::fs::canonicalize(parent) else {
        return false;
    };
    if let Ok(canon_temp) = std::fs::canonicalize(temp_dir)
        && canon_parent.starts_with(&canon_temp)
    {
        return true;
    }
    if let Some(runtime_dir) = xdg_runtime_dir
        && let Ok(canon_runtime) = std::fs::canonicalize(runtime_dir)
        && canon_parent.starts_with(&canon_runtime)
    {
        return true;
    }
    false
}

/// Returns `true` only if `path`'s canonical parent directory resides inside
/// `std::env::temp_dir()` or `$XDG_RUNTIME_DIR`.
#[must_use]
pub fn is_safe_temp_cleanup_path(path: &Path) -> bool {
    let temp_dir = std::env::temp_dir();
    let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    is_safe_temp_cleanup_path_with(path, &temp_dir, xdg_runtime.as_deref())
}

/// Maps a [`ClickButton`] to its Linux evdev pointer button code.
#[must_use]
pub const fn mouse_button_to_evdev(button: ClickButton) -> i32 {
    match button {
        ClickButton::Left => 0x110,
        ClickButton::Right => 0x111,
        ClickButton::Middle => 0x112,
    }
}

#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
mod linux_portal {
    use ashpd::desktop::{
        CreateSessionOptions, PersistMode, Session,
        remote_desktop::{
            Axis, DeviceType, KeyState, NotifyKeyboardKeycodeOptions,
            NotifyPointerAxisDiscreteOptions, NotifyPointerButtonOptions,
            NotifyPointerMotionAbsoluteOptions, NotifyPointerMotionOptions, RemoteDesktop,
            SelectDevicesOptions, StartOptions,
        },
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
        screenshot::Screenshot as PortalScreenshot,
    };

    use super::*;

    const PORTAL_SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(3);
    const PORTAL_AVAILABILITY_TIMEOUT: Duration = Duration::from_secs(2);

    /// Captures a Wayland screenshot via `org.freedesktop.portal.Screenshot`.
    pub async fn portal_capture_screenshot() -> CuResult<Screenshot> {
        let response = tokio::time::timeout(PORTAL_SCREENSHOT_TIMEOUT, async {
            PortalScreenshot::request()
                .interactive(false)
                .modal(false)
                .send()
                .await?
                .response()
        })
        .await
        .map_err(|_| {
            CuError::Backend(format!(
                "xdg-desktop-portal screenshot timed out after {}s",
                PORTAL_SCREENSHOT_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| CuError::Backend(format!("xdg-desktop-portal screenshot failed: {e}")))?;

        let path = parse_file_uri(response.uri().as_str())?;
        let meta = tokio::fs::symlink_metadata(&path).await.map_err(|e| {
            CuError::Backend(format!(
                "failed to stat portal screenshot {}: {e}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(CuError::Protocol(format!(
                "portal screenshot path is not a regular file: {}",
                path.display()
            )));
        }

        let bytes_res = tokio::fs::read(&path).await;
        if is_safe_temp_cleanup_path(&path) {
            let _ = tokio::fs::remove_file(&path).await;
        }
        let bytes = bytes_res.map_err(|e| {
            CuError::Backend(format!(
                "failed to read portal screenshot {}: {e}",
                path.display()
            ))
        })?;
        if bytes.is_empty() {
            return Err(CuError::Backend(
                "portal screenshot returned empty image file".to_string(),
            ));
        }

        let mime_type = if bytes.starts_with(&[0xFF, 0xD8]) {
            "image/jpeg"
        } else {
            "image/png"
        };
        let dims = parse_image_dimensions(&bytes);
        Ok(Screenshot {
            mime_type: mime_type.to_string(),
            bytes,
            width: dims.map(|d| d.0),
            height: dims.map(|d| d.1),
        })
    }

    /// Persistent `org.freedesktop.portal.RemoteDesktop` + `ScreenCast` session
    /// for absolute pointer, button, scroll, and evdev key injection on Wayland.
    #[derive(Debug)]
    pub struct PortalInputSession {
        rd: RemoteDesktop,
        session: Session<RemoteDesktop>,
        stream_id: u32,
    }

    impl PortalInputSession {
        /// Opens and starts a combined `RemoteDesktop` + `ScreenCast` portal session
        /// with a bounded 15-second timeout so unattended sessions cannot wedge.
        pub async fn connect() -> CuResult<Self> {
            const PORTAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
            tokio::time::timeout(PORTAL_CONNECT_TIMEOUT, Self::connect_inner())
                .await
                .map_err(|_| {
                    CuError::Backend("RemoteDesktop portal connect timed out".to_string())
                })?
        }

        async fn connect_inner() -> CuResult<Self> {
            let rd = RemoteDesktop::new()
                .await
                .map_err(|e| CuError::Backend(format!("RemoteDesktop portal init failed: {e}")))?;
            let sc = Screencast::new()
                .await
                .map_err(|e| CuError::Backend(format!("Screencast portal init failed: {e}")))?;
            let session = rd
                .create_session(CreateSessionOptions::default())
                .await
                .map_err(|e| {
                    CuError::Backend(format!("RemoteDesktop create_session failed: {e}"))
                })?;

            rd.select_devices(
                &session,
                SelectDevicesOptions::default()
                    .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
                    .set_persist_mode(PersistMode::Application),
            )
            .await
            .map_err(|e| CuError::Backend(format!("RemoteDesktop select_devices failed: {e}")))?;

            sc.select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(CursorMode::Hidden)
                    .set_sources(ashpd::enumflags2::BitFlags::from(SourceType::Monitor))
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::Application),
            )
            .await
            .map_err(|e| CuError::Backend(format!("Screencast select_sources failed: {e}")))?;

            let selected = rd
                .start(&session, None, StartOptions::default())
                .await
                .map_err(|e| CuError::Backend(format!("RemoteDesktop start failed: {e}")))?
                .response()
                .map_err(|e| {
                    CuError::Backend(format!("RemoteDesktop start response failed: {e}"))
                })?;

            let stream_id = selected
                .streams()
                .first()
                .map(|stream| stream.pipe_wire_node_id())
                .ok_or_else(|| {
                    CuError::Backend(
                        "RemoteDesktop session started with no ScreenCast stream".to_string(),
                    )
                })?;

            Ok(Self {
                rd,
                session,
                stream_id,
            })
        }

        /// Returns the primary PipeWire stream node ID used for absolute pointer motion.
        #[must_use]
        pub const fn stream_id(&self) -> u32 {
            self.stream_id
        }

        /// Moves the pointer to `(x, y)` in the stream's logical coordinate space.
        pub async fn move_absolute(&self, x: f64, y: f64) -> CuResult<()> {
            self.rd
                .notify_pointer_motion_absolute(
                    &self.session,
                    self.stream_id,
                    x,
                    y,
                    NotifyPointerMotionAbsoluteOptions::default(),
                )
                .await
                .map_err(|e| {
                    CuError::Backend(format!("portal notify_pointer_motion_absolute failed: {e}"))
                })
        }

        /// Moves the pointer by relative delta `(dx, dy)`.
        pub async fn move_relative(&self, dx: f64, dy: f64) -> CuResult<()> {
            self.rd
                .notify_pointer_motion(&self.session, dx, dy, NotifyPointerMotionOptions::default())
                .await
                .map_err(|e| CuError::Backend(format!("portal notify_pointer_motion failed: {e}")))
        }

        /// Presses or releases a pointer `button`.
        pub async fn button(&self, button: ClickButton, pressed: bool) -> CuResult<()> {
            let state = if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            self.rd
                .notify_pointer_button(
                    &self.session,
                    mouse_button_to_evdev(button),
                    state,
                    NotifyPointerButtonOptions::default(),
                )
                .await
                .map_err(|e| CuError::Backend(format!("portal notify_pointer_button failed: {e}")))
        }

        /// Moves to `(x, y)` and clicks `button`.
        pub async fn click(&self, x: f64, y: f64, button: ClickButton) -> CuResult<()> {
            self.move_absolute(x, y).await?;
            self.button(button, true).await?;
            self.button(button, false).await
        }

        /// Sends discrete horizontal (`dx`) and/or vertical (`dy`) scroll steps.
        pub async fn scroll(&self, dx: i32, dy: i32) -> CuResult<()> {
            if dx != 0 {
                self.rd
                    .notify_pointer_axis_discrete(
                        &self.session,
                        Axis::Horizontal,
                        dx,
                        NotifyPointerAxisDiscreteOptions::default(),
                    )
                    .await
                    .map_err(|e| {
                        CuError::Backend(format!(
                            "portal notify_pointer_axis_discrete(Horizontal) failed: {e}"
                        ))
                    })?;
            }
            if dy != 0 {
                self.rd
                    .notify_pointer_axis_discrete(
                        &self.session,
                        Axis::Vertical,
                        dy,
                        NotifyPointerAxisDiscreteOptions::default(),
                    )
                    .await
                    .map_err(|e| {
                        CuError::Backend(format!(
                            "portal notify_pointer_axis_discrete(Vertical) failed: {e}"
                        ))
                    })?;
            }
            Ok(())
        }

        /// Presses or releases a Linux evdev keycode.
        pub async fn key_keycode(&self, evdev_code: i32, pressed: bool) -> CuResult<()> {
            let state = if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            };
            self.rd
                .notify_keyboard_keycode(
                    &self.session,
                    evdev_code,
                    state,
                    NotifyKeyboardKeycodeOptions::default(),
                )
                .await
                .map_err(|e| {
                    CuError::Backend(format!("portal notify_keyboard_keycode failed: {e}"))
                })
        }
    }

    /// Returns `true` if `org.freedesktop.portal.Desktop` currently has a D-Bus owner.
    pub async fn portal_desktop_available() -> bool {
        let check = async {
            let conn = zbus::Connection::session().await.ok()?;
            let dbus = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
            let bus_name = "org.freedesktop.portal.Desktop".try_into().ok()?;
            dbus.name_has_owner(bus_name).await.ok()
        };
        tokio::time::timeout(PORTAL_AVAILABILITY_TIMEOUT, check)
            .await
            .ok()
            .flatten()
            .unwrap_or(false)
    }
}

#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
pub use linux_portal::{PortalInputSession, portal_capture_screenshot, portal_desktop_available};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_file_uri_accepts_valid_local_uris_and_percent_decodes() {
        assert_eq!(
            parse_file_uri("file:///tmp/screenshot.png").unwrap(),
            PathBuf::from("/tmp/screenshot.png")
        );
        assert_eq!(
            parse_file_uri("file://localhost/tmp/my%20shot%20%251.png").unwrap(),
            PathBuf::from("/tmp/my shot %1.png")
        );
        assert_eq!(
            parse_file_uri("file://LOCALHOST/run/user/1000/caf%C3%A9.png").unwrap(),
            PathBuf::from("/run/user/1000/café.png")
        );
    }

    #[test]
    fn parse_file_uri_rejects_bad_scheme_host_escapes_nul_and_traversal() {
        assert!(parse_file_uri("https://example.com/shot.png").is_err());
        assert!(parse_file_uri("/tmp/shot.png").is_err());
        assert!(parse_file_uri("file://").is_err());
        assert!(parse_file_uri("file://localhost").is_err());
        assert!(parse_file_uri("file://evil.example/tmp/shot.png").is_err());
        assert!(parse_file_uri("file://127.0.0.1/tmp/shot.png").is_err());
        assert!(parse_file_uri("file:///tmp/bad%2").is_err());
        assert!(parse_file_uri("file:///tmp/bad%ZZ.png").is_err());
        assert!(parse_file_uri("file:///tmp/bad%FF.png").is_err());
        assert!(parse_file_uri("file:///tmp/bad%00.png").is_err());
        assert!(parse_file_uri("file:///tmp/../etc/passwd").is_err());
        assert!(parse_file_uri("file:///tmp/%2e%2e/etc/passwd").is_err());
    }

    #[test]
    fn is_safe_temp_cleanup_path_allows_only_temp_or_runtime_parents() {
        let base = std::env::temp_dir().join(format!("axp-portal-test-{}", std::process::id()));
        let temp_root = base.join("temp");
        let runtime_root = base.join("runtime");
        let pictures_root = base.join("pictures");
        std::fs::create_dir_all(temp_root.join("sub")).unwrap();
        std::fs::create_dir_all(&runtime_root).unwrap();
        std::fs::create_dir_all(&pictures_root).unwrap();

        assert!(is_safe_temp_cleanup_path_with(
            &temp_root.join("shot.png"),
            &temp_root,
            Some(&runtime_root)
        ));
        assert!(is_safe_temp_cleanup_path_with(
            &temp_root.join("sub/shot.png"),
            &temp_root,
            Some(&runtime_root)
        ));
        assert!(is_safe_temp_cleanup_path_with(
            &runtime_root.join("shot.png"),
            &temp_root,
            Some(&runtime_root)
        ));
        assert!(!is_safe_temp_cleanup_path_with(
            &pictures_root.join("shot.png"),
            &temp_root,
            Some(&runtime_root)
        ));
        assert!(!is_safe_temp_cleanup_path_with(
            &base.join("nonexistent_dir/shot.png"),
            &temp_root,
            Some(&runtime_root)
        ));
        assert!(!is_safe_temp_cleanup_path_with(
            Path::new("/"),
            &temp_root,
            Some(&runtime_root)
        ));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mouse_button_to_evdev_matches_linux_input_event_codes() {
        assert_eq!(mouse_button_to_evdev(ClickButton::Left), 0x110);
        assert_eq!(mouse_button_to_evdev(ClickButton::Right), 0x111);
        assert_eq!(mouse_button_to_evdev(ClickButton::Middle), 0x112);
    }
}
