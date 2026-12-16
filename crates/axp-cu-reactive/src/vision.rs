use std::time::Instant;

use axp_cu_core::{CuError, CuResult};
use serde::{Deserialize, Serialize};

/// Grid dimensions and color dominance threshold for target detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GridSpec {
    pub cols: u32,
    pub rows: u32,
    pub min_blue_dominance: i32,
}

impl Default for GridSpec {
    fn default() -> Self {
        Self {
            cols: 16,
            rows: 16,
            min_blue_dominance: 60,
        }
    }
}

/// Strongest detected grid cell target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedTarget {
    pub x: u32,
    pub y: u32,
    pub score: i32,
    pub detect_us: u64,
}

/// Scans an RGB8 buffer for the grid cell with highest average `B - max(R, G)`
/// exceeding `spec.min_blue_dominance`, sampling cell interiors to skip 1px gridlines.
pub fn detect_grid_target_from_rgb(
    width: u32,
    height: u32,
    rgb: &[u8],
    spec: GridSpec,
) -> CuResult<Option<DetectedTarget>> {
    let started = Instant::now();

    if spec.cols == 0 || spec.rows == 0 {
        return Err(CuError::InvalidInput(
            "grid cols and rows must be non-zero".to_owned(),
        ));
    }
    if width == 0 || height == 0 {
        return Err(CuError::InvalidInput(
            "image dimensions must be non-zero".to_owned(),
        ));
    }
    if width < spec.cols || height < spec.rows {
        return Err(CuError::InvalidInput(
            "image dimensions must be at least grid cols and rows".to_owned(),
        ));
    }

    let w = width as usize;
    let h = height as usize;
    let expected_len = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| CuError::InvalidInput("image dimensions overflow".to_owned()))?;

    if rgb.len() < expected_len {
        return Err(CuError::InvalidInput(format!(
            "rgb buffer too small: expected at least {expected_len} bytes, got {}",
            rgb.len()
        )));
    }

    let stride = w * 3;
    let cols = spec.cols as u64;
    let rows = spec.rows as u64;
    let width_u64 = u64::from(width);
    let height_u64 = u64::from(height);

    let mut best: Option<DetectedTarget> = None;

    for cy in 0..spec.rows {
        let y0 = ((u64::from(cy) * height_u64) / rows) as usize;
        let y1 = ((u64::from(cy + 1) * height_u64) / rows) as usize;
        let (sy0, sy1) = if y1 - y0 > 2 {
            (y0 + 1, y1 - 1)
        } else {
            (y0, y1)
        };
        let row_count = sy1 - sy0;

        for cx in 0..spec.cols {
            let x0 = ((u64::from(cx) * width_u64) / cols) as usize;
            let x1 = ((u64::from(cx + 1) * width_u64) / cols) as usize;
            let (sx0, sx1) = if x1 - x0 > 2 {
                (x0 + 1, x1 - 1)
            } else {
                (x0, x1)
            };

            let pixel_count = (row_count * (sx1 - sx0)) as i64;
            let x_byte_start = sx0 * 3;
            let x_byte_end = sx1 * 3;
            let mut sum: i64 = 0;

            for py in sy0..sy1 {
                let row_offset = py * stride;
                let row_slice = &rgb[row_offset + x_byte_start..row_offset + x_byte_end];
                for px in row_slice.as_chunks::<3>().0 {
                    let r = i32::from(px[0]);
                    let g = i32::from(px[1]);
                    let b = i32::from(px[2]);
                    sum += i64::from(r.max(g).max(b) - r.min(g).min(b));
                }
            }

            let avg = (sum / pixel_count) as i32;
            if avg > spec.min_blue_dominance {
                let is_stronger = match &best {
                    Some(prev) => avg > prev.score,
                    None => true,
                };
                if is_stronger {
                    best = Some(DetectedTarget {
                        x: cx,
                        y: cy,
                        score: avg,
                        detect_us: 0,
                    });
                }
            }
        }
    }

    if let Some(target) = best.as_mut() {
        target.detect_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    }

    Ok(best)
}

/// Decodes PNG or JPEG bytes and runs [`detect_grid_target_from_rgb`],
/// recording total elapsed microseconds including decoding.
pub fn detect_grid_target_from_bytes(
    image_bytes: &[u8],
    spec: GridSpec,
) -> CuResult<Option<DetectedTarget>> {
    let started = Instant::now();
    if spec.cols == 0 || spec.rows == 0 {
        return Err(CuError::InvalidInput(
            "grid cols and rows must be non-zero".to_owned(),
        ));
    }

    let dyn_img = image::load_from_memory(image_bytes)
        .map_err(|err| CuError::InvalidInput(format!("failed to decode image: {err}")))?;
    let rgb = dyn_img.into_rgb8();
    let mut detected = detect_grid_target_from_rgb(rgb.width(), rgb.height(), rgb.as_raw(), spec)?;

    if let Some(target) = detected.as_mut() {
        target.detect_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    }

    Ok(detected)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use axp_cu_core::CuError;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb};

    use super::{GridSpec, detect_grid_target_from_bytes, detect_grid_target_from_rgb};

    fn synthetic_dark_grid(target_cell: Option<(u32, u32)>) -> Vec<u8> {
        let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(256, 256, |x, y| {
            let is_gridline = x % 16 == 0 || y % 16 == 0;
            if is_gridline {
                return Rgb([40, 40, 48]);
            }
            if let Some((tx, ty)) = target_cell
                && x / 16 == tx
                && y / 16 == ty
            {
                return Rgb([0x25, 0x63, 0xeb]);
            }
            Rgb([18, 18, 22])
        });

        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode synthetic PNG");
        png_bytes
    }

    #[test]
    fn detects_blue_target_in_synthetic_16x16_png() {
        let png_bytes = synthetic_dark_grid(Some((11, 7)));
        let detected = detect_grid_target_from_bytes(&png_bytes, GridSpec::default())
            .expect("detection succeeds")
            .expect("target detected");

        assert_eq!(detected.x, 11);
        assert_eq!(detected.y, 7);
        assert_eq!(detected.score, 198);
    }

    #[test]
    fn returns_none_on_blank_grid() {
        let png_bytes = synthetic_dark_grid(None);
        let detected = detect_grid_target_from_bytes(&png_bytes, GridSpec::default())
            .expect("detection succeeds");

        assert_eq!(detected, None);
    }

    #[test]
    fn rejects_invalid_grid_spec_or_buffer() {
        let valid_buf = vec![0u8; 256 * 256 * 3];

        let zero_cols = detect_grid_target_from_rgb(
            256,
            256,
            &valid_buf,
            GridSpec {
                cols: 0,
                rows: 16,
                min_blue_dominance: 60,
            },
        );
        assert!(matches!(zero_cols, Err(CuError::InvalidInput(_))));

        let zero_rows = detect_grid_target_from_rgb(
            256,
            256,
            &valid_buf,
            GridSpec {
                cols: 16,
                rows: 0,
                min_blue_dominance: 60,
            },
        );
        assert!(matches!(zero_rows, Err(CuError::InvalidInput(_))));

        let short_buf = vec![0u8; 100];
        let short_res = detect_grid_target_from_rgb(256, 256, &short_buf, GridSpec::default());
        assert!(matches!(short_res, Err(CuError::InvalidInput(_))));
    }
}
