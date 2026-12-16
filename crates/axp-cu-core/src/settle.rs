//! Adaptive frame-settle polling for [`ScreenCapture`] backends.

use std::time::{Duration, Instant};

use crate::error::{CuError, CuResult};
use crate::frame_delta::{FrameDelta, FrameDeltaConfig, compute_frame_delta, hash_frame};
use crate::traits::ScreenCapture;
use crate::types::RawFrame;

/// Configuration for [`wait_for_frame_settle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettleOptions {
    /// Initial delay before the first poll, in milliseconds.
    pub initial_delay_ms: u64,
    /// Delay between consecutive polls, in milliseconds.
    pub poll_interval_ms: u64,
    /// Maximum total time to wait before returning the latest frame, in milliseconds.
    pub max_wait_ms: u64,
    /// Number of consecutive identical polls required after a change is observed
    /// before declaring the frame settled.
    pub stable_polls: u8,
    /// Configuration passed to [`compute_frame_delta`] when computing the final diff.
    pub delta_config: FrameDeltaConfig,
}

impl Default for SettleOptions {
    fn default() -> Self {
        Self {
            initial_delay_ms: 40,
            poll_interval_ms: 40,
            max_wait_ms: 600,
            stable_polls: 1,
            delta_config: FrameDeltaConfig::default(),
        }
    }
}

/// Result returned by [`wait_for_frame_settle`].
#[derive(Debug, Clone)]
pub struct SettleOutcome {
    /// Latest captured [`RawFrame`].
    pub frame: RawFrame,
    /// Structural/luma diff between `pre_frame` and [`Self::frame`].
    pub diff: FrameDelta,
    /// `true` if the frame changed and remained stable for `stable_polls` polls.
    pub settled: bool,
    /// `true` if [`Self::frame`] differs from `pre_frame`.
    pub changed: bool,
    /// Total elapsed wall-clock time in milliseconds.
    pub elapsed_ms: u64,
    /// Number of `capture_raw` polls performed.
    pub polls: u32,
}

/// Polls `backend.capture_raw()` until the screen changes relative to `pre_frame`
/// and stabilizes for `opts.stable_polls` consecutive polls, or until
/// `opts.max_wait_ms` elapses.
///
/// Returns [`CuError::Unsupported`] if the backend does not support `capture_raw()`.
pub async fn wait_for_frame_settle<B: ScreenCapture + ?Sized>(
    backend: &B,
    pre_frame: &RawFrame,
    opts: SettleOptions,
) -> CuResult<SettleOutcome> {
    let bpp = match pre_frame.format {
        crate::frame_delta::PixelFormat::Rgb8 => 3usize,
        crate::frame_delta::PixelFormat::Rgba8 | crate::frame_delta::PixelFormat::Bgra8 => 4usize,
    };
    let expected_len = (pre_frame.width as usize)
        .saturating_mul(pre_frame.height as usize)
        .saturating_mul(bpp);
    if pre_frame.width == 0 || pre_frame.height == 0 || pre_frame.bytes.len() < expected_len {
        return Err(CuError::InvalidInput(format!(
            "invalid pre_frame: {}x{} {:?} with {} bytes (expected at least {expected_len})",
            pre_frame.width,
            pre_frame.height,
            pre_frame.format,
            pre_frame.bytes.len()
        )));
    }

    let start = Instant::now();
    let pre_hash = hash_frame(&pre_frame.bytes);
    let poll_interval_ms = opts.poll_interval_ms.max(10);
    let initial_delay_ms = opts.initial_delay_ms.min(opts.max_wait_ms);

    if initial_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(initial_delay_ms)).await;
    }

    let mut polls: u32 = 0;
    let mut last_hash: Option<u64> = None;
    let mut saw_change = false;
    let mut stable_count: u8 = 0;
    let mut latest_frame: Option<RawFrame>;

    loop {
        let cur = backend.capture_raw().await?.ok_or_else(|| {
            CuError::Unsupported("wait_for_frame_settle requires capture_raw".to_string())
        })?;
        polls += 1;

        let cur_hash = hash_frame(&cur.bytes);
        let changed_vs_pre = cur_hash != pre_hash;

        if changed_vs_pre {
            if !saw_change {
                saw_change = true;
                stable_count = 0;
            } else if last_hash == Some(cur_hash) {
                stable_count = stable_count.saturating_add(1);
            } else {
                stable_count = 0;
            }

            if saw_change && stable_count >= opts.stable_polls {
                if cur.width != pre_frame.width
                    || cur.height != pre_frame.height
                    || cur.format != pre_frame.format
                {
                    return Err(CuError::InvalidInput(format!(
                        "frame dimension/format mismatch: expected {}x{} {:?}, got {}x{} {:?}",
                        pre_frame.width,
                        pre_frame.height,
                        pre_frame.format,
                        cur.width,
                        cur.height,
                        cur.format
                    )));
                }
                let diff = compute_frame_delta(
                    &pre_frame.bytes,
                    &cur.bytes,
                    pre_frame.width,
                    pre_frame.height,
                    pre_frame.format,
                    opts.delta_config,
                )?;
                let changed = !diff.unchanged;
                return Ok(SettleOutcome {
                    frame: cur,
                    diff,
                    settled: true,
                    changed,
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    polls,
                });
            }
        } else {
            saw_change = false;
            stable_count = 0;
        }

        last_hash = Some(cur_hash);
        latest_frame = Some(cur);

        let elapsed = start.elapsed().as_millis() as u64;
        if elapsed >= opts.max_wait_ms {
            let frame = latest_frame.unwrap_or_else(|| pre_frame.clone());
            if frame.width != pre_frame.width
                || frame.height != pre_frame.height
                || frame.format != pre_frame.format
            {
                return Err(CuError::InvalidInput(format!(
                    "frame dimension/format mismatch: expected {}x{} {:?}, got {}x{} {:?}",
                    pre_frame.width,
                    pre_frame.height,
                    pre_frame.format,
                    frame.width,
                    frame.height,
                    frame.format
                )));
            }
            let diff = compute_frame_delta(
                &pre_frame.bytes,
                &frame.bytes,
                pre_frame.width,
                pre_frame.height,
                pre_frame.format,
                opts.delta_config,
            )?;
            let changed = !diff.unchanged;
            return Ok(SettleOutcome {
                frame,
                diff,
                settled: false,
                changed,
                elapsed_ms: elapsed,
                polls,
            });
        }

        let remaining = opts.max_wait_ms.saturating_sub(elapsed);
        let sleep_ms = poll_interval_ms.min(remaining);
        if sleep_ms > 0 {
            tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_delta::PixelFormat;
    use crate::traits::BoxFuture;
    use crate::types::Screenshot;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn solid_frame(val: u8) -> RawFrame {
        RawFrame {
            width: 8,
            height: 8,
            format: PixelFormat::Rgb8,
            bytes: vec![val; 8 * 8 * 3],
            display: None,
        }
    }

    struct SequenceRawBackend {
        frames: Vec<RawFrame>,
        idx: AtomicUsize,
    }

    impl ScreenCapture for SequenceRawBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Unsupported("unused".into())) })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
            let i = self.idx.fetch_add(1, Ordering::SeqCst);
            let frame = self.frames[i.min(self.frames.len() - 1)].clone();
            Box::pin(async move { Ok(Some(frame)) })
        }
    }

    struct NoRawBackend;

    impl ScreenCapture for NoRawBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Unsupported("unused".into())) })
        }
    }

    #[tokio::test]
    async fn settles_early_on_change_and_stabilize() {
        let pre = solid_frame(10);
        let changed = solid_frame(200);
        let backend = SequenceRawBackend {
            frames: vec![changed.clone(), changed],
            idx: AtomicUsize::new(0),
        };
        let opts = SettleOptions {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_wait_ms: 500,
            stable_polls: 1,
            delta_config: FrameDeltaConfig::default(),
        };
        let outcome = wait_for_frame_settle(&backend, &pre, opts)
            .await
            .expect("settle");
        assert!(outcome.settled);
        assert_eq!(outcome.changed, !outcome.diff.unchanged);
        assert!(outcome.changed);
        assert_eq!(outcome.polls, 2);
    }

    #[tokio::test]
    async fn stable_polls_zero_returns_on_first_change() {
        let pre = solid_frame(10);
        let changed = solid_frame(200);
        let backend = SequenceRawBackend {
            frames: vec![changed],
            idx: AtomicUsize::new(0),
        };
        let opts = SettleOptions {
            initial_delay_ms: 0,
            poll_interval_ms: 0,
            max_wait_ms: 500,
            stable_polls: 0,
            delta_config: FrameDeltaConfig::default(),
        };
        let outcome = wait_for_frame_settle(&backend, &pre, opts)
            .await
            .expect("settle");
        assert!(outcome.settled);
        assert_eq!(outcome.changed, !outcome.diff.unchanged);
        assert!(outcome.changed);
        assert_eq!(outcome.polls, 1);
    }

    #[tokio::test]
    async fn rejects_malformed_pre_frame() {
        let bad = RawFrame {
            width: 8,
            height: 8,
            format: PixelFormat::Rgb8,
            bytes: vec![0; 4],
            display: None,
        };
        let err = wait_for_frame_settle(&NoRawBackend, &bad, SettleOptions::default())
            .await
            .expect_err("expected InvalidInput");
        assert!(matches!(err, CuError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn times_out_when_frame_unchanged() {
        let pre = solid_frame(10);
        let backend = SequenceRawBackend {
            frames: vec![pre.clone()],
            idx: AtomicUsize::new(0),
        };
        let opts = SettleOptions {
            initial_delay_ms: 0,
            poll_interval_ms: 5,
            max_wait_ms: 20,
            stable_polls: 1,
            delta_config: FrameDeltaConfig::default(),
        };
        let outcome = wait_for_frame_settle(&backend, &pre, opts)
            .await
            .expect("timeout");
        assert!(!outcome.settled);
        assert!(!outcome.changed);
        assert!(outcome.polls >= 1);
    }

    #[tokio::test]
    async fn returns_not_supported_when_capture_raw_is_none() {
        let pre = solid_frame(10);
        let err = wait_for_frame_settle(&NoRawBackend, &pre, SettleOptions::default())
            .await
            .expect_err("expected Unsupported");
        assert!(matches!(err, CuError::Unsupported(_)));
    }
}
