//! Model-agnostic UI grounding trait, types, and built-in [`GridGrounder`].

use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use axp_cu_core::{RawFrame, convert_to_rgb8};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::vision::{GridSpec, detect_grid_target_from_rgb};

/// Boxed `Send` future returned by [`Grounder::ground`].
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Natural-language or structured intent describing the UI element to locate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroundingIntent {
    /// Target description or query (for example, `"Submit button"`).
    pub query: String,
    /// Optional disambiguating hint (for example, `"bottom-right toolbar"`).
    pub hint: Option<String>,
}

impl GroundingIntent {
    /// Creates a new [`GroundingIntent`] with no hint.
    #[must_use]
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            hint: None,
        }
    }

    /// Attaches an optional disambiguating hint.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Axis-aligned bounding box in pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundingBox {
    /// Top-left X coordinate in pixels.
    pub x: f32,
    /// Top-left Y coordinate in pixels.
    pub y: f32,
    /// Box width in pixels.
    pub width: f32,
    /// Box height in pixels.
    pub height: f32,
}

/// Located UI target in pixel coordinates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundingTarget {
    /// Target center X coordinate in pixels.
    pub x: f32,
    /// Target center Y coordinate in pixels.
    pub y: f32,
    /// Model or heuristic confidence in `[0.0, 1.0]`.
    pub confidence: f32,
    /// Optional bounding box in pixels.
    pub bbox: Option<BoundingBox>,
    /// Optional predicted label.
    pub label: Option<String>,
    /// End-to-end grounding latency in milliseconds.
    pub latency_ms: u64,
}

/// Errors returned by [`Grounder`] implementations.
#[derive(Debug, Error)]
pub enum GroundingError {
    /// Invalid frame, intent, or grounder configuration.
    #[error("invalid grounding input: {0}")]
    InvalidInput(String),
    /// Failed to convert or encode the input frame.
    #[error("frame encoding failed: {0}")]
    Encode(String),
    /// Network or IPC transport failure.
    #[error("transport error: {0}")]
    Transport(String),
    /// Failed to parse model or service output.
    #[error("parse error: {0}")]
    Parse(String),
    /// Model or heuristic inference failure.
    #[error("inference error: {0}")]
    Inference(String),
}

/// Model-agnostic interface for locating UI targets in a [`RawFrame`].
pub trait Grounder: Send + Sync {
    /// Locates the target described by `intent` within `frame`.
    ///
    /// Returns `Ok(None)` when no target meets the grounder's threshold.
    fn ground<'a>(
        &'a self,
        frame: &'a RawFrame,
        intent: &'a GroundingIntent,
    ) -> BoxFuture<'a, Result<Option<GroundingTarget>, GroundingError>>;
}

/// Deterministic grid-based [`Grounder`] backed by [`detect_grid_target_from_rgb`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GridGrounder {
    /// Grid dimensions and color dominance threshold.
    pub spec: GridSpec,
}

impl GridGrounder {
    /// Creates a [`GridGrounder`] with the given [`GridSpec`].
    #[must_use]
    pub const fn new(spec: GridSpec) -> Self {
        Self { spec }
    }
}

impl Grounder for GridGrounder {
    fn ground<'a>(
        &'a self,
        frame: &'a RawFrame,
        _intent: &'a GroundingIntent,
    ) -> BoxFuture<'a, Result<Option<GroundingTarget>, GroundingError>> {
        Box::pin(async move {
            let started = Instant::now();
            let rgb = convert_to_rgb8(&frame.bytes, frame.width, frame.height, frame.format)
                .map_err(|e| GroundingError::InvalidInput(e.to_string()))?;

            let detected = detect_grid_target_from_rgb(frame.width, frame.height, &rgb, self.spec)
                .map_err(|e| GroundingError::Inference(e.to_string()))?;

            let latency_ms = started.elapsed().as_millis() as u64;

            Ok(detected.map(|target| {
                let cell_w = frame.width as f32 / self.spec.cols as f32;
                let cell_h = frame.height as f32 / self.spec.rows as f32;
                let center_x = (target.x as f32 + 0.5) * cell_w;
                let center_y = (target.y as f32 + 0.5) * cell_h;
                let confidence = (target.score as f32 / 255.0).clamp(0.0, 1.0);

                GroundingTarget {
                    x: center_x,
                    y: center_y,
                    confidence,
                    bbox: Some(BoundingBox {
                        x: target.x as f32 * cell_w,
                        y: target.y as f32 * cell_h,
                        width: cell_w,
                        height: cell_h,
                    }),
                    label: None,
                    latency_ms,
                }
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use axp_cu_core::PixelFormat;

    use super::*;

    fn block_on_ready<F: Future>(fut: F) -> F::Output {
        let mut cx = Context::from_waker(Waker::noop());
        let mut pinned = std::pin::pin!(fut);
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(out) => out,
            Poll::Pending => panic!("GridGrounder future unexpectedly returned Pending"),
        }
    }

    #[test]
    fn grid_grounder_locates_blue_cell_center() {
        let width = 32u32;
        let height = 32u32;
        let mut bytes = vec![10u8; (width * height * 3) as usize];

        // Paint cell (1, 1) in a 2x2 grid (x in 16..32, y in 16..32) bright blue.
        for y in 16..32 {
            for x in 16..32 {
                let idx = ((y * width + x) * 3) as usize;
                bytes[idx] = 0;
                bytes[idx + 1] = 0;
                bytes[idx + 2] = 255;
            }
        }

        let frame = RawFrame {
            width,
            height,
            format: PixelFormat::Rgb8,
            bytes,
            display: None,
        };
        let grounder = GridGrounder::new(GridSpec {
            cols: 2,
            rows: 2,
            min_blue_dominance: 60,
        });
        let intent = GroundingIntent::new("blue cell");

        let target = block_on_ready(grounder.ground(&frame, &intent))
            .expect("grounding should succeed")
            .expect("target should be detected");

        assert!((target.x - 24.0).abs() < 1e-4);
        assert!((target.y - 24.0).abs() < 1e-4);
        assert!(target.confidence > 0.9);
        let bbox = target.bbox.expect("bbox should be present");
        assert!((bbox.x - 16.0).abs() < 1e-4);
        assert!((bbox.y - 16.0).abs() < 1e-4);
        assert!((bbox.width - 16.0).abs() < 1e-4);
        assert!((bbox.height - 16.0).abs() < 1e-4);
    }

    #[test]
    fn grid_grounder_rejects_invalid_frame() {
        let frame = RawFrame {
            width: 0,
            height: 0,
            format: PixelFormat::Rgb8,
            bytes: Vec::new(),
            display: None,
        };
        let grounder = GridGrounder::default();
        let intent = GroundingIntent::new("anything");
        let err = block_on_ready(grounder.ground(&frame, &intent)).unwrap_err();
        assert!(matches!(err, GroundingError::InvalidInput(_)));
    }
}
