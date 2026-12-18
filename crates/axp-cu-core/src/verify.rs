//! OS-predicate-first post-action verification (`PostActionCheck`).

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::CuResult;
use crate::frame_delta::{PatchVerifyConfig, PixelFormat, hash_frame, verify_patch};
use crate::traits::{Clipboard, ScreenCapture, WindowManager};
use crate::types::{CoordSpace, DisplayGeometry, RawFrame, WindowInfo};

const MAX_VERIFY_TIMEOUT_MS: u64 = 30_000;
const MIN_VERIFY_POLL_MS: u64 = 10;
const MAX_VERIFY_POLL_MS: u64 = 500;

/// Decoupled sensor handles for OS-predicate-first verification.
#[derive(Default, Clone, Copy)]
pub struct ProbeTarget<'a> {
    pub screen: Option<&'a dyn ScreenCapture>,
    pub windows: Option<&'a dyn WindowManager>,
    pub clipboard: Option<&'a dyn Clipboard>,
}

impl<'a> ProbeTarget<'a> {
    /// Creates an empty [`ProbeTarget`] with no sensors attached.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a [`ScreenCapture`] sensor.
    #[must_use]
    pub fn with_screen(mut self, screen: &'a dyn ScreenCapture) -> Self {
        self.screen = Some(screen);
        self
    }

    /// Attaches a [`WindowManager`] sensor.
    #[must_use]
    pub fn with_windows(mut self, windows: &'a dyn WindowManager) -> Self {
        self.windows = Some(windows);
        self
    }

    /// Attaches a [`Clipboard`] sensor.
    #[must_use]
    pub fn with_clipboard(mut self, clipboard: &'a dyn Clipboard) -> Self {
        self.clipboard = Some(clipboard);
        self
    }
}

/// Declarative post-action verification predicate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PostActionCheck {
    WindowTitleContains(String),
    ActiveWindowChanged,
    ClipboardDigestChanged,
    PatchChanged {
        x: f64,
        y: f64,
        coord_space: CoordSpace,
        radius_px: u32,
        max_diff_ratio: f32,
    },
    All(Vec<PostActionCheck>),
    Any(Vec<PostActionCheck>),
}

/// Outcome of [`verify_post_action`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub passed: bool,
    pub elapsed_ms: u64,
    pub reason: String,
}

/// Pre-action sensor snapshot captured only for sensors referenced by a [`PostActionCheck`].
#[derive(Debug, Clone, Default)]
pub struct PreActionSnapshot {
    pub active_window: Option<WindowInfo>,
    pub clipboard_digest: Option<u64>,
    pub frame: Option<RawFrame>,
    pub geometry: Option<DisplayGeometry>,
}

#[derive(Default)]
struct NeededSensors {
    active_window: bool,
    clipboard: bool,
    patch: bool,
}

impl NeededSensors {
    fn collect(check: &PostActionCheck, out: &mut Self) {
        match check {
            PostActionCheck::WindowTitleContains(_) => {}
            PostActionCheck::ActiveWindowChanged => out.active_window = true,
            PostActionCheck::ClipboardDigestChanged => out.clipboard = true,
            PostActionCheck::PatchChanged { .. } => out.patch = true,
            PostActionCheck::All(items) | PostActionCheck::Any(items) => {
                for item in items {
                    Self::collect(item, out);
                }
            }
        }
    }
}

/// Captures only the pre-action sensor state required by `check`.
pub async fn capture_pre_action(
    target: &ProbeTarget<'_>,
    check: &PostActionCheck,
) -> CuResult<PreActionSnapshot> {
    let mut needed = NeededSensors::default();
    NeededSensors::collect(check, &mut needed);

    let mut snap = PreActionSnapshot::default();

    if needed.active_window
        && let Some(screen) = target.screen
    {
        snap.active_window = screen.active_window().await?;
    }

    if needed.clipboard
        && let Some(clipboard) = target.clipboard
        && let Ok(text_opt) = clipboard.read_clipboard().await
    {
        snap.clipboard_digest = Some(hash_clipboard(text_opt.as_deref()));
    }

    if needed.patch
        && let Some(screen) = target.screen
        && let Some((frame, geom)) = capture_raw_or_decoded(screen).await?
    {
        snap.frame = Some(frame);
        snap.geometry = Some(geom);
    }

    Ok(snap)
}

/// Polls OS sensors until `check` passes or `timeout_ms` elapses.
pub async fn verify_post_action(
    target: &ProbeTarget<'_>,
    pre: &PreActionSnapshot,
    check: &PostActionCheck,
    timeout_ms: u64,
    poll_ms: u64,
) -> CuResult<VerifyOutcome> {
    let capped_timeout = timeout_ms.min(MAX_VERIFY_TIMEOUT_MS);
    let clamped_poll = poll_ms.clamp(MIN_VERIFY_POLL_MS, MAX_VERIFY_POLL_MS);
    let start = Instant::now();
    let deadline = start + Duration::from_millis(capped_timeout);

    loop {
        let (passed, reason) = evaluate_check(target, pre, check).await?;
        let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        if passed || Instant::now() >= deadline {
            return Ok(VerifyOutcome {
                passed,
                elapsed_ms,
                reason,
            });
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let sleep_dur = remaining.min(Duration::from_millis(clamped_poll));
        if sleep_dur.is_zero() {
            return Ok(VerifyOutcome {
                passed: false,
                elapsed_ms,
                reason,
            });
        }
        tokio::time::sleep(sleep_dur).await;
    }
}

async fn evaluate_check(
    target: &ProbeTarget<'_>,
    pre: &PreActionSnapshot,
    check: &PostActionCheck,
) -> CuResult<(bool, String)> {
    match check {
        PostActionCheck::WindowTitleContains(needle) => {
            if let Some(screen) = target.screen
                && let Ok(Some(win)) = screen.active_window().await
                && win.title.contains(needle)
            {
                return Ok((true, format!("active window title contains '{needle}'")));
            }
            if let Some(windows) = target.windows
                && let Ok(list) = windows.list_windows().await
                && list.iter().any(|w| w.focused && w.title.contains(needle))
            {
                return Ok((true, format!("focused window title contains '{needle}'")));
            }
            if target.screen.is_none() && target.windows.is_none() {
                return Ok((
                    false,
                    "missing screen and window manager sensors".to_string(),
                ));
            }
            Ok((false, format!("window title does not contain '{needle}'")))
        }
        PostActionCheck::ActiveWindowChanged => {
            let Some(screen) = target.screen else {
                return Ok((false, "missing screen sensor".to_string()));
            };
            let curr = screen.active_window().await?;
            let changed = match (&pre.active_window, &curr) {
                (Some(a), Some(b)) => {
                    a.window_id != b.window_id || a.title != b.title || a.pid != b.pid
                }
                (None, Some(_)) | (Some(_), None) => true,
                (None, None) => false,
            };
            if changed {
                Ok((true, "active window changed".to_string()))
            } else {
                Ok((false, "active window unchanged".to_string()))
            }
        }
        PostActionCheck::ClipboardDigestChanged => {
            let Some(clipboard) = target.clipboard else {
                return Ok((false, "missing clipboard sensor".to_string()));
            };
            let Some(prev_digest) = pre.clipboard_digest else {
                return Ok((false, "missing pre-action clipboard digest".to_string()));
            };
            let curr = clipboard.read_clipboard().await?;
            let curr_digest = hash_clipboard(curr.as_deref());
            if curr_digest != prev_digest {
                Ok((true, "clipboard digest changed".to_string()))
            } else {
                Ok((false, "clipboard digest unchanged".to_string()))
            }
        }
        PostActionCheck::PatchChanged {
            x,
            y,
            coord_space,
            radius_px,
            max_diff_ratio,
        } => {
            let Some(screen) = target.screen else {
                return Ok((false, "missing screen sensor".to_string()));
            };
            let Some(pre_frame) = &pre.frame else {
                return Ok((false, "missing pre-action frame".to_string()));
            };
            let Some((curr_frame, geom)) = capture_raw_or_decoded(screen).await? else {
                return Ok((false, "failed to capture post-action frame".to_string()));
            };
            let geom = pre.geometry.unwrap_or(geom);
            let (cx, cy) = map_coord_to_frame_pixel(*x, *y, *coord_space, &geom, pre_frame);
            let cfg = PatchVerifyConfig {
                radius_px: *radius_px,
                max_changed_ratio: *max_diff_ratio,
                ..PatchVerifyConfig::default()
            };
            let res = verify_patch(pre_frame, &curr_frame, cx, cy, cfg)?;
            if !res.unchanged {
                Ok((
                    true,
                    format!("patch changed (changed_ratio={:.3})", res.changed_ratio),
                ))
            } else {
                Ok((
                    false,
                    format!("patch unchanged (changed_ratio={:.3})", res.changed_ratio),
                ))
            }
        }
        PostActionCheck::All(checks) => {
            for item in checks {
                let (passed, reason) = Box::pin(evaluate_check(target, pre, item)).await?;
                if !passed {
                    return Ok((false, reason));
                }
            }
            Ok((true, "all checks passed".to_string()))
        }
        PostActionCheck::Any(checks) => {
            let mut last_reason = "no checks provided".to_string();
            for item in checks {
                let (passed, reason) = Box::pin(evaluate_check(target, pre, item)).await?;
                if passed {
                    return Ok((true, reason));
                }
                last_reason = reason;
            }
            Ok((false, last_reason))
        }
    }
}

fn hash_clipboard(text: Option<&str>) -> u64 {
    match text {
        Some(s) => hash_frame(s.as_bytes()),
        None => 0,
    }
}

async fn capture_raw_or_decoded(
    screen: &dyn ScreenCapture,
) -> CuResult<Option<(RawFrame, DisplayGeometry)>> {
    if let Ok(Some(raw)) = screen.capture_raw().await {
        let geom = raw
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(raw.width, raw.height));
        return Ok(Some((raw, geom)));
    }
    let shot = screen.capture_screen().await?;
    let Ok(img) = image::load_from_memory(&shot.bytes) else {
        return Ok(None);
    };
    let rgb = img.to_rgb8();
    let (width, height) = rgb.dimensions();
    let geom = DisplayGeometry::from_dimensions(width, height);
    let frame = RawFrame {
        width,
        height,
        format: PixelFormat::Rgb8,
        bytes: rgb.into_raw(),
        display: Some(geom),
    };
    Ok(Some((frame, geom)))
}

fn map_coord_to_frame_pixel(
    x: f64,
    y: f64,
    coord_space: CoordSpace,
    geom: &DisplayGeometry,
    frame: &RawFrame,
) -> (u32, u32) {
    let scale = f64::from(geom.scale_factor);
    let (px, py) = match coord_space {
        CoordSpace::Norm1000 | CoordSpace::WindowNorm => (
            (x / 1000.0) * f64::from(frame.width.saturating_sub(1)),
            (y / 1000.0) * f64::from(frame.height.saturating_sub(1)),
        ),
        CoordSpace::Logical => (
            (x - f64::from(geom.origin_x)) * scale,
            (y - f64::from(geom.origin_y)) * scale,
        ),
        CoordSpace::Physical | CoordSpace::Image => (x, y),
    };
    let cx = px
        .round()
        .clamp(0.0, f64::from(frame.width.saturating_sub(1))) as u32;
    let cy = py
        .round()
        .clamp(0.0, f64::from(frame.height.saturating_sub(1))) as u32;
    (cx, cy)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::error::CuError;
    use crate::traits::BoxFuture;
    use crate::types::Screenshot;

    struct MockSensors {
        active_window: Mutex<Option<WindowInfo>>,
        clipboard: Mutex<Option<String>>,
        raw_frame: Mutex<Option<RawFrame>>,
    }

    impl MockSensors {
        fn new(
            active_window: Option<WindowInfo>,
            clipboard: Option<String>,
            raw_frame: Option<RawFrame>,
        ) -> Self {
            Self {
                active_window: Mutex::new(active_window),
                clipboard: Mutex::new(clipboard),
                raw_frame: Mutex::new(raw_frame),
            }
        }
    }

    impl ScreenCapture for MockSensors {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Unsupported("unused".into())) })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
            let frame = self
                .raw_frame
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move { Ok(frame) })
        }

        fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
            let win = self
                .active_window
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move { Ok(win) })
        }
    }

    impl Clipboard for MockSensors {
        fn read_clipboard(&self) -> BoxFuture<'_, CuResult<Option<String>>> {
            let clip = self
                .clipboard
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move { Ok(clip) })
        }

        fn write_clipboard<'a>(&'a self, _text: &'a str) -> BoxFuture<'a, CuResult<()>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn make_frame(val: u8) -> RawFrame {
        RawFrame {
            width: 16,
            height: 16,
            format: PixelFormat::Rgb8,
            bytes: vec![val; 16 * 16 * 3],
            display: Some(DisplayGeometry::from_dimensions(16, 16)),
        }
    }

    #[tokio::test]
    async fn window_title_and_active_window_changed() {
        let sensors = MockSensors::new(
            Some(WindowInfo {
                window_id: Some("1".into()),
                title: "Inbox".into(),
                app_name: Some("Mail".into()),
                pid: Some(100),
                process_start_time_ms: None,
                bounds: None,
                focused: true,
                coord_space: Default::default(),
            }),
            None,
            None,
        );
        let target = ProbeTarget::new().with_screen(&sensors);
        let check = PostActionCheck::All(vec![
            PostActionCheck::ActiveWindowChanged,
            PostActionCheck::WindowTitleContains("Compose".into()),
        ]);
        let pre = capture_pre_action(&target, &check).await.expect("pre");

        *sensors
            .active_window
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(WindowInfo {
            window_id: Some("2".into()),
            title: "Compose - New Message".into(),
            app_name: Some("Mail".into()),
            pid: Some(100),
            process_start_time_ms: None,
            bounds: None,
            focused: true,
            coord_space: Default::default(),
        });

        let out = verify_post_action(&target, &pre, &check, 50, 10)
            .await
            .expect("verify");
        assert!(out.passed);
    }

    #[tokio::test]
    async fn clipboard_digest_changed() {
        let sensors = MockSensors::new(None, Some("before".into()), None);
        let target = ProbeTarget::new().with_clipboard(&sensors);
        let check = PostActionCheck::ClipboardDigestChanged;
        let pre = capture_pre_action(&target, &check).await.expect("pre");

        *sensors
            .clipboard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("after".into());

        let out = verify_post_action(&target, &pre, &check, 50, 10)
            .await
            .expect("verify");
        assert!(out.passed);
    }

    #[tokio::test]
    async fn patch_changed_and_any_predicate() {
        let sensors = MockSensors::new(None, None, Some(make_frame(0)));
        let target = ProbeTarget::new().with_screen(&sensors);
        let check = PostActionCheck::Any(vec![
            PostActionCheck::WindowTitleContains("Missing".into()),
            PostActionCheck::PatchChanged {
                x: 500.0,
                y: 500.0,
                coord_space: CoordSpace::Norm1000,
                radius_px: 4,
                max_diff_ratio: 0.05,
            },
        ]);
        let pre = capture_pre_action(&target, &check).await.expect("pre");

        *sensors
            .raw_frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(make_frame(255));

        let out = verify_post_action(&target, &pre, &check, 50, 10)
            .await
            .expect("verify");
        assert!(out.passed);
    }

    #[tokio::test]
    async fn missing_sensor_fails_gracefully() {
        let target = ProbeTarget::new();
        let check = PostActionCheck::ClipboardDigestChanged;
        let pre = capture_pre_action(&target, &check).await.expect("pre");
        let out = verify_post_action(&target, &pre, &check, 10, 10)
            .await
            .expect("verify");
        assert!(!out.passed);
        assert!(out.reason.contains("missing clipboard sensor"));
    }
}
