//! Local OCR text extraction and candidate generation for System-1 policies.

use axp_cu_core::{DisplayGeometry, RawFrame};
use serde::{Deserialize, Serialize};

use crate::candidates::{ActionCandidate, CandidateAction, CandidateSource, sanitize_prob};
use crate::grounder::{BoundingBox, BoxFuture, GroundingError};

/// A single recognized text region produced by an [`OcrEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrBox {
    /// Recognized text content.
    pub text: String,
    /// Bounding box in frame physical pixels.
    pub bbox: BoundingBox,
    /// Recognition confidence in `[0.0, 1.0]`.
    pub confidence: f32,
}

/// Model-agnostic local OCR engine interface.
pub trait OcrEngine: Send + Sync {
    /// Extracts recognized text boxes from a captured [`RawFrame`].
    fn extract_boxes<'a>(
        &'a self,
        frame: &'a RawFrame,
    ) -> BoxFuture<'a, Result<Vec<OcrBox>, GroundingError>>;
}

/// Converts [`OcrBox`]es into [`ActionCandidate`]s for System-1 policy evaluation.
///
/// Filters out empty/whitespace-only text and boxes with non-finite coordinates
/// or non-positive dimensions. When `display` is provided, offsets `(x, y)` by
/// `(display.physical_origin_x as f32, display.physical_origin_y as f32)` so
/// multi-monitor HiDPI coordinates align with [`crate::candidates_from_a11y`].
#[must_use]
pub fn candidates_from_ocr(
    boxes: &[OcrBox],
    display: Option<&DisplayGeometry>,
) -> Vec<ActionCandidate> {
    let (ox, oy) = display.map_or((0.0_f32, 0.0_f32), |d| {
        (d.physical_origin_x as f32, d.physical_origin_y as f32)
    });

    let mut out = Vec::with_capacity(boxes.len());
    for (idx, b) in boxes.iter().enumerate() {
        let trimmed = b.text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let bb = b.bbox;
        if !bb.x.is_finite()
            || !bb.y.is_finite()
            || !bb.width.is_finite()
            || !bb.height.is_finite()
            || bb.width <= 0.0
            || bb.height <= 0.0
        {
            continue;
        }

        let x = bb.x + ox;
        let y = bb.y + oy;
        let cx = x + bb.width * 0.5;
        let cy = y + bb.height * 0.5;
        let bbox = BoundingBox {
            x,
            y,
            width: bb.width,
            height: bb.height,
        };

        out.push(ActionCandidate {
            id: format!("ocr:{idx}"),
            action: CandidateAction::Click { x: cx, y: cy },
            source: CandidateSource::Visual,
            role: None,
            label: Some(trimmed.to_owned()),
            bbox: Some(bbox),
            prior_confidence: sanitize_prob(b.confidence),
        });
    }
    out
}

/// Computes Intersection-over-Union (IoU) between two axis-aligned [`BoundingBox`]es.
fn bbox_iou(a: BoundingBox, b: BoundingBox) -> f32 {
    if !a.x.is_finite()
        || !a.y.is_finite()
        || !a.width.is_finite()
        || !a.height.is_finite()
        || !b.x.is_finite()
        || !b.y.is_finite()
        || !b.width.is_finite()
        || !b.height.is_finite()
        || a.width <= 0.0
        || a.height <= 0.0
        || b.width <= 0.0
        || b.height <= 0.0
    {
        return 0.0;
    }

    let x1 = a.x.max(b.x);
    let y1 = a.y.max(b.y);
    let x2 = (a.x + a.width).min(b.x + b.width);
    let y2 = (a.y + a.height).min(b.y + b.height);

    let iw = (x2 - x1).max(0.0);
    let ih = (y2 - y1).max(0.0);
    let inter = iw * ih;
    if inter <= 0.0 {
        return 0.0;
    }

    let area_a = (a.width.max(0.0)) * (a.height.max(0.0));
    let area_b = (b.width.max(0.0)) * (b.height.max(0.0));
    let union = area_a + area_b - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

/// Merges `primary` candidates with `fallback` candidates, deduplicating by bounding-box IoU.
///
/// Retains all `primary` candidates and appends each `fallback` candidate whose `bbox` does
/// not overlap any `primary` candidate's `bbox` with `IoU >= iou_threshold.clamp(0.0, 1.0)`.
#[must_use]
pub fn merge_candidates(
    primary: Vec<ActionCandidate>,
    fallback: Vec<ActionCandidate>,
    iou_threshold: f32,
) -> Vec<ActionCandidate> {
    let threshold = if iou_threshold.is_finite() {
        iou_threshold.clamp(0.0, 1.0)
    } else {
        1.0
    };

    let primary_boxes: Vec<BoundingBox> = primary.iter().filter_map(|p| p.bbox).collect();
    let mut out = primary;

    for cand in fallback {
        let overlaps = match cand.bbox {
            Some(fb_box) => primary_boxes
                .iter()
                .any(|&p_box| bbox_iou(p_box, fb_box) >= threshold),
            None => false,
        };
        if !overlaps {
            out.push(cand);
        }
    }
    out
}

/// Runs `engine` on `frame` and converts the extracted [`OcrBox`]es into [`ActionCandidate`]s
/// offset by `frame.display`.
pub async fn candidates_from_frame_ocr<E: OcrEngine + ?Sized>(
    engine: &E,
    frame: &RawFrame,
) -> Result<Vec<ActionCandidate>, GroundingError> {
    let boxes = engine.extract_boxes(frame).await?;
    Ok(candidates_from_ocr(&boxes, frame.display.as_ref()))
}

/// Runs `engine` on `frame`, converts the extracted [`OcrBox`]es into [`ActionCandidate`]s,
/// and merges them with `primary` using [`merge_candidates`].
pub async fn extract_and_merge_ocr<E: OcrEngine + ?Sized>(
    engine: &E,
    frame: &RawFrame,
    primary: Vec<ActionCandidate>,
    iou_threshold: f32,
) -> Result<Vec<ActionCandidate>, GroundingError> {
    let ocr_cands = candidates_from_frame_ocr(engine, frame).await?;
    Ok(merge_candidates(primary, ocr_cands, iou_threshold))
}

#[cfg(feature = "ocr")]
mod qppocr_impl {
    use std::path::PathBuf;
    use std::sync::Arc;

    use axp_cu_core::convert_to_rgb8;

    use super::*;

    /// Model size tier for [`QppOcrEngine`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    pub enum QppOcrTier {
        /// Fastest tier (default — 32.7 ms / 100% UI recall).
        #[default]
        Tiny,
        /// Balanced accuracy/speed tier.
        Small,
        /// Highest accuracy tier.
        Medium,
    }

    impl From<QppOcrTier> for qppocr::Tier {
        fn from(tier: QppOcrTier) -> Self {
            match tier {
                QppOcrTier::Tiny => qppocr::Tier::Tiny,
                QppOcrTier::Small => qppocr::Tier::Small,
                QppOcrTier::Medium => qppocr::Tier::Medium,
            }
        }
    }

    /// Inference speed/accuracy preset for [`QppOcrEngine`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
    pub enum QppOcrPreset {
        /// Speed-optimized preset (default for desktop UI).
        #[default]
        Speed,
        /// Balanced speed and accuracy preset.
        Balanced,
        /// Accuracy-optimized preset.
        Accuracy,
    }

    impl From<QppOcrPreset> for qppocr::Preset {
        fn from(preset: QppOcrPreset) -> Self {
            match preset {
                QppOcrPreset::Speed => qppocr::Preset::Speed,
                QppOcrPreset::Balanced => qppocr::Preset::Balanced,
                QppOcrPreset::Accuracy => qppocr::Preset::Accuracy,
            }
        }
    }

    /// Configuration for [`QppOcrEngine`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct QppOcrConfig {
        /// Directory containing `{tier}/det.onnx`, `{tier}/rec.onnx`, and `{tier}/dict.txt` (or `dict.txt`).
        pub models_dir: PathBuf,
        /// Model tier (defaults to [`QppOcrTier::Tiny`]).
        pub tier: QppOcrTier,
        /// Inference preset (defaults to [`QppOcrPreset::Speed`]).
        pub preset: QppOcrPreset,
        /// Run 0/180 orientation classification (defaults to `false` for upright desktop screenshots).
        pub detect_orientation: bool,
        /// Verify model SHA-256 checksums against upstream releases (defaults to `true`).
        pub verify_sha256: bool,
        /// Optional thread cap (`None` uses automatic thread count).
        pub threads: Option<usize>,
    }

    impl Default for QppOcrConfig {
        fn default() -> Self {
            Self {
                models_dir: PathBuf::new(),
                tier: QppOcrTier::Tiny,
                preset: QppOcrPreset::Speed,
                detect_orientation: false,
                verify_sha256: true,
                threads: None,
            }
        }
    }

    /// Local [`OcrEngine`] backed by `qppocr`.
    #[derive(Clone)]
    pub struct QppOcrEngine {
        engine: Arc<qppocr::Engine>,
    }

    impl QppOcrEngine {
        /// Loads PP-OCRv6 models from `config.models_dir` and initializes the engine.
        pub fn new(config: QppOcrConfig) -> Result<Self, GroundingError> {
            let mut builder = qppocr::Engine::builder()
                .tier(config.tier.into())
                .preset(config.preset.into())
                .detect_orientation(config.detect_orientation)
                .verify_sha256(config.verify_sha256);

            if let Some(threads) = config.threads {
                builder = builder.threads(threads);
            }

            let engine = builder.build(&config.models_dir).map_err(|e| {
                GroundingError::InvalidInput(format!(
                    "failed to initialize qppocr engine from {}: {e}",
                    config.models_dir.display()
                ))
            })?;

            Ok(Self {
                engine: Arc::new(engine),
            })
        }
    }

    impl OcrEngine for QppOcrEngine {
        /// Runs `qppocr` detection and recognition on `frame`.
        fn extract_boxes<'a>(
            &'a self,
            frame: &'a RawFrame,
        ) -> BoxFuture<'a, Result<Vec<OcrBox>, GroundingError>> {
            Box::pin(async move {
                let width = frame.width;
                let height = frame.height;
                if width == 0 || height == 0 {
                    return Err(GroundingError::InvalidInput(
                        "frame dimensions must be non-zero".to_owned(),
                    ));
                }

                let engine = Arc::clone(&self.engine);
                let format = frame.format;
                let bytes = frame.bytes.clone();

                tokio::task::spawn_blocking(move || {
                    let rgb = convert_to_rgb8(&bytes, width, height, format)
                        .map_err(|e| GroundingError::InvalidInput(e.to_string()))?;

                    let img = qppocr::rgb_from_bytes(width, height, rgb)
                        .map_err(|e| GroundingError::Encode(format!("qppocr image: {e}")))?;

                    let result = engine
                        .run(&img)
                        .map_err(|e| GroundingError::Inference(format!("qppocr run: {e}")))?;

                    let mut out = Vec::with_capacity(result.lines.len());
                    for line in result.lines {
                        if line.pts.is_empty() {
                            continue;
                        }
                        let mut min_x = f32::INFINITY;
                        let mut min_y = f32::INFINITY;
                        let mut max_x = f32::NEG_INFINITY;
                        let mut max_y = f32::NEG_INFINITY;
                        for [px, py] in line.pts {
                            min_x = min_x.min(px);
                            min_y = min_y.min(py);
                            max_x = max_x.max(px);
                            max_y = max_y.max(py);
                        }
                        let w = max_x - min_x;
                        let h = max_y - min_y;
                        if !min_x.is_finite()
                            || !min_y.is_finite()
                            || !max_x.is_finite()
                            || !max_y.is_finite()
                            || !w.is_finite()
                            || !h.is_finite()
                            || w <= 0.0
                            || h <= 0.0
                        {
                            continue;
                        }
                        out.push(OcrBox {
                            text: line.text,
                            bbox: BoundingBox {
                                x: min_x,
                                y: min_y,
                                width: w,
                                height: h,
                            },
                            confidence: line.confidence,
                        });
                    }

                    Ok(out)
                })
                .await
                .map_err(|e| GroundingError::Inference(format!("OCR task join error: {e}")))?
            })
        }
    }
}

#[cfg(feature = "ocr")]
pub use qppocr_impl::{QppOcrConfig, QppOcrEngine, QppOcrPreset, QppOcrTier};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidates::PolicyState;
    use crate::policy::{ActionPolicy, LabelMatchPolicy};
    use axp_cu_core::{InputCoordSpace, PixelFormat};

    #[test]
    fn candidates_from_ocr_filters_and_offsets() {
        let boxes = vec![
            OcrBox {
                text: "   ".to_owned(),
                bbox: BoundingBox {
                    x: 10.0,
                    y: 20.0,
                    width: 50.0,
                    height: 20.0,
                },
                confidence: 0.9,
            },
            OcrBox {
                text: "Zero".to_owned(),
                bbox: BoundingBox {
                    x: 10.0,
                    y: 20.0,
                    width: 0.0,
                    height: 20.0,
                },
                confidence: 0.9,
            },
            OcrBox {
                text: "NaN".to_owned(),
                bbox: BoundingBox {
                    x: f32::NAN,
                    y: 20.0,
                    width: 50.0,
                    height: 20.0,
                },
                confidence: 0.9,
            },
            OcrBox {
                text: "  Submit  ".to_owned(),
                bbox: BoundingBox {
                    x: 100.0,
                    y: 200.0,
                    width: 80.0,
                    height: 30.0,
                },
                confidence: 1.5,
            },
        ];

        let display = DisplayGeometry {
            origin_x: 1920,
            origin_y: 10,
            width_pt: 1920,
            height_pt: 1080,
            scale_factor: 2.0,
            physical_origin_x: 3840,
            physical_origin_y: 20,
            physical_width: 3840,
            physical_height: 2160,
            input_space: InputCoordSpace::PhysicalPixels,
        };

        let cands = candidates_from_ocr(&boxes, Some(&display));
        assert_eq!(cands.len(), 1);
        let c = &cands[0];
        assert_eq!(c.id, "ocr:3");
        assert_eq!(c.source, CandidateSource::Visual);
        assert_eq!(c.role, None);
        assert_eq!(c.label.as_deref(), Some("Submit"));
        assert!((c.prior_confidence - 1.0).abs() < f32::EPSILON);
        assert_eq!(
            c.action,
            CandidateAction::Click {
                x: 3980.0,
                y: 235.0
            }
        );
        assert_eq!(
            c.bbox,
            Some(BoundingBox {
                x: 3940.0,
                y: 220.0,
                width: 80.0,
                height: 30.0,
            })
        );
    }

    #[test]
    fn merge_candidates_deduplicates_hidpi_multimonitor() {
        use axp_cu_core::{CompactA11yNode, CompactA11ySnapshot};

        let display = DisplayGeometry {
            origin_x: 1920,
            origin_y: 10,
            width_pt: 1920,
            height_pt: 1080,
            scale_factor: 2.0,
            physical_origin_x: 3840,
            physical_origin_y: 20,
            physical_width: 3840,
            physical_height: 2160,
            input_space: InputCoordSpace::PhysicalPixels,
        };

        let snapshot = CompactA11ySnapshot {
            nodes: vec![CompactA11yNode {
                id: "btn-1".to_owned(),
                role: "button".to_owned(),
                name: "Submit".to_owned(),
                text: String::new(),
                bounds: [1970, 110, 40, 15],
                editable: false,
                focused: false,
            }],
            truncated: false,
            total_nodes: 1,
            generation: 0,
        };

        let a11y_cands = crate::candidates_from_a11y(&snapshot, Some(&display));
        let ocr_cands = candidates_from_ocr(
            &[
                OcrBox {
                    text: "Submit".to_owned(),
                    bbox: BoundingBox {
                        x: 100.0,
                        y: 200.0,
                        width: 80.0,
                        height: 30.0,
                    },
                    confidence: 0.95,
                },
                OcrBox {
                    text: "Help".to_owned(),
                    bbox: BoundingBox {
                        x: 500.0,
                        y: 200.0,
                        width: 60.0,
                        height: 30.0,
                    },
                    confidence: 0.9,
                },
            ],
            Some(&display),
        );

        let merged = merge_candidates(a11y_cands, ocr_cands, 0.5);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "a11y:btn-1");
        assert_eq!(merged[1].id, "ocr:1");
    }

    #[test]
    fn bbox_iou_handles_nan_and_non_positive() {
        let valid = BoundingBox {
            x: 0.0,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        let nan_box = BoundingBox {
            x: f32::NAN,
            y: 0.0,
            width: 10.0,
            height: 10.0,
        };
        let zero_box = BoundingBox {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 10.0,
        };
        assert_eq!(bbox_iou(valid, nan_box), 0.0);
        assert_eq!(bbox_iou(nan_box, valid), 0.0);
        assert_eq!(bbox_iou(valid, zero_box), 0.0);
    }

    #[test]
    fn merge_candidates_deduplicates_by_iou() {
        let primary = vec![ActionCandidate {
            id: "a11y:1".to_owned(),
            action: CandidateAction::Click { x: 50.0, y: 50.0 },
            source: CandidateSource::A11y,
            role: Some("button".to_owned()),
            label: Some("Save".to_owned()),
            bbox: Some(BoundingBox {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            }),
            prior_confidence: 0.9,
        }];

        let fallback = vec![
            // High overlap with primary -> dropped
            ActionCandidate {
                id: "ocr:0".to_owned(),
                action: CandidateAction::Click { x: 55.0, y: 55.0 },
                source: CandidateSource::Visual,
                role: None,
                label: Some("Save".to_owned()),
                bbox: Some(BoundingBox {
                    x: 10.0,
                    y: 10.0,
                    width: 90.0,
                    height: 90.0,
                }),
                prior_confidence: 1.0,
            },
            // Disjoint -> kept
            ActionCandidate {
                id: "ocr:1".to_owned(),
                action: CandidateAction::Click { x: 350.0, y: 350.0 },
                source: CandidateSource::Visual,
                role: None,
                label: Some("Cancel".to_owned()),
                bbox: Some(BoundingBox {
                    x: 300.0,
                    y: 300.0,
                    width: 100.0,
                    height: 100.0,
                }),
                prior_confidence: 1.0,
            },
        ];

        let merged = merge_candidates(primary, fallback, 0.5);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].id, "a11y:1");
        assert_eq!(merged[1].id, "ocr:1");
    }

    #[test]
    fn label_match_policy_matches_ocr_candidates() {
        let boxes = vec![
            OcrBox {
                text: "Cancel".to_owned(),
                bbox: BoundingBox {
                    x: 10.0,
                    y: 10.0,
                    width: 60.0,
                    height: 20.0,
                },
                confidence: 0.8,
            },
            OcrBox {
                text: "Submit Order".to_owned(),
                bbox: BoundingBox {
                    x: 100.0,
                    y: 10.0,
                    width: 120.0,
                    height: 20.0,
                },
                confidence: 0.95,
            },
        ];
        let candidates = candidates_from_ocr(&boxes, None);
        let frame = RawFrame {
            width: 300,
            height: 100,
            format: PixelFormat::Rgb8,
            bytes: vec![0; 300 * 100 * 3],
            display: Some(DisplayGeometry::default()),
        };
        let state = PolicyState {
            goal: "Click Submit Order",
            frame: Some(&frame),
            a11y: None,
            active_window: None,
        };

        let policy = LabelMatchPolicy;
        // Poll the BoxFuture manually without requiring tokio runtime.
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        let mut fut = policy.decide(&state, &candidates);
        let decision = match fut.as_mut().poll(&mut cx) {
            std::task::Poll::Ready(res) => res.expect("policy decision"),
            std::task::Poll::Pending => panic!("LabelMatchPolicy should resolve immediately"),
        };

        assert!(!decision.ranked_actions.is_empty());
        assert_eq!(decision.ranked_actions[0].candidate_id, "ocr:1");
    }
}
