use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axp_cu_core::{
    CuError, CuResult, DEFAULT_LUMA_THRESHOLD, DirtyRect, DisplayGeometry, FrameDeltaConfig,
    LumaGrid, PixelFormat, ScreenCapture, compute_frame_delta, convert_to_rgb8, hash_frame,
};
use axum::Json;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ExtendedColorType, ImageBuffer, ImageFormat, Rgb};
use serde::{Deserialize, Serialize};

const DEFAULT_JPEG_QUALITY: u8 = 75;
const DEFAULT_MAX_WIDTH: u32 = 1280;
const MIN_WIDTH: u32 = 64;
const MAX_WIDTH: u32 = 3840;
const DEFAULT_STREAM_FPS: u8 = 10;
const MAX_STREAM_FPS: u8 = 30;
const MAX_HISTORY: usize = 16;

#[derive(Debug, Deserialize)]
struct ScreenQuery {
    q: Option<u8>,
    max_w: Option<u32>,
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
}

struct CacheState {
    next_seq: u64,
    captured_gen: u64,
    history: VecDeque<CachedFrame>,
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
    },
}

type EncodedJpegEntry = ((u64, u8, u32), Arc<Vec<u8>>);

/// Single-flight screen cache with bounded history and proactive invalidation.
pub struct MediaCache<B> {
    backend: Arc<B>,
    refresh_lock: tokio::sync::Mutex<()>,
    state: RwLock<CacheState>,
    invalidation_gen: AtomicU64,
    encoded_jpeg: RwLock<Option<EncodedJpegEntry>>,
}

impl<B> MediaCache<B> {
    /// Creates a new empty cache backed by `backend`.
    #[must_use]
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            refresh_lock: tokio::sync::Mutex::new(()),
            state: RwLock::new(CacheState {
                next_seq: 1,
                captured_gen: 0,
                history: VecDeque::with_capacity(MAX_HISTORY),
            }),
            invalidation_gen: AtomicU64::new(1),
            encoded_jpeg: RwLock::new(None),
        }
    }

    /// Returns the JPEG-encoded bytes for `(frame.seq, q, max_w)`, reusing the
    /// cached buffer on hit or encoding on a blocking worker thread on miss.
    pub async fn get_encoded_jpeg(
        &self,
        frame: &CachedFrame,
        q: u8,
        max_w: u32,
    ) -> Result<Arc<Vec<u8>>, String> {
        let key = (frame.seq, q, max_w);
        {
            let guard = self.encoded_jpeg.read().unwrap_or_else(|e| e.into_inner());
            if let Some((cached_key, bytes)) = guard.as_ref()
                && *cached_key == key
            {
                return Ok(Arc::clone(bytes));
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

        let arc = Arc::new(encoded);
        {
            let mut guard = self.encoded_jpeg.write().unwrap_or_else(|e| e.into_inner());
            *guard = Some((key, Arc::clone(&arc)));
        }
        Ok(arc)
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

    /// Returns `true` if the pixel region around `(x, y)` with radius `half_box`
    /// has changed since `frame_seq`, or if `frame_seq` is unavailable or `(x, y)`
    /// is out of bounds.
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
        let (ux, uy, scaled_half_box) = match current.display {
            Some(d) if d.width_pt > 0 && d.height_pt > 0 => {
                let scale_x = f64::from(current.width) / f64::from(d.width_pt);
                let scale_y = f64::from(current.height) / f64::from(d.height_pt);
                let local_x = i64::from(x) - i64::from(d.origin_x);
                let local_y = i64::from(y) - i64::from(d.origin_y);
                if local_x < 0 || local_y < 0 {
                    return true;
                }
                let px = ((local_x as f64) * scale_x).round();
                let py = ((local_y as f64) * scale_y).round();
                if !px.is_finite()
                    || !py.is_finite()
                    || px < 0.0
                    || py < 0.0
                    || px >= f64::from(current.width)
                    || py >= f64::from(current.height)
                {
                    return true;
                }
                let box_scale = scale_x.max(scale_y).max(1.0).ceil();
                let scaled_box =
                    (f64::from(half_box) * box_scale).clamp(0.0, f64::from(u32::MAX)) as u32;
                (px as u32, py as u32, scaled_box)
            }
            _ => {
                if x < 0 || y < 0 {
                    return true;
                }
                let ux = x as u32;
                let uy = y as u32;
                if ux >= current.width || uy >= current.height {
                    return true;
                }
                (ux, uy, half_box)
            }
        };
        if reference.seq == current.seq {
            return false;
        }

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

        let (width, height, rgb, hash, luma, display) = if let Some(raw) =
            self.backend.capture_raw().await?
        {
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

                let rgb = if raw.format == PixelFormat::Rgb8 {
                    raw.bytes
                } else {
                    convert_to_rgb8(&raw.bytes, raw.width, raw.height, raw.format)?
                };
                let hash = hash_frame(&rgb);
                Ok(RawRefreshOutcome::Changed {
                    width: raw.width,
                    height: raw.height,
                    rgb,
                    hash,
                    luma,
                    display: raw.display,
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
                } => (width, height, rgb, hash, luma, display),
            }
        } else {
            let shot = self.backend.capture_screen().await?;

            let decoded = tokio::task::spawn_blocking(move || {
                let (width, height, rgb) = decode_png_to_rgb(&shot.bytes)?;
                let luma = LumaGrid::from_raw(&rgb, width, height, PixelFormat::Rgb8)
                    .map_err(|e| format!("luma grid failed: {e}"))?;
                let hash = hash_frame(&rgb);
                Ok::<_, String>((width, height, rgb, hash, luma))
            })
            .await
            .map_err(|err| CuError::Backend(format!("PNG decode task failed: {err}")))?;

            let (width, height, rgb, hash, luma) = decoded.map_err(CuError::Backend)?;
            (width, height, rgb, hash, luma, None)
        };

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
        let frame = CachedFrame {
            seq,
            hash,
            width,
            height,
            rgb: Arc::new(rgb),
            luma: Arc::new(luma),
            display,
        };
        if state.history.len() >= MAX_HISTORY {
            state.history.pop_front();
        }
        state.history.push_back(frame.clone());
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

/// Builds the binary media router exposing JPEG snapshot, delta, and WebSocket stream endpoints.
pub fn media_router<B: ScreenCapture + Send + Sync + 'static>(cache: Arc<MediaCache<B>>) -> Router {
    Router::new()
        .route("/media/screen.jpg", get(screen_jpg_handler::<B>))
        .route("/media/delta", get(delta_handler::<B>))
        .route("/media/stream", get(stream_handler::<B>))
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

    let frame = match cache.get_or_refresh().await {
        Ok(frame) => frame,
        Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    };

    let seq = frame.seq;
    let display = frame.display;
    let (img_w, img_h) = resized_dimensions(frame.width, frame.height, max_w);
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
                    header_value_or_zero(d.scale_factor),
                );
            }
            (StatusCode::OK, resp_headers, (*jpeg).clone()).into_response()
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

async fn stream_handler<B: ScreenCapture + Send + Sync + 'static>(
    ws: WebSocketUpgrade,
    State(cache): State<Arc<MediaCache<B>>>,
    Query(query): Query<StreamQuery>,
) -> Response {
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

    ws.on_upgrade(move |socket| handle_stream(socket, cache, q, max_w, fps, dedup))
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
                let encoded = tokio::task::spawn_blocking(move || {
                    encode_jpeg_from_rgb(&frame.rgb, frame.width, frame.height, q, max_w)
                })
                .await;

                let Ok(jpeg_res) = encoded else {
                    break;
                };
                let Ok(jpeg) = jpeg_res else {
                    continue;
                };
                if socket.send(Message::Binary(jpeg.into())).await.is_err() {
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
        DeltaQuery, DeltaResponse, MAX_HISTORY, MediaCache, ScreenCapture, ScreenQuery,
        delta_handler, encode_jpeg_resized, if_none_match_matches, media_router,
        screen_jpg_handler,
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

        // Push MAX_HISTORY distinct frames to evict seq 1, then verify full-frame fallback.
        for idx in 0..MAX_HISTORY {
            let val = ((idx * 13) % 240) as u8;
            backend.set_png(make_png(128, 96, [val, 10, 10], None));
            cache.refresh_force().await.expect("fill history");
        }
        assert!(cache.frame_by_seq(1).is_none());

        let r_evicted = delta_handler(
            State(Arc::clone(&cache)),
            Query(DeltaQuery {
                since: Some(1),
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
            Arc::ptr_eq(&a, &b),
            "identical (seq, q, max_w) must hit cache"
        );

        // Different quality re-encodes.
        let c = cache
            .get_encoded_jpeg(&f1, 50, 64)
            .await
            .expect("encode q=50");
        assert!(!Arc::ptr_eq(&a, &c));

        // Different max_w re-encodes.
        let d = cache
            .get_encoded_jpeg(&f1, 50, 32)
            .await
            .expect("encode w=32");
        assert!(!Arc::ptr_eq(&c, &d));

        // Different seq re-encodes.
        *backend.frame.lock().expect("lock") = make_raw_bgra(64, 64, [200, 200, 200, 255], None);
        let f2 = cache.refresh_force().await.expect("frame 2");
        let e = cache
            .get_encoded_jpeg(&f2, 50, 32)
            .await
            .expect("encode f2");
        assert!(!Arc::ptr_eq(&d, &e));
    }
}
