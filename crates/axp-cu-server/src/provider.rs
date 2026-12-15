use std::str::FromStr;
use std::sync::Arc;

use axp_core::{Error as AxpError, InProcessOutput, InProcessProvider};
use axp_cu_core::{ClickButton, CuError, InputInjector, ScreenCapture, ShellExecutor};
use base64::Engine as _;
use serde_json::{Value, json};

const MAX_SCREEN_COORD: i64 = 32_767;
const MIN_SCROLL_CLICKS: i64 = -1_000;
const MAX_SCROLL_CLICKS: i64 = 1_000;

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

fn require_coord(args: &Value, field: &str) -> Result<i32, AxpError> {
    require_i32_range(args, field, 0, MAX_SCREEN_COORD)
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

pub(crate) fn build_cu_provider<B>(backend: Arc<B>) -> axp_core::Result<InProcessProvider>
where
    B: InputInjector + ScreenCapture + ShellExecutor + Send + Sync + 'static,
{
    let mut builder = InProcessProvider::builder("osworld_cu");

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
            "ui_click",
            "Click at screen coordinates (x, y) on the Ubuntu desktop",
            "ui_click(x: integer, y: integer, button?: string, double?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "y": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "button": { "type": "string", "enum": ["left", "right", "middle"] },
                    "double": { "type": "boolean" }
                },
                "required": ["x", "y"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let x = require_coord(args, "x")?;
                    let y = require_coord(args, "y")?;
                    let button_str = optional_str(args, "button")?.unwrap_or("left");
                    let button = ClickButton::from_str(button_str).map_err(map_cu_err)?;
                    let double = optional_bool(args, "double")?.unwrap_or(false);
                    let res = b.click(x, y, button, double).await.map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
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
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let text = require_str(args, "text")?;
                    let press_enter = optional_bool(args, "press_enter")?.unwrap_or(false);
                    let res = b.type_text(text, press_enter).await.map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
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
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let keys = require_keys(args)?;
                    let res = b.hotkey(&keys).await.map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
            "ui_scroll",
            "Scroll at screen coordinates (x, y)",
            "ui_scroll(x: integer, y: integer, clicks: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "y": { "type": "integer", "minimum": 0, "maximum": MAX_SCREEN_COORD },
                    "clicks": { "type": "integer", "minimum": MIN_SCROLL_CLICKS, "maximum": MAX_SCROLL_CLICKS }
                },
                "required": ["x", "y", "clicks"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let x = require_coord(args, "x")?;
                    let y = require_coord(args, "y")?;
                    let clicks =
                        require_i32_range(args, "clicks", MIN_SCROLL_CLICKS, MAX_SCROLL_CLICKS)?;
                    let res = b.scroll(x, y, clicks).await.map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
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
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let cmd = require_non_empty_str(args, "command")?;
                    let res = b.exec_shell(cmd).await.map_err(map_cu_err)?;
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

    builder.build()
}
