//! Smart Turn v3 semantic end-of-turn detection using `tract-onnx` and
//! `boostr`'s Whisper log-Mel frontend.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use axp_cu_core::{CuError, CuResult};
use boostr::model::audio::mel::{MelFrontend, MelOptions};
use serde::{Deserialize, Serialize};
use tract_onnx::prelude::*;
use tract_onnx::tract_hir::infer::Factoid;

use crate::plugin::SingleSlotCache;

/// Expected sample rate for Smart Turn v3 audio input (16 kHz mono).
pub const SMART_TURN_SAMPLE_RATE: usize = 16_000;

/// Expected mel bin count for Smart Turn v3 (Whisper 80-mel).
pub const SMART_TURN_MEL_BINS: usize = 80;

/// Expected mel frame count for an 8-second window at 160-sample hop.
pub const SMART_TURN_MEL_FRAMES: usize = 800;

/// Default maximum turn window in seconds (8.0 s = 128,000 samples @ 16 kHz).
pub const SMART_TURN_DEFAULT_MAX_SECONDS: f32 = 8.0;

/// Default probability threshold for turn completion.
pub const SMART_TURN_DEFAULT_THRESHOLD: f32 = 0.5;

type SmartTurnPlan = SimplePlan<TypedFact, Box<dyn TypedOp>, Graph<TypedFact, Box<dyn TypedOp>>>;

static SMART_TURN_CACHE: SingleSlotCache<SmartTurnPlan> = SingleSlotCache::new();

/// Clears the cached Smart Turn ONNX session from memory.
pub(crate) fn clear_smart_turn_cache() {
    SMART_TURN_CACHE.clear();
}

/// Configuration for [`SmartTurnDetector`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartTurnConfig {
    /// Probability threshold for turn completion (default: `0.5`).
    pub threshold: f32,
    /// Max turn window in seconds (Smart Turn v3 = `8.0` s → 128,000 samples @ 16 kHz).
    pub max_seconds: f32,
}

impl Default for SmartTurnConfig {
    fn default() -> Self {
        Self {
            threshold: SMART_TURN_DEFAULT_THRESHOLD,
            max_seconds: SMART_TURN_DEFAULT_MAX_SECONDS,
        }
    }
}

/// Output of a single Smart Turn v3 end-of-turn prediction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TurnEndPrediction {
    /// Whether the turn probability meets or exceeds `config.threshold`.
    pub complete: bool,
    /// Sigmoid turn-completion probability in `[0.0, 1.0]`.
    pub probability: f32,
    /// Wall-clock inference time (mel extraction + ONNX execution) in milliseconds.
    pub inference_ms: u64,
}

/// Semantic end-of-turn detector backed by `pipecat-ai/smart-turn-v3` ONNX.
///
/// Stateless per call: pass the full 16 kHz mono PCM buffer of the *current*
/// turn only. Previous turns must not be included.
pub struct SmartTurnDetector {
    config: SmartTurnConfig,
    max_samples: usize,
    plan: Arc<SmartTurnPlan>,
    mel: MelFrontend,
}

impl SmartTurnDetector {
    /// Loads (or reuses from cache) a Smart Turn v3 ONNX model from `model_path`.
    ///
    /// Prefer the FP32 checkpoint (`smart-turn-v3.2-gpu.onnx`, executed on CPU)
    /// over the INT8 QDQ checkpoint (`smart-turn-v3.2-cpu.onnx`), as `tract-onnx`
    /// 0.21 QDQ execution degrades turn accuracy and runs roughly 2x slower.
    pub fn load(model_path: impl AsRef<Path>, config: SmartTurnConfig) -> CuResult<Self> {
        if !config.threshold.is_finite() || !(0.0..=1.0).contains(&config.threshold) {
            return Err(CuError::InvalidInput(format!(
                "smart-turn threshold must be finite in [0.0, 1.0], got {}",
                config.threshold
            )));
        }
        if !config.max_seconds.is_finite() || config.max_seconds <= 0.0 {
            return Err(CuError::InvalidInput(format!(
                "smart-turn max_seconds must be finite and > 0.0, got {}",
                config.max_seconds
            )));
        }

        let max_samples = (config.max_seconds * SMART_TURN_SAMPLE_RATE as f32).round() as usize;
        let expected_samples = SMART_TURN_MEL_FRAMES * 160;
        if max_samples != expected_samples {
            return Err(CuError::InvalidInput(format!(
                "smart-turn v3 requires an 8.0s window ({expected_samples} samples -> {SMART_TURN_MEL_FRAMES} mel frames), got {}s ({max_samples} samples)",
                config.max_seconds
            )));
        }

        let path_ref = model_path.as_ref();
        let plan = SMART_TURN_CACHE.get_or_load(path_ref, load_onnx_plan)?;
        let mel = build_whisper_mel_frontend()?;

        Ok(Self {
            config,
            max_samples,
            plan,
            mel,
        })
    }

    /// Returns the active [`SmartTurnConfig`].
    #[must_use]
    pub fn config(&self) -> &SmartTurnConfig {
        &self.config
    }

    /// Predicts whether the user's current turn is semantically complete.
    ///
    /// `pcm_16k_mono`: full audio of the CURRENT turn only (16 kHz mono `f32`, `[-1.0, 1.0]`).
    pub fn predict_turn_end(&self, pcm_16k_mono: &[f32]) -> CuResult<TurnEndPrediction> {
        let active_window = &pcm_16k_mono[pcm_16k_mono.len().saturating_sub(self.max_samples)..];
        if active_window.iter().any(|s| !s.is_finite()) {
            return Err(CuError::InvalidInput(
                "smart-turn audio contains non-finite samples".to_string(),
            ));
        }

        let start = Instant::now();
        let mel_array = extract_whisper_mel(&self.mel, pcm_16k_mono, self.max_samples)?;
        let input_tensor = mel_array.into_tensor();

        let outputs = self
            .plan
            .run(tvec!(input_tensor.into()))
            .map_err(|e| CuError::Backend(format!("smart-turn inference failed: {e}")))?;
        let first = outputs
            .first()
            .ok_or_else(|| CuError::Backend("smart-turn model returned no outputs".to_string()))?;
        let slice = first
            .as_slice::<f32>()
            .map_err(|e| CuError::Backend(format!("smart-turn output not f32: {e}")))?;
        let raw_prob = *slice
            .first()
            .ok_or_else(|| CuError::Backend("smart-turn output tensor is empty".to_string()))?;
        if !raw_prob.is_finite() {
            return Err(CuError::Backend(format!(
                "smart-turn returned non-finite probability: {raw_prob}"
            )));
        }
        let probability = raw_prob.clamp(0.0, 1.0);
        let inference_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(TurnEndPrediction {
            complete: probability >= self.config.threshold,
            probability,
            inference_ms,
        })
    }
}

fn load_onnx_plan(path: &Path) -> CuResult<SmartTurnPlan> {
    let model = tract_onnx::onnx()
        .model_for_path(path)
        .map_err(|e| CuError::Backend(format!("smart-turn onnx load failed: {e}")))?;

    // Bind any symbolic batch dimension on input 0 to 1 so intermediate ONNX
    // value_info shapes unify cleanly during type inference and optimization.
    let mut syms = SymbolValues::default();
    if let Ok(fact) = model.input_fact(0) {
        for dim in fact.shape.dims() {
            if let Some(tdim) = dim.concretize() {
                for sym in tdim.symbols() {
                    syms = syms.with(&sym, 1);
                }
            }
        }
    }

    model
        .into_typed()
        .map_err(|e| CuError::Backend(format!("smart-turn onnx type inference failed: {e}")))?
        .concretize_dims(&syms)
        .map_err(|e| CuError::Backend(format!("smart-turn onnx concretize_dims failed: {e}")))?
        .into_optimized()
        .map_err(|e| CuError::Backend(format!("smart-turn onnx optimize failed: {e}")))?
        .into_runnable()
        .map_err(|e| CuError::Backend(format!("smart-turn onnx runnable failed: {e}")))
}

/// Builds a Whisper-exact 80-mel frontend without 30 s right-padding so we can
/// supply our own left-padded 8 s (128,000-sample) turn buffer.
pub(crate) fn build_whisper_mel_frontend() -> CuResult<MelFrontend> {
    let mut opts = MelOptions::whisper(SMART_TURN_MEL_BINS, SMART_TURN_SAMPLE_RATE);
    opts.pad_to_samples = None;
    MelFrontend::new(SMART_TURN_SAMPLE_RATE, opts)
        .map_err(|e| CuError::Backend(format!("smart-turn mel frontend init failed: {e}")))
}

/// Prepares the exact fixed-length Smart Turn buffer:
/// - If `pcm_16k_mono.len() > max_samples`: keeps the trailing `max_samples`.
/// - If `pcm_16k_mono.len() < max_samples`: left-pads with `0.0` so speech sits at the end.
#[must_use]
pub(crate) fn prepare_turn_buffer(pcm_16k_mono: &[f32], max_samples: usize) -> Vec<f32> {
    let mut out = vec![0.0f32; max_samples];
    if pcm_16k_mono.len() >= max_samples {
        let start = pcm_16k_mono.len() - max_samples;
        out.copy_from_slice(&pcm_16k_mono[start..]);
    } else if !pcm_16k_mono.is_empty() {
        let offset = max_samples - pcm_16k_mono.len();
        out[offset..].copy_from_slice(pcm_16k_mono);
    }
    out
}

/// Applies zero-mean, unit-variance normalization (`WhisperFeatureExtractor(..., do_normalize=True)`).
pub(crate) fn zero_mean_unit_var_norm(buf: &mut [f32]) {
    if buf.is_empty() {
        return;
    }
    let n = buf.len() as f64;
    let mean = buf.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
    let var = buf
        .iter()
        .map(|&x| {
            let d = f64::from(x) - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let inv_std = 1.0 / (var + 1e-7).sqrt();
    for x in buf.iter_mut() {
        *x = ((f64::from(*x) - mean) * inv_std) as f32;
    }
}

/// Extracts the `[1, 80, 800]` Whisper log-Mel tensor for `pcm_16k_mono`.
pub(crate) fn extract_whisper_mel(
    mel: &MelFrontend,
    pcm_16k_mono: &[f32],
    max_samples: usize,
) -> CuResult<tract_ndarray::Array3<f32>> {
    let mut buf = prepare_turn_buffer(pcm_16k_mono, max_samples);
    zero_mean_unit_var_norm(&mut buf);
    let flat = mel
        .compute(&buf)
        .map_err(|e| CuError::Backend(format!("smart-turn mel compute failed: {e}")))?;

    let expected_len = SMART_TURN_MEL_BINS * SMART_TURN_MEL_FRAMES;
    if flat.len() != expected_len {
        return Err(CuError::Backend(format!(
            "smart-turn mel shape mismatch: expected {expected_len} elements ([1, {SMART_TURN_MEL_BINS}, {SMART_TURN_MEL_FRAMES}]), got {}",
            flat.len()
        )));
    }

    tract_ndarray::Array3::from_shape_vec((1, SMART_TURN_MEL_BINS, SMART_TURN_MEL_FRAMES), flat)
        .map_err(|e| CuError::Backend(format!("smart-turn mel reshape failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_rejects_non_exact_8s_window() {
        let cfg = SmartTurnConfig {
            max_seconds: 8.005,
            ..SmartTurnConfig::default()
        };
        let err = SmartTurnDetector::load(Path::new("/nonexistent/smart-turn.onnx"), cfg)
            .err()
            .expect("8.005s window should be rejected");
        assert!(matches!(err, CuError::InvalidInput(_)));
    }

    #[test]
    fn left_padding_places_zeros_before_audio() {
        let max_samples = 128_000;
        let audio: Vec<f32> = (1..=1_000).map(|i| i as f32 / 1_000.0).collect();
        let buf = prepare_turn_buffer(&audio, max_samples);

        assert_eq!(buf.len(), max_samples);
        assert!(buf[..max_samples - audio.len()].iter().all(|&s| s == 0.0));
        assert_eq!(&buf[max_samples - audio.len()..], audio.as_slice());
    }

    #[test]
    fn truncation_keeps_trailing_128k_samples() {
        let max_samples = 128_000;
        let total = 160_000;
        let audio: Vec<f32> = (0..total).map(|i| i as f32).collect();
        let buf = prepare_turn_buffer(&audio, max_samples);

        assert_eq!(buf.len(), max_samples);
        assert_eq!(buf[0], (total - max_samples) as f32);
        assert_eq!(buf[max_samples - 1], (total - 1) as f32);
    }

    #[test]
    fn mel_tensor_shape_and_finiteness_on_silence_and_sine() {
        let mel = build_whisper_mel_frontend().expect("mel frontend");
        let max_samples = 128_000;

        let silence = vec![0.0f32; 16_000];
        let mel_silence = extract_whisper_mel(&mel, &silence, max_samples).expect("mel on silence");
        assert_eq!(mel_silence.shape(), &[1, 80, 800]);
        assert!(mel_silence.iter().all(|v| v.is_finite()));

        let sine: Vec<f32> = (0..32_000)
            .map(|i| {
                (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / SMART_TURN_SAMPLE_RATE as f32)
                    .sin()
                    * 0.5
            })
            .collect();
        let mel_sine = extract_whisper_mel(&mel, &sine, max_samples).expect("mel on sine");
        assert_eq!(mel_sine.shape(), &[1, 80, 800]);
        assert!(mel_sine.iter().all(|v| v.is_finite()));
        // Sine wave should produce noticeably higher energy than pure silence.
        let sum_silence: f32 = mel_silence.iter().sum();
        let sum_sine: f32 = mel_sine.iter().sum();
        assert!(sum_sine > sum_silence);
    }

    #[test]
    fn config_validation_rejects_bad_threshold_and_window() {
        let bad_thresh = SmartTurnConfig {
            threshold: 1.5,
            ..Default::default()
        };
        assert!(SmartTurnDetector::load("nonexistent.onnx", bad_thresh).is_err());

        let bad_window = SmartTurnConfig {
            max_seconds: 4.0,
            ..Default::default()
        };
        assert!(SmartTurnDetector::load("nonexistent.onnx", bad_window).is_err());
    }

    #[test]
    fn zero_mean_unit_var_norm_normalizes_sine_and_preserves_silence() {
        let mut silence = vec![0.0f32; 16_000];
        zero_mean_unit_var_norm(&mut silence);
        assert!(silence.iter().all(|&s| s == 0.0));

        let mut sine: Vec<f32> = (0..16_000)
            .map(|i| {
                0.25 + 0.1
                    * (2.0 * std::f32::consts::PI * 440.0 * (i as f32)
                        / SMART_TURN_SAMPLE_RATE as f32)
                        .sin()
            })
            .collect();
        zero_mean_unit_var_norm(&mut sine);

        let n = sine.len() as f64;
        let mean = sine.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
        let var = sine
            .iter()
            .map(|&x| {
                let d = f64::from(x) - mean;
                d * d
            })
            .sum::<f64>()
            / n;
        assert!(mean.abs() < 1e-5, "expected ~0 mean, got {mean}");
        assert!((var - 1.0).abs() < 1e-3, "expected ~1 variance, got {var}");
    }
}
