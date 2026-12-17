//! Tile-based frame delta computation and fast frame hashing.

use serde::{Deserialize, Serialize};

use crate::error::{CuError, CuResult};
use crate::types::{RawFrame, Rect};

const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const HASH_MIX_MUL: u64 = 0x9e37_79b9_7f4a_7c15;

/// Horizontal sample resolution of [`LumaGrid`].
pub const LUMA_GRID_WIDTH: usize = 256;

/// Vertical sample resolution of [`LumaGrid`].
pub const LUMA_GRID_HEIGHT: usize = 160;

/// Default per-sample luma threshold used for fast unchanged-frame rejection.
pub const DEFAULT_LUMA_THRESHOLD: u8 = 6;

/// Raw pixel layout of an uncompressed frame buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PixelFormat {
    /// 24-bit packed red, green, blue bytes per pixel.
    Rgb8,
    /// 32-bit packed red, green, blue, alpha bytes per pixel.
    Rgba8,
    /// 32-bit packed blue, green, red, alpha bytes per pixel.
    Bgra8,
}

impl PixelFormat {
    /// Returns the number of bytes per pixel for this format.
    #[must_use]
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb8 => 3,
            Self::Rgba8 | Self::Bgra8 => 4,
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

/// Tuning parameters for [`verify_patch`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PatchVerifyConfig {
    /// Half-width/half-height of the square patch centered at `(center_x, center_y)`.
    pub radius_px: u32,
    /// Maximum per-channel RGB absolute difference treated as unchanged noise.
    pub channel_tolerance: u8,
    /// Maximum fraction of sampled pixels allowed to exceed `channel_tolerance`
    /// while still considering the patch `unchanged`.
    pub max_changed_ratio: f32,
}

impl Default for PatchVerifyConfig {
    fn default() -> Self {
        Self {
            radius_px: 24,
            channel_tolerance: 12,
            max_changed_ratio: 0.08,
        }
    }
}

/// Result of comparing a local patch between two [`RawFrame`] captures.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatchVerifyResult {
    /// `true` when `changed_ratio <= config.max_changed_ratio`.
    pub unchanged: bool,
    /// Mean per-channel RGB absolute difference across `sampled_pixels * 3`.
    pub mean_abs_diff: f32,
    /// Fraction of sampled pixels where any RGB channel differed by more than
    /// `config.channel_tolerance`.
    pub changed_ratio: f32,
    /// Maximum per-channel RGB absolute difference observed within the patch.
    pub max_delta: u8,
    /// Number of pixels evaluated in `region`.
    pub sampled_pixels: usize,
    /// Clamped pixel rectangle evaluated by [`verify_patch`].
    pub region: Rect,
}

#[inline]
fn read_rgb_pixel(row: &[u8], pixel_offset: usize, format: PixelFormat) -> (u8, u8, u8) {
    match format {
        PixelFormat::Rgb8 => (
            row[pixel_offset],
            row[pixel_offset + 1],
            row[pixel_offset + 2],
        ),
        PixelFormat::Rgba8 => (
            row[pixel_offset],
            row[pixel_offset + 1],
            row[pixel_offset + 2],
        ),
        PixelFormat::Bgra8 => (
            row[pixel_offset + 2],
            row[pixel_offset + 1],
            row[pixel_offset],
        ),
    }
}

/// Verifies whether a local square patch around `(center_x, center_y)` remained
/// visually unchanged between `frame_a` and `frame_b`.
///
/// Supports mixed [`PixelFormat`] pairs without allocating an intermediate
/// full-frame buffer and ignores the alpha channel.
///
/// # Errors
///
/// Returns [`CuError::InvalidInput`] if either frame fails buffer validation or
/// if `(center_x, center_y)` lies outside `frame_a`'s dimensions.
pub fn verify_patch(
    frame_a: &RawFrame,
    frame_b: &RawFrame,
    center_x: u32,
    center_y: u32,
    config: PatchVerifyConfig,
) -> CuResult<PatchVerifyResult> {
    let (stride_a, _) = validate_raw_buffer(
        &frame_a.bytes,
        frame_a.width,
        frame_a.height,
        frame_a.format,
    )?;
    let (stride_b, _) = validate_raw_buffer(
        &frame_b.bytes,
        frame_b.width,
        frame_b.height,
        frame_b.format,
    )?;

    if center_x >= frame_a.width || center_y >= frame_a.height {
        return Err(CuError::InvalidInput(format!(
            "patch center ({center_x}, {center_y}) out of bounds for {}x{} frame",
            frame_a.width, frame_a.height
        )));
    }

    if frame_a.width != frame_b.width || frame_a.height != frame_b.height {
        return Ok(PatchVerifyResult {
            unchanged: false,
            mean_abs_diff: 255.0,
            changed_ratio: 1.0,
            max_delta: 255,
            sampled_pixels: 0,
            region: Rect {
                x: 0,
                y: 0,
                width: frame_a.width,
                height: frame_a.height,
            },
        });
    }

    let x0 = center_x.saturating_sub(config.radius_px);
    let y0 = center_y.saturating_sub(config.radius_px);
    let x1 = center_x
        .saturating_add(config.radius_px)
        .min(frame_a.width - 1);
    let y1 = center_y
        .saturating_add(config.radius_px)
        .min(frame_a.height - 1);

    let region = Rect {
        x: i32::try_from(x0).unwrap_or(i32::MAX),
        y: i32::try_from(y0).unwrap_or(i32::MAX),
        width: x1 - x0 + 1,
        height: y1 - y0 + 1,
    };

    let bpp_a = frame_a.format.bytes_per_pixel();
    let bpp_b = frame_b.format.bytes_per_pixel();
    let mut total_abs_diff: u64 = 0;
    let mut changed_pixels: usize = 0;
    let mut sampled_pixels: usize = 0;
    let mut max_delta: u8 = 0;

    for y in y0..=y1 {
        let row_a_start = (y as usize) * stride_a;
        let row_b_start = (y as usize) * stride_b;
        let row_a = &frame_a.bytes[row_a_start..row_a_start + stride_a];
        let row_b = &frame_b.bytes[row_b_start..row_b_start + stride_b];

        for x in x0..=x1 {
            let off_a = (x as usize) * bpp_a;
            let off_b = (x as usize) * bpp_b;
            let (ra, ga, ba) = read_rgb_pixel(row_a, off_a, frame_a.format);
            let (rb, gb, bb) = read_rgb_pixel(row_b, off_b, frame_b.format);

            let dr = ra.abs_diff(rb);
            let dg = ga.abs_diff(gb);
            let db = ba.abs_diff(bb);
            let px_max = dr.max(dg).max(db);
            max_delta = max_delta.max(px_max);
            total_abs_diff += u64::from(dr) + u64::from(dg) + u64::from(db);
            if px_max > config.channel_tolerance {
                changed_pixels += 1;
            }
            sampled_pixels += 1;
        }
    }

    let mean_abs_diff = total_abs_diff as f32 / (sampled_pixels * 3) as f32;
    let changed_ratio = changed_pixels as f32 / sampled_pixels as f32;
    let unchanged = changed_ratio <= config.max_changed_ratio;

    Ok(PatchVerifyResult {
        unchanged,
        mean_abs_diff,
        changed_ratio,
        max_delta,
        sampled_pixels,
        region,
    })
}

#[inline]
fn mix_word(hash: u64, word: u64) -> u64 {
    let h = (hash ^ word).wrapping_mul(HASH_MIX_MUL);
    h ^ (h >> 32)
}

/// Computes a fast 64-bit chunked hash of an arbitrary byte slice.
#[must_use]
pub fn hash_frame(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS ^ (bytes.len() as u64);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        hash = mix_word(hash, word);
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        hash = mix_word(hash, u64::from_le_bytes(tail));
    }
    hash
}

/// Converts raw pixel data in `fmt` to tightly packed 24-bit `Rgb8` and
/// computes its [`hash_frame`]-equivalent 64-bit hash in a single pass.
#[must_use]
pub fn convert_and_hash_rgb8(data: &[u8], fmt: PixelFormat) -> (Vec<u8>, u64) {
    match fmt {
        PixelFormat::Rgb8 => {
            let rgb = data.to_vec();
            let hash = hash_frame(&rgb);
            (rgb, hash)
        }
        PixelFormat::Rgba8 | PixelFormat::Bgra8 => {
            let pixels = data.len() / 4;
            let rgb_len = pixels * 3;
            let mut rgb = Vec::with_capacity(rgb_len);
            let mut hash = FNV1A_OFFSET_BASIS ^ (rgb_len as u64);
            let mut stage = [0u8; 8];
            let mut stage_len = 0usize;

            let (pixels_4, _) = data.as_chunks::<4>();
            for &[c0, c1, c2, _] in pixels_4 {
                let (r, g, b) = match fmt {
                    PixelFormat::Rgba8 => (c0, c1, c2),
                    PixelFormat::Bgra8 => (c2, c1, c0),
                    PixelFormat::Rgb8 => unreachable!(),
                };
                rgb.push(r);
                rgb.push(g);
                rgb.push(b);

                for byte in [r, g, b] {
                    stage[stage_len] = byte;
                    stage_len += 1;
                    if stage_len == 8 {
                        hash = mix_word(hash, u64::from_le_bytes(stage));
                        stage_len = 0;
                    }
                }
            }

            if stage_len > 0 {
                stage[stage_len..].fill(0);
                hash = mix_word(hash, u64::from_le_bytes(stage));
            }

            (rgb, hash)
        }
    }
}

/// Computes a tile-grid delta between `prev` and `curr` raw pixel buffers.
///
/// Adjacent dirty tiles are coalesced horizontally per row and then
/// vertically into maximal [`DirtyRect`] regions. For [`PixelFormat::Rgba8`]
/// and [`PixelFormat::Bgra8`], only the RGB channels are compared against
/// `config.channel_threshold`; the alpha channel is ignored.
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
                    PixelFormat::Rgba8 | PixelFormat::Bgra8 => p_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(c_row.as_chunks::<4>().0.iter())
                        .any(|([pr, pg, pb, _], [cr, cg, cb, _])| {
                            pr.abs_diff(*cr) > threshold
                                || pg.abs_diff(*cg) > threshold
                                || pb.abs_diff(*cb) > threshold
                        }),
                }
            });
        if dirty {
            return true;
        }
    }
    false
}

fn validate_raw_buffer(
    bytes: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
) -> CuResult<(usize, usize)> {
    if width == 0 || height == 0 {
        return Err(CuError::InvalidInput(
            "frame width and height must be non-zero".to_string(),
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
    if bytes.len() != expected_len {
        return Err(CuError::InvalidInput(format!(
            "buffer length mismatch: expected {expected_len}, got {}",
            bytes.len()
        )));
    }
    Ok((row_stride, w_usize.saturating_mul(h_usize)))
}

/// Converts a raw pixel buffer in `format` to tightly packed 24-bit `Rgb8`.
///
/// # Errors
///
/// Returns [`CuError::InvalidInput`] if `width` or `height` is zero, if the
/// buffer size overflows `usize`, or if `bytes.len()` does not match
/// `width * height * format.bytes_per_pixel()`.
pub fn convert_to_rgb8(
    bytes: &[u8],
    width: u32,
    height: u32,
    format: PixelFormat,
) -> CuResult<Vec<u8>> {
    let (_row_stride, pixel_count) = validate_raw_buffer(bytes, width, height, format)?;
    match format {
        PixelFormat::Rgb8 => Ok(bytes.to_vec()),
        PixelFormat::Rgba8 => {
            let out_len = pixel_count.checked_mul(3).ok_or_else(|| {
                CuError::InvalidInput("RGB8 output size overflows usize".to_string())
            })?;
            let mut out = Vec::with_capacity(out_len);
            for &[r, g, b, _] in bytes.as_chunks::<4>().0 {
                out.extend_from_slice(&[r, g, b]);
            }
            Ok(out)
        }
        PixelFormat::Bgra8 => {
            let out_len = pixel_count.checked_mul(3).ok_or_else(|| {
                CuError::InvalidInput("RGB8 output size overflows usize".to_string())
            })?;
            let mut out = Vec::with_capacity(out_len);
            for &[b, g, r, _] in bytes.as_chunks::<4>().0 {
                out.extend_from_slice(&[r, g, b]);
            }
            Ok(out)
        }
    }
}

/// Downsampled `256x160` BT.601 luma grid for fast frame change detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LumaGrid {
    data: Vec<u8>,
}

impl LumaGrid {
    /// Samples a `256x160` BT.601 luma grid from a raw pixel buffer.
    ///
    /// # Errors
    ///
    /// Returns [`CuError::InvalidInput`] if `width` or `height` is zero, if the
    /// buffer size overflows `usize`, or if `bytes.len()` does not match
    /// `width * height * format.bytes_per_pixel()`.
    pub fn from_raw(bytes: &[u8], width: u32, height: u32, format: PixelFormat) -> CuResult<Self> {
        let (row_stride, _pixel_count) = validate_raw_buffer(bytes, width, height, format)?;
        let bpp = format.bytes_per_pixel();
        let mut x_offsets = [0usize; LUMA_GRID_WIDTH];
        for (gx, slot) in x_offsets.iter_mut().enumerate() {
            let src_x = ((gx as u64 * u64::from(width)) / LUMA_GRID_WIDTH as u64) as usize;
            *slot = src_x.saturating_mul(bpp);
        }

        let mut data = Vec::with_capacity(LUMA_GRID_WIDTH * LUMA_GRID_HEIGHT);

        for gy in 0..LUMA_GRID_HEIGHT {
            let src_y = ((gy as u64 * u64::from(height)) / LUMA_GRID_HEIGHT as u64) as usize;
            let row_offset = src_y.saturating_mul(row_stride);
            let row = row_offset
                .checked_add(row_stride)
                .and_then(|end| bytes.get(row_offset..end))
                .ok_or_else(|| {
                    CuError::InvalidInput("sampled row offset out of bounds".to_string())
                })?;

            for &x_off in &x_offsets {
                let pixel = x_off.checked_add(bpp).and_then(|end| row.get(x_off..end));
                let (r, g, b) = match (format, pixel) {
                    (PixelFormat::Rgb8, Some([r, g, b]))
                    | (PixelFormat::Rgba8, Some([r, g, b, _])) => (*r, *g, *b),
                    (PixelFormat::Bgra8, Some([b, g, r, _])) => (*r, *g, *b),
                    _ => {
                        return Err(CuError::InvalidInput(
                            "sampled pixel offset out of bounds".to_string(),
                        ));
                    }
                };
                let luma =
                    ((77 * u16::from(r) + 150 * u16::from(g) + 29 * u16::from(b)) >> 8) as u8;
                data.push(luma);
            }
        }

        Ok(Self { data })
    }

    /// Returns the flat row-major luma samples (`LUMA_GRID_WIDTH * LUMA_GRID_HEIGHT`).
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Returns the maximum per-sample absolute luma difference between `self` and `other`.
    #[must_use]
    pub fn max_abs_diff(&self, other: &Self) -> u8 {
        self.data
            .iter()
            .zip(other.data.iter())
            .fold(0u8, |acc, (&a, &b)| acc.max(a.abs_diff(b)))
    }

    /// Returns the bounding [`DirtyRect`] in frame coordinates where `self` and
    /// `other` differ by more than `threshold`, or `None` if unchanged.
    #[must_use]
    pub fn diff_rect(
        &self,
        other: &Self,
        threshold: u8,
        frame_width: u32,
        frame_height: u32,
    ) -> Option<DirtyRect> {
        if frame_width == 0 || frame_height == 0 || self.data == other.data {
            return None;
        }

        let mut min_gx = usize::MAX;
        let mut max_gx = 0usize;
        let mut min_gy = usize::MAX;
        let mut max_gy = 0usize;
        let mut any_dirty = false;

        for (idx, (&a, &b)) in self.data.iter().zip(other.data.iter()).enumerate() {
            if a.abs_diff(b) > threshold {
                let gx = idx % LUMA_GRID_WIDTH;
                let gy = idx / LUMA_GRID_WIDTH;
                min_gx = min_gx.min(gx);
                max_gx = max_gx.max(gx);
                min_gy = min_gy.min(gy);
                max_gy = max_gy.max(gy);
                any_dirty = true;
            }
        }

        if !any_dirty {
            return None;
        }

        let x0 = ((min_gx as u64 * u64::from(frame_width)) / LUMA_GRID_WIDTH as u64) as u32;
        let y0 = ((min_gy as u64 * u64::from(frame_height)) / LUMA_GRID_HEIGHT as u64) as u32;
        let x1 = (((max_gx + 1) as u64 * u64::from(frame_width)).div_ceil(LUMA_GRID_WIDTH as u64))
            as u32;
        let y1 = (((max_gy + 1) as u64 * u64::from(frame_height)).div_ceil(LUMA_GRID_HEIGHT as u64))
            as u32;

        let x = x0.min(frame_width.saturating_sub(1));
        let y = y0.min(frame_height.saturating_sub(1));
        let x1 = x1.clamp(x.saturating_add(1), frame_width);
        let y1 = y1.clamp(y.saturating_add(1), frame_height);

        Some(DirtyRect {
            x,
            y,
            width: x1.saturating_sub(x),
            height: y1.saturating_sub(y),
        })
    }

    /// Computes a quantized 64-bit structural hash of the luma grid, excluding top/bottom
    /// chrome bands (`exclude_top_pct`, `exclude_bottom_pct` in `0.0..=1.0`) and pooling
    /// 4x4 cell blocks by median before quantizing by `quant_step` (clamped to `>= 1`).
    ///
    /// Sensitivity bound: an edit smaller than >50% of a 4x4 block (<9 of 16 samples,
    /// roughly <30x27px on 1920x1080) does not shift that block's median; real UI edits
    /// (dialogs, typed words, scrolled content, highlighted panels) modify >=9 samples in
    /// one or more 4x4 blocks and immediately change the hash.
    #[must_use]
    pub fn structural_hash(
        &self,
        exclude_top_pct: f32,
        exclude_bottom_pct: f32,
        quant_step: u8,
    ) -> u64 {
        let top = if exclude_top_pct.is_finite() {
            exclude_top_pct.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let bottom = if exclude_bottom_pct.is_finite() {
            exclude_bottom_pct.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let row_start = ((LUMA_GRID_HEIGHT as f32) * top).ceil() as usize;
        let row_end =
            LUMA_GRID_HEIGHT.saturating_sub(((LUMA_GRID_HEIGHT as f32) * bottom).ceil() as usize);
        let blk_y_start = row_start.div_ceil(4);
        let blk_y_end = row_end / 4;
        let step = u16::from(quant_step.max(1));

        let mut hash = FNV1A_OFFSET_BASIS;
        for blk_y in blk_y_start..blk_y_end {
            let y0 = blk_y * 4;
            for blk_x in 0..(LUMA_GRID_WIDTH / 4) {
                let x0 = blk_x * 4;
                let mut buf = [0u8; 16];
                for dy in 0..4 {
                    let row = (y0 + dy) * LUMA_GRID_WIDTH + x0;
                    buf[dy * 4..dy * 4 + 4].copy_from_slice(&self.data[row..row + 4]);
                }
                buf.sort_unstable();
                let q = ((u16::from(buf[8]) + step / 2) / step) as u8;
                hash ^= u64::from(q);
                hash = hash.wrapping_mul(HASH_MIX_MUL);
            }
        }
        hash
    }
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
        for px in curr.as_chunks_mut::<4>().0 {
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

    #[test]
    fn bgra8_bytes_per_pixel_and_delta_ignores_alpha() {
        assert_eq!(PixelFormat::Bgra8.bytes_per_pixel(), 4);
        let prev = make_frame(64, 64, PixelFormat::Bgra8, 30);
        let mut curr = prev.clone();
        for px in curr.as_chunks_mut::<4>().0 {
            px[3] = 250;
        }
        let delta = compute_frame_delta(
            &prev,
            &curr,
            64,
            64,
            PixelFormat::Bgra8,
            FrameDeltaConfig::default(),
        )
        .expect("bgra8 delta");
        assert!(delta.unchanged);

        set_pixel(&mut curr, 64, PixelFormat::Bgra8, 5, 5, [120, 30, 30]);
        let delta2 = compute_frame_delta(
            &prev,
            &curr,
            64,
            64,
            PixelFormat::Bgra8,
            FrameDeltaConfig::default(),
        )
        .expect("bgra8 delta2");
        assert!(!delta2.unchanged);
        assert_eq!(delta2.changed_tiles, 1);
    }

    #[test]
    fn convert_to_rgb8_handles_all_formats_and_validates_len() {
        let rgb = vec![10, 20, 30, 40, 50, 60];
        assert_eq!(
            convert_to_rgb8(&rgb, 2, 1, PixelFormat::Rgb8).expect("rgb8"),
            rgb
        );

        let rgba = vec![10, 20, 30, 255, 40, 50, 60, 0];
        assert_eq!(
            convert_to_rgb8(&rgba, 2, 1, PixelFormat::Rgba8).expect("rgba8"),
            rgb
        );

        let bgra = vec![30, 20, 10, 255, 60, 50, 40, 0];
        assert_eq!(
            convert_to_rgb8(&bgra, 2, 1, PixelFormat::Bgra8).expect("bgra8"),
            rgb
        );

        assert!(matches!(
            convert_to_rgb8(&bgra[..4], 2, 1, PixelFormat::Bgra8),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            convert_to_rgb8(&[], 0, 1, PixelFormat::Rgb8),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn luma_grid_from_raw_handles_normal_small_and_zero_dims() {
        let normal = make_frame(512, 320, PixelFormat::Bgra8, 100);
        let grid = LumaGrid::from_raw(&normal, 512, 320, PixelFormat::Bgra8).expect("normal grid");
        assert_eq!(grid.data().len(), LUMA_GRID_WIDTH * LUMA_GRID_HEIGHT);
        assert!(grid.data().iter().all(|&v| v == 100));

        // Small frame (<256x160) must sample safely without out-of-bounds.
        let small = make_frame(32, 20, PixelFormat::Rgb8, 80);
        let small_grid = LumaGrid::from_raw(&small, 32, 20, PixelFormat::Rgb8).expect("small grid");
        assert_eq!(small_grid.data().len(), LUMA_GRID_WIDTH * LUMA_GRID_HEIGHT);
        assert!(small_grid.data().iter().all(|&v| v == 80));

        assert!(matches!(
            LumaGrid::from_raw(&[], 0, 100, PixelFormat::Rgb8),
            Err(CuError::InvalidInput(_))
        ));
        assert!(matches!(
            LumaGrid::from_raw(&[], 100, 0, PixelFormat::Rgb8),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn luma_grid_diff_rect_detects_changes_and_ignores_unchanged() {
        let prev_buf = make_frame(256, 160, PixelFormat::Rgb8, 40);
        let mut curr_buf = prev_buf.clone();
        let prev_grid = LumaGrid::from_raw(&prev_buf, 256, 160, PixelFormat::Rgb8).expect("prev");
        let same_grid = LumaGrid::from_raw(&curr_buf, 256, 160, PixelFormat::Rgb8).expect("same");

        assert_eq!(
            prev_grid.diff_rect(&same_grid, DEFAULT_LUMA_THRESHOLD, 256, 160),
            None
        );

        for y in 40..50 {
            for x in 100..120 {
                set_pixel(&mut curr_buf, 256, PixelFormat::Rgb8, x, y, [220, 220, 220]);
            }
        }
        let curr_grid = LumaGrid::from_raw(&curr_buf, 256, 160, PixelFormat::Rgb8).expect("curr");
        let rect = prev_grid
            .diff_rect(&curr_grid, DEFAULT_LUMA_THRESHOLD, 256, 160)
            .expect("dirty rect");
        assert_eq!(
            rect,
            DirtyRect {
                x: 100,
                y: 40,
                width: 20,
                height: 10,
            }
        );
    }

    #[test]
    fn convert_and_hash_rgb8_matches_hash_frame() {
        for pixels in [0usize, 1, 2, 3, 5, 8, 11, 64] {
            let rgba: Vec<u8> = (0..pixels * 4)
                .map(|i| (i as u8).wrapping_mul(31))
                .collect();
            let (rgb_from_rgba, hash_rgba) = convert_and_hash_rgb8(&rgba, PixelFormat::Rgba8);
            assert_eq!(hash_rgba, hash_frame(&rgb_from_rgba));

            let (rgb_from_bgra, hash_bgra) = convert_and_hash_rgb8(&rgba, PixelFormat::Bgra8);
            assert_eq!(hash_bgra, hash_frame(&rgb_from_bgra));

            let (rgb_from_rgb, hash_rgb) = convert_and_hash_rgb8(&rgb_from_rgba, PixelFormat::Rgb8);
            assert_eq!(rgb_from_rgb, rgb_from_rgba);
            assert_eq!(hash_rgb, hash_rgba);
        }
    }

    fn make_raw_frame(width: u32, height: u32, format: PixelFormat, fill: [u8; 4]) -> RawFrame {
        let bpp = format.bytes_per_pixel();
        let mut bytes = Vec::with_capacity(width as usize * height as usize * bpp);
        for _ in 0..(width as usize * height as usize) {
            match format {
                PixelFormat::Rgb8 => bytes.extend_from_slice(&[fill[0], fill[1], fill[2]]),
                PixelFormat::Rgba8 => {
                    bytes.extend_from_slice(&[fill[0], fill[1], fill[2], fill[3]])
                }
                PixelFormat::Bgra8 => {
                    bytes.extend_from_slice(&[fill[2], fill[1], fill[0], fill[3]])
                }
            }
        }
        RawFrame {
            width,
            height,
            format,
            bytes,
            display: None,
        }
    }

    #[test]
    fn verify_patch_handles_mixed_formats_and_ignores_alpha() {
        let frame_a = make_raw_frame(64, 64, PixelFormat::Rgb8, [100, 120, 140, 255]);
        let frame_b = make_raw_frame(64, 64, PixelFormat::Bgra8, [100, 120, 140, 10]);

        let res = verify_patch(&frame_a, &frame_b, 32, 32, PatchVerifyConfig::default())
            .expect("verify_patch mixed");
        assert!(res.unchanged);
        assert_eq!(res.max_delta, 0);
        assert_eq!(res.mean_abs_diff, 0.0);
        assert_eq!(res.changed_ratio, 0.0);
        assert_eq!(res.sampled_pixels, 49 * 49);
        assert_eq!(
            res.region,
            Rect {
                x: 8,
                y: 8,
                width: 49,
                height: 49,
            }
        );

        let frame_c = make_raw_frame(64, 64, PixelFormat::Rgba8, [100, 120, 140, 0]);
        let res2 = verify_patch(&frame_b, &frame_c, 0, 0, PatchVerifyConfig::default())
            .expect("verify_patch corner clamp");
        assert!(res2.unchanged);
        assert_eq!(res2.sampled_pixels, 25 * 25);
        assert_eq!(
            res2.region,
            Rect {
                x: 0,
                y: 0,
                width: 25,
                height: 25,
            }
        );
    }

    #[test]
    fn verify_patch_detects_local_change_and_rejects_bad_center_or_dims() {
        let frame_a = make_raw_frame(32, 32, PixelFormat::Rgba8, [20, 20, 20, 255]);
        let mut frame_b = make_raw_frame(32, 32, PixelFormat::Bgra8, [20, 20, 20, 255]);
        // Mutate a 3x3 patch around (10, 10) in Bgra8 layout -> B=20, G=20, R=220, A=255
        for y in 9..=11 {
            for x in 9..=11 {
                let idx = (y * 32 + x) * 4;
                frame_b.bytes[idx] = 20;
                frame_b.bytes[idx + 1] = 20;
                frame_b.bytes[idx + 2] = 220;
            }
        }

        let cfg = PatchVerifyConfig {
            radius_px: 2,
            channel_tolerance: 12,
            max_changed_ratio: 0.08,
        };
        let changed = verify_patch(&frame_a, &frame_b, 10, 10, cfg).expect("changed patch");
        assert!(!changed.unchanged);
        assert_eq!(changed.sampled_pixels, 25);
        assert_eq!(changed.max_delta, 200);
        assert!((changed.changed_ratio - (9.0 / 25.0)).abs() < 1e-6);
        let expected_mean = (9.0 * 200.0) / (25.0 * 3.0);
        assert!((changed.mean_abs_diff - expected_mean).abs() < 1e-5);

        // Far patch outside the mutated 3x3 remains unchanged
        let far = verify_patch(&frame_a, &frame_b, 28, 28, cfg).expect("far patch");
        assert!(far.unchanged);
        assert_eq!(far.max_delta, 0);

        // Dimension mismatch returns Ok with unchanged=false
        let smaller = make_raw_frame(16, 16, PixelFormat::Rgb8, [20, 20, 20, 255]);
        let mismatch = verify_patch(&frame_a, &smaller, 5, 5, cfg).expect("dim mismatch");
        assert!(!mismatch.unchanged);
        assert_eq!(mismatch.sampled_pixels, 0);
        assert_eq!(mismatch.max_delta, 255);
        assert_eq!(mismatch.changed_ratio, 1.0);
        assert_eq!(
            mismatch.region,
            Rect {
                x: 0,
                y: 0,
                width: 32,
                height: 32,
            }
        );

        // Out-of-bounds center returns Err(InvalidInput)
        assert!(matches!(
            verify_patch(&frame_a, &frame_b, 32, 10, cfg),
            Err(CuError::InvalidInput(_))
        ));
    }

    #[test]
    fn luma_grid_max_abs_diff_reports_peak_delta() {
        let a_buf = make_frame(256, 160, PixelFormat::Rgb8, 50);
        let mut b_buf = a_buf.clone();
        set_pixel(&mut b_buf, 256, PixelFormat::Rgb8, 10, 10, [70, 70, 70]);
        let a = LumaGrid::from_raw(&a_buf, 256, 160, PixelFormat::Rgb8).expect("a");
        let b = LumaGrid::from_raw(&b_buf, 256, 160, PixelFormat::Rgb8).expect("b");
        assert_eq!(a.max_abs_diff(&a), 0);
        assert_eq!(a.max_abs_diff(&b), 20);
    }

    #[test]
    fn structural_hash_ignores_top_and_bottom_chrome_bands() {
        let a_buf = make_frame(256, 160, PixelFormat::Rgb8, 128);
        let mut b_buf = a_buf.clone();
        // Mutate top 6% (rows 0..10) and bottom 6% (rows 150..160).
        for y in (0..10).chain(150..160) {
            for x in 0..256 {
                set_pixel(&mut b_buf, 256, PixelFormat::Rgb8, x, y, [255, 0, 0]);
            }
        }
        let a = LumaGrid::from_raw(&a_buf, 256, 160, PixelFormat::Rgb8).expect("a");
        let b = LumaGrid::from_raw(&b_buf, 256, 160, PixelFormat::Rgb8).expect("b");
        assert_eq!(
            a.structural_hash(0.06, 0.06, 16),
            b.structural_hash(0.06, 0.06, 16)
        );
    }

    #[test]
    fn structural_hash_ignores_one_pixel_caret_blink() {
        let a_buf = make_frame(256, 160, PixelFormat::Rgb8, 240);
        let mut b_buf = a_buf.clone();
        // 1-pixel wide, 3-pixel tall caret in the center.
        for y in 80..83 {
            set_pixel(&mut b_buf, 256, PixelFormat::Rgb8, 128, y, [0, 0, 0]);
        }
        let a = LumaGrid::from_raw(&a_buf, 256, 160, PixelFormat::Rgb8).expect("a");
        let b = LumaGrid::from_raw(&b_buf, 256, 160, PixelFormat::Rgb8).expect("b");
        assert_eq!(
            a.structural_hash(0.06, 0.06, 16),
            b.structural_hash(0.06, 0.06, 16)
        );
    }

    #[test]
    fn structural_hash_ignores_plus_minus_two_luma_jitter_around_128_and_240() {
        for base in [128u8, 240u8] {
            let a_buf = make_frame(256, 160, PixelFormat::Rgb8, base);
            let b_buf = make_frame(256, 160, PixelFormat::Rgb8, base - 2);
            let c_buf = make_frame(256, 160, PixelFormat::Rgb8, base + 2);
            let a = LumaGrid::from_raw(&a_buf, 256, 160, PixelFormat::Rgb8).expect("a");
            let b = LumaGrid::from_raw(&b_buf, 256, 160, PixelFormat::Rgb8).expect("b");
            let c = LumaGrid::from_raw(&c_buf, 256, 160, PixelFormat::Rgb8).expect("c");
            assert_eq!(
                a.structural_hash(0.06, 0.06, 16),
                b.structural_hash(0.06, 0.06, 16)
            );
            assert_eq!(
                a.structural_hash(0.06, 0.06, 16),
                c.structural_hash(0.06, 0.06, 16)
            );
        }
    }

    #[test]
    fn structural_hash_detects_real_32x32_ui_edit() {
        let a_buf = make_frame(256, 160, PixelFormat::Rgb8, 240);
        let mut b_buf = a_buf.clone();
        for y in 64..96 {
            for x in 64..96 {
                set_pixel(&mut b_buf, 256, PixelFormat::Rgb8, x, y, [32, 32, 32]);
            }
        }
        let a = LumaGrid::from_raw(&a_buf, 256, 160, PixelFormat::Rgb8).expect("a");
        let b = LumaGrid::from_raw(&b_buf, 256, 160, PixelFormat::Rgb8).expect("b");
        assert_ne!(
            a.structural_hash(0.06, 0.06, 16),
            b.structural_hash(0.06, 0.06, 16)
        );
    }

    #[test]
    fn structural_hash_handles_edge_inputs_without_panic() {
        let buf = make_frame(256, 160, PixelFormat::Rgb8, 100);
        let grid = LumaGrid::from_raw(&buf, 256, 160, PixelFormat::Rgb8).expect("grid");
        let _ = grid.structural_hash(0.0, 0.0, 0);
        let _ = grid.structural_hash(1.0, 1.0, 0);
        let _ = grid.structural_hash(f32::NAN, -1.0, 16);
    }
}
