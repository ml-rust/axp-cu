//! Reusable JPEG encoding and downscaling helpers for screenshots and raw frames.

use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ColorType, ImageEncoder, RgbImage};
use serde::{Deserialize, Serialize};

use crate::error::{CuError, CuResult};
use crate::frame_delta::convert_to_rgb8;
use crate::traits::ScreenCapture;
use crate::types::RawFrame;

/// A JPEG-encoded image with both output and source dimensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncodedImage {
    /// MIME type of the encoded payload (always `"image/jpeg"`).
    pub mime_type: String,
    /// Encoded JPEG bytes.
    pub bytes: Vec<u8>,
    /// Output image width in pixels.
    pub width: u32,
    /// Output image height in pixels.
    pub height: u32,
    /// Original source image width in pixels before any downscaling.
    pub source_width: u32,
    /// Original source image height in pixels before any downscaling.
    pub source_height: u32,
}

fn encode_rgb_image_to_jpeg(
    img: RgbImage,
    source_width: u32,
    source_height: u32,
    max_width: u32,
    quality: u8,
) -> CuResult<EncodedImage> {
    let resized = if max_width > 0 && source_width > max_width {
        let target_height = ((u64::from(source_height) * u64::from(max_width))
            / u64::from(source_width))
        .max(1) as u32;
        image::imageops::resize(&img, max_width, target_height, FilterType::Triangle)
    } else {
        img
    };

    let width = resized.width();
    let height = resized.height();
    let mut bytes = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut bytes, quality.clamp(1, 100));
    encoder
        .write_image(resized.as_raw(), width, height, ColorType::Rgb8.into())
        .map_err(|err| CuError::Backend(format!("JPEG encoding failed: {err}")))?;

    Ok(EncodedImage {
        mime_type: "image/jpeg".to_string(),
        bytes,
        width,
        height,
        source_width,
        source_height,
    })
}

/// Converts a [`RawFrame`] (`Rgba8`, `Bgra8`, or `Rgb8`) to RGB8, proportionally
/// downscales it with [`FilterType::Triangle`] if `frame.width > max_width` and
/// `max_width > 0`, and encodes it as JPEG at `quality.clamp(1, 100)`.
pub fn encode_resized_jpeg(
    frame: &RawFrame,
    max_width: u32,
    quality: u8,
) -> CuResult<EncodedImage> {
    let rgb = convert_to_rgb8(&frame.bytes, frame.width, frame.height, frame.format)?;
    let img = RgbImage::from_raw(frame.width, frame.height, rgb).ok_or_else(|| {
        CuError::InvalidInput(format!(
            "raw frame buffer size mismatch for {}x{}",
            frame.width, frame.height
        ))
    })?;
    encode_rgb_image_to_jpeg(img, frame.width, frame.height, max_width, quality)
}

/// Decodes PNG or JPEG bytes, proportionally downscales if `width > max_width`
/// and `max_width > 0`, and encodes as JPEG at `quality.clamp(1, 100)`.
pub fn encode_image_bytes_to_jpeg(
    bytes: &[u8],
    max_width: u32,
    quality: u8,
) -> CuResult<EncodedImage> {
    let decoded = image::load_from_memory(bytes)
        .map_err(|err| CuError::Protocol(format!("failed to decode image bytes: {err}")))?;
    let rgb = decoded.to_rgb8();
    let source_width = rgb.width();
    let source_height = rgb.height();
    encode_rgb_image_to_jpeg(rgb, source_width, source_height, max_width, quality)
}

/// Captures the screen from any [`ScreenCapture`] backend and encodes it as a
/// resized JPEG.
///
/// Tries [`ScreenCapture::capture_raw`] first for zero-PNG-overhead encoding,
/// and falls back to [`ScreenCapture::capture_screen`] when `capture_raw`
/// returns `Ok(None)`.
pub async fn capture_jpeg<B: ScreenCapture + ?Sized>(
    backend: &B,
    max_width: u32,
    quality: u8,
) -> CuResult<EncodedImage> {
    if let Some(frame) = backend.capture_raw().await? {
        return tokio::task::spawn_blocking(move || {
            encode_resized_jpeg(&frame, max_width, quality)
        })
        .await
        .map_err(|err| CuError::Backend(format!("jpeg encode task failed: {err}")))?;
    }
    let shot = backend.capture_screen().await?;
    tokio::task::spawn_blocking(move || encode_image_bytes_to_jpeg(&shot.bytes, max_width, quality))
        .await
        .map_err(|err| CuError::Backend(format!("jpeg encode task failed: {err}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_delta::PixelFormat;
    use crate::traits::BoxFuture;
    use crate::types::{Screenshot, parse_image_dimensions};
    use image::codecs::png::PngEncoder;

    fn make_raw_frame(width: u32, height: u32, format: PixelFormat) -> RawFrame {
        let bpp = match format {
            PixelFormat::Rgb8 => 3,
            PixelFormat::Rgba8 | PixelFormat::Bgra8 => 4,
        };
        let bytes = vec![128u8; (width * height) as usize * bpp];
        RawFrame {
            width,
            height,
            format,
            bytes,
            display: None,
        }
    }

    #[test]
    fn encode_resized_jpeg_downscales_rgba8_and_bgra8() {
        for fmt in [PixelFormat::Rgba8, PixelFormat::Bgra8] {
            let frame = make_raw_frame(200, 100, fmt);
            let encoded = encode_resized_jpeg(&frame, 100, 80).expect("encode");
            assert_eq!(encoded.mime_type, "image/jpeg");
            assert_eq!(encoded.width, 100);
            assert_eq!(encoded.height, 50);
            assert_eq!(encoded.source_width, 200);
            assert_eq!(encoded.source_height, 100);
            assert_eq!(parse_image_dimensions(&encoded.bytes), Some((100, 50)));
        }
    }

    #[test]
    fn encode_resized_jpeg_does_not_upscale() {
        let frame = make_raw_frame(80, 60, PixelFormat::Rgba8);
        let encoded = encode_resized_jpeg(&frame, 200, 80).expect("encode");
        assert_eq!(encoded.width, 80);
        assert_eq!(encoded.height, 60);
        assert_eq!(encoded.source_width, 80);
        assert_eq!(encoded.source_height, 60);
    }

    struct FallbackScreenBackend {
        png_bytes: Vec<u8>,
    }

    impl ScreenCapture for FallbackScreenBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            let bytes = self.png_bytes.clone();
            Box::pin(async move {
                Ok(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes,
                    width: Some(120),
                    height: Some(60),
                })
            })
        }
    }

    #[tokio::test]
    async fn capture_jpeg_falls_back_to_capture_screen() {
        let mut png_bytes = Vec::new();
        let rgb = vec![64u8; 120 * 60 * 3];
        PngEncoder::new(&mut png_bytes)
            .write_image(&rgb, 120, 60, ColorType::Rgb8.into())
            .expect("png encode");

        let backend = FallbackScreenBackend { png_bytes };
        let encoded = capture_jpeg(&backend, 60, 75).await.expect("capture_jpeg");
        assert_eq!(encoded.mime_type, "image/jpeg");
        assert_eq!(encoded.width, 60);
        assert_eq!(encoded.height, 30);
        assert_eq!(encoded.source_width, 120);
        assert_eq!(encoded.source_height, 60);
    }
}
