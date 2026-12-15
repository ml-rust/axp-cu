//! Chrome DevTools Protocol (CDP) HTTP target discovery and WebSocket session
//! client.

use std::time::Duration;

use axp_cu_core::{CuError, CuResult};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use url::Url;

use crate::url_guard::{cdp_http_base, validate_cdp_url_with_policy, validate_navigation_url};

/// Metadata describing an inspectable CDP target (tab, worker, or page).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetInfo {
    /// Unique CDP target identifier.
    pub id: String,
    /// Target type (for example `"page"`, `"iframe"`, or `"service_worker"`).
    pub target_type: String,
    /// Current document title.
    pub title: String,
    /// Current target URL.
    pub url: String,
    /// WebSocket debugger URL for attaching a [`CdpSession`], if inspectable.
    pub ws_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawTarget {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    target_type: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    ws_url: Option<String>,
}

impl From<RawTarget> for TargetInfo {
    fn from(raw: RawTarget) -> Self {
        let ws_url = raw.ws_url.and_then(|s| {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
        Self {
            id: raw.id,
            target_type: raw.target_type,
            title: raw.title,
            url: raw.url,
            ws_url,
        }
    }
}

fn join_base(http_base: &Url, suffix: &str) -> CuResult<Url> {
    http_base
        .join(suffix)
        .map_err(|err| CuError::InvalidInput(format!("failed to build CDP URL '{suffix}': {err}")))
}

fn validate_target_id(target_id: &str) -> CuResult<&str> {
    if target_id.is_empty()
        || target_id == "."
        || target_id.contains("..")
        || target_id.chars().any(|c| {
            c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%')
        })
    {
        return Err(CuError::InvalidInput(format!(
            "invalid target_id '{target_id}'"
        )));
    }
    Ok(target_id)
}

fn validate_target_ws_url(ws: &str, allow_remote: bool) -> CuResult<Url> {
    let parsed = validate_cdp_url_with_policy(ws, allow_remote)?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        return Err(CuError::Protocol(format!(
            "target webSocketDebuggerUrl must use ws or wss scheme, got '{}'",
            parsed.scheme()
        )));
    }
    Ok(parsed)
}

/// Lists all targets exposed by a CDP endpoint via `GET /json/list`.
pub async fn list_targets(
    client: &reqwest::Client,
    http_base: &Url,
    timeout: Duration,
) -> CuResult<Vec<TargetInfo>> {
    let endpoint = join_base(http_base, "json/list")?;
    let resp = client
        .get(endpoint)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| CuError::Transport(format!("CDP GET /json/list failed: {err}")))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(CuError::Protocol(format!(
            "CDP GET /json/list returned HTTP {status}"
        )));
    }

    let raw: Vec<RawTarget> = resp
        .json()
        .await
        .map_err(|err| CuError::Protocol(format!("invalid CDP /json/list JSON: {err}")))?;

    Ok(raw.into_iter().map(TargetInfo::from).collect())
}

/// Opens a new browser tab via `PUT /json/new` (falling back to `GET` on HTTP 405).
pub async fn new_tab(
    client: &reqwest::Client,
    http_base: &Url,
    url: Option<&str>,
    timeout: Duration,
) -> CuResult<TargetInfo> {
    let mut endpoint = join_base(http_base, "json/new")?;
    if let Some(target_url) = url.map(str::trim).filter(|s| !s.is_empty()) {
        let validated = validate_navigation_url(target_url)?;
        endpoint.set_query(Some(validated.as_str()));
    }

    let deadline = Instant::now() + timeout;
    let mut resp = client
        .put(endpoint.clone())
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| CuError::Transport(format!("CDP PUT /json/new failed: {err}")))?;

    if resp.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CuError::Transport(format!(
                "timed out calling CDP /json/new after {}ms",
                timeout.as_millis()
            )));
        }
        resp = client
            .get(endpoint)
            .timeout(remaining)
            .send()
            .await
            .map_err(|err| CuError::Transport(format!("CDP GET /json/new failed: {err}")))?;
    }

    let status = resp.status();
    if !status.is_success() {
        return Err(CuError::Protocol(format!(
            "CDP /json/new returned HTTP {status}"
        )));
    }

    let raw: RawTarget = resp
        .json()
        .await
        .map_err(|err| CuError::Protocol(format!("invalid CDP /json/new JSON: {err}")))?;

    Ok(TargetInfo::from(raw))
}

/// Activates (focuses) a browser tab via `GET /json/activate/{target_id}`.
pub async fn activate_tab(
    client: &reqwest::Client,
    http_base: &Url,
    target_id: &str,
    timeout: Duration,
) -> CuResult<()> {
    let id = validate_target_id(target_id)?;
    let endpoint = join_base(http_base, &format!("json/activate/{id}"))?;
    let resp = client
        .get(endpoint)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| CuError::Transport(format!("CDP /json/activate failed: {err}")))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(CuError::Protocol(format!(
            "CDP /json/activate/{id} returned HTTP {status}"
        )));
    }

    Ok(())
}

/// Closes a browser tab via `GET /json/close/{target_id}`.
pub async fn close_tab(
    client: &reqwest::Client,
    http_base: &Url,
    target_id: &str,
    timeout: Duration,
) -> CuResult<()> {
    let id = validate_target_id(target_id)?;
    let endpoint = join_base(http_base, &format!("json/close/{id}"))?;
    let resp = client
        .get(endpoint)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| CuError::Transport(format!("CDP /json/close failed: {err}")))?;

    let status = resp.status();
    if !status.is_success() {
        return Err(CuError::Protocol(format!(
            "CDP /json/close/{id} returned HTTP {status}"
        )));
    }

    Ok(())
}

/// Resolves an inspectable CDP target and re-validates its WebSocket URL under
/// the active SSRF policy.
///
/// When `target_id` is `Some(id)`, an exact match with a valid `ws_url` is
/// required; otherwise this fails closed with [`CuError::InvalidInput`].
/// When `target_id` is `None`, the first `"page"` target with a valid `ws_url`
/// is returned.
pub async fn resolve_target(
    client: &reqwest::Client,
    cdp_url: &Url,
    target_id: Option<&str>,
    allow_remote: bool,
    timeout: Duration,
) -> CuResult<TargetInfo> {
    let http_base = cdp_http_base(cdp_url)?;
    let targets = list_targets(client, &http_base, timeout).await?;

    if let Some(requested_id) = target_id {
        let id = requested_id.trim();
        if id.is_empty() {
            return Err(CuError::InvalidInput("target_id must not be empty".into()));
        }

        let target = targets.into_iter().find(|t| t.id == id).ok_or_else(|| {
            CuError::InvalidInput(format!("target_id '{id}' was not found in CDP /json/list"))
        })?;

        let ws = target.ws_url.as_deref().ok_or_else(|| {
            CuError::InvalidInput(format!(
                "target_id '{id}' does not expose a webSocketDebuggerUrl"
            ))
        })?;
        validate_target_ws_url(ws, allow_remote)?;
        return Ok(target);
    }

    for target in targets {
        if target.target_type == "page"
            && let Some(ws) = target.ws_url.as_deref()
        {
            validate_target_ws_url(ws, allow_remote)?;
            return Ok(target);
        }
    }

    Err(CuError::Backend(
        "no inspectable 'page' target found in CDP /json/list".into(),
    ))
}

/// Active WebSocket session to a single Chrome DevTools Protocol target.
pub struct CdpSession {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_id: u64,
}

impl CdpSession {
    /// Connects to a validated CDP WebSocket URL within `timeout`.
    pub async fn connect(ws_url: &Url, timeout: Duration) -> CuResult<Self> {
        let (ws, _resp) = tokio::time::timeout(timeout, connect_async(ws_url.as_str()))
            .await
            .map_err(|_| {
                CuError::Transport(format!(
                    "timed out connecting to CDP WebSocket after {}ms",
                    timeout.as_millis()
                ))
            })?
            .map_err(|err| {
                CuError::Transport(format!("failed to connect to CDP WebSocket: {err}"))
            })?;

        Ok(Self { ws, next_id: 0 })
    }

    /// Invokes a CDP method and waits for its matching response frame within
    /// `timeout`, ignoring asynchronous CDP event notifications.
    pub async fn call(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> CuResult<Value> {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;

        let deadline = Instant::now() + timeout;
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|err| CuError::Protocol(format!("failed to encode CDP request: {err}")))?;

        tokio::time::timeout_at(deadline, self.ws.send(Message::text(payload)))
            .await
            .map_err(|_| {
                CuError::Transport(format!(
                    "timed out sending CDP {method} after {}ms",
                    timeout.as_millis()
                ))
            })?
            .map_err(|err| CuError::Transport(format!("CDP WebSocket send error: {err}")))?;

        let read_fut = async {
            loop {
                match self.ws.next().await {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                            continue;
                        };
                        if val.get("id").and_then(Value::as_u64) != Some(id) {
                            continue;
                        }
                        if let Some(err_obj) = val.get("error") {
                            return Err(CuError::Protocol(format!(
                                "CDP {method} error: {err_obj}"
                            )));
                        }
                        return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                    }
                    Some(Ok(Message::Ping(data))) => {
                        let _ = self.ws.send(Message::Pong(data)).await;
                    }
                    Some(Ok(Message::Pong(_) | Message::Binary(_) | Message::Frame(_))) => {}
                    Some(Ok(Message::Close(_))) | None => {
                        return Err(CuError::Transport(format!(
                            "CDP WebSocket closed while waiting for {method}"
                        )));
                    }
                    Some(Err(err)) => {
                        return Err(CuError::Transport(format!(
                            "CDP WebSocket read error during {method}: {err}"
                        )));
                    }
                }
            }
        };

        tokio::time::timeout_at(deadline, read_fut)
            .await
            .map_err(|_| {
                CuError::Transport(format!(
                    "timed out waiting for CDP {method} response after {}ms",
                    timeout.as_millis()
                ))
            })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    #[test]
    fn validate_target_id_rejects_traversal_separators_and_control_chars() {
        for valid in ["TAB1", "E2A9-4F_01", "page.1"] {
            assert_eq!(validate_target_id(valid).expect("valid id"), valid);
        }

        for invalid in [
            "",
            ".",
            "..",
            "a..b",
            "../close/TAB1",
            "..\\close\\TAB1",
            "TAB1/extra",
            "TAB1\\extra",
            "TAB1?foo=1",
            "TAB1#frag",
            "%2e%2e",
            "TAB 1",
            " TAB1",
            "TAB1\n",
            "TAB1\r",
            "TAB1\0",
        ] {
            assert!(
                validate_target_id(invalid).is_err(),
                "expected target_id to be rejected: {invalid:?}"
            );
        }
    }

    #[tokio::test]
    async fn new_tab_rejects_disallowed_navigation_schemes() {
        let client = reqwest::Client::new();
        let base = Url::parse("http://127.0.0.1:9222/").expect("parse");
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,hi",
        ] {
            let err = new_tab(&client, &base, Some(bad), Duration::from_millis(200))
                .await
                .expect_err("disallowed scheme must fail");
            assert!(matches!(err, CuError::InvalidInput(_)));
        }
    }

    #[tokio::test]
    async fn cdp_session_call_bounds_total_timeout_under_event_spam() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = accept_async(stream).await else {
                return;
            };
            // Continuously emit unsolicited CDP event frames without ever
            // answering the request id.
            let mut interval = tokio::time::interval(Duration::from_millis(15));
            for _ in 0..40 {
                interval.tick().await;
                let event = json!({ "method": "Network.requestWillBeSent", "params": {} });
                if ws.send(Message::text(event.to_string())).await.is_err() {
                    break;
                }
            }
        });

        let ws_url =
            Url::parse(&format!("ws://127.0.0.1:{}/devtools/page/1", addr.port())).expect("ws url");
        let mut session = CdpSession::connect(&ws_url, Duration::from_secs(2))
            .await
            .expect("connect");

        let start = Instant::now();
        let err = session
            .call("Page.navigate", json!({}), Duration::from_millis(120))
            .await
            .expect_err("noisy event stream must still time out");
        assert!(matches!(err, CuError::Transport(_)));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "call should time out near 120ms, elapsed {:?}",
            start.elapsed()
        );

        server.abort();
    }
}
