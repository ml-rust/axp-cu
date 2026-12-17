//! Native `axp.channel` 0.1 binary frame stream (`GET /channel/desktop`).
//!
//! Speaks `axp_proto`'s RFC 0003 binary frame codec (`encode_binary_frame` /
//! `decode_binary_frame`) and `ChannelControlFrame` (`Hello`, `Ack`, `End`)
//! with sliding-window downstream flow control and latest-frame-wins video
//! coalescing.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axp_cu_core::{
    A11yReader, InputInjector, ScreenCapture, compute_a11y_delta, format_delta_lines,
};
use axp_proto::{
    BINARY_FRAME_HEADER_LEN, ChannelCloseReason, ChannelControlFrame, ChannelDirection, ChannelId,
    ChannelLimits, ChannelRole, JobPayload, JobStartRequest, SessionId, decode_binary_frame,
    encode_binary_frame,
};
use axp_transport::AppState;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::json;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinSet;

use crate::a11y_cache::A11yCache;
use crate::media::MediaCache;
use crate::ws::{
    ClientMsg, VideoCodec, extract_bearer_and_session, validate_origin, verify_session_live,
};

/// Maximum concurrent `/channel/desktop` WebSocket connections.
pub const MAX_CHANNEL_CONNS: usize = 8;
/// Maximum binary frame size (1 MiB) advertised in `ChannelLimits`.
pub const CHANNEL_MAX_FRAME_BYTES: usize = 1_048_576;
/// Downstream flow-control window in bytes (2 MiB).
pub const CHANNEL_WINDOW_BYTES: usize = 2_097_152;

const MAX_INFLIGHT_CALLS: usize = 4;
const OUTBOUND_QUEUE_CAP: usize = 32;
const DEFAULT_CALL_WAIT_MS: u64 = 15_000;
const DEFAULT_FRAME_QUALITY: u8 = 75;
const DEFAULT_FRAME_MAX_WIDTH: u32 = 1280;

/// Binary payload tag: resized JPEG frame.
pub const TAG_JPEG: u8 = 0x01;
/// Binary payload tag: H.264 Annex-B NAL unit.
#[allow(dead_code)]
pub const TAG_H264: u8 = 0x02;
/// Binary payload tag: compact `a11y/delta` UTF-8 lines.
pub const TAG_A11Y_LINES: u8 = 0x03;
/// Binary payload tag: compact `scene` UTF-8 lines.
#[allow(dead_code)]
pub const TAG_SCENE_LINES: u8 = 0x04;
/// Binary payload tag: upstream capability call JSON result.
pub const TAG_CALL_RESULT: u8 = 0x05;

const MEDIA_HEADER_LEN: usize = 1 + 8 + 4 + 4;
const TEXT_HEADER_LEN: usize = 1 + 8;

static NEXT_CHANNEL_ID: AtomicU64 = AtomicU64::new(1);

fn next_channel_id() -> ChannelId {
    let n = NEXT_CHANNEL_ID.fetch_add(1, Ordering::Relaxed);
    ChannelId(format!("ch_desktop_{n}"))
}

/// Shared state for the `/channel/desktop` binary channel endpoint.
pub struct ChannelState<B> {
    /// Transport application state (runtime + session manager + policy).
    pub app_state: AppState,
    /// Shared screen capture cache.
    pub media_cache: Arc<MediaCache<B>>,
    /// Shared accessibility tree cache.
    pub a11y_cache: Arc<A11yCache<B>>,
    /// Backend used for input release on disconnect.
    pub backend: Arc<B>,
}

impl<B> Clone for ChannelState<B> {
    fn clone(&self) -> Self {
        Self {
            app_state: self.app_state.clone(),
            media_cache: Arc::clone(&self.media_cache),
            a11y_cache: Arc::clone(&self.a11y_cache),
            backend: Arc::clone(&self.backend),
        }
    }
}

struct ChannelRouterState<B> {
    inner: ChannelState<B>,
    conns: Arc<Semaphore>,
}

impl<B> Clone for ChannelRouterState<B> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            conns: Arc::clone(&self.conns),
        }
    }
}

/// Builds the router exposing `GET /channel/desktop`.
pub fn channel_router<B>(state: ChannelState<B>) -> Router
where
    B: ScreenCapture + A11yReader + InputInjector + Send + Sync + 'static,
{
    let router_state = ChannelRouterState {
        inner: state,
        conns: Arc::new(Semaphore::new(MAX_CHANNEL_CONNS)),
    };
    Router::new()
        .route("/channel/desktop", get(channel_desktop_handler::<B>))
        .with_state(router_state)
}

/// Encodes a binary media payload: `[tag: u8 | frame_seq: u64 LE | width: u32 LE | height: u32 LE | body...]`.
#[must_use]
pub fn encode_media_frame(
    tag: u8,
    frame_seq: u64,
    width: u32,
    height: u32,
    body: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(MEDIA_HEADER_LEN + body.len());
    out.push(tag);
    out.extend_from_slice(&frame_seq.to_le_bytes());
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Decodes a binary media payload produced by [`encode_media_frame`].
#[cfg(test)]
#[must_use]
pub fn decode_media_frame(payload: &[u8]) -> Option<(u8, u64, u32, u32, &[u8])> {
    if payload.len() < MEDIA_HEADER_LEN {
        return None;
    }
    let tag = payload[0];
    let frame_seq = u64::from_le_bytes(payload[1..9].try_into().ok()?);
    let width = u32::from_le_bytes(payload[9..13].try_into().ok()?);
    let height = u32::from_le_bytes(payload[13..17].try_into().ok()?);
    Some((tag, frame_seq, width, height, &payload[MEDIA_HEADER_LEN..]))
}

/// Encodes a binary text-lines payload: `[tag: u8 | seq: u64 LE | utf8_bytes...]`.
#[must_use]
pub fn encode_text_frame(tag: u8, seq: u64, text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(TEXT_HEADER_LEN + bytes.len());
    out.push(tag);
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

fn encode_call_result_frame(json_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + json_bytes.len());
    out.push(TAG_CALL_RESULT);
    out.extend_from_slice(json_bytes);
    out
}

/// Sliding-window byte tracker for downstream binary frames.
#[derive(Debug)]
pub struct DownstreamWindow {
    in_flight: VecDeque<(u64, usize)>,
    in_flight_bytes: usize,
    window_bytes: usize,
}

impl Default for DownstreamWindow {
    fn default() -> Self {
        Self::new(CHANNEL_WINDOW_BYTES)
    }
}

impl DownstreamWindow {
    /// Creates a new downstream window bounded by `window_bytes`.
    #[must_use]
    pub fn new(window_bytes: usize) -> Self {
        Self {
            in_flight: VecDeque::new(),
            in_flight_bytes: 0,
            window_bytes,
        }
    }

    /// Returns `true` if sending a frame of `len` bytes stays within the window.
    #[must_use]
    pub fn can_send(&self, len: usize) -> bool {
        self.in_flight_bytes.saturating_add(len) <= self.window_bytes
    }

    /// Records a sent downstream frame `(seq, len)`.
    pub fn record_sent(&mut self, seq: u64, len: usize) {
        self.in_flight.push_back((seq, len));
        self.in_flight_bytes = self.in_flight_bytes.saturating_add(len);
    }

    /// Releases all in-flight frames with sequence number `<= seq`.
    pub fn ack(&mut self, seq: u64) {
        while let Some(&(front_seq, front_len)) = self.in_flight.front() {
            if front_seq <= seq {
                self.in_flight.pop_front();
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(front_len);
            } else {
                break;
            }
        }
    }

    /// Returns the number of currently unacknowledged bytes in flight.
    #[cfg(test)]
    #[must_use]
    pub fn in_flight_bytes(&self) -> usize {
        self.in_flight_bytes
    }
}

async fn channel_desktop_handler<B>(
    State(state): State<ChannelRouterState<B>>,
    RawQuery(raw_query): RawQuery,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response
where
    B: ScreenCapture + A11yReader + InputInjector + Send + Sync + 'static,
{
    if let Some(q) = raw_query.as_deref()
        && q.split('&').any(|kv| {
            let key = kv.split('=').next().unwrap_or("");
            let norm = key.to_ascii_lowercase().replace("%5f", "_");
            norm == "cap_token" || norm == "token"
        })
    {
        return (
            StatusCode::UNAUTHORIZED,
            "cap_token query parameter is forbidden",
        )
            .into_response();
    }

    if let Err(status) = validate_origin(&headers) {
        return (status, "cross-origin WebSocket upgrade rejected").into_response();
    }

    let Some((session_id, cap_token)) = extract_bearer_and_session(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            "missing Authorization Bearer or X-Axp-Session-Id header",
        )
            .into_response();
    };

    if !verify_session_live(&state.inner.app_state, &session_id, &cap_token) {
        return (StatusCode::UNAUTHORIZED, "invalid or expired session").into_response();
    }

    let Ok(conn_permit) = Arc::clone(&state.conns).try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "too many active channel connections",
        )
            .into_response();
    };

    let Ok(ws) = ws else {
        return (
            StatusCode::UPGRADE_REQUIRED,
            "expected WebSocket upgrade headers",
        )
            .into_response();
    };

    let inner = state.inner;
    ws.max_message_size(CHANNEL_MAX_FRAME_BYTES + 64)
        .max_frame_size(CHANNEL_MAX_FRAME_BYTES + 64)
        .on_upgrade(move |socket| {
            handle_channel_session(socket, inner, conn_permit, session_id, cap_token)
        })
}

fn served_dimensions(width: u32, height: u32, max_w: u32) -> (u32, u32) {
    if max_w > 0 && width > max_w {
        let new_h = ((f64::from(height) * f64::from(max_w)) / f64::from(width))
            .round()
            .max(1.0) as u32;
        (max_w, new_h)
    } else {
        (width, height)
    }
}

async fn send_control_frame(socket: &mut WebSocket, frame: &ChannelControlFrame) -> bool {
    let Ok(text) = serde_json::to_string(frame) else {
        return false;
    };
    socket.send(Message::Text(text.into())).await.is_ok()
}

async fn handle_channel_session<B>(
    mut socket: WebSocket,
    state: ChannelState<B>,
    _conn_permit: OwnedSemaphorePermit,
    session_id: String,
    cap_token: String,
) where
    B: ScreenCapture + A11yReader + InputInjector + Send + Sync + 'static,
{
    let hello = ChannelControlFrame::Hello {
        channel_id: next_channel_id(),
        role: ChannelRole::Control,
        down_next_seq: 1,
        up_next_seq: 1,
        limits: ChannelLimits {
            max_frame_bytes: CHANNEL_MAX_FRAME_BYTES as u64,
            window_bytes: CHANNEL_WINDOW_BYTES as u64,
            max_up_frames: 64,
            replay_bytes: 0,
            max_observers: 1,
            controller_stall_ms: 30_000,
            ping_interval_ms: 15_000,
            max_lease_ttl_ms: None,
            max_lease_depth: None,
            max_lease_requests: None,
            lease_request_timeout_ms: None,
            max_takeovers_per_minute: None,
        },
        control_epoch: None,
        prior_epoch_end_seq: None,
        prior_epoch_unknown: None,
        lease_id: None,
        pending: None,
    };

    if !send_control_frame(&mut socket, &hello).await {
        let _ = state.backend.release_all_inputs().await;
        return;
    }

    let mut down_seq: u64 = 1;
    let mut expected_up_seq: u64 = 1;
    let mut window = DownstreamWindow::new(CHANNEL_WINDOW_BYTES);

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let call_semaphore = Arc::new(Semaphore::new(MAX_INFLIGHT_CALLS));
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(OUTBOUND_QUEUE_CAP);
    let mut inflight = JoinSet::new();

    let mut media_rx = state.media_cache.subscribe_frames();
    let mut a11y_rx = state.a11y_cache.subscribe();

    let mut sub_frames = false;
    let mut sub_a11y = false;
    let mut frame_quality = DEFAULT_FRAME_QUALITY;
    let mut video_codec = VideoCodec::Jpeg;
    let mut last_frame_seq: u64 = 0;
    let mut last_a11y_seq: u64 = 0;
    let mut pending_media = false;
    let mut pending_a11y = false;

    #[cfg(feature = "video-h264")]
    let h264_encoder = Arc::new(std::sync::Mutex::new(crate::video::H264StreamEncoder::new()));

    let mut close_reason = Some(ChannelCloseReason::SourceEnded);

    loop {
        if pending_media && sub_frames {
            let maybe_frame = media_rx.borrow().clone();
            if let Some(frame) = maybe_frame
                && frame.seq != last_frame_seq
            {
                let mut sent = false;
                let mut socket_err = false;

                #[cfg(feature = "video-h264")]
                if video_codec == VideoCodec::H264 {
                    let f_seq = frame.seq;
                    let f_w = frame.width;
                    let f_h = frame.height;
                    let enc = Arc::clone(&h264_encoder);
                    if let Ok(Ok(pkt)) = tokio::task::spawn_blocking(move || {
                        let mut guard = enc.lock().unwrap_or_else(|e| e.into_inner());
                        guard.encode_frame(&frame)
                    })
                    .await
                        && !pkt.is_empty()
                    {
                        let payload = encode_media_frame(TAG_H264, f_seq, f_w, f_h, &pkt);
                        let total_len = BINARY_FRAME_HEADER_LEN + payload.len();
                        if total_len <= CHANNEL_MAX_FRAME_BYTES && window.can_send(total_len) {
                            let encoded = encode_binary_frame(down_seq, &payload);
                            window.record_sent(down_seq, encoded.len());
                            down_seq += 1;
                            if socket.send(Message::Binary(encoded.into())).await.is_err() {
                                socket_err = true;
                            } else {
                                last_frame_seq = f_seq;
                                sent = true;
                            }
                        } else {
                            // Reset encoder so next delivered frame starts with a fresh SPS/PPS/IDR keyframe.
                            let mut guard = h264_encoder.lock().unwrap_or_else(|e| e.into_inner());
                            *guard = crate::video::H264StreamEncoder::new();
                        }
                    }
                    if socket_err {
                        close_reason = None;
                        break;
                    }
                    if sent {
                        pending_media = false;
                    }
                } else {
                    if let Ok(jpeg) = state
                        .media_cache
                        .get_encoded_jpeg(&frame, frame_quality, DEFAULT_FRAME_MAX_WIDTH)
                        .await
                    {
                        let (served_w, served_h) =
                            served_dimensions(frame.width, frame.height, DEFAULT_FRAME_MAX_WIDTH);
                        let payload =
                            encode_media_frame(TAG_JPEG, frame.seq, served_w, served_h, &jpeg);
                        let total_len = BINARY_FRAME_HEADER_LEN + payload.len();
                        if total_len <= CHANNEL_MAX_FRAME_BYTES && window.can_send(total_len) {
                            state
                                .media_cache
                                .record_served_dims(frame.seq, served_w, served_h);
                            let encoded = encode_binary_frame(down_seq, &payload);
                            window.record_sent(down_seq, encoded.len());
                            down_seq += 1;
                            if socket.send(Message::Binary(encoded.into())).await.is_err() {
                                socket_err = true;
                            } else {
                                last_frame_seq = frame.seq;
                                sent = true;
                            }
                        }
                    }
                    if socket_err {
                        close_reason = None;
                        break;
                    }
                    if sent {
                        pending_media = false;
                    }
                }

                #[cfg(not(feature = "video-h264"))]
                {
                    let _ = video_codec;
                    if let Ok(jpeg) = state
                        .media_cache
                        .get_encoded_jpeg(&frame, frame_quality, DEFAULT_FRAME_MAX_WIDTH)
                        .await
                    {
                        let (served_w, served_h) =
                            served_dimensions(frame.width, frame.height, DEFAULT_FRAME_MAX_WIDTH);
                        let payload =
                            encode_media_frame(TAG_JPEG, frame.seq, served_w, served_h, &jpeg);
                        let total_len = BINARY_FRAME_HEADER_LEN + payload.len();
                        if total_len <= CHANNEL_MAX_FRAME_BYTES && window.can_send(total_len) {
                            state
                                .media_cache
                                .record_served_dims(frame.seq, served_w, served_h);
                            let encoded = encode_binary_frame(down_seq, &payload);
                            window.record_sent(down_seq, encoded.len());
                            down_seq += 1;
                            if socket.send(Message::Binary(encoded.into())).await.is_err() {
                                socket_err = true;
                            } else {
                                last_frame_seq = frame.seq;
                                sent = true;
                            }
                        }
                    }
                    if socket_err {
                        close_reason = None;
                        break;
                    }
                    if sent {
                        pending_media = false;
                    }
                }
            } else {
                pending_media = false;
            }
        }

        if pending_a11y && sub_a11y {
            let seq = *a11y_rx.borrow();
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
                let lines = format_delta_lines(&delta);
                let payload = encode_text_frame(TAG_A11Y_LINES, curr.seq, &lines);
                let total_len = BINARY_FRAME_HEADER_LEN + payload.len();
                if total_len <= CHANNEL_MAX_FRAME_BYTES && window.can_send(total_len) {
                    let encoded = encode_binary_frame(down_seq, &payload);
                    window.record_sent(down_seq, encoded.len());
                    down_seq += 1;
                    if socket.send(Message::Binary(encoded.into())).await.is_err() {
                        close_reason = None;
                        break;
                    }
                    last_a11y_seq = curr.seq;
                    pending_a11y = false;
                }
            } else {
                pending_a11y = false;
            }
        }

        tokio::select! {
            biased;

            Some(payload) = out_rx.recv() => {
                let bounded = if BINARY_FRAME_HEADER_LEN + payload.len() <= CHANNEL_MAX_FRAME_BYTES {
                    payload
                } else {
                    let err = json!({
                        "type": "error",
                        "error": format!("call result exceeds max_frame_bytes ({CHANNEL_MAX_FRAME_BYTES})"),
                    });
                    encode_call_result_frame(err.to_string().as_bytes())
                };
                let encoded = encode_binary_frame(down_seq, &bounded);
                window.record_sent(down_seq, encoded.len());
                down_seq += 1;
                if socket.send(Message::Binary(encoded.into())).await.is_err() {
                    close_reason = None;
                    break;
                }
            }

            Some(_) = inflight.join_next(), if !inflight.is_empty() => {}

            res = media_rx.changed(), if sub_frames => {
                if res.is_err() {
                    break;
                }
                let _ = media_rx.borrow_and_update();
                pending_media = true;
            }

            res = a11y_rx.changed(), if sub_a11y => {
                if res.is_err() {
                    break;
                }
                let _ = a11y_rx.borrow_and_update();
                pending_a11y = true;
            }

            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ChannelControlFrame>(&text) {
                            Ok(ChannelControlFrame::Ack { dir: ChannelDirection::Down, seq }) => {
                                window.ack(seq);
                            }
                            Ok(ChannelControlFrame::End { .. }) => {
                                close_reason = Some(ChannelCloseReason::Client);
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => {}
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        let Some((seq, payload)) = decode_binary_frame(&bytes) else {
                            close_reason = Some(ChannelCloseReason::Error);
                            break;
                        };
                        if seq != expected_up_seq {
                            close_reason = Some(ChannelCloseReason::Error);
                            break;
                        }
                        expected_up_seq += 1;

                        let ack = ChannelControlFrame::Ack {
                            dir: ChannelDirection::Up,
                            seq,
                        };
                        if !send_control_frame(&mut socket, &ack).await {
                            close_reason = None;
                            break;
                        }

                        let Ok(parsed) = serde_json::from_slice::<ClientMsg>(payload) else {
                            let err = json!({
                                "type": "error",
                                "error": "invalid client message JSON",
                            });
                            let _ = out_tx
                                .try_send(encode_call_result_frame(err.to_string().as_bytes()));
                            continue;
                        };

                        match parsed {
                            ClientMsg::Ping { .. } => {}
                            ClientMsg::Subscribe { frames, a11y, quality, codec, .. } => {
                                sub_frames = frames;
                                sub_a11y = a11y;
                                frame_quality = quality.clamp(1, 100);
                                video_codec = codec;
                            }
                            ClientMsg::Call { id, capability, args, wait_ms } => {
                                if !verify_session_live(&state.app_state, &session_id, &cap_token) {
                                    let err = json!({
                                        "type": "result",
                                        "id": id,
                                        "ok": false,
                                        "error": "session expired or closed",
                                    });
                                    let frame = encode_binary_frame(
                                        down_seq,
                                        &encode_call_result_frame(err.to_string().as_bytes()),
                                    );
                                    let _ = socket.send(Message::Binary(frame.into())).await;
                                    close_reason = Some(ChannelCloseReason::SessionEnded);
                                    break;
                                }
                                let Ok(permit) = Arc::clone(&call_semaphore).try_acquire_owned() else {
                                    let err = json!({
                                        "type": "result",
                                        "id": id,
                                        "ok": false,
                                        "error": "too many concurrent calls",
                                    });
                                    let _ = out_tx
                                        .send(encode_call_result_frame(err.to_string().as_bytes()))
                                        .await;
                                    continue;
                                };
                                let app_state = state.app_state.clone();
                                let sid = session_id.clone();
                                let tok = cap_token.clone();
                                let tx = out_tx.clone();
                                let mut c_rx = cancel_rx.clone();
                                inflight.spawn(async move {
                                    let _permit = permit;
                                    let req = JobStartRequest {
                                        session_id: SessionId(sid),
                                        cap_token: tok,
                                        payload: JobPayload::Capability {
                                            name: capability,
                                            params: args,
                                        },
                                        cwd: None,
                                        capabilities: Vec::new(),
                                        idempotency_key: None,
                                        dry_run: false,
                                        expected_revision: None,
                                        wait_ms: Some(wait_ms.unwrap_or(DEFAULT_CALL_WAIT_MS)),
                                    };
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
                                    let _ = tx
                                        .send(encode_call_result_frame(msg.to_string().as_bytes()))
                                        .await;
                                });
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        close_reason = None;
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => {
                        close_reason = None;
                        break;
                    }
                }
            }
        }
    }

    let _ = cancel_tx.send(true);
    while inflight.join_next().await.is_some() {}
    if let Some(reason) = close_reason {
        let end = ChannelControlFrame::End {
            close_reason: reason,
            detail: None,
        };
        let _ = send_control_frame(&mut socket, &end).await;
    }
    let _ = state.backend.release_all_inputs().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use axp_core::AxpRuntime;
    use axp_cu_core::{
        A11ySnapshot, BoxFuture, ClickButton, CuResult, ExecResult, PixelFormat, RawFrame,
        Screenshot,
    };
    use axp_transport::ServerPolicy;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    struct MockBackend;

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
            Box::pin(async { Ok(ok_exec()) })
        }
    }

    #[test]
    fn downstream_window_tracks_and_acks_cumulatively() {
        let mut win = DownstreamWindow::new(100);
        assert!(win.can_send(60));
        win.record_sent(1, 60);
        assert_eq!(win.in_flight_bytes(), 60);
        assert!(win.can_send(40));
        assert!(!win.can_send(41));

        win.record_sent(2, 30);
        assert_eq!(win.in_flight_bytes(), 90);
        assert!(!win.can_send(11));

        // Ack seq 0 releases nothing.
        win.ack(0);
        assert_eq!(win.in_flight_bytes(), 90);

        // Ack seq 2 releases both 1 and 2.
        win.ack(2);
        assert_eq!(win.in_flight_bytes(), 0);
        assert!(win.can_send(100));

        // Ack beyond sent is a safe no-op.
        win.ack(99);
        assert_eq!(win.in_flight_bytes(), 0);
    }

    #[test]
    fn media_and_text_frames_roundtrip_with_axp_proto_binary_codec() {
        let body = b"\xff\xd8\xff\xe0jpeg-data";
        let payload = encode_media_frame(TAG_JPEG, 42, 1280, 720, body);
        let wire = encode_binary_frame(7, &payload);

        let (wire_seq, wire_payload) = decode_binary_frame(&wire).expect("decode wire frame");
        assert_eq!(wire_seq, 7);

        let (tag, frame_seq, w, h, decoded_body) =
            decode_media_frame(wire_payload).expect("decode media frame");
        assert_eq!(tag, TAG_JPEG);
        assert_eq!(frame_seq, 42);
        assert_eq!(w, 1280);
        assert_eq!(h, 720);
        assert_eq!(decoded_body, body);

        assert!(decode_media_frame(&payload[..MEDIA_HEADER_LEN - 1]).is_none());

        let text_payload = encode_text_frame(TAG_A11Y_LINES, 9, "n1\tbutton\tOK");
        let text_wire = encode_binary_frame(8, &text_payload);
        let (t_seq, t_payload) = decode_binary_frame(&text_wire).expect("decode text wire frame");
        assert_eq!(t_seq, 8);
        assert_eq!(t_payload[0], TAG_A11Y_LINES);
        assert_eq!(
            u64::from_le_bytes(t_payload[1..9].try_into().expect("seq bytes")),
            9
        );
        assert_eq!(&t_payload[9..], b"n1\tbutton\tOK");
    }

    #[test]
    fn hello_control_frame_serializes_with_expected_limits() {
        let hello = ChannelControlFrame::Hello {
            channel_id: ChannelId("ch_desktop_1".to_string()),
            role: ChannelRole::Control,
            down_next_seq: 1,
            up_next_seq: 1,
            limits: ChannelLimits {
                max_frame_bytes: CHANNEL_MAX_FRAME_BYTES as u64,
                window_bytes: CHANNEL_WINDOW_BYTES as u64,
                max_up_frames: 64,
                replay_bytes: 0,
                max_observers: 1,
                controller_stall_ms: 30_000,
                ping_interval_ms: 15_000,
                max_lease_ttl_ms: None,
                max_lease_depth: None,
                max_lease_requests: None,
                lease_request_timeout_ms: None,
                max_takeovers_per_minute: None,
            },
            control_epoch: None,
            prior_epoch_end_seq: None,
            prior_epoch_unknown: None,
            lease_id: None,
            pending: None,
        };
        let json = serde_json::to_string(&hello).expect("serialize hello");
        let decoded: ChannelControlFrame = serde_json::from_str(&json).expect("deserialize hello");
        assert_eq!(decoded, hello);
    }

    #[tokio::test]
    async fn channel_desktop_rejects_missing_auth_query_token_and_cross_origin() {
        let backend = Arc::new(MockBackend);
        let media_cache = Arc::new(MediaCache::new(Arc::clone(&backend)));
        let a11y_cache = Arc::new(A11yCache::new(Arc::clone(&backend)));
        let runtime = AxpRuntime::new();
        let app_state = AppState::with_runtime(runtime)
            .try_with_policy(ServerPolicy {
                allow_dev_none: true,
                allow_in_process_providers: true,
                ..Default::default()
            })
            .expect("policy");
        let router = channel_router(ChannelState {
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

        for q in ["?cap_token=leak", "?token=x", "?cap%5ftoken=x"] {
            let res = send_raw_get(
                addr,
                &format!(
                    "GET /channel/desktop{q} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
                ),
            )
            .await;
            assert!(
                res.starts_with("HTTP/1.1 401"),
                "expected 401 for {q}, got: {res}"
            );
        }

        let res_no_auth = send_raw_get(
            addr,
            &format!("GET /channel/desktop HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            res_no_auth.starts_with("HTTP/1.1 401"),
            "expected 401 for missing auth, got: {res_no_auth}"
        );

        let res_origin = send_raw_get(
            addr,
            &format!(
                "GET /channel/desktop HTTP/1.1\r\nHost: {addr}\r\nOrigin: https://evil.example\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            res_origin.starts_with("HTTP/1.1 403"),
            "expected 403 for cross-origin, got: {res_origin}"
        );
    }
}
