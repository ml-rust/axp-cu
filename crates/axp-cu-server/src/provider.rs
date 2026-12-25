use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use axp_core::{Error as AxpError, InProcessOutput, InProcessProvider};
use axp_cu_core::{
    A11yReader, ClickButton, CoordSpace, CuError, CursorState, DEFAULT_POSTCONDITION_POLL_MS,
    DEFAULT_POSTCONDITION_TIMEOUT_MS, DisplayGeometry, ExecResult, InputInjector,
    MAX_POSTCONDITION_POLL_MS, MAX_POSTCONDITION_TIMEOUT_MS, MIN_POSTCONDITION_POLL_MS,
    PluginRegistry, PostconditionSpec, Rect, ScreenCapture, ShellExecutor, StaleMode, TypeMode,
    VisualDiff, WindowInfo,
};
use axp_proto::CapabilityAnnotations;
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Value, json};

use crate::a11y_cache::A11yCache;
use crate::crop::{CropError, CropFormat, CropRequest, crop_frame, render_echo_crop};
use crate::media::{CachedFrame, MediaCache};

const MIN_SCREEN_COORD: f64 = -32_768.0;
const MAX_SCREEN_COORD: f64 = 32_767.0;
const MIN_SCROLL_CLICKS: i64 = -1_000;
const MAX_SCROLL_CLICKS: i64 = 1_000;
const DEFAULT_SETTLE_MS: u64 = 80;
const MAX_SETTLE_MS: u64 = 2_000;
const DEFAULT_MAX_WAIT_MS: u64 = 400;
const MAX_WAIT_MS: u64 = 5_000;
const MAX_HOVER_MS: u64 = 500;
const CORE_CAPABILITIES: [&str; 23] = [
    "ui_click",
    "ui_mouse_move",
    "ui_mouse_move_rel",
    "ui_mouse_down",
    "ui_mouse_up",
    "ui_mouse_drag",
    "ui_drag_path",
    "ui_type",
    "ui_hotkey",
    "ui_key_press",
    "ui_key_down",
    "ui_key_up",
    "ui_release_all",
    "ui_scroll",
    "ui_a11y_invoke",
    "ui_a11y_set_value",
    "shell_exec",
    "screen_capture",
    "screen_observe",
    "screen_crop",
    "screen_monitors",
    "resource_inspect_state",
    "resource_coherent_exec",
];

#[derive(Serialize)]
struct ScreenObservePayload {
    seq: u64,
    timestamp_ms: u64,
    mime_type: &'static str,
    image_width: u32,
    image_height: u32,
    physical_width: u32,
    physical_height: u32,
    display: Option<DisplayGeometry>,
    cursor: Option<CursorState>,
    active_window: Option<WindowInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_base64: Option<String>,
}

#[derive(Serialize)]
struct ScreenCropPayload {
    seq: u64,
    mime_type: &'static str,
    width: u32,
    height: u32,
    gutter_px: u32,
    coord_space: CoordSpace,
    crop_origin: (f64, f64),
    logical_rect: Rect,
    physical_rect: Rect,
    image_base64: String,
}

#[derive(Serialize)]
struct DiffCropResult {
    png_base64: String,
    rect: Rect,
}

#[derive(Serialize)]
struct VerifiedActionResult {
    #[serde(flatten)]
    exec: ExecResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    visual_diff: Option<VisualDiff>,
    #[serde(skip_serializing_if = "Option::is_none")]
    echo_crop_base64: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    echo_crop_rect: Option<Rect>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diff_crop: Option<DiffCropResult>,
}

fn invalid_params(reason: impl Into<String>) -> AxpError {
    AxpError::InvalidParams {
        reason: reason.into(),
    }
}

fn map_cu_err(err: CuError) -> AxpError {
    match err {
        CuError::InvalidInput(reason) => AxpError::InvalidParams { reason },
        other => AxpError::ExecutionFailed {
            reason: other.to_string(),
        },
    }
}

/// Maximum inline image size (4 MiB) accepted for native MCP image blocks.
const INLINE_IMAGE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// Payload size above which base64 encoding is offloaded to `spawn_blocking`.
const BLOCKING_BASE64_THRESHOLD_BYTES: usize = 256 * 1024;

fn reencode_oversized_image_to_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(bytes).ok()?;
    let encode_jpeg = |src: &image::DynamicImage, quality: u8| -> Option<Vec<u8>> {
        let rgb = src.to_rgb8();
        let mut out = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
        encoder.encode_image(&rgb).ok()?;
        Some(out)
    };
    if let Some(jpeg) = encode_jpeg(&img, 85)
        && jpeg.len() <= INLINE_IMAGE_MAX_BYTES
    {
        return Some(jpeg);
    }
    let resized = if img.width() > 1920 {
        let new_h = ((u64::from(img.height()) * 1920) / u64::from(img.width())).max(1) as u32;
        img.resize(1920, new_h, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    encode_jpeg(&resized, 75)
}

async fn encode_screenshot_for_tool(
    bytes: Vec<u8>,
    mime_type: String,
) -> Result<(String, String), AxpError> {
    if bytes.len() <= BLOCKING_BASE64_THRESHOLD_BYTES {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        return Ok((mime_type, encoded));
    }
    tokio::task::spawn_blocking(move || {
        if bytes.len() > INLINE_IMAGE_MAX_BYTES
            && let Some(jpeg) = reencode_oversized_image_to_jpeg(&bytes)
        {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&jpeg);
            return ("image/jpeg".to_owned(), encoded);
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        (mime_type, encoded)
    })
    .await
    .map_err(|e| AxpError::ExecutionFailed {
        reason: format!("screenshot encoding task failed: {e}"),
    })
}

async fn encode_bytes_base64(bytes: bytes::Bytes) -> Result<String, AxpError> {
    if bytes.len() <= BLOCKING_BASE64_THRESHOLD_BYTES {
        return Ok(base64::engine::general_purpose::STANDARD.encode(bytes.as_ref()));
    }
    tokio::task::spawn_blocking(move || {
        base64::engine::general_purpose::STANDARD.encode(bytes.as_ref())
    })
    .await
    .map_err(|e| AxpError::ExecutionFailed {
        reason: format!("base64 encoding task failed: {e}"),
    })
}

fn require_i32_range(args: &Value, field: &str, min: i64, max: i64) -> Result<i32, AxpError> {
    let raw = args
        .get(field)
        .and_then(Value::as_i64)
        .ok_or_else(|| invalid_params(format!("missing or non-integer field `{field}`")))?;
    if !(min..=max).contains(&raw) {
        return Err(invalid_params(format!(
            "`{field}` value {raw} out of range [{min}, {max}]"
        )));
    }
    i32::try_from(raw)
        .map_err(|_| invalid_params(format!("`{field}` value {raw} does not fit in i32")))
}

fn require_coord_f64(args: &Value, field: &str) -> Result<f64, AxpError> {
    let raw = args
        .get(field)
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid_params(format!("missing or non-numeric field `{field}`")))?;
    if !raw.is_finite() || !(MIN_SCREEN_COORD..=MAX_SCREEN_COORD).contains(&raw) {
        return Err(invalid_params(format!(
            "`{field}` value {raw} out of range [{MIN_SCREEN_COORD}, {MAX_SCREEN_COORD}]"
        )));
    }
    Ok(raw)
}

fn require_positive_f64(args: &Value, field: &str) -> Result<f64, AxpError> {
    let raw = args
        .get(field)
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid_params(format!("missing or non-numeric field `{field}`")))?;
    if !raw.is_finite() || raw <= 0.0 || raw > MAX_SCREEN_COORD {
        return Err(invalid_params(format!(
            "`{field}` value {raw} must be > 0 and <= {MAX_SCREEN_COORD}"
        )));
    }
    Ok(raw)
}

fn optional_coord_space(args: &Value) -> Result<CoordSpace, AxpError> {
    match optional_str(args, "coord_space")? {
        None => Ok(CoordSpace::Logical),
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "logical" => Ok(CoordSpace::Logical),
            "physical" => Ok(CoordSpace::Physical),
            "norm1000" => Ok(CoordSpace::Norm1000),
            "image" => Ok(CoordSpace::Image),
            "window_norm" => Ok(CoordSpace::WindowNorm),
            other => Err(invalid_params(format!(
                "unsupported `coord_space` `{other}`; expected logical, physical, norm1000, image, or window_norm"
            ))),
        },
    }
}

fn optional_img_dims(args: &Value) -> Result<Option<(u32, u32)>, AxpError> {
    let iw = optional_u64(args, "image_width")?;
    let ih = optional_u64(args, "image_height")?;
    match (iw, ih) {
        (None, None) => Ok(None),
        (Some(w), Some(h)) if w > 0 && h > 0 => {
            let w32 =
                u32::try_from(w).map_err(|_| invalid_params("`image_width` exceeds u32::MAX"))?;
            let h32 =
                u32::try_from(h).map_err(|_| invalid_params("`image_height` exceeds u32::MAX"))?;
            Ok(Some((w32, h32)))
        }
        _ => Err(invalid_params(
            "`image_width` and `image_height` must both be positive integers when provided",
        )),
    }
}

fn observed_image_dims(frame_w: u32, frame_h: u32, max_w: u32) -> (u32, u32) {
    if max_w > 0 && frame_w > max_w {
        let new_h = ((f64::from(frame_h) * f64::from(max_w)) / f64::from(frame_w))
            .round()
            .max(1.0) as u32;
        (max_w, new_h)
    } else {
        (frame_w, frame_h)
    }
}

struct PointerQuery {
    frame_seq: Option<u64>,
    stale_mode: StaleMode,
    x: f64,
    y: f64,
    coord_space: CoordSpace,
    img_dims: Option<(u32, u32)>,
    verify_visual: bool,
    echo_crop: bool,
    is_dry_run: bool,
}

struct PointerTarget {
    input_x: i32,
    input_y: i32,
    target_px: Option<(u32, u32)>,
    pre_frame: Option<CachedFrame>,
    effective_dims: Option<(u32, u32)>,
}

async fn resolve_pointer_target<B: ScreenCapture + Send + Sync + 'static>(
    backend: &Arc<B>,
    media_cache: Option<&Arc<MediaCache<B>>>,
    q: PointerQuery,
) -> Result<(PointerTarget, Option<Arc<MediaCache<B>>>), AxpError> {
    if q.is_dry_run {
        if let (Some(seq), Some(c)) = (q.frame_seq, media_cache) {
            let frame = c.get_or_refresh().await.map_err(map_cu_err)?;
            let effective_dims = q
                .img_dims
                .or_else(|| c.frame_meta_by_seq(seq).and_then(|m| m.last_served_dims))
                .or_else(|| {
                    c.frame_meta_by_seq(frame.seq)
                        .and_then(|m| m.last_served_dims)
                });
            if q.coord_space == CoordSpace::Image && effective_dims.is_none() {
                return Err(invalid_params(
                    "`image_width` and `image_height` are required for `image` coord_space when no prior observed image dimensions exist",
                ));
            }
            let display = frame
                .display
                .unwrap_or_else(|| DisplayGeometry::from_dimensions(frame.width, frame.height));
            let (input_x, input_y, check_x, check_y, check_space) = if q.coord_space
                == CoordSpace::WindowNorm
            {
                let win = backend
                    .active_window()
                    .await
                    .map_err(map_cu_err)?
                    .ok_or_else(|| invalid_params("no active window available for window_norm"))?;
                let (ix, iy) = axp_cu_core::map_window_norm_to_input(q.x, q.y, &win, &display)
                    .map_err(map_cu_err)?;
                (
                    ix,
                    iy,
                    f64::from(ix),
                    f64::from(iy),
                    match display.input_space {
                        axp_cu_core::InputCoordSpace::LogicalPoints => CoordSpace::Logical,
                        axp_cu_core::InputCoordSpace::PhysicalPixels => CoordSpace::Physical,
                    },
                )
            } else {
                let (ix, iy) = display.to_input_coords(q.x, q.y, q.coord_space, effective_dims);
                (ix, iy, q.x, q.y, q.coord_space)
            };
            if c.is_region_stale_in_space(
                seq,
                check_x,
                check_y,
                check_space,
                effective_dims,
                q.stale_mode,
            ) {
                return Err(invalid_params(format!(
                    "stale_target: screen region around ({}, {}) changed since frame_seq {seq}",
                    q.x, q.y
                )));
            }
            return Ok((
                PointerTarget {
                    input_x,
                    input_y,
                    target_px: None,
                    pre_frame: None,
                    effective_dims,
                },
                media_cache.cloned(),
            ));
        }
        return Ok((
            PointerTarget {
                input_x: q.x.round() as i32,
                input_y: q.y.round() as i32,
                target_px: None,
                pre_frame: None,
                effective_dims: q.img_dims,
            },
            media_cache.cloned(),
        ));
    }

    let active_cache = media_cache.cloned().or_else(|| {
        (q.verify_visual || q.echo_crop).then(|| Arc::new(MediaCache::new(Arc::clone(backend))))
    });

    if let Some(c) = active_cache.as_ref() {
        if let Some(seq) = q.frame_seq {
            let frame = c.get_or_refresh().await.map_err(map_cu_err)?;
            let effective_dims = q
                .img_dims
                .or_else(|| c.frame_meta_by_seq(seq).and_then(|m| m.last_served_dims))
                .or_else(|| {
                    c.frame_meta_by_seq(frame.seq)
                        .and_then(|m| m.last_served_dims)
                });
            if q.coord_space == CoordSpace::Image && effective_dims.is_none() {
                return Err(invalid_params(
                    "`image_width` and `image_height` are required for `image` coord_space when no prior observed image dimensions exist",
                ));
            }
            let pre_frame = if q.verify_visual {
                Some(c.capture_pre_frame_for_verify().await.map_err(map_cu_err)?)
            } else {
                None
            };
            let ref_frame = pre_frame.as_ref().unwrap_or(&frame);
            let display = ref_frame.display.unwrap_or_else(|| {
                DisplayGeometry::from_dimensions(ref_frame.width, ref_frame.height)
            });
            let (input_x, input_y, check_x, check_y, check_space) = if q.coord_space
                == CoordSpace::WindowNorm
            {
                let win = backend
                    .active_window()
                    .await
                    .map_err(map_cu_err)?
                    .ok_or_else(|| invalid_params("no active window available for window_norm"))?;
                let (ix, iy) = axp_cu_core::map_window_norm_to_input(q.x, q.y, &win, &display)
                    .map_err(map_cu_err)?;
                (
                    ix,
                    iy,
                    f64::from(ix),
                    f64::from(iy),
                    match display.input_space {
                        axp_cu_core::InputCoordSpace::LogicalPoints => CoordSpace::Logical,
                        axp_cu_core::InputCoordSpace::PhysicalPixels => CoordSpace::Physical,
                    },
                )
            } else {
                let (ix, iy) = display.to_input_coords(q.x, q.y, q.coord_space, effective_dims);
                (ix, iy, q.x, q.y, q.coord_space)
            };
            if c.is_region_stale_in_space(
                seq,
                check_x,
                check_y,
                check_space,
                effective_dims,
                q.stale_mode,
            ) {
                return Err(invalid_params(format!(
                    "stale_target: screen region around ({}, {}) changed since frame_seq {seq}",
                    q.x, q.y
                )));
            }
            let target_px = display.to_frame_pixel(
                check_x,
                check_y,
                check_space,
                ref_frame.width,
                ref_frame.height,
                effective_dims,
            );
            return Ok((
                PointerTarget {
                    input_x,
                    input_y,
                    target_px,
                    pre_frame,
                    effective_dims,
                },
                active_cache,
            ));
        }

        let (frame, pre_frame) = if q.verify_visual {
            let pre = c.capture_pre_frame_for_verify().await.map_err(map_cu_err)?;
            (pre.clone(), Some(pre))
        } else {
            (c.get_or_refresh().await.map_err(map_cu_err)?, None)
        };
        let effective_dims = q.img_dims.or_else(|| {
            c.frame_meta_by_seq(frame.seq)
                .and_then(|m| m.last_served_dims)
        });
        if q.coord_space == CoordSpace::Image && effective_dims.is_none() {
            return Err(invalid_params(
                "`image_width` and `image_height` are required for `image` coord_space when no prior observed image dimensions exist",
            ));
        }
        let display = frame
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(frame.width, frame.height));
        let (input_x, input_y, px_x, px_y, px_space) = if q.coord_space == CoordSpace::WindowNorm {
            let win = backend
                .active_window()
                .await
                .map_err(map_cu_err)?
                .ok_or_else(|| invalid_params("no active window available for window_norm"))?;
            let (ix, iy) = axp_cu_core::map_window_norm_to_input(q.x, q.y, &win, &display)
                .map_err(map_cu_err)?;
            (
                ix,
                iy,
                f64::from(ix),
                f64::from(iy),
                match display.input_space {
                    axp_cu_core::InputCoordSpace::LogicalPoints => CoordSpace::Logical,
                    axp_cu_core::InputCoordSpace::PhysicalPixels => CoordSpace::Physical,
                },
            )
        } else {
            let (ix, iy) = display.to_input_coords(q.x, q.y, q.coord_space, effective_dims);
            (ix, iy, q.x, q.y, q.coord_space)
        };
        let target_px = display.to_frame_pixel(
            px_x,
            px_y,
            px_space,
            frame.width,
            frame.height,
            effective_dims,
        );
        return Ok((
            PointerTarget {
                input_x,
                input_y,
                target_px,
                pre_frame,
                effective_dims,
            },
            active_cache,
        ));
    }

    if q.coord_space == CoordSpace::Norm1000 {
        return Err(invalid_params(
            "`norm1000` coord_space requires an active screen cache",
        ));
    }
    if q.coord_space == CoordSpace::WindowNorm {
        let win = backend
            .active_window()
            .await
            .map_err(map_cu_err)?
            .ok_or_else(|| invalid_params("no active window available for window_norm"))?;
        let display = DisplayGeometry::from_dimensions(1920, 1080);
        let (input_x, input_y) =
            axp_cu_core::map_window_norm_to_input(q.x, q.y, &win, &display).map_err(map_cu_err)?;
        return Ok((
            PointerTarget {
                input_x,
                input_y,
                target_px: None,
                pre_frame: None,
                effective_dims: q.img_dims,
            },
            None,
        ));
    }
    if q.coord_space == CoordSpace::Image {
        let _ = q.img_dims.ok_or_else(|| {
            invalid_params("`image_width` and `image_height` are required for `image` coord_space")
        })?;
    }
    Ok((
        PointerTarget {
            input_x: q.x.round() as i32,
            input_y: q.y.round() as i32,
            target_px: None,
            pre_frame: None,
            effective_dims: q.img_dims,
        },
        None,
    ))
}

type EchoCoords = (f64, f64, CoordSpace, Option<(u32, u32)>);

struct PostActionOpts {
    verify_visual: bool,
    settle_ms: u64,
    max_wait_ms: u64,
    echo_crop: bool,
    diff_crop: bool,
    target_px: Option<(u32, u32)>,
    pre_frame: Option<CachedFrame>,
    echo_coords: Option<EchoCoords>,
}

async fn render_diff_crop_on_frame(
    frame: CachedFrame,
    dirty_rects: &[axp_cu_core::DirtyRect],
) -> Result<Option<DiffCropResult>, AxpError> {
    if dirty_rects.is_empty() || frame.width == 0 || frame.height == 0 {
        return Ok(None);
    }
    let min_x = dirty_rects.iter().map(|r| r.x).min().unwrap_or(0);
    let min_y = dirty_rects.iter().map(|r| r.y).min().unwrap_or(0);
    let max_x = dirty_rects
        .iter()
        .map(|r| r.x.saturating_add(r.width))
        .max()
        .unwrap_or(0);
    let max_y = dirty_rects
        .iter()
        .map(|r| r.y.saturating_add(r.height))
        .max()
        .unwrap_or(0);

    let pad = 16u32;
    let ux = min_x.saturating_sub(pad);
    let uy = min_y.saturating_sub(pad);
    let ex = max_x.saturating_add(pad).min(frame.width);
    let ey = max_y.saturating_add(pad).min(frame.height);
    let uw = ex.saturating_sub(ux).clamp(1, 768);
    let uh = ey.saturating_sub(uy).clamp(1, 768);

    let req = CropRequest {
        x: f64::from(ux),
        y: f64::from(uy),
        w: f64::from(uw),
        h: f64::from(uh),
        coord_space: CoordSpace::Image,
        img_dims: Some((frame.width, frame.height)),
        grid: false,
        format: CropFormat::Png,
    };
    let res = tokio::task::spawn_blocking(move || crop_frame(&frame, req))
        .await
        .map_err(|e| AxpError::ExecutionFailed {
            reason: format!("diff_crop task failed: {e}"),
        })?
        .map_err(|err| match err {
            CropError::InvalidParams(msg) => invalid_params(msg),
            CropError::EncodeFailed(msg) => AxpError::ExecutionFailed { reason: msg },
        })?;
    Ok(Some(DiffCropResult {
        png_base64: base64::engine::general_purpose::STANDARD.encode(&res.bytes),
        rect: res.physical_rect,
    }))
}

async fn render_echo_on_frame(
    frame: CachedFrame,
    echo_coords: Option<EchoCoords>,
    fallback_px: Option<(u32, u32)>,
) -> Result<(Option<String>, Option<Rect>), AxpError> {
    let target_px = if let Some((x, y, space, dims)) = echo_coords {
        let display = frame
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(frame.width, frame.height));
        display.to_frame_pixel(x, y, space, frame.width, frame.height, dims)
    } else {
        fallback_px
    };
    let Some((tx, ty)) = target_px else {
        return Ok((None, None));
    };
    let (b64, rect) = tokio::task::spawn_blocking(move || render_echo_crop(&frame, tx, ty))
        .await
        .map_err(|e| AxpError::ExecutionFailed {
            reason: format!("echo_crop task failed: {e}"),
        })?
        .map_err(|err| match err {
            CropError::InvalidParams(msg) => invalid_params(msg),
            CropError::EncodeFailed(msg) => AxpError::ExecutionFailed { reason: msg },
        })?;
    Ok((Some(b64), Some(rect)))
}

/// Fails the job when the input tool of the backend failed, so that the caller is not told that the
/// action was done.
fn check_input(exec: &ExecResult) -> axp_core::Result<()> {
    if exec.returncode == 0 && !exec.status.eq_ignore_ascii_case("error") {
        return Ok(());
    }
    let detail = [&exec.error, &exec.output, &exec.status]
        .into_iter()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    Err(AxpError::ExecutionFailed {
        reason: format!("input failed (exit code {}): {detail}", exec.returncode),
    })
}

fn input_output(exec: &ExecResult) -> axp_core::Result<InProcessOutput> {
    check_input(exec)?;
    InProcessOutput::json(exec)
}

async fn finalize_action<B>(
    exec: ExecResult,
    media_cache: Option<&Arc<MediaCache<B>>>,
    active_cache: Option<&Arc<MediaCache<B>>>,
    a11y_cache: Option<&Arc<A11yCache<B>>>,
    opts: PostActionOpts,
) -> axp_core::Result<InProcessOutput>
where
    B: ScreenCapture + A11yReader + Send + Sync + 'static,
{
    if let Err(err) = check_input(&exec) {
        invalidate_caches(media_cache, a11y_cache);
        return Err(err);
    }
    if opts.verify_visual {
        // Suppress MediaCache invalidate_and_prefetch(): capture_post_frame_for_verify
        // already updates MediaCache with the settled post_frame.
        if let Some(ac) = a11y_cache {
            ac.invalidate_and_prefetch();
        }
        let (Some(c), Some(pre)) = (active_cache, opts.pre_frame.as_ref()) else {
            return Err(AxpError::ExecutionFailed {
                reason: "verify_visual missing active cache or pre_frame".to_string(),
            });
        };
        let (post_frame, diff) = c
            .capture_post_frame_for_verify(pre, opts.settle_ms, opts.max_wait_ms, opts.target_px)
            .await
            .map_err(map_cu_err)?;
        let need_diff_crop =
            opts.diff_crop && diff.changed_anywhere && !diff.dirty_rects.is_empty();
        let (echo_crop_base64, echo_crop_rect) = if opts.echo_crop {
            let frame_for_echo = post_frame.clone();
            render_echo_on_frame(frame_for_echo, opts.echo_coords, opts.target_px).await?
        } else {
            (None, None)
        };
        let diff_crop = if need_diff_crop {
            render_diff_crop_on_frame(post_frame, &diff.dirty_rects).await?
        } else {
            None
        };
        return InProcessOutput::json(&VerifiedActionResult {
            exec,
            visual_diff: Some(diff),
            echo_crop_base64,
            echo_crop_rect,
            diff_crop,
        });
    }

    invalidate_caches(media_cache, a11y_cache);
    if opts.echo_crop
        && let Some(c) = active_cache
    {
        let post_frame = if media_cache.is_some() {
            c.get_or_refresh().await.map_err(map_cu_err)?
        } else {
            c.refresh_force().await.map_err(map_cu_err)?
        };
        let (echo_crop_base64, echo_crop_rect) =
            render_echo_on_frame(post_frame, opts.echo_coords, opts.target_px).await?;
        return InProcessOutput::json(&VerifiedActionResult {
            exec,
            visual_diff: None,
            echo_crop_base64,
            echo_crop_rect,
            diff_crop: None,
        });
    }

    InProcessOutput::json(&exec)
}

fn require_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, AxpError> {
    args.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params(format!("missing or non-string field `{field}`")))
}

fn require_non_empty_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, AxpError> {
    let val = require_str(args, field)?;
    if val.trim().is_empty() {
        return Err(invalid_params(format!("`{field}` must not be empty")));
    }
    Ok(val)
}

fn optional_str<'a>(args: &'a Value, field: &str) -> Result<Option<&'a str>, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(invalid_params(format!("field `{field}` must be a string"))),
    }
}

fn optional_bool(args: &Value, field: &str) -> Result<Option<bool>, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(invalid_params(format!("field `{field}` must be a boolean"))),
    }
}

fn optional_u64(args: &Value, field: &str) -> Result<Option<u64>, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(val) => val.as_u64().map(Some).ok_or_else(|| {
            invalid_params(format!("field `{field}` must be a non-negative integer"))
        }),
    }
}

fn optional_u64_range(
    args: &Value,
    field: &str,
    min: u64,
    max: u64,
) -> Result<Option<u64>, AxpError> {
    match optional_u64(args, field)? {
        None => Ok(None),
        Some(val) if (min..=max).contains(&val) => Ok(Some(val)),
        Some(val) => Err(invalid_params(format!(
            "`{field}` value {val} out of range [{min}, {max}]"
        ))),
    }
}

fn optional_stale_mode(args: &Value) -> Result<StaleMode, AxpError> {
    match optional_str(args, "stale_mode")? {
        None => Ok(StaleMode::default()),
        Some(raw) => StaleMode::from_str(raw).map_err(map_cu_err),
    }
}

fn dry_run_output(capability: &str, args: &Value) -> axp_core::Result<InProcessOutput> {
    InProcessOutput::json(&json!({
        "dry_run": true,
        "planned": {
            "capability": capability,
            "params": args
        }
    }))
}

fn require_keys(args: &Value) -> Result<Vec<String>, AxpError> {
    let arr = args
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_params("missing or non-array field `keys`"))?;
    if arr.is_empty() {
        return Err(invalid_params("`keys` must contain at least one key"));
    }
    let mut keys = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let s = item
            .as_str()
            .ok_or_else(|| invalid_params(format!("`keys[{idx}]` must be a string")))?;
        if s.trim().is_empty() {
            return Err(invalid_params(format!("`keys[{idx}]` must not be empty")));
        }
        keys.push(s.to_string());
    }
    Ok(keys)
}

/// Builds a [`PluginRegistry`] from CLI plugin names, normalizing case and
/// whitespace and deduplicating repeated entries.
pub fn build_plugin_registry(names: &[String]) -> Result<PluginRegistry, String> {
    #[cfg_attr(
        not(any(
            feature = "plugin-office",
            feature = "plugin-browser",
            feature = "plugin-voice"
        )),
        allow(unused_mut)
    )]
    let mut registry = PluginRegistry::new();
    let mut seen = HashSet::new();

    for raw_name in names {
        let name = raw_name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err(
                "plugin name must not be empty; supported plugins: office, browser, voice"
                    .to_string(),
            );
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        match name.as_str() {
            "office" => {
                #[cfg(feature = "plugin-office")]
                {
                    registry
                        .register(Arc::new(axp_cu_plugin_office::OfficePlugin::new()))
                        .map_err(|e| format!("failed to register plugin 'office': {e}"))?;
                }
                #[cfg(not(feature = "plugin-office"))]
                {
                    return Err(
                        "plugin 'office' requested but axp-cu-server was built without feature 'plugin-office'"
                            .to_string(),
                    );
                }
            }
            "browser" => {
                #[cfg(feature = "plugin-browser")]
                {
                    registry
                        .register(Arc::new(axp_cu_plugin_browser::BrowserPlugin::new()))
                        .map_err(|e| format!("failed to register plugin 'browser': {e}"))?;
                }
                #[cfg(not(feature = "plugin-browser"))]
                {
                    return Err(
                        "plugin 'browser' requested but axp-cu-server was built without feature 'plugin-browser'"
                            .to_string(),
                    );
                }
            }
            "voice" => {
                #[cfg(feature = "plugin-voice")]
                {
                    registry
                        .register(Arc::new(axp_cu_plugin_voice::VoicePlugin))
                        .map_err(|e| format!("failed to register plugin 'voice': {e}"))?;
                }
                #[cfg(not(feature = "plugin-voice"))]
                {
                    return Err(
                        "plugin 'voice' requested but axp-cu-server was built without feature 'plugin-voice'"
                            .to_string(),
                    );
                }
            }
            other => {
                return Err(format!(
                    "unknown plugin '{other}'; supported plugins: office, browser, voice"
                ));
            }
        }
    }

    Ok(registry)
}

fn invalidate_caches<B>(
    media_cache: Option<&Arc<MediaCache<B>>>,
    a11y_cache: Option<&Arc<A11yCache<B>>>,
) where
    B: ScreenCapture + A11yReader + Send + Sync + 'static,
{
    if let Some(cache) = media_cache {
        cache.invalidate_and_prefetch();
    }
    if let Some(cache) = a11y_cache {
        cache.invalidate_and_prefetch();
    }
}

#[cfg(test)]
pub(crate) fn build_cu_provider<B>(backend: Arc<B>) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    build_cu_provider_with_plugins(backend, &PluginRegistry::new())
}

/// Builds the app-agnostic AXP computer-use provider and mounts any
/// registered Layer-3 [`CuPlugin`](axp_cu_core::CuPlugin) capabilities.
#[cfg(test)]
pub fn build_cu_provider_with_plugins<B>(
    backend: Arc<B>,
    plugins: &PluginRegistry,
) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    build_cu_provider_with_plugins_and_cache(backend, plugins, None, None)
}

/// Builds the app-agnostic AXP computer-use provider, mounts Layer-3
/// [`CuPlugin`](axp_cu_core::CuPlugin) capabilities, and optionally triggers
/// `invalidate_and_prefetch()` on the media and accessibility caches after
/// successful mutating operations.
#[allow(dead_code)]
pub fn build_cu_provider_with_plugins_and_cache<B>(
    backend: Arc<B>,
    plugins: &PluginRegistry,
    media_cache: Option<Arc<MediaCache<B>>>,
    a11y_cache: Option<Arc<A11yCache<B>>>,
) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    build_cu_provider_with_options(backend, plugins, media_cache, a11y_cache, false)
}

/// Builds the app-agnostic AXP computer-use provider with optional Layer-3
/// plugins, [`MediaCache`] and [`A11yCache`] integration, and `dry_run` mode.
fn annotations_read_only() -> CapabilityAnnotations {
    CapabilityAnnotations::new()
        .with_read_only(true)
        .with_idempotent(true)
}

fn annotations_destructive() -> CapabilityAnnotations {
    CapabilityAnnotations::new().with_destructive(true)
}

fn annotations_destructive_idempotent() -> CapabilityAnnotations {
    CapabilityAnnotations::new()
        .with_destructive(true)
        .with_idempotent(true)
}

fn annotations_idempotent_motion() -> CapabilityAnnotations {
    CapabilityAnnotations::new().with_idempotent(true)
}

pub fn build_cu_provider_with_options<B>(
    backend: Arc<B>,
    plugins: &PluginRegistry,
    media_cache: Option<Arc<MediaCache<B>>>,
    a11y_cache: Option<Arc<A11yCache<B>>>,
    dry_run: bool,
) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + A11yReader + ShellExecutor + Send + Sync + 'static,
{
    let mut builder = InProcessProvider::builder("axp_cu");

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_click",
            "Click at screen coordinates (x, y) on the desktop",
            "ui_click(x: number, y: number, coord_space?: string, image_width?: integer, image_height?: integer, button?: string, double?: boolean, frame_seq?: integer, stale_mode?: string, hover_ms?: integer, verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer, echo_crop?: boolean, diff_crop?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image", "window_norm"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] },
                    "hover_ms": { "type": "integer", "minimum": 0, "maximum": MAX_HOVER_MS },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS },
                    "echo_crop": { "type": "boolean" },
                    "diff_crop": { "type": "boolean" }
                },
                "required": ["x", "y"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let x = require_coord_f64(args, "x")?;
                    let y = require_coord_f64(args, "y")?;
                    let coord_space = optional_coord_space(args)?;
                    let img_dims = optional_img_dims(args)?;
                    let button_str = optional_str(args, "button")?.unwrap_or("left");
                    let button = ClickButton::from_str(button_str).map_err(map_cu_err)?;
                    let double = optional_bool(args, "double")?.unwrap_or(false);
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let hover_ms =
                        optional_u64_range(args, "hover_ms", 0, MAX_HOVER_MS)?.unwrap_or(0);
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    let echo_crop = optional_bool(args, "echo_crop")?.unwrap_or(false);
                    let diff_crop = optional_bool(args, "diff_crop")?.unwrap_or(false);

                    let (target, active_cache) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x,
                            y,
                            coord_space,
                            img_dims,
                            verify_visual,
                            echo_crop,
                            is_dry_run,
                        },
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_click", args);
                    }
                    if hover_ms > 0 {
                        match b.mouse_move(target.input_x, target.input_y).await {
                            Ok(_) | Err(axp_cu_core::CuError::Unsupported(_)) => {}
                            Err(err) => return Err(map_cu_err(err)),
                        }
                        tokio::time::sleep(Duration::from_millis(hover_ms)).await;
                    }
                    let res = b
                        .click(target.input_x, target.input_y, button, double)
                        .await
                        .map_err(map_cu_err)?;
                    finalize_action(
                        res,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop,
                            diff_crop,
                            target_px: target.target_px,
                            pre_frame: target.pre_frame,
                            echo_coords: Some((x, y, coord_space, target.effective_dims)),
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_type",
            "Type text into the currently focused element",
            "ui_type(text: string, press_enter?: boolean, mode?: string, restore_clipboard?: boolean, verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "press_enter": { "type": "boolean" },
                    "mode": { "type": "string", "enum": ["auto", "keys", "clipboard"] },
                    "restore_clipboard": { "type": "boolean" },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS }
                },
                "required": ["text"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let text = require_str(args, "text")?;
                    let press_enter = optional_bool(args, "press_enter")?.unwrap_or(false);
                    let mode = optional_str(args, "mode")?
                        .map(TypeMode::from_str)
                        .transpose()
                        .map_err(map_cu_err)?
                        .unwrap_or_default();
                    let restore_clipboard =
                        optional_bool(args, "restore_clipboard")?.unwrap_or(false);
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    if is_dry_run {
                        return dry_run_output("ui_type", args);
                    }
                    let (active_cache, pre_frame) = if verify_visual {
                        let c = mc
                            .clone()
                            .unwrap_or_else(|| Arc::new(MediaCache::new(Arc::clone(&b))));
                        let pre = c.capture_pre_frame_for_verify().await.map_err(map_cu_err)?;
                        (Some(c), Some(pre))
                    } else {
                        (mc.clone(), None)
                    };
                    let res = b
                        .type_text_with_mode(text, press_enter, mode, restore_clipboard)
                        .await
                        .map_err(map_cu_err)?;
                    finalize_action(
                        res,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop: false,
                            diff_crop: false,
                            target_px: None,
                            pre_frame,
                            echo_coords: None,
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_hotkey",
            "Press a keyboard shortcut combination",
            "ui_hotkey(keys: string[], verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string", "minLength": 1 }
                    },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS }
                },
                "required": ["keys"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let keys = require_keys(args)?;
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    if is_dry_run {
                        return dry_run_output("ui_hotkey", args);
                    }
                    let (active_cache, pre_frame) = if verify_visual {
                        let c = mc
                            .clone()
                            .unwrap_or_else(|| Arc::new(MediaCache::new(Arc::clone(&b))));
                        let pre = c.capture_pre_frame_for_verify().await.map_err(map_cu_err)?;
                        (Some(c), Some(pre))
                    } else {
                        (mc.clone(), None)
                    };
                    let res = b.hotkey(&keys).await.map_err(map_cu_err)?;
                    finalize_action(
                        res,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop: false,
                            diff_crop: false,
                            target_px: None,
                            pre_frame,
                            echo_coords: None,
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        builder = builder.capability_with_meta(
            "ui_mouse_move",
            "Move the mouse cursor to absolute screen coordinates (x, y)",
            "ui_mouse_move(x: number, y: number, coord_space?: string, image_width?: integer, image_height?: integer, frame_seq?: integer, stale_mode?: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] }
                },
                "required": ["x", "y"]
            }),
            None,
            Some(annotations_idempotent_motion()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let x = require_coord_f64(args, "x")?;
                    let y = require_coord_f64(args, "y")?;
                    let coord_space = optional_coord_space(args)?;
                    let img_dims = optional_img_dims(args)?;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let (target, _) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x,
                            y,
                            coord_space,
                            img_dims,
                            verify_visual: false,
                            echo_crop: false,
                            is_dry_run,
                        },
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_mouse_move", args);
                    }
                    let res = b
                        .mouse_move(target.input_x, target.input_y)
                        .await
                        .map_err(map_cu_err)?;
                    input_output(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability_with_meta(
            "ui_mouse_move_rel",
            "Move the mouse cursor by relative offsets (dx, dy)",
            "ui_mouse_move_rel(dx: integer, dy: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "dx": { "type": "integer", "minimum": -32_768, "maximum": 32_767 },
                    "dy": { "type": "integer", "minimum": -32_768, "maximum": 32_767 }
                },
                "required": ["dx", "dy"]
            }),
            None,
            Some(CapabilityAnnotations::new()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let dx = require_i32_range(args, "dx", -32_768, 32_767)?;
                    let dy = require_i32_range(args, "dy", -32_768, 32_767)?;
                    if is_dry_run {
                        return dry_run_output("ui_mouse_move_rel", args);
                    }
                    let res = b.mouse_move_rel(dx, dy).await.map_err(map_cu_err)?;
                    input_output(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_mouse_down",
            "Press and hold a mouse button at screen coordinates (x, y)",
            "ui_mouse_down(x: number, y: number, coord_space?: string, image_width?: integer, image_height?: integer, button?: string, frame_seq?: integer, stale_mode?: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] }
                },
                "required": ["x", "y"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let x = require_coord_f64(args, "x")?;
                    let y = require_coord_f64(args, "y")?;
                    let coord_space = optional_coord_space(args)?;
                    let img_dims = optional_img_dims(args)?;
                    let button_str = optional_str(args, "button")?.unwrap_or("left");
                    let button = ClickButton::from_str(button_str).map_err(map_cu_err)?;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let (target, _) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x,
                            y,
                            coord_space,
                            img_dims,
                            verify_visual: false,
                            echo_crop: false,
                            is_dry_run,
                        },
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_mouse_down", args);
                    }
                    let res = b
                        .mouse_down(target.input_x, target.input_y, button)
                        .await
                        .map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    input_output(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_mouse_up",
            "Release a held mouse button at screen coordinates (x, y)",
            "ui_mouse_up(x: number, y: number, coord_space?: string, image_width?: integer, image_height?: integer, button?: string, frame_seq?: integer, stale_mode?: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] }
                },
                "required": ["x", "y"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let x = require_coord_f64(args, "x")?;
                    let y = require_coord_f64(args, "y")?;
                    let coord_space = optional_coord_space(args)?;
                    let img_dims = optional_img_dims(args)?;
                    let button_str = optional_str(args, "button")?.unwrap_or("left");
                    let button = ClickButton::from_str(button_str).map_err(map_cu_err)?;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let (target, _) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x,
                            y,
                            coord_space,
                            img_dims,
                            verify_visual: false,
                            echo_crop: false,
                            is_dry_run,
                        },
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_mouse_up", args);
                    }
                    let res = b
                        .mouse_up(target.input_x, target.input_y, button)
                        .await
                        .map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    input_output(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_mouse_drag",
            "Drag the mouse from (from_x, from_y) to (to_x, to_y)",
            "ui_mouse_drag(from_x: number, from_y: number, to_x: number, to_y: number, coord_space?: string, image_width?: integer, image_height?: integer, button?: string, duration_ms?: integer, steps?: integer, frame_seq?: integer, stale_mode?: string, verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer, echo_crop?: boolean, diff_crop?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "from_x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "from_y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "to_x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "to_y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image", "window_norm"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "duration_ms": { "type": "integer", "minimum": 0, "maximum": 10_000 },
                    "steps": { "type": "integer", "minimum": 1, "maximum": 200 },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS },
                    "echo_crop": { "type": "boolean" },
                    "diff_crop": { "type": "boolean" }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let from_x = require_coord_f64(args, "from_x")?;
                    let from_y = require_coord_f64(args, "from_y")?;
                    let to_x = require_coord_f64(args, "to_x")?;
                    let to_y = require_coord_f64(args, "to_y")?;
                    let coord_space = optional_coord_space(args)?;
                    let img_dims = optional_img_dims(args)?;
                    let button_str = optional_str(args, "button")?.unwrap_or("left");
                    let button = ClickButton::from_str(button_str).map_err(map_cu_err)?;
                    let duration_ms = u32::try_from(
                        optional_u64_range(args, "duration_ms", 0, 10_000)?.unwrap_or(250),
                    )
                    .map_err(|_| invalid_params("`duration_ms` out of range"))?;
                    let steps = u16::try_from(
                        optional_u64_range(args, "steps", 1, 200)?.unwrap_or(10),
                    )
                    .map_err(|_| invalid_params("`steps` out of range"))?;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    let echo_crop = optional_bool(args, "echo_crop")?.unwrap_or(false);
                    let diff_crop = optional_bool(args, "diff_crop")?.unwrap_or(false);

                    let (from_target, _) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x: from_x,
                            y: from_y,
                            coord_space,
                            img_dims,
                            verify_visual: false,
                            echo_crop: false,
                            is_dry_run,
                        },
                    )
                    .await?;
                    let (to_target, active_cache) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x: to_x,
                            y: to_y,
                            coord_space,
                            img_dims,
                            verify_visual,
                            echo_crop,
                            is_dry_run,
                        },
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_mouse_drag", args);
                    }
                    let res = b
                        .mouse_drag(
                            from_target.input_x,
                            from_target.input_y,
                            to_target.input_x,
                            to_target.input_y,
                            button,
                            duration_ms,
                            steps,
                        )
                        .await
                        .map_err(map_cu_err)?;
                    finalize_action(
                        res,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop,
                            diff_crop,
                            target_px: to_target.target_px,
                            pre_frame: to_target.pre_frame,
                            echo_coords: Some((to_x, to_y, coord_space, to_target.effective_dims)),
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_drag_path",
            "Drag the mouse along 2..=256 waypoints with button held",
            "ui_drag_path(points: array, coord_space?: string, image_width?: integer, image_height?: integer, button?: string, duration_ms?: integer, frame_seq?: integer, stale_mode?: string, verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer, diff_crop?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "points": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": 256,
                        "items": {
                            "type": "object",
                            "properties": {
                                "x": { "type": "number" },
                                "y": { "type": "number" }
                            },
                            "required": ["x", "y"]
                        }
                    },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image", "window_norm"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "duration_ms": { "type": "integer", "minimum": 0, "maximum": 10000 },
                    "frame_seq": { "type": "integer", "minimum": 1 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": 5000 },
                    "diff_crop": { "type": "boolean" }
                },
                "required": ["points"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    if is_dry_run {
                        return dry_run_output("ui_drag_path", args);
                    }
                    let raw_pts = args
                        .get("points")
                        .and_then(Value::as_array)
                        .ok_or_else(|| invalid_params("missing or non-array field `points`"))?;
                    if raw_pts.len() < 2 || raw_pts.len() > 256 {
                        return Err(invalid_params(format!(
                            "`points` must contain 2..=256 waypoints, got {}",
                            raw_pts.len()
                        )));
                    }
                    let mut parsed_pts = Vec::with_capacity(raw_pts.len());
                    for (idx, pt) in raw_pts.iter().enumerate() {
                        let px = pt
                            .get("x")
                            .and_then(Value::as_f64)
                            .ok_or_else(|| invalid_params(format!("points[{idx}].x must be a number")))?;
                        let py = pt
                            .get("y")
                            .and_then(Value::as_f64)
                            .ok_or_else(|| invalid_params(format!("points[{idx}].y must be a number")))?;
                        parsed_pts.push((px, py));
                    }

                    let coord_space = optional_coord_space(args)?;
                    if coord_space != CoordSpace::WindowNorm {
                        for (idx, &(px, py)) in parsed_pts.iter().enumerate() {
                            if !px.is_finite()
                                || !py.is_finite()
                                || !(-32_768.0..=32_767.0).contains(&px)
                                || !(-32_768.0..=32_767.0).contains(&py)
                            {
                                return Err(invalid_params(format!(
                                    "points[{idx}] coordinates must be finite and in [-32768, 32767], got ({px}, {py})"
                                )));
                            }
                        }
                    }
                    let img_dims = optional_img_dims(args)?;
                    let button = match optional_str(args, "button")? {
                        Some(raw) => raw.parse::<ClickButton>().map_err(map_cu_err)?,
                        None => ClickButton::Left,
                    };
                    let duration_ms = optional_u64_range(args, "duration_ms", 0, 10_000)?
                        .unwrap_or(300) as u32;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    let diff_crop = optional_bool(args, "diff_crop")?.unwrap_or(false);

                    let active_cache = if let Some(c) = mc.as_ref() {
                        Some(Arc::clone(c))
                    } else if verify_visual {
                        Some(Arc::new(MediaCache::new(Arc::clone(&b))))
                    } else {
                        None
                    };
                    let frame = match active_cache.as_ref() {
                        Some(c) => Some(c.get_or_refresh().await.map_err(map_cu_err)?),
                        None => None,
                    };
                    let display = frame
                        .as_ref()
                        .and_then(|f| f.display)
                        .unwrap_or_else(|| {
                            frame
                                .as_ref()
                                .map(|f| DisplayGeometry::from_dimensions(f.width, f.height))
                                .unwrap_or_else(|| DisplayGeometry::from_dimensions(1920, 1080))
                        });

                    let mapped_pts = if coord_space == CoordSpace::WindowNorm {
                        let win = b
                            .active_window()
                            .await
                            .map_err(map_cu_err)?
                            .ok_or_else(|| {
                                invalid_params("no active window available for window_norm")
                            })?;
                        let mut out = Vec::with_capacity(parsed_pts.len());
                        for &(px, py) in &parsed_pts {
                            out.push(
                                axp_cu_core::map_window_norm_to_input(px, py, &win, &display)
                                    .map_err(map_cu_err)?,
                            );
                        }
                        out
                    } else {
                        let effective_dims = img_dims.or_else(|| {
                            frame
                                .as_ref()
                                .and_then(|f| mc.as_ref().and_then(|c| c.frame_meta_by_seq(f.seq)))
                                .and_then(|m| m.last_served_dims)
                        });
                        if coord_space == CoordSpace::Image && effective_dims.is_none() {
                            return Err(invalid_params(
                                "`image_width` and `image_height` are required for `image` coord_space when no prior observed image dimensions exist",
                            ));
                        }
                        parsed_pts
                            .iter()
                            .copied()
                            .map(|(px, py)| {
                                display.to_input_coords(px, py, coord_space, effective_dims)
                            })
                            .collect()
                    };

                    if let (Some(seq), Some(c), Some(f)) =
                        (frame_seq, active_cache.as_ref(), frame.as_ref())
                    {
                        let effective_dims = img_dims
                            .or_else(|| c.frame_meta_by_seq(seq).and_then(|m| m.last_served_dims))
                            .or_else(|| {
                                c.frame_meta_by_seq(f.seq).and_then(|m| m.last_served_dims)
                            });
                        let (check_x, check_y, check_space) =
                            if coord_space == CoordSpace::WindowNorm {
                                (
                                    f64::from(mapped_pts[0].0),
                                    f64::from(mapped_pts[0].1),
                                    match display.input_space {
                                        axp_cu_core::InputCoordSpace::LogicalPoints => {
                                            CoordSpace::Logical
                                        }
                                        axp_cu_core::InputCoordSpace::PhysicalPixels => {
                                            CoordSpace::Physical
                                        }
                                    },
                                )
                            } else {
                                (parsed_pts[0].0, parsed_pts[0].1, coord_space)
                            };
                        if c.is_region_stale_in_space(
                            seq,
                            check_x,
                            check_y,
                            check_space,
                            effective_dims,
                            stale_mode,
                        ) {
                            return Err(invalid_params(format!(
                                "stale_target: screen region around ({}, {}) changed since frame_seq {seq}",
                                parsed_pts[0].0, parsed_pts[0].1
                            )));
                        }
                    }

                    let exec = b
                        .mouse_drag_path(&mapped_pts, button, duration_ms)
                        .await
                        .map_err(map_cu_err)?;
                    finalize_action(
                        exec,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop: false,
                            diff_crop,
                            target_px: None,
                            pre_frame: frame,
                            echo_coords: None,
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_key_press",
            "Press and release a single key with optional hold duration",
            "ui_key_press(key: string, hold_ms?: integer, verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string", "minLength": 1 },
                    "hold_ms": { "type": "integer", "minimum": 0, "maximum": 10_000 },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS }
                },
                "required": ["key"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let key = require_str(args, "key")?;
                    let hold_ms = u32::try_from(
                        optional_u64_range(args, "hold_ms", 0, 10_000)?.unwrap_or(0),
                    )
                    .map_err(|_| invalid_params("`hold_ms` out of range"))?;
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    if is_dry_run {
                        return dry_run_output("ui_key_press", args);
                    }
                    let (active_cache, pre_frame) = if verify_visual {
                        let c = mc
                            .clone()
                            .unwrap_or_else(|| Arc::new(MediaCache::new(Arc::clone(&b))));
                        let pre = c.capture_pre_frame_for_verify().await.map_err(map_cu_err)?;
                        (Some(c), Some(pre))
                    } else {
                        (mc.clone(), None)
                    };
                    let res = b.key_press(key, hold_ms).await.map_err(map_cu_err)?;
                    finalize_action(
                        res,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop: false,
                            diff_crop: false,
                            target_px: None,
                            pre_frame,
                            echo_coords: None,
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_key_down",
            "Press and hold a keyboard key without releasing it",
            "ui_key_down(key: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string", "minLength": 1 }
                },
                "required": ["key"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let key = require_str(args, "key")?;
                    if is_dry_run {
                        return dry_run_output("ui_key_down", args);
                    }
                    let res = b.key_down(key).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    input_output(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_key_up",
            "Release a previously held keyboard key",
            "ui_key_up(key: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "key": { "type": "string", "minLength": 1 }
                },
                "required": ["key"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let key = require_str(args, "key")?;
                    if is_dry_run {
                        return dry_run_output("ui_key_up", args);
                    }
                    let res = b.key_up(key).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    input_output(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_release_all",
            "Release all currently held mouse buttons and keyboard keys",
            "ui_release_all() -> object",
            json!({
                "type": "object",
                "properties": {}
            }),
            None,
            Some(annotations_idempotent_motion()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    if is_dry_run {
                        return dry_run_output("ui_release_all", args);
                    }
                    let res = b.release_all_inputs().await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    input_output(&res)
                })
            },
        );
    }
    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_scroll",
            "Scroll at screen coordinates (x, y)",
            "ui_scroll(x: number, y: number, clicks: integer, coord_space?: string, image_width?: integer, image_height?: integer, frame_seq?: integer, stale_mode?: string, verify_visual?: boolean, settle_ms?: integer, max_wait_ms?: integer, echo_crop?: boolean, diff_crop?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "clicks": { "type": "integer", "minimum": MIN_SCROLL_CLICKS, "maximum": MAX_SCROLL_CLICKS },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image", "window_norm"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "stale_mode": { "type": "string", "enum": ["structural", "strict", "off"] },
                    "verify_visual": { "type": "boolean" },
                    "settle_ms": { "type": "integer", "minimum": 0, "maximum": MAX_SETTLE_MS },
                    "max_wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS },
                    "echo_crop": { "type": "boolean" },
                    "diff_crop": { "type": "boolean" }
                },
                "required": ["x", "y", "clicks"]
            }),
            None,
            Some(CapabilityAnnotations::new()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let x = require_coord_f64(args, "x")?;
                    let y = require_coord_f64(args, "y")?;
                    let coord_space = optional_coord_space(args)?;
                    let img_dims = optional_img_dims(args)?;
                    let clicks =
                        require_i32_range(args, "clicks", MIN_SCROLL_CLICKS, MAX_SCROLL_CLICKS)?;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let stale_mode = optional_stale_mode(args)?;
                    let verify_visual = optional_bool(args, "verify_visual")?.unwrap_or(false);
                    let settle_ms = optional_u64_range(args, "settle_ms", 0, MAX_SETTLE_MS)?
                        .unwrap_or(DEFAULT_SETTLE_MS);
                    let max_wait_ms = optional_u64_range(args, "max_wait_ms", 0, MAX_WAIT_MS)?
                        .unwrap_or(DEFAULT_MAX_WAIT_MS);
                    let echo_crop = optional_bool(args, "echo_crop")?.unwrap_or(false);
                    let diff_crop = optional_bool(args, "diff_crop")?.unwrap_or(false);

                    let (target, active_cache) = resolve_pointer_target(
                        &b,
                        mc.as_ref(),
                        PointerQuery {
                            frame_seq,
                            stale_mode,
                            x,
                            y,
                            coord_space,
                            img_dims,
                            verify_visual,
                            echo_crop,
                            is_dry_run,
                        },
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_scroll", args);
                    }
                    let res = b
                        .scroll(target.input_x, target.input_y, clicks)
                        .await
                        .map_err(map_cu_err)?;
                    finalize_action(
                        res,
                        mc.as_ref(),
                        active_cache.as_ref(),
                        ac.as_ref(),
                        PostActionOpts {
                            verify_visual,
                            settle_ms,
                            max_wait_ms,
                            echo_crop,
                            diff_crop,
                            target_px: target.target_px,
                            pre_frame: target.pre_frame,
                            echo_coords: Some((x, y, coord_space, target.effective_dims)),
                        },
                    )
                    .await
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_a11y_invoke",
            "Invoke a background UI element by accessibility node ID without stealing focus",
            "ui_a11y_invoke(node_id: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "string", "minLength": 1 }
                },
                "required": ["node_id"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let node_id = require_non_empty_str(args, "node_id")?;
                    if is_dry_run {
                        return dry_run_output("ui_a11y_invoke", args);
                    }
                    b.a11y_invoke(node_id).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&json!({
                        "status": "ok",
                        "node_id": node_id,
                    }))
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "ui_a11y_set_value",
            "Set text value on a background UI element by accessibility node ID without stealing focus",
            "ui_a11y_set_value(node_id: string, text: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "node_id": { "type": "string", "minLength": 1 },
                    "text": { "type": "string" }
                },
                "required": ["node_id", "text"]
            }),
            None,
            Some(annotations_destructive_idempotent()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let node_id = require_non_empty_str(args, "node_id")?;
                    let text = require_str(args, "text")?;
                    if is_dry_run {
                        return dry_run_output("ui_a11y_set_value", args);
                    }
                    b.a11y_set_value(node_id, text).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&json!({
                        "status": "ok",
                        "node_id": node_id,
                    }))
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "shell_exec",
            "Execute a bash shell command directly inside the Ubuntu guest VM",
            "shell_exec(command: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "minLength": 1 }
                },
                "required": ["command"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let cmd = require_non_empty_str(args, "command")?;
                    if is_dry_run {
                        return dry_run_output("shell_exec", args);
                    }
                    let res = b.exec_shell(cmd).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability_with_meta(
            "screen_capture",
            "Capture a PNG screenshot of the desktop",
            "screen_capture() -> { mime_type: string, image_base64: string }",
            json!({
                "type": "object",
                "properties": {}
            }),
            None,
            Some(annotations_read_only()),
            move |_args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let shot = b.capture_screen().await.map_err(map_cu_err)?;
                    let (mime_type, encoded) =
                        encode_screenshot_for_tool(shot.bytes, shot.mime_type).await?;
                    InProcessOutput::json(&json!({
                        "mime_type": mime_type,
                        "image_base64": encoded
                    }))
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability_with_meta(
            "screen_monitors",
            "Lists connected monitors with IDs, names, primary flag, and physical/logical DisplayGeometry.",
            "screen_monitors() -> { monitors: MonitorInfo[] }",
            json!({
                "type": "object",
                "properties": {}
            }),
            None,
            Some(annotations_read_only()),
            move |_args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let monitors = b.list_monitors().await.map_err(map_cu_err)?;
                    InProcessOutput::json(&json!({ "monitors": monitors }))
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        builder = builder.capability_with_meta(
            "screen_observe",
            "Capture current screen image, sequence number, display geometry, cursor state, and active window",
            "screen_observe(q?: integer, max_w?: integer, include_image?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "q": { "type": "integer", "minimum": 1, "maximum": 100 },
                    "max_w": { "type": "integer", "minimum": 64, "maximum": 3840 },
                    "include_image": { "type": "boolean" }
                }
            }),
            None,
            Some(annotations_read_only()),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                Box::pin(async move {
                    let q = optional_u64(args, "q")?.unwrap_or(75).clamp(1, 100) as u8;
                    let max_w = optional_u64(args, "max_w")?.unwrap_or(1280).clamp(64, 3840) as u32;
                    let include_image = optional_bool(args, "include_image")?.unwrap_or(true);
                    let cache = mc
                        .clone()
                        .unwrap_or_else(|| Arc::new(MediaCache::new(Arc::clone(&b))));
                    let frame = cache.get_or_refresh().await.map_err(map_cu_err)?;
                    let (img_w, img_h) = observed_image_dims(frame.width, frame.height, max_w);
                    cache.record_served_dims(frame.seq, img_w, img_h);

                    let image_base64 = if include_image {
                        let jpeg = cache
                            .get_encoded_jpeg(&frame, q, max_w)
                            .await
                            .map_err(|e| AxpError::ExecutionFailed { reason: e })?;
                        Some(encode_bytes_base64(jpeg).await?)
                    } else {
                        None
                    };

                    let cursor = b.cursor_state().await.unwrap_or(None);
                    let active_window = b.active_window().await.unwrap_or(None);
                    let (phys_w, phys_h) = frame
                        .display
                        .map(|d| d.effective_physical_size())
                        .filter(|&(w, h)| w > 0 && h > 0)
                        .unwrap_or((frame.width, frame.height));

                    InProcessOutput::json(&ScreenObservePayload {
                        seq: frame.seq,
                        timestamp_ms: frame.timestamp_ms,
                        mime_type: "image/jpeg",
                        image_width: img_w,
                        image_height: img_h,
                        physical_width: phys_w,
                        physical_height: phys_h,
                        display: frame.display,
                        cursor,
                        active_window,
                        image_base64,
                    })
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        builder = builder.capability_with_meta(
            "screen_crop",
            "Capture lossless high-resolution crop of a screen region with optional coordinate ruler grid",
            "screen_crop(x: number, y: number, w: number, h: number, coord_space?: string, image_width?: integer, image_height?: integer, frame_seq?: integer, allow_recapture?: boolean, grid?: boolean, format?: string, q?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "w": { "type": "number", "exclusiveMinimum": 0, "maximum": 32_767 },
                    "h": { "type": "number", "exclusiveMinimum": 0, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "frame_seq": { "type": "integer", "minimum": 0 },
                    "allow_recapture": { "type": "boolean" },
                    "grid": { "type": "boolean" },
                    "format": { "type": "string", "enum": ["png", "jpeg"] },
                    "q": { "type": "integer", "minimum": 1, "maximum": 100 }
                },
                "required": ["x", "y", "w", "h"]
            }),
            None,
            Some(annotations_read_only()),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                Box::pin(async move {
                    let x = require_coord_f64(args, "x")?;
                    let y = require_coord_f64(args, "y")?;
                    let w = require_positive_f64(args, "w")?;
                    let h = require_positive_f64(args, "h")?;
                    let coord_space = optional_coord_space(args)?;
                    let explicit_dims = optional_img_dims(args)?;
                    let frame_seq = optional_u64(args, "frame_seq")?;
                    let allow_recapture = optional_bool(args, "allow_recapture")?.unwrap_or(false);
                    let grid = optional_bool(args, "grid")?.unwrap_or(true);
                    let mut format = CropFormat::parse(
                        optional_str(args, "format")?.unwrap_or("png"),
                    )
                    .map_err(invalid_params)?;
                    if let CropFormat::Jpeg { ref mut quality } = format
                        && let Some(q) = optional_u64(args, "q")?
                    {
                        *quality = q.clamp(1, 100) as u8;
                    }

                    let cache = mc
                        .clone()
                        .unwrap_or_else(|| Arc::new(MediaCache::new(Arc::clone(&b))));

                    let frame = if let Some(req_seq) = frame_seq {
                        if let Some(found) = cache.frame_by_seq(req_seq) {
                            found
                        } else if allow_recapture {
                            cache.get_or_refresh().await.map_err(map_cu_err)?
                        } else {
                            return Err(invalid_params(format!(
                                "stale_frame: requested frame_seq {req_seq} evicted from cache; pass allow_recapture=true to recapture"
                            )));
                        }
                    } else {
                        cache.get_or_refresh().await.map_err(map_cu_err)?
                    };

                    let img_dims = explicit_dims.or_else(|| {
                        cache
                            .frame_meta_by_seq(frame.seq)
                            .and_then(|m| m.last_served_dims)
                    });

                    let req = CropRequest {
                        x,
                        y,
                        w,
                        h,
                        coord_space,
                        img_dims,
                        grid,
                        format,
                    };
                    let seq = frame.seq;
                    let (crop, image_base64) = tokio::task::spawn_blocking(move || {
                        let crop = crop_frame(&frame, req)?;
                        let encoded = base64::engine::general_purpose::STANDARD.encode(&crop.bytes);
                        Ok::<_, CropError>((crop, encoded))
                    })
                    .await
                    .map_err(|e| AxpError::ExecutionFailed {
                        reason: format!("crop task failed: {e}"),
                    })?
                    .map_err(|err| match err {
                        CropError::InvalidParams(msg) => invalid_params(msg),
                        CropError::EncodeFailed(msg) => AxpError::ExecutionFailed { reason: msg },
                    })?;

                    InProcessOutput::json(&ScreenCropPayload {
                        seq,
                        mime_type: crop.mime_type,
                        width: crop.width,
                        height: crop.height,
                        gutter_px: crop.gutter_px,
                        coord_space: crop.coord_space,
                        crop_origin: crop.crop_origin,
                        logical_rect: crop.logical_rect,
                        physical_rect: crop.physical_rect,
                        image_base64,
                    })
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability_with_meta(
            "resource_inspect_state",
            "Inspect file existence, size, mtime, lock files, open process handles, and recommended coherence sync strategy",
            "resource_inspect_state(path: string) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 }
                },
                "required": ["path"]
            }),
            None,
            Some(annotations_read_only()),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let path = require_non_empty_str(args, "path")?;
                    let state = crate::coherence::inspect_resource(b.as_ref(), path)
                        .await
                        .map_err(map_cu_err)?;
                    InProcessOutput::json(&state)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability_with_meta(
            "resource_coherent_exec",
            "Mutate resource coherently: close owner, run command, reopen, and optionally verify postconditions",
            "resource_coherent_exec(path?: string, command: string, reopen?: boolean, verify_command?: string, readiness_command?: string, verify_timeout_ms?: integer, verify_poll_interval_ms?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "command": { "type": "string", "minLength": 1 },
                    "reopen": { "type": "boolean" },
                    "verify_command": { "type": "string", "minLength": 1 },
                    "readiness_command": { "type": "string", "minLength": 1 },
                    "verify_timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_POSTCONDITION_TIMEOUT_MS
                    },
                    "verify_poll_interval_ms": {
                        "type": "integer",
                        "minimum": MIN_POSTCONDITION_POLL_MS,
                        "maximum": MAX_POSTCONDITION_POLL_MS
                    }
                },
                "required": ["command"]
            }),
            None,
            Some(annotations_destructive()),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let path = optional_str(args, "path")?;
                    let command = require_non_empty_str(args, "command")?;
                    let reopen = optional_bool(args, "reopen")?;
                    let verify_command = optional_str(args, "verify_command")?;
                    let readiness_command = optional_str(args, "readiness_command")?;
                    let verify_timeout_ms = optional_u64(args, "verify_timeout_ms")?;
                    let verify_poll_interval_ms = optional_u64(args, "verify_poll_interval_ms")?;

                    let postcondition = if verify_command.is_some()
                        || readiness_command.is_some()
                        || verify_timeout_ms.is_some()
                        || verify_poll_interval_ms.is_some()
                    {
                        let spec = PostconditionSpec {
                            verify_command: verify_command.map(str::to_owned),
                            readiness_command: readiness_command.map(str::to_owned),
                            timeout_ms: verify_timeout_ms
                                .unwrap_or(DEFAULT_POSTCONDITION_TIMEOUT_MS),
                            poll_interval_ms: verify_poll_interval_ms
                                .unwrap_or(DEFAULT_POSTCONDITION_POLL_MS),
                        };
                        spec.validate().map_err(map_cu_err)?;
                        Some(spec)
                    } else {
                        None
                    };

                    if is_dry_run {
                        return dry_run_output("resource_coherent_exec", args);
                    }

                    let res = crate::coherence::execute_coherently(
                        b.as_ref(),
                        path,
                        command,
                        reopen,
                        postcondition.as_ref(),
                    )
                    .await
                    .map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    let mut registered_caps: HashSet<String> =
        CORE_CAPABILITIES.into_iter().map(str::to_owned).collect();

    for plugin in plugins.plugins() {
        for cap in plugin.capabilities() {
            if cap.name.trim().is_empty() {
                return Err(invalid_params("plugin capability name must not be empty"));
            }
            if !registered_caps.insert(cap.name.clone()) {
                return Err(invalid_params(format!(
                    "duplicate capability registration: `{}`",
                    cap.name
                )));
            }
            let b = Arc::clone(&backend);
            let p = Arc::clone(plugin);
            let mc = media_cache.clone();
            let ac = a11y_cache.clone();
            let cap_name = cap.name.clone();
            let signature = format!("{}(...) -> object", cap.name);
            let annotations = if plugin.is_read_only(&cap.name) {
                annotations_read_only()
            } else {
                annotations_destructive()
            };
            builder = builder.capability_with_meta(
                &cap.name,
                &cap.description,
                &signature,
                cap.input_schema,
                None,
                Some(annotations),
                move |args, ctx| {
                    let b = Arc::clone(&b);
                    let p = Arc::clone(&p);
                    let mc = mc.clone();
                    let ac = ac.clone();
                    let cap_name = cap_name.clone();
                    let is_dry_run = dry_run || ctx.dry_run;
                    let read_only = p.is_read_only(&cap_name);
                    Box::pin(async move {
                        if is_dry_run && !read_only {
                            return dry_run_output(&cap_name, args);
                        }
                        let res = p
                            .invoke(&cap_name, args.clone(), b.as_ref())
                            .await
                            .map_err(map_cu_err)?;
                        if !read_only {
                            invalidate_caches(mc.as_ref(), ac.as_ref());
                        }
                        InProcessOutput::json(&res)
                    })
                },
            );
        }
    }

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use axp_core::Provider as _;
    use axp_cu_core::{
        BoxFuture, CuPlugin, CuResult, ExecResult, PluginCapabilitySpec, PluginMetadata, Screenshot,
    };

    struct Dummy;

    impl ScreenCapture for Dummy {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl InputInjector for Dummy {
        fn click(
            &self,
            _x: i32,
            _y: i32,
            _button: ClickButton,
            _double: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn type_text(
            &self,
            _text: &str,
            _press_enter: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn scroll(&self, _x: i32, _y: i32, _clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl ShellExecutor for Dummy {
        fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl A11yReader for Dummy {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
            Box::pin(async { unreachable!() })
        }
    }

    struct MockPlugin;

    #[async_trait]
    impl CuPlugin for MockPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "mock".to_string(),
                version: "0.1.0".to_string(),
                description: "Mock Layer-3 plugin".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![PluginCapabilitySpec {
                name: "mock_custom_action".to_string(),
                description: "Run a mock plugin action".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": { "target": { "type": "string" } }
                }),
            }]
        }

        async fn invoke(
            &self,
            capability: &str,
            params: Value,
            _shell: &dyn ShellExecutor,
        ) -> CuResult<Value> {
            Ok(json!({ "capability": capability, "params": params }))
        }
    }

    #[test]
    fn build_cu_provider_registers_cleanly() {
        let provider = build_cu_provider(Arc::new(Dummy)).expect("core provider builds");
        let entries = provider.index().expect("provider index");
        for entry in &entries {
            assert!(
                !entry.desc.is_empty() && entry.desc.len() <= 120,
                "description for {} out of bounds ({} chars)",
                entry.name,
                entry.desc.len()
            );
        }
        let mut caps: Vec<String> = entries.into_iter().map(|c| c.name).collect();
        caps.sort();
        assert_eq!(
            caps,
            vec![
                "resource_coherent_exec",
                "resource_inspect_state",
                "screen_capture",
                "screen_crop",
                "screen_monitors",
                "screen_observe",
                "shell_exec",
                "ui_a11y_invoke",
                "ui_a11y_set_value",
                "ui_click",
                "ui_drag_path",
                "ui_hotkey",
                "ui_key_down",
                "ui_key_press",
                "ui_key_up",
                "ui_mouse_down",
                "ui_mouse_drag",
                "ui_mouse_move",
                "ui_mouse_move_rel",
                "ui_mouse_up",
                "ui_release_all",
                "ui_scroll",
                "ui_type",
            ]
        );

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all core capabilities pass AXP DescriptionQuality");
    }

    #[tokio::test]
    async fn new_input_capabilities_validate_and_support_dry_run() {
        let provider = build_cu_provider_with_options(
            Arc::new(Dummy),
            &PluginRegistry::new(),
            None,
            None,
            true,
        )
        .expect("dry-run provider builds");
        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };

        for (cap, args) in [
            ("ui_mouse_move", json!({ "x": 10.5, "y": 20.5 })),
            ("ui_mouse_move_rel", json!({ "dx": -5, "dy": 12 })),
            (
                "ui_mouse_down",
                json!({ "x": 10, "y": 20, "button": "right" }),
            ),
            (
                "ui_mouse_up",
                json!({ "x": 10, "y": 20, "button": "right" }),
            ),
            (
                "ui_mouse_drag",
                json!({ "from_x": 10, "from_y": 20, "to_x": 100, "to_y": 200, "steps": 5 }),
            ),
            ("ui_key_press", json!({ "key": "Return", "hold_ms": 50 })),
            ("ui_key_down", json!({ "key": "Shift_L" })),
            ("ui_key_up", json!({ "key": "Shift_L" })),
            ("ui_release_all", json!({})),
            (
                "ui_type",
                json!({ "text": "hello", "mode": "clipboard", "restore_clipboard": true }),
            ),
            ("ui_click", json!({ "x": 10, "y": 20, "hover_ms": 25 })),
        ] {
            let out = provider
                .invoke_in_process(cap, &args, ctx.clone())
                .await
                .unwrap_or_else(|e| panic!("{cap} dry_run failed: {e}"));
            let parsed = out.result.expect("json output");
            assert_eq!(parsed["dry_run"], json!(true));
            assert_eq!(parsed["planned"]["capability"], json!(cap));
        }
    }

    #[test]
    fn build_cu_provider_with_plugins_mounts_plugin_capabilities() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Arc::new(MockPlugin))
            .expect("register mock plugin");

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("provider with plugins builds");
        let caps: Vec<String> = provider
            .index()
            .expect("provider index")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(caps.len(), CORE_CAPABILITIES.len() + 1);
        assert!(caps.iter().any(|c| c == "mock_custom_action"));
    }

    struct CoreCollisionPlugin;

    #[async_trait]
    impl CuPlugin for CoreCollisionPlugin {
        fn metadata(&self) -> PluginMetadata {
            PluginMetadata {
                name: "core-collision".to_string(),
                version: "0.1.0".to_string(),
                description: "Attempts to override core capability".to_string(),
            }
        }

        fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
            vec![PluginCapabilitySpec {
                name: "ui_click".to_string(),
                description: "Conflicting core capability".to_string(),
                input_schema: json!({ "type": "object" }),
            }]
        }

        async fn invoke(
            &self,
            _capability: &str,
            _params: Value,
            _shell: &dyn ShellExecutor,
        ) -> CuResult<Value> {
            Ok(json!({}))
        }
    }

    #[test]
    fn build_cu_provider_with_plugins_rejects_core_capability_collision() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Arc::new(CoreCollisionPlugin))
            .expect("registry accepts non-duplicate plugin capability");

        let err = match build_cu_provider_with_plugins(Arc::new(Dummy), &registry) {
            Ok(_) => panic!("core capability collision must fail"),
            Err(err) => err,
        };
        assert!(matches!(err, AxpError::InvalidParams { .. }));
    }

    #[test]
    fn build_plugin_registry_empty_yields_zero_plugins_and_core_caps() {
        let registry = build_plugin_registry(&[]).expect("empty plugin list");
        assert!(registry.plugins().is_empty());

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("core provider builds");
        let caps = provider.index().expect("provider index");
        assert_eq!(caps.len(), CORE_CAPABILITIES.len());
    }

    #[cfg(feature = "plugin-office")]
    #[test]
    fn build_plugin_registry_office_mounts_and_passes_description_quality() {
        let registry = build_plugin_registry(&["office".into(), "office".into()])
            .expect("office plugin registry");
        assert_eq!(registry.plugins().len(), 1);

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("provider with office plugin builds");
        let caps: Vec<String> = provider
            .index()
            .expect("provider index")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(caps.len(), CORE_CAPABILITIES.len() + 6);
        for expected in [
            "office_inspect_sheet",
            "office_edit_cells",
            "office_inspect_doc",
            "office_edit_doc",
            "office_inspect_slides",
            "office_edit_slides",
        ] {
            assert!(
                caps.iter().any(|c| c == expected),
                "missing expected capability {expected}"
            );
        }

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all 12 capabilities pass AXP DescriptionQuality");
    }

    #[cfg(feature = "plugin-browser")]
    #[test]
    fn build_plugin_registry_browser_mounts_and_passes_description_quality() {
        let registry = build_plugin_registry(&["browser".into(), "browser".into()])
            .expect("browser plugin registry");
        assert_eq!(registry.plugins().len(), 1);

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("provider with browser plugin builds");
        let caps: Vec<String> = provider
            .index()
            .expect("provider index")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(caps.len(), CORE_CAPABILITIES.len() + 8);
        for expected in [
            "browser_tabs",
            "browser_navigate",
            "browser_dom_snapshot",
            "browser_click",
            "browser_type",
            "browser_eval",
            "browser_screenshot",
            "browser_wait",
        ] {
            assert!(
                caps.iter().any(|c| c == expected),
                "missing expected capability {expected}"
            );
        }

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all 16 capabilities pass AXP DescriptionQuality");
    }

    #[cfg(feature = "plugin-voice")]
    #[test]
    fn build_plugin_registry_voice_mounts_and_passes_description_quality() {
        let registry = build_plugin_registry(&["voice".into()]).expect("voice plugin registry");
        assert_eq!(registry.plugins().len(), 1);

        let provider = build_cu_provider_with_plugins(Arc::new(Dummy), &registry)
            .expect("provider with voice plugin builds");
        let caps: Vec<String> = provider
            .index()
            .expect("provider index")
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(caps.len(), CORE_CAPABILITIES.len() + 7);
        for expected in [
            "voice_inspect_audio",
            "voice_resample",
            "voice_transcribe",
            "voice_speak",
            "voice_tts_voices",
            "voice_vad",
            "voice_smart_turn",
        ] {
            assert!(
                caps.iter().any(|c| c == expected),
                "missing expected capability {expected}"
            );
        }

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all voice capabilities pass AXP DescriptionQuality");
    }

    #[cfg(feature = "plugin-office")]
    #[test]
    fn build_plugin_registry_normalizes_case_whitespace_and_dedups() {
        let registry =
            build_plugin_registry(&[" Office ".into(), "OFFICE".into(), "office".into()])
                .expect("normalized office plugin registry");
        assert_eq!(registry.plugins().len(), 1);
    }

    #[test]
    fn build_plugin_registry_empty_name_returns_err() {
        for bad in ["", "   ", "\t\n"] {
            let err = match build_plugin_registry(&[bad.into()]) {
                Ok(_) => panic!("empty plugin name must fail"),
                Err(err) => err,
            };
            assert!(err.contains("empty"));
        }
    }

    #[test]
    fn build_plugin_registry_unknown_returns_err() {
        let err = match build_plugin_registry(&["  Unknown ".into()]) {
            Ok(_) => panic!("unknown plugin must fail"),
            Err(err) => err,
        };
        assert!(err.contains("unknown"));
        assert!(err.contains("office"));
    }

    struct RecordingBackend {
        raw: std::sync::Mutex<axp_cu_core::RawFrame>,
        clicks: std::sync::atomic::AtomicUsize,
        scrolls: std::sync::atomic::AtomicUsize,
        captures: std::sync::atomic::AtomicUsize,
    }

    impl RecordingBackend {
        fn new(bgra: [u8; 4]) -> Self {
            let mut bytes = Vec::with_capacity(64 * 64 * 4);
            for _ in 0..(64 * 64) {
                bytes.extend_from_slice(&bgra);
            }
            Self {
                raw: std::sync::Mutex::new(axp_cu_core::RawFrame {
                    width: 64,
                    height: 64,
                    format: axp_cu_core::PixelFormat::Bgra8,
                    bytes,
                    display: None,
                }),
                clicks: std::sync::atomic::AtomicUsize::new(0),
                scrolls: std::sync::atomic::AtomicUsize::new(0),
                captures: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl ScreenCapture for RecordingBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            self.captures
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes: b"png".to_vec(),
                    width: None,
                    height: None,
                })
            })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::RawFrame>>> {
            let frame = self.raw.lock().expect("raw lock").clone();
            Box::pin(async move { Ok(Some(frame)) })
        }
    }

    impl InputInjector for RecordingBackend {
        fn click(
            &self,
            _x: i32,
            _y: i32,
            _button: ClickButton,
            _double: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            self.clicks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                })
            })
        }

        fn type_text(
            &self,
            _text: &str,
            _press_enter: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                })
            })
        }

        fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                })
            })
        }

        fn scroll(&self, _x: i32, _y: i32, _clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            self.scrolls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                })
            })
        }
    }

    impl ShellExecutor for RecordingBackend {
        fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                })
            })
        }
    }

    impl A11yReader for RecordingBackend {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
            Box::pin(async { unreachable!() })
        }
    }

    #[test]
    fn a_failed_input_command_fails_the_job() {
        let exec = |status: &str, error: &str, returncode| ExecResult {
            status: status.to_string(),
            output: String::new(),
            error: error.to_string(),
            returncode,
        };
        assert!(input_output(&exec("ok", "", 0)).is_ok());
        assert!(input_output(&exec("error", "", 0)).is_err());
        let err = input_output(&exec("error", "Can't open display\n", 1))
            .expect_err("exit code 1 must fail");
        assert!(err.to_string().contains("Can't open display"), "{err}");
    }

    #[tokio::test]
    async fn frame_seq_rejects_stale_click_and_scroll() {
        let backend = Arc::new(RecordingBackend::new([20, 20, 20, 255]));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);

        // Mutate structural region around (50, 50) (>30% of 25x25 patch) while leaving (10, 10) unchanged.
        {
            let mut raw = backend.raw.lock().expect("raw lock");
            for y in 40..60 {
                for x in 40..60 {
                    let idx = (y * 64 + x) * 4;
                    raw.bytes[idx] = 240;
                    raw.bytes[idx + 1] = 240;
                    raw.bytes[idx + 2] = 240;
                }
            }
        }
        let f2 = cache.refresh_force().await.expect("frame 2");
        assert_eq!(f2.seq, 2);

        let provider = build_cu_provider_with_options(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(Arc::clone(&cache)),
            None,
            false,
        )
        .expect("provider");

        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };
        // Stale click at (50, 50) against frame_seq 1 must fail.
        let click_err = provider
            .invoke_in_process(
                "ui_click",
                &json!({ "x": 50, "y": 50, "frame_seq": 1 }),
                ctx.clone(),
            )
            .await
            .expect_err("stale click must fail");
        assert!(click_err.to_string().contains("stale_target"));
        assert_eq!(backend.clicks.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Stale scroll at (50, 50) against frame_seq 1 must fail.
        let scroll_err = provider
            .invoke_in_process(
                "ui_scroll",
                &json!({ "x": 50, "y": 50, "clicks": 3, "frame_seq": 1 }),
                ctx.clone(),
            )
            .await
            .expect_err("stale scroll must fail");
        assert!(scroll_err.to_string().contains("stale_target"));
        assert_eq!(backend.scrolls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Unchanged region (10, 10) against frame_seq 1 succeeds.
        provider
            .invoke_in_process(
                "ui_click",
                &json!({ "x": 10, "y": 10, "frame_seq": 1 }),
                ctx,
            )
            .await
            .expect("unchanged click succeeds");
        assert_eq!(backend.clicks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dry_run_validates_skips_mutations_and_allows_read_only() {
        let backend = Arc::new(RecordingBackend::new([30, 30, 30, 255]));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let provider = build_cu_provider_with_options(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(Arc::clone(&cache)),
            None,
            true,
        )
        .expect("dry-run provider");

        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };

        // Invalid params (out of -32768..=32767) still rejected in dry-run mode.
        assert!(
            provider
                .invoke_in_process("ui_click", &json!({ "x": -40_000, "y": 10 }), ctx.clone())
                .await
                .is_err()
        );

        // Signed negative virtual-desktop coordinates and f64 numbers are accepted in dry-run mode.
        provider
            .invoke_in_process("ui_click", &json!({ "x": -50.5, "y": 10.25 }), ctx.clone())
            .await
            .expect("signed f64 dry-run click");

        // Valid mutating call returns dry_run plan without calling backend.
        let out = provider
            .invoke_in_process("ui_click", &json!({ "x": 10, "y": 20 }), ctx.clone())
            .await
            .expect("dry-run click");
        assert_eq!(backend.clicks.load(std::sync::atomic::Ordering::SeqCst), 0);
        let parsed = out.result.expect("dry-run json result");
        assert_eq!(parsed["dry_run"], json!(true));
        assert_eq!(parsed["planned"]["capability"], json!("ui_click"));
        assert_eq!(parsed["planned"]["params"], json!({ "x": 10, "y": 20 }));

        // Read-only screen_capture still executes on backend.
        let shot_out = provider
            .invoke_in_process("screen_capture", &json!({}), ctx)
            .await
            .expect("read-only screen_capture");
        assert_eq!(
            backend.captures.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        let shot_json = shot_out.result.expect("shot json result");
        assert_eq!(shot_json["mime_type"], json!("image/png"));
        assert!(shot_json["image_base64"].is_string());
    }

    struct FailingCaptureBackend;

    impl ScreenCapture for FailingCaptureBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async { Err(CuError::Backend("display disconnected".to_string())) })
        }
    }

    impl InputInjector for FailingCaptureBackend {
        fn click(
            &self,
            _x: i32,
            _y: i32,
            _button: ClickButton,
            _double: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!("click must not run when capture fails") })
        }

        fn type_text(
            &self,
            _text: &str,
            _press_enter: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }

        fn scroll(&self, _x: i32, _y: i32, _clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!("scroll must not run when capture fails") })
        }
    }

    impl ShellExecutor for FailingCaptureBackend {
        fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { unreachable!() })
        }
    }

    impl A11yReader for FailingCaptureBackend {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
            Box::pin(async { unreachable!() })
        }
    }

    #[tokio::test]
    async fn frame_seq_check_propagates_capture_failure_as_execution_failed() {
        let backend = Arc::new(FailingCaptureBackend);
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let provider = build_cu_provider_with_plugins_and_cache(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(cache),
            None,
        )
        .expect("provider");

        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };

        let click_err = provider
            .invoke_in_process(
                "ui_click",
                &json!({ "x": 10, "y": 20, "frame_seq": 1 }),
                ctx.clone(),
            )
            .await
            .expect_err("click must fail on capture error");
        assert!(
            matches!(click_err, AxpError::ExecutionFailed { .. }),
            "expected ExecutionFailed, got {click_err:?}"
        );

        let scroll_err = provider
            .invoke_in_process(
                "ui_scroll",
                &json!({ "x": 10, "y": 20, "clicks": 3, "frame_seq": 1 }),
                ctx,
            )
            .await
            .expect_err("scroll must fail on capture error");
        assert!(
            matches!(scroll_err, AxpError::ExecutionFailed { .. }),
            "expected ExecutionFailed, got {scroll_err:?}"
        );
    }

    #[tokio::test]
    async fn ui_click_resolves_f64_signed_and_coord_spaces_and_observe_crop_work() {
        use axp_cu_core::{CursorShape, CursorState, InputCoordSpace, WindowInfo};

        struct CoordBackend {
            raw: axp_cu_core::RawFrame,
            last_click: std::sync::Mutex<Option<(i32, i32)>>,
        }

        impl ScreenCapture for CoordBackend {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async { unreachable!() })
            }
            fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::RawFrame>>> {
                let f = self.raw.clone();
                Box::pin(async move { Ok(Some(f)) })
            }
            fn cursor_state(&self) -> BoxFuture<'_, CuResult<Option<CursorState>>> {
                Box::pin(async {
                    Ok(Some(CursorState {
                        x: 100,
                        y: 200,
                        coord_space: InputCoordSpace::LogicalPoints,
                        shape: Some(CursorShape::Pointer),
                    }))
                })
            }
            fn active_window(&self) -> BoxFuture<'_, CuResult<Option<WindowInfo>>> {
                Box::pin(async {
                    Ok(Some(WindowInfo {
                        title: "Editor".to_string(),
                        bounds: Some(Rect {
                            x: 0,
                            y: 0,
                            width: 1000,
                            height: 500,
                        }),
                        focused: true,
                        coord_space: InputCoordSpace::LogicalPoints,
                        window_id: None,
                        app_name: None,
                        pid: None,
                        process_start_time_ms: None,
                    }))
                })
            }
        }

        impl InputInjector for CoordBackend {
            fn click(
                &self,
                x: i32,
                y: i32,
                _button: ClickButton,
                _double: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                *self.last_click.lock().expect("lock") = Some((x, y));
                Box::pin(async {
                    Ok(ExecResult {
                        status: "ok".to_string(),
                        output: String::new(),
                        error: String::new(),
                        returncode: 0,
                    })
                })
            }
            fn type_text(
                &self,
                _text: &str,
                _press_enter: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
            fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
            fn scroll(
                &self,
                _x: i32,
                _y: i32,
                _clicks: i32,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
        }

        impl ShellExecutor for CoordBackend {
            fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
        }

        impl A11yReader for CoordBackend {
            fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
                Box::pin(async { unreachable!() })
            }
        }

        let display = DisplayGeometry {
            origin_x: -100,
            origin_y: 0,
            width_pt: 1000,
            height_pt: 500,
            scale_factor: 2.0,
            physical_origin_x: -200,
            physical_origin_y: 0,
            physical_width: 2000,
            physical_height: 1000,
            input_space: InputCoordSpace::LogicalPoints,
        };
        let backend = Arc::new(CoordBackend {
            raw: axp_cu_core::RawFrame {
                width: 200,
                height: 100,
                format: axp_cu_core::PixelFormat::Rgb8,
                bytes: vec![64u8; 200 * 100 * 3],
                display: Some(display),
            },
            last_click: std::sync::Mutex::new(None),
        });
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let provider = build_cu_provider_with_options(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(Arc::clone(&cache)),
            None,
            false,
        )
        .expect("provider");

        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };

        // screen_observe returns seq, cursor, active_window, and records served dims.
        let obs = provider
            .invoke_in_process("screen_observe", &json!({ "max_w": 100 }), ctx.clone())
            .await
            .expect("screen_observe")
            .result
            .expect("json");
        assert_eq!(obs["seq"], json!(1));
        assert_eq!(obs["image_width"], json!(100));
        assert_eq!(obs["image_height"], json!(50));
        assert_eq!(obs["cursor"]["x"], json!(100));
        assert_eq!(obs["active_window"]["title"], json!("Editor"));
        assert!(obs["image_base64"].is_string());

        // screen_crop with grid=true returns gutter_px=28 and encoded PNG.
        let crop_out = provider
            .invoke_in_process(
                "screen_crop",
                &json!({ "x": 0.0, "y": 0.0, "w": 50.0, "h": 25.0, "coord_space": "image", "grid": true }),
                ctx.clone(),
            )
            .await
            .expect("screen_crop")
            .result
            .expect("json");
        assert_eq!(crop_out["gutter_px"], json!(28));
        assert_eq!(crop_out["seq"], json!(1));
        assert!(crop_out["image_base64"].is_string());

        // norm1000 (500.0, 500.0) -> logical (-100 + 500, 0 + 250) = (400, 250).
        provider
            .invoke_in_process(
                "ui_click",
                &json!({ "x": 500.0, "y": 500.0, "coord_space": "norm1000" }),
                ctx,
            )
            .await
            .expect("norm1000 click");
        assert_eq!(*backend.last_click.lock().expect("lock"), Some((400, 250)));
    }

    #[tokio::test]
    async fn provider_wires_verify_visual_echo_crop_stale_mode_and_hover_ms() {
        struct VerifyBackend {
            raw: std::sync::Mutex<axp_cu_core::RawFrame>,
            raw_captures: std::sync::atomic::AtomicUsize,
        }

        impl VerifyBackend {
            fn new() -> Self {
                let mut bytes = Vec::with_capacity(200 * 200 * 4);
                for _ in 0..(200 * 200) {
                    bytes.extend_from_slice(&[25, 25, 25, 255]);
                }
                Self {
                    raw: std::sync::Mutex::new(axp_cu_core::RawFrame {
                        width: 200,
                        height: 200,
                        format: axp_cu_core::PixelFormat::Bgra8,
                        bytes,
                        display: Some(DisplayGeometry::from_dimensions(200, 200)),
                    }),
                    raw_captures: std::sync::atomic::AtomicUsize::new(0),
                }
            }

            fn paint_rect(&self, x0: usize, y0: usize, x1: usize, y1: usize, bgr: [u8; 3]) {
                let mut raw = self.raw.lock().expect("lock");
                for y in y0..y1 {
                    for x in x0..x1 {
                        let idx = (y * 200 + x) * 4;
                        raw.bytes[idx] = bgr[0];
                        raw.bytes[idx + 1] = bgr[1];
                        raw.bytes[idx + 2] = bgr[2];
                    }
                }
            }
        }

        impl ScreenCapture for VerifyBackend {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async { unreachable!() })
            }
            fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::RawFrame>>> {
                self.raw_captures
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let frame = self.raw.lock().expect("lock").clone();
                Box::pin(async move { Ok(Some(frame)) })
            }
        }

        impl InputInjector for VerifyBackend {
            fn click(
                &self,
                x: i32,
                y: i32,
                _button: ClickButton,
                _double: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                let ux = x.max(0) as usize;
                let uy = y.max(0) as usize;
                self.paint_rect(
                    ux,
                    uy,
                    (ux + 20).min(200),
                    (uy + 20).min(200),
                    [240, 240, 240],
                );
                Box::pin(async {
                    Ok(ExecResult {
                        status: "ok".to_string(),
                        output: String::new(),
                        error: String::new(),
                        returncode: 0,
                    })
                })
            }
            fn type_text(
                &self,
                _text: &str,
                _press_enter: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                self.paint_rect(10, 10, 30, 30, [200, 100, 50]);
                Box::pin(async {
                    Ok(ExecResult {
                        status: "ok".to_string(),
                        output: String::new(),
                        error: String::new(),
                        returncode: 0,
                    })
                })
            }
            fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async {
                    Ok(ExecResult {
                        status: "ok".to_string(),
                        output: String::new(),
                        error: String::new(),
                        returncode: 0,
                    })
                })
            }
            fn scroll(
                &self,
                _x: i32,
                _y: i32,
                _clicks: i32,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                self.paint_rect(100, 100, 140, 140, [50, 220, 50]);
                Box::pin(async {
                    Ok(ExecResult {
                        status: "ok".to_string(),
                        output: String::new(),
                        error: String::new(),
                        returncode: 0,
                    })
                })
            }
        }

        impl ShellExecutor for VerifyBackend {
            fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
        }

        impl A11yReader for VerifyBackend {
            fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
                Box::pin(async { unreachable!() })
            }
        }

        let backend = Arc::new(VerifyBackend::new());
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);

        // Mutate a 2px caret at (50, 50) between frame 1 and frame 2.
        backend.paint_rect(50, 44, 52, 56, [250, 250, 250]);
        let f2 = cache.refresh_force().await.expect("frame 2");
        assert_eq!(f2.seq, 2);

        let provider = build_cu_provider_with_options(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(Arc::clone(&cache)),
            None,
            false,
        )
        .expect("provider");

        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: false,
        };

        // Out-of-range settle_ms / hover_ms / bad stale_mode are rejected.
        assert!(
            provider
                .invoke_in_process(
                    "ui_click",
                    &json!({ "x": 50, "y": 50, "hover_ms": 600 }),
                    ctx.clone(),
                )
                .await
                .is_err()
        );
        assert!(
            provider
                .invoke_in_process(
                    "ui_type",
                    &json!({ "text": "hi", "settle_ms": 3000 }),
                    ctx.clone(),
                )
                .await
                .is_err()
        );
        assert!(
            provider
                .invoke_in_process(
                    "ui_click",
                    &json!({ "x": 50, "y": 50, "stale_mode": "invalid" }),
                    ctx.clone(),
                )
                .await
                .is_err()
        );

        // stale_mode="strict" rejects the 2px caret against frame_seq 1.
        let strict_err = provider
            .invoke_in_process(
                "ui_click",
                &json!({ "x": 50, "y": 50, "frame_seq": 1, "stale_mode": "strict" }),
                ctx.clone(),
            )
            .await
            .expect_err("strict stale_mode must reject 2px caret");
        assert!(strict_err.to_string().contains("stale_target"));

        // Default stale_mode="structural" allows click despite 2px caret, with verify_visual + echo_crop + hover_ms.
        let captures_before = backend
            .raw_captures
            .load(std::sync::atomic::Ordering::SeqCst);
        let click_res = provider
            .invoke_in_process(
                "ui_click",
                &json!({
                    "x": 5.0,
                    "y": 5.0,
                    "coord_space": "physical",
                    "frame_seq": 1,
                    "hover_ms": 1,
                    "verify_visual": true,
                    "settle_ms": 0,
                    "max_wait_ms": 200,
                    "echo_crop": true
                }),
                ctx.clone(),
            )
            .await
            .expect("structural click with verify_visual and echo_crop")
            .result
            .expect("json");
        assert_eq!(click_res["status"], json!("ok"));
        assert_eq!(click_res["visual_diff"]["pre_seq"], json!(2));
        assert_eq!(click_res["visual_diff"]["post_seq"], json!(3));
        assert_eq!(click_res["visual_diff"]["changed_anywhere"], json!(true));
        assert_eq!(click_res["visual_diff"]["changed_near_target"], json!(true));
        assert_eq!(
            click_res["echo_crop_rect"],
            json!({ "x": 0, "y": 0, "width": 128, "height": 128 })
        );
        assert!(click_res["echo_crop_base64"].is_string());
        // Pre-frame was reused (no extra pre-capture) + 1 post-capture = +1 capture.
        assert_eq!(
            backend
                .raw_captures
                .load(std::sync::atomic::Ordering::SeqCst),
            captures_before + 1
        );
        // verify_visual suppressed invalidate_and_prefetch, so post_frame (seq 3) remains fresh in cache.
        let post_cached = cache.frame_by_seq(3).expect("post frame cached");
        assert!(cache.is_frame_fresh(&post_cached));

        // stale_mode="off" bypasses stale check even with missing frame_seq 999.
        let scroll_res = provider
            .invoke_in_process(
                "ui_scroll",
                &json!({
                    "x": 110,
                    "y": 110,
                    "clicks": 2,
                    "frame_seq": 999,
                    "stale_mode": "off",
                    "verify_visual": true,
                    "settle_ms": 0,
                    "max_wait_ms": 100,
                    "echo_crop": true
                }),
                ctx.clone(),
            )
            .await
            .expect("scroll with stale_mode off")
            .result
            .expect("json");
        assert_eq!(scroll_res["visual_diff"]["changed_anywhere"], json!(true));
        assert_eq!(
            scroll_res["visual_diff"]["changed_near_target"],
            json!(true)
        );
        assert!(scroll_res["echo_crop_base64"].is_string());

        // ui_type with verify_visual returns visual_diff with changed_near_target = null.
        let type_res = provider
            .invoke_in_process(
                "ui_type",
                &json!({ "text": "abc", "verify_visual": true, "settle_ms": 0, "max_wait_ms": 100 }),
                ctx.clone(),
            )
            .await
            .expect("type with verify_visual")
            .result
            .expect("json");
        assert_eq!(type_res["visual_diff"]["changed_anywhere"], json!(true));
        assert!(type_res["visual_diff"]["changed_near_target"].is_null());

        // ui_hotkey with verify_visual=true and unchanged screen returns changed_anywhere=false.
        let hotkey_res = provider
            .invoke_in_process(
                "ui_hotkey",
                &json!({ "keys": ["ctrl", "s"], "verify_visual": true, "settle_ms": 0, "max_wait_ms": 20 }),
                ctx.clone(),
            )
            .await
            .expect("hotkey with verify_visual")
            .result
            .expect("json");
        assert_eq!(hotkey_res["visual_diff"]["changed_anywhere"], json!(false));

        // echo_crop without verify_visual also attaches echo_crop_base64 + echo_crop_rect.
        let echo_only = provider
            .invoke_in_process(
                "ui_click",
                &json!({ "x": 100, "y": 100, "echo_crop": true }),
                ctx,
            )
            .await
            .expect("click with echo_crop only")
            .result
            .expect("json");
        assert!(echo_only["visual_diff"].is_null());
        assert!(echo_only["echo_crop_base64"].is_string());
        assert_eq!(echo_only["echo_crop_rect"]["width"], json!(128));
    }

    #[test]
    fn core_capabilities_includes_ui_drag_path() {
        assert!(CORE_CAPABILITIES.contains(&"ui_drag_path"));
    }

    #[tokio::test]
    async fn ui_drag_path_supports_window_norm_and_diff_crop() {
        let backend = Arc::new(RecordingBackend::new([0, 0, 0, 255]));
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let provider = build_cu_provider_with_plugins_and_cache(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(media_cache),
            None,
        )
        .expect("provider");
        let ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: true,
        };

        let res = provider
            .invoke_in_process(
                "ui_drag_path",
                &json!({
                    "points": [
                        { "x": 100.0, "y": 200.0 },
                        { "x": 500.0, "y": 500.0 },
                        { "x": 900.0, "y": 800.0 }
                    ],
                    "duration_ms": 20
                }),
                ctx,
            )
            .await
            .expect("ui_drag_path should succeed")
            .result
            .expect("json");
        assert_eq!(res["dry_run"], json!(true));
        assert_eq!(res["planned"]["capability"], json!("ui_drag_path"));
    }

    #[tokio::test]
    async fn ui_a11y_invoke_and_set_value_respect_dry_run_and_invalidate_caches() {
        struct A11yActionBackend {
            raw: axp_cu_core::RawFrame,
            invoked: std::sync::Mutex<Vec<String>>,
            set_values: std::sync::Mutex<Vec<(String, String)>>,
        }

        impl ScreenCapture for A11yActionBackend {
            fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
                Box::pin(async { unreachable!() })
            }

            fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<axp_cu_core::RawFrame>>> {
                let f = self.raw.clone();
                Box::pin(async move { Ok(Some(f)) })
            }
        }

        impl InputInjector for A11yActionBackend {
            fn click(
                &self,
                _x: i32,
                _y: i32,
                _button: ClickButton,
                _double: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }

            fn type_text(
                &self,
                _text: &str,
                _press_enter: bool,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }

            fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }

            fn scroll(
                &self,
                _x: i32,
                _y: i32,
                _clicks: i32,
            ) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
        }

        impl ShellExecutor for A11yActionBackend {
            fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
                Box::pin(async { unreachable!() })
            }
        }

        impl A11yReader for A11yActionBackend {
            fn read_a11y(&self) -> BoxFuture<'_, CuResult<axp_cu_core::A11ySnapshot>> {
                Box::pin(async {
                    Ok(axp_cu_core::A11ySnapshot {
                        nodes: vec![],
                        truncated: false,
                    })
                })
            }

            fn a11y_invoke(&self, node_id: &str) -> BoxFuture<'_, CuResult<()>> {
                if node_id == "fail-node" {
                    return Box::pin(async { Err(CuError::Backend("node not found".into())) });
                }
                self.invoked.lock().expect("lock").push(node_id.to_string());
                Box::pin(async { Ok(()) })
            }

            fn a11y_set_value(&self, node_id: &str, text: &str) -> BoxFuture<'_, CuResult<()>> {
                self.set_values
                    .lock()
                    .expect("lock")
                    .push((node_id.to_string(), text.to_string()));
                Box::pin(async { Ok(()) })
            }
        }

        let backend = Arc::new(A11yActionBackend {
            raw: axp_cu_core::RawFrame {
                width: 8,
                height: 8,
                format: axp_cu_core::PixelFormat::Rgb8,
                bytes: vec![0u8; 8 * 8 * 3],
                display: None,
            },
            invoked: std::sync::Mutex::new(Vec::new()),
            set_values: std::sync::Mutex::new(Vec::new()),
        });
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache =
            Arc::new(A11yCache::new(Arc::clone(&backend)).with_max_age(std::time::Duration::MAX));

        let f1 = media_cache.get_or_refresh().await.expect("warm media");
        let _ = a11y_cache.get_or_refresh().await.expect("warm a11y");
        assert!(media_cache.is_frame_fresh(&f1));
        assert!(a11y_cache.try_get_fresh().is_some());

        let provider = build_cu_provider_with_plugins_and_cache(
            Arc::clone(&backend),
            &PluginRegistry::new(),
            Some(Arc::clone(&media_cache)),
            Some(Arc::clone(&a11y_cache)),
        )
        .expect("provider");

        let dry_ctx = axp_core::InvocationContext {
            session_id: axp_proto::SessionId("s_test".to_owned()),
            job_id: axp_proto::JobId("j_test".to_owned()),
            session_extensions: Arc::new(std::collections::BTreeMap::new()),
            workspace: None,
            cwd: None,
            effective_capabilities: axp_core::CapabilitySet::default(),
            cancel_token: axp_core::CancellationToken::new(),
            byte_cap: 1024 * 1024,
            deadline: None,
            emitter: None,
            dry_run: true,
        };
        let live_ctx = axp_core::InvocationContext {
            dry_run: false,
            ..dry_ctx.clone()
        };

        // Validation rejects empty node_id or missing text even in dry-run.
        assert!(
            provider
                .invoke_in_process(
                    "ui_a11y_invoke",
                    &json!({ "node_id": "  " }),
                    dry_ctx.clone()
                )
                .await
                .is_err()
        );
        assert!(
            provider
                .invoke_in_process(
                    "ui_a11y_set_value",
                    &json!({ "node_id": "n1" }),
                    dry_ctx.clone()
                )
                .await
                .is_err()
        );

        // Dry-run succeeds without mutating backend or invalidating caches.
        let dry_invoke = provider
            .invoke_in_process(
                "ui_a11y_invoke",
                &json!({ "node_id": "btn-save" }),
                dry_ctx.clone(),
            )
            .await
            .expect("dry-run invoke")
            .result
            .expect("json");
        assert_eq!(dry_invoke["dry_run"], json!(true));
        assert_eq!(dry_invoke["planned"]["capability"], json!("ui_a11y_invoke"));

        let dry_set = provider
            .invoke_in_process(
                "ui_a11y_set_value",
                &json!({ "node_id": "input-1", "text": "" }),
                dry_ctx,
            )
            .await
            .expect("dry-run set_value with empty text")
            .result
            .expect("json");
        assert_eq!(dry_set["dry_run"], json!(true));
        assert!(backend.invoked.lock().expect("lock").is_empty());
        assert!(backend.set_values.lock().expect("lock").is_empty());
        assert!(media_cache.is_frame_fresh(&f1));
        assert!(a11y_cache.try_get_fresh().is_some());

        // Error from backend does NOT invalidate caches.
        assert!(
            provider
                .invoke_in_process(
                    "ui_a11y_invoke",
                    &json!({ "node_id": "fail-node" }),
                    live_ctx.clone(),
                )
                .await
                .is_err()
        );
        assert!(media_cache.is_frame_fresh(&f1));
        assert!(a11y_cache.try_get_fresh().is_some());

        // Live ui_a11y_invoke forwards and invalidates both caches.
        let invoke_out = provider
            .invoke_in_process(
                "ui_a11y_invoke",
                &json!({ "node_id": "btn-save" }),
                live_ctx.clone(),
            )
            .await
            .expect("live invoke")
            .result
            .expect("json");
        assert_eq!(invoke_out["status"], json!("ok"));
        assert_eq!(invoke_out["node_id"], json!("btn-save"));
        assert_eq!(*backend.invoked.lock().expect("lock"), vec!["btn-save"]);
        assert!(!media_cache.is_frame_fresh(&f1));
        assert!(a11y_cache.try_get_fresh().is_none());

        // Re-warm caches, then test ui_a11y_set_value invalidation.
        let f2 = media_cache.get_or_refresh().await.expect("re-warm media");
        let _ = a11y_cache.get_or_refresh().await.expect("re-warm a11y");
        let set_out = provider
            .invoke_in_process(
                "ui_a11y_set_value",
                &json!({ "node_id": "input-1", "text": "hello" }),
                live_ctx,
            )
            .await
            .expect("live set_value")
            .result
            .expect("json");
        assert_eq!(set_out["status"], json!("ok"));
        assert_eq!(set_out["node_id"], json!("input-1"));
        assert_eq!(
            *backend.set_values.lock().expect("lock"),
            vec![("input-1".to_string(), "hello".to_string())]
        );
        assert!(!media_cache.is_frame_fresh(&f2));
        assert!(a11y_cache.try_get_fresh().is_none());
    }

    #[test]
    fn every_builtin_and_plugin_capability_has_accurate_annotations() {
        struct MixedPlugin;

        #[async_trait]
        impl CuPlugin for MixedPlugin {
            fn metadata(&self) -> PluginMetadata {
                PluginMetadata {
                    name: "mixed".to_string(),
                    version: "0.1.0".to_string(),
                    description: "test mixed plugin".to_string(),
                }
            }

            fn is_read_only(&self, capability: &str) -> bool {
                capability == "mixed_read"
            }

            fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
                vec![
                    PluginCapabilitySpec {
                        name: "mixed_read".to_string(),
                        description: "read only".to_string(),
                        input_schema: json!({ "type": "object", "properties": {} }),
                    },
                    PluginCapabilitySpec {
                        name: "mixed_write".to_string(),
                        description: "mutating".to_string(),
                        input_schema: json!({ "type": "object", "properties": {} }),
                    },
                ]
            }

            async fn invoke(
                &self,
                _capability: &str,
                _params: Value,
                _exec: &dyn ShellExecutor,
            ) -> CuResult<Value> {
                Ok(json!({ "ok": true }))
            }
        }

        let mut plugins = PluginRegistry::new();
        plugins.register(Arc::new(MixedPlugin)).expect("register");
        let provider =
            build_cu_provider_with_plugins(Arc::new(Dummy), &plugins).expect("build provider");

        for entry in provider.index().expect("index") {
            let detail = provider.describe(&entry.name).expect("describe");
            let ann = detail
                .annotations
                .unwrap_or_else(|| panic!("capability `{}` missing annotations", entry.name));

            match entry.name.as_str() {
                "screen_capture"
                | "screen_monitors"
                | "screen_observe"
                | "screen_crop"
                | "resource_inspect_state"
                | "mixed_read" => {
                    assert!(ann.read_only, "{} should be read_only", entry.name);
                    assert!(ann.idempotent, "{} should be idempotent", entry.name);
                    assert!(!ann.destructive, "{} should not be destructive", entry.name);
                }
                "ui_mouse_move" | "ui_release_all" => {
                    assert!(!ann.read_only, "{} should not be read_only", entry.name);
                    assert!(ann.idempotent, "{} should be idempotent", entry.name);
                    assert!(!ann.destructive, "{} should not be destructive", entry.name);
                }
                "ui_mouse_move_rel" | "ui_scroll" => {
                    assert!(!ann.read_only);
                    assert!(!ann.idempotent);
                    assert!(!ann.destructive);
                }
                "ui_a11y_set_value" => {
                    assert!(!ann.read_only);
                    assert!(ann.idempotent);
                    assert!(ann.destructive);
                }
                _ => {
                    assert!(!ann.read_only, "{} should not be read_only", entry.name);
                    assert!(ann.destructive, "{} should be destructive", entry.name);
                }
            }
        }
    }

    #[tokio::test]
    async fn oversized_screenshot_falls_back_to_jpeg_under_4mib() {
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([40, 80, 120]));
        let mut png = Vec::with_capacity(INLINE_IMAGE_MAX_BYTES + 1024);
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");
        // Pad past the 4 MiB threshold after IEND so the PNG stays valid and fast to decode.
        png.resize(INLINE_IMAGE_MAX_BYTES + 64, 0);

        let (mime_type, b64) = encode_screenshot_for_tool(png, "image/png".to_owned())
            .await
            .expect("encode oversized screenshot");
        assert_eq!(mime_type, "image/jpeg");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .expect("valid base64");
        assert!(decoded.len() <= INLINE_IMAGE_MAX_BYTES);
        assert!(
            decoded.starts_with(&[0xFF, 0xD8, 0xFF]),
            "expected JPEG header"
        );
    }
}
