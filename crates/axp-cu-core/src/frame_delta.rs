//! Tile-based frame delta computation and fast frame hashing.

use serde::{Deserialize, Serialize};

use crate::error::{CuError, CuResult};

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Raw pixel layout of an uncompressed frame buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    /// 24-bit packed red, green, blue bytes per pixel.
    Rgb8,
    /// 32-bit packed red, green, blue, alpha bytes per pixel.
    Rgba8,
}

impl PixelFormat {
    /// Returns the number of bytes per pixel for this format.
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb8 => 3,
            Self::Rgba8 => 4,
        }
    }
}

/// Axis-aligned pixel rectangle marking changed regions between two frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRect {
    /// Leftmost pixel coordinate.
    pub x: u32,
    /// Topmost pixel coordinate.
    pub y: u32,
    /// Rectangle width in pixels.
    pub width: u32,
    /// Rectangle height in pixels.
    pub height: u32,
}

/// Tuning parameters for [`compute_frame_delta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameDeltaConfig {
    /// Square tile edge length in pixels.
    pub tile_size: u32,
    /// Maximum per-channel absolute difference treated as unchanged noise.
    pub channel_threshold: u8,
}

impl Default for FrameDeltaConfig {
    fn default() -> Self {
        Self {
            tile_size: 32,
            channel_threshold: 4,
        }
    }
}

/// Result of comparing two raw frame buffers over a tile grid.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameDelta {
    /// `true` when zero tiles exceeded `channel_threshold`.
    pub unchanged: bool,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Fraction of tiles marked dirty (`0.0..=1.0`).
    pub changed_ratio: f32,
    /// Coalesced maximal rectangles covering all dirty tiles.
    pub dirty_rects: Vec<DirtyRect>,
    /// Number of tiles that changed.
    pub changed_tiles: u32,
    /// Total number of tiles in the frame grid.
    pub total_tiles: u32,
}

/// Computes the 64-bit FNV-1a hash of an arbitrary byte slice.
#[must_use]
pub fn hash_frame(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

/// Computes a tile-grid delta between `prev` and `curr` raw pixel buffers.
///
/// Adjacent dirty tiles are coalesced horizontally per row and then
/// vertically into maximal [`DirtyRect`] regions. For [`PixelFormat::Rgba8`],
/// only the RGB channels are compared against `config.channel_threshold`; the
/// alpha channel is ignored.
///
/// # Errors
///
/// Returns [`CuError::InvalidInput`] if `width`, `height`, or `config.tile_size`
/// is zero, if the frame byte size overflows `usize`, or if `prev.len()` or
/// `curr.len()` does not match `width * height * format.bytes_per_pixel()`.
pub fn compute_frame_delta(
    prev: &[u8],
    curr: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
    config: FrameDeltaConfig,
) -> CuResult<FrameDelta> {
    if width == 0 || height == 0 {
        return Err(CuError::InvalidInput(
            "frame width and height must be non-zero".to_string(),
        ));
    }
    if config.tile_size == 0 {
        return Err(CuError::InvalidInput(
            "tile_size must be non-zero".to_string(),
        ));
    }

    let bpp = format.bytes_per_pixel();
    let w_usize = usize::try_from(width)
        .map_err(|_| CuError::InvalidInput("frame width exceeds addressable size".to_string()))?;
    let h_usize = usize::try_from(height)
        .map_err(|_| CuError::InvalidInput("frame height exceeds addressable size".to_string()))?;
    let row_stride = w_usize
        .checked_mul(bpp)
        .ok_or_else(|| CuError::InvalidInput("frame row stride overflows usize".to_string()))?;
    let expected_len = row_stride
        .checked_mul(h_usize)
        .ok_or_else(|| CuError::InvalidInput("frame buffer size overflows usize".to_string()))?;

    if prev.len() != expected_len || curr.len() != expected_len {
        return Err(CuError::InvalidInput(format!(
            "buffer length mismatch: expected {expected_len}, got prev={} curr={}",
            prev.len(),
            curr.len()
        )));
    }

    let cols = width.div_ceil(config.tile_size);
    let rows = height.div_ceil(config.tile_size);
    let total_tiles = cols
        .checked_mul(rows)
        .ok_or_else(|| CuError::InvalidInput("tile grid size overflows u32".to_string()))?;

    if prev == curr {
        return Ok(FrameDelta {
            unchanged: true,
            width,
            height,
            changed_ratio: 0.0,
            dirty_rects: Vec::new(),
            changed_tiles: 0,
            total_tiles,
        });
    }

    let mut changed_tiles: u32 = 0;
    let mut finished: Vec<DirtyRect> = Vec::new();
    let mut prev_active: Vec<DirtyRect> = Vec::new();

    for r in 0..rows {
        let y0 = r.saturating_mul(config.tile_size);
        let y1 = y0.saturating_add(config.tile_size).min(height);
        let row_h = y1.saturating_sub(y0);

        let mut row_runs: Vec<(u32, u32)> = Vec::new();
        let mut run_start_col: Option<u32> = None;

        for c in 0..cols {
            let x0 = c.saturating_mul(config.tile_size);
            let x1 = x0.saturating_add(config.tile_size).min(width);

            let is_dirty = tile_exceeds_threshold(
                prev,
                curr,
                row_stride,
                format,
                x0,
                x1,
                y0,
                y1,
                config.channel_threshold,
            );

            if is_dirty {
                changed_tiles = changed_tiles.saturating_add(1);
                if run_start_col.is_none() {
                    run_start_col = Some(c);
                }
            } else if let Some(start_c) = run_start_col.take() {
                let rx0 = start_c.saturating_mul(config.tile_size);
                let rx1 = c.saturating_mul(config.tile_size).min(width);
                row_runs.push((rx0, rx1.saturating_sub(rx0)));
            }
        }

        if let Some(start_c) = run_start_col {
            let rx0 = start_c.saturating_mul(config.tile_size);
            row_runs.push((rx0, width.saturating_sub(rx0)));
        }

        let mut next_active: Vec<DirtyRect> = Vec::with_capacity(row_runs.len());
        let mut prev_idx = 0usize;

        for (rx0, rw) in row_runs {
            while let Some(prev_rect) = prev_active.get(prev_idx) {
                if prev_rect.x < rx0 {
                    finished.push(*prev_rect);
                    prev_idx += 1;
                } else {
                    break;
                }
            }

            if let Some(prev_rect) = prev_active.get(prev_idx) {
                if prev_rect.x == rx0 && prev_rect.width == rw {
                    let mut merged = *prev_rect;
                    merged.height = merged.height.saturating_add(row_h);
                    next_active.push(merged);
                    prev_idx += 1;
                    continue;
                } else if prev_rect.x == rx0 {
                    finished.push(*prev_rect);
                    prev_idx += 1;
                }
            }

            next_active.push(DirtyRect {
                x: rx0,
                y: y0,
                width: rw,
                height: row_h,
            });
        }

        if let Some(rest) = prev_active.get(prev_idx..) {
            finished.extend_from_slice(rest);
        }
        prev_active = next_active;
    }

    finished.extend(prev_active);
    finished.sort_by_key(|rect| (rect.y, rect.x));

    let unchanged = changed_tiles == 0;
    let changed_ratio = if total_tiles == 0 {
        0.0
    } else {
        changed_tiles as f32 / total_tiles as f32
    };

    Ok(FrameDelta {
        unchanged,
        width,
        height,
        changed_ratio,
        dirty_rects: finished,
        changed_tiles,
        total_tiles,
    })
}

#[allow(clippy::too_many_arguments)]
fn tile_exceeds_threshold(
    prev: &[u8],
    curr: &[u8],
    row_stride: usize,
    format: PixelFormat,
    x0: u32,
    x1: u32,
    y0: u32,
    y1: u32,
    threshold: u8,
) -> bool {
    let bpp = format.bytes_per_pixel();
    let byte_x0 = (x0 as usize).saturating_mul(bpp);
    let byte_x1 = (x1 as usize).saturating_mul(bpp);

    for y in y0..y1 {
        let row_offset = (y as usize).saturating_mul(row_stride);
        let start = row_offset.saturating_add(byte_x0);
        let end = row_offset.saturating_add(byte_x1);

        let dirty = prev
            .get(start..end)
            .zip(curr.get(start..end))
            .is_some_and(|(p_row, c_row)| {
                if p_row == c_row {
                    return false;
                }
                match format {
                    PixelFormat::Rgb8 => p_row
                        .iter()
                        .zip(c_row.iter())
                        .any(|(&a, &b)| a.abs_diff(b) > threshold),
                    PixelFormat::Rgba8 => {
                        p_row
                            .chunks_exact(4)
                            .zip(c_row.chunks_exact(4))
                            .any(|(p, c)| match (p, c) {
                                ([pr, pg, pb, _], [cr, cg, cb, _]) => {
                                    pr.abs_diff(*cr) > threshold
                                        || pg.abs_diff(*cg) > threshold
                                        || pb.abs_diff(*cb) > threshold
                                }
                                _ => false,
                            })
                    }
                }
            });
        if dirty {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_frame(width: u32, height: u32, format: PixelFormat, fill: u8) -> Vec<u8> {
        vec![fill; width as usize * height as usize * format.bytes_per_pixel()]
    }

    fn set_pixel(buf: &mut [u8], width: u32, format: PixelFormat, x: u32, y: u32, rgb: [u8; 3]) {
        let bpp = format.bytes_per_pixel();
        let idx = (y as usize * width as usize + x as usize) * bpp;
        buf[idx] = rgb[0];
        buf[idx + 1] = rgb[1];
        buf[idx + 2] = rgb[2];
    }

    #[test]
    fn identical_buffers_return_unchanged_fast_path() {
        let prev = make_frame(64, 64, PixelFormat::Rgb8, 100);
        let curr = prev.clone();

        let delta = compute_frame_delta(
            &prev,
            &curr,
            64,
            64,
            PixelFormat::Rgb8,
            FrameDeltaConfig::default(),
        )
        .expect("delta succeeds");

        assert!(delta.unchanged);
        assert_eq!(delta.width, 64);
        assert_eq!(delta.height, 64);
        assert_eq!(delta.changed_tiles, 0);
        assert_eq!(delta.total_tiles, 4);
        assert_eq!(delta.changed_ratio, 0.0);
        assert!(delta.dirty_rects.is_empty());
    }

    #[test]
    fn sub_threshold_delta_is_reported_unchanged() {
        let prev = make_frame(64, 64, PixelFormat::Rgb8, 50);
        let mut curr = prev.clone();
        // Default channel_threshold is 4; diff of 4 must remain unchanged.
        set_pixel(&mut curr, 64, PixelFormat::Rgb8, 10, 10, [54, 46, 50]);

        let delta = compute_frame_delta(
            &prev,
            &curr,
            64,
            64,
            PixelFormat::Rgb8,
            FrameDeltaConfig::default(),
        )
        .expect("delta succeeds");

        assert!(delta.unchanged);
        assert_eq!(delta.changed_tiles, 0);
        assert_eq!(delta.total_tiles, 4);
        assert!(delta.dirty_rects.is_empty());
    }

    #[test]
    fn single_pixel_interior_and_non_tile_aligned_edge() {
        // 100x70 with tile_size=32 => 4x3 = 12 tiles.
        // Rightmost column width = 100 - 96 = 4. Bottommost row height = 70 - 64 = 6.
        let prev = make_frame(100, 70, PixelFormat::Rgb8, 0);
        let mut curr = prev.clone();

        // Interior pixel in tile (col=1, row=1) -> rect (32, 32, 32, 32)
        set_pixel(&mut curr, 100, PixelFormat::Rgb8, 40, 40, [20, 0, 0]);
        // Edge pixel in tile (col=3, row=2) -> rect (96, 64, 4, 6)
        set_pixel(&mut curr, 100, PixelFormat::Rgb8, 99, 69, [0, 20, 0]);

        let delta = compute_frame_delta(
            &prev,
            &curr,
            100,
            70,
            PixelFormat::Rgb8,
            FrameDeltaConfig {
                tile_size: 32,
                channel_threshold: 4,
            },
        )
        .expect("delta succeeds");

        assert!(!delta.unchanged);
        assert_eq!(delta.changed_tiles, 2);
        assert_eq!(delta.total_tiles, 12);
        assert!((delta.changed_ratio - (2.0 / 12.0)).abs() < 1e-6);
        assert_eq!(
            delta.dirty_rects,
            vec![
                DirtyRect {
                    x: 32,
                    y: 32,
                    width: 32,
                    height: 32,
                },
                DirtyRect {
                    x: 96,
                    y: 64,
                    width: 4,
                    height: 6,
                },
            ]
        );
    }

    #[test]
    fn horizontal_and_vertical_rect_merging() {
        // 100x70 with tile_size=32 => 4x3 tiles.
        // Dirty tiles (col 2 stays clean so the 2x2 block and col 3 don't touch horizontally):
        // - 2x2 block at cols 0..=1, rows 0..=1 -> merges to (0, 0, 64, 64)
        // - col 3, rows 1..=2 -> merges vertically to (96, 32, 4, 38)
        // - single tile at col 0, row 2 -> (0, 64, 32, 6)
        let prev = make_frame(100, 70, PixelFormat::Rgba8, 10);
        let mut curr = prev.clone();

        for &(x, y) in &[
            (5, 5),
            (35, 5),
            (5, 40),
            (35, 40),
            (5, 65),
            (98, 40),
            (98, 65),
        ] {
            set_pixel(&mut curr, 100, PixelFormat::Rgba8, x, y, [100, 10, 10]);
        }

        let delta = compute_frame_delta(
            &prev,
            &curr,
            100,
            70,
            PixelFormat::Rgba8,
            FrameDeltaConfig::default(),
        )
        .expect("delta succeeds");

        assert!(!delta.unchanged);
        assert_eq!(delta.changed_tiles, 7);
        assert_eq!(delta.total_tiles, 12);
        assert_eq!(
            delta.dirty_rects,
            vec![
                DirtyRect {
                    x: 0,
                    y: 0,
                    width: 64,
                    height: 64,
                },
                DirtyRect {
                    x: 96,
                    y: 32,
                    width: 4,
                    height: 38,
                },
                DirtyRect {
                    x: 0,
                    y: 64,
                    width: 32,
                    height: 6,
                },
            ]
        );
    }

    #[test]
    fn invalid_inputs_return_error() {
        let buf = make_frame(32, 32, PixelFormat::Rgb8, 0);

        assert!(matches!(
            compute_frame_delta(
                &buf,
                &buf,
                0,
                32,
                PixelFormat::Rgb8,
                FrameDeltaConfig::default()
            ),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            compute_frame_delta(
                &buf,
                &buf,
                32,
                0,
                PixelFormat::Rgb8,
                FrameDeltaConfig::default()
            ),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            compute_frame_delta(
                &buf,
                &buf,
                32,
                32,
                PixelFormat::Rgb8,
                FrameDeltaConfig {
                    tile_size: 0,
                    channel_threshold: 4,
                }
            ),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            compute_frame_delta(
                &buf[..10],
                &buf,
                32,
                32,
                PixelFormat::Rgb8,
                FrameDeltaConfig::default()
            ),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            compute_frame_delta(
                &buf,
                &buf[..10],
                32,
                32,
                PixelFormat::Rgb8,
                FrameDeltaConfig::default()
            ),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn rgba8_ignores_alpha_channel_differences() {
        let prev = make_frame(64, 64, PixelFormat::Rgba8, 40);
        let mut curr = prev.clone();
        // Mutate alpha bytes across the entire frame well beyond threshold.
        for px in curr.chunks_exact_mut(4) {
            px[3] = 255;
        }

        let delta = compute_frame_delta(
            &prev,
            &curr,
            64,
            64,
            PixelFormat::Rgba8,
            FrameDeltaConfig::default(),
        )
        .expect("delta succeeds");

        assert!(delta.unchanged);
        assert_eq!(delta.changed_tiles, 0);
        assert_eq!(delta.total_tiles, 4);
        assert!(delta.dirty_rects.is_empty());

        // Now change a single RGB channel above threshold and verify detection.
        set_pixel(&mut curr, 64, PixelFormat::Rgba8, 10, 10, [100, 40, 40]);
        let delta2 = compute_frame_delta(
            &prev,
            &curr,
            64,
            64,
            PixelFormat::Rgba8,
            FrameDeltaConfig::default(),
        )
        .expect("delta succeeds");
        assert!(!delta2.unchanged);
        assert_eq!(delta2.changed_tiles, 1);
    }

    #[test]
    fn overflow_dimensions_return_invalid_input() {
        assert!(matches!(
            compute_frame_delta(
                &[],
                &[],
                u32::MAX,
                u32::MAX,
                PixelFormat::Rgba8,
                FrameDeltaConfig::default()
            ),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn hash_frame_is_deterministic_and_sensitive() {
        let a = b"frame-payload-1";
        let b = b"frame-payload-2";
        assert_eq!(hash_frame(a), hash_frame(a));
        assert_ne!(hash_frame(a), hash_frame(b));
    }
}
