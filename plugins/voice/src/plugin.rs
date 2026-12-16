use std::path::Path;

use async_trait::async_trait;
use axp_cu_core::{
    CuError, CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, ShellExecutor,
};
use serde_json::{Value, json};

/// Optional Voice plugin implementing [`CuPlugin`] for audio inspection,
/// resampling, speech-to-text, text-to-speech, and voice activity detection.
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
            "voice_inspect_audio" | "voice_transcribe" | "voice_vad"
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
                        "language": { "type": "string", "minLength": 2 }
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
                        "voice": { "type": "string", "minLength": 1 }
                    },
                    "required": ["text", "output_path"]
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
            | "voice_vad" => capability.to_string(),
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
            "voice_vad" => detect_vad(&params),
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

fn transcribe_audio(input: &Value) -> CuResult<Value> {
    let _path = require_non_empty_str(input, "path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_WHISPER_DIR")?;

    #[cfg(feature = "whisper")]
    {
        use numr::runtime::Runtime as _;
        let device = numr::runtime::cpu::CpuDevice::new();
        let client = numr::runtime::cpu::CpuRuntime::default_client(&device);
        let model = voxr::whisper::WhisperBundle::<numr::runtime::cpu::CpuRuntime>::from_dir(
            Path::new(&_model_dir),
            &device,
        )
        .map_err(|e| CuError::Backend(format!("whisper load failed: {e}")))?;
        let samples = voxr::decode::decode_audio_file_mono_at(Path::new(_path), 16_000)
            .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;
        let language = input
            .get("language")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let opts = voxr::whisper::TranscribeOptions {
            language,
            ..Default::default()
        };
        let transcription = model
            .transcribe(&client, &samples, 16_000, &opts)
            .map_err(|e| CuError::Backend(format!("whisper transcribe failed: {e}")))?;
        Ok(json!({ "text": transcription.text }))
    }

    #[cfg(not(feature = "whisper"))]
    {
        Err(CuError::Unsupported(
            "voice_transcribe requires the whisper feature".to_string(),
        ))
    }
}

fn speak_text(input: &Value) -> CuResult<Value> {
    let _text = require_non_empty_str(input, "text")?;
    let _output_path = require_non_empty_str(input, "output_path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_TTS_DIR")?;

    #[cfg(feature = "tts")]
    {
        let voice_id = input
            .get("voice")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let bundle = voxr::tts::vits::load_vits_from_dir(Path::new(&_model_dir))
            .map_err(|e| CuError::Backend(format!("tts load failed: {e}")))?;
        let sample_rate = bundle.sample_rate;
        let samples = bundle
            .synthesize(_text, voice_id, &voxr::tts::SynthesizeOptions::default())
            .map_err(|e| CuError::Backend(format!("tts synthesize failed: {e}")))?;
        let out_bytes = voxr::wav::encode_wav_pcm16(&samples, sample_rate)
            .map_err(|e| CuError::Backend(format!("wav encode failed: {e}")))?;
        std::fs::write(Path::new(_output_path), out_bytes)
            .map_err(|e| CuError::Backend(format!("wav write failed: {e}")))?;
        Ok(json!({
            "output_path": _output_path,
            "sample_rate": sample_rate,
            "num_samples": samples.len(),
        }))
    }

    #[cfg(not(feature = "tts"))]
    {
        Err(CuError::Unsupported(
            "voice_speak requires the tts feature".to_string(),
        ))
    }
}

fn detect_vad(input: &Value) -> CuResult<Value> {
    let _path = require_non_empty_str(input, "path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_VAD_DIR")?;

    #[cfg(feature = "vad")]
    {
        use numr::runtime::Runtime as _;
        let device = numr::runtime::cpu::CpuDevice::new();
        let client = numr::runtime::cpu::CpuRuntime::default_client(&device);
        let vad =
            boostr::model::audio::vad::SileroVad::<numr::runtime::cpu::CpuRuntime>::from_safetensors(
                Path::new(&_model_dir).join("model.safetensors"),
                &device,
            )
            .map_err(|e| CuError::Backend(format!("vad load failed: {e}")))?;
        let samples = voxr::decode::decode_audio_file_mono_at(Path::new(_path), 16_000)
            .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;
        let segments = voxr::vad::speech_timestamps(
            &vad,
            &client,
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
    fn registers_all_five_capabilities_with_short_descriptions() {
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
                "voice_vad",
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
}
