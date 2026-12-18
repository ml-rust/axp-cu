use std::path::Path;

use async_trait::async_trait;
use axp_cu_core::{
    CuError, CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, ShellExecutor,
};
use serde_json::{Value, json};

#[cfg(any(feature = "whisper", feature = "tts", feature = "vad"))]
use crate::cache::SingleSlotCache;

#[cfg(feature = "whisper")]
enum CachedWhisperRuntime {
    #[cfg(feature = "wgpu")]
    Wgpu {
        client: numr::runtime::wgpu::WgpuClient,
        bundle: voxr::whisper::WhisperBundle<numr::runtime::wgpu::WgpuRuntime>,
    },
    Cpu {
        client: numr::runtime::cpu::CpuClient,
        bundle: voxr::whisper::WhisperBundle<numr::runtime::cpu::CpuRuntime>,
    },
}

#[cfg(feature = "whisper")]
static WHISPER_CACHE: SingleSlotCache<CachedWhisperRuntime> = SingleSlotCache::new();

#[cfg(feature = "tts")]
static TTS_CACHE: SingleSlotCache<voxr::tts::TtsBundle> = SingleSlotCache::new();

#[cfg(feature = "vad")]
struct CachedVad {
    client: numr::runtime::cpu::CpuClient,
    vad: boostr::model::audio::vad::SileroVad<numr::runtime::cpu::CpuRuntime>,
}

#[cfg(feature = "vad")]
static VAD_CACHE: SingleSlotCache<CachedVad> = SingleSlotCache::new();

/// Clears all cached STT, TTS, VAD, and Smart Turn models from memory.
pub fn clear_model_caches() {
    #[cfg(feature = "whisper")]
    WHISPER_CACHE.clear();
    #[cfg(feature = "tts")]
    TTS_CACHE.clear();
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

#[cfg(feature = "whisper")]
fn load_cached_whisper(model_path: &Path) -> CuResult<CachedWhisperRuntime> {
    use numr::runtime::Runtime as _;

    #[cfg(feature = "wgpu")]
    if let Some((device, client)) = crate::runtime::try_wgpu_device()? {
        let bundle = if model_path.is_file() {
            voxr::whisper::WhisperBundle::<numr::runtime::wgpu::WgpuRuntime>::from_gguf(
                model_path, &device,
            )
            .map_err(|e| CuError::Backend(format!("whisper gguf load failed: {e}")))?
        } else {
            voxr::whisper::WhisperBundle::<numr::runtime::wgpu::WgpuRuntime>::from_dir(
                model_path, &device,
            )
            .map_err(|e| CuError::Backend(format!("whisper dir load failed: {e}")))?
        };
        return Ok(CachedWhisperRuntime::Wgpu { client, bundle });
    }

    let device = numr::runtime::cpu::CpuDevice::new();
    let client = numr::runtime::cpu::CpuRuntime::default_client(&device);
    let bundle = if model_path.is_file() {
        voxr::whisper::WhisperBundle::<numr::runtime::cpu::CpuRuntime>::from_gguf(
            model_path, &device,
        )
        .map_err(|e| CuError::Backend(format!("whisper gguf load failed: {e}")))?
    } else {
        voxr::whisper::WhisperBundle::<numr::runtime::cpu::CpuRuntime>::from_dir(
            model_path, &device,
        )
        .map_err(|e| CuError::Backend(format!("whisper dir load failed: {e}")))?
    };
    Ok(CachedWhisperRuntime::Cpu { client, bundle })
}

/// Transcribes in-memory mono PCM `f32` samples using the cached Whisper runtime.
#[cfg(feature = "whisper")]
pub fn transcribe_pcm_f32(
    model_path: &Path,
    samples: &[f32],
    sample_rate: usize,
    language: Option<&str>,
) -> CuResult<String> {
    let cached = WHISPER_CACHE.get_or_load(model_path, load_cached_whisper)?;
    let opts = voxr::whisper::TranscribeOptions {
        language,
        ..Default::default()
    };

    let transcription = match cached.as_ref() {
        #[cfg(feature = "wgpu")]
        CachedWhisperRuntime::Wgpu { client, bundle } => bundle
            .transcribe(client, samples, sample_rate, &opts)
            .map_err(|e| CuError::Backend(format!("whisper transcribe failed: {e}")))?,
        CachedWhisperRuntime::Cpu { client, bundle } => bundle
            .transcribe(client, samples, sample_rate, &opts)
            .map_err(|e| CuError::Backend(format!("whisper transcribe failed: {e}")))?,
    };

    Ok(transcription.text)
}

/// Async wrapper around [`transcribe_pcm_f32`] executed on a blocking worker thread.
#[cfg(feature = "whisper")]
pub async fn transcribe_pcm_f32_async(
    model_path: std::path::PathBuf,
    samples: Vec<f32>,
    sample_rate: usize,
    language: Option<String>,
) -> CuResult<String> {
    tokio::task::spawn_blocking(move || {
        transcribe_pcm_f32(&model_path, &samples, sample_rate, language.as_deref())
    })
    .await
    .map_err(|e| CuError::Backend(format!("whisper task failed: {e}")))?
}

fn transcribe_audio(input: &Value) -> CuResult<Value> {
    let _path = require_non_empty_str(input, "path")?;
    let _model_dir = resolve_model_dir(input, "AXP_CU_VOICE_WHISPER_DIR")?;

    #[cfg(feature = "whisper")]
    {
        let samples = voxr::decode::decode_audio_file_mono_at(Path::new(_path), 16_000)
            .map_err(|e| CuError::Backend(format!("audio decode failed: {e}")))?;
        let language = input
            .get("language")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let text = transcribe_pcm_f32(Path::new(&_model_dir), &samples, 16_000, language)?;
        Ok(json!({ "text": text }))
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
        let bundle = TTS_CACHE.get_or_load(&_model_dir, |dir| {
            voxr::tts::vits::load_vits_from_dir(dir)
                .map_err(|e| CuError::Backend(format!("tts load failed: {e}")))
        })?;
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

    #[test]
    fn clear_caches_and_capabilities_compile_across_features() {
        clear_model_caches();
        let plugin = VoicePlugin::new();
        assert_eq!(plugin.capabilities().len(), 5);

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
