//! [`CuPlugin`] implementation for Chrome DevTools Protocol (CDP) browser
//! automation.

use std::time::Duration;

use async_trait::async_trait;
use axp_cu_core::{
    CuError, CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, ShellExecutor,
};
use serde_json::{Value, json};
use tokio::time::Instant;
use url::Url;

use crate::cdp::{CdpSession, activate_tab, close_tab, list_targets, new_tab, resolve_target};
use crate::snapshot::capture_dom_snapshot;
use crate::url_guard::{
    DEFAULT_CDP_URL, cdp_allow_remote_from_env, cdp_http_base, validate_cdp_url,
    validate_navigation_url,
};

const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 60_000;

const DEFAULT_SNAPSHOT_MAX_NODES: usize = 200;
const MAX_SNAPSHOT_MAX_NODES: usize = 2_000;
const DEFAULT_SNAPSHOT_MAX_BYTES: usize = 32_768;
const MIN_SNAPSHOT_MAX_BYTES: usize = 256;
const MAX_SNAPSHOT_MAX_BYTES: usize = 524_288;

const DEFAULT_EVAL_MAX_BYTES: usize = 16_384;
const MIN_EVAL_MAX_BYTES: usize = 64;
const MAX_EVAL_MAX_BYTES: usize = 262_144;

const DEFAULT_POLL_MS: u64 = 100;
const MIN_POLL_MS: u64 = 20;
const MAX_POLL_MS: u64 = 2_000;

/// Layer-3 [`CuPlugin`] providing Chrome DevTools Protocol (CDP) browser
/// automation capabilities.
pub struct BrowserPlugin {
    http: reqwest::Client,
}

impl BrowserPlugin {
    /// Creates a new [`BrowserPlugin`] with a redirect-disabled HTTP client.
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { http }
    }

    async fn open_session(
        &self,
        cdp_url: &Url,
        target_id: Option<&str>,
        deadline: Instant,
        timeout: Duration,
    ) -> CuResult<(CdpSession, String)> {
        let allow_remote = cdp_allow_remote_from_env();
        let rem = remaining_or_timeout(deadline, timeout, "resolving CDP target")?;
        let target = resolve_target(&self.http, cdp_url, target_id, allow_remote, rem).await?;
        let ws_raw = target.ws_url.as_deref().ok_or_else(|| {
            CuError::Backend(format!(
                "target '{}' has no webSocketDebuggerUrl",
                target.id
            ))
        })?;
        let ws_url = Url::parse(ws_raw)
            .map_err(|err| CuError::Protocol(format!("invalid target ws_url '{ws_raw}': {err}")))?;
        let rem = remaining_or_timeout(deadline, timeout, "connecting to CDP target")?;
        let session = CdpSession::connect(&ws_url, rem).await?;
        Ok((session, target.id))
    }
}

impl Default for BrowserPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CuPlugin for BrowserPlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "browser".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            description: "Chrome DevTools Protocol (CDP) browser automation plugin".into(),
        }
    }

    fn is_read_only(&self, capability: &str) -> bool {
        matches!(capability, "browser_dom_snapshot" | "browser_screenshot")
    }

    fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
        vec![
            PluginCapabilitySpec {
                name: "browser_tabs".into(),
                description: "List, create, activate, or close browser tabs via Chrome DevTools Protocol.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "new", "activate", "close"] },
                        "url": { "type": "string" },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_navigate".into(),
                description: "Navigate a browser tab to an HTTP/HTTPS, chrome://settings, or about:blank URL via Chrome DevTools Protocol.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["url"],
                    "properties": {
                        "url": { "type": "string" },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_dom_snapshot".into(),
                description: "Capture a pruned accessibility DOM snapshot with ref IDs and password redaction.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "max_nodes": { "type": "integer", "minimum": 1, "maximum": 2000 },
                        "max_bytes": { "type": "integer", "minimum": 256, "maximum": 524288 },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_click".into(),
                description: "Click a DOM element by CSS selector or viewport coordinates in a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "selector": { "type": "string" },
                        "x": { "type": "number", "minimum": 0 },
                        "y": { "type": "number", "minimum": 0 },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_type".into(),
                description: "Type text into a DOM element or focused target in a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["text"],
                    "properties": {
                        "text": { "type": "string" },
                        "selector": { "type": "string" },
                        "clear": { "type": "boolean" },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_eval".into(),
                description: "Evaluate a JavaScript expression in a browser tab with output size limits.".into(),
                input_schema: json!({
                    "type": "object",
                    "required": ["expression"],
                    "properties": {
                        "expression": { "type": "string" },
                        "max_bytes": { "type": "integer", "minimum": 64, "maximum": 262144 },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_screenshot".into(),
                description: "Capture a PNG or JPEG screenshot of a browser tab, with optional JPEG quality and full-page mode.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "format": { "type": "string", "enum": ["png", "jpeg"] },
                        "quality": { "type": "integer", "minimum": 1, "maximum": 100 },
                        "full_page": { "type": "boolean" },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "browser_wait".into(),
                description: "Wait for a CSS selector or JavaScript condition to become truthy in a browser tab.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "selector": { "type": "string" },
                        "expression": { "type": "string" },
                        "poll_ms": { "type": "integer", "minimum": 20, "maximum": 2000 },
                        "target_id": { "type": "string" },
                        "cdp_url": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 60000 }
                    }
                }),
            },
        ]
    }

    async fn invoke(
        &self,
        capability: &str,
        params: Value,
        _shell: &dyn ShellExecutor,
    ) -> CuResult<Value> {
        let cdp_url = resolve_cdp_url(&params)?;
        let timeout = parse_timeout(&params)?;
        let target_id = optional_target_id(&params)?;

        match capability {
            "browser_tabs" => {
                self.handle_tabs(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_navigate" => {
                self.handle_navigate(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_dom_snapshot" => {
                self.handle_dom_snapshot(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_click" => {
                self.handle_click(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_type" => {
                self.handle_type(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_eval" => {
                self.handle_eval(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_screenshot" => {
                self.handle_screenshot(&cdp_url, &params, target_id, timeout)
                    .await
            }
            "browser_wait" => {
                self.handle_wait(&cdp_url, &params, target_id, timeout)
                    .await
            }
            other => Err(CuError::InvalidInput(format!(
                "unknown browser capability '{other}'"
            ))),
        }
    }
}

impl BrowserPlugin {
    async fn handle_tabs(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let http_base = cdp_http_base(cdp_url)?;
        let action = optional_non_empty_str(params, "action")?.unwrap_or("list");

        match action {
            "list" => {
                let targets = list_targets(&self.http, &http_base, timeout).await?;
                Ok(json!({ "action": "list", "tabs": targets }))
            }
            "new" => {
                let nav_url = match optional_non_empty_str(params, "url")? {
                    Some(raw) => Some(validate_navigation_url(raw)?.to_string()),
                    None => None,
                };
                let tab = new_tab(&self.http, &http_base, nav_url.as_deref(), timeout).await?;
                Ok(json!({ "action": "new", "tab": tab }))
            }
            "activate" => {
                let id = target_id.ok_or_else(|| {
                    CuError::InvalidInput("target_id is required for action 'activate'".into())
                })?;
                activate_tab(&self.http, &http_base, id, timeout).await?;
                Ok(json!({ "action": "activate", "target_id": id, "ok": true }))
            }
            "close" => {
                let id = target_id.ok_or_else(|| {
                    CuError::InvalidInput("target_id is required for action 'close'".into())
                })?;
                close_tab(&self.http, &http_base, id, timeout).await?;
                Ok(json!({ "action": "close", "target_id": id, "ok": true }))
            }
            other => Err(CuError::InvalidInput(format!(
                "unsupported browser_tabs action '{other}'; expected list, new, activate, or close"
            ))),
        }
    }

    async fn handle_navigate(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let raw_url = require_non_empty_str(params, "url")?;
        let nav_url = validate_navigation_url(raw_url)?;
        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;

        let rem = deadline.saturating_duration_since(Instant::now());
        if !rem.is_zero() {
            let _ = session.call("Page.enable", json!({}), rem).await;
        }
        let rem = remaining_or_timeout(deadline, timeout, "browser_navigate")?;
        let result = session
            .call("Page.navigate", json!({ "url": nav_url.as_str() }), rem)
            .await?;

        Ok(json!({
            "target_id": resolved_id,
            "url": nav_url.as_str(),
            "frame_id": result.get("frameId").cloned().unwrap_or(Value::Null),
        }))
    }

    async fn handle_dom_snapshot(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let max_nodes = parse_usize_range(
            params,
            "max_nodes",
            DEFAULT_SNAPSHOT_MAX_NODES,
            1,
            MAX_SNAPSHOT_MAX_NODES,
        )?;
        let max_bytes = parse_usize_range(
            params,
            "max_bytes",
            DEFAULT_SNAPSHOT_MAX_BYTES,
            MIN_SNAPSHOT_MAX_BYTES,
            MAX_SNAPSHOT_MAX_BYTES,
        )?;

        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;
        let rem = remaining_or_timeout(deadline, timeout, "browser_dom_snapshot")?;
        let mut snapshot = capture_dom_snapshot(&mut session, max_nodes, max_bytes, rem).await?;
        if let Some(obj) = snapshot.as_object_mut() {
            obj.insert("target_id".into(), Value::String(resolved_id));
        }
        Ok(snapshot)
    }

    async fn handle_click(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let selector = optional_non_empty_str(params, "selector")?;
        let coords = parse_optional_coords(params)?;

        if selector.is_none() && coords.is_none() {
            return Err(CuError::InvalidInput(
                "browser_click requires either 'selector' or both 'x' and 'y'".into(),
            ));
        }

        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;

        if let Some(sel) = selector {
            let sel_json = serde_json::to_string(sel).map_err(|err| {
                CuError::InvalidInput(format!("failed to encode selector: {err}"))
            })?;
            let expr = format!(
                "(() => {{ const el = document.querySelector({sel_json}); if (!el) return false; el.click(); return true; }})()"
            );
            let rem = remaining_or_timeout(deadline, timeout, "browser_click")?;
            let res = session
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": expr, "returnByValue": true }),
                    rem,
                )
                .await?;
            if let Some(exc) = res.get("exceptionDetails") {
                return Err(CuError::Backend(format!(
                    "browser_click selector evaluation failed: {exc}"
                )));
            }
            let clicked = res
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !clicked {
                return Err(CuError::Backend(format!(
                    "element matching selector '{sel}' was not found"
                )));
            }
            return Ok(json!({
                "target_id": resolved_id,
                "selector": sel,
                "clicked": true,
            }));
        }

        let (x, y) = coords.ok_or_else(|| {
            CuError::InvalidInput("browser_click requires valid 'x' and 'y' coordinates".into())
        })?;
        let rem = remaining_or_timeout(deadline, timeout, "browser_click")?;
        session
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y
                }),
                rem,
            )
            .await?;
        let rem = remaining_or_timeout(deadline, timeout, "browser_click")?;
        session
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": 1
                }),
                rem,
            )
            .await?;
        let rem = remaining_or_timeout(deadline, timeout, "browser_click")?;
        session
            .call(
                "Input.dispatchMouseEvent",
                json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": 1
                }),
                rem,
            )
            .await?;

        Ok(json!({
            "target_id": resolved_id,
            "x": x,
            "y": y,
            "clicked": true,
        }))
    }

    async fn handle_type(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let text = params
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| CuError::InvalidInput("browser_type requires string 'text'".into()))?;
        let selector = optional_non_empty_str(params, "selector")?;
        let clear = optional_bool(params, "clear")?.unwrap_or(false);

        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;

        if let Some(sel) = selector {
            let sel_json = serde_json::to_string(sel).map_err(|err| {
                CuError::InvalidInput(format!("failed to encode selector: {err}"))
            })?;
            let clear_js = if clear {
                "if ('value' in el) el.value = '';"
            } else {
                ""
            };
            let expr = format!(
                "(() => {{ const el = document.querySelector({sel_json}); if (!el) return false; el.focus(); {clear_js} return true; }})()"
            );
            let rem = remaining_or_timeout(deadline, timeout, "browser_type")?;
            let res = session
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": expr, "returnByValue": true }),
                    rem,
                )
                .await?;
            if let Some(exc) = res.get("exceptionDetails") {
                return Err(CuError::Backend(format!(
                    "browser_type selector evaluation failed: {exc}"
                )));
            }
            let focused = res
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !focused {
                return Err(CuError::Backend(format!(
                    "element matching selector '{sel}' was not found"
                )));
            }
        }

        let rem = remaining_or_timeout(deadline, timeout, "browser_type")?;
        session
            .call("Input.insertText", json!({ "text": text }), rem)
            .await?;

        Ok(json!({
            "target_id": resolved_id,
            "chars": text.chars().count(),
            "typed": true,
        }))
    }

    async fn handle_eval(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let expression = require_non_empty_str(params, "expression")?;
        let max_bytes = parse_usize_range(
            params,
            "max_bytes",
            DEFAULT_EVAL_MAX_BYTES,
            MIN_EVAL_MAX_BYTES,
            MAX_EVAL_MAX_BYTES,
        )?;

        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;
        let rem = remaining_or_timeout(deadline, timeout, "browser_eval")?;
        let resp = session
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "returnByValue": true,
                    "awaitPromise": true,
                }),
                rem,
            )
            .await?;

        if let Some(exc) = resp.get("exceptionDetails") {
            return Err(CuError::Backend(format!(
                "JavaScript evaluation threw an exception: {exc}"
            )));
        }

        let value = resp
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null);

        let serialized = serde_json::to_string(&value)
            .map_err(|err| CuError::Protocol(format!("failed to encode eval result: {err}")))?;

        if serialized.len() > max_bytes {
            let preview = truncate_utf8(&serialized, max_bytes);
            return Ok(json!({
                "target_id": resolved_id,
                "result": preview,
                "truncated": true,
                "original_bytes": serialized.len(),
                "max_bytes": max_bytes,
            }));
        }

        Ok(json!({
            "target_id": resolved_id,
            "result": value,
            "truncated": false,
        }))
    }

    async fn handle_screenshot(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let format = optional_non_empty_str(params, "format")?.unwrap_or("png");
        if !matches!(format, "png" | "jpeg") {
            return Err(CuError::InvalidInput(format!(
                "unsupported screenshot format '{format}'; expected 'png' or 'jpeg'"
            )));
        }
        let quality = match params.get("quality") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let q = v.as_u64().ok_or_else(|| {
                    CuError::InvalidInput("quality must be an integer between 1 and 100".into())
                })?;
                if !(1..=100).contains(&q) {
                    return Err(CuError::InvalidInput(
                        "quality must be an integer between 1 and 100".into(),
                    ));
                }
                Some(q)
            }
        };
        let full_page = optional_bool(params, "full_page")?.unwrap_or(false);

        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;
        let rem = remaining_or_timeout(deadline, timeout, "browser_screenshot")?;
        let mut cdp_params = json!({
            "format": format,
            "captureBeyondViewport": full_page,
        });
        if format == "jpeg"
            && let Some(q) = quality
        {
            cdp_params["quality"] = json!(q);
        }
        let resp = session
            .call("Page.captureScreenshot", cdp_params, rem)
            .await?;

        let data = resp.get("data").and_then(Value::as_str).ok_or_else(|| {
            CuError::Protocol("CDP Page.captureScreenshot response missing 'data'".into())
        })?;

        let mime_type = if format == "jpeg" {
            "image/jpeg"
        } else {
            "image/png"
        };

        Ok(json!({
            "target_id": resolved_id,
            "format": format,
            "mime_type": mime_type,
            "image_base64": data,
        }))
    }

    async fn handle_wait(
        &self,
        cdp_url: &Url,
        params: &Value,
        target_id: Option<&str>,
        timeout: Duration,
    ) -> CuResult<Value> {
        let selector = optional_non_empty_str(params, "selector")?;
        let expression = optional_non_empty_str(params, "expression")?;

        if selector.is_none() && expression.is_none() {
            return Err(CuError::InvalidInput(
                "browser_wait requires either 'selector' or 'expression'".into(),
            ));
        }

        let poll_ms =
            parse_u64_range(params, "poll_ms", DEFAULT_POLL_MS, MIN_POLL_MS, MAX_POLL_MS)?;
        let poll_interval = Duration::from_millis(poll_ms);

        let eval_expr = if let Some(sel) = selector {
            let sel_json = serde_json::to_string(sel).map_err(|err| {
                CuError::InvalidInput(format!("failed to encode selector: {err}"))
            })?;
            format!("Boolean(document.querySelector({sel_json}))")
        } else {
            let expr = expression.unwrap_or("false");
            format!("Boolean({expr})")
        };

        let deadline = Instant::now() + timeout;
        let (mut session, resolved_id) = self
            .open_session(cdp_url, target_id, deadline, timeout)
            .await?;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CuError::Backend(format!(
                    "browser_wait timed out after {}ms",
                    timeout.as_millis()
                )));
            }

            let resp = session
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": eval_expr, "returnByValue": true }),
                    remaining,
                )
                .await?;

            if let Some(exc) = resp.get("exceptionDetails") {
                return Err(CuError::Backend(format!(
                    "browser_wait JS exception: {exc}"
                )));
            }

            let ready = resp
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if ready {
                return Ok(json!({
                    "target_id": resolved_id,
                    "satisfied": true,
                }));
            }

            let sleep_for = poll_interval.min(deadline.saturating_duration_since(Instant::now()));
            if sleep_for.is_zero() {
                return Err(CuError::Backend(format!(
                    "browser_wait timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            tokio::time::sleep(sleep_for).await;
        }
    }
}

fn resolve_cdp_url(params: &Value) -> CuResult<Url> {
    if let Some(raw) = optional_non_empty_str(params, "cdp_url")? {
        return validate_cdp_url(raw);
    }
    if let Ok(env_url) = std::env::var("AXP_CU_CDP_URL")
        && !env_url.trim().is_empty()
    {
        return validate_cdp_url(&env_url);
    }
    validate_cdp_url(DEFAULT_CDP_URL)
}

fn parse_timeout(params: &Value) -> CuResult<Duration> {
    let ms = parse_u64_range(
        params,
        "timeout_ms",
        DEFAULT_TIMEOUT_MS,
        MIN_TIMEOUT_MS,
        MAX_TIMEOUT_MS,
    )?;
    Ok(Duration::from_millis(ms))
}

fn parse_u64_range(params: &Value, field: &str, default: u64, min: u64, max: u64) -> CuResult<u64> {
    let Some(val) = params.get(field) else {
        return Ok(default);
    };
    if val.is_null() {
        return Ok(default);
    }
    let n = val
        .as_u64()
        .ok_or_else(|| CuError::InvalidInput(format!("'{field}' must be an unsigned integer")))?;
    if n < min || n > max {
        return Err(CuError::InvalidInput(format!(
            "'{field}' must be within {min}..={max}, got {n}"
        )));
    }
    Ok(n)
}

fn parse_usize_range(
    params: &Value,
    field: &str,
    default: usize,
    min: usize,
    max: usize,
) -> CuResult<usize> {
    let val = parse_u64_range(params, field, default as u64, min as u64, max as u64)?;
    usize::try_from(val)
        .map_err(|_| CuError::InvalidInput(format!("'{field}' value {val} exceeds platform usize")))
}

fn require_non_empty_str<'a>(params: &'a Value, field: &str) -> CuResult<&'a str> {
    optional_non_empty_str(params, field)?.ok_or_else(|| {
        CuError::InvalidInput(format!("missing required non-empty string '{field}'"))
    })
}

fn remaining_or_timeout(deadline: Instant, timeout: Duration, action: &str) -> CuResult<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(CuError::Transport(format!(
            "timed out during {action} after {}ms",
            timeout.as_millis()
        )));
    }
    Ok(remaining)
}

fn optional_target_id(params: &Value) -> CuResult<Option<&str>> {
    let (field, val) = match params.get("target_id") {
        Some(v) if !v.is_null() => ("target_id", v),
        _ => match params.get("tab_id") {
            Some(v) if !v.is_null() => ("tab_id", v),
            _ => return Ok(None),
        },
    };
    let s = val
        .as_str()
        .ok_or_else(|| CuError::InvalidInput(format!("'{field}' must be a string")))?;
    if s.trim().is_empty() {
        return Err(CuError::InvalidInput(format!(
            "'{field}' must not be empty"
        )));
    }
    Ok(Some(s))
}

fn optional_non_empty_str<'a>(params: &'a Value, field: &str) -> CuResult<Option<&'a str>> {
    let Some(val) = params.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let s = val
        .as_str()
        .ok_or_else(|| CuError::InvalidInput(format!("'{field}' must be a string")))?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(format!(
            "'{field}' must not be empty"
        )));
    }
    Ok(Some(trimmed))
}

fn optional_bool(params: &Value, field: &str) -> CuResult<Option<bool>> {
    let Some(val) = params.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    val.as_bool()
        .map(Some)
        .ok_or_else(|| CuError::InvalidInput(format!("'{field}' must be a boolean")))
}

fn parse_optional_coords(params: &Value) -> CuResult<Option<(f64, f64)>> {
    let x_val = params.get("x").filter(|v| !v.is_null());
    let y_val = params.get("y").filter(|v| !v.is_null());
    match (x_val, y_val) {
        (None, None) => Ok(None),
        (Some(xv), Some(yv)) => {
            let x = xv
                .as_f64()
                .ok_or_else(|| CuError::InvalidInput("'x' must be a number".into()))?;
            let y = yv
                .as_f64()
                .ok_or_else(|| CuError::InvalidInput("'y' must be a number".into()))?;
            if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
                return Err(CuError::InvalidInput(
                    "'x' and 'y' must be finite non-negative numbers".into(),
                ));
            }
            Ok(Some((x, y)))
        }
        _ => Err(CuError::InvalidInput(
            "both 'x' and 'y' must be provided together".into(),
        )),
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_cu_core::{BoxFuture, ExecResult};
    use futures_util::{SinkExt, StreamExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;
    use tokio_tungstenite::tungstenite::Message;

    struct DummyShell;

    impl ShellExecutor for DummyShell {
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

    async fn spawn_mock_cdp_server() -> (
        String,
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind ws");
        let ws_addr = ws_listener.local_addr().expect("ws addr");
        let ws_url = format!("ws://127.0.0.1:{}/devtools/page/TAB1", ws_addr.port());

        let ws_task = tokio::spawn(async move {
            while let Ok((stream, _)) = ws_listener.accept().await {
                tokio::spawn(async move {
                    let Ok(mut ws) = accept_async(stream).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(req) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
                        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                        let params = req.get("params").cloned().unwrap_or(Value::Null);

                        let result = match method {
                            "Page.enable"
                            | "Accessibility.enable"
                            | "DOM.enable"
                            | "Input.dispatchMouseEvent"
                            | "Input.insertText" => json!({}),
                            "Page.navigate" => json!({ "frameId": "FRAME-1" }),
                            "Page.captureScreenshot" => json!({ "data": "iVBORw0KGgo=" }),
                            "Accessibility.getFullAXTree" => json!({
                                "nodes": [
                                    {
                                        "nodeId": "1",
                                        "backendDOMNodeId": 42,
                                        "role": { "value": "button" },
                                        "name": { "value": "Sign In" }
                                    },
                                    {
                                        "nodeId": "2",
                                        "backendDOMNodeId": 43,
                                        "role": { "value": "textbox" },
                                        "name": { "value": "Password" },
                                        "value": { "value": "top-secret" },
                                        "properties": [
                                            { "name": "inputType", "value": { "value": "password" } }
                                        ]
                                    }
                                ]
                            }),
                            "DOM.getBoxModel" => json!({
                                "model": {
                                    "content": [10.0, 20.0, 110.0, 20.0, 110.0, 50.0, 10.0, 50.0]
                                }
                            }),
                            "Runtime.evaluate" => {
                                let expr = params
                                    .get("expression")
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if expr.contains("THROW_ERR") {
                                    json!({
                                        "result": { "type": "object", "subtype": "error" },
                                        "exceptionDetails": { "text": "Uncaught ReferenceError: boom" }
                                    })
                                } else if expr.contains("BIG_STRING") {
                                    json!({ "result": { "value": "x".repeat(512) } })
                                } else if expr.contains("document.querySelector")
                                    || expr.starts_with("Boolean(")
                                {
                                    json!({ "result": { "value": true } })
                                } else {
                                    json!({ "result": { "value": 42 } })
                                }
                            }
                            _ => json!({}),
                        };

                        let resp = json!({ "id": id, "result": result });
                        let _ = ws.send(Message::text(resp.to_string())).await;
                    }
                });
            }
        });

        let http_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let http_addr = http_listener.local_addr().expect("http addr");
        let http_base = format!("http://127.0.0.1:{}", http_addr.port());
        let ws_url_for_http = ws_url.clone();

        let http_task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = http_listener.accept().await {
                let ws_url = ws_url_for_http.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let _method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("/");

                    let body = if path == "/json/list" {
                        json!([{
                            "id": "TAB1",
                            "type": "page",
                            "title": "Example",
                            "url": "https://example.com",
                            "webSocketDebuggerUrl": ws_url,
                        }])
                        .to_string()
                    } else if path.starts_with("/json/new") {
                        json!({
                            "id": "TAB2",
                            "type": "page",
                            "title": "New Tab",
                            "url": "https://example.com/new",
                            "webSocketDebuggerUrl": ws_url,
                        })
                        .to_string()
                    } else {
                        "Target action ok".to_string()
                    };

                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });

        (http_base, http_task, ws_task)
    }

    #[test]
    fn truncate_utf8_never_splits_multibyte_chars() {
        let s = "aé中😀z";
        // Byte lengths: 'a'=1, 'é'=2 (1..3), '中'=3 (3..6), '😀'=4 (6..10), 'z'=1 (10..11)
        assert_eq!(truncate_utf8(s, 0), "");
        assert_eq!(truncate_utf8(s, 1), "a");
        assert_eq!(truncate_utf8(s, 2), "a");
        assert_eq!(truncate_utf8(s, 3), "aé");
        assert_eq!(truncate_utf8(s, 5), "aé");
        assert_eq!(truncate_utf8(s, 6), "aé中");
        assert_eq!(truncate_utf8(s, 9), "aé中");
        assert_eq!(truncate_utf8(s, 10), "aé中😀");
        assert_eq!(truncate_utf8(s, 11), s);
        assert_eq!(truncate_utf8(s, 64), s);
    }

    #[test]
    fn capability_descriptions_fit_description_quality_limit() {
        let plugin = BrowserPlugin::new();
        let caps = plugin.capabilities();
        assert_eq!(caps.len(), 8);
        for cap in caps {
            assert!(
                cap.description.len() <= 120,
                "capability '{}' description exceeds 120 chars ({}): {}",
                cap.name,
                cap.description.len(),
                cap.description
            );
        }
    }

    #[tokio::test]
    async fn end_to_end_mock_cdp_all_capabilities_and_fail_closed_target_id() {
        let (cdp_url, http_task, ws_task) = spawn_mock_cdp_server().await;
        let plugin = BrowserPlugin::new();
        let shell = DummyShell;

        // 1. browser_tabs (list, new, activate, close)
        let list = plugin
            .invoke(
                "browser_tabs",
                json!({ "cdp_url": cdp_url, "action": "list" }),
                &shell,
            )
            .await
            .expect("tabs list");
        assert_eq!(list["tabs"][0]["id"], "TAB1");

        let created = plugin
            .invoke(
                "browser_tabs",
                json!({ "cdp_url": cdp_url, "action": "new", "url": "https://example.com/new" }),
                &shell,
            )
            .await
            .expect("tabs new");
        assert_eq!(created["tab"]["id"], "TAB2");

        let activated = plugin
            .invoke(
                "browser_tabs",
                json!({ "cdp_url": cdp_url, "action": "activate", "target_id": "TAB1" }),
                &shell,
            )
            .await
            .expect("tabs activate");
        assert_eq!(activated["ok"], true);

        let closed = plugin
            .invoke(
                "browser_tabs",
                json!({ "cdp_url": cdp_url, "action": "close", "target_id": "TAB2" }),
                &shell,
            )
            .await
            .expect("tabs close");
        assert_eq!(closed["ok"], true);

        // 2. browser_navigate
        let nav = plugin
            .invoke(
                "browser_navigate",
                json!({ "cdp_url": cdp_url, "url": "https://example.com/page" }),
                &shell,
            )
            .await
            .expect("navigate");
        assert_eq!(nav["frame_id"], "FRAME-1");

        // 3. browser_dom_snapshot (with password redaction and bbox enrichment)
        let snap = plugin
            .invoke(
                "browser_dom_snapshot",
                json!({ "cdp_url": cdp_url }),
                &shell,
            )
            .await
            .expect("dom snapshot");
        assert_eq!(snap["count"], 2);
        assert_eq!(snap["nodes"][0]["ref_id"], "#1");
        assert_eq!(snap["nodes"][0]["bbox"]["width"], 100.0);
        assert_eq!(snap["nodes"][1]["value"], "[REDACTED]");
        assert!(!snap.to_string().contains("top-secret"));

        // 4. browser_click (selector + coordinates)
        let click_sel = plugin
            .invoke(
                "browser_click",
                json!({ "cdp_url": cdp_url, "selector": "#login" }),
                &shell,
            )
            .await
            .expect("click selector");
        assert_eq!(click_sel["clicked"], true);

        let click_xy = plugin
            .invoke(
                "browser_click",
                json!({ "cdp_url": cdp_url, "x": 25.0, "y": 40.0 }),
                &shell,
            )
            .await
            .expect("click xy");
        assert_eq!(click_xy["clicked"], true);

        // 5. browser_type
        let typed = plugin
            .invoke(
                "browser_type",
                json!({ "cdp_url": cdp_url, "selector": "input", "text": "hello", "clear": true }),
                &shell,
            )
            .await
            .expect("type");
        assert_eq!(typed["chars"], 5);

        // 6. browser_eval (normal + max_bytes cap)
        let eval_ok = plugin
            .invoke(
                "browser_eval",
                json!({ "cdp_url": cdp_url, "expression": "21 * 2" }),
                &shell,
            )
            .await
            .expect("eval ok");
        assert_eq!(eval_ok["result"], 42);
        assert_eq!(eval_ok["truncated"], false);

        let eval_cap = plugin
            .invoke(
                "browser_eval",
                json!({ "cdp_url": cdp_url, "expression": "BIG_STRING", "max_bytes": 64 }),
                &shell,
            )
            .await
            .expect("eval cap");
        assert_eq!(eval_cap["truncated"], true);
        assert!(eval_cap["result"].as_str().expect("truncated string").len() <= 64);

        // 7. browser_screenshot
        let shot = plugin
            .invoke(
                "browser_screenshot",
                json!({ "cdp_url": cdp_url, "format": "png", "full_page": true }),
                &shell,
            )
            .await
            .expect("screenshot");
        assert_eq!(shot["mime_type"], "image/png");
        assert_eq!(shot["image_base64"], "iVBORw0KGgo=");

        let jpeg_shot = plugin
            .invoke(
                "browser_screenshot",
                json!({ "cdp_url": cdp_url, "format": "jpeg", "quality": 80 }),
                &shell,
            )
            .await
            .expect("jpeg screenshot");
        assert_eq!(jpeg_shot["mime_type"], "image/jpeg");
        assert_eq!(jpeg_shot["image_base64"], "iVBORw0KGgo=");

        assert!(
            plugin
                .invoke(
                    "browser_screenshot",
                    json!({ "cdp_url": cdp_url, "format": "jpeg", "quality": 0 }),
                    &shell,
                )
                .await
                .is_err(),
            "quality 0 must be rejected"
        );

        // 8. browser_wait
        let waited = plugin
            .invoke(
                "browser_wait",
                json!({ "cdp_url": cdp_url, "selector": "#ready", "poll_ms": 20 }),
                &shell,
            )
            .await
            .expect("wait");
        assert_eq!(waited["satisfied"], true);

        // 9. Fail-closed target_id rejection
        let bad_target = plugin
            .invoke(
                "browser_navigate",
                json!({
                    "cdp_url": cdp_url,
                    "url": "https://example.com",
                    "target_id": "DOES-NOT-EXIST"
                }),
                &shell,
            )
            .await;
        assert!(matches!(bad_target, Err(CuError::InvalidInput(_))));

        http_task.abort();
        ws_task.abort();
    }

    #[tokio::test]
    async fn browser_wait_fails_fast_on_exception_details() {
        let (cdp_url, http_task, ws_task) = spawn_mock_cdp_server().await;
        let plugin = BrowserPlugin::new();
        let shell = DummyShell;

        let started = Instant::now();
        let err = plugin
            .invoke(
                "browser_wait",
                json!({
                    "cdp_url": cdp_url,
                    "expression": "THROW_ERR",
                    "timeout_ms": 5000,
                    "poll_ms": 500
                }),
                &shell,
            )
            .await
            .expect_err("exceptionDetails must fail fast");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "browser_wait polled instead of failing fast: {:?}",
            started.elapsed()
        );
        match err {
            CuError::Backend(msg) => assert!(
                msg.contains("browser_wait JS exception"),
                "unexpected error message: {msg}"
            ),
            other => panic!("expected Backend error, got {other:?}"),
        }

        http_task.abort();
        ws_task.abort();
    }

    #[test]
    fn optional_target_id_falls_back_to_tab_id() {
        assert_eq!(optional_target_id(&json!({})).unwrap(), None);
        assert_eq!(
            optional_target_id(&json!({ "target_id": "t1" })).unwrap(),
            Some("t1")
        );
        assert_eq!(
            optional_target_id(&json!({ "tab_id": "t2" })).unwrap(),
            Some("t2")
        );
        assert_eq!(
            optional_target_id(&json!({ "target_id": null, "tab_id": "t2" })).unwrap(),
            Some("t2")
        );
        assert_eq!(
            optional_target_id(&json!({ "target_id": "t1", "tab_id": "t2" })).unwrap(),
            Some("t1")
        );
        assert!(optional_target_id(&json!({ "tab_id": "  " })).is_err());
    }
}
