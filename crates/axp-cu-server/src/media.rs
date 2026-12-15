use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axp_cu_core::{
    CuError, CuResult, DirtyRect, FrameDeltaConfig, PixelFormat, ScreenCapture,
    compute_frame_delta, hash_frame,
};
use axum::Json;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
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
}

struct CacheState {
    next_seq: u64,
    captured_gen: u64,
    history: VecDeque<CachedFrame>,
}

/// Single-flight screen cache with bounded history and proactive invalidation.
pub struct MediaCache<B> {
    backend: Arc<B>,
    refresh_lock: tokio::sync::Mutex<()>,
    state: RwLock<CacheState>,
    invalidation_gen: AtomicU64,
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
        }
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

        let shot = self.backend.capture_screen().await?;

        let decoded = tokio::task::spawn_blocking(move || decode_png_to_rgb(&shot.bytes))
            .await
            .map_err(|err| CuError::Backend(format!("PNG decode task failed: {err}")))?;

        let (width, height, rgb) = decoded.map_err(CuError::Backend)?;

        let hash = hash_frame(&rgb);
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.captured_gen = state.captured_gen.max(capture_gen);
        if let Some(prev) = state.history.back().filter(|p| {
            p.hash == hash
                && p.width == width
                && p.height == height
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
        let new_h = ((f64::from(height) * f64::from(max_w)) / f64::from(width))
            .round()
            .max(1.0) as u32;
        let resized = image::imageops::resize(&view, max_w, new_h, FilterType::Triangle);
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

    let etag = etag_header_value(frame.seq);
    if if_none_match_matches(&headers, frame.seq) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, etag),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
            ],
        )
            .into_response();
    }

    let encoded = tokio::task::spawn_blocking(move || {
        encode_jpeg_from_rgb(&frame.rgb, frame.width, frame.height, q, max_w)
    })
    .await;

    match encoded {
        Ok(Ok(jpeg)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                (header::ETAG, etag),
            ],
            jpeg,
        )
            .into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("jpeg encoding task failed: {err}"),
        )
            .into_response(),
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

    let computed = tokio::task::spawn_blocking(move || -> Result<DeltaResponse, String> {
        if let Some(prev) = prev_matching {
            let delta = compute_frame_delta(
                &prev.rgb,
                &curr.rgb,
                curr.width,
                curr.height,
                PixelFormat::Rgb8,
                cfg,
            )
            .map_err(|e| format!("compute frame delta failed: {e}"))?;
            let jpeg_bytes_len = if delta.unchanged {
                0
            } else {
                encode_jpeg_from_rgb(&curr.rgb, curr.width, curr.height, q, max_w)?.len()
            };
            Ok(DeltaResponse {
                seq: curr.seq,
                unchanged: delta.unchanged,
                width: delta.width,
                height: delta.height,
                changed_ratio: delta.changed_ratio,
                dirty_rects: delta.dirty_rects,
                changed_tiles: delta.changed_tiles,
                total_tiles: delta.total_tiles,
                jpeg_bytes_len,
            })
        } else {
            let jpeg_bytes_len =
                encode_jpeg_from_rgb(&curr.rgb, curr.width, curr.height, q, max_w)?.len();
            Ok(DeltaResponse {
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
                jpeg_bytes_len,
            })
        }
    })
    .await;

    match computed {
        Ok(Ok(resp)) => Json(resp).into_response(),
        Ok(Err(err)) => (StatusCode::INTERNAL_SERVER_ERROR, err).into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("delta computation task failed: {err}"),
        )
            .into_response(),
    }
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
}
