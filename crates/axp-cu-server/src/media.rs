use std::sync::Arc;
use std::time::Duration;

use axp_cu_core::ScreenCapture;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use serde::Deserialize;

const DEFAULT_JPEG_QUALITY: u8 = 75;
const DEFAULT_MAX_WIDTH: u32 = 1280;
const MIN_WIDTH: u32 = 64;
const MAX_WIDTH: u32 = 3840;
const DEFAULT_STREAM_FPS: u8 = 10;
const MAX_STREAM_FPS: u8 = 30;

#[derive(Debug, Deserialize)]
struct ScreenQuery {
    q: Option<u8>,
    max_w: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct StreamQuery {
    q: Option<u8>,
    max_w: Option<u32>,
    fps: Option<u8>,
}

/// Decodes PNG bytes, downscales preserving aspect ratio if wider than `max_w`,
/// and encodes as JPEG with quality clamped to `1..=100`.
pub fn encode_jpeg_resized(png_bytes: &[u8], quality: u8, max_w: u32) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory_with_format(png_bytes, ImageFormat::Png)
        .map_err(|e| format!("decode PNG failed: {e}"))?;

    let resized = if max_w > 0 && img.width() > max_w {
        img.resize(max_w, u32::MAX, FilterType::Triangle)
    } else {
        img
    };

    let q = quality.clamp(1, 100);
    let rgb = resized.into_rgb8();
    let mut buf = Vec::new();
    DynamicImage::ImageRgb8(rgb)
        .write_with_encoder(JpegEncoder::new_with_quality(&mut buf, q))
        .map_err(|e| format!("encode JPEG failed: {e}"))?;

    Ok(buf)
}

/// Builds the binary media router exposing JPEG snapshot and WebSocket stream endpoints.
pub fn media_router<B: ScreenCapture + Send + Sync + 'static>(backend: Arc<B>) -> Router {
    Router::new()
        .route("/media/screen.jpg", get(screen_jpg_handler::<B>))
        .route("/media/stream", get(stream_handler::<B>))
        .with_state(backend)
}

async fn screen_jpg_handler<B: ScreenCapture + Send + Sync + 'static>(
    State(backend): State<Arc<B>>,
    Query(query): Query<ScreenQuery>,
) -> Response {
    let q = query.q.unwrap_or(DEFAULT_JPEG_QUALITY).clamp(1, 100);
    let max_w = query
        .max_w
        .unwrap_or(DEFAULT_MAX_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH);

    let shot = match backend.capture_screen().await {
        Ok(s) => s,
        Err(err) => return (StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    };

    let encoded =
        tokio::task::spawn_blocking(move || encode_jpeg_resized(&shot.bytes, q, max_w)).await;

    match encoded {
        Ok(Ok(jpeg)) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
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

async fn stream_handler<B: ScreenCapture + Send + Sync + 'static>(
    ws: WebSocketUpgrade,
    State(backend): State<Arc<B>>,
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

    ws.on_upgrade(move |socket| handle_stream(socket, backend, q, max_w, fps))
}

async fn handle_stream<B: ScreenCapture + Send + Sync + 'static>(
    mut socket: WebSocket,
    backend: Arc<B>,
    q: u8,
    max_w: u32,
    fps: u64,
) {
    let period = Duration::from_millis((1000 / fps).max(1));
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut prev_png: Vec<u8> = Vec::new();

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let Ok(shot) = backend.capture_screen().await else {
                    continue;
                };
                if shot.bytes == prev_png {
                    continue;
                }
                let png = shot.bytes;
                let encoded = tokio::task::spawn_blocking(move || {
                    let res = encode_jpeg_resized(&png, q, max_w);
                    (png, res)
                })
                .await;

                let Ok((png, jpeg_res)) = encoded else {
                    break;
                };
                let Ok(jpeg) = jpeg_res else {
                    continue;
                };
                if socket.send(Message::Binary(jpeg.into())).await.is_err() {
                    break;
                }
                prev_png = png;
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

    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb};

    use super::encode_jpeg_resized;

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
}
