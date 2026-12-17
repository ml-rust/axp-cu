//! Turn audio preprocessing modes for VAD, Smart Turn, and Whisper ASR paths.

use std::fmt;
use std::str::FromStr;

use axp_cu_core::{CuError, CuResult};
use serde::{Deserialize, Serialize};
use voxr::enhance::{EnhanceOptions, EnhanceReport, LimiterOptions, integrated_lufs, limit};

const HPF_CORNER_HZ: f64 = 80.0;
const TARGET_LUFS: f64 = -18.0;
const GATE_FLOOR_DB: f64 = -50.0;
const MAX_UPWARD_GAIN_DB: f64 = 18.0;
const MIN_LUFS_DURATION_MS: u64 = 400;

/// Preprocessing strategy applied to turn audio prior to VAD, Smart Turn, and ASR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreprocessMode {
    /// Pass-through 16 kHz mono samples across all three paths.
    Raw,
    /// DC-offset removal + 2nd-order Butterworth 80 Hz high-pass filter across all three paths.
    Hpf,
    /// HPF + loudness-gated normalization (max +18 dB upward gain) + -1 dBFS limiter across all three paths.
    HpfGatedNorm,
    /// Full `voxr::enhance` pipeline (HPF, spectral denoise, tone shelves, LUFS leveling, limiter) across all three paths.
    VoxrEnhance,
    /// `VoxrEnhance` for `vad_pcm` and `Hpf` for `turn_pcm` / `asr_pcm`.
    DualPath,
}

impl PreprocessMode {
    /// All preprocessing modes in evaluation order.
    pub const ALL: [Self; 5] = [
        Self::Raw,
        Self::Hpf,
        Self::HpfGatedNorm,
        Self::VoxrEnhance,
        Self::DualPath,
    ];
}

impl fmt::Display for PreprocessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Raw => "raw",
            Self::Hpf => "hpf",
            Self::HpfGatedNorm => "hpf_gated_norm",
            Self::VoxrEnhance => "voxr_enhance",
            Self::DualPath => "dual_path",
        };
        f.write_str(name)
    }
}

impl FromStr for PreprocessMode {
    type Err = CuError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let normalized = s.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "raw" => Ok(Self::Raw),
            "hpf" => Ok(Self::Hpf),
            "hpf_gated_norm" | "hpfgatednorm" => Ok(Self::HpfGatedNorm),
            "voxr_enhance" | "voxrenhance" => Ok(Self::VoxrEnhance),
            "dual_path" | "dualpath" => Ok(Self::DualPath),
            _ => Err(CuError::InvalidInput(format!(
                "unknown preprocess mode '{s}' (expected raw, hpf, hpf_gated_norm, voxr_enhance, dual_path)"
            ))),
        }
    }
}

/// Preprocessed audio buffers routed to VAD, Smart Turn, and Whisper ASR.
#[derive(Debug, Clone)]
pub struct PreprocessedAudio {
    pub vad_pcm: Vec<f32>,
    pub turn_pcm: Vec<f32>,
    pub asr_pcm: Vec<f32>,
    pub enhance_report: Option<EnhanceReport>,
}

/// Preprocesses mono PCM samples according to `mode`.
///
/// Empty slices return empty buffers cleanly; non-finite samples return [`CuError::InvalidInput`].
pub fn preprocess_turn_audio(
    pcm_16k_mono: &[f32],
    sample_rate: u32,
    mode: PreprocessMode,
) -> CuResult<PreprocessedAudio> {
    if pcm_16k_mono.iter().any(|s| !s.is_finite()) {
        return Err(CuError::InvalidInput(
            "audio contains non-finite samples".to_string(),
        ));
    }

    if pcm_16k_mono.is_empty() {
        return Ok(PreprocessedAudio {
            vad_pcm: Vec::new(),
            turn_pcm: Vec::new(),
            asr_pcm: Vec::new(),
            enhance_report: None,
        });
    }

    match mode {
        PreprocessMode::Raw => Ok(PreprocessedAudio {
            vad_pcm: pcm_16k_mono.to_vec(),
            turn_pcm: pcm_16k_mono.to_vec(),
            asr_pcm: pcm_16k_mono.to_vec(),
            enhance_report: None,
        }),
        PreprocessMode::Hpf => {
            let hpf = apply_dc_and_hpf_80hz(pcm_16k_mono, sample_rate)?;
            Ok(PreprocessedAudio {
                vad_pcm: hpf.clone(),
                turn_pcm: hpf.clone(),
                asr_pcm: hpf,
                enhance_report: None,
            })
        }
        PreprocessMode::HpfGatedNorm => {
            let norm = apply_hpf_gated_norm(pcm_16k_mono, sample_rate)?;
            Ok(PreprocessedAudio {
                vad_pcm: norm.clone(),
                turn_pcm: norm.clone(),
                asr_pcm: norm,
                enhance_report: None,
            })
        }
        PreprocessMode::VoxrEnhance => {
            let (enhanced, report) = apply_voxr_enhance_or_hpf(pcm_16k_mono, sample_rate)?;
            Ok(PreprocessedAudio {
                vad_pcm: enhanced.clone(),
                turn_pcm: enhanced.clone(),
                asr_pcm: enhanced,
                enhance_report: report,
            })
        }
        PreprocessMode::DualPath => {
            let hpf = apply_dc_and_hpf_80hz(pcm_16k_mono, sample_rate)?;
            let (enhanced, report) = apply_voxr_enhance_or_hpf(pcm_16k_mono, sample_rate)?;
            Ok(PreprocessedAudio {
                vad_pcm: enhanced,
                turn_pcm: hpf.clone(),
                asr_pcm: hpf,
                enhance_report: report,
            })
        }
    }
}

/// Removes DC offset and applies a 2nd-order Butterworth 80 Hz high-pass filter
/// (Direct Form II transposed in `f64`).
fn apply_dc_and_hpf_80hz(pcm: &[f32], sample_rate: u32) -> CuResult<Vec<f32>> {
    let nyquist = f64::from(sample_rate) * 0.5;
    if sample_rate == 0 || HPF_CORNER_HZ >= nyquist {
        return Err(CuError::InvalidInput(format!(
            "sample_rate {sample_rate} Hz is too low for {HPF_CORNER_HZ} Hz high-pass filter"
        )));
    }

    let mean = pcm.iter().map(|&s| f64::from(s)).sum::<f64>() / pcm.len() as f64;
    let omega0 = 2.0 * std::f64::consts::PI * HPF_CORNER_HZ / f64::from(sample_rate);
    let cos_w = omega0.cos();
    let alpha = omega0.sin() / (2.0 * std::f64::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + alpha;
    let b0 = (1.0 + cos_w) * 0.5 / a0;
    let b1 = -(1.0 + cos_w) / a0;
    let b2 = b0;
    let a1 = -2.0 * cos_w / a0;
    let a2 = (1.0 - alpha) / a0;

    let mut z1 = 0.0f64;
    let mut z2 = 0.0f64;
    let mut out = Vec::with_capacity(pcm.len());
    for &sample in pcm {
        let x = f64::from(sample) - mean;
        let y = b0 * x + z1;
        z1 = b1 * x - a1 * y + z2;
        z2 = b2 * x - a2 * y;
        out.push(y as f32);
    }
    Ok(out)
}

fn rms_dbfs(pcm: &[f32]) -> f64 {
    if pcm.is_empty() {
        return f64::NEG_INFINITY;
    }
    let mean_sq = pcm
        .iter()
        .map(|&s| f64::from(s) * f64::from(s))
        .sum::<f64>()
        / pcm.len() as f64;
    if mean_sq > 0.0 {
        10.0 * mean_sq.log10()
    } else {
        f64::NEG_INFINITY
    }
}

fn apply_hpf_gated_norm(pcm: &[f32], sample_rate: u32) -> CuResult<Vec<f32>> {
    let mut filtered = apply_dc_and_hpf_80hz(pcm, sample_rate)?;
    let min_samples = (u64::from(sample_rate) * MIN_LUFS_DURATION_MS / 1000) as usize;

    if filtered.len() >= min_samples {
        let rms_db = rms_dbfs(&filtered);
        let lufs = integrated_lufs(&filtered, sample_rate).unwrap_or(f64::NEG_INFINITY);
        if lufs.is_finite()
            && lufs >= GATE_FLOOR_DB
            && rms_db.is_finite()
            && rms_db >= GATE_FLOOR_DB
        {
            let gain_db = (TARGET_LUFS - lufs).min(MAX_UPWARD_GAIN_DB);
            let gain = 10f64.powf(gain_db / 20.0);
            for sample in &mut filtered {
                *sample = (f64::from(*sample) * gain) as f32;
            }
        }
    }

    let (limited, _) = limit(&filtered, sample_rate, LimiterOptions::default());
    Ok(limited)
}

fn apply_voxr_enhance_or_hpf(
    pcm: &[f32],
    sample_rate: u32,
) -> CuResult<(Vec<f32>, Option<EnhanceReport>)> {
    match voxr::enhance::enhance(pcm, sample_rate, EnhanceOptions::default()) {
        Ok((enhanced, report)) if enhanced.iter().all(|s| s.is_finite()) => {
            Ok((enhanced, Some(report)))
        }
        _ => {
            let fallback = apply_dc_and_hpf_80hz(pcm, sample_rate)?;
            Ok((fallback, None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_wave(freq_hz: f64, amplitude: f64, sample_rate: u32, duration_ms: usize) -> Vec<f32> {
        let len = (sample_rate as usize * duration_ms) / 1000;
        (0..len)
            .map(|i| {
                let t = i as f64 / f64::from(sample_rate);
                (amplitude * (2.0 * std::f64::consts::PI * freq_hz * t).sin()) as f32
            })
            .collect()
    }

    fn rms(samples: &[f32]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / samples.len() as f64).sqrt()
    }

    #[test]
    fn hpf_attenuates_dc_and_20hz_rumble_while_preserving_440hz() {
        let sr = 16_000;
        let rumble: Vec<f32> = sine_wave(20.0, 0.35, sr, 1000)
            .into_iter()
            .map(|s| s + 0.4)
            .collect();
        let rumble_out = preprocess_turn_audio(&rumble, sr, PreprocessMode::Hpf)
            .expect("hpf rumble")
            .turn_pcm;
        // Skip first 100 ms transient to measure steady-state filter attenuation.
        let rumble_rms = rms(&rumble_out[1600..]);
        assert!(
            rumble_rms < 0.03,
            "expected DC + 20 Hz rumble to be strongly attenuated, got rms={rumble_rms}"
        );

        let tone = sine_wave(440.0, 0.25, sr, 1000);
        let tone_out = preprocess_turn_audio(&tone, sr, PreprocessMode::Hpf)
            .expect("hpf 440Hz")
            .turn_pcm;
        let ratio = rms(&tone_out[1600..]) / rms(&tone[1600..]);
        assert!(
            (0.95..=1.05).contains(&ratio),
            "expected 440 Hz tone to be preserved, got rms ratio={ratio}"
        );
    }

    #[test]
    fn hpf_gated_norm_boosts_quiet_speech_without_amplifying_silence() {
        let sr = 16_000;
        // -30 dBFS RMS => peak amplitude sqrt(2) * 10^(-30/20) ~= 0.0447
        let quiet_amp = 2.0f64.sqrt() * 10f64.powf(-30.0 / 20.0);
        let quiet_tone = sine_wave(440.0, quiet_amp, sr, 1000);
        let quiet_out = preprocess_turn_audio(&quiet_tone, sr, PreprocessMode::HpfGatedNorm)
            .expect("gated norm quiet")
            .asr_pcm;
        assert!(
            rms(&quiet_out) > rms(&quiet_tone) * 2.5,
            "expected quiet -30 dBFS signal to be boosted: in={} out={}",
            rms(&quiet_tone),
            rms(&quiet_out)
        );
        let max_abs = quiet_out.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(
            max_abs <= 1.0,
            "limiter must keep peak <= 1.0, got {max_abs}"
        );

        let zero_silence = vec![0.0f32; sr as usize];
        let zero_out = preprocess_turn_audio(&zero_silence, sr, PreprocessMode::HpfGatedNorm)
            .expect("gated norm zero silence")
            .asr_pcm;
        assert_eq!(rms(&zero_out), 0.0);

        // -65 dBFS noise floor should not be boosted.
        let floor_amp = 2.0f64.sqrt() * 10f64.powf(-65.0 / 20.0);
        let noise_floor = sine_wave(300.0, floor_amp, sr, 1000);
        let floor_out = preprocess_turn_audio(&noise_floor, sr, PreprocessMode::HpfGatedNorm)
            .expect("gated norm -65dBFS")
            .asr_pcm;
        assert!(
            rms(&floor_out) <= rms(&noise_floor) * 1.05,
            "expected -65 dBFS floor not to be amplified: in={} out={}",
            rms(&noise_floor),
            rms(&floor_out)
        );
    }

    #[test]
    fn short_and_silent_inputs_succeed_for_all_modes_with_finite_outputs() {
        let sr = 16_000;
        let short_tone = sine_wave(440.0, 0.2, sr, 150);
        let short_silence = vec![0.0f32; 800];
        let empty: Vec<f32> = Vec::new();

        for mode in PreprocessMode::ALL {
            for input in [&short_tone, &short_silence, &empty] {
                let out = preprocess_turn_audio(input, sr, mode)
                    .unwrap_or_else(|e| panic!("mode {mode} failed: {e}"));
                assert_eq!(out.vad_pcm.len(), input.len());
                assert_eq!(out.turn_pcm.len(), input.len());
                assert_eq!(out.asr_pcm.len(), input.len());
                assert!(out.vad_pcm.iter().all(|s| s.is_finite()));
                assert!(out.turn_pcm.iter().all(|s| s.is_finite()));
                assert!(out.asr_pcm.iter().all(|s| s.is_finite()));
            }
        }
    }

    #[test]
    fn non_finite_input_returns_invalid_input_error() {
        let sr = 16_000;
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let pcm = [0.1, bad, -0.1];
            for mode in PreprocessMode::ALL {
                let err = preprocess_turn_audio(&pcm, sr, mode).unwrap_err();
                assert!(
                    matches!(err, CuError::InvalidInput(_)),
                    "expected InvalidInput for {bad} in {mode}, got {err:?}"
                );
            }
        }
    }

    #[test]
    fn dual_path_uses_hpf_for_turn_and_asr_and_enhanced_for_vad() {
        let sr = 16_000;
        let quiet_amp = 2.0f64.sqrt() * 10f64.powf(-30.0 / 20.0);
        let input = sine_wave(440.0, quiet_amp, sr, 1000);

        let hpf = preprocess_turn_audio(&input, sr, PreprocessMode::Hpf).expect("hpf");
        let enhanced =
            preprocess_turn_audio(&input, sr, PreprocessMode::VoxrEnhance).expect("voxr_enhance");
        let dual = preprocess_turn_audio(&input, sr, PreprocessMode::DualPath).expect("dual_path");

        assert_eq!(dual.turn_pcm, hpf.turn_pcm);
        assert_eq!(dual.asr_pcm, hpf.asr_pcm);
        assert_eq!(dual.vad_pcm, enhanced.vad_pcm);
        assert!(dual.enhance_report.is_some());
    }
}
