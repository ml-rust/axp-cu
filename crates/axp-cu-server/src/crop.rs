//! Lossless ROI cropping and optional 28 px bitmap coordinate ruler gutter.

use axp_cu_core::Rect;
pub use axp_cu_core::crop::{CropError, CropFormat, CropRequest, CropResult};

use crate::media::CachedFrame;

/// Crops a region of interest from `frame`, optionally prepending a 28 px high-contrast
/// coordinate ruler gutter on the top and left edges (zero target occlusion).
pub fn crop_frame(frame: &CachedFrame, req: CropRequest) -> Result<CropResult, CropError> {
    axp_cu_core::crop::crop_rgb_frame(&frame.rgb, frame.width, frame.height, frame.display, req)
}

/// Crops a `128×128` logical-point patch centered on `(phys_x, phys_y)` clamped to frame
/// bounds, draws a 1-px high-contrast crosshair with dark outline at the exact target pixel
/// `(phys_x - crop_x, phys_y - crop_y)`, encodes as fast lossless PNG, and returns
/// `(base64_png, physical_rect)`.
pub fn render_echo_crop(
    frame: &CachedFrame,
    phys_x: u32,
    phys_y: u32,
) -> Result<(String, Rect), CropError> {
    axp_cu_core::crop::render_echo_crop_rgb(
        &frame.rgb,
        frame.width,
        frame.height,
        frame.display,
        phys_x,
        phys_y,
    )
}
