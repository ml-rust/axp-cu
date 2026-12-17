//! Continuous background screen-capture stream with luma-gated change detection
//! and adaptive idle polling backoff.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};

use crate::error::{CuError, CuResult};
use crate::frame_delta::{LumaGrid, PixelFormat, hash_frame};
use crate::traits::ScreenCapture;
use crate::types::RawFrame;

/// Configuration for [`ScreenStream`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenStreamConfig {
    /// Polling delay while frames are changing, in milliseconds.
    pub min_interval_ms: u64,
    /// Polling delay once `idle_after_unchanged` consecutive unchanged polls
    /// have occurred, in milliseconds.
    pub idle_interval_ms: u64,
    /// Minimum peak `LumaGrid` sample difference (`0..=255`) required to treat a
    /// frame as changed. When `0`, gating uses exact `frame_hash` inequality.
    pub luma_diff_threshold: u8,
    /// Number of consecutive unchanged polls before switching to `idle_interval_ms`.
    pub idle_after_unchanged: u32,
    /// Optional target monitor ID (e.g. `"monitor-1"` or `"primary"`).
    /// When `None`, captures the default/primary screen via `capture_raw` / `capture_screen`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_id: Option<String>,
}

impl Default for ScreenStreamConfig {
    fn default() -> Self {
        Self {
            min_interval_ms: 50,
            idle_interval_ms: 250,
            luma_diff_threshold: 6,
            idle_after_unchanged: 6,
            monitor_id: None,
        }
    }
}

/// Captured and hashed frame published by [`ScreenStream`].
#[derive(Debug, Clone)]
pub struct StreamFrame {
    pub seq: u64,
    pub frame: Arc<RawFrame>,
    pub frame_hash: u64,
    pub luma: LumaGrid,
    pub captured_at: Instant,
    pub changed_from_prev: bool,
}

/// Background screen capture stream publishing changed frames over a watch channel.
pub struct ScreenStream {
    latest_rx: watch::Receiver<Option<StreamFrame>>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    paused: Arc<AtomicBool>,
    pause_notify: Arc<Notify>,
}

impl ScreenStream {
    /// Starts a background capture stream on the current Tokio runtime.
    ///
    /// # Errors
    ///
    /// Returns [`CuError::Backend`] if called outside a Tokio runtime.
    pub fn start<B: ScreenCapture + ?Sized + 'static>(
        backend: Arc<B>,
        config: ScreenStreamConfig,
    ) -> CuResult<Self> {
        let handle = tokio::runtime::Handle::try_current().map_err(|err| {
            CuError::Backend(format!(
                "ScreenStream::start requires an active Tokio runtime: {err}"
            ))
        })?;
        let (tx, rx) = watch::channel(None);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let paused = Arc::new(AtomicBool::new(false));
        let pause_notify = Arc::new(Notify::new());

        let loop_stopped = Arc::clone(&stopped);
        let loop_notify = Arc::clone(&stop_notify);
        let loop_paused = Arc::clone(&paused);
        let loop_pause_notify = Arc::clone(&pause_notify);

        handle.spawn(async move {
            run_stream_loop(
                backend,
                config,
                tx,
                loop_stopped,
                loop_notify,
                loop_paused,
                loop_pause_notify,
            )
            .await;
        });

        Ok(Self {
            latest_rx: rx,
            stopped,
            stop_notify,
            paused,
            pause_notify,
        })
    }

    /// Pauses or resumes background capture polling without tearing down the stream.
    pub fn set_paused(&self, paused: bool) {
        let prev = self.paused.swap(paused, Ordering::AcqRel);
        if prev != paused {
            self.pause_notify.notify_one();
        }
    }

    /// Returns `true` if background capture polling is currently paused.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Returns the latest published [`StreamFrame`], if any.
    #[must_use]
    pub fn latest(&self) -> Option<StreamFrame> {
        self.latest_rx.borrow().clone()
    }

    /// Subscribes to newly published [`StreamFrame`] updates.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Option<StreamFrame>> {
        self.latest_rx.clone()
    }

    /// Signals the background capture loop to stop.
    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.stop_notify.notify_one();
        }
    }
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn capture_and_analyze<B: ScreenCapture + ?Sized + 'static>(
    backend: &Arc<B>,
    monitor_id: Option<&str>,
) -> CuResult<(RawFrame, u64, LumaGrid)> {
    let raw_opt = match monitor_id {
        Some(id) => backend.capture_monitor_raw(id).await?,
        None => backend.capture_raw().await?,
    };
    if let Some(raw) = raw_opt {
        return tokio::task::spawn_blocking(move || {
            let frame_hash = hash_frame(&raw.bytes);
            let luma = LumaGrid::from_raw(&raw.bytes, raw.width, raw.height, raw.format)?;
            Ok((raw, frame_hash, luma))
        })
        .await
        .map_err(|err| CuError::Backend(format!("frame analysis task failed: {err}")))?;
    }

    let shot = match monitor_id {
        Some(id) => backend.capture_monitor(id).await?,
        None => backend.capture_screen().await?,
    };
    tokio::task::spawn_blocking(move || {
        let rgb = image::load_from_memory(&shot.bytes)
            .map_err(|err| CuError::Protocol(format!("failed to decode screenshot: {err}")))?
            .to_rgb8();
        let width = rgb.width();
        let height = rgb.height();
        let raw = RawFrame {
            width,
            height,
            format: PixelFormat::Rgb8,
            bytes: rgb.into_raw(),
            display: None,
        };
        let frame_hash = hash_frame(&raw.bytes);
        let luma = LumaGrid::from_raw(&raw.bytes, raw.width, raw.height, raw.format)?;
        Ok((raw, frame_hash, luma))
    })
    .await
    .map_err(|err| CuError::Backend(format!("screenshot decode task failed: {err}")))?
}

async fn run_stream_loop<B: ScreenCapture + ?Sized + 'static>(
    backend: Arc<B>,
    config: ScreenStreamConfig,
    tx: watch::Sender<Option<StreamFrame>>,
    stopped: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    paused: Arc<AtomicBool>,
    pause_notify: Arc<Notify>,
) {
    let mut seq: u64 = 0;
    let mut prev_hash: Option<u64> = None;
    let mut prev_luma: Option<LumaGrid> = None;
    let mut prev_dims: Option<(u32, u32)> = None;
    let mut unchanged_streak: u32 = 0;

    loop {
        loop {
            let stop_fut = stop_notify.notified();
            let pause_fut = pause_notify.notified();
            tokio::pin!(stop_fut);
            tokio::pin!(pause_fut);
            stop_fut.as_mut().enable();
            pause_fut.as_mut().enable();

            if stopped.load(Ordering::Acquire) {
                return;
            }
            if !paused.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut stop_fut => return,
                _ = &mut pause_fut => {}
            }
        }

        let captured = tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            res = capture_and_analyze(&backend, config.monitor_id.as_deref()) => res,
        };

        if stopped.load(Ordering::Acquire) {
            break;
        }
        if paused.load(Ordering::Acquire) {
            continue;
        }

        let changed = match captured {
            Ok((raw, frame_hash, luma)) => {
                let dims = (raw.width, raw.height);
                let is_changed = match (&prev_luma, prev_hash, prev_dims) {
                    (Some(pl), Some(ph), Some(pd)) => {
                        if pd != dims {
                            true
                        } else if config.luma_diff_threshold > 0 {
                            luma.max_abs_diff(pl) >= config.luma_diff_threshold
                        } else {
                            frame_hash != ph
                        }
                    }
                    _ => true,
                };

                if is_changed {
                    unchanged_streak = 0;
                    seq = seq.saturating_add(1);
                    prev_hash = Some(frame_hash);
                    prev_luma = Some(luma.clone());
                    prev_dims = Some(dims);
                    let frame = StreamFrame {
                        seq,
                        frame: Arc::new(raw),
                        frame_hash,
                        luma,
                        captured_at: Instant::now(),
                        changed_from_prev: true,
                    };
                    if tx.send(Some(frame)).is_err() {
                        break;
                    }
                    true
                } else {
                    unchanged_streak = unchanged_streak.saturating_add(1);
                    false
                }
            }
            Err(_) => {
                unchanged_streak = unchanged_streak.saturating_add(1);
                false
            }
        };

        let delay_ms = if !changed && unchanged_streak >= config.idle_after_unchanged {
            config.idle_interval_ms
        } else {
            config.min_interval_ms
        };

        if delay_ms > 0 {
            tokio::select! {
                biased;
                _ = stop_notify.notified() => break,
                _ = pause_notify.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
        } else {
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::BoxFuture;
    use crate::types::Screenshot;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageEncoder as _};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    fn solid_raw(w: u32, h: u32, val: u8) -> RawFrame {
        RawFrame {
            width: w,
            height: h,
            format: PixelFormat::Bgra8,
            bytes: vec![val; w as usize * h as usize * 4],
            display: None,
        }
    }

    struct ScriptedRawBackend {
        frames: Vec<RawFrame>,
        idx: AtomicUsize,
        poll_times: Mutex<Vec<Instant>>,
    }

    impl ScriptedRawBackend {
        fn new(frames: Vec<RawFrame>) -> Self {
            Self {
                frames,
                idx: AtomicUsize::new(0),
                poll_times: Mutex::new(Vec::new()),
            }
        }

        fn polls(&self) -> usize {
            self.idx.load(Ordering::SeqCst)
        }
    }

    impl ScreenCapture for ScriptedRawBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Unsupported("unused".into())) })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
            self.poll_times
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Instant::now());
            let i = self.idx.fetch_add(1, Ordering::SeqCst);
            let frame = self.frames[i.min(self.frames.len() - 1)].clone();
            Box::pin(async move { Ok(Some(frame)) })
        }
    }

    struct PngFallbackBackend {
        png_bytes: Vec<u8>,
    }

    impl ScreenCapture for PngFallbackBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            let bytes = self.png_bytes.clone();
            Box::pin(async move {
                Ok(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes,
                    width: Some(16),
                    height: Some(16),
                })
            })
        }
    }

    #[test]
    fn start_outside_tokio_runtime_returns_error_instead_of_panicking() {
        let backend = Arc::new(ScriptedRawBackend::new(vec![solid_raw(8, 8, 10)]));
        let res = ScreenStream::start(backend, ScreenStreamConfig::default());
        assert!(matches!(res, Err(CuError::Backend(_))));
    }

    #[tokio::test]
    async fn luma_gate_suppresses_small_changes_and_publishes_large_changes() {
        let f0 = solid_raw(16, 16, 40);
        // 2-LSB change is below luma_diff_threshold=6 -> suppressed
        let f1 = solid_raw(16, 16, 42);
        // 40-LSB change exceeds threshold -> published as seq=2
        let f2 = solid_raw(16, 16, 80);

        let backend = Arc::new(ScriptedRawBackend::new(vec![
            f0.clone(),
            f1.clone(),
            f1,
            f2,
        ]));
        let stream = ScreenStream::start(
            Arc::clone(&backend),
            ScreenStreamConfig {
                min_interval_ms: 5,
                idle_interval_ms: 20,
                luma_diff_threshold: 6,
                idle_after_unchanged: 2,
                monitor_id: None,
            },
        )
        .expect("start stream");

        let mut rx = stream.subscribe();
        // Wait for seq=1
        rx.wait_for(|opt| opt.as_ref().is_some_and(|f| f.seq == 1))
            .await
            .expect("seq 1");
        // Wait for seq=2 (meaning f1 was skipped and f2 triggered publish)
        rx.wait_for(|opt| opt.as_ref().is_some_and(|f| f.seq == 2))
            .await
            .expect("seq 2");

        let latest = stream.latest().expect("latest");
        assert_eq!(latest.seq, 2);
        assert!(latest.changed_from_prev);
        assert!(backend.polls() >= 4);
        stream.stop();
    }

    #[tokio::test]
    async fn zero_threshold_gates_on_exact_frame_hash() {
        let f0 = solid_raw(16, 16, 50);
        let f1 = solid_raw(16, 16, 51);
        let backend = Arc::new(ScriptedRawBackend::new(vec![f0.clone(), f0, f1]));

        let stream = ScreenStream::start(
            Arc::clone(&backend),
            ScreenStreamConfig {
                min_interval_ms: 5,
                idle_interval_ms: 20,
                luma_diff_threshold: 0,
                idle_after_unchanged: 2,
                monitor_id: None,
            },
        )
        .expect("start stream");

        let mut rx = stream.subscribe();
        rx.wait_for(|opt| opt.as_ref().is_some_and(|f| f.seq == 2))
            .await
            .expect("seq 2 on 1-LSB hash change");
        assert_eq!(stream.latest().expect("latest").seq, 2);
        stream.stop();
    }

    #[tokio::test]
    async fn unchanged_streak_backs_off_to_idle_interval() {
        let backend = Arc::new(ScriptedRawBackend::new(vec![solid_raw(8, 8, 100)]));
        let stream = ScreenStream::start(
            Arc::clone(&backend),
            ScreenStreamConfig {
                min_interval_ms: 5,
                idle_interval_ms: 60,
                luma_diff_threshold: 6,
                idle_after_unchanged: 2,
                monitor_id: None,
            },
        )
        .expect("start stream");

        let mut rx = stream.subscribe();
        rx.wait_for(|opt| opt.is_some()).await.expect("first frame");
        tokio::time::sleep(Duration::from_millis(160)).await;
        stream.stop();

        let times = backend
            .poll_times
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        // After 2 unchanged polls, subsequent poll deltas should reflect idle_interval_ms (~60ms),
        // keeping total polls well below the ~32 polls that 5ms polling would produce in 160ms.
        assert!(
            times.len() < 12,
            "expected idle backoff to throttle polls, got {}",
            times.len()
        );
        let has_idle_gap = times
            .windows(2)
            .any(|w| w[1].saturating_duration_since(w[0]) >= Duration::from_millis(45));
        assert!(has_idle_gap, "expected at least one idle interval gap");
    }

    #[tokio::test]
    async fn falls_back_to_capture_screen_png_when_capture_raw_returns_none() {
        let pixels = vec![123u8; 16 * 16 * 3];
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&pixels, 16, 16, ColorType::Rgb8.into())
            .expect("encode png");

        let backend = Arc::new(PngFallbackBackend { png_bytes });
        let stream = ScreenStream::start(
            backend,
            ScreenStreamConfig {
                min_interval_ms: 10,
                idle_interval_ms: 50,
                luma_diff_threshold: 6,
                idle_after_unchanged: 2,
                monitor_id: None,
            },
        )
        .expect("start stream");

        let mut rx = stream.subscribe();
        rx.wait_for(|opt| opt.is_some())
            .await
            .expect("png decoded frame");
        let sf = stream.latest().expect("latest");
        assert_eq!(sf.frame.width, 16);
        assert_eq!(sf.frame.height, 16);
        assert_eq!(sf.frame.format, PixelFormat::Rgb8);
        stream.stop();
    }

    struct MonitorScriptedBackend {
        raw: Option<RawFrame>,
        png_bytes: Vec<u8>,
        monitor_raw_calls: Mutex<Vec<String>>,
        monitor_png_calls: Mutex<Vec<String>>,
        default_calls: std::sync::atomic::AtomicUsize,
    }

    impl ScreenCapture for MonitorScriptedBackend {
        fn capture_screen(
            &self,
        ) -> crate::traits::BoxFuture<'_, CuResult<crate::types::Screenshot>> {
            self.default_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(CuError::Backend("unexpected capture_screen".into())) })
        }

        fn capture_raw(&self) -> crate::traits::BoxFuture<'_, CuResult<Option<RawFrame>>> {
            self.default_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(CuError::Backend("unexpected capture_raw".into())) })
        }

        fn capture_monitor_raw(
            &self,
            id: &str,
        ) -> crate::traits::BoxFuture<'_, CuResult<Option<RawFrame>>> {
            let id = id.to_string();
            Box::pin(async move {
                self.monitor_raw_calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(id);
                Ok(self.raw.clone())
            })
        }

        fn capture_monitor(
            &self,
            id: &str,
        ) -> crate::traits::BoxFuture<'_, CuResult<crate::types::Screenshot>> {
            let id = id.to_string();
            Box::pin(async move {
                self.monitor_png_calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(id);
                Ok(crate::types::Screenshot {
                    bytes: self.png_bytes.clone(),
                    mime_type: "image/png".into(),
                    width: Some(8),
                    height: Some(8),
                })
            })
        }
    }

    #[tokio::test]
    async fn monitor_id_uses_capture_monitor_raw_and_falls_back_to_capture_monitor() {
        let backend_raw = Arc::new(MonitorScriptedBackend {
            raw: Some(solid_raw(8, 8, 77)),
            png_bytes: Vec::new(),
            monitor_raw_calls: Mutex::new(Vec::new()),
            monitor_png_calls: Mutex::new(Vec::new()),
            default_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let stream_raw = ScreenStream::start(
            Arc::clone(&backend_raw),
            ScreenStreamConfig {
                min_interval_ms: 5,
                idle_interval_ms: 20,
                luma_diff_threshold: 6,
                idle_after_unchanged: 2,
                monitor_id: Some("monitor-2".into()),
            },
        )
        .expect("start raw monitor stream");
        stream_raw
            .subscribe()
            .wait_for(|opt| opt.is_some())
            .await
            .expect("raw monitor frame");
        stream_raw.stop();
        assert_eq!(
            backend_raw
                .default_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            backend_raw
                .monitor_raw_calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .all(|id| id == "monitor-2")
        );

        let pixels = vec![90u8; 8 * 8 * 3];
        let mut png_bytes = Vec::new();
        PngEncoder::new(&mut png_bytes)
            .write_image(&pixels, 8, 8, ColorType::Rgb8.into())
            .expect("encode png");
        let backend_png = Arc::new(MonitorScriptedBackend {
            raw: None,
            png_bytes,
            monitor_raw_calls: Mutex::new(Vec::new()),
            monitor_png_calls: Mutex::new(Vec::new()),
            default_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let stream_png = ScreenStream::start(
            Arc::clone(&backend_png),
            ScreenStreamConfig {
                min_interval_ms: 5,
                idle_interval_ms: 20,
                luma_diff_threshold: 6,
                idle_after_unchanged: 2,
                monitor_id: Some("monitor-2".into()),
            },
        )
        .expect("start png monitor stream");
        stream_png
            .subscribe()
            .wait_for(|opt| opt.is_some())
            .await
            .expect("png monitor frame");
        stream_png.stop();
        assert_eq!(
            backend_png
                .default_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            0
        );
        assert!(
            !backend_png
                .monitor_png_calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn set_paused_halts_captures_resumes_and_stops_cleanly_while_paused() {
        let f0 = solid_raw(8, 8, 10);
        let f1 = solid_raw(8, 8, 50);
        let f2 = solid_raw(8, 8, 100);
        let backend = Arc::new(ScriptedRawBackend::new(vec![f0, f1, f2]));
        let stream = ScreenStream::start(
            Arc::clone(&backend),
            ScreenStreamConfig {
                min_interval_ms: 5,
                idle_interval_ms: 10,
                luma_diff_threshold: 6,
                idle_after_unchanged: 2,
                monitor_id: None,
            },
        )
        .expect("start stream");

        let mut rx = stream.subscribe();
        rx.wait_for(|opt| opt.is_some()).await.expect("first frame");

        stream.set_paused(true);
        assert!(stream.is_paused());
        tokio::time::sleep(Duration::from_millis(20)).await;
        let polls_when_paused = backend.polls();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(backend.polls(), polls_when_paused);

        stream.set_paused(false);
        assert!(!stream.is_paused());
        rx.wait_for(|opt| opt.as_ref().is_some_and(|f| f.seq >= 2))
            .await
            .expect("resumed frame");

        // Stopping while paused must exit cleanly without deadlock.
        stream.set_paused(true);
        tokio::time::sleep(Duration::from_millis(10)).await;
        stream.stop();
    }
}
