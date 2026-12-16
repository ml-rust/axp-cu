use axp_cu_core::{CuError, CuResult, RawFrame, Screenshot, convert_to_rgb8};
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

/// Builds command-line arguments for macOS `screencapture` into `out_path`.
#[must_use]
pub fn build_screencapture_args(out_path: &str) -> Vec<String> {
    vec![
        "-x".to_string(),
        "-t".to_string(),
        "png".to_string(),
        out_path.to_string(),
    ]
}

/// Captures the primary display as PNG bytes.
pub async fn capture_screen() -> CuResult<Screenshot> {
    #[cfg(target_os = "macos")]
    {
        capture_screen_macos().await
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(CuError::Backend("axp-cu-macos requires macOS".into()))
    }
}

#[cfg(target_os = "macos")]
struct TempFileGuard(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "macos")]
async fn capture_screen_macos() -> CuResult<Screenshot> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::process::Command;

    static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

    let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "axp-cu-screencapture-{}-{seq}.png",
        std::process::id()
    ));
    let path_str = path
        .to_str()
        .ok_or_else(|| CuError::Backend("non-UTF-8 temp path for screencapture".into()))?
        .to_string();
    let args = build_screencapture_args(&path_str);
    let _guard = TempFileGuard(path.clone());

    let fut = Command::new("screencapture")
        .args(&args)
        .kill_on_drop(true)
        .output();

    let output = tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .map_err(|_| CuError::Backend("screencapture timed out after 10s".into()))?
        .map_err(|e| CuError::Backend(format!("failed to invoke screencapture: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(CuError::Backend(format!(
            "screencapture failed with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    let bytes = tokio::fs::read(&path).await.map_err(|e| {
        CuError::Backend(format!(
            "failed to read screenshot at {}: {e}",
            path.display()
        ))
    })?;

    let dims = axp_cu_core::parse_image_dimensions(&bytes);
    Ok(Screenshot {
        mime_type: "image/png".to_string(),
        bytes,
        width: dims.map(|d| d.0),
        height: dims.map(|d| d.1),
    })
}

/// Encodes a [`RawFrame`] into an opaque RGB8 PNG [`Screenshot`].
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn encode_raw_frame_png(frame: &RawFrame) -> CuResult<Screenshot> {
    let rgb = convert_to_rgb8(&frame.bytes, frame.width, frame.height, frame.format)?;
    let mut png_bytes = Vec::new();
    let encoder = PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
        .map_err(|err| CuError::Backend(format!("PNG encoding failed: {err}")))?;
    Ok(Screenshot {
        mime_type: "image/png".to_string(),
        bytes: png_bytes,
        width: Some(frame.width),
        height: Some(frame.height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_silent_png_screencapture_args() {
        assert_eq!(
            build_screencapture_args("/tmp/axp-shot.png"),
            vec!["-x", "-t", "png", "/tmp/axp-shot.png"]
        );
    }

    #[test]
    fn encodes_rgba8_raw_frame_to_valid_png() {
        let frame = RawFrame {
            width: 2,
            height: 1,
            format: axp_cu_core::PixelFormat::Rgba8,
            bytes: vec![255, 0, 0, 255, 0, 255, 0, 128],
            display: None,
        };
        let shot = encode_raw_frame_png(&frame).expect("PNG encoding should succeed");
        assert_eq!(shot.mime_type, "image/png");
        assert!(shot.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = image::load_from_memory(&shot.bytes)
            .expect("encoded bytes should decode as valid PNG")
            .to_rgb8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 255, 0]);
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn capture_returns_backend_error_off_macos() {
        let err = capture_screen()
            .await
            .expect_err("capture should fail off macOS");
        assert!(matches!(err, CuError::Backend(msg) if msg == "axp-cu-macos requires macOS"));
    }
}
