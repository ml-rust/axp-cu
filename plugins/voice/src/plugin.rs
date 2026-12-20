use std::path::Path;

use async_trait::async_trait;
use axp_cu_core::{
    CuError, CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, ShellExecutor,
};
use serde_json::{Value, json};

#[cfg(feature = "vad")]
use crate::cache::SingleSlotCache;

#[cfg(feature = "vad")]
struct CachedVad {
    client: numr::runtime::cpu::CpuClient,
    vad: boostr::model::audio::vad::SileroVad<numr::runtime::cpu::CpuRuntime>,
}

#[cfg(feature = "vad")]
static VAD_CACHE: SingleSlotCache<CachedVad> = SingleSlotCache::new();

/// Clears all cached STT, TTS, VAD, and Smart Turn models from memory.
///
/// Dropping a resident `VoxCpm2Engine` joins its background worker thread, so
/// callers on async executors should call this from a blocking context when
/// VoxCPM2 may be loaded.
pub fn clear_model_caches() {
    #[cfg(feature = "whisper")]
    crate::whisper::clear_whisper_cache();
    #[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
    crate::tts::clear_tts_cache();
    #[cfg(feature = "vad")]
    VAD_CACHE.clear();
    #[cfg(feature = "smart-turn")]
    crate::smart_turn::clear_smart_turn_cache();
}

pub struct VoicePlugin;

impl VoicePlugin {
    /// Creates a new [`VoicePlugin`] instance.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for VoicePlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl CuPlugin for VoicePlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "voice".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: "Optional Voice (audio inspect, resample, STT, TTS, VAD) plugin"
                .to_string(),
        }
    }

    fn is_read_only(&self, capability: &str) -> bool {
        matches!(
            capability,
            "voice_inspect_audio"
                | "voice_transcribe"
                | "voice_tts_voices"
                | "voice_vad"
                | "voice_smart_turn"
        )
    }

    fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
        vec![
            PluginCapabilitySpec {
                name: "voice_inspect_audio".to_string(),
                description: "Inspect an audio file for duration, sample rate, and RMS/peak/SNR quality metrics".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "target_rate": { "type": "integer", "minimum": 8000, "maximum": 192000 }
                    },
                    "required": ["path"]
                }),
            },
            PluginCapabilitySpec {
                name: "voice_resample".to_string(),
                description: "Resample an audio file to a target mono sample rate and write a WAV file".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "input_path": { "type": "string", "minLength": 1 },
                        "output_path": { "type": "string", "minLength": 1 },
                        "target_rate": { "type": "integer", "minimum": 8000, "maximum": 192000 }
                    },
                    "required": ["input_path", "output_path", "target_rate"]
                }),
            },
            PluginCapabilitySpec {
                name: "voice_transcribe".to_string(),
                description: "Transcribe speech from an audio file using a local Whisper model".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "model_dir": { "type": "string", "minLength": 1 },
                        "language": { "type": "string", "minLength": 2 },
                        "allowed_languages": {
                            "type": "array",
                            "items": { "type": "string", "minLength": 2 }
                        },
                        "primary_language_bias": { "type": "number" }
                    },
                    "required": ["path"]
                }),
            },
            PluginCapabilitySpec {
                name: "voice_speak".to_string(),
                description: "Synthesize speech from text to a WAV file using a local TTS model".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "minLength": 1 },
                        "output_path": { "type": "string", "minLength": 1 },
                        "model_dir": { "type": "string", "minLength": 1 },
                        "voice": { "type": "string", "minLength": 1 },
                        "speed": { "type": "number", "exclusiveMinimum": 0.0, "maximum": 4.0 },
                        "engine": { "type": "string", "enum": ["auto", "kokoro", "vits", "voxcpm", "voxcpm2"] },
                        "format": { "type": "string", "enum": ["pcm16", "f32"] }
                    },
                    "required": ["text", "output_path"]
                }),
            },
            PluginCapabilitySpec {
                name: "voice_tts_voices".to_string(),
                description: "List voices exposed by a local TTS model checkpoint".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "model_dir": { "type": "string", "minLength": 1 },
                        "engine": { "type": "string", "enum": ["auto", "kokoro", "vits", "voxcpm", "voxcpm2"] }
                    }
                }),
            },
            PluginCapabilitySpec {
                name: "voice_vad".to_string(),
                description: "Detect voice activity segments in an audio file using a local VAD model".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "model_dir": { "type": "string", "minLength": 1 }
                    },
                    "required": ["path"]
                }),
            },
            PluginCapabilitySpec {
                name: "voice_smart_turn".to_string(),
                description: "Predict end-of-turn probability from an audio file using Smart Turn".to_string(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "minLength": 1 },
                        "model_dir": { "type": "string", "minLength": 1 },
                        "threshold": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                        "preprocess": {
                            "type": "string",
                            "enum": ["raw", "hpf", "hpf_gated_norm", "voxr_enhance", "streaming_denoise", "dual_path"]
                        }
                    },
                    "required": ["path"]
                }),
            },
        ]
    }

    async fn invoke(
        &self,
        capability: &str,
        params: Value,
        _shell: &dyn ShellExecutor,
    ) -> CuResult<Value> {
        let cap = match capability {
            "voice_inspect_audio"
            | "voice_resample"
            | "voice_transcribe"
            | "voice_speak"
            | "voice_tts_voices"
            | "voice_vad"
            | "voice_smart_turn" => capability.to_string(),
            _ => {
                return Err(CuError::Unsupported(format!(
                    "unknown voice capability: {capability}"
                )));
            }
        };
        tokio::task::spawn_blocking(move || match cap.as_str() {
            "voice_inspect_audio" => inspect_audio(&params),
            "voice_resample" => resample_audio(&params),
            "voice_transcribe" => transcribe_audio(&params),
            "voice_speak" => speak_text(&params),
            "voice_tts_voices" => list_voices(&params),
            "voice_vad" => detect_vad(&params),
            "voice_smart_turn" => predict_smart_turn(&params),
            _ => Err(CuError::Unsupported(format!(
                "unknown voice capability: {cap}"
            ))),
        })
        .await
        .map_err(|e| CuError::Backend(format!("voice task failed: {e}")))?
    }
}

fn require_non_empty_str<'a>(input: &'a Value, key: &str) -> CuResult<&'a str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| CuError::InvalidInput(format!("missing or empty '{key}'")))
}

fn resolve_model_dir(input: &Value, env_var: &str) -> CuResult<String> {
    if let Some(dir) = input
        .get("model_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return Ok(dir.to_string());
    }
    std::env::var(env_var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            CuError::InvalidInput(format!(
                "missing 'model_dir' parameter and {env_var} environment variable"
            ))
        })
}

fn parse_target_rate(input: &Value) -> CuResult<u32> {
    match input.get("target_rate") {
        None | Some(Value::Null) => Ok(16_000),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| (8_000..=192_000).contains(&n))
            .ok_or_else(|| {
                CuError::InvalidInput(
                    "invalid 'target_rate': expected integer in 8000..=192000".to_string(),
                )
            }),
    }
}

fn inspect_audio(input: &Value) -> CuResult<Value> {
    let path_str = require_non_empty_str(input, "path")?;
    let path = Path::new(path_str);
    let target_rate = parse_target_rate(input)?;

    let samples = voxr::decode::decode_audio_file_mono_at(path, target_rate)
        .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;

    let quality = voxr::quality::measure_quality(&samples, target_rate)
        .map_err(|e| CuError::Backend(format!("quality measurement failed: {e}")))?;

    Ok(json!({
        "path": path_str,
        "sample_rate": target_rate,
        "num_samples": samples.len(),
        "duration_secs": quality.duration_s,
        "rms_dbfs": quality.rms_dbfs,
        "peak_dbfs": quality.peak_dbfs,
        "floor_dbfs": quality.floor_dbfs,
        "snr_db": quality.snr_db,
        "clipped_samples": quality.clipped_samples,
    }))
}

fn resample_audio(input: &Value) -> CuResult<Value> {
    let input_path = require_non_empty_str(input, "input_path")?;
    let output_path = require_non_empty_str(input, "output_path")?;
    let target_rate = input
        .get("target_rate")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| CuError::InvalidInput("missing or invalid 'target_rate'".to_string()))?;

    let wav_bytes = std::fs::read(Path::new(input_path))
        .map_err(|e| CuError::Backend(format!("wav read failed: {e}")))?;
    let wav_data = voxr::wav::decode_wav(&wav_bytes)
        .map_err(|e| CuError::Backend(format!("wav decode failed: {e}")))?;
    let src_rate = wav_data.sample_rate;
    let resampled = voxr::resample::to_mono_at_rate(&wav_data, target_rate)
        .map_err(|e| CuError::Backend(format!("resample failed: {e}")))?;
    let out_bytes = voxr::wav::encode_wav_pcm16(&resampled, target_rate)
        .map_err(|e| CuError::Backend(format!("wav encode failed: {e}")))?;
    std::fs::write(Path::new(output_path), out_bytes)
        .map_err(|e| CuError::Backend(format!("wav write failed: {e}")))?;

    Ok(json!({
        "input_path": input_path,
        "output_path": output_path,
        "source_rate": src_rate,
        "target_rate": target_rate,
        "num_samples": resampled.len(),
    }))
}

fn parse_transcribe_options(input: &Value) -> CuResult<(Option<String>, Vec<String>, f32)> {
    let language = match input.get("language") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                CuError::InvalidInput("invalid 'language': expected string".to_string())
            })?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(CuError::InvalidInput(
                    "invalid 'language': must not be empty".to_string(),
                ));
            }
            Some(trimmed.to_string())
        }
    };

    let allowed_languages = match input.get("allowed_languages") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item.as_str().map(str::trim).ok_or_else(|| {
                    CuError::InvalidInput(
                        "invalid 'allowed_languages': expected array of strings".to_string(),
                    )
                })?;
                if s.is_empty() {
                    return Err(CuError::InvalidInput(
                        "invalid 'allowed_languages': language codes must not be empty".to_string(),
                    ));
                }
                out.push(s.to_string());
            }
            out
        }
        Some(_) => {
            return Err(CuError::InvalidInput(
                "invalid 'allowed_languages': expected array of strings".to_string(),
            ));
        }
    };

    let primary_language_bias = match input.get("primary_language_bias") {
        None | Some(Value::Null) => 0.0_f32,
        Some(v) => v
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .ok_or_else(|| {
                CuError::InvalidInput(
                    "invalid 'primary_language_bias': expected finite number".to_string(),
                )
            })?,
    };

    Ok((language, allowed_languages, primary_language_bias))
}

#[cfg(all(test, feature = "whisper"))]
pub(crate) fn transcribe_audio_for_test(input: &Value) -> CuResult<Value> {
    transcribe_audio(input)
}

fn transcribe_audio(input: &Value) -> CuResult<Value> {
    let _path = require_non_empty_str(input, "path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_WHISPER_DIR")?;
    let (_language, _allowed_languages, _primary_language_bias) = parse_transcribe_options(input)?;

    #[cfg(feature = "whisper")]
    {
        let samples = voxr::decode::decode_audio_file_mono_at(Path::new(_path), 16_000)
            .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;
        let allowed_refs: Vec<&str> = _allowed_languages.iter().map(String::as_str).collect();
        let options = crate::whisper::TranscribePcmOptions {
            language: _language.as_deref(),
            allowed_languages: &allowed_refs,
            primary_language_bias: _primary_language_bias,
        };
        let out = crate::whisper::transcribe_pcm_f32_with_options(
            Path::new(&_model_dir),
            &samples,
            16_000,
            &options,
        )?;
        Ok(json!({
            "text": out.text,
            "detected_language": out.detected_language,
        }))
    }

    #[cfg(not(feature = "whisper"))]
    {
        Err(CuError::Unsupported(
            "voice_transcribe requires the whisper feature".to_string(),
        ))
    }
}

fn validate_bare_voice_id(voice: &str) -> CuResult<&str> {
    let trimmed = voice.trim();
    if trimmed.is_empty() {
        return Err(CuError::InvalidInput(
            "voice ID must not be empty".to_string(),
        ));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains(':')
        || trimmed.contains("..")
    {
        return Err(CuError::InvalidInput(
            "voice ID must be a bare name without path separators, drive prefixes, or '..'"
                .to_string(),
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".safetensors") || lower.ends_with(".pt") || lower.ends_with(".pth") {
        return Err(CuError::InvalidInput(
            "voice ID must not reference a model file path (.safetensors/.pt/.pth)".to_string(),
        ));
    }
    Ok(trimmed)
}

#[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
fn parse_tts_engine(input: &Value) -> CuResult<crate::tts::TtsEngineKind> {
    match input.get("engine") {
        None | Some(Value::Null) => Ok(crate::tts::TtsEngineKind::Auto),
        Some(v) => match v.as_str().map(str::trim) {
            Some("auto") => Ok(crate::tts::TtsEngineKind::Auto),
            Some("kokoro") => Ok(crate::tts::TtsEngineKind::Kokoro),
            Some("vits") => Ok(crate::tts::TtsEngineKind::Vits),
            Some("voxcpm" | "voxcpm2") => Ok(crate::tts::TtsEngineKind::VoxCpm2),
            _ => Err(CuError::InvalidInput(
                "invalid 'engine': expected 'auto', 'kokoro', 'vits', 'voxcpm', or 'voxcpm2'"
                    .to_string(),
            )),
        },
    }
}

fn parse_wav_format(input: &Value) -> CuResult<&'static str> {
    match input.get("format") {
        None | Some(Value::Null) => Ok("pcm16"),
        Some(v) => match v.as_str().map(str::trim) {
            Some("pcm16") => Ok("pcm16"),
            Some("f32") => Ok("f32"),
            _ => Err(CuError::InvalidInput(
                "invalid 'format': expected 'pcm16' or 'f32'".to_string(),
            )),
        },
    }
}

fn parse_tts_speed(input: &Value) -> CuResult<f32> {
    match input.get("speed") {
        None | Some(Value::Null) => Ok(1.0),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0 && *n <= 4.0)
            .map(|n| n as f32)
            .ok_or_else(|| {
                CuError::InvalidInput(
                    "invalid 'speed': expected finite number in (0.0, 4.0]".to_string(),
                )
            }),
    }
}

#[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
fn encode_wav_bytes(samples: &[f32], sample_rate: u32, format: &str) -> CuResult<Vec<u8>> {
    match format {
        "pcm16" => voxr::wav::encode_wav_pcm16(samples, sample_rate)
            .map_err(|e| CuError::Backend(format!("wav encode failed: {e}"))),
        "f32" => voxr::wav::encode_wav_f32(samples, sample_rate)
            .map_err(|e| CuError::Backend(format!("wav encode failed: {e}"))),
        other => Err(CuError::InvalidInput(format!(
            "unsupported wav format: {other}"
        ))),
    }
}

fn speak_text(input: &Value) -> CuResult<Value> {
    let _text = require_non_empty_str(input, "text")?;
    let _output_path = require_non_empty_str(input, "output_path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_TTS_DIR")?;
    let _speed = parse_tts_speed(input)?;
    let _format = parse_wav_format(input)?;
    let _voice = match input.get("voice") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                CuError::InvalidInput("invalid 'voice': expected string".to_string())
            })?;
            Some(validate_bare_voice_id(s)?.to_string())
        }
    };

    #[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
    {
        let engine = parse_tts_engine(input)?;
        let opts = crate::tts::TtsSynthesizeOptions {
            voice: _voice,
            speed: _speed,
            engine,
        };
        let out = crate::tts::synthesize_pcm_f32(Path::new(&_model_dir), _text, &opts)?;
        let out_bytes = encode_wav_bytes(&out.samples, out.sample_rate, _format)?;
        std::fs::write(Path::new(_output_path), out_bytes)
            .map_err(|e| CuError::Backend(format!("wav write failed: {e}")))?;
        let duration_ms = if out.sample_rate > 0 {
            (out.samples.len() as u64 * 1000) / u64::from(out.sample_rate)
        } else {
            0
        };
        Ok(json!({
            "output_path": _output_path,
            "engine": out.engine.as_str(),
            "voice": out.voice,
            "sample_rate": out.sample_rate,
            "num_samples": out.samples.len(),
            "duration_ms": duration_ms,
        }))
    }

    #[cfg(not(any(feature = "tts", feature = "kokoro", feature = "voxcpm")))]
    {
        Err(CuError::Unsupported(
            "voice_speak requires the 'tts', 'kokoro', or 'voxcpm' feature".to_string(),
        ))
    }
}

fn list_voices(input: &Value) -> CuResult<Value> {
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_TTS_DIR")?;

    #[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
    {
        let engine = parse_tts_engine(input)?;
        let synth = crate::tts::TtsSynthesizer::load(Path::new(&_model_dir), engine)?;
        let voices: Vec<Value> = synth
            .voices()
            .into_iter()
            .map(|v| {
                json!({
                    "id": v.id,
                    "language": v.language,
                    "display_name": v.display_name,
                })
            })
            .collect();
        Ok(json!({
            "engine": synth.engine().as_str(),
            "sample_rate": synth.sample_rate(),
            "voices": voices,
        }))
    }

    #[cfg(not(any(feature = "tts", feature = "kokoro", feature = "voxcpm")))]
    {
        Err(CuError::Unsupported(
            "voice_tts_voices requires the 'tts', 'kokoro', or 'voxcpm' feature".to_string(),
        ))
    }
}

fn predict_smart_turn(input: &Value) -> CuResult<Value> {
    let _path = require_non_empty_str(input, "path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_SMART_TURN_DIR")?;

    let _threshold = match input.get("threshold") {
        None | Some(Value::Null) => 0.5_f32,
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
            .map(|n| n as f32)
            .ok_or_else(|| {
                CuError::InvalidInput(
                    "invalid 'threshold': expected number in [0.0, 1.0]".to_string(),
                )
            })?,
    };

    let _preprocess_name = match input.get("preprocess") {
        None | Some(Value::Null) => "voxr_enhance",
        Some(v) => v.as_str().map(str::trim).ok_or_else(|| {
            CuError::InvalidInput("invalid 'preprocess': expected string".to_string())
        })?,
    };
    let _mode = match _preprocess_name {
        "raw" => crate::preprocess::PreprocessMode::Raw,
        "hpf" => crate::preprocess::PreprocessMode::Hpf,
        "hpf_gated_norm" => crate::preprocess::PreprocessMode::HpfGatedNorm,
        "voxr_enhance" => crate::preprocess::PreprocessMode::VoxrEnhance,
        "streaming_denoise" => crate::preprocess::PreprocessMode::StreamingDenoise,
        "dual_path" => crate::preprocess::PreprocessMode::DualPath,
        _ => {
            return Err(CuError::InvalidInput(
                "invalid 'preprocess': expected one of raw, hpf, hpf_gated_norm, voxr_enhance, streaming_denoise, dual_path"
                    .to_string(),
            ));
        }
    };

    #[cfg(feature = "smart-turn")]
    {
        let samples = voxr::decode::decode_audio_file_mono_at(Path::new(_path), 16_000)
            .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;
        let prep = crate::preprocess::preprocess_turn_audio(&samples, 16_000, _mode)?;
        let config = crate::smart_turn::SmartTurnConfig {
            threshold: _threshold,
            ..Default::default()
        };
        let detector = crate::smart_turn::SmartTurnDetector::load(Path::new(&_model_dir), config)?;
        let pred = detector.predict_turn_end(&prep.turn_pcm)?;
        Ok(json!({
            "probability": pred.probability,
            "complete": pred.complete,
            "threshold": _threshold,
            "preprocess": _preprocess_name,
            "enhance_fallback": prep.enhance_fallback,
        }))
    }

    #[cfg(not(feature = "smart-turn"))]
    {
        Err(CuError::Unsupported(
            "voice_smart_turn requires the smart-turn feature".to_string(),
        ))
    }
}

fn detect_vad(input: &Value) -> CuResult<Value> {
    let _path = require_non_empty_str(input, "path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_VAD_DIR")?;

    #[cfg(feature = "vad")]
    {
        use numr::runtime::Runtime as _;
        let cached = VAD_CACHE.get_or_load(&_model_dir, |dir| {
            let device = numr::runtime::cpu::CpuDevice::new();
            let model_file = if dir.is_file() {
                dir.to_path_buf()
            } else {
                let silero_16k = dir.join("silero_vad_16k.safetensors");
                if silero_16k.is_file() {
                    silero_16k
                } else {
                    dir.join("model.safetensors")
                }
            };
            let client = numr::runtime::cpu::CpuRuntime::default_client(&device);
            let vad = boostr::model::audio::vad::SileroVad::<numr::runtime::cpu::CpuRuntime>::from_safetensors(
                model_file,
                &device,
            )
            .map_err(|e| CuError::Backend(format!("vad load failed: {e}")))?;
            Ok(CachedVad { client, vad })
        })?;
        let samples = voxr::decode::decode_audio_file_mono_at(Path::new(_path), 16_000)
            .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;
        let segments = voxr::vad::speech_timestamps(
            &cached.vad,
            &cached.client,
            &samples,
            &voxr::vad::VadSegmentOptions::default(),
        )
        .map_err(|e| CuError::Backend(format!("vad detect failed: {e}")))?;
        let segments_json: Vec<Value> = segments
            .into_iter()
            .map(|s| json!({ "start": s.start, "end": s.end }))
            .collect();
        Ok(json!({ "segments": segments_json }))
    }

    #[cfg(not(feature = "vad"))]
    {
        Err(CuError::Unsupported(
            "voice_vad requires the vad feature".to_string(),
        ))
    }
}

/// Streaming voice-activity event emitted by [`StreamingVadGate`].
#[cfg(feature = "vad")]
#[derive(Debug, Clone, PartialEq)]
pub enum VadGateEvent {
    Silence {
        prob: f32,
    },
    SpeechStart {
        prob: f32,
        audio: Vec<f32>,
    },
    SpeechChunk {
        prob: f32,
    },
    SpeechEnd {
        audio: Vec<f32>,
        start_sample: usize,
        end_sample: usize,
    },
    SpeechCancel {
        duration_samples: usize,
    },
}

#[cfg(feature = "vad")]
impl From<voxr::vad::VadStreamEvent> for VadGateEvent {
    fn from(event: voxr::vad::VadStreamEvent) -> Self {
        match event {
            voxr::vad::VadStreamEvent::Silence { prob } => Self::Silence { prob },
            voxr::vad::VadStreamEvent::SpeechStart { prob, audio } => {
                Self::SpeechStart { prob, audio }
            }
            voxr::vad::VadStreamEvent::SpeechChunk { prob } => Self::SpeechChunk { prob },
            voxr::vad::VadStreamEvent::SpeechEnd {
                audio,
                start_sample,
                end_sample,
            } => Self::SpeechEnd {
                audio,
                start_sample,
                end_sample,
            },
            voxr::vad::VadStreamEvent::SpeechCancel { duration_samples } => {
                Self::SpeechCancel { duration_samples }
            }
        }
    }
}

/// Streaming Silero VAD gate wrapping [`voxr::vad::VadStreamGate`].
#[cfg(feature = "vad")]
pub struct StreamingVadGate {
    client: numr::runtime::cpu::CpuClient,
    gate: voxr::vad::VadStreamGate<numr::runtime::cpu::CpuRuntime>,
}

#[cfg(feature = "vad")]
impl StreamingVadGate {
    /// Loads a streaming VAD gate from a model directory or `.safetensors` file.
    pub fn from_dir(path: &Path) -> CuResult<Self> {
        use numr::runtime::Runtime as _;

        let device = numr::runtime::cpu::CpuDevice::new();
        let client = numr::runtime::cpu::CpuRuntime::default_client(&device);
        let gate = voxr::vad::VadStreamGate::from_dir(
            path,
            device,
            voxr::vad::VadStreamOptions::default(),
        )
        .map_err(|e| CuError::Backend(format!("vad stream gate load failed: {e}")))?;
        Ok(Self { client, gate })
    }

    /// Expected PCM chunk length in samples.
    #[must_use]
    pub fn chunk_samples(&self) -> usize {
        self.gate.config().chunk_samples
    }

    /// Processes one [`Self::chunk_samples`] mono 16 kHz PCM chunk.
    pub fn process_chunk(&mut self, pcm_f32: &[f32]) -> CuResult<VadGateEvent> {
        self.gate
            .process_chunk(&self.client, pcm_f32)
            .map(VadGateEvent::from)
            .map_err(|e| CuError::Backend(format!("vad process_chunk failed: {e}")))
    }

    /// Flushes any pending speech state at end-of-stream.
    pub fn flush(&mut self) -> Option<VadGateEvent> {
        self.gate.flush().map(VadGateEvent::from)
    }

    /// Resets the internal VAD gate state.
    pub fn reset(&mut self) -> CuResult<()> {
        self.gate
            .reset()
            .map_err(|e| CuError::Backend(format!("vad gate reset failed: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axp_cu_core::{BoxFuture, ExecResult, PluginRegistry, ShellExecutor};

    use super::*;

    struct NoopExecutor;

    impl ShellExecutor for NoopExecutor {
        fn exec_shell(&self, _command: &str) -> BoxFuture<'_, CuResult<ExecResult>> {
            Box::pin(async {
                Ok(ExecResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    error: String::new(),
                    returncode: 0,
                })
            })
        }
    }

    #[test]
    fn registers_all_seven_capabilities_with_short_descriptions() {
        let mut registry = PluginRegistry::new();
        registry
            .register(Arc::new(VoicePlugin::new()))
            .expect("register voice plugin");

        let caps = registry.all_capabilities();
        let names: Vec<&str> = caps.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "voice_inspect_audio",
                "voice_resample",
                "voice_transcribe",
                "voice_speak",
                "voice_tts_voices",
                "voice_vad",
                "voice_smart_turn",
            ]
        );
        for cap in &caps {
            assert!(
                cap.description.len() <= 120,
                "description too long for {}: {}",
                cap.name,
                cap.description.len()
            );
        }
    }

    #[test]
    fn is_read_only_matches_expected_capabilities() {
        let plugin = VoicePlugin::new();
        assert!(plugin.is_read_only("voice_inspect_audio"));
        assert!(plugin.is_read_only("voice_transcribe"));
        assert!(plugin.is_read_only("voice_tts_voices"));
        assert!(plugin.is_read_only("voice_vad"));
        assert!(plugin.is_read_only("voice_smart_turn"));
        assert!(!plugin.is_read_only("voice_resample"));
        assert!(!plugin.is_read_only("voice_speak"));
    }

    #[test]
    fn validate_bare_voice_id_blocks_paths_and_allows_dotted_stems() {
        assert_eq!(validate_bare_voice_id("af_heart").unwrap(), "af_heart");
        assert_eq!(validate_bare_voice_id("speaker.v2").unwrap(), "speaker.v2");
        assert_eq!(validate_bare_voice_id("zero-shot").unwrap(), "zero-shot");
        assert!(validate_bare_voice_id("").is_err());
        assert!(validate_bare_voice_id("../secret").is_err());
        assert!(validate_bare_voice_id("dir/voice").is_err());
        assert!(validate_bare_voice_id(r"dir\voice").is_err());
        assert!(validate_bare_voice_id("C:voice").is_err());
        assert!(validate_bare_voice_id("bad\0id").is_err());
        assert!(validate_bare_voice_id("model.safetensors").is_err());
        assert!(validate_bare_voice_id("voice.PT").is_err());
        assert!(validate_bare_voice_id("voice.pth").is_err());
    }

    #[test]
    fn voice_smart_turn_and_tts_voices_validate_inputs() {
        assert!(predict_smart_turn(&json!({ "model_dir": "/tmp" })).is_err());
        assert!(
            predict_smart_turn(&json!({
                "path": "/tmp/a.wav",
                "model_dir": "/tmp",
                "threshold": 1.5
            }))
            .is_err()
        );
        assert!(
            predict_smart_turn(&json!({
                "path": "/tmp/a.wav",
                "model_dir": "/tmp",
                "preprocess": "unknown_mode"
            }))
            .is_err()
        );
        assert!(parse_tts_speed(&json!({ "speed": 0.0 })).is_err());
        assert!(parse_tts_speed(&json!({ "speed": 5.0 })).is_err());
        assert_eq!(parse_tts_speed(&json!({ "speed": 1.25 })).unwrap(), 1.25);
        assert!(parse_wav_format(&json!({ "format": "mp3" })).is_err());
        assert_eq!(
            parse_wav_format(&json!({ "format": "f32" })).unwrap(),
            "f32"
        );
    }

    #[tokio::test]
    async fn inspect_and_resample_synthetic_wav() {
        let dir = std::env::temp_dir().join("axp_cu_voice_test");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let in_wav = dir.join("sine.wav");
        let out_wav = dir.join("sine_8k.wav");

        let sample_rate = 16_000u32;
        let samples: Vec<f32> = (0..1600)
            .map(|i| {
                (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / (sample_rate as f32)).sin() * 0.5
            })
            .collect();
        let wav_bytes =
            voxr::wav::encode_wav_pcm16(&samples, sample_rate).expect("encode synthetic wav");
        std::fs::write(&in_wav, wav_bytes).expect("write synthetic wav");

        let plugin = VoicePlugin::new();
        let exec = NoopExecutor;

        let inspected = plugin
            .invoke(
                "voice_inspect_audio",
                json!({ "path": in_wav.to_string_lossy() }),
                &exec,
            )
            .await
            .expect("inspect_audio should succeed");
        assert_eq!(inspected["sample_rate"], 16_000);
        assert_eq!(inspected["num_samples"], 1600);

        let resampled = plugin
            .invoke(
                "voice_resample",
                json!({
                    "input_path": in_wav.to_string_lossy(),
                    "output_path": out_wav.to_string_lossy(),
                    "target_rate": 8_000
                }),
                &exec,
            )
            .await
            .expect("resample should succeed");
        assert_eq!(resampled["target_rate"], 8_000);
        assert!(out_wav.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_target_rate_validates_bounds_and_type() {
        assert_eq!(parse_target_rate(&json!({})).unwrap(), 16_000);
        assert_eq!(
            parse_target_rate(&json!({ "target_rate": 16000 })).unwrap(),
            16_000
        );
        assert_eq!(
            parse_target_rate(&json!({ "target_rate": 8000 })).unwrap(),
            8_000
        );
        assert_eq!(
            parse_target_rate(&json!({ "target_rate": 192000 })).unwrap(),
            192_000
        );
        assert!(parse_target_rate(&json!({ "target_rate": 0 })).is_err());
        assert!(parse_target_rate(&json!({ "target_rate": -1 })).is_err());
        assert!(parse_target_rate(&json!({ "target_rate": "16000" })).is_err());
        assert!(parse_target_rate(&json!({ "target_rate": 16000.5 })).is_err());
    }

    #[test]
    fn voice_speak_schema_includes_voice() {
        let plugin = VoicePlugin::new();
        let speak = plugin
            .capabilities()
            .into_iter()
            .find(|c| c.name == "voice_speak")
            .expect("voice_speak capability");
        assert!(speak.input_schema["properties"]["voice"].is_object());
    }

    #[test]
    fn voice_transcribe_schema_and_option_parsing() {
        let plugin = VoicePlugin::new();
        let transcribe = plugin
            .capabilities()
            .into_iter()
            .find(|c| c.name == "voice_transcribe")
            .expect("voice_transcribe capability");
        assert!(transcribe.input_schema["properties"]["allowed_languages"].is_object());
        assert!(transcribe.input_schema["properties"]["primary_language_bias"].is_object());

        let (lang, allowed, bias) = parse_transcribe_options(&json!({
            "allowed_languages": [" en ", "ms"],
            "primary_language_bias": 1.0
        }))
        .expect("valid transcribe options");
        assert_eq!(lang, None);
        assert_eq!(allowed, vec!["en".to_string(), "ms".to_string()]);
        assert_eq!(bias, 1.0);

        let (lang, allowed, bias) = parse_transcribe_options(&json!({})).expect("defaults");
        assert_eq!(lang, None);
        assert!(allowed.is_empty());
        assert_eq!(bias, 0.0);

        assert!(parse_transcribe_options(&json!({ "language": 123 })).is_err());
        assert!(parse_transcribe_options(&json!({ "language": "   " })).is_err());
        assert!(parse_transcribe_options(&json!({ "allowed_languages": "en" })).is_err());
        assert!(parse_transcribe_options(&json!({ "allowed_languages": ["en", ""] })).is_err());
        assert!(parse_transcribe_options(&json!({ "allowed_languages": [42] })).is_err());
        assert!(parse_transcribe_options(&json!({ "primary_language_bias": "1.0" })).is_err());
        assert!(parse_transcribe_options(&json!({ "primary_language_bias": 1e39 })).is_err());
    }

    #[test]
    fn clear_caches_and_capabilities_compile_across_features() {
        clear_model_caches();
        let plugin = VoicePlugin::new();
        assert_eq!(plugin.capabilities().len(), 7);

        #[cfg(feature = "vad")]
        {
            assert_ne!(
                VadGateEvent::Silence { prob: 0.1 },
                VadGateEvent::SpeechStart {
                    prob: 0.9,
                    audio: vec![],
                }
            );
            assert_ne!(
                VadGateEvent::SpeechChunk { prob: 0.8 },
                VadGateEvent::SpeechEnd {
                    audio: vec![],
                    start_sample: 0,
                    end_sample: 512,
                }
            );
            assert_ne!(
                VadGateEvent::SpeechEnd {
                    audio: vec![],
                    start_sample: 0,
                    end_sample: 512,
                },
                VadGateEvent::SpeechCancel {
                    duration_samples: 512,
                }
            );
        }
    }
}
