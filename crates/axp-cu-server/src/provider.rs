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

fn optional_usize_range(
    args: &Value,
    field: &str,
    min: usize,
    max: usize,
    default: usize,
) -> Result<usize, AxpError> {
    match args.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(val) => {
            let raw = val.as_u64().ok_or_else(|| {
                invalid_params(format!("field `{field}` must be a positive integer"))
            })?;
            let n = usize::try_from(raw)
                .map_err(|_| invalid_params(format!("`{field}` value {raw} out of range")))?;
            if !(min..=max).contains(&n) {
                return Err(invalid_params(format!(
                    "`{field}` value {n} out of range [{min}, {max}]"
                )));
            }
            Ok(n)
        }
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
        builder = builder.capability(
            "resource_coherent_exec",
            "Mutate a file coherently: close owning app, run shell command, reopen with original flags",
            "resource_coherent_exec(path: string, command: string, reopen?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "command": { "type": "string", "minLength": 1 },
                    "reopen": { "type": "boolean" }
                },
                "required": ["path", "command"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let path = require_non_empty_str(args, "path")?;
                    let command = require_non_empty_str(args, "command")?;
                    let reopen = optional_bool(args, "reopen")?;
                    let res = crate::coherence::run_coherent_shell(
                        b.as_ref(),
                        path,
                        command,
                        reopen,
                    )
                    .await
                    .map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
            "office_inspect_sheet",
            "Inspect sheets, rows, cell values, formulas, and LibreOffice lock state of an .xlsx file",
            "office_inspect_sheet(path: string, sheet?: string, start_row?: integer, max_rows?: integer) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "sheet": { "type": "string", "minLength": 1 },
                    "start_row": { "type": "integer", "minimum": 1 },
                    "max_rows": { "type": "integer", "minimum": 1, "maximum": 200 }
                },
                "required": ["path"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let path = require_non_empty_str(args, "path")?;
                    let sheet = optional_str(args, "sheet")?.filter(|s| !s.trim().is_empty());
                    let start_row = optional_usize_range(args, "start_row", 1, usize::MAX, 1)?;
                    let max_rows = optional_usize_range(args, "max_rows", 1, 200, 60)?;
                    let res = crate::office::inspect_sheet(
                        b.as_ref(),
                        path,
                        sheet,
                        start_row,
                        max_rows,
                    )
                    .await
                    .map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    {
        let b = Arc::clone(&backend);
        builder = builder.capability(
            "office_edit_cells",
            "Edit cells in an .xlsx file coherently (edits: [{\"cell\":\"B3\",\"value\":\"x\"}] or {\"B3\":\"x\"})",
            "office_edit_cells(path: string, edits: array|object, sheet?: string, reopen?: boolean) -> object",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "minLength": 1 },
                    "sheet": { "type": "string", "minLength": 1 },
                    "edits": {
                        "oneOf": [
                            {
                                "type": "array",
                                "minItems": 1,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "cell": { "type": "string", "minLength": 2 },
                                        "value": { "type": ["string", "number", "boolean"] },
                                        "formula": { "type": "string", "minLength": 1 }
                                    },
                                    "required": ["cell"]
                                }
                            },
                            {
                                "type": "object",
                                "minProperties": 1
                            }
                        ]
                    },
                    "reopen": { "type": "boolean" }
                },
                "required": ["path", "edits"]
            }),
            move |args, _ctx| {
                let b = Arc::clone(&b);
                Box::pin(async move {
                    let path = require_non_empty_str(args, "path")?;
                    let sheet = optional_str(args, "sheet")?.filter(|s| !s.trim().is_empty());
                    let reopen = optional_bool(args, "reopen")?;
                    let edits_val = args
                        .get("edits")
                        .ok_or_else(|| invalid_params("missing field `edits`"))?;
                    let edits = crate::office::parse_cell_edits(edits_val).map_err(map_cu_err)?;
                    let res =
                        crate::office::edit_cells(b.as_ref(), path, sheet, &edits, reopen)
                            .await
                            .map_err(map_cu_err)?;
                    InProcessOutput::json(&res)
                })
            },
        );
    }

    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_cu_core::{BoxFuture, CuResult, ExecResult, Screenshot};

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

    #[test]
    fn build_cu_provider_registers_cleanly() {
        assert!(build_cu_provider(Arc::new(Dummy)).is_ok());
    }
}
