use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axp_cu_core::{
    CoordSpace, CuError, CuResult, DEFAULT_LUMA_THRESHOLD, DirtyRect, DisplayGeometry,
    FrameDeltaConfig, LumaGrid, PixelFormat, ScreenCapture, StaleMode, VisualDiff,
    compute_frame_delta, convert_and_hash_rgb8, hash_frame,
};
use axum::Json;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageBuffer, ImageFormat, Rgb};
use serde::{Deserialize, Serialize};

use crate::crop::{CropError, CropFormat, CropRequest, crop_frame};

const DEFAULT_JPEG_QUALITY: u8 = 75;
const DEFAULT_MAX_WIDTH: u32 = 1280;
const MIN_WIDTH: u32 = 64;
const MAX_WIDTH: u32 = 3840;
const DEFAULT_STREAM_FPS: u8 = 10;
const MAX_STREAM_FPS: u8 = 30;
const MAX_HISTORY_BYTES: usize = 128 * 1024 * 1024;
const MIN_HISTORY_FRAMES: usize = 2;
const MAX_FRAME_META: usize = 64;
const MAX_DOWNSCALED_HISTORY: usize = 8;
const DOWNSCALED_MAX_WIDTH: u32 = 960;
const MAX_ENCODED_JPEG_CACHE: usize = 4;
const MAX_PNG_BURST_FRAMES: usize = 3;

#[derive(Debug, Deserialize)]
struct ScreenQuery {
    q: Option<u8>,
    max_w: Option<u32>,
    #[serde(default)]
    monitor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeltaQuery {
    since: Option<u64>,
    q: Option<u8>,
    max_w: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct StreamQuery {
    q: Option<u8>,
    max_w: Option<u32>,
    fps: Option<u8>,
    dedup: Option<u8>,
    codec: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CropQuery {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    coord_space: Option<String>,
    image_width: Option<u32>,
    image_height: Option<u32>,
    seq: Option<u64>,
    allow_recapture: Option<u8>,
    grid: Option<u8>,
    format: Option<String>,
    q: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    n: Option<usize>,
    stride_ms: Option<u64>,
    q: Option<u8>,
    max_w: Option<u32>,
}

/// Cached decoded screen frame with sequence number and FNV-1a pixel hash.
#[derive(Debug, Clone)]
pub struct CachedFrame {
    /// Monotonically increasing sequence number for distinct frame contents.
    pub seq: u64,
    /// 64-bit FNV-1a hash of the `Rgb8` pixel buffer.
    pub hash: u64,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Packed `Rgb8` pixel buffer.
    pub rgb: Arc<Vec<u8>>,
    /// Downsampled `256x160` luma grid for fast change detection.
    pub luma: Arc<LumaGrid>,
    /// Optional logical display geometry associated with this capture.
    pub display: Option<DisplayGeometry>,
    /// Monotonic capture timestamp.
    pub captured_at: Instant,
    /// Wall-clock Unix epoch timestamp in milliseconds.
    pub timestamp_ms: u64,
    /// Cache invalidation generation satisfied by this capture.
    pub captured_gen: u64,
}

/// Lightweight per-frame metadata retained in a 64-entry ring even after full-res eviction.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameMeta {
    pub seq: u64,
    pub captured_at: Instant,
    pub timestamp_ms: u64,
    pub full_w: u32,
    pub full_h: u32,
    pub display: Option<DisplayGeometry>,
    pub last_served_dims: Option<(u32, u32)>,
}

/// Downscaled `Rgb8` frame retained in the 8-slot history ring.
#[derive(Debug, Clone)]
pub struct DownscaledFrame {
    pub seq: u64,
    pub captured_at: Instant,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub rgb: Arc<Vec<u8>>,
}

struct CacheState {
    next_seq: u64,
    captured_gen: u64,
    history: VecDeque<CachedFrame>,
    history_bytes: usize,
    frame_meta: VecDeque<FrameMeta>,
    downscaled_history: VecDeque<DownscaledFrame>,
}

enum RawRefreshOutcome {
    Unchanged(CachedFrame),
    Changed {
        width: u32,
        height: u32,
        rgb: Vec<u8>,
        hash: u64,
        luma: LumaGrid,
        display: Option<DisplayGeometry>,
        downscaled: (u32, u32, Vec<u8>),
    },
}

type EncodedJpegEntry = ((u64, u8, u32), bytes::Bytes);

fn now_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn downscale_rgb_nearest(rgb: &[u8], width: u32, height: u32, max_w: u32) -> (u32, u32, Vec<u8>) {
    if max_w == 0 || width <= max_w || width == 0 || height == 0 {
        return (width, height, rgb.to_vec());
    }
    let Some(view) = ImageBuffer::<Rgb<u8>, &[u8]>::from_raw(width, height, rgb) else {
        return (width, height, rgb.to_vec());
    };
    let (new_w, new_h) = resized_dimensions(width, height, max_w);
    let resized = image::imageops::resize(&view, new_w, new_h, FilterType::Nearest);
    (new_w, new_h, resized.into_raw())
}

/// Single-flight screen cache with bounded history and proactive invalidation.
pub struct MediaCache<B> {
    backend: Arc<B>,
    refresh_lock: tokio::sync::Mutex<()>,
    state: RwLock<CacheState>,
    invalidation_gen: AtomicU64,
    encoded_jpeg: Mutex<VecDeque<EncodedJpegEntry>>,
    supports_raw: AtomicBool,
    frame_tx: tokio::sync::watch::Sender<Option<Arc<CachedFrame>>>,
}

impl<B> MediaCache<B> {
    /// Returns a reference to the underlying screen capture backend.
    #[must_use]
    pub fn backend(&self) -> &Arc<B> {
        &self.backend
    }

    /// Creates a new empty cache backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        let (frame_tx, _) = tokio::sync::watch::channel(None);
        Self {
            backend,
            refresh_lock: tokio::sync::Mutex::new(()),
            state: RwLock::new(CacheState {
                next_seq: 1,
                captured_gen: 0,
                history: VecDeque::with_capacity(MIN_HISTORY_FRAMES),
                history_bytes: 0,
                frame_meta: VecDeque::with_capacity(MAX_FRAME_META),
                downscaled_history: VecDeque::with_capacity(MAX_DOWNSCALED_HISTORY),
            }),
            invalidation_gen: AtomicU64::new(1),
            encoded_jpeg: Mutex::new(VecDeque::with_capacity(MAX_ENCODED_JPEG_CACHE)),
            supports_raw: AtomicBool::new(true),
            frame_tx,
        }
    }

    /// Subscribes to raw decoded frame updates upstream of per-client encoding.
    #[must_use]
    pub fn subscribe_frames(&self) -> tokio::sync::watch::Receiver<Option<Arc<CachedFrame>>> {
        self.frame_tx.subscribe()
    }

    /// Returns the JPEG-encoded bytes for `(frame.seq, q, max_w)`, reusing the
    /// 4-entry LRU cache on hit or encoding on a blocking worker thread on miss.
    pub async fn get_encoded_jpeg(
        &self,
        frame: &CachedFrame,
        q: u8,
        max_w: u32,
    ) -> Result<bytes::Bytes, String> {
        let key = (frame.seq, q, max_w);
        {
            let mut guard = self.encoded_jpeg.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().position(|(cached_key, _)| *cached_key == key)
                && let Some(entry) = guard.remove(pos)
            {
                let bytes = entry.1.clone();
                guard.push_back(entry);
                return Ok(bytes);
            }
        }

        let rgb = Arc::clone(&frame.rgb);
        let width = frame.width;
        let height = frame.height;
        let encoded = tokio::task::spawn_blocking(move || {
            encode_jpeg_from_rgb(&rgb, width, height, q, max_w)
        })
        .await
        .map_err(|err| format!("jpeg encoding task failed: {err}"))??;

        let bytes = bytes::Bytes::from(encoded);
        {
            let mut guard = self.encoded_jpeg.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.iter().position(|(cached_key, _)| *cached_key == key) {
                guard.remove(pos);
            } else if guard.len() >= MAX_ENCODED_JPEG_CACHE {
                guard.pop_front();
            }
            guard.push_back((key, bytes.clone()));
        }
        Ok(bytes)
    }

    /// Records the last served image dimensions for `seq` (called only by `/media/screen.jpg`
    /// and `screen_observe`, never `/media/stream`).
    pub fn record_served_dims(&self, seq: u64, w: u32, h: u32) {
        if w == 0 || h == 0 {
            return;
        }
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(meta) = state.frame_meta.iter_mut().rfind(|m| m.seq == seq) {
            meta.last_served_dims = Some((w, h));
        }
    }

    /// Looks up lightweight metadata for `seq` in the 64-entry ring.
    #[must_use]
    pub fn frame_meta_by_seq(&self, seq: u64) -> Option<FrameMeta> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.frame_meta.iter().rfind(|m| m.seq == seq).cloned()
    }

    /// Returns up to `n` most recent downscaled history frames (oldest to newest).
    #[must_use]
    pub fn recent_downscaled(&self, n: usize) -> Vec<DownscaledFrame> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        let len = state.downscaled_history.len();
        let skip = len.saturating_sub(n);
        state
            .downscaled_history
            .iter()
            .skip(skip)
            .cloned()
            .collect()
    }

    /// Returns the most recently cached frame, if any.
    #[cfg(test)]
    #[must_use]
    pub fn current(&self) -> Option<CachedFrame> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.history.back().cloned()
    }

    fn fresh_frame(&self, target_gen: u64) -> Option<CachedFrame> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        (state.captured_gen >= target_gen)
            .then(|| state.history.back().cloned())
            .flatten()
    }

    /// Looks up a previously captured frame by sequence number in bounded history.
    #[must_use]
    pub fn frame_by_seq(&self, seq: u64) -> Option<CachedFrame> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state
            .history
            .iter()
            .rfind(|frame| frame.seq == seq)
            .cloned()
    }

    /// Returns `true` if `frame` still satisfies the current cache invalidation generation.
    #[must_use]
    pub fn is_frame_fresh(&self, frame: &CachedFrame) -> bool {
        frame.captured_gen >= self.invalidation_gen.load(Ordering::Acquire)
    }

    /// Returns the sequence number of the latest cached frame if it is still
    /// fresh for the current invalidation generation.
    #[must_use]
    pub fn latest_seq(&self) -> Option<u64> {
        let target_gen = self.invalidation_gen.load(Ordering::Acquire);
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        (state.captured_gen >= target_gen)
            .then(|| state.history.back().map(|frame| frame.seq))
            .flatten()
    }

    /// Returns `true` if the pixel region around logical `(x, y)` with radius `half_box`
    /// has changed since `frame_seq`, or if `frame_seq` is unavailable or `(x, y)`
    /// is out of bounds.
    #[cfg(test)]
    #[must_use]
    pub fn is_region_stale(&self, frame_seq: u64, x: i32, y: i32, half_box: u32) -> bool {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        if state.captured_gen < self.invalidation_gen.load(Ordering::Acquire) {
            return true;
        }
        let Some(current) = state.history.back() else {
            return true;
        };
        let Some(reference) = state.history.iter().rfind(|frame| frame.seq == frame_seq) else {
            return true;
        };
        if reference.width != current.width || reference.height != current.height {
            return true;
        }
        let display = current
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(current.width, current.height));
        let Some((ux, uy)) = display.to_frame_pixel(
            f64::from(x),
            f64::from(y),
            CoordSpace::Logical,
            current.width,
            current.height,
            None,
        ) else {
            return true;
        };
        let scaled_half_box =
            scaled_half_box_for_display(&display, current.width, current.height, half_box);
        if reference.seq == current.seq {
            return false;
        }
        region_differs(reference, current, ux, uy, scaled_half_box)
    }

    /// Resolves `(x, y)` in `space` directly to frame pixels via `DisplayGeometry::to_frame_pixel`
    /// and checks staleness according to `mode`.
    /// Returns `false` when `mode == StaleMode::Off` or when `(x, y)` lies outside the captured
    /// display bounds (e.g. on an uncaptured secondary monitor).
    #[must_use]
    pub fn is_region_stale_in_space(
        &self,
        frame_seq: u64,
        x: f64,
        y: f64,
        space: CoordSpace,
        img_dims: Option<(u32, u32)>,
        mode: StaleMode,
    ) -> bool {
        if mode == StaleMode::Off {
            return false;
        }
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        if state.captured_gen < self.invalidation_gen.load(Ordering::Acquire) {
            return true;
        }
        let Some(current) = state.history.back() else {
            return true;
        };
        let Some(reference) = state.history.iter().rfind(|frame| frame.seq == frame_seq) else {
            return true;
        };
        if reference.width != current.width || reference.height != current.height {
            return true;
        }
        let display = current
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(current.width, current.height));
        let Some((ux, uy)) =
            display.to_frame_pixel(x, y, space, current.width, current.height, img_dims)
        else {
            return false;
        };
        if reference.seq == current.seq {
            return false;
        }
        match mode {
            StaleMode::Off => false,
            StaleMode::Strict => {
                let scaled_half_box =
                    scaled_half_box_for_display(&display, current.width, current.height, 8);
                region_differs(reference, current, ux, uy, scaled_half_box)
            }
            StaleMode::Structural => {
                let scaled_half_box = (12.0 * f64::from(display.effective_scale()))
                    .round()
                    .clamp(1.0, f64::from(u32::MAX)) as u32;
                region_differs_structural(reference, current, ux, uy, scaled_half_box)
            }
        }
    }

    /// Returns `true` if the backend has reported raw frame capture support.
    #[must_use]
    pub fn supports_raw_capture(&self) -> bool {
        self.supports_raw.load(Ordering::Relaxed)
    }
}

fn scaled_half_box_for_display(
    display: &DisplayGeometry,
    frame_w: u32,
    frame_h: u32,
    half_box: u32,
) -> u32 {
    if display.width_pt > 0 && display.height_pt > 0 {
        let scale_x = f64::from(frame_w) / f64::from(display.width_pt);
        let scale_y = f64::from(frame_h) / f64::from(display.height_pt);
        let box_scale = scale_x.max(scale_y).max(1.0).ceil();
        (f64::from(half_box) * box_scale).clamp(0.0, f64::from(u32::MAX)) as u32
    } else {
        half_box
    }
}

fn region_differs(
    reference: &CachedFrame,
    current: &CachedFrame,
    ux: u32,
    uy: u32,
    scaled_half_box: u32,
) -> bool {
    let x0 = ux.saturating_sub(scaled_half_box);
    let y0 = uy.saturating_sub(scaled_half_box);
    let x1 = ux
        .saturating_add(scaled_half_box)
        .min(current.width.saturating_sub(1));
    let y1 = uy
        .saturating_add(scaled_half_box)
        .min(current.height.saturating_sub(1));
    let Some(row_stride) = usize::try_from(current.width)
        .ok()
        .and_then(|w| w.checked_mul(3))
    else {
        return true;
    };
    let Some(col_start) = usize::try_from(x0).ok().and_then(|x| x.checked_mul(3)) else {
        return true;
    };
    let Some(col_end) = usize::try_from(x1)
        .ok()
        .and_then(|x| x.checked_add(1))
        .and_then(|x| x.checked_mul(3))
    else {
        return true;
    };

    for py in y0..=y1 {
        let Some(row_offset) = usize::try_from(py)
            .ok()
            .and_then(|y| y.checked_mul(row_stride))
        else {
            return true;
        };
        let (Some(start), Some(end)) = (
            row_offset.checked_add(col_start),
            row_offset.checked_add(col_end),
        ) else {
            return true;
        };
        let (Some(ref_row), Some(cur_row)) =
            (reference.rgb.get(start..end), current.rgb.get(start..end))
        else {
            return true;
        };
        if ref_row
            .iter()
            .zip(cur_row.iter())
            .any(|(&r, &c)| r.abs_diff(c) > 8)
        {
            return true;
        }
    }
    false
}

fn region_differs_structural(
    reference: &CachedFrame,
    current: &CachedFrame,
    ux: u32,
    uy: u32,
    scaled_half_box: u32,
) -> bool {
    let x0 = ux.saturating_sub(scaled_half_box);
    let y0 = uy.saturating_sub(scaled_half_box);
    let x1 = ux
        .saturating_add(scaled_half_box)
        .min(current.width.saturating_sub(1));
    let y1 = uy
        .saturating_add(scaled_half_box)
        .min(current.height.saturating_sub(1));
    let Some(row_stride) = usize::try_from(current.width)
        .ok()
        .and_then(|w| w.checked_mul(3))
    else {
        return true;
    };
    let Some(col_start) = usize::try_from(x0).ok().and_then(|x| x.checked_mul(3)) else {
        return true;
    };
    let Some(col_end) = usize::try_from(x1)
        .ok()
        .and_then(|x| x.checked_add(1))
        .and_then(|x| x.checked_mul(3))
    else {
        return true;
    };

    let mut total_pixels: usize = 0;
    let mut diff_pixels: usize = 0;

    for py in y0..=y1 {
        let Some(row_offset) = usize::try_from(py)
            .ok()
            .and_then(|y| y.checked_mul(row_stride))
        else {
            return true;
        };
        let (Some(start), Some(end)) = (
            row_offset.checked_add(col_start),
            row_offset.checked_add(col_end),
        ) else {
            return true;
        };
        let (Some(ref_row), Some(cur_row)) =
            (reference.rgb.get(start..end), current.rgb.get(start..end))
        else {
            return true;
        };
        let (ref_pxs, _) = ref_row.as_chunks::<3>();
        let (cur_pxs, _) = cur_row.as_chunks::<3>();
        for (r, c) in ref_pxs.iter().zip(cur_pxs.iter()) {
            total_pixels += 1;
            if r[0].abs_diff(c[0]) > 12 || r[1].abs_diff(c[1]) > 12 || r[2].abs_diff(c[2]) > 12 {
                diff_pixels += 1;
            }
        }
    }

    total_pixels > 0 && diff_pixels.saturating_mul(10) > total_pixels.saturating_mul(3)
}

async fn compute_cached_delta(
    pre: &CachedFrame,
    post: &CachedFrame,
) -> CuResult<(bool, f32, Vec<DirtyRect>)> {
    if pre.seq == post.seq {
        return Ok((false, 0.0, Vec::new()));
    }
    if pre.width != post.width || pre.height != post.height {
        return Ok((
            true,
            1.0,
            vec![DirtyRect {
                x: 0,
                y: 0,
                width: post.width,
                height: post.height,
            }],
        ));
    }
    let pre_rgb = Arc::clone(&pre.rgb);
    let post_rgb = Arc::clone(&post.rgb);
    let width = post.width;
    let height = post.height;
    tokio::task::spawn_blocking(move || {
        let cfg = FrameDeltaConfig {
            tile_size: 16,
            ..FrameDeltaConfig::default()
        };
        let delta =
            compute_frame_delta(&pre_rgb, &post_rgb, width, height, PixelFormat::Rgb8, cfg)?;
        Ok((!delta.unchanged, delta.changed_ratio, delta.dirty_rects))
    })
    .await
    .map_err(|err| CuError::Backend(format!("visual diff computation task failed: {err}")))?
}

fn dirty_rects_near_target(
    post: &CachedFrame,
    dirty_rects: &[DirtyRect],
    target_px: Option<(u32, u32)>,
) -> Option<bool> {
    let (tx, ty) = target_px?;
    if post.width == 0 || post.height == 0 || dirty_rects.is_empty() {
        return Some(false);
    }
    let display = post
        .display
        .unwrap_or_else(|| DisplayGeometry::from_dimensions(post.width, post.height));
    let radius = (24.0 * f64::from(display.effective_scale()))
        .round()
        .clamp(1.0, f64::from(u32::MAX)) as u32;
    let box_x0 = tx.saturating_sub(radius);
    let box_y0 = ty.saturating_sub(radius);
    let box_x1 = tx.saturating_add(radius).min(post.width.saturating_sub(1));
    let box_y1 = ty.saturating_add(radius).min(post.height.saturating_sub(1));

    let near = dirty_rects.iter().any(|r| {
        r.width > 0
            && r.height > 0
            && r.x <= box_x1
            && r.x.saturating_add(r.width) > box_x0
            && r.y <= box_y1
            && r.y.saturating_add(r.height) > box_y0
    });
    Some(near)
}

impl<B: ScreenCapture + Send + Sync + 'static> MediaCache<B> {
    /// Returns the current cached frame or refreshes once if empty or dirty.
    ///
    /// Concurrent callers share a single-flight lock so at most one backend
    /// capture executes for a dirty generation.
    pub async fn get_or_refresh(&self) -> CuResult<CachedFrame> {
        let target_gen = self.invalidation_gen.load(Ordering::Acquire);
        if let Some(frame) = self.fresh_frame(target_gen) {
            return Ok(frame);
        }
        self.refresh_inner(false).await
    }

    /// Unconditionally captures a new frame under the single-flight lock.
    ///
    /// Keeps `seq` stable when decoded pixels match the latest cached frame.
    pub async fn refresh_force(&self) -> CuResult<CachedFrame> {
        self.refresh_inner(true).await
    }

    /// Reuses `latest` as the pre-action baseline only when it satisfies the current
    /// invalidation generation and `captured_at.elapsed()` is within `pre_max_age`
    /// (150 ms raw / 500 ms PNG-only); otherwise captures via [`Self::refresh_force`].
    pub async fn capture_pre_frame_for_verify(&self) -> CuResult<CachedFrame> {
        let pre_max_age = if self.supports_raw_capture() {
            Duration::from_millis(150)
        } else {
            Duration::from_millis(500)
        };
        let cached = {
            let state = self.state.read().unwrap_or_else(|e| e.into_inner());
            state.history.back().cloned()
        };
        if let Some(latest) = cached
            && self.is_frame_fresh(&latest)
            && latest.captured_at.elapsed() <= pre_max_age
        {
            return Ok(latest);
        }
        self.refresh_force().await
    }

    /// Sleeps `settle_ms`, force-captures the post-action frame, and computes a [`VisualDiff`]
    /// against `pre`. On backends with [`Self::supports_raw_capture()`], polls every 70 ms up to
    /// `max_wait_ms` and exits immediately on the first non-empty `dirty_rects`.
    pub async fn capture_post_frame_for_verify(
        &self,
        pre: &CachedFrame,
        settle_ms: u64,
        max_wait_ms: u64,
        target_px: Option<(u32, u32)>,
    ) -> CuResult<(CachedFrame, VisualDiff)> {
        let start = Instant::now();
        let deadline = start + Duration::from_millis(max_wait_ms);
        if settle_ms > 0 {
            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
        }

        let mut post = self.refresh_force().await?;
        let (mut changed_anywhere, mut changed_ratio, mut dirty_rects) =
            compute_cached_delta(pre, &post).await?;

        if self.supports_raw_capture() {
            while dirty_rects.is_empty() {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(70));
                tokio::time::sleep(step).await;
                post = self.refresh_force().await?;
                let next = compute_cached_delta(pre, &post).await?;
                changed_anywhere = next.0;
                changed_ratio = next.1;
                dirty_rects = next.2;
            }
        }

        let settled_ms = start.elapsed().as_millis() as u64;
        let changed_near_target = dirty_rects_near_target(&post, &dirty_rects, target_px);
        let diff = VisualDiff {
            pre_seq: pre.seq,
            post_seq: post.seq,
            settled_ms,
            changed_anywhere,
            changed_ratio,
            dirty_rects,
            changed_near_target,
        };
        Ok((post, diff))
    }

    /// Marks the cache dirty and spawns a background prefetch on the active Tokio runtime.
    pub fn invalidate_and_prefetch(self: &Arc<Self>) {
        self.invalidation_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let this = Arc::clone(self);
            handle.spawn(async move {
                let _ = this.get_or_refresh().await;
            });
        }
    }

    async fn refresh_inner(&self, force: bool) -> CuResult<CachedFrame> {
        let _guard = self.refresh_lock.lock().await;
        // Snapshot generation before capturing: concurrent readers keep waiting until
        // captured_gen advances, and mid-capture invalidations bump invalidation_gen
        // past capture_gen so they are never lost.
        let capture_gen = self.invalidation_gen.load(Ordering::Acquire);
        if let Some(frame) = (!force).then(|| self.fresh_frame(capture_gen)).flatten() {
            return Ok(frame);
        }

        let (width, height, rgb, hash, luma, display, downscaled) = if let Some(raw) =
            self.backend.capture_raw().await?
        {
            self.supports_raw.store(true, Ordering::Relaxed);
            let prev = {
                let state = self.state.read().unwrap_or_else(|e| e.into_inner());
                state.history.back().cloned()
            };

            let outcome = tokio::task::spawn_blocking(move || -> CuResult<RawRefreshOutcome> {
                let luma = LumaGrid::from_raw(&raw.bytes, raw.width, raw.height, raw.format)?;
                if !force
                    && let Some(prev) = prev.filter(|p| {
                        p.width == raw.width
                            && p.height == raw.height
                            && p.display == raw.display
                            && p.luma
                                .diff_rect(&luma, DEFAULT_LUMA_THRESHOLD, raw.width, raw.height)
                                .is_none()
                    })
                {
                    return Ok(RawRefreshOutcome::Unchanged(prev));
                }

                let (rgb, hash) = if raw.format == PixelFormat::Rgb8 {
                    let h = hash_frame(&raw.bytes);
                    (raw.bytes, h)
                } else {
                    convert_and_hash_rgb8(&raw.bytes, raw.format)
                };
                let downscaled =
                    downscale_rgb_nearest(&rgb, raw.width, raw.height, DOWNSCALED_MAX_WIDTH);
                Ok(RawRefreshOutcome::Changed {
                    width: raw.width,
                    height: raw.height,
                    rgb,
                    hash,
                    luma,
                    display: raw.display,
                    downscaled,
                })
            })
            .await
            .map_err(|err| {
                CuError::Backend(format!("raw frame processing task failed: {err}"))
            })??;

            match outcome {
                RawRefreshOutcome::Unchanged(prev) => {
                    let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
                    state.captured_gen = state.captured_gen.max(capture_gen);
                    return Ok(prev);
                }
                RawRefreshOutcome::Changed {
                    width,
                    height,
                    rgb,
                    hash,
                    luma,
                    display,
                    downscaled,
                } => (width, height, rgb, hash, luma, display, downscaled),
            }
        } else {
            self.supports_raw.store(false, Ordering::Relaxed);
            let shot = self.backend.capture_screen().await?;

            let decoded = tokio::task::spawn_blocking(move || {
                let (width, height, rgb) = decode_png_to_rgb(&shot.bytes)?;
                let luma = LumaGrid::from_raw(&rgb, width, height, PixelFormat::Rgb8)
                    .map_err(|e| format!("luma grid failed: {e}"))?;
                let hash = hash_frame(&rgb);
                let downscaled = downscale_rgb_nearest(&rgb, width, height, DOWNSCALED_MAX_WIDTH);
                Ok::<_, String>((width, height, rgb, hash, luma, downscaled))
            })
            .await
            .map_err(|err| CuError::Backend(format!("PNG decode task failed: {err}")))?;

            let (width, height, rgb, hash, luma, downscaled) = decoded.map_err(CuError::Backend)?;
            let display = Some(DisplayGeometry::from_dimensions(width, height));
            (width, height, rgb, hash, luma, display, downscaled)
        };

        let captured_at = Instant::now();
        let timestamp_ms = now_timestamp_ms();
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.captured_gen = state.captured_gen.max(capture_gen);
        if let Some(prev) = state.history.back().filter(|p| {
            p.hash == hash
                && p.width == width
                && p.height == height
                && p.display == display
                && p.rgb.as_slice() == rgb.as_slice()
        }) {
            return Ok(prev.clone());
        }

        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        let rgb_len = rgb.len();
        let frame = CachedFrame {
            seq,
            hash,
            width,
            height,
            rgb: Arc::new(rgb),
            luma: Arc::new(luma),
            display,
            captured_at,
            timestamp_ms,
            captured_gen: state.captured_gen,
        };

        state.history_bytes = state.history_bytes.saturating_add(rgb_len);
        state.history.push_back(frame.clone());
        let _ = self.frame_tx.send(Some(Arc::new(frame.clone())));
        while state.history.len() > MIN_HISTORY_FRAMES && state.history_bytes > MAX_HISTORY_BYTES {
            if let Some(evicted) = state.history.pop_front() {
                state.history_bytes = state.history_bytes.saturating_sub(evicted.rgb.len());
            } else {
                break;
            }
        }

        if state.frame_meta.len() >= MAX_FRAME_META {
            state.frame_meta.pop_front();
        }
        state.frame_meta.push_back(FrameMeta {
            seq,
            captured_at,
            timestamp_ms,
            full_w: width,
            full_h: height,
            display,
            last_served_dims: None,
        });

        let (ds_w, ds_h, ds_rgb) = downscaled;
        if state.downscaled_history.len() >= MAX_DOWNSCALED_HISTORY {
            state.downscaled_history.pop_front();
        }
        state.downscaled_history.push_back(DownscaledFrame {
            seq,
            captured_at,
            timestamp_ms,
            width: ds_w,
            height: ds_h,
            rgb: Arc::new(ds_rgb),
        });

        Ok(frame)
    }
}

/// JSON response payload for `GET /media/delta`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaResponse {
    /// Current cached frame sequence number.
    pub seq: u64,
    /// `true` when zero tiles changed since `since`.
    pub unchanged: bool,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Fraction of tiles marked dirty (`0.0..=1.0`).
    pub changed_ratio: f32,
    /// Coalesced maximal rectangles covering all dirty tiles.
    pub dirty_rects: Vec<DirtyRect>,
    /// Number of dirty tiles.
    pub changed_tiles: u32,
    /// Total number of tiles in the frame grid.
    pub total_tiles: u32,
    /// Byte length of the encoded JPEG for `(q, max_w)`, or `0` when unchanged.
    pub jpeg_bytes_len: usize,
}

fn resized_dimensions(width: u32, height: u32, max_w: u32) -> (u32, u32) {
    if max_w > 0 && width > max_w {
        let new_h = ((f64::from(height) * f64::from(max_w)) / f64::from(width))
            .round()
            .max(1.0) as u32;
        (max_w, new_h)
    } else {
        (width, height)
    }
}

fn decode_png_to_rgb(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .map_err(|e| format!("decode PNG failed: {e}"))?;
    let rgb = img.into_rgb8();
    let (width, height) = rgb.dimensions();
    Ok((width, height, rgb.into_raw()))
}

/// Encodes a packed `Rgb8` buffer as JPEG, downscaling preserving aspect ratio
/// if wider than `max_w` (`max_w > 0`), with quality clamped to `1..=100`.
pub fn encode_jpeg_from_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    max_w: u32,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("frame width and height must be non-zero".to_string());
    }
    let expected_len = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| "frame dimensions overflow buffer size".to_string())?;
    if rgb.len() != expected_len {
        return Err(format!(
            "rgb buffer length mismatch: expected {expected_len}, got {}",
            rgb.len()
        ));
    }

    let q = quality.clamp(1, 100);
    let mut buf = Vec::new();
    if max_w > 0 && width > max_w {
        let view = ImageBuffer::<Rgb<u8>, &[u8]>::from_raw(width, height, rgb)
            .ok_or_else(|| "failed to construct RGB image view".to_string())?;
        let (new_w, new_h) = resized_dimensions(width, height, max_w);
        let resized = image::imageops::resize(&view, new_w, new_h, FilterType::Triangle);
        DynamicImage::ImageRgb8(resized)
            .write_with_encoder(JpegEncoder::new_with_quality(&mut buf, q))
            .map_err(|e| format!("encode JPEG failed: {e}"))?;
    } else {
        JpegEncoder::new_with_quality(&mut buf, q)
            .encode(rgb, width, height, ExtendedColorType::Rgb8)
            .map_err(|e| format!("encode JPEG failed: {e}"))?;
    }

    Ok(buf)
}

/// Decodes PNG bytes, downscales preserving aspect ratio if wider than `max_w`,
/// and encodes as JPEG with quality clamped to `1..=100`.
#[cfg(test)]
pub fn encode_jpeg_resized(png_bytes: &[u8], quality: u8, max_w: u32) -> Result<Vec<u8>, String> {
    let (width, height, rgb) = decode_png_to_rgb(png_bytes)?;
    encode_jpeg_from_rgb(&rgb, width, height, quality, max_w)
}

/// Builds the binary media router exposing JPEG snapshot, delta, crop, history, and WebSocket stream endpoints.
#[cfg(test)]
pub fn media_router<B: ScreenCapture + Send + Sync + 'static>(cache: Arc<MediaCache<B>>) -> Router {
    media_router_with_allowed_origins(cache, Arc::new(Vec::new()))
}

/// Builds the binary media router with an explicit WebSocket `Origin` allowlist for `/media/stream`.
pub fn media_router_with_allowed_origins<B: ScreenCapture + Send + Sync + 'static>(
    cache: Arc<MediaCache<B>>,
    allowed_origins: Arc<Vec<String>>,
) -> Router {
    Router::new()
        .route("/media/screen.jpg", get(screen_jpg_handler::<B>))
        .route("/media/delta", get(delta_handler::<B>))
        .route("/media/crop", get(crop_handler::<B>))
        .route("/media/history", get(history_handler::<B>))
        .route("/media/stream", get(stream_handler::<B>))
        .layer(axum::Extension(allowed_origins))
        .with_state(cache)
}

fn etag_header_value(seq: u64) -> HeaderValue {
    HeaderValue::from_str(&format!("\"{seq}\""))
        .unwrap_or_else(|_| HeaderValue::from_static("\"0\""))
}

fn header_value_or_zero(value: impl std::fmt::Display) -> HeaderValue {
    HeaderValue::from_str(&value.to_string()).unwrap_or_else(|_| HeaderValue::from_static("0"))
}

fn if_none_match_matches(headers: &HeaderMap, seq: u64) -> bool {
    if headers.get(header::IF_NONE_MATCH).is_none() {
        return false;
    }
    let seq_str = seq.to_string();
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|raw| if_none_match_value_matches(raw, &seq_str))
}

fn if_none_match_value_matches(raw: &str, seq_str: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed == "*" {
        return true;
    }

    let mut rest = trimmed;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_ascii_whitespace());
        if rest.is_empty() {
            break;
        }

        let candidate = rest.strip_prefix("W/").unwrap_or(rest);
        if let Some(after_open) = candidate.strip_prefix('"') {
            let Some((opaque, after_close)) = after_open.split_once('"') else {
                break;
            };
            let tail = after_close.trim_ascii_start();
            if tail.is_empty() || tail.starts_with(',') {
                if opaque == seq_str {
                    return true;
                }
                rest = tail;
            } else if let Some((_, after_comma)) = tail.split_once(',') {
                rest = after_comma;
            } else {
                break;
            }
        } else if let Some((_, after_comma)) = rest.split_once(',') {
            rest = after_comma;
        } else {
            break;
        }
    }
    false
}

async fn handle_monitor_screen_jpg<B: ScreenCapture + Send + Sync + 'static>(
    backend: &B,
    monitor_id: &str,
    q: u8,
    max_w: u32,
) -> Response {
    let (rgb, width, height, hash, display) = match backend.capture_monitor_raw(monitor_id).await {
        Ok(Some(raw)) => {
            let (rgb, hash) = convert_and_hash_rgb8(&raw.bytes, raw.format);
            (rgb, raw.width, raw.height, hash, raw.display)
        }
        Ok(None) | Err(_) => match backend.capture_monitor(monitor_id).await {
            Ok(shot) => {
                let decoded = match image::load_from_memory(&shot.bytes) {
                    Ok(img) => img.to_rgb8(),
                    Err(err) => {
                        return (StatusCode::BAD_GATEWAY, format!("decode error: {err}"))
                            .into_response();
                    }
                };
                let w = decoded.width();
                let h = decoded.height();
                let rgb = decoded.into_raw();
                let hash = hash_frame(&rgb);
                (
                    rgb,
                    w,
                    h,
                    hash,
                    Some(DisplayGeometry::from_dimensions(w, h)),
                )
            }
            Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
        },
    };

    let (img_w, img_h) = resized_dimensions(width, height, max_w);
    let jpeg = match encode_jpeg_from_rgb(&rgb, width, height, q, max_w) {
        Ok(jpeg) => jpeg,
        Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
    };

    let sanitized_id: String = monitor_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let etag_str = format!("W/\"mon-{sanitized_id}-{hash:016x}\"");
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
    resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    if let Ok(etag) = HeaderValue::from_str(&etag_str) {
        resp_headers.insert(header::ETAG, etag);
    }
    resp_headers.insert(
        HeaderName::from_static("x-image-width"),
        header_value_or_zero(img_w),
    );
    resp_headers.insert(
        HeaderName::from_static("x-image-height"),
        header_value_or_zero(img_h),
    );
    if let Some(d) = display {
        let (phys_w, phys_h) = d.effective_physical_size();
        resp_headers.insert(
            HeaderName::from_static("x-display-origin-x"),
            header_value_or_zero(d.origin_x),
        );
        resp_headers.insert(
            HeaderName::from_static("x-display-origin-y"),
            header_value_or_zero(d.origin_y),
        );
        resp_headers.insert(
            HeaderName::from_static("x-physical-width"),
            header_value_or_zero(if phys_w > 0 { phys_w } else { width }),
        );
        resp_headers.insert(
            HeaderName::from_static("x-physical-height"),
            header_value_or_zero(if phys_h > 0 { phys_h } else { height }),
        );
        resp_headers.insert(
            HeaderName::from_static("x-display-width-pt"),
            header_value_or_zero(d.width_pt),
        );
        resp_headers.insert(
            HeaderName::from_static("x-display-height-pt"),
            header_value_or_zero(d.height_pt),
        );
        resp_headers.insert(
            HeaderName::from_static("x-display-scale"),
            header_value_or_zero(d.effective_scale()),
        );
    }

    (StatusCode::OK, resp_headers, jpeg).into_response()
}

async fn screen_jpg_handler<B: ScreenCapture + Send + Sync + 'static>(
    State(cache): State<Arc<MediaCache<B>>>,
    headers: HeaderMap,
    Query(query): Query<ScreenQuery>,
) -> Response {
    let q = query.q.unwrap_or(DEFAULT_JPEG_QUALITY).clamp(1, 100);
    let max_w = query
        .max_w
        .unwrap_or(DEFAULT_MAX_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH);

    if let Some(monitor_id) = &query.monitor
        && !monitor_id.is_empty()
    {
        return handle_monitor_screen_jpg(cache.backend().as_ref(), monitor_id, q, max_w).await;
    }

    let frame = match cache.get_or_refresh().await {
        Ok(frame) => frame,
        Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    };

    let seq = frame.seq;
    let display = frame.display;
    let (img_w, img_h) = resized_dimensions(frame.width, frame.height, max_w);
    cache.record_served_dims(seq, img_w, img_h);
    let etag = etag_header_value(seq);
    if if_none_match_matches(&headers, seq) {
        let mut resp_headers = HeaderMap::new();
        resp_headers.insert(header::ETAG, etag);
        resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        resp_headers.insert(
            HeaderName::from_static("x-frame-seq"),
            header_value_or_zero(seq),
        );
        return (StatusCode::NOT_MODIFIED, resp_headers).into_response();
    }

    match cache.get_encoded_jpeg(&frame, q, max_w).await {
        Ok(jpeg) => {
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            resp_headers.insert(header::ETAG, etag);
            resp_headers.insert(
                HeaderName::from_static("x-frame-seq"),
                header_value_or_zero(seq),
            );
            resp_headers.insert(
                HeaderName::from_static("x-image-width"),
                header_value_or_zero(img_w),
            );
            resp_headers.insert(
                HeaderName::from_static("x-image-height"),
                header_value_or_zero(img_h),
            );
            if let Some(d) = display {
                let (phys_w, phys_h) = d.effective_physical_size();
                resp_headers.insert(
                    HeaderName::from_static("x-display-origin-x"),
                    header_value_or_zero(d.origin_x),
                );
                resp_headers.insert(
                    HeaderName::from_static("x-display-origin-y"),
                    header_value_or_zero(d.origin_y),
                );
                resp_headers.insert(
                    HeaderName::from_static("x-physical-width"),
                    header_value_or_zero(if phys_w > 0 { phys_w } else { frame.width }),
                );
                resp_headers.insert(
                    HeaderName::from_static("x-physical-height"),
                    header_value_or_zero(if phys_h > 0 { phys_h } else { frame.height }),
                );
                resp_headers.insert(
                    HeaderName::from_static("x-display-width-pt"),
                    header_value_or_zero(d.width_pt),
                );
                resp_headers.insert(
                    HeaderName::from_static("x-display-height-pt"),
                    header_value_or_zero(d.height_pt),
                );
                resp_headers.insert(
                    HeaderName::from_static("x-display-scale"),
                    header_value_or_zero(d.effective_scale()),
                );
            }
            (StatusCode::OK, resp_headers, jpeg).into_response()
        }
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
    }
}

async fn delta_handler<B: ScreenCapture + Send + Sync + 'static>(
    State(cache): State<Arc<MediaCache<B>>>,
    Query(query): Query<DeltaQuery>,
) -> Response {
    let q = query.q.unwrap_or(DEFAULT_JPEG_QUALITY).clamp(1, 100);
    let max_w = query
        .max_w
        .unwrap_or(DEFAULT_MAX_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH);

    let curr = match cache.get_or_refresh().await {
        Ok(frame) => frame,
        Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    };

    let cfg = FrameDeltaConfig::default();
    let total_tiles = curr
        .width
        .div_ceil(cfg.tile_size)
        .saturating_mul(curr.height.div_ceil(cfg.tile_size));

    if query.since == Some(curr.seq) {
        return Json(DeltaResponse {
            seq: curr.seq,
            unchanged: true,
            width: curr.width,
            height: curr.height,
            changed_ratio: 0.0,
            dirty_rects: Vec::new(),
            changed_tiles: 0,
            total_tiles,
            jpeg_bytes_len: 0,
        })
        .into_response();
    }

    let prev_matching = query
        .since
        .and_then(|seq| cache.frame_by_seq(seq))
        .filter(|prev| prev.width == curr.width && prev.height == curr.height);

    let mut resp = if let Some(prev) = prev_matching {
        let curr_for_delta = curr.clone();
        let computed = tokio::task::spawn_blocking(move || -> Result<DeltaResponse, String> {
            let delta = compute_frame_delta(
                &prev.rgb,
                &curr_for_delta.rgb,
                curr_for_delta.width,
                curr_for_delta.height,
                PixelFormat::Rgb8,
                cfg,
            )
            .map_err(|e| format!("compute frame delta failed: {e}"))?;
            Ok(DeltaResponse {
                seq: curr_for_delta.seq,
                unchanged: delta.unchanged,
                width: delta.width,
                height: delta.height,
                changed_ratio: delta.changed_ratio,
                dirty_rects: delta.dirty_rects,
                changed_tiles: delta.changed_tiles,
                total_tiles: delta.total_tiles,
                jpeg_bytes_len: 0,
            })
        })
        .await;

        match computed {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
            Err(err) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("delta computation task failed: {err}"),
                )
                    .into_response();
            }
        }
    } else {
        DeltaResponse {
            seq: curr.seq,
            unchanged: false,
            width: curr.width,
            height: curr.height,
            changed_ratio: 1.0,
            dirty_rects: vec![DirtyRect {
                x: 0,
                y: 0,
                width: curr.width,
                height: curr.height,
            }],
            changed_tiles: total_tiles,
            total_tiles,
            jpeg_bytes_len: 0,
        }
    };

    if !resp.unchanged {
        match cache.get_encoded_jpeg(&curr, q, max_w).await {
            Ok(jpeg) => resp.jpeg_bytes_len = jpeg.len(),
            Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
        }
    }

    Json(resp).into_response()
}

const MAX_MEDIA_STREAM_INBOUND_BYTES: usize = 64 * 1024;

async fn stream_handler<B: ScreenCapture + Send + Sync + 'static>(
    headers: HeaderMap,
    axum::Extension(allowed_origins): axum::Extension<Arc<Vec<String>>>,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
    State(cache): State<Arc<MediaCache<B>>>,
    Query(query): Query<StreamQuery>,
) -> Response {
    if let Err(status) = crate::ws::validate_origin(&headers, &allowed_origins) {
        return (status, "cross-origin WebSocket upgrade rejected").into_response();
    }
    let Ok(ws) = ws else {
        return (
            StatusCode::UPGRADE_REQUIRED,
            "expected WebSocket upgrade headers",
        )
            .into_response();
    };
    let ws = ws
        .max_message_size(MAX_MEDIA_STREAM_INBOUND_BYTES)
        .max_frame_size(MAX_MEDIA_STREAM_INBOUND_BYTES);
    let q = query.q.unwrap_or(DEFAULT_JPEG_QUALITY).clamp(1, 100);
    let max_w = query
        .max_w
        .unwrap_or(DEFAULT_MAX_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH);
    let fps = u64::from(
        query
            .fps
            .unwrap_or(DEFAULT_STREAM_FPS)
            .clamp(1, MAX_STREAM_FPS),
    );
    let dedup = query.dedup.unwrap_or(1) != 0;
    let codec = query
        .codec
        .as_deref()
        .unwrap_or("jpeg")
        .trim()
        .to_ascii_lowercase();

    match codec.as_str() {
        "jpeg" => ws.on_upgrade(move |socket| handle_stream(socket, cache, q, max_w, fps, dedup)),
        "h264" => {
            #[cfg(feature = "video-h264")]
            {
                ws.on_upgrade(move |socket| handle_stream_h264(socket, cache, fps, dedup))
            }
            #[cfg(not(feature = "video-h264"))]
            {
                (
                    StatusCode::BAD_REQUEST,
                    "codec 'h264' requested, but axp-cu-server was built without the 'video-h264' feature",
                )
                    .into_response()
            }
        }
        other => (
            StatusCode::BAD_REQUEST,
            format!("unsupported stream codec '{other}'; expected 'jpeg' or 'h264'"),
        )
            .into_response(),
    }
}

fn parse_coord_space(raw: Option<&str>) -> Result<CoordSpace, String> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        None | Some("logical") => Ok(CoordSpace::Logical),
        Some("physical") => Ok(CoordSpace::Physical),
        Some("norm1000") => Ok(CoordSpace::Norm1000),
        Some("image") => Ok(CoordSpace::Image),
        Some(other) => Err(format!(
            "unsupported coord_space `{other}`; expected logical, physical, norm1000, or image"
        )),
    }
}

fn coord_space_label(space: CoordSpace) -> &'static str {
    match space {
        CoordSpace::Logical => "logical",
        CoordSpace::Physical => "physical",
        CoordSpace::Norm1000 => "norm1000",
        CoordSpace::Image => "image",
        CoordSpace::WindowNorm => "window_norm",
    }
}

async fn crop_handler<B: ScreenCapture + Send + Sync + 'static>(
    State(cache): State<Arc<MediaCache<B>>>,
    Query(query): Query<CropQuery>,
) -> Response {
    let coord_space = match parse_coord_space(query.coord_space.as_deref()) {
        Ok(space) => space,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };
    let mut format = match CropFormat::parse(query.format.as_deref().unwrap_or("png")) {
        Ok(fmt) => fmt,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };
    if let CropFormat::Jpeg { ref mut quality } = format
        && let Some(q) = query.q
    {
        *quality = q.clamp(1, 100);
    }
    let allow_recapture = query.allow_recapture.unwrap_or(0) != 0;
    let grid = query.grid.unwrap_or(0) != 0;

    let frame = if let Some(req_seq) = query.seq {
        if let Some(found) = cache.frame_by_seq(req_seq) {
            found
        } else if allow_recapture {
            match cache.get_or_refresh().await {
                Ok(f) => f,
                Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
            }
        } else {
            return (
                StatusCode::CONFLICT,
                format!("requested frame seq {req_seq} evicted from cache; pass allow_recapture=1 to recapture"),
            )
                .into_response();
        }
    } else {
        match cache.get_or_refresh().await {
            Ok(f) => f,
            Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
        }
    };

    let img_dims = match (query.image_width, query.image_height) {
        (Some(w), Some(h)) => Some((w, h)),
        _ => cache
            .frame_meta_by_seq(frame.seq)
            .and_then(|m| m.last_served_dims),
    };

    let req = CropRequest {
        x: query.x,
        y: query.y,
        w: query.w,
        h: query.h,
        coord_space,
        img_dims,
        grid,
        format,
    };

    let frame_seq = frame.seq;
    let res = tokio::task::spawn_blocking(move || crop_frame(&frame, req)).await;
    let crop = match res {
        Ok(Ok(c)) => c,
        Ok(Err(CropError::InvalidParams(msg))) => {
            return (StatusCode::BAD_REQUEST, msg).into_response();
        }
        Ok(Err(CropError::EncodeFailed(msg))) => {
            return (StatusCode::INTERNAL_SERVER_ERROR, msg).into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("crop task failed: {err}"),
            )
                .into_response();
        }
    };

    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(crop.mime_type),
    );
    resp_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp_headers.insert(
        HeaderName::from_static("x-frame-seq"),
        header_value_or_zero(frame_seq),
    );
    resp_headers.insert(
        HeaderName::from_static("x-crop-logical"),
        HeaderValue::from_str(&format!(
            "{},{},{},{}",
            crop.logical_rect.x,
            crop.logical_rect.y,
            crop.logical_rect.width,
            crop.logical_rect.height
        ))
        .unwrap_or_else(|_| HeaderValue::from_static("0,0,0,0")),
    );
    resp_headers.insert(
        HeaderName::from_static("x-crop-physical"),
        HeaderValue::from_str(&format!(
            "{},{},{},{}",
            crop.physical_rect.x,
            crop.physical_rect.y,
            crop.physical_rect.width,
            crop.physical_rect.height
        ))
        .unwrap_or_else(|_| HeaderValue::from_static("0,0,0,0")),
    );
    resp_headers.insert(
        HeaderName::from_static("x-crop-coord-space"),
        HeaderValue::from_static(coord_space_label(crop.coord_space)),
    );
    resp_headers.insert(
        HeaderName::from_static("x-crop-gutter"),
        header_value_or_zero(crop.gutter_px),
    );

    (StatusCode::OK, resp_headers, crop.bytes).into_response()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryFrameItem {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub delta_ms: u64,
    pub width: u32,
    pub height: u32,
    pub jpeg_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryResponse {
    pub frames: Vec<HistoryFrameItem>,
}

async fn history_handler<B: ScreenCapture + Send + Sync + 'static>(
    State(cache): State<Arc<MediaCache<B>>>,
    Query(query): Query<HistoryQuery>,
) -> Response {
    let mut n = query.n.unwrap_or(4).clamp(1, MAX_DOWNSCALED_HISTORY);
    let stride_ms = query.stride_ms.unwrap_or(100).min(2000);
    let q = query.q.unwrap_or(DEFAULT_JPEG_QUALITY).clamp(1, 100);
    let max_w = query
        .max_w
        .unwrap_or(DOWNSCALED_MAX_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH);

    if stride_ms == 0 {
        if cache.recent_downscaled(1).is_empty()
            && let Err(err) = cache.get_or_refresh().await
        {
            return (StatusCode::BAD_GATEWAY, err.to_string()).into_response();
        }
        let snapshots = cache.recent_downscaled(n);
        let first_at = snapshots.first().map(|f| f.captured_at);
        let encoded =
            tokio::task::spawn_blocking(move || -> Result<Vec<HistoryFrameItem>, String> {
                let mut items = Vec::with_capacity(snapshots.len());
                for snap in snapshots {
                    let delta_ms = first_at
                        .map(|t0| snap.captured_at.saturating_duration_since(t0).as_millis() as u64)
                        .unwrap_or(0);
                    let (w, h) = resized_dimensions(snap.width, snap.height, max_w);
                    let jpeg = encode_jpeg_from_rgb(&snap.rgb, snap.width, snap.height, q, max_w)?;
                    items.push(HistoryFrameItem {
                        seq: snap.seq,
                        timestamp_ms: snap.timestamp_ms,
                        delta_ms,
                        width: w,
                        height: h,
                        jpeg_base64: base64::engine::general_purpose::STANDARD.encode(&jpeg),
                    });
                }
                Ok(items)
            })
            .await;

        return match encoded {
            Ok(Ok(frames)) => Json(HistoryResponse { frames }).into_response(),
            Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
            Err(err) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("history encoding task failed: {err}"),
            )
                .into_response(),
        };
    }

    // Burst capture mode: release refresh_lock across sleeps; cap n on PNG-only backends.
    let first = match cache.refresh_force().await {
        Ok(f) => f,
        Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    };
    if !cache.supports_raw_capture() {
        n = n.min(MAX_PNG_BURST_FRAMES);
    }

    let mut captured = Vec::with_capacity(n);
    let t0 = Instant::now();
    let t0_unix_ms = first.timestamp_ms;
    captured.push((first, t0));
    for _ in 1..n {
        tokio::time::sleep(Duration::from_millis(stride_ms)).await;
        match cache.refresh_force().await {
            Ok(f) => captured.push((f, Instant::now())),
            Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
        }
    }

    let mut items = Vec::with_capacity(captured.len());
    for (frame, sampled_at) in captured {
        let delta_ms = sampled_at.saturating_duration_since(t0).as_millis() as u64;
        let (w, h) = resized_dimensions(frame.width, frame.height, max_w);
        match cache.get_encoded_jpeg(&frame, q, max_w).await {
            Ok(jpeg) => {
                items.push(HistoryFrameItem {
                    seq: frame.seq,
                    timestamp_ms: t0_unix_ms.saturating_add(delta_ms),
                    delta_ms,
                    width: w,
                    height: h,
                    jpeg_base64: base64::engine::general_purpose::STANDARD.encode(jpeg.as_ref()),
                });
            }
            Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
        }
    }

    Json(HistoryResponse { frames: items }).into_response()
}

async fn handle_stream<B: ScreenCapture + Send + Sync + 'static>(
    mut socket: WebSocket,
    cache: Arc<MediaCache<B>>,
    q: u8,
    max_w: u32,
    fps: u64,
    dedup: bool,
) {
    let period = Duration::from_millis((1000 / fps).max(1));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut last_seq: Option<u64> = None;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let Ok(frame) = cache.refresh_force().await else {
                    continue;
                };
                if dedup && last_seq == Some(frame.seq) {
                    continue;
                }
                let seq = frame.seq;
                let Ok(jpeg) = cache.get_encoded_jpeg(&frame, q, max_w).await else {
                    continue;
                };
                if socket.send(Message::Binary(jpeg)).await.is_err() {
                    break;
                }
                last_seq = Some(seq);
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

#[cfg(feature = "video-h264")]
async fn handle_stream_h264<B: ScreenCapture + Send + Sync + 'static>(
    mut socket: WebSocket,
    cache: Arc<MediaCache<B>>,
    fps: u64,
    dedup: bool,
) {
    let period = Duration::from_millis((1000 / fps).max(1));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let encoder = Arc::new(Mutex::new(crate::video::H264StreamEncoder::new()));
    let mut last_seq: Option<u64> = None;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let Ok(frame) = cache.refresh_force().await else {
                    continue;
                };
                if dedup && last_seq == Some(frame.seq) {
                    continue;
                }
                let seq = frame.seq;
                let enc = Arc::clone(&encoder);
                let Ok(Ok(pkt)) = tokio::task::spawn_blocking(move || {
                    let mut guard = enc.lock().unwrap_or_else(|e| e.into_inner());
                    guard.encode_frame(&frame)
                })
                .await
                else {
                    continue;
                };
                if !pkt.is_empty() && socket.send(Message::Binary(pkt.into())).await.is_err() {
                    break;
                }
                last_seq = Some(seq);
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axp_cu_core::{BoxFuture, CuResult, DirtyRect, Screenshot};
    use axum::body::to_bytes;
    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb};

    use super::{
        CoordSpace, CropQuery, DeltaQuery, DeltaResponse, DisplayGeometry, HistoryQuery,
        HistoryResponse, MediaCache, ScreenCapture, ScreenQuery, StaleMode, crop_handler,
        delta_handler, encode_jpeg_resized, history_handler, if_none_match_matches, media_router,
        media_router_with_allowed_origins, screen_jpg_handler,
    };

    struct MockScreen {
        png: Mutex<Vec<u8>>,
        captures: AtomicUsize,
        delay: Duration,
    }

    impl MockScreen {
        fn new(png: Vec<u8>) -> Self {
            Self {
                png: Mutex::new(png),
                captures: AtomicUsize::new(0),
                delay: Duration::ZERO,
            }
        }

        fn with_delay(png: Vec<u8>, delay: Duration) -> Self {
            Self {
                png: Mutex::new(png),
                captures: AtomicUsize::new(0),
                delay,
            }
        }

        fn set_png(&self, png: Vec<u8>) {
            *self.png.lock().expect("mock png lock") = png;
        }

        fn capture_count(&self) -> usize {
            self.captures.load(Ordering::SeqCst)
        }
    }

    impl ScreenCapture for MockScreen {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async move {
                self.captures.fetch_add(1, Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                let bytes = self.png.lock().expect("mock png lock").clone();
                Ok(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes,
                    width: None,
                    height: None,
                })
            })
        }
    }

    fn make_png(
        width: u32,
        height: u32,
        fill: [u8; 3],
        patch: Option<(u32, u32, [u8; 3])>,
    ) -> Vec<u8> {
        let mut img: ImageBuffer<Rgb<u8>, Vec<u8>> =
            ImageBuffer::from_fn(width, height, |_, _| Rgb(fill));
        if let Some((px, py, color)) = patch {
            img.put_pixel(px, py, Rgb(color));
        }
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode synthetic PNG");
        png_bytes
    }

    #[test]
    fn encode_jpeg_resized_downscales_and_produces_valid_jpeg() {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(320, 180, |x, y| {
            Rgb([(x % 255) as u8, (y % 255) as u8, 128])
        });
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode synthetic PNG");

        let jpeg = encode_jpeg_resized(&png_bytes, 75, 160).expect("encode resized JPEG");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));

        let decoded = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)
            .expect("decode produced JPEG");
        assert_eq!(decoded.width(), 160);
        assert_eq!(decoded.height(), 90);

        let unscaled = encode_jpeg_resized(&png_bytes, 255, 640).expect("encode unscaled JPEG");
        let decoded_unscaled = image::load_from_memory_with_format(&unscaled, ImageFormat::Jpeg)
            .expect("decode unscaled JPEG");
        assert_eq!(decoded_unscaled.width(), 320);
        assert_eq!(decoded_unscaled.height(), 180);
    }

    #[tokio::test]
    async fn screen_jpg_etag_304_and_seq_stability_on_invalidate() {
        let png1 = make_png(128, 96, [10, 20, 30], None);
        let backend = Arc::new(MockScreen::new(png1));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let _router = media_router(Arc::clone(&cache));

        // Initial 200 OK with ETag "1".
        let resp = screen_jpg_handler(
            State(Arc::clone(&cache)),
            HeaderMap::new(),
            Query(ScreenQuery {
                q: Some(75),
                max_w: Some(1280),
                monitor: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::ETAG).unwrap(), "\"1\"");
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        assert!(body.starts_with(&[0xFF, 0xD8]));

        // If-None-Match: "1" -> 304 Not Modified with empty body.
        let mut headers = HeaderMap::new();
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"1\""));
        let resp304 = screen_jpg_handler(
            State(Arc::clone(&cache)),
            headers.clone(),
            Query(ScreenQuery {
                q: None,
                max_w: None,
                monitor: None,
            }),
        )
        .await;
        assert_eq!(resp304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(resp304.headers().get(header::ETAG).unwrap(), "\"1\"");
        let empty = to_bytes(resp304.into_body(), 1024).await.unwrap();
        assert!(empty.is_empty());

        // Unchanged screen after invalidate_and_prefetch keeps seq stable at 1.
        cache.invalidate_and_prefetch();
        for _ in 0..50 {
            if backend.capture_count() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let frame_after_same = cache.get_or_refresh().await.expect("refresh unchanged");
        assert_eq!(frame_after_same.seq, 1);

        let still_304 = screen_jpg_handler(
            State(Arc::clone(&cache)),
            headers.clone(),
            Query(ScreenQuery {
                q: None,
                max_w: None,
                monitor: None,
            }),
        )
        .await;
        assert_eq!(still_304.status(), StatusCode::NOT_MODIFIED);

        // Changed screen bumps seq to 2.
        backend.set_png(make_png(128, 96, [10, 20, 30], Some((5, 5, [200, 10, 10]))));
        let count_before = backend.capture_count();
        cache.invalidate_and_prefetch();
        for _ in 0..50 {
            if backend.capture_count() > count_before && cache.current().is_some_and(|f| f.seq == 2)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let frame_after_change = cache.get_or_refresh().await.expect("refresh changed");
        assert_eq!(frame_after_change.seq, 2);

        let resp2 = screen_jpg_handler(
            State(Arc::clone(&cache)),
            headers,
            Query(ScreenQuery {
                q: None,
                max_w: None,
                monitor: None,
            }),
        )
        .await;
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(resp2.headers().get(header::ETAG).unwrap(), "\"2\"");
    }

    #[tokio::test]
    async fn delta_handler_unchanged_localized_evicted_and_resized() {
        let png1 = make_png(96, 64, [20, 20, 20], None);
        let backend = Arc::new(MockScreen::new(png1));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("initial capture");
        assert_eq!(f1.seq, 1);

        // Unchanged fast-path when since == curr.seq.
        let r_same = delta_handler(
            State(Arc::clone(&cache)),
            Query(DeltaQuery {
                since: Some(1),
                q: None,
                max_w: None,
            }),
        )
        .await;
        assert_eq!(r_same.status(), StatusCode::OK);
        let body_same = to_bytes(r_same.into_body(), 64 * 1024).await.unwrap();
        let d_same: DeltaResponse = serde_json::from_slice(&body_same).unwrap();
        assert!(d_same.unchanged);
        assert_eq!(d_same.seq, 1);
        assert_eq!(d_same.changed_tiles, 0);
        assert_eq!(d_same.total_tiles, 6);
        assert!(d_same.dirty_rects.is_empty());
        assert_eq!(d_same.jpeg_bytes_len, 0);

        // Localized pixel change -> tile (1, 1) -> (32, 32, 32, 32).
        backend.set_png(make_png(96, 64, [20, 20, 20], Some((40, 40, [250, 0, 0]))));
        let f2 = cache.refresh_force().await.expect("capture f2");
        assert_eq!(f2.seq, 2);

        let r_local = delta_handler(
            State(Arc::clone(&cache)),
            Query(DeltaQuery {
                since: Some(1),
                q: Some(75),
                max_w: Some(1280),
            }),
        )
        .await;
        let body_local = to_bytes(r_local.into_body(), 64 * 1024).await.unwrap();
        let d_local: DeltaResponse = serde_json::from_slice(&body_local).unwrap();
        assert!(!d_local.unchanged);
        assert_eq!(d_local.seq, 2);
        assert_eq!(d_local.changed_tiles, 1);
        assert_eq!(d_local.total_tiles, 6);
        assert_eq!(
            d_local.dirty_rects,
            vec![DirtyRect {
                x: 32,
                y: 32,
                width: 32,
                height: 32,
            }]
        );
        assert!(d_local.jpeg_bytes_len > 0);

        // Resized frame -> full-frame fallback when comparing against seq 2.
        backend.set_png(make_png(128, 96, [20, 20, 20], None));
        let f3 = cache.refresh_force().await.expect("capture f3");
        assert_eq!(f3.seq, 3);

        let r_resized = delta_handler(
            State(Arc::clone(&cache)),
            Query(DeltaQuery {
                since: Some(2),
                q: None,
                max_w: None,
            }),
        )
        .await;
        let body_resized = to_bytes(r_resized.into_body(), 64 * 1024).await.unwrap();
        let d_resized: DeltaResponse = serde_json::from_slice(&body_resized).unwrap();
        assert!(!d_resized.unchanged);
        assert_eq!(d_resized.seq, 3);
        assert_eq!(d_resized.width, 128);
        assert_eq!(d_resized.height, 96);
        assert_eq!(d_resized.changed_ratio, 1.0);
        assert_eq!(d_resized.changed_tiles, d_resized.total_tiles);
        assert_eq!(
            d_resized.dirty_rects,
            vec![DirtyRect {
                x: 0,
                y: 0,
                width: 128,
                height: 96,
            }]
        );
        assert!(d_resized.jpeg_bytes_len > 0);

        // Unknown/evicted seq -> full-frame fallback.
        assert!(cache.frame_by_seq(999).is_none());

        let r_evicted = delta_handler(
            State(Arc::clone(&cache)),
            Query(DeltaQuery {
                since: Some(999),
                q: None,
                max_w: None,
            }),
        )
        .await;
        let body_evicted = to_bytes(r_evicted.into_body(), 64 * 1024).await.unwrap();
        let d_evicted: DeltaResponse = serde_json::from_slice(&body_evicted).unwrap();
        assert!(!d_evicted.unchanged);
        assert_eq!(d_evicted.changed_ratio, 1.0);
        assert_eq!(d_evicted.changed_tiles, d_evicted.total_tiles);
    }

    #[tokio::test]
    async fn single_flight_concurrent_get_or_refresh_captures_once() {
        let png = make_png(64, 64, [42, 42, 42], None);
        let backend = Arc::new(MockScreen::with_delay(png, Duration::from_millis(25)));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let mut handles = Vec::with_capacity(8);
        for _ in 0..8 {
            let c = Arc::clone(&cache);
            handles.push(tokio::spawn(async move { c.get_or_refresh().await }));
        }

        let mut seqs = Vec::with_capacity(8);
        for handle in handles {
            let frame = handle
                .await
                .expect("task join")
                .expect("get_or_refresh succeeds");
            seqs.push(frame.seq);
        }

        assert_eq!(backend.capture_count(), 1);
        assert!(seqs.into_iter().all(|seq| seq == 1));
    }

    #[test]
    fn if_none_match_handles_wildcard_lists_weak_and_multiple_headers() {
        let check = |values: &[&str], seq: u64| {
            let mut headers = HeaderMap::new();
            for &val in values {
                headers.append(
                    header::IF_NONE_MATCH,
                    HeaderValue::from_str(val).expect("valid header value"),
                );
            }
            if_none_match_matches(&headers, seq)
        };

        assert!(check(&["*"], 1));
        assert!(check(&[" * "], 42));
        assert!(check(&["W/\"1\""], 1));
        assert!(check(&["\"0\", \"1\", \"2\""], 1));
        assert!(check(&["\"0\", W/\"1\", \"2\""], 1));
        assert!(check(&["\"a,b\", \"1\""], 1));
        assert!(check(&["\"0\"", "\"1\""], 1));

        assert!(!check(&[], 1));
        assert!(!check(&["\"2\""], 1));
        assert!(!check(&["W/*"], 1));
        assert!(!check(&["W/ \"1\""], 1));
        assert!(!check(&["w/\"1\""], 1));
        assert!(!check(&["1"], 1));
        assert!(!check(&["\"a,*,b\""], 1));
        assert!(!check(&["\"a,1,b\""], 1));
        assert!(!check(&["\"01\""], 1));
        assert!(!check(&["\"1\"trailing"], 1));
        assert!(!check(&["\"1"], 1));
    }

    #[tokio::test]
    async fn invalidate_during_inflight_capture_preserves_invalidation_and_blocks_stale_reads() {
        struct GatedScreen {
            png: Mutex<Vec<u8>>,
            captures: AtomicUsize,
            gate_on_capture: usize,
            started: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        impl ScreenCapture for GatedScreen {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async move {
                    let n = self.captures.fetch_add(1, Ordering::SeqCst) + 1;
                    let bytes = self.png.lock().expect("mock png lock").clone();
                    if n == self.gate_on_capture {
                        self.started.notify_one();
                        self.release.notified().await;
                    }
                    Ok(Screenshot {
                        mime_type: "image/png".to_string(),
                        bytes,
                        width: None,
                        height: None,
                    })
                })
            }
        }

        let png1 = make_png(64, 64, [10, 10, 10], None);
        let png2 = make_png(64, 64, [20, 20, 20], None);
        let png3 = make_png(64, 64, [30, 30, 30], None);

        let backend = Arc::new(GatedScreen {
            png: Mutex::new(png1),
            captures: AtomicUsize::new(0),
            gate_on_capture: 2,
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("initial capture");
        assert_eq!(f1.seq, 1);

        // Trigger capture #2 which pauses mid-flight after snapshotting png2.
        *backend.png.lock().expect("mock png lock") = png2;
        cache.invalidate_and_prefetch();
        backend.started.notified().await;

        // A concurrent reader must wait for the in-flight refresh rather than returning stale seq 1.
        let reader = tokio::spawn({
            let c = Arc::clone(&cache);
            async move { c.get_or_refresh().await }
        });
        tokio::task::yield_now().await;
        assert!(
            !reader.is_finished(),
            "reader must not return stale frame while refresh is in-flight"
        );

        // Mutate screen and invalidate again *during* in-flight capture #2.
        *backend.png.lock().expect("mock png lock") = png3;
        cache.invalidate_and_prefetch();

        // Release capture #2; the mid-flight invalidation must trigger capture #3.
        backend.release.notify_one();

        let reader_frame = reader
            .await
            .expect("reader task join")
            .expect("reader get_or_refresh");
        assert_eq!(reader_frame.seq, 3);

        let latest = cache.get_or_refresh().await.expect("latest frame");
        assert_eq!(latest.seq, 3);
        assert_eq!(backend.captures.load(Ordering::SeqCst), 3);
    }

    struct RawMockScreen {
        frame: Mutex<axp_cu_core::RawFrame>,
        raw_captures: AtomicUsize,
        png_captures: AtomicUsize,
    }

    impl ScreenCapture for RawMockScreen {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            self.png_captures.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                unreachable!("capture_screen must not be called when capture_raw returns Some")
            })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::RawFrame>>> {
            self.raw_captures.fetch_add(1, Ordering::SeqCst);
            let frame = self.frame.lock().expect("raw frame lock").clone();
            Box::pin(async move { Ok(Some(frame)) })
        }
    }

    fn make_raw_bgra(
        width: u32,
        height: u32,
        bgra: [u8; 4],
        display: Option<axp_cu_core::DisplayGeometry>,
    ) -> axp_cu_core::RawFrame {
        let mut bytes = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..(width as usize * height as usize) {
            bytes.extend_from_slice(&bgra);
        }
        axp_cu_core::RawFrame {
            width,
            height,
            format: axp_cu_core::PixelFormat::Bgra8,
            bytes,
            display,
        }
    }

    #[tokio::test]
    async fn capture_raw_fast_rejects_and_attaches_display_headers() {
        let display = axp_cu_core::DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 1440,
            height_pt: 900,
            scale_factor: 2.0,
            ..axp_cu_core::DisplayGeometry::default()
        };
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(128, 80, [40, 40, 40, 255], Some(display))),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("first raw capture");
        assert_eq!(f1.seq, 1);
        assert_eq!(backend.raw_captures.load(Ordering::SeqCst), 1);
        assert_eq!(backend.png_captures.load(Ordering::SeqCst), 0);

        // Sub-threshold luma change (40 -> 42) must fast-reject on normal refresh and keep seq stable.
        *backend.frame.lock().expect("lock") =
            make_raw_bgra(128, 80, [42, 42, 42, 255], Some(display));
        cache.invalidation_gen.fetch_add(1, Ordering::AcqRel);
        let f2 = cache.get_or_refresh().await.expect("second raw capture");
        assert_eq!(f2.seq, 1);
        assert_eq!(backend.raw_captures.load(Ordering::SeqCst), 2);
        assert_eq!(backend.png_captures.load(Ordering::SeqCst), 0);

        // Verify /media/screen.jpg 200 OK headers include frame seq, image dims, and display geometry.
        let resp = screen_jpg_handler(
            State(Arc::clone(&cache)),
            HeaderMap::new(),
            Query(ScreenQuery {
                q: Some(75),
                max_w: Some(1280),
                monitor: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-frame-seq")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
        assert_eq!(
            resp.headers()
                .get("x-image-width")
                .and_then(|v| v.to_str().ok()),
            Some("128")
        );
        assert_eq!(
            resp.headers()
                .get("x-image-height")
                .and_then(|v| v.to_str().ok()),
            Some("80")
        );
        assert_eq!(
            resp.headers()
                .get("x-display-width-pt")
                .and_then(|v| v.to_str().ok()),
            Some("1440")
        );
        assert_eq!(
            resp.headers()
                .get("x-display-height-pt")
                .and_then(|v| v.to_str().ok()),
            Some("900")
        );
        assert_eq!(
            resp.headers()
                .get("x-display-scale")
                .and_then(|v| v.to_str().ok()),
            Some("2")
        );

        // Verify 304 Not Modified also includes X-Frame-Seq.
        let mut req_headers = HeaderMap::new();
        req_headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"1\""));
        let not_mod = screen_jpg_handler(
            State(Arc::clone(&cache)),
            req_headers,
            Query(ScreenQuery {
                q: Some(75),
                max_w: Some(1280),
                monitor: None,
            }),
        )
        .await;
        assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            not_mod
                .headers()
                .get("x-frame-seq")
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );
    }

    #[tokio::test]
    async fn is_region_stale_detects_local_changes_eviction_and_bounds() {
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [20, 20, 20, 255], None)),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);
        // Same seq -> false.
        assert!(!cache.is_region_stale(1, 32, 32, 8));
        // Out of bounds -> true.
        assert!(cache.is_region_stale(1, -1, 10, 8));
        assert!(cache.is_region_stale(1, 64, 10, 8));
        assert!(cache.is_region_stale(1, 10, 64, 8));
        // Missing/evicted seq -> true.
        assert!(cache.is_region_stale(999, 32, 32, 8));

        // Change pixels only near (50, 50); (10, 10) stays unchanged.
        let mut raw2 = make_raw_bgra(64, 64, [20, 20, 20, 255], None);
        for y in 48..54 {
            for x in 48..54 {
                let idx = (y * 64 + x) * 4;
                raw2.bytes[idx] = 220;
                raw2.bytes[idx + 1] = 220;
                raw2.bytes[idx + 2] = 220;
            }
        }
        *backend.frame.lock().expect("lock") = raw2;
        let f2 = cache.refresh_force().await.expect("frame 2");
        assert_eq!(f2.seq, 2);

        // Unchanged region -> false.
        assert!(!cache.is_region_stale(1, 10, 10, 8));
        // Changed region -> true.
        assert!(cache.is_region_stale(1, 50, 50, 8));
    }

    #[tokio::test]
    async fn is_region_stale_maps_hidpi_logical_coordinates() {
        let display = axp_cu_core::DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 32,
            height_pt: 32,
            scale_factor: 2.0,
            ..axp_cu_core::DisplayGeometry::default()
        };
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [20, 20, 20, 255], Some(display))),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);

        // Logical (10, 10) maps to physical (20, 20) on a 2x display.
        let mut raw2 = make_raw_bgra(64, 64, [20, 20, 20, 255], Some(display));
        let idx = (20 * 64 + 20) * 4;
        raw2.bytes[idx] = 220;
        raw2.bytes[idx + 1] = 220;
        raw2.bytes[idx + 2] = 220;
        *backend.frame.lock().expect("lock") = raw2;

        let f2 = cache.refresh_force().await.expect("frame 2");
        assert_eq!(f2.seq, 2);

        // Logical (10, 10) -> physical (20, 20) changed -> stale.
        assert!(cache.is_region_stale(1, 10, 10, 2));
        // Logical (25, 25) -> physical (50, 50) unchanged -> not stale.
        assert!(!cache.is_region_stale(1, 25, 25, 2));
        // Logical out-of-bounds -> stale.
        assert!(cache.is_region_stale(1, 32, 10, 2));
        assert!(cache.is_region_stale(1, -1, 10, 2));
    }

    #[tokio::test]
    async fn is_region_stale_returns_true_when_cache_is_dirty() {
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [20, 20, 20, 255], None)),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);
        assert!(!cache.is_region_stale(1, 32, 32, 8));

        // Mark cache dirty without refreshing yet.
        cache.invalidation_gen.fetch_add(1, Ordering::AcqRel);
        assert!(cache.is_region_stale(1, 32, 32, 8));

        // After refreshing, cache is clean again and unchanged region is not stale.
        let _ = cache.get_or_refresh().await.expect("refresh");
        assert!(!cache.is_region_stale(1, 32, 32, 8));
    }

    #[tokio::test]
    async fn refresh_force_detects_single_pixel_change_below_luma_threshold() {
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [40, 40, 40, 255], None)),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);

        // Mutate a single pixel by 1 unit (below luma fast-reject threshold).
        let mut raw2 = make_raw_bgra(64, 64, [40, 40, 40, 255], None);
        let idx = (10 * 64 + 10) * 4;
        raw2.bytes[idx + 2] = 41;
        *backend.frame.lock().expect("lock") = raw2;

        let f2 = cache.refresh_force().await.expect("forced refresh");
        assert_eq!(f2.seq, 2);
    }

    #[tokio::test]
    async fn get_encoded_jpeg_caches_by_seq_quality_and_max_width() {
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [50, 100, 150, 255], None)),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let f1 = cache.get_or_refresh().await.expect("frame 1");
        let a = cache.get_encoded_jpeg(&f1, 75, 64).await.expect("encode 1");
        let b = cache
            .get_encoded_jpeg(&f1, 75, 64)
            .await
            .expect("cache hit");
        assert!(
            std::ptr::eq(a.as_ptr(), b.as_ptr()),
            "identical (seq, q, max_w) must hit cache"
        );

        // Different quality re-encodes.
        let c = cache
            .get_encoded_jpeg(&f1, 50, 64)
            .await
            .expect("encode q=50");
        assert!(!std::ptr::eq(a.as_ptr(), c.as_ptr()));

        // Different max_w re-encodes.
        let d = cache
            .get_encoded_jpeg(&f1, 50, 32)
            .await
            .expect("encode w=32");
        assert!(!std::ptr::eq(c.as_ptr(), d.as_ptr()));

        // Different seq re-encodes.
        *backend.frame.lock().expect("lock") = make_raw_bgra(64, 64, [200, 200, 200, 255], None);
        let f2 = cache.refresh_force().await.expect("frame 2");
        let e = cache
            .get_encoded_jpeg(&f2, 50, 32)
            .await
            .expect("encode f2");
        assert!(!std::ptr::eq(d.as_ptr(), e.as_ptr()));

        // 4-entry LRU: a, c, d, e are now cached (a was touched by b); adding one more evicts c.
        let f = cache
            .get_encoded_jpeg(&f2, 80, 32)
            .await
            .expect("encode f2 q=80");
        assert!(!std::ptr::eq(e.as_ptr(), f.as_ptr()));
    }

    #[tokio::test]
    async fn png_fallback_populates_display_geometry_and_screen_jpg_records_served_dims() {
        let png = make_png(160, 120, [30, 60, 90], None);
        let backend = Arc::new(MockScreen::new(png));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let frame = cache.get_or_refresh().await.expect("png fallback");
        let d = frame
            .display
            .expect("PNG fallback must populate DisplayGeometry");
        assert_eq!(d.width_pt, 160);
        assert_eq!(d.height_pt, 120);
        assert_eq!(d.physical_width, 160);
        assert_eq!(d.physical_height, 120);
        assert_eq!(d.scale_factor, 1.0);

        let resp = screen_jpg_handler(
            State(Arc::clone(&cache)),
            HeaderMap::new(),
            Query(ScreenQuery {
                q: Some(75),
                max_w: Some(80),
                monitor: None,
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get("x-display-origin-x")
                .and_then(|v| v.to_str().ok()),
            Some("0")
        );
        assert_eq!(
            resp.headers()
                .get("x-physical-width")
                .and_then(|v| v.to_str().ok()),
            Some("160")
        );
        let meta = cache.frame_meta_by_seq(1).expect("frame meta exists");
        assert_eq!(meta.last_served_dims, Some((80, 60)));
    }

    #[tokio::test]
    async fn crop_handler_enforces_seq_pinning_and_emits_headers() {
        let png = make_png(120, 80, [15, 25, 35], None);
        let backend = Arc::new(MockScreen::new(png));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let _ = cache.get_or_refresh().await.expect("initial");

        // Evicted/missing seq without allow_recapture -> 409 Conflict.
        let conflict = crop_handler(
            State(Arc::clone(&cache)),
            Query(CropQuery {
                x: 10.0,
                y: 10.0,
                w: 40.0,
                h: 30.0,
                coord_space: Some("physical".to_string()),
                image_width: None,
                image_height: None,
                seq: Some(99),
                allow_recapture: None,
                grid: Some(1),
                format: Some("png".to_string()),
                q: None,
            }),
        )
        .await;
        assert_eq!(conflict.status(), StatusCode::CONFLICT);

        // allow_recapture=1 succeeds.
        let ok_resp = crop_handler(
            State(Arc::clone(&cache)),
            Query(CropQuery {
                x: 10.0,
                y: 10.0,
                w: 40.0,
                h: 30.0,
                coord_space: Some("physical".to_string()),
                image_width: None,
                image_height: None,
                seq: Some(99),
                allow_recapture: Some(1),
                grid: Some(1),
                format: Some("png".to_string()),
                q: None,
            }),
        )
        .await;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            ok_resp
                .headers()
                .get("x-crop-gutter")
                .and_then(|v| v.to_str().ok()),
            Some("28")
        );
        assert_eq!(
            ok_resp
                .headers()
                .get("x-crop-physical")
                .and_then(|v| v.to_str().ok()),
            Some("10,10,40,30")
        );
        assert_eq!(
            ok_resp
                .headers()
                .get("x-crop-coord-space")
                .and_then(|v| v.to_str().ok()),
            Some("physical")
        );
    }

    #[tokio::test]
    async fn history_handler_returns_frames_with_delta_ms() {
        let png = make_png(96, 64, [50, 60, 70], None);
        let backend = Arc::new(MockScreen::new(png));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let resp = history_handler(
            State(Arc::clone(&cache)),
            Query(HistoryQuery {
                n: Some(2),
                stride_ms: Some(10),
                q: Some(75),
                max_w: Some(96),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let parsed: HistoryResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed.frames.len(), 2);
        assert_eq!(parsed.frames[0].delta_ms, 0);
        assert!(parsed.frames[1].delta_ms >= 5);
    }

    #[tokio::test]
    async fn stale_mode_structural_ignores_blinking_caret_and_rejects_popup() {
        let display = DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 64,
            height_pt: 64,
            scale_factor: 1.0,
            ..DisplayGeometry::default()
        };
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [20, 20, 20, 255], Some(display))),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);

        // Simulate a blinking 2px caret (2x12 = 24 px out of 25x25 = 625 px, ~3.8%).
        let mut raw_caret = make_raw_bgra(64, 64, [20, 20, 20, 255], Some(display));
        for y in 26..38 {
            for x in 32..34 {
                let idx = (y * 64 + x) * 4;
                raw_caret.bytes[idx] = 240;
                raw_caret.bytes[idx + 1] = 240;
                raw_caret.bytes[idx + 2] = 240;
            }
        }
        *backend.frame.lock().expect("lock") = raw_caret;
        let f2 = cache.refresh_force().await.expect("frame 2");
        assert_eq!(f2.seq, 2);

        assert!(cache.is_region_stale_in_space(
            1,
            32.0,
            32.0,
            CoordSpace::Logical,
            None,
            StaleMode::Strict,
        ));
        assert!(!cache.is_region_stale_in_space(
            1,
            32.0,
            32.0,
            CoordSpace::Logical,
            None,
            StaleMode::Structural,
        ));
        assert!(!cache.is_region_stale_in_space(
            1,
            32.0,
            32.0,
            CoordSpace::Logical,
            None,
            StaleMode::Off,
        ));

        // Simulate a popup obscuring the region around (32, 32) (>30% changed).
        let mut raw_popup = make_raw_bgra(64, 64, [20, 20, 20, 255], Some(display));
        for y in 22..42 {
            for x in 22..42 {
                let idx = (y * 64 + x) * 4;
                raw_popup.bytes[idx] = 230;
                raw_popup.bytes[idx + 1] = 230;
                raw_popup.bytes[idx + 2] = 230;
            }
        }
        *backend.frame.lock().expect("lock") = raw_popup;
        let f3 = cache.refresh_force().await.expect("frame 3");
        assert_eq!(f3.seq, 3);

        assert!(cache.is_region_stale_in_space(
            1,
            32.0,
            32.0,
            CoordSpace::Logical,
            None,
            StaleMode::Structural,
        ));
        assert!(cache.is_region_stale_in_space(
            1,
            32.0,
            32.0,
            CoordSpace::Logical,
            None,
            StaleMode::Strict,
        ));
        assert!(!cache.is_region_stale_in_space(
            1,
            32.0,
            32.0,
            CoordSpace::Logical,
            None,
            StaleMode::Off,
        ));
    }

    #[tokio::test]
    async fn capture_post_frame_for_verify_detects_change_and_early_exits_on_raw() {
        let backend = Arc::new(RawMockScreen {
            frame: Mutex::new(make_raw_bgra(64, 64, [30, 30, 30, 255], None)),
            raw_captures: AtomicUsize::new(0),
            png_captures: AtomicUsize::new(0),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));

        let pre = cache.capture_pre_frame_for_verify().await.expect("pre");
        assert_eq!(pre.seq, 1);
        assert_eq!(backend.raw_captures.load(Ordering::SeqCst), 1);

        // Reuse fresh pre frame within max_age.
        let pre_reused = cache
            .capture_pre_frame_for_verify()
            .await
            .expect("reused pre");
        assert_eq!(pre_reused.seq, 1);
        assert_eq!(backend.raw_captures.load(Ordering::SeqCst), 1);

        // Mutate near (48, 48) and verify immediate exit (only 1 post capture).
        let mut raw2 = make_raw_bgra(64, 64, [30, 30, 30, 255], None);
        for y in 44..54 {
            for x in 44..54 {
                let idx = (y * 64 + x) * 4;
                raw2.bytes[idx] = 220;
                raw2.bytes[idx + 1] = 220;
                raw2.bytes[idx + 2] = 220;
            }
        }
        *backend.frame.lock().expect("lock") = raw2;

        let (post, diff) = cache
            .capture_post_frame_for_verify(&pre, 1, 500, Some((48, 48)))
            .await
            .expect("post verify");
        assert_eq!(post.seq, 2);
        assert_eq!(diff.pre_seq, 1);
        assert_eq!(diff.post_seq, 2);
        assert!(diff.changed_anywhere);
        assert!(!diff.dirty_rects.is_empty());
        assert_eq!(diff.changed_near_target, Some(true));
        // Early-exit: only 1 post-capture needed because dirty_rects was non-empty.
        assert_eq!(backend.raw_captures.load(Ordering::SeqCst), 2);

        // Verify target far from dirty region reports changed_near_target = Some(false).
        let (_, diff_far) = cache
            .capture_post_frame_for_verify(&pre, 0, 100, Some((4, 4)))
            .await
            .expect("far target");
        assert_eq!(diff_far.changed_near_target, Some(false));

        // Verify PNG-only backend does single post-capture without polling even when unchanged.
        let png = make_png(64, 64, [30, 30, 30], None);
        let png_backend = Arc::new(MockScreen::new(png));
        let png_cache = Arc::new(MediaCache::new(Arc::clone(&png_backend)));
        let png_pre = png_cache
            .capture_pre_frame_for_verify()
            .await
            .expect("png pre");
        let (_, png_diff) = png_cache
            .capture_post_frame_for_verify(&png_pre, 0, 250, None)
            .await
            .expect("png post");
        assert!(!png_diff.changed_anywhere);
        assert_eq!(png_diff.changed_near_target, None);
        assert_eq!(png_backend.captures.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn media_stream_rejects_cross_origin_and_allows_configured_origin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let png = make_png(16, 16, [10, 20, 30], None);
        let backend = Arc::new(MockScreen::new(png));
        let cache = Arc::new(MediaCache::new(backend));
        let router = media_router_with_allowed_origins(
            cache,
            Arc::new(vec!["https://allowed.example".to_string()]),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.ok();
        });

        async fn send_upgrade(addr: std::net::SocketAddr, origin: &str) -> String {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            let req = format!(
                "GET /media/stream HTTP/1.1\r\n\
                 Host: 127.0.0.1:{}\r\n\
                 Connection: Upgrade\r\n\
                 Upgrade: websocket\r\n\
                 Sec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                 Origin: {origin}\r\n\r\n",
                addr.port()
            );
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.expect("read");
            String::from_utf8_lossy(&buf[..n]).to_string()
        }

        let evil_resp = send_upgrade(addr, "https://evil.example").await;
        assert!(
            evil_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 Forbidden, got: {evil_resp}"
        );

        let allowed_resp = send_upgrade(addr, "https://allowed.example").await;
        assert!(
            allowed_resp.starts_with("HTTP/1.1 101 Switching Protocols"),
            "expected 101 Switching Protocols, got: {allowed_resp}"
        );

        handle.abort();
    }
}
