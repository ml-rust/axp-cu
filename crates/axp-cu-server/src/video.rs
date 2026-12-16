//! H.264 Annex-B video stream encoder for `/media/stream?codec=h264`.

use h264r::{Config as EncoderConfig, Encoder, FrameView};

use crate::media::CachedFrame;

/// Encodes `Rgb8` [`CachedFrame`]s into raw H.264 Annex-B byte packets.
pub struct H264StreamEncoder {
    encoder: Option<Encoder>,
    width: u32,
    height: u32,
    pts: i64,
    y_plane: Vec<u8>,
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
}

impl H264StreamEncoder {
    /// Creates a new uninitialized H.264 stream encoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            encoder: None,
            width: 0,
            height: 0,
            pts: 0,
            y_plane: Vec::new(),
            u_plane: Vec::new(),
            v_plane: Vec::new(),
        }
    }

    /// Encodes a [`CachedFrame`] into raw H.264 Annex-B packet bytes.
    ///
    /// Re-initializes the underlying encoder if the frame dimensions change.
    pub fn encode_frame(&mut self, frame: &CachedFrame) -> Result<Vec<u8>, String> {
        let w = (frame.width & !1).max(16);
        let h = (frame.height & !1).max(16);
        if frame.width < 16 || frame.height < 16 {
            return Err(format!(
                "frame dimensions {}x{} below 16x16 minimum for H.264",
                frame.width, frame.height
            ));
        }

        if self.encoder.is_none() || self.width != w || self.height != h {
            let config = EncoderConfig::new(w, h);
            let enc = Encoder::new(config)
                .map_err(|e| format!("failed to initialize h264r encoder: {e:?}"))?;
            self.encoder = Some(enc);
            self.width = w;
            self.height = h;
            self.pts = 0;
        }

        rgb_to_yuv420p_bt601(
            &frame.rgb,
            frame.width as usize,
            frame.height as usize,
            w as usize,
            h as usize,
            &mut self.y_plane,
            &mut self.u_plane,
            &mut self.v_plane,
        );

        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| "h264r encoder missing after initialization".to_string())?;

        let y_stride = w as usize;
        let uv_stride = y_stride / 2;
        let view = FrameView::I420 {
            width: w,
            height: h,
            y: &self.y_plane,
            y_stride,
            u: &self.u_plane,
            u_stride: uv_stride,
            v: &self.v_plane,
            v_stride: uv_stride,
        };

        let pts = self.pts;
        self.pts = self.pts.saturating_add(1);

        encoder
            .send(view, pts)
            .map_err(|e| format!("h264r send failed: {e:?}"))?;

        let mut out = Vec::new();
        while let Some(pkt) = encoder.receive() {
            out.extend_from_slice(&pkt.data);
        }
        Ok(out)
    }
}

impl Default for H264StreamEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts packed `Rgb8` (`src_w × src_h`) into BT.601 limited-range YUV420P
/// planes (`dst_w × dst_h`, where `dst_w` and `dst_h` are even).
#[allow(clippy::too_many_arguments)]
fn rgb_to_yuv420p_bt601(
    rgb: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    y_out: &mut Vec<u8>,
    u_out: &mut Vec<u8>,
    v_out: &mut Vec<u8>,
) {
    let y_len = dst_w * dst_h;
    let uv_w = dst_w / 2;
    let uv_h = dst_h / 2;
    let uv_len = uv_w * uv_h;

    y_out.resize(y_len, 16);
    u_out.resize(uv_len, 128);
    v_out.resize(uv_len, 128);

    let copy_w = src_w.min(dst_w);
    let copy_h = src_h.min(dst_h);

    for row in 0..copy_h {
        let src_row_start = row * src_w * 3;
        let y_row_start = row * dst_w;
        for col in 0..copy_w {
            let idx = src_row_start + col * 3;
            if idx + 2 >= rgb.len() {
                break;
            }
            let r = i32::from(rgb[idx]);
            let g = i32::from(rgb[idx + 1]);
            let b = i32::from(rgb[idx + 2]);

            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_out[y_row_start + col] = y.clamp(0, 255) as u8;
        }
    }

    for row in (0..copy_h).step_by(2) {
        let uv_row = (row / 2) * uv_w;
        for col in (0..copy_w).step_by(2) {
            let idx = (row * src_w + col) * 3;
            if idx + 2 >= rgb.len() {
                break;
            }
            let r = i32::from(rgb[idx]);
            let g = i32::from(rgb[idx + 1]);
            let b = i32::from(rgb[idx + 2]);

            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            let uv_idx = uv_row + (col / 2);
            u_out[uv_idx] = u.clamp(0, 255) as u8;
            v_out[uv_idx] = v.clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use axp_cu_core::{LumaGrid, PixelFormat};

    use super::*;

    fn synthetic_frame(seq: u64, width: u32, height: u32, r: u8, g: u8, b: u8) -> CachedFrame {
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for _ in 0..(width * height) {
            rgb.push(r);
            rgb.push(g);
            rgb.push(b);
        }
        let luma = LumaGrid::from_raw(&rgb, width, height, PixelFormat::Rgb8)
            .expect("valid synthetic luma grid");
        CachedFrame {
            seq,
            hash: seq,
            width,
            height,
            rgb: Arc::new(rgb),
            luma: Arc::new(luma),
            display: None,
            captured_at: Instant::now(),
            timestamp_ms: 0,
            captured_gen: 0,
        }
    }

    #[test]
    fn encode_two_synthetic_rgb_frames_produces_non_empty_annex_b() {
        let mut enc = H264StreamEncoder::new();
        let f1 = synthetic_frame(1, 64, 64, 30, 144, 255);
        let f2 = synthetic_frame(2, 64, 64, 220, 60, 40);

        let pkt1 = enc.encode_frame(&f1).expect("encode frame 1");
        let pkt2 = enc.encode_frame(&f2).expect("encode frame 2");

        assert!(
            !pkt1.is_empty() || !pkt2.is_empty(),
            "expected non-empty H.264 Annex-B output"
        );
    }
}
