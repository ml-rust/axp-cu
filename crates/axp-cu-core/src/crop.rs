//! Lossless ROI cropping and optional 28 px bitmap coordinate ruler gutter.

use std::borrow::Cow;

use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder as _};

use crate::frame_delta::{PixelFormat, convert_to_rgb8};
use crate::types::{CoordSpace, DisplayGeometry, RawFrame, Rect};

/// Width and height (in pixels) of the outer coordinate ruler gutter when `grid = true`.
pub const GUTTER_PX: u32 = 28;

/// Output encoding format for ROI crops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropFormat {
    /// Lossless PNG encoded with fast zlib compression and Sub filter.
    Png,
    /// Lossy JPEG encoded with quality clamped to `1..=100`.
    Jpeg { quality: u8 },
}

impl CropFormat {
    /// Parses `"png"`, `"jpeg"`, or `"jpg"` (case-insensitive).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "png" => Ok(Self::Png),
            "jpeg" | "jpg" => Ok(Self::Jpeg { quality: 85 }),
            other => Err(format!(
                "unsupported crop format `{other}`; expected `png` or `jpeg`"
            )),
        }
    }

    /// MIME type string for this format.
    #[must_use]
    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg { .. } => "image/jpeg",
        }
    }
}

/// Parameters describing a region-of-interest crop request.
#[derive(Debug, Clone, Copy)]
pub struct CropRequest {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub coord_space: CoordSpace,
    pub img_dims: Option<(u32, u32)>,
    pub grid: bool,
    pub format: CropFormat,
}

/// Encoded ROI crop result with exact clamped coordinates and gutter metadata.
#[derive(Debug, Clone)]
pub struct CropResult {
    pub bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub gutter_px: u32,
    pub coord_space: CoordSpace,
    pub crop_origin: (f64, f64),
    pub logical_rect: Rect,
    pub physical_rect: Rect,
}

/// Error returned when crop parameters are invalid or encoding fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CropError {
    InvalidParams(String),
    EncodeFailed(String),
}

impl std::fmt::Display for CropError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams(msg) | Self::EncodeFailed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for CropError {}

fn rgb_bytes_for_frame(frame: &RawFrame) -> Result<Cow<'_, [u8]>, CropError> {
    if frame.format == PixelFormat::Rgb8 {
        Ok(Cow::Borrowed(&frame.bytes))
    } else {
        convert_to_rgb8(&frame.bytes, frame.width, frame.height, frame.format)
            .map(Cow::Owned)
            .map_err(|e| CropError::InvalidParams(e.to_string()))
    }
}

/// Crops a region of interest from `frame`, optionally prepending a 28 px high-contrast
/// coordinate ruler gutter on the top and left edges (zero target occlusion).
pub fn crop_frame(frame: &RawFrame, req: CropRequest) -> Result<CropResult, CropError> {
    let rgb = rgb_bytes_for_frame(frame)?;
    crop_rgb_frame(&rgb, frame.width, frame.height, frame.display, req)
}

/// Crops a region of interest from a packed `Rgb8` buffer, optionally prepending a 28 px
/// high-contrast coordinate ruler gutter on the top and left edges (zero target occlusion).
pub fn crop_rgb_frame(
    rgb: &[u8],
    width: u32,
    height: u32,
    display: Option<DisplayGeometry>,
    req: CropRequest,
) -> Result<CropResult, CropError> {
    if !req.x.is_finite() || !req.y.is_finite() || !req.w.is_finite() || !req.h.is_finite() {
        return Err(CropError::InvalidParams(
            "crop coordinates and dimensions must be finite numbers".to_string(),
        ));
    }
    if req.w <= 0.0 || req.h <= 0.0 {
        return Err(CropError::InvalidParams(
            "crop width and height must be strictly positive (w > 0 && h > 0)".to_string(),
        ));
    }
    if width == 0 || height == 0 {
        return Err(CropError::InvalidParams(
            "captured frame has zero dimensions".to_string(),
        ));
    }

    let display = display.unwrap_or_else(|| DisplayGeometry::from_dimensions(width, height));

    let (px0, py0, px1, py1) = map_rect_to_frame_pixels(
        &display,
        width,
        height,
        req.x,
        req.y,
        req.w,
        req.h,
        req.coord_space,
        req.img_dims,
    )?;

    let cx0 = (px0.round() as i64).clamp(0, i64::from(width)) as u32;
    let cy0 = (py0.round() as i64).clamp(0, i64::from(height)) as u32;
    let cx1 = (px1.round() as i64).clamp(0, i64::from(width)) as u32;
    let cy1 = (py1.round() as i64).clamp(0, i64::from(height)) as u32;

    let cw = cx1.saturating_sub(cx0);
    let ch = cy1.saturating_sub(cy0);
    if cw == 0 || ch == 0 {
        return Err(CropError::InvalidParams(
            "clamped crop region has zero width or height".to_string(),
        ));
    }

    let physical_rect = Rect {
        x: display.physical_origin_x.saturating_add(cx0 as i32),
        y: display.physical_origin_y.saturating_add(cy0 as i32),
        width: cw,
        height: ch,
    };

    let logical_rect = compute_logical_rect(&display, width, height, cx0, cy0, cw, ch);
    let crop_origin = compute_crop_origin(
        &display,
        width,
        height,
        cx0,
        cy0,
        req.coord_space,
        req.img_dims,
    );

    let gutter_px = if req.grid { GUTTER_PX } else { 0 };
    let out_w = cw
        .checked_add(gutter_px)
        .ok_or_else(|| CropError::InvalidParams("crop output width overflow".to_string()))?;
    let out_h = ch
        .checked_add(gutter_px)
        .ok_or_else(|| CropError::InvalidParams("crop output height overflow".to_string()))?;

    let mut canvas = build_crop_canvas(rgb, width, height, cx0, cy0, cw, ch, gutter_px)?;

    if req.grid {
        draw_ruler_gutter(
            &mut canvas,
            out_w,
            out_h,
            cw,
            ch,
            cx0,
            cy0,
            &display,
            width,
            height,
            req.coord_space,
            req.img_dims,
        );
    }

    let bytes = encode_crop_bytes(&canvas, out_w, out_h, req.format)?;
    Ok(CropResult {
        bytes,
        mime_type: req.format.mime_type(),
        width: out_w,
        height: out_h,
        gutter_px,
        coord_space: req.coord_space,
        crop_origin,
        logical_rect,
        physical_rect,
    })
}

/// Crops a `128×128` logical-point patch centered on `(phys_x, phys_y)` clamped to frame
/// bounds, draws a 1-px high-contrast crosshair with dark outline at the exact target pixel
/// `(phys_x - crop_x, phys_y - crop_y)`, encodes as fast lossless PNG, and returns
/// `(base64_png, physical_rect)`.
pub fn render_echo_crop(
    frame: &RawFrame,
    phys_x: u32,
    phys_y: u32,
) -> Result<(String, Rect), CropError> {
    let rgb = rgb_bytes_for_frame(frame)?;
    render_echo_crop_rgb(
        &rgb,
        frame.width,
        frame.height,
        frame.display,
        phys_x,
        phys_y,
    )
}

/// Crops a `128×128` logical-point patch from a packed `Rgb8` buffer centered on
/// `(phys_x, phys_y)` clamped to frame bounds, draws a 1-px high-contrast crosshair with dark
/// outline at the exact target pixel, encodes as fast lossless PNG, and returns
/// `(base64_png, physical_rect)`.
pub fn render_echo_crop_rgb(
    rgb: &[u8],
    width: u32,
    height: u32,
    display: Option<DisplayGeometry>,
    phys_x: u32,
    phys_y: u32,
) -> Result<(String, Rect), CropError> {
    if width == 0 || height == 0 {
        return Err(CropError::InvalidParams(
            "captured frame has zero dimensions".to_string(),
        ));
    }

    let display = display.unwrap_or_else(|| DisplayGeometry::from_dimensions(width, height));
    let scale = f64::from(display.effective_scale());
    let target_size = ((128.0 * scale).round() as u32).max(1);
    let crop_w = target_size.min(width);
    let crop_h = target_size.min(height);

    let tx = phys_x.min(width - 1);
    let ty = phys_y.min(height - 1);
    let max_x0 = i64::from(width.saturating_sub(crop_w));
    let max_y0 = i64::from(height.saturating_sub(crop_h));
    let cx0 = (i64::from(tx) - i64::from(crop_w) / 2).clamp(0, max_x0) as u32;
    let cy0 = (i64::from(ty) - i64::from(crop_h) / 2).clamp(0, max_y0) as u32;

    let mut canvas = build_crop_canvas(rgb, width, height, cx0, cy0, crop_w, crop_h, 0)?;

    let rx = (tx - cx0) as i32;
    let ry = (ty - cy0) as i32;
    draw_crosshair(&mut canvas, crop_w, crop_h, rx, ry);

    let png_bytes = encode_crop_bytes(&canvas, crop_w, crop_h, CropFormat::Png)?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
    let rect = Rect {
        x: display.physical_origin_x.saturating_add(cx0 as i32),
        y: display.physical_origin_y.saturating_add(cy0 as i32),
        width: crop_w,
        height: crop_h,
    };
    Ok((encoded, rect))
}

fn draw_crosshair(buf: &mut [u8], w: u32, h: u32, rx: i32, ry: i32) {
    const ARM: i32 = 9;
    const OUTLINE: [u8; 3] = [16, 16, 16];
    const MAGENTA: [u8; 3] = [255, 0, 255];
    const WHITE: [u8; 3] = [255, 255, 255];

    for d in -(ARM + 1)..=(ARM + 1) {
        put_px_i32(buf, w, h, rx + d, ry - 1, OUTLINE);
        put_px_i32(buf, w, h, rx + d, ry + 1, OUTLINE);
        put_px_i32(buf, w, h, rx - 1, ry + d, OUTLINE);
        put_px_i32(buf, w, h, rx + 1, ry + d, OUTLINE);
    }
    put_px_i32(buf, w, h, rx - (ARM + 1), ry, OUTLINE);
    put_px_i32(buf, w, h, rx + (ARM + 1), ry, OUTLINE);
    put_px_i32(buf, w, h, rx, ry - (ARM + 1), OUTLINE);
    put_px_i32(buf, w, h, rx, ry + (ARM + 1), OUTLINE);

    for d in -ARM..=ARM {
        if d != 0 {
            put_px_i32(buf, w, h, rx + d, ry, MAGENTA);
            put_px_i32(buf, w, h, rx, ry + d, MAGENTA);
        }
    }
    put_px_i32(buf, w, h, rx, ry, WHITE);
}

fn put_px_i32(buf: &mut [u8], w: u32, h: u32, x: i32, y: i32, color: [u8; 3]) {
    if x >= 0 && y >= 0 {
        put_px(buf, w, h, x as u32, y as u32, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn map_rect_to_frame_pixels(
    display: &DisplayGeometry,
    frame_w: u32,
    frame_h: u32,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    space: CoordSpace,
    img_dims: Option<(u32, u32)>,
) -> Result<(f64, f64, f64, f64), CropError> {
    match space {
        CoordSpace::Logical => {
            let (sx, sy) = logical_scales(display, frame_w, frame_h);
            let ox = f64::from(display.origin_x);
            let oy = f64::from(display.origin_y);
            Ok((
                (x - ox) * sx,
                (y - oy) * sy,
                (x + w - ox) * sx,
                (y + h - oy) * sy,
            ))
        }
        CoordSpace::Physical => {
            let ox = f64::from(display.physical_origin_x);
            let oy = f64::from(display.physical_origin_y);
            Ok((x - ox, y - oy, x + w - ox, y + h - oy))
        }
        CoordSpace::Norm1000 => {
            let fw = f64::from(frame_w);
            let fh = f64::from(frame_h);
            Ok((
                (x / 1000.0) * fw,
                (y / 1000.0) * fh,
                ((x + w) / 1000.0) * fw,
                ((y + h) / 1000.0) * fh,
            ))
        }
        CoordSpace::Image => {
            let (iw, ih) = img_dims.filter(|&(w, h)| w > 0 && h > 0).ok_or_else(|| {
                CropError::InvalidParams(
                    "image_width and image_height are required for `image` coord_space".to_string(),
                )
            })?;
            let sx = f64::from(frame_w) / f64::from(iw);
            let sy = f64::from(frame_h) / f64::from(ih);
            Ok((x * sx, y * sy, (x + w) * sx, (y + h) * sy))
        }
        CoordSpace::WindowNorm => Err(CropError::InvalidParams(
            "window_norm coord_space is not supported for crop; use logical, physical, norm1000, or image".to_string(),
        )),
    }
}

fn logical_scales(display: &DisplayGeometry, frame_w: u32, frame_h: u32) -> (f64, f64) {
    if display.width_pt > 0 && display.height_pt > 0 {
        (
            f64::from(frame_w) / f64::from(display.width_pt),
            f64::from(frame_h) / f64::from(display.height_pt),
        )
    } else {
        let s = f64::from(display.effective_scale());
        (s, s)
    }
}

fn compute_logical_rect(
    display: &DisplayGeometry,
    frame_w: u32,
    frame_h: u32,
    cx0: u32,
    cy0: u32,
    cw: u32,
    ch: u32,
) -> Rect {
    let (sx, sy) = logical_scales(display, frame_w, frame_h);
    Rect {
        x: display
            .origin_x
            .saturating_add((f64::from(cx0) / sx).round() as i32),
        y: display
            .origin_y
            .saturating_add((f64::from(cy0) / sy).round() as i32),
        width: (f64::from(cw) / sx).round().max(1.0) as u32,
        height: (f64::from(ch) / sy).round().max(1.0) as u32,
    }
}

fn compute_crop_origin(
    display: &DisplayGeometry,
    frame_w: u32,
    frame_h: u32,
    cx0: u32,
    cy0: u32,
    space: CoordSpace,
    img_dims: Option<(u32, u32)>,
) -> (f64, f64) {
    match space {
        CoordSpace::Logical => {
            let (sx, sy) = logical_scales(display, frame_w, frame_h);
            (
                f64::from(display.origin_x) + f64::from(cx0) / sx,
                f64::from(display.origin_y) + f64::from(cy0) / sy,
            )
        }
        CoordSpace::Physical => (
            f64::from(display.physical_origin_x.saturating_add(cx0 as i32)),
            f64::from(display.physical_origin_y.saturating_add(cy0 as i32)),
        ),
        CoordSpace::Norm1000 => (
            (f64::from(cx0) / f64::from(frame_w)) * 1000.0,
            (f64::from(cy0) / f64::from(frame_h)) * 1000.0,
        ),
        CoordSpace::Image => {
            if let Some((iw, ih)) = img_dims.filter(|&(w, h)| w > 0 && h > 0) {
                (
                    (f64::from(cx0) / f64::from(frame_w)) * f64::from(iw),
                    (f64::from(cy0) / f64::from(frame_h)) * f64::from(ih),
                )
            } else {
                (f64::from(cx0), f64::from(cy0))
            }
        }
        CoordSpace::WindowNorm => (f64::from(cx0), f64::from(cy0)),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_crop_canvas(
    src_rgb: &[u8],
    src_w: u32,
    src_h: u32,
    cx0: u32,
    cy0: u32,
    cw: u32,
    ch: u32,
    gutter_px: u32,
) -> Result<Vec<u8>, CropError> {
    let out_w = cw + gutter_px;
    let out_h = ch + gutter_px;
    let out_len = usize::try_from(out_w)
        .ok()
        .and_then(|w| usize::try_from(out_h).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| CropError::InvalidParams("crop canvas size overflow".to_string()))?;

    let src_expected = usize::try_from(src_w)
        .ok()
        .and_then(|w| usize::try_from(src_h).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| CropError::InvalidParams("source frame size overflow".to_string()))?;
    if src_rgb.len() < src_expected {
        return Err(CropError::InvalidParams(
            "source RGB buffer shorter than frame dimensions".to_string(),
        ));
    }

    let mut out = vec![24u8; out_len];
    let src_stride = (src_w as usize) * 3;
    let dst_stride = (out_w as usize) * 3;
    let row_bytes = (cw as usize) * 3;
    let src_col_off = (cx0 as usize) * 3;
    let dst_col_off = (gutter_px as usize) * 3;

    for row in 0..(ch as usize) {
        let src_start = ((cy0 as usize) + row) * src_stride + src_col_off;
        let dst_start = ((gutter_px as usize) + row) * dst_stride + dst_col_off;
        if let (Some(src_slice), Some(dst_slice)) = (
            src_rgb.get(src_start..src_start + row_bytes),
            out.get_mut(dst_start..dst_start + row_bytes),
        ) {
            dst_slice.copy_from_slice(src_slice);
        }
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn draw_ruler_gutter(
    buf: &mut [u8],
    out_w: u32,
    out_h: u32,
    cw: u32,
    ch: u32,
    cx0: u32,
    cy0: u32,
    display: &DisplayGeometry,
    frame_w: u32,
    frame_h: u32,
    space: CoordSpace,
    img_dims: Option<(u32, u32)>,
) {
    let border_color = [200, 200, 210];
    let tick_major = [255, 255, 255];
    let tick_minor = [150, 150, 165];
    let label_color = [255, 230, 110];
    let badge_bg = [36, 86, 158];
    let badge_fg = [255, 255, 255];

    // Divider lines along the inner edge of the 28 px gutter.
    for x in (GUTTER_PX - 1)..out_w {
        put_px(buf, out_w, out_h, x, GUTTER_PX - 1, border_color);
    }
    for y in (GUTTER_PX - 1)..out_h {
        put_px(buf, out_w, out_h, GUTTER_PX - 1, y, border_color);
    }

    // Legend badge in top-left of the gutter.
    let badge = match space {
        CoordSpace::Logical => "LOGICAL",
        CoordSpace::Physical => "PHYS",
        CoordSpace::Norm1000 => "NORM1000",
        CoordSpace::Image => "IMG",
        CoordSpace::WindowNorm => "WIN_NORM",
    };
    let badge_w = (badge.len() as u32) * 6 + 3;
    fill_rect(buf, out_w, out_h, 1, 1, badge_w.min(out_w), 11, badge_bg);
    draw_text(buf, out_w, out_h, 3, 3, badge, badge_fg);

    // Compute coordinate mapping for horizontal (x) and vertical (y) axes.
    let (x_origin, x_per_px) = axis_mapping(display, frame_w, frame_h, space, img_dims, true);
    let (y_origin, y_per_px) = axis_mapping(display, frame_w, frame_h, space, img_dims, false);

    let x_start_val = x_origin + f64::from(cx0) * x_per_px;
    let x_end_val = x_origin + f64::from(cx0 + cw) * x_per_px;
    let x_step = choose_nice_step((x_end_val - x_start_val).abs(), cw, 56.0);

    let first_tx = (x_start_val / x_step).ceil() * x_step;
    let mut val = first_tx;
    let mut guard = 0usize;
    while val <= x_end_val + f64::EPSILON && guard < 128 {
        guard += 1;
        let px = ((val - x_origin) / x_per_px - f64::from(cx0)).round() as i32;
        if px >= 0 && (px as u32) < cw {
            let gx = GUTTER_PX + (px as u32);
            for dy in (GUTTER_PX - 7)..(GUTTER_PX - 1) {
                put_px(buf, out_w, out_h, gx, dy, tick_major);
            }
            let label = format_tick(val);
            let lx = gx.saturating_add(2);
            if lx > badge_w + 4 && lx + (label.len() as u32) * 6 <= out_w {
                draw_text(buf, out_w, out_h, lx, 13, &label, label_color);
            }
        }
        val += x_step;
    }

    // Minor ticks on X axis (half-step).
    let x_minor = x_step * 0.5;
    let mut mval = (x_start_val / x_minor).ceil() * x_minor;
    let mut mguard = 0usize;
    while mval <= x_end_val + f64::EPSILON && mguard < 256 {
        mguard += 1;
        let px = ((mval - x_origin) / x_per_px - f64::from(cx0)).round() as i32;
        if px >= 0 && (px as u32) < cw {
            let gx = GUTTER_PX + (px as u32);
            for dy in (GUTTER_PX - 4)..(GUTTER_PX - 1) {
                put_px(buf, out_w, out_h, gx, dy, tick_minor);
            }
        }
        mval += x_minor;
    }

    let y_start_val = y_origin + f64::from(cy0) * y_per_px;
    let y_end_val = y_origin + f64::from(cy0 + ch) * y_per_px;
    let y_step = choose_nice_step((y_end_val - y_start_val).abs(), ch, 40.0);

    let first_ty = (y_start_val / y_step).ceil() * y_step;
    let mut yval = first_ty;
    let mut yguard = 0usize;
    while yval <= y_end_val + f64::EPSILON && yguard < 128 {
        yguard += 1;
        let py = ((yval - y_origin) / y_per_px - f64::from(cy0)).round() as i32;
        if py >= 0 && (py as u32) < ch {
            let gy = GUTTER_PX + (py as u32);
            for dx in (GUTTER_PX - 7)..(GUTTER_PX - 1) {
                put_px(buf, out_w, out_h, dx, gy, tick_major);
            }
            let label = format_tick(yval);
            if gy + 7 < out_h {
                draw_text_clipped(
                    buf,
                    out_w,
                    out_h,
                    2,
                    gy + 1,
                    GUTTER_PX - 8,
                    &label,
                    label_color,
                );
            }
        }
        yval += y_step;
    }

    let y_minor = y_step * 0.5;
    let mut myval = (y_start_val / y_minor).ceil() * y_minor;
    let mut myguard = 0usize;
    while myval <= y_end_val + f64::EPSILON && myguard < 256 {
        myguard += 1;
        let py = ((myval - y_origin) / y_per_px - f64::from(cy0)).round() as i32;
        if py >= 0 && (py as u32) < ch {
            let gy = GUTTER_PX + (py as u32);
            for dx in (GUTTER_PX - 4)..(GUTTER_PX - 1) {
                put_px(buf, out_w, out_h, dx, gy, tick_minor);
            }
        }
        myval += y_minor;
    }
}

fn axis_mapping(
    display: &DisplayGeometry,
    frame_w: u32,
    frame_h: u32,
    space: CoordSpace,
    img_dims: Option<(u32, u32)>,
    is_x: bool,
) -> (f64, f64) {
    match space {
        CoordSpace::Logical => {
            let (sx, sy) = logical_scales(display, frame_w, frame_h);
            if is_x {
                (f64::from(display.origin_x), 1.0 / sx)
            } else {
                (f64::from(display.origin_y), 1.0 / sy)
            }
        }
        CoordSpace::Physical => {
            if is_x {
                (f64::from(display.physical_origin_x), 1.0)
            } else {
                (f64::from(display.physical_origin_y), 1.0)
            }
        }
        CoordSpace::Norm1000 => {
            let denom = if is_x {
                f64::from(frame_w)
            } else {
                f64::from(frame_h)
            };
            (0.0, 1000.0 / denom.max(1.0))
        }
        CoordSpace::Image => {
            let (iw, ih) = img_dims.unwrap_or((frame_w, frame_h));
            if is_x {
                (0.0, f64::from(iw) / f64::from(frame_w.max(1)))
            } else {
                (0.0, f64::from(ih) / f64::from(frame_h.max(1)))
            }
        }
        CoordSpace::WindowNorm => (0.0, 1.0),
    }
}

fn choose_nice_step(span: f64, span_px: u32, target_px_spacing: f64) -> f64 {
    if span <= 0.0 || span_px == 0 {
        return 10.0;
    }
    let approx_ticks = (f64::from(span_px) / target_px_spacing).max(1.0);
    let raw = span / approx_ticks;
    let mag = 10f64.powf(raw.log10().floor());
    let norm = raw / mag;
    let nice = if norm <= 1.0 {
        1.0
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 5.0 {
        5.0
    } else {
        10.0
    };
    (nice * mag).max(1.0)
}

fn format_tick(val: f64) -> String {
    let rounded = val.round();
    if (val - rounded).abs() < 0.05 {
        format!("{}", rounded as i64)
    } else {
        format!("{val:.1}")
    }
}

fn put_px(buf: &mut [u8], w: u32, h: u32, x: u32, y: u32, color: [u8; 3]) {
    if x >= w || y >= h {
        return;
    }
    let idx = ((y as usize) * (w as usize) + (x as usize)) * 3;
    if let Some(px) = buf.get_mut(idx..idx + 3) {
        px.copy_from_slice(&color);
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(buf: &mut [u8], w: u32, h: u32, x0: u32, y0: u32, rw: u32, rh: u32, color: [u8; 3]) {
    let x1 = x0.saturating_add(rw).min(w);
    let y1 = y0.saturating_add(rh).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            put_px(buf, w, h, x, y, color);
        }
    }
}

fn draw_text(buf: &mut [u8], w: u32, h: u32, x: u32, y: u32, text: &str, color: [u8; 3]) {
    draw_text_clipped(buf, w, h, x, y, w, text, color);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_clipped(
    buf: &mut [u8],
    w: u32,
    h: u32,
    x: u32,
    y: u32,
    max_x: u32,
    text: &str,
    color: [u8; 3],
) {
    let mut cx = x;
    for ch in text.chars() {
        if cx + 5 > max_x {
            break;
        }
        if let Some(glyph) = glyph_5x7(ch) {
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5u32 {
                    if (bits & (1 << (4 - col))) != 0 {
                        put_px(buf, w, h, cx + col, y + (row as u32), color);
                    }
                }
            }
        }
        cx = cx.saturating_add(6);
    }
}

/// Built-in 5×7 bitmap glyph table for digits `0-9`, `-`, `.`, and uppercase `A-Z`.
fn glyph_5x7(ch: char) -> Option<[u8; 7]> {
    Some(match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        _ => return None,
    })
}

fn encode_crop_bytes(
    rgb: &[u8],
    width: u32,
    height: u32,
    format: CropFormat,
) -> Result<Vec<u8>, CropError> {
    let mut buf = Vec::new();
    match format {
        CropFormat::Png => {
            PngEncoder::new_with_quality(&mut buf, CompressionType::Fast, FilterType::Sub)
                .write_image(rgb, width, height, ExtendedColorType::Rgb8)
                .map_err(|e| CropError::EncodeFailed(format!("encode PNG crop failed: {e}")))?;
        }
        CropFormat::Jpeg { quality } => {
            let q = quality.clamp(1, 100);
            JpegEncoder::new_with_quality(&mut buf, q)
                .encode(rgb, width, height, ExtendedColorType::Rgb8)
                .map_err(|e| CropError::EncodeFailed(format!("encode JPEG crop failed: {e}")))?;
        }
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use image::ImageFormat;

    use super::{CropError, CropFormat, CropRequest, GUTTER_PX, crop_frame, render_echo_crop};
    use crate::frame_delta::PixelFormat;
    use crate::types::{CoordSpace, DisplayGeometry, InputCoordSpace, RawFrame, Rect};

    fn make_frame(width: u32, height: u32, display: Option<DisplayGeometry>) -> RawFrame {
        let mut bytes = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                bytes.push((x % 251) as u8);
                bytes.push((y % 251) as u8);
                bytes.push(((x + y) % 251) as u8);
            }
        }
        RawFrame {
            width,
            height,
            format: PixelFormat::Rgb8,
            bytes,
            display,
        }
    }

    #[test]
    fn crop_rejects_zero_and_negative_dimensions() {
        let frame = make_frame(128, 96, None);
        for (w, h) in [(0.0, 10.0), (10.0, 0.0), (-5.0, 10.0), (f64::NAN, 10.0)] {
            let err = crop_frame(
                &frame,
                CropRequest {
                    x: 10.0,
                    y: 10.0,
                    w,
                    h,
                    coord_space: CoordSpace::Physical,
                    img_dims: None,
                    grid: false,
                    format: CropFormat::Png,
                },
            )
            .expect_err("zero/negative/non-finite dimensions must fail");
            assert!(matches!(err, CropError::InvalidParams(_)));
        }
    }

    #[test]
    fn crop_clamps_to_display_bounds_and_preserves_lossless_pixels() {
        let display = DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 100,
            height_pt: 80,
            scale_factor: 2.0,
            physical_origin_x: 0,
            physical_origin_y: 0,
            physical_width: 200,
            physical_height: 160,
            input_space: InputCoordSpace::LogicalPoints,
        };
        let frame = make_frame(200, 160, Some(display));

        // Request extends past right and bottom edges.
        let res = crop_frame(
            &frame,
            CropRequest {
                x: 80.0,
                y: 60.0,
                w: 50.0,
                h: 50.0,
                coord_space: CoordSpace::Logical,
                img_dims: None,
                grid: false,
                format: CropFormat::Png,
            },
        )
        .expect("clamped crop succeeds");

        assert_eq!(res.gutter_px, 0);
        assert_eq!(
            res.physical_rect,
            Rect {
                x: 160,
                y: 120,
                width: 40,
                height: 40,
            }
        );
        assert_eq!(res.width, 40);
        assert_eq!(res.height, 40);

        let decoded = image::load_from_memory_with_format(&res.bytes, ImageFormat::Png)
            .expect("decode PNG")
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (40, 40));
        // Top-left pixel of crop corresponds to source pixel (160, 120).
        let px = decoded.get_pixel(0, 0).0;
        assert_eq!(px, [160, 120, ((160u16 + 120u16) % 251) as u8]);
    }

    #[test]
    fn crop_grid_adds_28px_gutter_without_occluding_target() {
        let frame = make_frame(120, 100, None);
        let res = crop_frame(
            &frame,
            CropRequest {
                x: 10.0,
                y: 20.0,
                w: 50.0,
                h: 40.0,
                coord_space: CoordSpace::Physical,
                img_dims: None,
                grid: true,
                format: CropFormat::Png,
            },
        )
        .expect("grid crop succeeds");

        assert_eq!(res.gutter_px, GUTTER_PX);
        assert_eq!(res.gutter_px, 28);
        assert_eq!(res.width, 50 + 28);
        assert_eq!(res.height, 40 + 28);

        let decoded = image::load_from_memory_with_format(&res.bytes, ImageFormat::Png)
            .expect("decode PNG")
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (78, 68));
        // Target pixel (0, 0) of crop (source 10, 20) sits at (28, 28) unoccluded.
        assert_eq!(decoded.get_pixel(28, 28).0, [10, 20, 30]);
    }

    #[test]
    fn echo_crop_edge_clamped_crosshair_lands_at_exact_target_and_hidpi_2x_is_256() {
        let frame_1x = make_frame(300, 300, None);
        let (b64, rect) = render_echo_crop(&frame_1x, 5, 5).expect("edge echo crop");
        assert_eq!(
            rect,
            Rect {
                x: 0,
                y: 0,
                width: 128,
                height: 128,
            }
        );

        let png = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("decode b64");
        let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
            .expect("decode PNG")
            .into_rgb8();
        assert_eq!(decoded.dimensions(), (128, 128));
        // Crosshair center is at exact (5, 5), NOT (64, 64).
        assert_eq!(decoded.get_pixel(5, 5).0, [255, 255, 255]);
        assert_eq!(decoded.get_pixel(4, 5).0, [255, 0, 255]);
        assert_eq!(decoded.get_pixel(6, 5).0, [255, 0, 255]);
        assert_eq!(decoded.get_pixel(5, 4).0, [255, 0, 255]);
        assert_eq!(decoded.get_pixel(5, 6).0, [255, 0, 255]);
        assert_eq!(decoded.get_pixel(6, 6).0, [16, 16, 16]);
        // (64, 64) retains original background pixel.
        assert_eq!(decoded.get_pixel(64, 64).0, [64, 64, 128]);

        // HiDPI 2x crop produces 256x256 physical pixels.
        let display_2x = DisplayGeometry {
            origin_x: 0,
            origin_y: 0,
            width_pt: 300,
            height_pt: 300,
            scale_factor: 2.0,
            physical_origin_x: 0,
            physical_origin_y: 0,
            physical_width: 600,
            physical_height: 600,
            input_space: InputCoordSpace::LogicalPoints,
        };
        let frame_2x = make_frame(600, 600, Some(display_2x));
        let (b64_2x, rect_2x) = render_echo_crop(&frame_2x, 300, 300).expect("2x echo crop");
        assert_eq!(
            rect_2x,
            Rect {
                x: 172,
                y: 172,
                width: 256,
                height: 256,
            }
        );
        let png_2x = base64::engine::general_purpose::STANDARD
            .decode(b64_2x)
            .expect("decode 2x b64");
        let decoded_2x = image::load_from_memory_with_format(&png_2x, ImageFormat::Png)
            .expect("decode 2x PNG")
            .into_rgb8();
        assert_eq!(decoded_2x.dimensions(), (256, 256));
        assert_eq!(decoded_2x.get_pixel(128, 128).0, [255, 255, 255]);
    }
}
