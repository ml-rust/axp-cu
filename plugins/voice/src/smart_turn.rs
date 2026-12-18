//! Smart Turn v3 semantic end-of-turn detection using `voxr::turn::SmartTurnBundle`.

use std::path::Path;
use std::sync::Arc;

use axp_cu_core::{CuError, CuResult};
use numr::dtype::DType;
#[cfg(feature = "wgpu")]
use numr::runtime::wgpu::{WgpuClient, WgpuRuntime};
use numr::runtime::{
    Runtime,
    cpu::{CpuClient, CpuDevice, CpuRuntime},
};
use serde::{Deserialize, Serialize};
use voxr::turn::SmartTurnBundle;

use crate::cache::SingleSlotCache;

/// Expected sample rate for Smart Turn v3 audio input (16 kHz mono).
pub const SMART_TURN_SAMPLE_RATE: usize = 16_000;

/// Default maximum turn window in seconds (8.0 s = 128,000 samples @ 16 kHz).
pub const SMART_TURN_DEFAULT_MAX_SECONDS: f32 = 8.0;

/// Default probability threshold for turn completion.
pub const SMART_TURN_DEFAULT_THRESHOLD: f32 = 0.5;

const SMART_TURN_WINDOW_SAMPLES: usize = SMART_TURN_SAMPLE_RATE * 8;

enum CachedSmartTurnRuntime {
    Cpu {
        client: CpuClient,
        bundle: SmartTurnBundle<CpuRuntime>,
    },
    #[cfg(feature = "wgpu")]
    Wgpu {
        client: WgpuClient,
        bundle: SmartTurnBundle<WgpuRuntime>,
    },
}

static SMART_TURN_CACHE: SingleSlotCache<CachedSmartTurnRuntime> = SingleSlotCache::new();

/// Clears the cached Smart Turn runtime from memory.
pub(crate) fn clear_smart_turn_cache() {
    SMART_TURN_CACHE.clear();
}

/// Configuration for [`SmartTurnDetector`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartTurnConfig {
    /// Probability threshold above which a turn is considered complete.
    pub threshold: f32,
    /// Maximum audio window in seconds (Smart Turn v3 expects 8.0 s = 128,000 samples).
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

impl SmartTurnConfig {
    fn validate(&self) -> CuResult<()> {
        if !self.threshold.is_finite() || !(0.0..=1.0).contains(&self.threshold) {
            return Err(CuError::InvalidInput(format!(
                "smart_turn threshold must be finite in [0.0, 1.0], got {}",
                self.threshold
            )));
        }
        if !self.max_seconds.is_finite() || self.max_seconds <= 0.0 {
            return Err(CuError::InvalidInput(format!(
                "smart_turn max_seconds must be positive and finite, got {}",
                self.max_seconds
            )));
        }
        let samples = (self.max_seconds * SMART_TURN_SAMPLE_RATE as f32).round() as usize;
        if samples != SMART_TURN_WINDOW_SAMPLES {
            return Err(CuError::InvalidInput(format!(
                "smart_turn v3 requires an 8.0 s ({SMART_TURN_WINDOW_SAMPLES}-sample) window, got {} s ({samples} samples)",
                self.max_seconds
            )));
        }
        Ok(())
    }
}

/// Output of a single Smart Turn v3 end-of-turn prediction.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TurnEndPrediction {
    /// Probability in `[0.0, 1.0]` that the speaker has finished their turn.
    pub probability: f32,
    /// Whether `probability >= config.threshold`.
    pub complete: bool,
}

/// Semantic end-of-turn detector backed by `voxr::turn::SmartTurnBundle`.
///
/// Stateless per call: pass the full 16 kHz mono PCM buffer of the *current*
/// turn only. Previous turns must not be included.
pub struct SmartTurnDetector {
    runtime: Arc<CachedSmartTurnRuntime>,
    config: SmartTurnConfig,
}

impl SmartTurnDetector {
    /// Loads a Smart Turn v3 model from a `.safetensors` file or directory,
    /// using the process-wide single-slot cache.
    pub fn load(model_path: &Path, config: SmartTurnConfig) -> CuResult<Self> {
        config.validate()?;
        if !model_path.exists() {
            return Err(CuError::InvalidInput(format!(
                "smart-turn model not found: {}",
                model_path.display()
            )));
        }
        let runtime = SMART_TURN_CACHE.get_or_load(model_path, load_smart_turn_runtime)?;
        Ok(Self { runtime, config })
    }

    /// Async wrapper around [`Self::load`] executed on a blocking worker thread.
    pub async fn load_async(
        model_path: std::path::PathBuf,
        config: SmartTurnConfig,
    ) -> CuResult<Self> {
        tokio::task::spawn_blocking(move || Self::load(&model_path, config))
            .await
            .map_err(|e| CuError::Backend(format!("smart-turn load task failed: {e}")))?
    }

    /// Returns the detector configuration.
    #[must_use]
    pub fn config(&self) -> &SmartTurnConfig {
        &self.config
    }

    /// Predicts whether the current turn is complete from 16 kHz mono `f32` PCM.
    ///
    /// Audio longer than 8 seconds is truncated from the start (keeping the
    /// trailing 8 seconds); shorter audio is left-padded with zeros.
    pub fn predict_turn_end(&self, pcm_16k_mono: &[f32]) -> CuResult<TurnEndPrediction> {
        let active_window = if pcm_16k_mono.len() > SMART_TURN_WINDOW_SAMPLES {
            &pcm_16k_mono[pcm_16k_mono.len() - SMART_TURN_WINDOW_SAMPLES..]
        } else {
            pcm_16k_mono
        };
        if active_window.iter().any(|s| !s.is_finite()) {
            return Err(CuError::InvalidInput(
                "smart-turn audio contains non-finite samples".to_string(),
            ));
        }

        let probability = match self.runtime.as_ref() {
            CachedSmartTurnRuntime::Cpu { client, bundle } => {
                bundle
                    .predict(client, active_window)
                    .map_err(|e| CuError::Backend(format!("smart-turn inference failed: {e}")))?
                    .probability
            }
            #[cfg(feature = "wgpu")]
            CachedSmartTurnRuntime::Wgpu { client, bundle } => {
                bundle
                    .predict(client, active_window)
                    .map_err(|e| CuError::Backend(format!("smart-turn inference failed: {e}")))?
                    .probability
            }
        };

        if !probability.is_finite() {
            return Err(CuError::Backend(
                "smart-turn model returned non-finite probability".to_string(),
            ));
        }

        let probability = probability.clamp(0.0, 1.0);
        Ok(TurnEndPrediction {
            probability,
            complete: probability >= self.config.threshold,
        })
    }

    /// Async wrapper around [`Self::predict_turn_end`] executed on a blocking worker thread.
    pub async fn predict_turn_end_async(&self, samples: Vec<f32>) -> CuResult<TurnEndPrediction> {
        let detector = Self {
            runtime: Arc::clone(&self.runtime),
            config: self.config.clone(),
        };
        tokio::task::spawn_blocking(move || detector.predict_turn_end(&samples))
            .await
            .map_err(|e| CuError::Backend(format!("smart-turn predict task failed: {e}")))?
    }
}

fn load_cpu_runtime(path: &Path) -> CuResult<CachedSmartTurnRuntime> {
    let device = CpuDevice::new();
    let client = CpuRuntime::default_client(&device);
    let bundle = if path.is_file() {
        SmartTurnBundle::<CpuRuntime>::from_safetensors_with_dtype(
            path,
            &device,
            &client,
            DType::F32,
        )
    } else {
        SmartTurnBundle::<CpuRuntime>::from_dir_with_dtype(path, &device, &client, DType::F32)
    }
    .map_err(|e| {
        CuError::Backend(format!(
            "failed to load smart-turn model from {}: {e}",
            path.display()
        ))
    })?;
    Ok(CachedSmartTurnRuntime::Cpu { client, bundle })
}

fn load_smart_turn_runtime(path: &Path) -> CuResult<CachedSmartTurnRuntime> {
    #[cfg(feature = "wgpu")]
    if let Some((_device, client)) = crate::runtime::try_wgpu_device()? {
        use numr::runtime::RuntimeClient as _;

        let device = client.device().clone();
        let bundle = if path.is_file() {
            SmartTurnBundle::<WgpuRuntime>::from_safetensors_with_dtype(
                path,
                &device,
                &client,
                DType::F32,
            )
        } else {
            SmartTurnBundle::<WgpuRuntime>::from_dir_with_dtype(path, &device, &client, DType::F32)
        }
        .map_err(|e| {
            CuError::Backend(format!(
                "failed to load smart-turn model from {}: {e}",
                path.display()
            ))
        })?;
        return Ok(CachedSmartTurnRuntime::Wgpu { client, bundle });
    }
    load_cpu_runtime(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voxr::turn::SmartTurnFeatureExtractor;

    const SMART_TURN_MEL_BINS: usize = 80;
    const SMART_TURN_MEL_FRAMES: usize = 800;

    #[test]
    fn config_rejects_invalid_values() {
        assert!(
            SmartTurnConfig {
                threshold: -0.1,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SmartTurnConfig {
                threshold: 1.1,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SmartTurnConfig {
                threshold: f32::NAN,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            SmartTurnConfig {
                max_seconds: 4.0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(SmartTurnConfig::default().validate().is_ok());
    }

    #[test]
    fn feature_extractor_produces_finite_80x800_for_silence_and_sine() {
        let extractor = SmartTurnFeatureExtractor::new().expect("feature extractor");

        let expected_len = SMART_TURN_MEL_BINS * SMART_TURN_MEL_FRAMES;

        let silence = vec![0.0f32; SMART_TURN_SAMPLE_RATE];
        let silence_mel = extractor.extract(&silence).expect("extract silence mel");
        assert_eq!(silence_mel.len(), expected_len);
        assert!(silence_mel.iter().all(|v| v.is_finite()));

        let sine: Vec<f32> = (0..SMART_TURN_SAMPLE_RATE)
            .map(|i| {
                let t = i as f32 / SMART_TURN_SAMPLE_RATE as f32;
                0.25 * (2.0 * std::f32::consts::PI * 440.0 * t).sin()
            })
            .collect();
        let sine_mel = extractor.extract(&sine).expect("extract sine mel");
        assert_eq!(sine_mel.len(), expected_len);
        assert!(sine_mel.iter().all(|v| v.is_finite()));

        // Longer than 8s should truncate from the start and still yield [80, 800].
        let long_sine = vec![0.1f32; SMART_TURN_WINDOW_SAMPLES + 16_000];
        let long_mel = extractor.extract(&long_sine).expect("extract long mel");
        assert_eq!(long_mel.len(), expected_len);
        assert!(long_mel.iter().all(|v| v.is_finite()));
    }
}
