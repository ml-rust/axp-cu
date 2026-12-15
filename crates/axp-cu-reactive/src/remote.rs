//! Generic OpenAI-compatible remote vision [`Grounder`] adapter.

use std::io::Cursor;
use std::time::{Duration, Instant};

use axp_cu_core::{RawFrame, convert_to_rgb8};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder};
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;

use crate::grounder::{
    BoundingBox, BoxFuture, Grounder, GroundingError, GroundingIntent, GroundingTarget,
};

const DEFAULT_SYSTEM_PROMPT: &str = "You are a UI element grounder. Given a screenshot and a target description, respond ONLY with JSON: {\"x\": <center_x_px>, \"y\": <center_y_px>, \"confidence\": <0_to_1>, \"bbox\": {\"x\": <left_px>, \"y\": <top_px>, \"width\": <w_px>, \"height\": <h_px>}} or {\"found\": false} if not visible.";

/// Configuration for [`OpenAiCompatGrounder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteGrounderConfig {
    /// Base URL of the OpenAI-compatible API (for example, `http://127.0.0.1:8000/v1`).
    pub base_url: String,
    /// Model identifier expected by the remote endpoint.
    pub model: String,
    /// Optional bearer token for `Authorization` header.
    pub api_key: Option<String>,
    /// HTTP request timeout in milliseconds.
    pub timeout_ms: u64,
    /// Optional custom system prompt overriding the default grounding prompt.
    pub system_prompt: Option<String>,
    /// JPEG encoding quality in `1..=100`.
    pub jpeg_quality: u8,
}

impl RemoteGrounderConfig {
    /// Creates a validated [`RemoteGrounderConfig`].
    ///
    /// Returns [`GroundingError::InvalidInput`] if `base_url` or `model` is empty/whitespace.
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, GroundingError> {
        let base_url = base_url.into().trim().trim_end_matches('/').to_owned();
        let model = model.into().trim().to_owned();
        if base_url.is_empty() {
            return Err(GroundingError::InvalidInput(
                "remote grounder base_url must not be empty".to_owned(),
            ));
        }
        if model.is_empty() {
            return Err(GroundingError::InvalidInput(
                "remote grounder model must not be empty".to_owned(),
            ));
        }
        Ok(Self {
            base_url,
            model,
            api_key: None,
            timeout_ms: 15_000,
            system_prompt: None,
            jpeg_quality: 85,
        })
    }
}

/// Persistent HTTP client for any OpenAI-compatible `/chat/completions` vision endpoint.
#[derive(Debug, Clone)]
pub struct OpenAiCompatGrounder {
    client: Client,
    config: RemoteGrounderConfig,
    endpoint: String,
}

impl OpenAiCompatGrounder {
    /// Builds an [`OpenAiCompatGrounder`] with a pooled `reqwest::Client`.
    pub fn new(config: RemoteGrounderConfig) -> Result<Self, GroundingError> {
        let base = config.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(GroundingError::InvalidInput(
                "remote grounder base_url must not be empty".to_owned(),
            ));
        }
        if config.model.trim().is_empty() {
            return Err(GroundingError::InvalidInput(
                "remote grounder model must not be empty".to_owned(),
            ));
        }
        let timeout = Duration::from_millis(config.timeout_ms.max(1));
        let client = Client::builder()
            .tcp_nodelay(true)
            .pool_max_idle_per_host(4)
            .timeout(timeout)
            .build()
            .map_err(|e| GroundingError::Transport(e.to_string()))?;

        let endpoint = format!("{base}/chat/completions");
        Ok(Self {
            client,
            config,
            endpoint,
        })
    }
}

impl Grounder for OpenAiCompatGrounder {
    fn ground<'a>(
        &'a self,
        frame: &'a RawFrame,
        intent: &'a GroundingIntent,
    ) -> BoxFuture<'a, Result<Option<GroundingTarget>, GroundingError>> {
        Box::pin(async move {
            let started = Instant::now();
            let jpeg = encode_frame_jpeg(frame, self.config.jpeg_quality)?;
            let data_url = format!("data:image/jpeg;base64,{}", BASE64_STANDARD.encode(&jpeg));

            let system_prompt = self
                .config
                .system_prompt
                .as_deref()
                .unwrap_or(DEFAULT_SYSTEM_PROMPT);

            let user_text = match &intent.hint {
                Some(hint) if !hint.trim().is_empty() => {
                    format!(
                        "Locate: {} (hint: {}). Image size: {}x{}.",
                        intent.query, hint, frame.width, frame.height
                    )
                }
                _ => format!(
                    "Locate: {}. Image size: {}x{}.",
                    intent.query, frame.width, frame.height
                ),
            };

            let body = json!({
                "model": self.config.model,
                "temperature": 0.0,
                "messages": [
                    { "role": "system", "content": system_prompt },
                    {
                        "role": "user",
                        "content": [
                            { "type": "text", "text": user_text },
                            { "type": "image_url", "image_url": { "url": data_url } }
                        ]
                    }
                ]
            });

            let mut req = self.client.post(&self.endpoint).json(&body);
            if let Some(key) = &self.config.api_key {
                req = req.bearer_auth(key);
            }

            let resp = req
                .send()
                .await
                .map_err(|e| GroundingError::Transport(e.to_string()))?;

            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(GroundingError::Transport(format!("HTTP {status}: {text}")));
            }

            let payload: ChatCompletionsResponse = resp
                .json()
                .await
                .map_err(|e| GroundingError::Parse(e.to_string()))?;

            let content = payload
                .choices
                .into_iter()
                .next()
                .and_then(|c| c.message.content)
                .ok_or_else(|| {
                    GroundingError::Parse("missing choice message content".to_owned())
                })?;

            let latency_ms = started.elapsed().as_millis() as u64;
            parse_grounding_response(&content, frame.width, frame.height, latency_ms)
        })
    }
}

pub(crate) fn encode_frame_jpeg(frame: &RawFrame, quality: u8) -> Result<Vec<u8>, GroundingError> {
    let rgb = convert_to_rgb8(&frame.bytes, frame.width, frame.height, frame.format)
        .map_err(|e| GroundingError::InvalidInput(e.to_string()))?;
    let mut out = Vec::new();
    let mut cursor = Cursor::new(&mut out);
    let encoder = JpegEncoder::new_with_quality(&mut cursor, quality.clamp(1, 100));
    encoder
        .write_image(&rgb, frame.width, frame.height, ExtendedColorType::Rgb8)
        .map_err(|e| GroundingError::Encode(e.to_string()))?;
    Ok(out)
}

pub(crate) fn parse_grounding_response(
    raw: &str,
    frame_width: u32,
    frame_height: u32,
    latency_ms: u64,
) -> Result<Option<GroundingTarget>, GroundingError> {
    let trimmed = strip_markdown_fences(raw);
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
        return Ok(None);
    }

    let parsed: RawGroundingPayload =
        serde_json::from_str(trimmed).map_err(|e| GroundingError::Parse(e.to_string()))?;

    if parsed.found == Some(false) {
        return Ok(None);
    }

    let (Some(x), Some(y)) = (parsed.x, parsed.y) else {
        return Err(GroundingError::Parse(
            "response JSON missing required 'x' and 'y' coordinates".to_owned(),
        ));
    };

    if !x.is_finite() || !y.is_finite() {
        return Err(GroundingError::Parse(
            "response coordinates must be finite numbers".to_owned(),
        ));
    }

    let confidence = parsed.confidence.unwrap_or(1.0);
    if !confidence.is_finite() {
        return Err(GroundingError::Parse(
            "response confidence must be finite".to_owned(),
        ));
    }

    let max_w = frame_width as f32;
    let max_h = frame_height as f32;

    let bbox = parsed.bbox.and_then(|b| {
        if b.x.is_finite() && b.y.is_finite() && b.width.is_finite() && b.height.is_finite() {
            Some(BoundingBox {
                x: b.x.clamp(0.0, max_w),
                y: b.y.clamp(0.0, max_h),
                width: b.width.max(0.0),
                height: b.height.max(0.0),
            })
        } else {
            None
        }
    });

    Ok(Some(GroundingTarget {
        x: x.clamp(0.0, max_w),
        y: y.clamp(0.0, max_h),
        confidence: confidence.clamp(0.0, 1.0),
        bbox,
        label: parsed.label,
        latency_ms,
    }))
}

fn strip_markdown_fences(raw: &str) -> &str {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let after_lang = rest.split_once('\n').map(|(_, body)| body).unwrap_or(rest);
        return after_lang
            .trim()
            .strip_suffix("```")
            .unwrap_or(after_lang)
            .trim();
    }
    s
}

#[derive(Debug, Deserialize)]
struct ChatCompletionsResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawGroundingPayload {
    found: Option<bool>,
    x: Option<f32>,
    y: Option<f32>,
    confidence: Option<f32>,
    bbox: Option<BoundingBox>,
    label: Option<String>,
}

#[cfg(test)]
mod tests {
    use axp_cu_core::PixelFormat;

    use super::*;

    #[test]
    fn config_rejects_empty_base_url_or_model() {
        assert!(matches!(
            RemoteGrounderConfig::new("   ", "model-a"),
            Err(GroundingError::InvalidInput(_))
        ));
        assert!(matches!(
            RemoteGrounderConfig::new("http://127.0.0.1:8000/v1", ""),
            Err(GroundingError::InvalidInput(_))
        ));
        let cfg = RemoteGrounderConfig::new("http://127.0.0.1:8000/v1/", "local-vlm")
            .expect("valid config");
        assert_eq!(cfg.base_url, "http://127.0.0.1:8000/v1");
        assert_eq!(cfg.model, "local-vlm");
    }

    #[test]
    fn encodes_rgb_frame_to_jpeg() {
        let frame = RawFrame {
            width: 8,
            height: 8,
            format: PixelFormat::Rgb8,
            bytes: vec![128u8; 8 * 8 * 3],
            display: None,
        };
        let jpeg = encode_frame_jpeg(&frame, 80).expect("jpeg encode should succeed");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
    }

    #[test]
    fn parses_plain_and_fenced_json_responses() {
        let plain = r#"{"x": 120.5, "y": 45.0, "confidence": 0.92, "bbox": {"x": 100.0, "y": 30.0, "width": 41.0, "height": 30.0}}"#;
        let t1 = parse_grounding_response(plain, 1920, 1080, 12)
            .expect("plain JSON should parse")
            .expect("target should be present");
        assert!((t1.x - 120.5).abs() < 1e-4);
        assert!((t1.y - 45.0).abs() < 1e-4);
        assert!((t1.confidence - 0.92).abs() < 1e-4);
        assert_eq!(t1.latency_ms, 12);

        let fenced = "```json\n{\"x\": 2500.0, \"y\": -10.0, \"confidence\": 1.5}\n```";
        let t2 = parse_grounding_response(fenced, 1920, 1080, 7)
            .expect("fenced JSON should parse")
            .expect("target should be present");
        assert!((t2.x - 1920.0).abs() < 1e-4);
        assert!((t2.y - 0.0).abs() < 1e-4);
        assert!((t2.confidence - 1.0).abs() < 1e-4);
    }

    #[test]
    fn parses_not_found_and_rejects_invalid_json_or_non_finite() {
        assert!(
            parse_grounding_response(r#"{"found": false}"#, 800, 600, 5)
                .expect("found:false should parse")
                .is_none()
        );
        assert!(
            parse_grounding_response("null", 800, 600, 5)
                .expect("null should parse")
                .is_none()
        );
        assert!(matches!(
            parse_grounding_response("not json", 800, 600, 5),
            Err(GroundingError::Parse(_))
        ));
        assert!(matches!(
            parse_grounding_response(r#"{"x": 1e40, "y": 10.0}"#, 800, 600, 5),
            Err(GroundingError::Parse(_))
        ));
    }
}
