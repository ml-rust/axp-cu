//! Multi-engine neural TTS support (Kokoro-82M, VITS/MMS-TTS, VoxCPM2).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axp_cu_core::{CuError, CuResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use voxr::tts::{SynthesizeOptions, TtsBundle, TtsError, Voice};

use crate::cache::SingleSlotCache;

/// Supported local neural TTS engine backends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TtsEngineKind {
    /// Automatic checkpoint detection from the model directory/file layout.
    #[default]
    Auto,
    /// Kokoro-82M (StyleTTS2-lite + misaki G2P, 24 kHz, 28 English voices).
    Kokoro,
    /// VITS / MMS-TTS single-speaker language checkpoints.
    Vits,
    /// VoxCPM2 zero-shot and reference-cloned speech synthesis.
    #[serde(rename = "voxcpm2", alias = "voxcpm")]
    VoxCpm2,
}

impl TtsEngineKind {
    /// Stable lowercase identifier for serialization and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Kokoro => "kokoro",
            Self::Vits => "vits",
            Self::VoxCpm2 => "voxcpm2",
        }
    }
}

/// Metadata describing a voice exposed by a loaded TTS model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsVoiceInfo {
    pub id: String,
    pub language: String,
    pub display_name: String,
}

impl From<&Voice> for TtsVoiceInfo {
    fn from(voice: &Voice) -> Self {
        Self {
            id: voice.id.clone(),
            language: voice.lang.bcp47().to_string(),
            display_name: voice.display_name.clone(),
        }
    }
}

const fn default_tts_speed() -> f32 {
    1.0
}

/// Options controlling a TTS synthesis call.
///
/// Note on engine constraints:
/// - Per-call RNG seeding is not exposed by `voxr::tts::TtsBundle` in v0.16.0;
///   each engine uses its default/load-time RNG behavior.
/// - `VoxCpm2` has no duration-rate control and rejects `speed != 1.0` with
///   [`CuError::InvalidInput`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsSynthesizeOptions {
    /// Voice ID (e.g. `"af_heart"` for Kokoro, `"zlm"` for VITS, `"zero-shot"` or
    /// reference stem for VoxCPM2). When `None` or `"default"`, resolves the loaded
    /// engine's canonical default voice.
    #[serde(default)]
    pub voice: Option<String>,
    /// Playback-rate multiplier (`1.0` = natural pace; must be finite and in `(0.0, 4.0]`).
    #[serde(default = "default_tts_speed")]
    pub speed: f32,
    /// Engine selection (`Auto` detects from checkpoint files).
    #[serde(default)]
    pub engine: TtsEngineKind,
}

impl Default for TtsSynthesizeOptions {
    fn default() -> Self {
        Self {
            voice: None,
            speed: 1.0,
            engine: TtsEngineKind::Auto,
        }
    }
}

/// Result of in-memory TTS synthesis.
#[derive(Debug, Clone)]
pub struct TtsOutput {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub voice: String,
    pub engine: TtsEngineKind,
}

/// Summary returned after streaming TTS synthesis completes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtsStreamSummary {
    pub sample_rate: u32,
    pub num_samples: usize,
    pub num_chunks: usize,
    pub voice: String,
    pub engine: TtsEngineKind,
}

struct CachedTts {
    bundle: TtsBundle,
    engine: TtsEngineKind,
}

static TTS_CACHE: SingleSlotCache<CachedTts> = SingleSlotCache::new();

/// Clears the process-wide cached TTS model.
///
/// Dropping a resident `VoxCpm2Engine` joins its background worker thread, so
/// callers on async executors should run this from a blocking context when
/// VoxCPM2 may be loaded.
pub(crate) fn clear_tts_cache() {
    TTS_CACHE.clear();
}

/// Loaded handle to a cached neural TTS engine.
#[derive(Clone)]
pub struct TtsSynthesizer {
    cached: Arc<CachedTts>,
}

impl TtsSynthesizer {
    /// Loads (or retrieves from cache) a TTS model at `model_path`.
    pub fn load(model_path: &Path, engine: TtsEngineKind) -> CuResult<Self> {
        let cached = load_cached_tts(model_path, engine)?;
        Ok(Self { cached })
    }

    /// Async wrapper around [`Self::load`] executed on a blocking worker thread.
    pub async fn load_async(model_path: PathBuf, engine: TtsEngineKind) -> CuResult<Self> {
        tokio::task::spawn_blocking(move || Self::load(&model_path, engine))
            .await
            .map_err(|e| CuError::Backend(format!("tts load task failed: {e}")))?
    }

    /// Returns the resolved backend engine kind.
    #[must_use]
    pub fn engine(&self) -> TtsEngineKind {
        self.cached.engine
    }

    /// Returns the output waveform sample rate in Hz.
    #[must_use]
    pub fn sample_rate(&self) -> u32 {
        self.cached.bundle.sample_rate
    }

    /// Returns the voices exposed by the loaded model.
    #[must_use]
    pub fn voices(&self) -> Vec<TtsVoiceInfo> {
        self.cached
            .bundle
            .voices()
            .iter()
            .map(TtsVoiceInfo::from)
            .collect()
    }

    /// Synthesizes `text` into mono `f32` PCM samples.
    pub fn synthesize(&self, text: &str, opts: &TtsSynthesizeOptions) -> CuResult<TtsOutput> {
        validate_text(text)?;
        validate_speed(opts.speed)?;
        let voice = resolve_voice_id(
            &self.cached.bundle,
            self.cached.engine,
            opts.voice.as_deref(),
        )?;
        let samples = self
            .cached
            .bundle
            .synthesize(text, &voice, &SynthesizeOptions { speed: opts.speed })
            .map_err(map_tts_error)?;
        validate_finite_samples(&samples)?;
        Ok(TtsOutput {
            samples,
            sample_rate: self.cached.bundle.sample_rate,
            voice,
            engine: self.cached.engine,
        })
    }

    /// Async wrapper around [`Self::synthesize`] executed on a blocking worker thread.
    pub async fn synthesize_async(
        &self,
        text: String,
        opts: TtsSynthesizeOptions,
    ) -> CuResult<TtsOutput> {
        let synth = self.clone();
        tokio::task::spawn_blocking(move || synth.synthesize(&text, &opts))
            .await
            .map_err(|e| CuError::Backend(format!("tts synthesize task failed: {e}")))?
    }

    /// Synthesizes `text` and delivers mono `f32` PCM chunks to `sink`.
    ///
    /// Backpressure note: `VoxCpm2Engine::render_request_stream` uses an
    /// unbounded internal channel, so slow sinks do not throttle generation.
    /// Returning `Err` from `sink` cancels the render promptly and surfaces
    /// the sink error.
    pub fn synthesize_stream<F>(
        &self,
        text: &str,
        opts: &TtsSynthesizeOptions,
        mut sink: F,
    ) -> CuResult<TtsStreamSummary>
    where
        F: FnMut(&[f32]) -> CuResult<()>,
    {
        validate_text(text)?;
        validate_speed(opts.speed)?;
        let voice = resolve_voice_id(
            &self.cached.bundle,
            self.cached.engine,
            opts.voice.as_deref(),
        )?;
        let mut num_samples = 0usize;
        let mut num_chunks = 0usize;
        let mut sink_err: Option<CuError> = None;

        let res = self.cached.bundle.synthesize_stream(
            text,
            &voice,
            &SynthesizeOptions { speed: opts.speed },
            &mut |chunk| {
                if let Err(err) = validate_finite_samples(chunk) {
                    let reason = err.to_string();
                    sink_err = Some(err);
                    return Err(voxr::Error::ModelError { reason });
                }
                if let Err(err) = sink(chunk) {
                    let reason = err.to_string();
                    sink_err = Some(err);
                    return Err(voxr::Error::ModelError { reason });
                }
                num_samples = num_samples.saturating_add(chunk.len());
                num_chunks = num_chunks.saturating_add(1);
                Ok(())
            },
        );

        if let Some(err) = sink_err {
            return Err(err);
        }
        res.map_err(map_tts_error)?;

        Ok(TtsStreamSummary {
            sample_rate: self.cached.bundle.sample_rate,
            num_samples,
            num_chunks,
            voice,
            engine: self.cached.engine,
        })
    }
}

/// Synthesizes `text` using the process-wide cached TTS model at `model_path`.
pub fn synthesize_pcm_f32(
    model_path: &Path,
    text: &str,
    opts: &TtsSynthesizeOptions,
) -> CuResult<TtsOutput> {
    let synth = TtsSynthesizer::load(model_path, opts.engine)?;
    synth.synthesize(text, opts)
}

/// Async wrapper around [`synthesize_pcm_f32`] executed on a blocking worker thread.
pub async fn synthesize_pcm_f32_async(
    model_path: PathBuf,
    text: String,
    opts: TtsSynthesizeOptions,
) -> CuResult<TtsOutput> {
    tokio::task::spawn_blocking(move || synthesize_pcm_f32(&model_path, &text, &opts))
        .await
        .map_err(|e| CuError::Backend(format!("tts synthesize task failed: {e}")))?
}

/// Streams synthesized PCM chunks using the process-wide cached TTS model.
pub fn synthesize_stream<F>(
    model_path: &Path,
    text: &str,
    opts: &TtsSynthesizeOptions,
    sink: F,
) -> CuResult<TtsStreamSummary>
where
    F: FnMut(&[f32]) -> CuResult<()>,
{
    let synth = TtsSynthesizer::load(model_path, opts.engine)?;
    synth.synthesize_stream(text, opts, sink)
}

/// Lists the voices exposed by the TTS model at `model_path`.
pub fn list_tts_voices(model_path: &Path, engine: TtsEngineKind) -> CuResult<Vec<TtsVoiceInfo>> {
    let synth = TtsSynthesizer::load(model_path, engine)?;
    Ok(synth.voices())
}

fn load_cached_tts(model_path: &Path, requested: TtsEngineKind) -> CuResult<Arc<CachedTts>> {
    if requested == TtsEngineKind::Auto
        && let Some(hit) = TTS_CACHE.get_fast_raw(model_path)
    {
        return Ok(hit);
    }

    let target_engine = resolve_tts_engine(model_path, requested)?;
    TTS_CACHE.get_or_load_if(
        model_path,
        |cached| cached.engine == target_engine,
        |p| load_tts_engine(p, target_engine),
    )
}

fn validate_text(text: &str) -> CuResult<()> {
    if text.trim().is_empty() {
        return Err(CuError::InvalidInput(
            "synthesis text must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn validate_speed(speed: f32) -> CuResult<()> {
    if !speed.is_finite() || speed <= 0.0 || speed > 4.0 {
        return Err(CuError::InvalidInput(format!(
            "invalid 'speed' ({speed}): must be finite and in (0.0, 4.0]"
        )));
    }
    Ok(())
}

fn validate_finite_samples(samples: &[f32]) -> CuResult<()> {
    if samples.iter().any(|s| !s.is_finite()) {
        return Err(CuError::Backend(
            "tts engine produced non-finite PCM sample (NaN or Inf)".to_string(),
        ));
    }
    Ok(())
}

/// Resolves the canonical engine kind for `model_path` and checks that its
/// Cargo feature is enabled.
pub(crate) fn resolve_tts_engine(
    model_path: &Path,
    requested: TtsEngineKind,
) -> CuResult<TtsEngineKind> {
    if !model_path.exists() {
        return Err(CuError::InvalidInput(format!(
            "TTS model path does not exist: {}",
            model_path.display()
        )));
    }

    let resolved = match requested {
        TtsEngineKind::Auto => detect_tts_engine(model_path)?,
        explicit => explicit,
    };

    ensure_engine_feature(resolved)?;
    Ok(resolved)
}

fn detect_tts_engine(model_path: &Path) -> CuResult<TtsEngineKind> {
    if model_path.is_file() {
        let ext = model_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        if ext.eq_ignore_ascii_case("gguf") || ext.eq_ignore_ascii_case("tcf") {
            return Ok(TtsEngineKind::VoxCpm2);
        }
        return Err(CuError::InvalidInput(
            "unsupported TTS model file; expected a model directory or a VoxCPM2 .gguf/.tcf file"
                .to_string(),
        ));
    }

    if model_path.is_dir() {
        let config_path = model_path.join("config.json");
        if config_path.is_file() {
            let raw = std::fs::read_to_string(&config_path).map_err(|e| {
                CuError::InvalidInput(format!(
                    "failed to read TTS config.json at {}: {e}",
                    config_path.display()
                ))
            })?;
            let json = serde_json::from_str::<Value>(&raw).map_err(|e| {
                CuError::InvalidInput(format!(
                    "invalid TTS config.json at {}: {e}",
                    config_path.display()
                ))
            })?;
            if let Some(kind) = detect_from_config_json(&json) {
                return Ok(kind);
            }
        }

        let has_audiovae = model_path.join("audiovae.safetensors").is_file()
            || model_path.join("audiovae.pth").is_file();
        if has_audiovae && model_path.join("tokenizer.json").is_file() {
            return Ok(TtsEngineKind::VoxCpm2);
        }

        if model_path.join("vocab.json").is_file() || model_path.join("g2p").join("tagger").is_dir()
        {
            return Ok(TtsEngineKind::Kokoro);
        }

        return Err(CuError::InvalidInput(format!(
            "unrecognized TTS checkpoint directory layout: {}",
            model_path.display()
        )));
    }

    Err(CuError::InvalidInput(format!(
        "unsupported TTS model path: {}",
        model_path.display()
    )))
}

fn detect_from_config_json(json: &Value) -> Option<TtsEngineKind> {
    let model_type = json.get("model_type").and_then(Value::as_str);
    if model_type == Some("vits") {
        return Some(TtsEngineKind::Vits);
    }
    if model_type == Some("voxcpm2")
        || json.get("lm_config").is_some_and(Value::is_object)
        || (json.get("patch_size").is_some() && json.get("feat_dim").is_some())
    {
        return Some(TtsEngineKind::VoxCpm2);
    }
    if json.get("plbert").is_some_and(Value::is_object)
        || json.get("istftnet").is_some_and(Value::is_object)
        || json.get("vocab").is_some_and(Value::is_object)
    {
        return Some(TtsEngineKind::Kokoro);
    }
    None
}

fn ensure_engine_feature(engine: TtsEngineKind) -> CuResult<()> {
    match engine {
        TtsEngineKind::Auto => Ok(()),
        TtsEngineKind::Vits => {
            #[cfg(feature = "tts")]
            {
                Ok(())
            }
            #[cfg(not(feature = "tts"))]
            {
                Err(CuError::Unsupported(
                    "VITS TTS engine requires the 'tts' Cargo feature".to_string(),
                ))
            }
        }
        TtsEngineKind::Kokoro => {
            #[cfg(feature = "kokoro")]
            {
                Ok(())
            }
            #[cfg(not(feature = "kokoro"))]
            {
                Err(CuError::Unsupported(
                    "Kokoro TTS engine requires the 'kokoro' Cargo feature".to_string(),
                ))
            }
        }
        TtsEngineKind::VoxCpm2 => {
            #[cfg(feature = "voxcpm")]
            {
                Ok(())
            }
            #[cfg(not(feature = "voxcpm"))]
            {
                Err(CuError::Unsupported(
                    "VoxCPM2 TTS engine requires the 'voxcpm' Cargo feature".to_string(),
                ))
            }
        }
    }
}

fn load_tts_engine(model_path: &Path, engine: TtsEngineKind) -> CuResult<CachedTts> {
    let bundle = match engine {
        TtsEngineKind::Auto => {
            return Err(CuError::InvalidInput(
                "unresolved TTS engine 'auto'".to_string(),
            ));
        }
        TtsEngineKind::Vits => load_vits_bundle(model_path)?,
        TtsEngineKind::Kokoro => load_kokoro_bundle(model_path)?,
        TtsEngineKind::VoxCpm2 => load_voxcpm_bundle(model_path)?,
    };
    Ok(CachedTts { bundle, engine })
}

#[cfg(feature = "tts")]
fn load_vits_bundle(dir: &Path) -> CuResult<TtsBundle> {
    #[cfg(feature = "wgpu")]
    if let Some((device, _client)) = crate::runtime::try_wgpu_device()? {
        return voxr::tts::vits::load_vits_from_dir_on::<numr::runtime::wgpu::WgpuRuntime>(
            dir, &device,
        )
        .map_err(|e| CuError::Backend(format!("vits wgpu load failed: {e}")));
    }

    voxr::tts::vits::load_vits_from_dir(dir)
        .map_err(|e| CuError::Backend(format!("vits load failed: {e}")))
}

#[cfg(not(feature = "tts"))]
fn load_vits_bundle(_dir: &Path) -> CuResult<TtsBundle> {
    Err(CuError::Unsupported(
        "VITS TTS engine requires the 'tts' Cargo feature".to_string(),
    ))
}

#[cfg(feature = "kokoro")]
fn load_kokoro_bundle(dir: &Path) -> CuResult<TtsBundle> {
    use voxr::tts::TtsEngine as _;

    #[cfg(feature = "wgpu")]
    if let Some((device, _client)) = crate::runtime::try_wgpu_device()? {
        let engine = voxr::kokoro::KokoroEngine::<numr::runtime::wgpu::WgpuRuntime>::from_dir_on(
            dir, None, &device,
        )
        .map_err(|e| CuError::Backend(format!("kokoro wgpu load failed: {e}")))?;
        let voices = engine.voices();
        let sample_rate = engine.sample_rate();
        return Ok(TtsBundle::scaffolding(voices, sample_rate).with_engine(Arc::new(engine)));
    }

    let engine = voxr::kokoro::KokoroEngine::<numr::runtime::cpu::CpuRuntime>::from_dir(dir, None)
        .map_err(|e| CuError::Backend(format!("kokoro load failed: {e}")))?;
    let voices = engine.voices();
    let sample_rate = engine.sample_rate();
    Ok(TtsBundle::scaffolding(voices, sample_rate).with_engine(Arc::new(engine)))
}

#[cfg(not(feature = "kokoro"))]
fn load_kokoro_bundle(_dir: &Path) -> CuResult<TtsBundle> {
    Err(CuError::Unsupported(
        "Kokoro TTS engine requires the 'kokoro' Cargo feature".to_string(),
    ))
}

#[cfg(any(feature = "voxcpm", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedVoxCpmPaths {
    is_file: bool,
    ext: Option<String>,
    config: Option<PathBuf>,
    audiovae: Option<PathBuf>,
    voices_dir: Option<PathBuf>,
}

#[cfg(any(feature = "voxcpm", test))]
fn resolve_voxcpm_paths(model_path: &Path) -> CuResult<ResolvedVoxCpmPaths> {
    let is_file = model_path.is_file();
    let parent = if is_file {
        model_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
    } else {
        model_path
    };

    let audiovae_st = parent.join("audiovae.safetensors");
    let audiovae_pth = parent.join("audiovae.pth");
    let audiovae = if audiovae_st.is_file() {
        Some(audiovae_st)
    } else if audiovae_pth.is_file() {
        Some(audiovae_pth)
    } else {
        None
    };

    let voices_candidate = parent.join("voices");
    let voices_dir = voices_candidate.is_dir().then_some(voices_candidate);

    let config_candidate = parent.join("config.json");
    let config = config_candidate.is_file().then_some(config_candidate);

    let ext = model_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);

    if is_file {
        match ext.as_deref() {
            Some("tcf") => {
                if config.is_none() {
                    return Err(CuError::InvalidInput(format!(
                        "VoxCPM2 .tcf model requires a sibling config.json next to {}",
                        model_path.display()
                    )));
                }
            }
            Some("gguf") => {}
            _ => {
                return Err(CuError::InvalidInput(format!(
                    "unsupported VoxCPM2 model file: {}",
                    model_path.display()
                )));
            }
        }
    } else if audiovae.is_none() {
        return Err(CuError::InvalidInput(format!(
            "VoxCPM2 checkpoint directory requires audiovae.safetensors or audiovae.pth in {}",
            model_path.display()
        )));
    }

    Ok(ResolvedVoxCpmPaths {
        is_file,
        ext,
        config,
        audiovae,
        voices_dir,
    })
}

#[cfg(feature = "voxcpm")]
fn load_voxcpm_bundle(model_path: &Path) -> CuResult<TtsBundle> {
    use std::time::Duration;

    use boostr::model::audio::voxcpm::VoxCpm2Weights;
    #[cfg(feature = "wgpu")]
    use numr::dtype::DType;
    use numr::runtime::Runtime as _;
    use voxr::tts::TtsEngine as _;
    use voxr::voxcpm::{VoxCpm2Engine, VoxCpm2LoadOptions, VoxCpm2SynthOptions};

    let resolved = resolve_voxcpm_paths(model_path)?;
    let weights = if resolved.is_file {
        match resolved.ext.as_deref() {
            Some("tcf") => VoxCpm2Weights::Tcf {
                path: model_path.to_path_buf(),
                config: resolved.config.ok_or_else(|| {
                    CuError::InvalidInput("missing sibling config.json for .tcf".to_string())
                })?,
            },
            _ => VoxCpm2Weights::Gguf {
                path: model_path.to_path_buf(),
                config: resolved.config,
            },
        }
    } else {
        VoxCpm2Weights::Checkpoint(model_path.to_path_buf())
    };

    let synth = VoxCpm2SynthOptions {
        batch_window: Duration::ZERO,
        max_batch: 1,
        continuous_batching: false,
        ..Default::default()
    };

    #[cfg(feature = "wgpu")]
    if let Some((device, client)) = crate::runtime::try_wgpu_device()? {
        let opts = VoxCpm2LoadOptions {
            dtype: Some(DType::F32),
            synth,
            ..Default::default()
        };
        let engine = VoxCpm2Engine::<numr::runtime::wgpu::WgpuRuntime>::load(
            &weights,
            resolved.audiovae.as_deref(),
            resolved.voices_dir.as_deref(),
            &device,
            Arc::new(client),
            opts,
        )
        .map_err(|e| CuError::Backend(format!("voxcpm2 wgpu load failed: {e}")))?;
        let voices = engine.voices();
        let sample_rate = engine.sample_rate();
        return Ok(TtsBundle::scaffolding(voices, sample_rate).with_engine(Arc::new(engine)));
    }

    let device = numr::runtime::cpu::CpuDevice::new();
    let client = Arc::new(numr::runtime::cpu::CpuRuntime::default_client(&device));
    let opts = VoxCpm2LoadOptions {
        synth,
        ..Default::default()
    };
    let engine = VoxCpm2Engine::<numr::runtime::cpu::CpuRuntime>::load(
        &weights,
        resolved.audiovae.as_deref(),
        resolved.voices_dir.as_deref(),
        &device,
        client,
        opts,
    )
    .map_err(|e| CuError::Backend(format!("voxcpm2 load failed: {e}")))?;
    let voices = engine.voices();
    let sample_rate = engine.sample_rate();
    Ok(TtsBundle::scaffolding(voices, sample_rate).with_engine(Arc::new(engine)))
}

#[cfg(not(feature = "voxcpm"))]
fn load_voxcpm_bundle(_model_path: &Path) -> CuResult<TtsBundle> {
    Err(CuError::Unsupported(
        "VoxCPM2 TTS engine requires the 'voxcpm' Cargo feature".to_string(),
    ))
}

/// Resolves `None`, `""`, or `"default"` to the loaded engine's canonical default voice.
fn resolve_voice_id(
    bundle: &TtsBundle,
    engine: TtsEngineKind,
    requested: Option<&str>,
) -> CuResult<String> {
    let trimmed = requested.map(str::trim).filter(|s| !s.is_empty());
    match trimmed {
        Some(v) if v != "default" => Ok(v.to_string()),
        _ => match engine {
            TtsEngineKind::Kokoro => {
                if bundle.voices().iter().any(|v| v.id == "af_heart") {
                    Ok("af_heart".to_string())
                } else {
                    bundle
                        .voices()
                        .first()
                        .map(|v| v.id.clone())
                        .ok_or_else(|| {
                            CuError::Backend("Kokoro model exposes no voices".to_string())
                        })
                }
            }
            TtsEngineKind::Vits => bundle
                .voices()
                .first()
                .map(|v| v.id.clone())
                .ok_or_else(|| CuError::Backend("VITS model exposes no voices".to_string())),
            TtsEngineKind::VoxCpm2 => {
                #[cfg(feature = "voxcpm")]
                {
                    Ok(voxr::voxcpm::ZERO_SHOT_VOICE_ID.to_string())
                }
                #[cfg(not(feature = "voxcpm"))]
                {
                    Ok("zero-shot".to_string())
                }
            }
            TtsEngineKind::Auto => Err(CuError::InvalidInput(
                "unresolved TTS engine 'auto'".to_string(),
            )),
        },
    }
}

fn map_tts_error(err: TtsError) -> CuError {
    match err {
        TtsError::UnknownVoice(v) => CuError::InvalidInput(format!("unknown voice '{v}'")),
        TtsError::InvalidRequest(msg) => CuError::InvalidInput(msg),
        TtsError::NotImplemented => {
            CuError::Unsupported("TTS bundle has no synthesis engine attached".to_string())
        }
        TtsError::Load(msg) | TtsError::Engine(msg) => CuError::Backend(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("axp_cu_tts_test_{label}_{nanos}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn detect_single_file_gguf_and_tcf() {
        let dir = unique_temp_dir("single_file");
        let gguf = dir.join("model.gguf");
        let tcf = dir.join("model.tcf");
        let bin = dir.join("model.bin");
        std::fs::write(&gguf, b"").unwrap();
        std::fs::write(&tcf, b"").unwrap();
        std::fs::write(&bin, b"").unwrap();

        assert_eq!(detect_tts_engine(&gguf).unwrap(), TtsEngineKind::VoxCpm2);
        assert_eq!(detect_tts_engine(&tcf).unwrap(), TtsEngineKind::VoxCpm2);
        assert!(matches!(
            detect_tts_engine(&bin),
            Err(CuError::InvalidInput(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_dir_from_config_json_and_fallthrough() {
        let dir = unique_temp_dir("dirs");

        let vits = dir.join("vits");
        std::fs::create_dir_all(&vits).unwrap();
        std::fs::write(vits.join("config.json"), r#"{"model_type":"vits"}"#).unwrap();
        assert_eq!(detect_tts_engine(&vits).unwrap(), TtsEngineKind::Vits);

        let vox_mt = dir.join("vox_mt");
        std::fs::create_dir_all(&vox_mt).unwrap();
        std::fs::write(vox_mt.join("config.json"), r#"{"model_type":"voxcpm2"}"#).unwrap();
        assert_eq!(detect_tts_engine(&vox_mt).unwrap(), TtsEngineKind::VoxCpm2);

        let vox_no_mt = dir.join("vox_no_mt");
        std::fs::create_dir_all(&vox_no_mt).unwrap();
        std::fs::write(
            vox_no_mt.join("config.json"),
            r#"{"patch_size":4,"feat_dim":64}"#,
        )
        .unwrap();
        assert_eq!(
            detect_tts_engine(&vox_no_mt).unwrap(),
            TtsEngineKind::VoxCpm2
        );

        let kokoro_cfg = dir.join("kokoro_cfg");
        std::fs::create_dir_all(&kokoro_cfg).unwrap();
        std::fs::write(kokoro_cfg.join("config.json"), r#"{"plbert":{}}"#).unwrap();
        assert_eq!(
            detect_tts_engine(&kokoro_cfg).unwrap(),
            TtsEngineKind::Kokoro
        );

        let vox_layout = dir.join("vox_layout");
        std::fs::create_dir_all(&vox_layout).unwrap();
        std::fs::write(vox_layout.join("config.json"), r#"{}"#).unwrap();
        std::fs::write(vox_layout.join("audiovae.safetensors"), b"").unwrap();
        std::fs::write(vox_layout.join("tokenizer.json"), b"{}").unwrap();
        assert_eq!(
            detect_tts_engine(&vox_layout).unwrap(),
            TtsEngineKind::VoxCpm2
        );

        let kokoro_layout = dir.join("kokoro_layout");
        std::fs::create_dir_all(kokoro_layout.join("g2p").join("tagger")).unwrap();
        assert_eq!(
            detect_tts_engine(&kokoro_layout).unwrap(),
            TtsEngineKind::Kokoro
        );

        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(matches!(
            detect_tts_engine(&empty),
            Err(CuError::InvalidInput(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_voxcpm_paths_validates_required_siblings() {
        let dir = unique_temp_dir("voxcpm_paths");

        let tcf = dir.join("model.tcf");
        std::fs::write(&tcf, b"").unwrap();
        assert!(matches!(
            resolve_voxcpm_paths(&tcf),
            Err(CuError::InvalidInput(_))
        ));

        std::fs::write(dir.join("config.json"), "{}").unwrap();
        let resolved_tcf = resolve_voxcpm_paths(&tcf).unwrap();
        assert!(resolved_tcf.is_file);
        assert!(resolved_tcf.config.is_some());

        let ckpt = dir.join("ckpt");
        std::fs::create_dir_all(&ckpt).unwrap();
        assert!(matches!(
            resolve_voxcpm_paths(&ckpt),
            Err(CuError::InvalidInput(_))
        ));

        std::fs::write(ckpt.join("audiovae.pth"), b"").unwrap();
        let resolved_ckpt = resolve_voxcpm_paths(&ckpt).unwrap();
        assert!(!resolved_ckpt.is_file);
        assert!(resolved_ckpt.audiovae.is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_voice_id_fixes_vits_default_and_handles_engines() {
        let vits_bundle =
            TtsBundle::scaffolding(vec![Voice::new("zlm", voxr::lang::Lang::Ms, "zlm")], 16_000);
        assert_eq!(
            resolve_voice_id(&vits_bundle, TtsEngineKind::Vits, None).unwrap(),
            "zlm"
        );
        assert_eq!(
            resolve_voice_id(&vits_bundle, TtsEngineKind::Vits, Some("default")).unwrap(),
            "zlm"
        );
        assert_eq!(
            resolve_voice_id(&vits_bundle, TtsEngineKind::Vits, Some("eng")).unwrap(),
            "eng"
        );

        let kokoro_bundle = TtsBundle::scaffolding(
            vec![
                Voice::new("am_adam", voxr::lang::Lang::EnUs, "Adam"),
                Voice::new("af_heart", voxr::lang::Lang::EnUs, "Heart"),
            ],
            24_000,
        );
        assert_eq!(
            resolve_voice_id(&kokoro_bundle, TtsEngineKind::Kokoro, None).unwrap(),
            "af_heart"
        );

        let vox_bundle = TtsBundle::scaffolding(vec![], 48_000);
        assert_eq!(
            resolve_voice_id(&vox_bundle, TtsEngineKind::VoxCpm2, Some("default")).unwrap(),
            "zero-shot"
        );
    }

    #[test]
    fn map_tts_error_maps_variants_accurately() {
        assert!(matches!(
            map_tts_error(TtsError::UnknownVoice("x".into())),
            CuError::InvalidInput(_)
        ));
        assert!(matches!(
            map_tts_error(TtsError::InvalidRequest("bad speed".into())),
            CuError::InvalidInput(_)
        ));
        assert!(matches!(
            map_tts_error(TtsError::NotImplemented),
            CuError::Unsupported(_)
        ));
        assert!(matches!(
            map_tts_error(TtsError::Load("io".into())),
            CuError::Backend(_)
        ));
        assert!(matches!(
            map_tts_error(TtsError::Engine("boom".into())),
            CuError::Backend(_)
        ));
    }

    #[test]
    fn validates_text_speed_and_finite_samples() {
        assert!(validate_text("   ").is_err());
        assert!(validate_text("hello").is_ok());

        assert!(validate_speed(0.0).is_err());
        assert!(validate_speed(-1.0).is_err());
        assert!(validate_speed(4.1).is_err());
        assert!(validate_speed(f32::NAN).is_err());
        assert!(validate_speed(1.0).is_ok());
        assert!(validate_speed(4.0).is_ok());

        assert!(validate_finite_samples(&[0.0, 0.5, -0.5]).is_ok());
        assert!(validate_finite_samples(&[0.0, f32::NAN]).is_err());
        assert!(validate_finite_samples(&[f32::INFINITY]).is_err());
    }

    #[test]
    fn voxcpm2_engine_kind_serde_round_trip() {
        let json = serde_json::to_string(&TtsEngineKind::VoxCpm2).expect("serialize");
        assert_eq!(json, "\"voxcpm2\"");
        let from_canonical: TtsEngineKind =
            serde_json::from_str("\"voxcpm2\"").expect("parse voxcpm2");
        assert_eq!(from_canonical, TtsEngineKind::VoxCpm2);
        let from_alias: TtsEngineKind = serde_json::from_str("\"voxcpm\"").expect("parse voxcpm");
        assert_eq!(from_alias, TtsEngineKind::VoxCpm2);
    }

    #[test]
    fn detect_tts_engine_rejects_malformed_config_json() {
        let dir =
            std::env::temp_dir().join(format!("axp-cu-tts-bad-config-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(dir.join("config.json"), "{ not valid json").expect("write config.json");
        std::fs::write(dir.join("vocab.json"), "{}").expect("write vocab.json");

        let err = detect_tts_engine(&dir).expect_err("expected InvalidInput");
        assert!(matches!(err, CuError::InvalidInput(_)), "got: {err:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
