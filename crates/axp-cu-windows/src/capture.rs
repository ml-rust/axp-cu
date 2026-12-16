use axp_cu_core::{CuError, CuResult, RawFrame, Screenshot, convert_to_rgb8};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

#[cfg(not(target_os = "windows"))]
use crate::shell::WINDOWS_ONLY_ERROR;

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[cfg(target_os = "windows")]
const CAPTURE_TIMEOUT_SECS: u64 = 15;

/// Builds the PowerShell script that captures the virtual desktop as Base64-encoded PNG.
#[must_use]
pub fn build_capture_ps() -> &'static str {
    concat!(
        "Add-Type -TypeDefinition 'using System; using System.Runtime.InteropServices; public static class AxpDpi { [DllImport(\"user32.dll\")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value); }' -ErrorAction SilentlyContinue | Out-Null\n",
        "try { [void][AxpDpi]::SetProcessDpiAwarenessContext([IntPtr](-4)) } catch {}\n",
        "Add-Type -AssemblyName System.Windows.Forms\n",
        "Add-Type -AssemblyName System.Drawing\n",
        "$bounds = [System.Windows.Forms.SystemInformation]::VirtualScreen\n",
        "$bmp = New-Object System.Drawing.Bitmap $bounds.Width, $bounds.Height\n",
        "$gfx = [System.Drawing.Graphics]::FromImage($bmp)\n",
        "$ms = New-Object System.IO.MemoryStream\n",
        "try {\n",
        "    $gfx.CopyFromScreen($bounds.Location, [System.Drawing.Point]::Empty, $bounds.Size)\n",
        "    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)\n",
        "    [Console]::Out.Write([Convert]::ToBase64String($ms.ToArray()))\n",
        "} finally {\n",
        "    $ms.Dispose()\n",
        "    $gfx.Dispose()\n",
        "    $bmp.Dispose()\n",
        "}",
    )
}

/// Decodes a Base64-encoded PNG payload into a [`Screenshot`].
pub fn decode_png_base64(encoded: &str) -> CuResult<Screenshot> {
    let cleaned: String = encoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '\u{feff}')
        .collect();

    if cleaned.is_empty() {
        return Err(CuError::Protocol(
            "empty base64 screenshot payload".to_string(),
        ));
    }

    let bytes = STANDARD
        .decode(&cleaned)
        .map_err(|e| CuError::Protocol(format!("invalid base64 screenshot payload: {e}")))?;

    if !bytes.starts_with(PNG_MAGIC) {
        return Err(CuError::Protocol(
            "decoded screenshot payload is not a valid PNG".to_string(),
        ));
    }

    let dims = axp_cu_core::parse_image_dimensions(&bytes);
    Ok(Screenshot {
        mime_type: "image/png".to_string(),
        bytes,
        width: dims.map(|d| d.0),
        height: dims.map(|d| d.1),
    })
}

/// Captures a PNG screenshot of the Windows desktop.
pub async fn capture_screen() -> CuResult<Screenshot> {
    #[cfg(target_os = "windows")]
    {
        let res = crate::shell::run_powershell(build_capture_ps(), CAPTURE_TIMEOUT_SECS).await?;
        if res.returncode != 0 {
            return Err(CuError::Backend(format!(
                "screen capture failed (exit {}): {}",
                res.returncode,
                res.error.trim()
            )));
        }
        decode_png_base64(&res.output)
    }

    #[cfg(not(target_os = "windows"))]
    {
        Err(CuError::Backend(WINDOWS_ONLY_ERROR.to_string()))
    }
}

/// Encodes a [`RawFrame`] into an opaque RGB8 PNG [`Screenshot`].
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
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
    fn capture_script_uses_drawing_copy_from_screen_and_png() {
        let script = build_capture_ps();
        assert!(script.contains("System.Drawing"));
        assert!(script.contains("CopyFromScreen"));
        assert!(script.contains("ImageFormat]::Png"));
        assert!(script.contains("ToBase64String"));
    }

    #[test]
    fn decodes_valid_png_base64_with_whitespace() {
        let mut fake_png = PNG_MAGIC.to_vec();
        fake_png.extend_from_slice(b"IHDR-stub");
        let encoded = format!("  \u{feff}{}\r\n", STANDARD.encode(&fake_png));

        let shot = decode_png_base64(&encoded).expect("valid PNG base64 should decode");
        assert_eq!(shot.mime_type, "image/png");
        assert_eq!(shot.bytes, fake_png);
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
        let shot = encode_raw_frame_png(&frame).expect("RGBA8 frame should encode to PNG");
        assert_eq!(shot.mime_type, "image/png");
        assert!(shot.bytes.starts_with(PNG_MAGIC));
    }

    #[test]
    fn rejects_empty_invalid_base64_and_non_png() {
        assert!(matches!(
            decode_png_base64("   \r\n "),
            Err(CuError::Protocol(_))
        ));
        assert!(matches!(
            decode_png_base64("not!valid!base64"),
            Err(CuError::Protocol(_))
        ));
        let non_png = STANDARD.encode(b"JFIF-not-a-png");
        assert!(matches!(
            decode_png_base64(&non_png),
            Err(CuError::Protocol(_))
        ));
    }

    #[cfg(not(target_os = "windows"))]
    #[tokio::test]
    async fn non_windows_capture_returns_backend_error() {
        let err = capture_screen().await.unwrap_err();
        assert!(matches!(err, CuError::Backend(msg) if msg == WINDOWS_ONLY_ERROR));
    }
}
