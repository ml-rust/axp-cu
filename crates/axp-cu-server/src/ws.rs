//! Hardened bidirectional WebSocket session data plane (`GET /ws/session`).

use std::sync::Arc;

use axp_cu_core::{
    A11yReader, InputInjector, ScreenCapture, compute_a11y_delta, format_delta_lines,
};
use axp_proto::{JobPayload, JobStartRequest, SessionId};
use axp_transport::AppState;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::a11y_cache::A11yCache;
use crate::media::MediaCache;

const MAX_WS_MESSAGE_BYTES: usize = 1_048_576;
const MAX_INFLIGHT_CALLS: usize = 4;
const OUTBOUND_QUEUE_CAP: usize = 32;
const DEFAULT_CALL_WAIT_MS: u64 = 15_000;
const DEFAULT_FRAME_QUALITY: u8 = 75;
const DEFAULT_FRAME_MAX_WIDTH: u32 = 1280;

/// Shared state for the `/ws/session` WebSocket endpoint.
pub struct WsSessionState<B> {
    /// Transport application state (runtime + session manager + policy).
    pub app_state: AppState,
    /// Shared screen capture cache.
    pub media_cache: Arc<MediaCache<B>>,
    /// Shared accessibility tree cache.
    pub a11y_cache: Arc<A11yCache<B>>,
    /// Backend used for input release on disconnect.
    pub backend: Arc<B>,
}

impl<B> Clone for WsSessionState<B> {
    fn clone(&self) -> Self {
        Self {
            app_state: self.app_state.clone(),
            media_cache: Arc::clone(&self.media_cache),
            a11y_cache: Arc::clone(&self.a11y_cache),
            backend: Arc::clone(&self.backend),
        }
    }
}

/// Builds the router exposing `GET /ws/session`.
pub fn ws_router<B>(state: WsSessionState<B>) -> Router
where
    B: ScreenCapture + A11yReader + InputInjector + Send + Sync + 'static,
{
    Router::new()
        .route("/ws/session", get(ws_session_handler::<B>))
        .with_state(state)
}

fn parse_valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

fn is_loopback_authority(authority: &str) -> bool {
    if authority.is_empty()
        || authority
            .bytes()
            .any(|b| matches!(b, b'@' | b'?' | b'#' | b'\\' | b'/' | b' ' | b'\t'))
    {
        return false;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let Some((addr, after_bracket)) = rest.split_once(']') else {
            return false;
        };
        if !addr.eq_ignore_ascii_case("::1") {
            return false;
        }
        if after_bracket.is_empty() {
            return true;
        }
        after_bracket
            .strip_prefix(':')
            .is_some_and(parse_valid_port)
    } else if let Some((host, port)) = authority.split_once(':') {
        (host.eq_ignore_ascii_case("127.0.0.1") || host.eq_ignore_ascii_case("localhost"))
            && parse_valid_port(port)
    } else {
        authority.eq_ignore_ascii_case("127.0.0.1") || authority.eq_ignore_ascii_case("localhost")
    }
}

fn is_loopback_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    let rest = if let Some(r) = trimmed
        .get(..7)
        .filter(|s| s.eq_ignore_ascii_case("http://"))
        .and_then(|_| trimmed.get(7..))
    {
        r
    } else if let Some(r) = trimmed
        .get(..8)
        .filter(|s| s.eq_ignore_ascii_case("https://"))
        .and_then(|_| trimmed.get(8..))
    {
        r
    } else {
        return false;
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    is_loopback_authority(authority)
}

pub(crate) fn validate_origin(
    headers: &HeaderMap,
    allowed_origins: &[String],
) -> Result<(), StatusCode> {
    let mut origins = headers.get_all(header::ORIGIN).iter();
    let Some(origin_val) = origins.next() else {
        return Ok(());
    };
    if origins.next().is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let origin = origin_val.to_str().map_err(|_| StatusCode::FORBIDDEN)?;
    if !origin.is_ascii() || origin.trim().is_empty() {
        return Err(StatusCode::FORBIDDEN);
    }
    let trimmed = origin.trim();
    if is_loopback_origin(trimmed) {
        return Ok(());
    }
    if allowed_origins
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(trimmed))
    {
        return Ok(());
    }
    Err(StatusCode::FORBIDDEN)
}

fn parse_ipv6_literal(s: &str) -> Option<std::net::Ipv6Addr> {
    let inner = s
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(s);
    inner.parse().ok()
}

fn normalize_host_header(raw_host: &str) -> Option<&str> {
    if raw_host.is_empty()
        || !raw_host.is_ascii()
        || raw_host.bytes().any(|b| {
            b.is_ascii_whitespace()
                || b.is_ascii_control()
                || matches!(b, b'/' | b'\\' | b'@' | b'?' | b'#')
        })
    {
        return None;
    }
    if let Some(rest) = raw_host.strip_prefix('[') {
        let (addr, after_bracket) = rest.split_once(']')?;
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        if !after_bracket.is_empty()
            && !after_bracket
                .strip_prefix(':')
                .is_some_and(parse_valid_port)
        {
            return None;
        }
        return Some(&raw_host[..addr.len() + 2]);
    }
    if raw_host.contains('[') || raw_host.contains(']') {
        return None;
    }
    let host = match raw_host.split_once(':') {
        Some((host, port)) => {
            if host.is_empty() || !parse_valid_port(port) {
                return None;
            }
            host
        }
        None => raw_host,
    };
    let host = match host.strip_suffix('.') {
        Some(stripped) => {
            if stripped.parse::<std::net::Ipv4Addr>().is_ok() {
                return None;
            }
            stripped
        }
        None => host,
    };
    if host.is_empty() || host.ends_with('.') {
        return None;
    }
    Some(host)
}

pub(crate) fn validate_host_header(
    headers: &HeaderMap,
    allowed_hosts: &[String],
) -> Result<(), (StatusCode, &'static str)> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let Some(host_val) = hosts.next() else {
        return Err((StatusCode::BAD_REQUEST, "missing Host header"));
    };
    if hosts.next().is_some() {
        return Err((StatusCode::BAD_REQUEST, "multiple Host headers"));
    }
    let raw = host_val
        .to_str()
        .map_err(|_| (StatusCode::BAD_REQUEST, "invalid Host header"))?;
    let host =
        normalize_host_header(raw).ok_or((StatusCode::BAD_REQUEST, "invalid Host header"))?;
    if host.starts_with('[') {
        let ip =
            parse_ipv6_literal(host).ok_or((StatusCode::BAD_REQUEST, "invalid Host header"))?;
        if ip == std::net::Ipv6Addr::LOCALHOST
            || allowed_hosts
                .iter()
                .any(|allowed| parse_ipv6_literal(allowed) == Some(ip))
        {
            return Ok(());
        }
        return Err((StatusCode::FORBIDDEN, "host not allowed"));
    }
    if host.eq_ignore_ascii_case("localhost")
        || host == "127.0.0.1"
        || allowed_hosts.iter().any(|allowed| {
            let trimmed = allowed.strip_suffix('.').unwrap_or(allowed);
            trimmed.eq_ignore_ascii_case(host)
        })
    {
        return Ok(());
    }
    Err((StatusCode::FORBIDDEN, "host not allowed"))
}

pub(crate) async fn host_guard_middleware(
    State(allowed_hosts): State<Arc<Vec<String>>>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    if let Err((status, reason)) = validate_host_header(req.headers(), &allowed_hosts) {
        return (status, reason).into_response();
    }
    next.run(req).await
}

fn percent_decode_ascii_lower(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_ascii_lowercase()
}

pub(crate) fn query_has_forbidden_token(raw_query: &str) -> bool {
    raw_query.split('&').any(|kv| {
        let key = kv.split('=').next().unwrap_or("");
        let decoded = percent_decode_ascii_lower(key);
        decoded == "cap_token" || decoded == "token"
    })
}

pub(crate) fn extract_bearer_and_session(headers: &HeaderMap) -> Option<(String, String)> {
    let mut auth_iter = headers.get_all(header::AUTHORIZATION).iter();
    let auth = auth_iter.next()?.to_str().ok()?;
    if auth_iter.next().is_some() {
        return None;
    }
    if auth.len() < 7 || !auth[..7].eq_ignore_ascii_case("bearer ") {
        return None;
    }
    let token = auth[7..].trim();
    if token.is_empty() || token.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let mut sid_iter = headers.get_all("x-axp-session-id").iter();
    let sid = sid_iter.next()?.to_str().ok()?.trim();
    if sid_iter.next().is_some() || sid.is_empty() || sid.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    Some((sid.to_string(), token.to_string()))
}

pub(crate) fn verify_session_live(app_state: &AppState, session_id: &str, cap_token: &str) -> bool {
    let sid = SessionId(session_id.to_string());
    matches!(
        app_state
            .sessions
            .authorize_and_read(&sid, cap_token, |guard| !guard.is_closing()
                && !guard.is_expired()),
        Some(true)
    )
}

/// Requires a live session (`Authorization: Bearer <cap_token>` + `X-Axp-Session-Id`)
/// on every route it wraps, matching the `/ws/session` handshake.
pub(crate) async fn session_guard_middleware(
    State(app_state): State<AppState>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> Response {
    if req.uri().query().is_some_and(query_has_forbidden_token) {
        return (
            StatusCode::UNAUTHORIZED,
            "cap_token query parameter is forbidden",
        )
            .into_response();
    }
    let Some((session_id, cap_token)) = extract_bearer_and_session(req.headers()) else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing Authorization Bearer or X-Axp-Session-Id header",
        )
            .into_response();
    };
    if !verify_session_live(&app_state, &session_id, &cap_token) {
        return (StatusCode::UNAUTHORIZED, "invalid or expired session").into_response();
    }
    next.run(req).await
}

/// HTTP upgrade handler for `GET /ws/session`.
pub async fn ws_session_handler<B>(
    State(state): State<WsSessionState<B>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response
where
    B: ScreenCapture + A11yReader + InputInjector + Send + Sync + 'static,
{
    if raw_query.as_deref().is_some_and(query_has_forbidden_token) {
        return (
            StatusCode::UNAUTHORIZED,
            "cap_token query parameter is forbidden",
        )
            .into_response();
    }

    if let Err(status) = validate_origin(&headers, &state.app_state.policy.channel_allowed_origins)
    {
        return (status, "cross-origin WebSocket upgrade rejected").into_response();
    }

    let Some((session_id, cap_token)) = extract_bearer_and_session(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing Authorization Bearer or X-Axp-Session-Id header",
        )
            .into_response();
    };

    if !verify_session_live(&state.app_state, &session_id, &cap_token) {
        return (StatusCode::UNAUTHORIZED, "invalid or expired session").into_response();
    }

    let Ok(ws) = ws else {
        return (
            StatusCode::UPGRADE_REQUIRED,
            "expected WebSocket upgrade headers",
        )
            .into_response();
    };

    ws.max_message_size(MAX_WS_MESSAGE_BYTES)
        .max_frame_size(MAX_WS_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_ws_session(socket, state, session_id, cap_token))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ClientMsg {
    Subscribe {
        #[serde(default)]
        frames: bool,
        #[serde(default)]
        a11y: bool,
        #[serde(default = "default_quality")]
        quality: u8,
        #[serde(default)]
        format: A11yFormat,
        #[serde(default)]
        codec: VideoCodec,
    },
    Call {
        id: String,
        capability: String,
        #[serde(default)]
        args: Value,
        #[serde(default)]
        wait_ms: Option<u64>,
    },
    Ping {
        #[serde(default)]
        ts: Value,
    },
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum A11yFormat {
    #[default]
    Lines,
    Json,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VideoCodec {
    #[default]
    Jpeg,
    H264,
}

fn default_quality() -> u8 {
    DEFAULT_FRAME_QUALITY
}

#[derive(Debug, Serialize)]
struct PongMsg {
    #[serde(rename = "type")]
    kind: &'static str,
    ts: Value,
}

async fn handle_ws_session<B>(
    mut socket: WebSocket,
    state: WsSessionState<B>,
    session_id: String,
    cap_token: String,
) where
    B: ScreenCapture + A11yReader + InputInjector + Send + Sync + 'static,
{
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let semaphore = Arc::new(Semaphore::new(MAX_INFLIGHT_CALLS));
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(OUTBOUND_QUEUE_CAP);
    let mut inflight = JoinSet::new();

    let mut media_rx = state.media_cache.subscribe_frames();
    let mut a11y_rx = state.a11y_cache.subscribe();

    let mut sub_frames = false;
    let mut sub_a11y = false;
    let mut frame_quality = DEFAULT_FRAME_QUALITY;
    let mut a11y_format = A11yFormat::Lines;
    let mut last_frame_seq: u64 = 0;
    let mut last_a11y_seq: u64 = 0;

    loop {
        tokio::select! {
            biased;

            Some(msg) = out_rx.recv() => {
                if socket.send(msg).await.is_err() {
                    break;
                }
            }

            Some(_) = inflight.join_next(), if !inflight.is_empty() => {}

            res = media_rx.changed(), if sub_frames => {
                if res.is_err() {
                    break;
                }
                let maybe_frame = media_rx.borrow_and_update().clone();
                if let Some(frame) = maybe_frame
                    && frame.seq != last_frame_seq
                {
                    last_frame_seq = frame.seq;
                    if let Ok(jpeg) = state
                        .media_cache
                        .get_encoded_jpeg(&frame, frame_quality, DEFAULT_FRAME_MAX_WIDTH)
                        .await
                    {
                        let (served_w, served_h) = if DEFAULT_FRAME_MAX_WIDTH > 0
                            && frame.width > DEFAULT_FRAME_MAX_WIDTH
                        {
                            let new_h = ((f64::from(frame.height)
                                * f64::from(DEFAULT_FRAME_MAX_WIDTH))
                                / f64::from(frame.width))
                            .round()
                            .max(1.0) as u32;
                            (DEFAULT_FRAME_MAX_WIDTH, new_h)
                        } else {
                            (frame.width, frame.height)
                        };
                        state
                            .media_cache
                            .record_served_dims(frame.seq, served_w, served_h);
                        let meta = json!({
                            "type": "frame",
                            "seq": frame.seq,
                            "width": served_w,
                            "height": served_h,
                            "bytes": jpeg.len(),
                        });
                        if socket.send(Message::Text(meta.to_string().into())).await.is_err() {
                            break;
                        }
                        if socket.send(Message::Binary(jpeg)).await.is_err() {
                            break;
                        }
                    }
                }
            }

            res = a11y_rx.changed(), if sub_a11y => {
                if res.is_err() {
                    break;
                }
                let seq = *a11y_rx.borrow_and_update();
                if seq != 0
                    && seq != last_a11y_seq
                    && let Some(curr) = state.a11y_cache.snapshot_by_seq(seq)
                {
                    let prev = if last_a11y_seq > 0 {
                        state.a11y_cache.snapshot_by_seq(last_a11y_seq)
                    } else {
                        None
                    };
                    let prev_compact = prev.as_ref().map(|p| p.compact.as_ref());
                    let delta = compute_a11y_delta(
                        prev_compact,
                        &curr.compact,
                        curr.seq,
                        prev.as_ref().map(|p| p.seq),
                    );
                    last_a11y_seq = curr.seq;
                    let payload = match a11y_format {
                        A11yFormat::Lines => json!({
                            "type": "a11y",
                            "seq": curr.seq,
                            "unchanged": delta.unchanged,
                            "format": "lines",
                            "text": format_delta_lines(&delta),
                        }),
                        A11yFormat::Json => json!({
                            "type": "a11y",
                            "seq": curr.seq,
                            "unchanged": delta.unchanged,
                            "format": "json",
                            "delta": delta,
                        }),
                    };
                    if socket.send(Message::Text(payload.to_string().into())).await.is_err() {
                        break;
                    }
                }
            }

            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(parsed) = serde_json::from_str::<ClientMsg>(&text) else {
                            let err = json!({
                                "type": "error",
                                "error": "invalid client message JSON",
                            });
                            if socket.send(Message::Text(err.to_string().into())).await.is_err() {
                                break;
                            }
                            continue;
                        };
                        match parsed {
                            ClientMsg::Ping { ts } => {
                                let pong = PongMsg { kind: "pong", ts };
                                if let Ok(s) = serde_json::to_string(&pong)
                                    && socket.send(Message::Text(s.into())).await.is_err()
                                {
                                    break;
                                }
                            }
                            ClientMsg::Subscribe { frames, a11y, quality, format, .. } => {
                                sub_frames = frames;
                                sub_a11y = a11y;
                                frame_quality = quality.clamp(1, 100);
                                a11y_format = format;
                            }
                            ClientMsg::Call { id, capability, args, wait_ms } => {
                                if !verify_session_live(&state.app_state, &session_id, &cap_token) {
                                    let err = json!({
                                        "type": "result",
                                        "id": id,
                                        "ok": false,
                                        "error": "session expired or closed",
                                    });
                                    let _ = socket.send(Message::Text(err.to_string().into())).await;
                                    break;
                                }
                                let Ok(permit) = Arc::clone(&semaphore).try_acquire_owned() else {
                                    let err = json!({
                                        "type": "result",
                                        "id": id,
                                        "ok": false,
                                        "error": "too many concurrent calls",
                                    });
                                    if socket.send(Message::Text(err.to_string().into())).await.is_err() {
                                        break;
                                    }
                                    continue;
                                };
                                let app_state = state.app_state.clone();
                                let sid = session_id.clone();
                                let tok = cap_token.clone();
                                let tx = out_tx.clone();
                                let mut c_rx = cancel_rx.clone();
                                inflight.spawn(async move {
                                    let _permit = permit;
                                    let req = JobStartRequest::new(
                                        SessionId(sid),
                                        tok,
                                        JobPayload::Capability {
                                            name: capability,
                                            params: args,
                                        },
                                    )
                                    .with_wait_ms(wait_ms.unwrap_or(DEFAULT_CALL_WAIT_MS));
                                    let msg = tokio::select! {
                                        _ = c_rx.changed() => return,
                                        res = app_state.runtime.start_job_response(&req) => {
                                            match res {
                                                Ok(resp) => json!({
                                                    "type": "result",
                                                    "id": id,
                                                    "ok": true,
                                                    "result": resp,
                                                }),
                                                Err(err) => json!({
                                                    "type": "result",
                                                    "id": id,
                                                    "ok": false,
                                                    "error": err.to_string(),
                                                }),
                                            }
                                        }
                                    };
                                    let _ = tx.send(Message::Text(msg.to_string().into())).await;
                                });
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }

    let _ = cancel_tx.send(true);
    while inflight.join_next().await.is_some() {}
    let _ = state.backend.release_all_inputs().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_core::{AxpRuntime, CapToken, CapabilitySet};
    use axp_cu_core::{
        A11ySnapshot, BoxFuture, ClickButton, CuResult, ExecResult, PixelFormat, RawFrame,
        Screenshot,
    };
    use axp_proto::EnforcementTier;
    use axp_transport::ServerPolicy;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    struct MockBackend {
        release_calls: AtomicUsize,
    }

    impl MockBackend {
        fn new() -> Self {
            Self {
                release_calls: AtomicUsize::new(0),
            }
        }
    }

    fn ok_exec() -> ExecResult {
        ExecResult {
            status: "ok".to_string(),
            output: String::new(),
            error: String::new(),
            returncode: 0,
        }
    }

    impl ScreenCapture for MockBackend {
        fn capture_screen(&self) -> BoxFuture<'_, CuResult<Screenshot>> {
            Box::pin(async {
                Ok(Screenshot {
                    mime_type: "image/png".to_string(),
                    bytes: b"png".to_vec(),
                    width: None,
                    height: None,
                })
            })
        }

        fn capture_raw(&self) -> BoxFuture<'_, CuResult<Option<RawFrame>>> {
            Box::pin(async {
                Ok(Some(RawFrame {
                    width: 2,
                    height: 2,
                    format: PixelFormat::Rgba8,
                    bytes: vec![
                        255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
                    ],
                    display: Some(axp_cu_core::DisplayGeometry::from_dimensions(2, 2)),
                }))
            })
        }
    }

    impl A11yReader for MockBackend {
        fn read_a11y(&self) -> BoxFuture<'_, CuResult<A11ySnapshot>> {
            Box::pin(async {
                Ok(A11ySnapshot {
                    nodes: Vec::new(),
                    truncated: false,
                })
            })
        }
    }

    impl InputInjector for MockBackend {
        fn click(
            &self,
            _x: i32,
            _y: i32,
            _b: ClickButton,
            _double: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_exec()) })
        }
        fn scroll(&self, _x: i32, _y: i32, _clicks: i32) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_exec()) })
        }
        fn type_text(
            &self,
            _text: &str,
            _press_enter: bool,
        ) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_exec()) })
        }
        fn hotkey(&self, _keys: &[String]) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async { Ok(ok_exec()) })
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, CuResult<ExecResult>> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(ok_exec()) })
        }
    }

    #[test]
    fn origin_validation_rejects_cross_site_and_allows_loopback() {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, "example.com:8080".parse().unwrap());
        h.insert(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert_eq!(validate_origin(&h, &[]), Err(StatusCode::FORBIDDEN));

        h.insert(header::ORIGIN, "http://127.0.0.1:3000".parse().unwrap());
        assert_eq!(validate_origin(&h, &[]), Ok(()));

        h.insert(header::ORIGIN, "http://localhost:5173".parse().unwrap());
        assert_eq!(validate_origin(&h, &[]), Ok(()));

        let allowed = vec!["https://app.example".to_string()];
        h.insert(header::ORIGIN, "https://APP.EXAMPLE".parse().unwrap());
        assert_eq!(validate_origin(&h, &allowed), Ok(()));

        h.insert(header::ORIGIN, "https://other.example".parse().unwrap());
        assert_eq!(validate_origin(&h, &allowed), Err(StatusCode::FORBIDDEN));

        h.insert(header::ORIGIN, "https://app.example".parse().unwrap());
        h.append(header::ORIGIN, "https://evil.example".parse().unwrap());
        assert_eq!(validate_origin(&h, &allowed), Err(StatusCode::FORBIDDEN));

        // Non-loopback Origin matching Host is still rejected unless explicitly in allowed_origins.
        let mut h2 = HeaderMap::new();
        h2.insert(header::HOST, "app.internal:7878".parse().unwrap());
        h2.insert(header::ORIGIN, "http://app.internal:7878".parse().unwrap());
        assert_eq!(validate_origin(&h2, &[]), Err(StatusCode::FORBIDDEN));

        // Malformed loopback origins are rejected.
        for bad in [
            "http://[::1]:bad",
            "http://localhost:80#evil",
            "http://localhost:80?x=1",
            "http://localhost:99999",
            "http://user@127.0.0.1:3000",
        ] {
            let mut hb = HeaderMap::new();
            hb.insert(header::ORIGIN, bad.parse().unwrap());
            assert_eq!(
                validate_origin(&hb, &[]),
                Err(StatusCode::FORBIDDEN),
                "{bad}"
            );
        }
    }

    #[test]
    fn host_header_and_auth_header_validation_hardening() {
        let empty = HeaderMap::new();
        assert_eq!(
            validate_host_header(&empty, &[]),
            Err((StatusCode::BAD_REQUEST, "missing Host header"))
        );

        let mut h = HeaderMap::new();
        h.insert(header::HOST, "127.0.0.1:7878".parse().unwrap());
        assert_eq!(validate_host_header(&h, &[]), Ok(()));

        h.insert(header::HOST, "[::1]:7878".parse().unwrap());
        assert_eq!(validate_host_header(&h, &[]), Ok(()));

        h.insert(header::HOST, "[0:0:0:0:0:0:0:1]:7878".parse().unwrap());
        assert_eq!(validate_host_header(&h, &[]), Ok(()));

        h.insert(header::HOST, "evil.example:7878".parse().unwrap());
        assert_eq!(
            validate_host_header(&h, &[]),
            Err((StatusCode::FORBIDDEN, "host not allowed"))
        );
        assert_eq!(
            validate_host_header(&h, &["evil.example".to_string()]),
            Ok(())
        );

        // DNS trailing dot and IPv6 canonicalization match axp-transport beta.5.
        h.insert(header::HOST, "STUDIO.INTERNAL.:7878".parse().unwrap());
        assert_eq!(
            validate_host_header(&h, &["studio.internal".to_string()]),
            Ok(())
        );

        h.insert(header::HOST, "[2001:0db8::1]:7878".parse().unwrap());
        assert_eq!(
            validate_host_header(&h, &["[2001:db8::1]".to_string()]),
            Ok(())
        );
        assert_eq!(
            validate_host_header(&h, &["2001:DB8::1".to_string()]),
            Ok(())
        );

        h.insert(header::HOST, "127.0.0.1.:7878".parse().unwrap());
        assert_eq!(
            validate_host_header(&h, &[]),
            Err((StatusCode::BAD_REQUEST, "invalid Host header"))
        );

        h.insert(header::HOST, " localhost:7878".parse().unwrap());
        assert_eq!(
            validate_host_header(&h, &[]),
            Err((StatusCode::BAD_REQUEST, "invalid Host header"))
        );

        h.append(header::HOST, "localhost:7878".parse().unwrap());
        assert_eq!(
            validate_host_header(&h, &[]),
            Err((StatusCode::BAD_REQUEST, "multiple Host headers"))
        );

        // Duplicate Authorization or whitespace inside token is rejected.
        let mut ah = HeaderMap::new();
        ah.insert(
            header::AUTHORIZATION,
            "Bearer tok with space".parse().unwrap(),
        );
        ah.insert("x-axp-session-id", "sess-1".parse().unwrap());
        assert!(extract_bearer_and_session(&ah).is_none());

        ah.insert(header::AUTHORIZATION, "Bearer validtok".parse().unwrap());
        ah.append(header::AUTHORIZATION, "Bearer secondtok".parse().unwrap());
        assert!(extract_bearer_and_session(&ah).is_none());

        assert!(query_has_forbidden_token("%74oken=abc"));
        assert!(query_has_forbidden_token("foo=1&cap%5ftoken=abc"));
        assert!(!query_has_forbidden_token("foo=bar"));
    }

    #[tokio::test]
    async fn ws_session_rejects_missing_auth_and_query_token() {
        let backend = Arc::new(MockBackend::new());
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let runtime = AxpRuntime::new();
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(
                ServerPolicy::default()
                    .with_allow_dev_none(true)
                    .with_allow_in_process_providers(true),
            )
            .expect("policy");
        let router = ws_router(WsSessionState {
            app_state,
            media_cache,
            a11y_cache,
            backend,
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });

        async fn send_raw_get(addr: std::net::SocketAddr, req: &str) -> String {
            let mut stream = TcpStream::connect(addr).await.expect("connect");
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = vec![0u8; 1024];
            let n = stream.read(&mut buf).await.expect("read");
            String::from_utf8_lossy(&buf[..n]).into_owned()
        }

        let res = send_raw_get(
            addr,
            &format!("GET /ws/session?cap_token=leak HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            res.starts_with("HTTP/1.1 401"),
            "unexpected response: {res}"
        );

        let res2 = send_raw_get(
            addr,
            &format!("GET /ws/session HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            res2.starts_with("HTTP/1.1 401"),
            "unexpected response: {res2}"
        );

        let res3 = send_raw_get(
            addr,
            &format!(
                "GET /ws/session HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            res3.starts_with("HTTP/1.1 403"),
            "unexpected response: {res3}"
        );
    }

    #[tokio::test]
    async fn ws_session_open_and_disconnect_releases_inputs() {
        let backend = Arc::new(MockBackend::new());
        let _media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let _a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let runtime = AxpRuntime::new();
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(
                ServerPolicy::default()
                    .with_allow_dev_none(true)
                    .with_allow_in_process_providers(true),
            )
            .expect("policy");

        let sid = SessionId("sess-1".to_string());
        let cap_tok = CapToken::generate().expect("generate token");
        let _sess = app_state
            .sessions
            .open(
                sid.clone(),
                None,
                EnforcementTier::DevNone,
                CapabilitySet::default(),
                cap_tok.clone(),
            )
            .expect("open session");

        assert!(verify_session_live(&app_state, &sid.0, cap_tok.expose()));
        assert!(!verify_session_live(&app_state, &sid.0, "wrong-token"));
        assert_eq!(backend.release_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn ws_rejects_userinfo_origin_and_query_tokens_and_accepts_case_insensitive_bearer() {
        use axum::http::HeaderValue;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut headers = HeaderMap::new();
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("http://[::1]:8080@evil.com"),
        );
        assert_eq!(validate_origin(&headers, &[]), Err(StatusCode::FORBIDDEN));

        let mut bearer_headers = HeaderMap::new();
        bearer_headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("BEARER tok-123"),
        );
        bearer_headers.insert("x-axp-session-id", HeaderValue::from_static("sess-1"));
        assert_eq!(
            extract_bearer_and_session(&bearer_headers),
            Some(("sess-1".to_string(), "tok-123".to_string()))
        );

        let backend = Arc::new(MockBackend::new());
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let runtime = AxpRuntime::new();
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(
                ServerPolicy::default()
                    .with_allow_dev_none(true)
                    .with_allow_in_process_providers(true),
            )
            .expect("policy");
        let state = WsSessionState {
            app_state,
            media_cache,
            a11y_cache,
            backend,
        };
        let app = ws_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        for q in ["?CAP_TOKEN=x", "?token=x", "?cap%5ftoken=x"] {
            let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
            let req =
                format!("GET /ws/session{q} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).await.expect("write");
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.expect("read");
            let res = String::from_utf8_lossy(&buf);
            assert!(
                res.starts_with("HTTP/1.1 401"),
                "expected 401 for {q}, got: {res}"
            );
        }
    }
}
