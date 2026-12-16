//! Pure-Rust ONNX [`Grounder`] adapter backed by `tract-onnx`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axp_cu_core::{RawFrame, convert_to_rgb8};
use image::{RgbImage, imageops};
use tract_onnx::prelude::*;

use crate::grounder::{
    BoundingBox, BoxFuture, Grounder, GroundingError, GroundingIntent, GroundingTarget,
};

type OnnxRunnable = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

/// Output tensor layout produced by the ONNX detection model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnnxOutputLayout {
    /// YOLOv8-style `[1, 4 + num_classes, num_anchors]` where rows 0..4 are `(cx, cy, w, h)`.
    YoloV8,
    /// Post-NMS or generic `[1, num_detections, 5+]` where columns are `(x1, y1, x2, y2, score, ...)`.
    XyxyScore,
}

/// Configuration for [`OnnxGrounder`].
#[derive(Debug, Clone, PartialEq)]
pub struct OnnxGrounderConfig {
    /// Filesystem path to the user-supplied `.onnx` model.
    pub model_path: PathBuf,
    /// Model input tensor width in pixels.
    pub input_width: u32,
    /// Model input tensor height in pixels.
    pub input_height: u32,
    /// Minimum confidence score in `[0.0, 1.0]` required to return a target.
    pub confidence_threshold: f32,
    /// Output tensor layout used to decode detections.
    pub output_layout: OnnxOutputLayout,
}

/// Pure-Rust ONNX [`Grounder`] executing any user-provided `.onnx` model via `tract-onnx`.
#[derive(Clone)]
pub struct OnnxGrounder {
    plan: Arc<OnnxRunnable>,
    config: OnnxGrounderConfig,
}

impl std::fmt::Debug for OnnxGrounder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnnxGrounder")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OnnxGrounder {
    /// Loads and optimizes the `.onnx` model specified by `config`.
    pub fn new(config: OnnxGrounderConfig) -> Result<Self, GroundingError> {
        if config.input_width == 0 || config.input_height == 0 {
            return Err(GroundingError::InvalidInput(
                "onnx input_width and input_height must be non-zero".to_owned(),
            ));
        }
        if !config.confidence_threshold.is_finite()
            || !(0.0..=1.0).contains(&config.confidence_threshold)
        {
            return Err(GroundingError::InvalidInput(
                "onnx confidence_threshold must be finite and within [0.0, 1.0]".to_owned(),
            ));
        }

        let model = tract_onnx::onnx()
            .model_for_path(&config.model_path)
            .map_err(|e| GroundingError::Inference(e.to_string()))?
            .with_input_fact(
                0,
                InferenceFact::dt_shape(
                    f32::datum_type(),
                    tvec!(
                        1,
                        3,
                        config.input_height as usize,
                        config.input_width as usize
                    ),
                ),
            )
            .map_err(|e| GroundingError::Inference(e.to_string()))?
            .into_optimized()
            .map_err(|e| GroundingError::Inference(e.to_string()))?
            .into_runnable()
            .map_err(|e| GroundingError::Inference(e.to_string()))?;

        Ok(Self {
            plan: Arc::new(model),
            config,
        })
    }
}

impl Grounder for OnnxGrounder {
    fn ground<'a>(
        &'a self,
        frame: &'a RawFrame,
        _intent: &'a GroundingIntent,
    ) -> BoxFuture<'a, Result<Option<GroundingTarget>, GroundingError>> {
        Box::pin(async move {
            let started = Instant::now();
            let frame_bytes = frame.bytes.clone();
            let frame_format = frame.format;
            let in_w = self.config.input_width;
            let in_h = self.config.input_height;
            let frame_w = frame.width;
            let frame_h = frame.height;
            let threshold = self.config.confidence_threshold;
            let layout = self.config.output_layout;
            let plan = Arc::clone(&self.plan);

            let target = tokio::task::spawn_blocking(
                move || -> Result<Option<GroundingTarget>, GroundingError> {
                    let rgb = convert_to_rgb8(&frame_bytes, frame_w, frame_h, frame_format)
                        .map_err(|e| GroundingError::InvalidInput(e.to_string()))?;
                    let img = RgbImage::from_raw(frame_w, frame_h, rgb).ok_or_else(|| {
                        GroundingError::InvalidInput("RGB buffer size mismatch".to_owned())
                    })?;
                    let resized =
                        imageops::resize(&img, in_w, in_h, imageops::FilterType::Triangle);

                    let hw = (in_w as usize) * (in_h as usize);
                    let mut nchw = vec![0.0f32; 3 * hw];
                    for (idx, px) in resized.pixels().enumerate() {
                        nchw[idx] = f32::from(px[0]) / 255.0;
                        nchw[hw + idx] = f32::from(px[1]) / 255.0;
                        nchw[2 * hw + idx] = f32::from(px[2]) / 255.0;
                    }

                    let tensor = tract_ndarray::Array4::from_shape_vec(
                        (1, 3, in_h as usize, in_w as usize),
                        nchw,
                    )
                    .map_err(|e| GroundingError::Encode(e.to_string()))?
                    .into_tensor();

                    let outputs = plan
                        .run(tvec!(tensor.into()))
                        .map_err(|e| GroundingError::Inference(e.to_string()))?;

                    let first = outputs.first().ok_or_else(|| {
                        GroundingError::Inference("model produced no outputs".to_owned())
                    })?;
                    let view = first
                        .to_array_view::<f32>()
                        .map_err(|e| GroundingError::Inference(e.to_string()))?;

                    let shape = view.shape();
                    let data = view.as_slice().ok_or_else(|| {
                        GroundingError::Inference("output tensor is not contiguous".to_owned())
                    })?;

                    let decoded = match layout {
                        OnnxOutputLayout::YoloV8 => {
                            decode_yolov8(data, shape, in_w, in_h, frame_w, frame_h, threshold)?
                        }
                        OnnxOutputLayout::XyxyScore => {
                            decode_xyxy_score(data, shape, in_w, in_h, frame_w, frame_h, threshold)?
                        }
                    };

                    Ok(decoded)
                },
            )
            .await
            .map_err(|e| GroundingError::Inference(e.to_string()))??;

            let latency_ms = started.elapsed().as_millis() as u64;
            Ok(target.map(|mut t| {
                t.latency_ms = latency_ms;
                t
            }))
        })
    }
}

/// Decodes a YOLOv8-style `[1, 4 + C, N]` tensor into the highest-confidence [`GroundingTarget`].
pub fn decode_yolov8(
    data: &[f32],
    shape: &[usize],
    input_width: u32,
    input_height: u32,
    frame_width: u32,
    frame_height: u32,
    confidence_threshold: f32,
) -> Result<Option<GroundingTarget>, GroundingError> {
    if shape.len() != 3 || shape[0] != 1 || shape[1] < 5 {
        return Err(GroundingError::Parse(format!(
            "expected YOLOv8 shape [1, 4+C, N] with C>=1, got {shape:?}"
        )));
    }
    let channels = shape[1];
    let anchors = shape[2];
    if data.len() < channels * anchors {
        return Err(GroundingError::Parse(
            "YOLOv8 output slice shorter than tensor shape".to_owned(),
        ));
    }

    let scale_x = frame_width as f32 / input_width.max(1) as f32;
    let scale_y = frame_height as f32 / input_height.max(1) as f32;
    let max_w = frame_width as f32;
    let max_h = frame_height as f32;

    let mut best: Option<GroundingTarget> = None;

    for a in 0..anchors {
        let mut best_score = f32::NEG_INFINITY;
        for c in 4..channels {
            let score = data[c * anchors + a];
            if score.is_finite() && score > best_score {
                best_score = score;
            }
        }
        if !best_score.is_finite() || best_score < confidence_threshold {
            continue;
        }
        if best.as_ref().is_some_and(|b| best_score <= b.confidence) {
            continue;
        }

        let cx = data[a];
        let cy = data[anchors + a];
        let w = data[2 * anchors + a];
        let h = data[3 * anchors + a];
        if !cx.is_finite() || !cy.is_finite() || !w.is_finite() || !h.is_finite() {
            continue;
        }

        let scaled_cx = (cx * scale_x).clamp(0.0, max_w);
        let scaled_cy = (cy * scale_y).clamp(0.0, max_h);
        let scaled_w = (w * scale_x).max(0.0);
        let scaled_h = (h * scale_y).max(0.0);

        best = Some(GroundingTarget {
            x: scaled_cx,
            y: scaled_cy,
            confidence: best_score.clamp(0.0, 1.0),
            bbox: Some(BoundingBox {
                x: (scaled_cx - scaled_w * 0.5).clamp(0.0, max_w),
                y: (scaled_cy - scaled_h * 0.5).clamp(0.0, max_h),
                width: scaled_w,
                height: scaled_h,
            }),
            label: None,
            latency_ms: 0,
        });
    }

    Ok(best)
}

/// Decodes a `[1, N, 5+]` `(x1, y1, x2, y2, score, ...)` tensor into the highest-confidence [`GroundingTarget`].
pub fn decode_xyxy_score(
    data: &[f32],
    shape: &[usize],
    input_width: u32,
    input_height: u32,
    frame_width: u32,
    frame_height: u32,
    confidence_threshold: f32,
) -> Result<Option<GroundingTarget>, GroundingError> {
    if shape.len() != 3 || shape[0] != 1 || shape[2] < 5 {
        return Err(GroundingError::Parse(format!(
            "expected XyxyScore shape [1, N, 5+], got {shape:?}"
        )));
    }
    let count = shape[1];
    let stride = shape[2];
    if data.len() < count * stride {
        return Err(GroundingError::Parse(
            "XyxyScore output slice shorter than tensor shape".to_owned(),
        ));
    }

    let scale_x = frame_width as f32 / input_width.max(1) as f32;
    let scale_y = frame_height as f32 / input_height.max(1) as f32;
    let max_w = frame_width as f32;
    let max_h = frame_height as f32;

    let mut best: Option<GroundingTarget> = None;

    for i in 0..count {
        let row = &data[i * stride..(i + 1) * stride];
        let score = row[4];
        if !score.is_finite() || score < confidence_threshold {
            continue;
        }
        if best.as_ref().is_some_and(|b| score <= b.confidence) {
            continue;
        }

        let (x1, y1, x2, y2) = (row[0], row[1], row[2], row[3]);
        if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
            continue;
        }

        let sx1 = (x1 * scale_x).clamp(0.0, max_w);
        let sy1 = (y1 * scale_y).clamp(0.0, max_h);
        let sx2 = (x2 * scale_x).clamp(0.0, max_w);
        let sy2 = (y2 * scale_y).clamp(0.0, max_h);

        let left = sx1.min(sx2);
        let top = sy1.min(sy2);
        let width = (sx2 - sx1).abs();
        let height = (sy2 - sy1).abs();

        best = Some(GroundingTarget {
            x: (left + width * 0.5).clamp(0.0, max_w),
            y: (top + height * 0.5).clamp(0.0, max_h),
            confidence: score.clamp(0.0, 1.0),
            bbox: Some(BoundingBox {
                x: left,
                y: top,
                width,
                height,
            }),
            label: None,
            latency_ms: 0,
        });
    }

    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_config() {
        let zero_dim = OnnxGrounderConfig {
            model_path: PathBuf::from("nonexistent.onnx"),
            input_width: 0,
            input_height: 640,
            confidence_threshold: 0.5,
            output_layout: OnnxOutputLayout::YoloV8,
        };
        assert!(matches!(
            OnnxGrounder::new(zero_dim),
            Err(GroundingError::InvalidInput(_))
        ));

        let bad_thresh = OnnxGrounderConfig {
            model_path: PathBuf::from("nonexistent.onnx"),
            input_width: 640,
            input_height: 640,
            confidence_threshold: 1.5,
            output_layout: OnnxOutputLayout::YoloV8,
        };
        assert!(matches!(
            OnnxGrounder::new(bad_thresh),
            Err(GroundingError::InvalidInput(_))
        ));
    }

    #[test]
    fn decode_yolov8_scales_and_selects_highest_confidence() {
        // Shape [1, 5, 2]: 2 anchors, 1 class.
        // Anchor 0: cx=100, cy=50, w=20, h=10, score=0.4
        // Anchor 1: cx=320, cy=160, w=40, h=20, score=0.85
        let data = vec![
            100.0, 320.0, // cx
            50.0, 160.0, // cy
            20.0, 40.0, // w
            10.0, 20.0, // h
            0.4, 0.85, // class 0 score
        ];
        let target = decode_yolov8(&data, &[1, 5, 2], 640, 320, 1280, 640, 0.5)
            .expect("decode should succeed")
            .expect("target should be above threshold");

        assert!((target.x - 640.0).abs() < 1e-4);
        assert!((target.y - 320.0).abs() < 1e-4);
        assert!((target.confidence - 0.85).abs() < 1e-4);
        let bbox = target.bbox.expect("bbox present");
        assert!((bbox.width - 80.0).abs() < 1e-4);
        assert!((bbox.height - 40.0).abs() < 1e-4);
    }

    #[test]
    fn decode_xyxy_score_handles_threshold_and_clamping() {
        let data = vec![
            10.0, 10.0, 50.0, 50.0, 0.3, // below threshold
            300.0, 100.0, 700.0, 200.0, 0.9, // x2 exceeds input_width -> clamped
        ];
        let target = decode_xyxy_score(&data, &[1, 2, 5], 640, 320, 1280, 640, 0.5)
            .expect("decode should succeed")
            .expect("target should be above threshold");

        assert!((target.confidence - 0.9).abs() < 1e-4);
        let bbox = target.bbox.expect("bbox present");
        assert!((bbox.x - 600.0).abs() < 1e-4);
        assert!((bbox.y - 200.0).abs() < 1e-4);
        assert!((bbox.width - 680.0).abs() < 1e-4);
        assert!((bbox.height - 200.0).abs() < 1e-4);

        let none = decode_xyxy_score(&data, &[1, 2, 5], 640, 320, 1280, 640, 0.95)
            .expect("decode should succeed");
        assert!(none.is_none());
    }
}
