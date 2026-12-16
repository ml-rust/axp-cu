use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;

use axp_core::{Error as AxpError, InProcessOutput, InProcessProvider};
use axp_cu_core::{
    A11yReader, ClickButton, CoordSpace, CuError, CursorState, DEFAULT_POSTCONDITION_POLL_MS,
    DEFAULT_POSTCONDITION_TIMEOUT_MS, DisplayGeometry, InputInjector, MAX_POSTCONDITION_POLL_MS,
    MAX_POSTCONDITION_TIMEOUT_MS, MIN_POSTCONDITION_POLL_MS, PluginRegistry, PostconditionSpec,
    Rect, ScreenCapture, ShellExecutor, WindowInfo,
};
use base64::Engine as _;
use serde::Serialize;
use serde_json::{Value, json};

use crate::a11y_cache::A11yCache;
use crate::crop::{CropError, CropFormat, CropRequest, crop_frame};
use crate::media::MediaCache;

const MIN_SCREEN_COORD: f64 = -32_768.0;
const MAX_SCREEN_COORD: f64 = 32_767.0;
const MIN_SCROLL_CLICKS: i64 = -1_000;
const MAX_SCROLL_CLICKS: i64 = 1_000;
const CORE_CAPABILITIES: [&str; 10] = [
    "ui_click",
    "ui_type",
    "ui_hotkey",
    "ui_scroll",
    "shell_exec",
    "screen_capture",
    "screen_observe",
    "screen_crop",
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
    base64: Option<String>,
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
    base64: String,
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
            other => Err(invalid_params(format!(
                "unsupported `coord_space` `{other}`; expected logical, physical, norm1000, or image"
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

async fn resolve_pointer_input_coords<B: ScreenCapture + Send + Sync + 'static>(
    cache: Option<&Arc<MediaCache<B>>>,
    frame_seq: Option<u64>,
    x: f64,
    y: f64,
    coord_space: CoordSpace,
    img_dims: Option<(u32, u32)>,
    is_dry_run: bool,
) -> Result<(i32, i32), AxpError> {
    if let (Some(seq), Some(c)) = (frame_seq, cache) {
        let frame = c.get_or_refresh().await.map_err(map_cu_err)?;
        let effective_dims = img_dims
            .or_else(|| c.frame_meta_by_seq(seq).and_then(|m| m.last_served_dims))
            .or_else(|| {
                c.frame_meta_by_seq(frame.seq)
                    .and_then(|m| m.last_served_dims)
            });
        if coord_space == CoordSpace::Image && effective_dims.is_none() {
            return Err(invalid_params(
                "`image_width` and `image_height` are required for `image` coord_space when no prior observed image dimensions exist",
            ));
        }
        if c.is_region_stale_in_space(seq, x, y, coord_space, effective_dims, 8) {
            return Err(invalid_params(format!(
                "stale_target: screen region around ({x}, {y}) changed since frame_seq {seq}"
            )));
        }
        let display = frame
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(frame.width, frame.height));
        return Ok(display.to_input_coords(x, y, coord_space, effective_dims));
    }

    if is_dry_run {
        return Ok((x.round() as i32, y.round() as i32));
    }

    if let Some(c) = cache {
        let frame = c.get_or_refresh().await.map_err(map_cu_err)?;
        let effective_dims = img_dims.or_else(|| {
            c.frame_meta_by_seq(frame.seq)
                .and_then(|m| m.last_served_dims)
        });
        if coord_space == CoordSpace::Image && effective_dims.is_none() {
            return Err(invalid_params(
                "`image_width` and `image_height` are required for `image` coord_space when no prior observed image dimensions exist",
            ));
        }
        let display = frame
            .display
            .unwrap_or_else(|| DisplayGeometry::from_dimensions(frame.width, frame.height));
        return Ok(display.to_input_coords(x, y, coord_space, effective_dims));
    }

    if coord_space == CoordSpace::Norm1000 {
        return Err(invalid_params(
            "`norm1000` coord_space requires an active screen cache",
        ));
    }
    if coord_space == CoordSpace::Image {
        let _ = img_dims.ok_or_else(|| {
            invalid_params("`image_width` and `image_height` are required for `image` coord_space")
        })?;
    }
    Ok((x.round() as i32, y.round() as i32))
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
        not(any(feature = "plugin-office", feature = "plugin-browser")),
        allow(unused_mut)
    )]
    let mut registry = PluginRegistry::new();
    let mut seen = HashSet::new();

    for raw_name in names {
        let name = raw_name.trim().to_ascii_lowercase();
        if name.is_empty() {
            return Err(
                "plugin name must not be empty; supported plugins: office, browser".to_string(),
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
            other => {
                return Err(format!(
                    "unknown plugin '{other}'; supported plugins: office, browser"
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
        builder = builder.capability(
            "ui_click",
            "Click at screen coordinates (x, y) on the desktop",
            "ui_click(x: number, y: number, coord_space?: string, image_width?: integer, image_height?: integer, button?: string, double?: boolean, frame_seq?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" },
                    "frame_seq": { "type": "integer", "minimum": 0 }
                },
                "required": ["x", "y"]
            }),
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
                    let (ix, iy) = resolve_pointer_input_coords(
                        mc.as_ref(),
                        frame_seq,
                        x,
                        y,
                        coord_space,
                        img_dims,
                        is_dry_run,
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_click", args);
                    }
                    let res = b.click(ix, iy, button, double).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_type",
            "Type text into the currently focused element",
            "ui_type(text: string, press_enter?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string" },
                    "press_enter": { "type": "boolean" }
                },
                "required": ["text"]
            }),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let text = require_str(args, "text")?;
                    let press_enter = optional_bool(args, "press_enter")?.unwrap_or(false);
                    if is_dry_run {
                        return dry_run_output("ui_type", args);
                    }
                    let res = b.type_text(text, press_enter).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_hotkey",
            "Press a keyboard shortcut combination",
            "ui_hotkey(keys: string[]) -> object",
            json!({
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string", "minLength": 1 }
                    }
                },
                "required": ["keys"]
            }),
            move |args, ctx| {
                let b = Arc::clone(&b);
                let mc = mc.clone();
                let ac = ac.clone();
                let is_dry_run = dry_run || ctx.dry_run;
                Box::pin(async move {
                    let keys = require_keys(args)?;
                    if is_dry_run {
                        return dry_run_output("ui_hotkey", args);
                    }
                    let res = b.hotkey(&keys).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
            "ui_scroll",
            "Scroll at screen coordinates (x, y)",
            "ui_scroll(x: number, y: number, clicks: integer, coord_space?: string, image_width?: integer, image_height?: integer, frame_seq?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "y": { "type": "number", "minimum": -32_768, "maximum": 32_767 },
                    "clicks": { "type": "integer", "minimum": MIN_SCROLL_CLICKS, "maximum": MAX_SCROLL_CLICKS },
                    "coord_space": { "type": "string", "enum": ["logical", "physical", "norm1000", "image"] },
                    "image_width": { "type": "integer", "minimum": 1 },
                    "image_height": { "type": "integer", "minimum": 1 },
                    "frame_seq": { "type": "integer", "minimum": 0 }
                },
                "required": ["x", "y", "clicks"]
            }),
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
                    let (ix, iy) = resolve_pointer_input_coords(
                        mc.as_ref(),
                        frame_seq,
                        x,
                        y,
                        coord_space,
                        img_dims,
                        is_dry_run,
                    )
                    .await?;
                    if is_dry_run {
                        return dry_run_output("ui_scroll", args);
                    }
                    let res = b.scroll(ix, iy, clicks).await.map_err(map_cu_err)?;
                    invalidate_caches(mc.as_ref(), ac.as_ref());
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        let ac = a11y_cache.clone();
        builder = builder.capability(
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
        builder = builder.capability(
            "screen_capture",
            "Capture a PNG screenshot of the Ubuntu desktop",
            "screen_capture() -> { mime_type: string, base64: string }",
            json!({
                "type": "object",
                "properties": {}
            }),
            move |_args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let shot = b.capture_screen().await.map_err(map_cu_err)?;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(&shot.bytes);
                    InProcessOutput::json(&json!({
                        "mime_type": shot.mime_type,
                        "base64": encoded
                    }))
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        builder = builder.capability(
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

                    let base64 = if include_image {
                        let jpeg = cache
                            .get_encoded_jpeg(&frame, q, max_w)
                            .await
                            .map_err(|e| AxpError::ExecutionFailed { reason: e })?;
                        Some(base64::engine::general_purpose::STANDARD.encode(jpeg.as_ref()))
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
                        base64,
                    })
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        let mc = media_cache.clone();
        builder = builder.capability(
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
                    let crop = tokio::task::spawn_blocking(move || crop_frame(&frame, req))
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
                        base64: base64::engine::general_purpose::STANDARD.encode(&crop.bytes),
                    })
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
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
        builder = builder.capability(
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
            builder = builder.capability(
                &cap.name,
                &cap.description,
                &signature,
                cap.input_schema,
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
                "screen_observe",
                "shell_exec",
                "ui_click",
                "ui_hotkey",
                "ui_scroll",
                "ui_type",
            ]
        );

        let mut axp_registry = axp_core::ProviderRegistry::new();
        axp_registry
            .register(Arc::new(provider))
            .expect("all core capabilities pass AXP DescriptionQuality");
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
        assert_eq!(caps.len(), 11);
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
        assert_eq!(caps.len(), 10);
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
        assert_eq!(caps.len(), 14);
        for expected in [
            "office_inspect_sheet",
            "office_edit_cells",
            "office_inspect_doc",
            "office_edit_doc",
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
        assert_eq!(caps.len(), 18);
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

    #[tokio::test]
    async fn frame_seq_rejects_stale_click_and_scroll() {
        let backend = Arc::new(RecordingBackend::new([20, 20, 20, 255]));
        let cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let f1 = cache.get_or_refresh().await.expect("frame 1");
        assert_eq!(f1.seq, 1);

        // Mutate region around (50, 50) while leaving (10, 10) unchanged.
        {
            let mut raw = backend.raw.lock().expect("raw lock");
            for y in 46..54 {
                for x in 46..54 {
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
}
