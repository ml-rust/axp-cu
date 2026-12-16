//! Environment and capture diagnostics for `axp-cu-server doctor`.

use std::fmt::Write as _;
use std::io::Cursor;
use std::time::Instant;

use axp_cu_core::{
    DisplayGeometry, PermissionCheck, PermissionReport, PermissionState, ScreenCapture,
};
use image::{ImageFormat, ImageReader};
use serde::Serialize;

use crate::backend::{BackendArg, CuBackend};

/// Display server environment variables discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DisplayEnv {
    /// Value of `WAYLAND_DISPLAY`, if set and non-empty.
    pub wayland_display: Option<String>,
    /// Value of `DISPLAY`, if set and non-empty.
    pub x11_display: Option<String>,
}

/// Result of probing screen capture on the resolved backend.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CaptureProbeResult {
    /// Capture path exercised: `"raw"`, `"png"`, or `"error"`.
    pub mode: &'static str,
    /// Probe wall-clock duration in milliseconds.
    pub latency_ms: f64,
    /// Captured frame width in pixels, when available.
    pub width: Option<u32>,
    /// Captured frame height in pixels, when available.
    pub height: Option<u32>,
    /// Byte length of the captured raw buffer or PNG payload, when available.
    pub bytes_len: Option<usize>,
    /// Logical display geometry reported by raw capture, when available.
    pub display: Option<DisplayGeometry>,
    /// Diagnostic error message when capture failed.
    pub error: Option<String>,
}

/// Complete diagnostic report emitted by `axp-cu-server doctor`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DoctorReport {
    /// Host operating system (`std::env::consts::OS`).
    pub host_os: &'static str,
    /// Host CPU architecture (`std::env::consts::ARCH`).
    pub host_arch: &'static str,
    /// Resolved backend label (`linux`, `macos`, `windows`, or `osworld`).
    pub backend: &'static str,
    /// Display server environment variables observed on the host.
    pub display_env: DisplayEnv,
    /// Layer-3 plugins compiled into this server binary.
    pub enabled_plugins: Vec<&'static str>,
    /// Outcome of the live screen capture probe.
    pub capture_probe: CaptureProbeResult,
    /// Platform-specific remediation steps when the probe fails.
    pub remediation_hints: Vec<String>,
    /// OS permission and prerequisite probe results.
    pub permissions: PermissionReport,
    /// `true` when the backend probe succeeded.
    pub healthy: bool,
}

fn collect_display_env() -> DisplayEnv {
    let read_non_empty = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
    DisplayEnv {
        wayland_display: read_non_empty("WAYLAND_DISPLAY"),
        x11_display: read_non_empty("DISPLAY"),
    }
}

fn compiled_plugins() -> Vec<&'static str> {
    vec![
        #[cfg(feature = "plugin-office")]
        "office",
        #[cfg(feature = "plugin-browser")]
        "browser",
        #[cfg(feature = "plugin-voice")]
        "voice",
    ]
}

/// Probes `backend` by timing `capture_raw()` first and falling back to
/// `capture_screen()` when `capture_raw()` returns `Ok(None)`.
pub async fn probe_backend<B: ScreenCapture>(backend: &B, label: &str) -> CaptureProbeResult {
    let start = Instant::now();
    match backend.capture_raw().await {
        Ok(Some(raw)) => CaptureProbeResult {
            mode: "raw",
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            width: Some(raw.width),
            height: Some(raw.height),
            bytes_len: Some(raw.bytes.len()),
            display: raw.display,
            error: None,
        },
        Ok(None) => match backend.capture_screen().await {
            Ok(screenshot) => {
                let latency_ms = start.elapsed().as_secs_f64() * 1000.0;
                let dims = ImageReader::with_format(
                    Cursor::new(screenshot.bytes.as_slice()),
                    ImageFormat::Png,
                )
                .into_dimensions()
                .ok();
                CaptureProbeResult {
                    mode: "png",
                    latency_ms,
                    width: dims.map(|(w, _)| w),
                    height: dims.map(|(_, h)| h),
                    bytes_len: Some(screenshot.bytes.len()),
                    display: None,
                    error: None,
                }
            }
            Err(err) => CaptureProbeResult {
                mode: "error",
                latency_ms: start.elapsed().as_secs_f64() * 1000.0,
                width: None,
                height: None,
                bytes_len: None,
                display: None,
                error: Some(format!("{label} screen capture failed: {err}")),
            },
        },
        Err(err) => CaptureProbeResult {
            mode: "error",
            latency_ms: start.elapsed().as_secs_f64() * 1000.0,
            width: None,
            height: None,
            bytes_len: None,
            display: None,
            error: Some(format!("{label} raw capture failed: {err}")),
        },
    }
}

/// Returns actionable remediation hints for a failed capture probe on
/// `backend_label` / `host_os`, or an empty list when `capture_ok` is `true`.
#[must_use]
pub fn remediation_hints_for(backend_label: &str, host_os: &str, capture_ok: bool) -> Vec<String> {
    if capture_ok {
        return Vec::new();
    }

    let mut hints = Vec::new();
    let target = match backend_label {
        "macos" | "linux" | "windows" | "osworld" => backend_label,
        _ => host_os,
    };

    match target {
        "macos" => {
            hints.push(
                "Grant Screen Recording permission in System Settings: x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                    .to_string(),
            );
            hints.push(
                "Grant Accessibility permission for input injection and UI tree reading: x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
                    .to_string(),
            );
        }
        "linux" => {
            hints.push(
                "Verify DISPLAY (X11) or WAYLAND_DISPLAY (Wayland) is set for an active desktop session."
                    .to_string(),
            );
            hints.push(
                "On X11, ensure 'xdotool' and 'scrot' (or ImageMagick 'import') are installed and on PATH."
                    .to_string(),
            );
            hints.push(
                "On Wayland, ensure 'grim' and 'ydotool' are installed and the ydotool daemon is running."
                    .to_string(),
            );
        }
        "windows" => {
            hints.push(
                "Run inside an interactive Windows desktop session (not Session 0, a headless service, or a locked desktop) so screen capture and Windows UI Automation (UIA) have desktop access."
                    .to_string(),
            );
        }
        "osworld" => {
            hints.push(
                "Verify the OSWorld guest VM HTTP server is running and reachable at --vm-url (default: http://127.0.0.1:5000)."
                    .to_string(),
            );
        }
        _ => {
            hints.push(
                "Verify the selected backend is supported on this host and desktop capture permissions are granted."
                    .to_string(),
            );
        }
    }

    if matches!(backend_label, "linux" | "macos" | "windows")
        && !host_os.is_empty()
        && backend_label != host_os
    {
        hints.push(format!(
            "Selected backend '{backend_label}' does not match host OS '{host_os}'; consider using '--backend auto'."
        ));
    }

    hints
}

/// Probes OS permissions on `backend`, returning a safe fallback
/// [`PermissionReport`] if `check_permissions()` fails.
pub async fn probe_permissions<B: ScreenCapture>(
    backend: &B,
    host_os: &str,
    backend_label: &str,
) -> PermissionReport {
    match backend.check_permissions().await {
        Ok(report) => report,
        Err(err) => {
            let check = PermissionCheck::unknown(format!("permission probe failed: {err}"));
            PermissionReport {
                host_os: host_os.to_string(),
                backend: backend_label.to_string(),
                screen_capture: check.clone(),
                accessibility: check.clone(),
                input_injection: check,
                ready: false,
            }
        }
    }
}

fn permission_state_label(state: PermissionState) -> &'static str {
    match state {
        PermissionState::Granted => "granted",
        PermissionState::Denied => "denied",
        PermissionState::Unavailable => "unavailable",
        PermissionState::Unknown => "unknown",
    }
}

/// Formats a [`DoctorReport`] as a concise human-readable summary.
#[must_use]
pub fn format_human(report: &DoctorReport) -> String {
    let mut out = String::new();
    let status = if report.healthy {
        "healthy"
    } else {
        "unhealthy"
    };
    let _ = writeln!(out, "axp-cu-server doctor ({status})");
    let _ = writeln!(out, "  Host:     {}/{}", report.host_os, report.host_arch);
    let _ = writeln!(out, "  Backend:  {}", report.backend);
    let _ = writeln!(
        out,
        "  Display:  DISPLAY={}, WAYLAND_DISPLAY={}",
        report.display_env.x11_display.as_deref().unwrap_or("unset"),
        report
            .display_env
            .wayland_display
            .as_deref()
            .unwrap_or("unset"),
    );
    let plugins = if report.enabled_plugins.is_empty() {
        "none".to_string()
    } else {
        report.enabled_plugins.join(", ")
    };
    let _ = writeln!(out, "  Plugins:  {plugins}");
    let perms = &report.permissions;
    let _ = writeln!(
        out,
        "  Permissions: Screen={}, Accessibility={}, Input={}",
        permission_state_label(perms.screen_capture.state),
        permission_state_label(perms.accessibility.state),
        permission_state_label(perms.input_injection.state),
    );

    let probe = &report.capture_probe;
    let _ = write!(
        out,
        "  Capture:  mode={}, latency={:.1}ms",
        probe.mode, probe.latency_ms
    );
    if let (Some(w), Some(h)) = (probe.width, probe.height) {
        let _ = write!(out, ", size={w}x{h}");
    }
    if let Some(bytes) = probe.bytes_len {
        let _ = write!(out, ", bytes={bytes}");
    }
    let _ = writeln!(out);

    if let Some(display) = probe.display {
        let _ = writeln!(
            out,
            "  Geometry: {}x{}pt @ {:.2}x (origin {}, {})",
            display.width_pt,
            display.height_pt,
            display.scale_factor,
            display.origin_x,
            display.origin_y,
        );
    }
    if let Some(error) = &probe.error {
        let _ = writeln!(out, "  Error:    {error}");
    }

    if !report.remediation_hints.is_empty() {
        let _ = writeln!(out, "Remediation:");
        for hint in &report.remediation_hints {
            let _ = writeln!(out, "  - {hint}");
        }
    }

    out
}

/// Runs environment and backend diagnostics, printing JSON or human-readable
/// output, and returns `Err` if the backend probe fails.
pub async fn run(
    backend_arg: BackendArg,
    vm_url: Option<&str>,
    json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let host_os = std::env::consts::OS;
    let host_arch = std::env::consts::ARCH;
    let backend = CuBackend::resolve(backend_arg, vm_url, host_os)?;
    let backend_label = backend.label();

    let capture_probe = probe_backend(&backend, backend_label).await;
    let permissions = probe_permissions(&backend, host_os, backend_label).await;
    let healthy = capture_probe.mode != "error";
    let remediation_hints = remediation_hints_for(backend_label, host_os, healthy);

    let report = DoctorReport {
        host_os,
        host_arch,
        backend: backend_label,
        display_env: collect_display_env(),
        enabled_plugins: compiled_plugins(),
        capture_probe,
        remediation_hints,
        permissions,
        healthy,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_human(&report));
    }

    if !report.healthy {
        let detail = report
            .capture_probe
            .error
            .as_deref()
            .unwrap_or("capture probe failed");
        return Err(format!("doctor check failed ({backend_label}): {detail}").into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_cu_core::{BoxFuture, CuError, CuResult, PixelFormat, RawFrame, Screenshot};
    use image::codecs::png::PngEncoder;
    use image::{ExtendedColorType, ImageEncoder as _};

    struct MockRawBackend {
        width: u32,
        height: u32,
        display: Option<DisplayGeometry>,
    }

    impl ScreenCapture for MockRawBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Backend("should not fall back to PNG".into())) })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
            let width = self.width;
            let height = self.height;
            let display = self.display;
            Box::pin(async move {
                Ok(Some(RawFrame {
                    width,
                    height,
                    format: PixelFormat::Rgb8,
                    bytes: vec![0u8; (width * height * 3) as usize],
                    display,
                }))
            })
        }
    }

    struct MockPngBackend {
        png_bytes: Vec<u8>,
    }

    impl ScreenCapture for MockPngBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            let bytes = self.png_bytes.clone();
            Box::pin(async move {
                Ok(Screenshot {
                    mime_type: "image/png".into(),
                    bytes,
                    width: None,
                    height: None,
                })
            })
        }
    }

    struct MockErrorBackend {
        fail_raw: bool,
    }

    impl ScreenCapture for MockErrorBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Backend("display unavailable".into())) })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
            let fail_raw = self.fail_raw;
            Box::pin(async move {
                if fail_raw {
                    Err(CuError::Backend("raw stream blocked".into()))
                } else {
                    Ok(None)
                }
            })
        }
    }

    fn make_png(width: u32, height: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        let pixels = vec![128u8; (width * height * 3) as usize];
        PngEncoder::new(&mut buf)
            .write_image(&pixels, width, height, ExtendedColorType::Rgb8)
            .expect("encode test PNG");
        buf
    }

    #[tokio::test]
    async fn probe_backend_reports_raw_frame() {
        let display = DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 1440,
            height_pt: 900,
            scale_factor: 2.0,
            ..DisplayGeometry::default()
        };
        let backend = MockRawBackend {
            width: 2880,
            height: 1800,
            display: Some(display),
        };

        let result = probe_backend(&backend, "macos").await;
        assert_eq!(result.mode, "raw");
        assert!(result.latency_ms >= 0.0);
        assert_eq!(result.width, Some(2880));
        assert_eq!(result.height, Some(1800));
        assert_eq!(result.bytes_len, Some(2880 * 1800 * 3));
        assert_eq!(result.display, Some(display));
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn probe_backend_falls_back_to_png_capture() {
        let png = make_png(4, 3);
        let expected_len = png.len();
        let backend = MockPngBackend { png_bytes: png };

        let result = probe_backend(&backend, "linux").await;
        assert_eq!(result.mode, "png");
        assert!(result.latency_ms >= 0.0);
        assert_eq!(result.width, Some(4));
        assert_eq!(result.height, Some(3));
        assert_eq!(result.bytes_len, Some(expected_len));
        assert!(result.display.is_none());
        assert!(result.error.is_none());
    }

    #[tokio::test]
    async fn probe_backend_reports_png_and_raw_errors() {
        let png_err = probe_backend(&MockErrorBackend { fail_raw: false }, "linux").await;
        assert_eq!(png_err.mode, "error");
        assert!(png_err.width.is_none());
        assert!(png_err.height.is_none());
        assert!(png_err.bytes_len.is_none());
        assert!(
            png_err
                .error
                .as_deref()
                .is_some_and(|e| e.contains("linux") && e.contains("display unavailable"))
        );

        let raw_err = probe_backend(&MockErrorBackend { fail_raw: true }, "macos").await;
        assert_eq!(raw_err.mode, "error");
        assert!(
            raw_err
                .error
                .as_deref()
                .is_some_and(|e| e.contains("macos") && e.contains("raw stream blocked"))
        );
    }

    #[test]
    fn remediation_hints_for_each_platform_and_healthy_state() {
        assert!(remediation_hints_for("macos", "macos", true).is_empty());
        assert!(remediation_hints_for("linux", "linux", true).is_empty());
        assert!(remediation_hints_for("windows", "windows", true).is_empty());
        assert!(remediation_hints_for("osworld", "linux", true).is_empty());

        let mac = remediation_hints_for("macos", "macos", false).join("\n");
        assert!(mac.contains(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        ));
        assert!(mac.contains("Privacy_Accessibility"));

        let linux = remediation_hints_for("linux", "linux", false).join("\n");
        assert!(linux.contains("DISPLAY"));
        assert!(linux.contains("WAYLAND_DISPLAY"));
        assert!(linux.contains("xdotool"));
        assert!(linux.contains("scrot"));
        assert!(linux.contains("import"));
        assert!(linux.contains("grim"));
        assert!(linux.contains("ydotool"));

        let win = remediation_hints_for("windows", "windows", false).join("\n");
        assert!(win.contains("interactive"));
        assert!(win.contains("Session 0"));
        assert!(win.contains("UIA"));

        let osworld = remediation_hints_for("osworld", "macos", false).join("\n");
        assert!(osworld.contains("--vm-url"));
    }

    #[tokio::test]
    async fn probe_permissions_returns_backend_report_and_handles_err_fallback() {
        struct PermOkBackend;
        impl ScreenCapture for PermOkBackend {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async { unreachable!() })
            }

            fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
                Box::pin(async {
                    Ok(PermissionReport {
                        host_os: "macos".into(),
                        backend: "macos".into(),
                        screen_capture: PermissionCheck::granted("ok"),
                        accessibility: PermissionCheck::denied("tcc denied", "enable AX"),
                        input_injection: PermissionCheck::granted("ok"),
                        ready: false,
                    })
                })
            }
        }

        struct PermErrBackend;
        impl ScreenCapture for PermErrBackend {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async { unreachable!() })
            }

            fn check_permissions(&self) -> BoxFuture<'_, CuResult<PermissionReport>> {
                Box::pin(async { Err(CuError::Backend("probe exploded".into())) })
            }
        }

        let ok = probe_permissions(&PermOkBackend, "macos", "macos").await;
        assert_eq!(ok.screen_capture.state, PermissionState::Granted);
        assert_eq!(ok.accessibility.state, PermissionState::Denied);
        assert!(!ok.ready);

        let fallback = probe_permissions(&PermErrBackend, "linux", "linux").await;
        assert_eq!(fallback.host_os, "linux");
        assert_eq!(fallback.backend, "linux");
        assert_eq!(fallback.screen_capture.state, PermissionState::Unknown);
        assert_eq!(fallback.accessibility.state, PermissionState::Unknown);
        assert_eq!(fallback.input_injection.state, PermissionState::Unknown);
        assert!(fallback.screen_capture.detail.contains("probe exploded"));
        assert!(!fallback.ready);
    }

    #[test]
    fn format_human_and_json_serialization() {
        let report = DoctorReport {
            host_os: "linux",
            host_arch: "x86_64",
            backend: "linux",
            display_env: DisplayEnv {
                wayland_display: None,
                x11_display: Some(":0".into()),
            },
            enabled_plugins: vec!["office", "browser"],
            capture_probe: CaptureProbeResult {
                mode: "error",
                latency_ms: 12.5,
                width: None,
                height: None,
                bytes_len: None,
                display: None,
                error: Some("linux screen capture failed: no display".into()),
            },
            remediation_hints: remediation_hints_for("linux", "linux", false),
            permissions: PermissionReport {
                host_os: "linux".into(),
                backend: "linux".into(),
                screen_capture: PermissionCheck::granted("scrot ok"),
                accessibility: PermissionCheck::unavailable("at-spi missing", "install at-spi2"),
                input_injection: PermissionCheck::granted("xdotool ok"),
                ready: false,
            },
            healthy: false,
        };

        let human = format_human(&report);
        assert!(human.contains("axp-cu-server doctor (unhealthy)"));
        assert!(human.contains("linux/x86_64"));
        assert!(human.contains("DISPLAY=:0, WAYLAND_DISPLAY=unset"));
        assert!(human.contains("office, browser"));
        assert!(
            human.contains("Permissions: Screen=granted, Accessibility=unavailable, Input=granted")
        );
        assert!(human.contains("mode=error, latency=12.5ms"));
        assert!(human.contains("Remediation:"));
        assert!(human.contains("xdotool"));

        let json_val = serde_json::to_value(&report).expect("serialize DoctorReport");
        assert_eq!(json_val["host_os"], "linux");
        assert_eq!(json_val["host_arch"], "x86_64");
        assert_eq!(json_val["backend"], "linux");
        assert_eq!(json_val["display_env"]["x11_display"], ":0");
        assert!(json_val["display_env"]["wayland_display"].is_null());
        assert_eq!(json_val["enabled_plugins"][0], "office");
        assert_eq!(json_val["enabled_plugins"][1], "browser");
        assert_eq!(json_val["capture_probe"]["mode"], "error");
        assert_eq!(
            json_val["permissions"]["screen_capture"]["state"],
            "granted"
        );
        assert_eq!(
            json_val["permissions"]["accessibility"]["state"],
            "unavailable"
        );
        assert_eq!(
            json_val["permissions"]["input_injection"]["state"],
            "granted"
        );
        assert_eq!(json_val["healthy"], false);
        assert!(
            json_val["remediation_hints"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        );
    }
}
