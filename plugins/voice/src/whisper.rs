//! Whisper STT runtime caching and constrained language detection.

use std::path::{Path, PathBuf};

use axp_cu_core::{CuError, CuResult};
use numr::dtype::DType;
use numr::runtime::Runtime;
use serde::{Deserialize, Serialize};
use voxr::whisper::{TranscribeOptions, WhisperBundle, WhisperClient};

use crate::cache::SingleSlotCache;

/// Options controlling in-memory Whisper PCM transcription.
#[derive(Debug, Clone, Default)]
pub struct TranscribePcmOptions<'a> {
    /// Force a single lowercase Whisper ISO language code (e.g. `"en"`, `"ms"`, `"zh"`).
    /// Takes precedence over `allowed_languages`.
    pub language: Option<&'a str>,
    /// Ranked lowercase Whisper ISO language codes to constrain automatic language detection
    /// (index 0 = primary). Empty = unconstrained (all languages supported by the checkpoint).
    /// Ignored on English-only checkpoints or when `language` is `Some`.
    /// If the deduplicated list has length 1, pins directly to that language without
    /// running detection.
    pub allowed_languages: &'a [&'a str],
    /// Additive logit bias applied to `allowed_languages[0]` (primary language) during
    /// constrained detection so accented primary speech is not flipped to a secondary
    /// language on a close tie. Must be finite. Default: `0.0`.
    pub primary_language_bias: f32,
}

/// Output of an in-memory Whisper PCM transcription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscribePcmOutput {
    /// Decoded transcript text with special and timestamp tokens stripped.
    pub text: String,
    /// Canonical lowercase Whisper language code used for decoding (forced or detected),
    /// or `None` for English-only checkpoints.
    pub detected_language: Option<String>,
}

enum CachedWhisperRuntime {
    #[cfg(feature = "wgpu")]
    Wgpu {
        client: numr::runtime::wgpu::WgpuClient,
        bundle: WhisperBundle<numr::runtime::wgpu::WgpuRuntime>,
    },
    Cpu {
        client: numr::runtime::cpu::CpuClient,
        bundle: WhisperBundle<numr::runtime::cpu::CpuRuntime>,
    },
}

static WHISPER_CACHE: SingleSlotCache<CachedWhisperRuntime> = SingleSlotCache::new();

pub(crate) fn clear_whisper_cache() {
    WHISPER_CACHE.clear();
}

fn load_cached_whisper(model_path: &Path) -> CuResult<CachedWhisperRuntime> {
    use numr::runtime::Runtime as _;

    #[cfg(feature = "wgpu")]
    if let Some((device, client)) = crate::runtime::try_wgpu_device()? {
        let bundle = if model_path.is_file() {
            WhisperBundle::<numr::runtime::wgpu::WgpuRuntime>::from_gguf(model_path, &device)
                .map_err(|e| CuError::Backend(format!("whisper gguf load failed: {e}")))?
        } else {
            WhisperBundle::<numr::runtime::wgpu::WgpuRuntime>::from_dir_with_dtype(
                model_path,
                &device,
                &client,
                DType::F32,
            )
            .map_err(|e| CuError::Backend(format!("whisper dir load failed: {e}")))?
        };
        return Ok(CachedWhisperRuntime::Wgpu { client, bundle });
    }

    let device = numr::runtime::cpu::CpuDevice::new();
    let client = numr::runtime::cpu::CpuRuntime::default_client(&device);
    let bundle = if model_path.is_file() {
        WhisperBundle::<numr::runtime::cpu::CpuRuntime>::from_gguf(model_path, &device)
            .map_err(|e| CuError::Backend(format!("whisper gguf load failed: {e}")))?
    } else {
        WhisperBundle::<numr::runtime::cpu::CpuRuntime>::from_dir(model_path, &device)
            .map_err(|e| CuError::Backend(format!("whisper dir load failed: {e}")))?
    };
    Ok(CachedWhisperRuntime::Cpu { client, bundle })
}

fn map_voxr_error(context: &str, err: voxr::Error) -> CuError {
    match err {
        voxr::Error::InvalidArgument { .. } => CuError::InvalidInput(format!("{context}: {err}")),
        other => CuError::Backend(format!("{context}: {other}")),
    }
}

/// Runs transcription on a loaded [`WhisperBundle`] by delegating constrained language
/// detection and primary-language bias directly to `voxr::whisper::WhisperBundle::transcribe`.
pub(crate) fn transcribe_bundle<R, C>(
    bundle: &WhisperBundle<R>,
    client: &C,
    samples: &[f32],
    sample_rate: usize,
    options: &TranscribePcmOptions<'_>,
) -> CuResult<TranscribePcmOutput>
where
    R: Runtime<DType = DType>,
    C: WhisperClient<R>,
    R::Client: WhisperClient<R>,
{
    if !options.primary_language_bias.is_finite() {
        return Err(CuError::InvalidInput(
            "primary_language_bias must be finite".to_string(),
        ));
    }

    let forced_language = match options.language {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(CuError::InvalidInput(
                    "language must not be empty".to_string(),
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    let mut trimmed_allowed: Vec<&str> = Vec::with_capacity(options.allowed_languages.len());
    for raw in options.allowed_languages {
        let code = raw.trim();
        if code.is_empty() {
            return Err(CuError::InvalidInput(
                "allowed_languages entries must be non-empty Whisper language codes".to_string(),
            ));
        }
        trimmed_allowed.push(code);
    }

    let voxr_opts = TranscribeOptions {
        language: forced_language,
        allowed_languages: (!trimmed_allowed.is_empty()).then_some(trimmed_allowed.as_slice()),
        primary_language_bias: options.primary_language_bias,
        ..Default::default()
    };

    let transcription = bundle
        .transcribe(client, samples, sample_rate, &voxr_opts)
        .map_err(|e| map_voxr_error("whisper transcribe failed", e))?;

    Ok(TranscribePcmOutput {
        text: transcription.text,
        detected_language: transcription.language.map(str::to_string),
    })
}

/// Transcribes in-memory mono PCM `f32` samples with language constraints and primary-language
/// prior bias using the cached Whisper runtime.
pub fn transcribe_pcm_f32_with_options(
    model_path: &Path,
    samples: &[f32],
    sample_rate: usize,
    options: &TranscribePcmOptions<'_>,
) -> CuResult<TranscribePcmOutput> {
    if !options.primary_language_bias.is_finite() {
        return Err(CuError::InvalidInput(
            "primary_language_bias must be finite".to_string(),
        ));
    }
    let cached = WHISPER_CACHE.get_or_load(model_path, load_cached_whisper)?;
    match cached.as_ref() {
        #[cfg(feature = "wgpu")]
        CachedWhisperRuntime::Wgpu { client, bundle } => {
            transcribe_bundle(bundle, client, samples, sample_rate, options)
        }
        CachedWhisperRuntime::Cpu { client, bundle } => {
            transcribe_bundle(bundle, client, samples, sample_rate, options)
        }
    }
}

/// Async wrapper around [`transcribe_pcm_f32_with_options`] executed on a blocking worker thread.
pub async fn transcribe_pcm_f32_with_options_async(
    model_path: PathBuf,
    samples: Vec<f32>,
    sample_rate: usize,
    language: Option<String>,
    allowed_languages: Vec<String>,
    primary_language_bias: f32,
) -> CuResult<TranscribePcmOutput> {
    tokio::task::spawn_blocking(move || {
        let allowed_refs: Vec<&str> = allowed_languages.iter().map(String::as_str).collect();
        let options = TranscribePcmOptions {
            language: language.as_deref(),
            allowed_languages: &allowed_refs,
            primary_language_bias,
        };
        transcribe_pcm_f32_with_options(&model_path, &samples, sample_rate, &options)
    })
    .await
    .map_err(|e| CuError::Backend(format!("whisper task failed: {e}")))?
}

/// Transcribes in-memory mono PCM `f32` samples using the cached Whisper runtime.
pub fn transcribe_pcm_f32(
    model_path: &Path,
    samples: &[f32],
    sample_rate: usize,
    language: Option<&str>,
) -> CuResult<String> {
    let options = TranscribePcmOptions {
        language,
        ..Default::default()
    };
    transcribe_pcm_f32_with_options(model_path, samples, sample_rate, &options).map(|out| out.text)
}

/// Async wrapper around [`transcribe_pcm_f32`] executed on a blocking worker thread.
pub async fn transcribe_pcm_f32_async(
    model_path: PathBuf,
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            clear_whisper_cache();
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn det_f32(n: usize, seed: u32) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let x = (i as u32).wrapping_add(seed).wrapping_mul(2_654_435_761);
                ((x >> 8) as f32 / u32::MAX as f32 - 0.5) * 0.2
            })
            .collect()
    }

    fn write_gguf_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u64).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    /// Writes a tiny F32 multilingual Whisper GGUF checkpoint (1 encoder layer,
    /// 1 decoder layer, hidden=4, heads=2, vocab=51865) for fast deterministic tests.
    fn write_synthetic_multilingual_whisper_gguf(dest: &Path) {
        const GGML_F32: u32 = 0;
        const GGUF_UINT32: u32 = 4;
        const GGUF_STRING: u32 = 8;

        let h = 4usize;
        let num_heads = 2u32;
        let vocab = 51_865usize;
        let mel_bins = 80usize;
        let max_src = 1500usize;
        let max_tgt = 448usize;

        let mut tensors: Vec<(String, Vec<u64>, u32, Vec<u8>)> = Vec::new();
        let mut push_f32 = |name: &str, row_major_shape: &[usize], data: &[f32]| {
            let mut gguf_dims: Vec<u64> = row_major_shape.iter().map(|&d| d as u64).collect();
            gguf_dims.reverse();
            let bytes: Vec<u8> = data.iter().flat_map(|v| v.to_le_bytes()).collect();
            tensors.push((name.to_string(), gguf_dims, GGML_F32, bytes));
        };

        push_f32(
            "encoder.conv1.weight",
            &[h, mel_bins, 3],
            &det_f32(h * mel_bins * 3, 1),
        );
        push_f32("encoder.conv1.bias", &[h], &det_f32(h, 2));
        push_f32("encoder.conv2.weight", &[h, h, 3], &det_f32(h * h * 3, 3));
        push_f32("encoder.conv2.bias", &[h], &det_f32(h, 4));
        push_f32(
            "encoder.positional_embedding",
            &[max_src, h],
            &det_f32(max_src * h, 5),
        );

        for (i, name) in ["attn.query", "attn.key", "attn.value", "attn.out"]
            .iter()
            .enumerate()
        {
            push_f32(
                &format!("encoder.blocks.0.{name}.weight"),
                &[h, h],
                &det_f32(h * h, 10 + i as u32),
            );
            if *name != "attn.key" {
                push_f32(
                    &format!("encoder.blocks.0.{name}.bias"),
                    &[h],
                    &det_f32(h, 20 + i as u32),
                );
            }
        }
        push_f32("encoder.blocks.0.attn_ln.weight", &[h], &vec![1.0; h]);
        push_f32("encoder.blocks.0.attn_ln.bias", &[h], &vec![0.0; h]);
        push_f32(
            "encoder.blocks.0.mlp.0.weight",
            &[4 * h, h],
            &det_f32(4 * h * h, 30),
        );
        push_f32("encoder.blocks.0.mlp.0.bias", &[4 * h], &det_f32(4 * h, 31));
        push_f32(
            "encoder.blocks.0.mlp.2.weight",
            &[h, 4 * h],
            &det_f32(h * 4 * h, 32),
        );
        push_f32("encoder.blocks.0.mlp.2.bias", &[h], &det_f32(h, 33));
        push_f32("encoder.blocks.0.mlp_ln.weight", &[h], &vec![1.0; h]);
        push_f32("encoder.blocks.0.mlp_ln.bias", &[h], &vec![0.0; h]);
        push_f32("encoder.ln_post.weight", &[h], &vec![1.0; h]);
        push_f32("encoder.ln_post.bias", &[h], &vec![0.0; h]);

        push_f32(
            "decoder.token_embedding.weight",
            &[vocab, h],
            &det_f32(vocab * h, 40),
        );
        push_f32(
            "decoder.positional_embedding",
            &[max_tgt, h],
            &det_f32(max_tgt * h, 41),
        );

        for (prefix, base_seed) in [("attn", 50u32), ("cross_attn", 70u32)] {
            for (i, name) in ["query", "key", "value", "out"].iter().enumerate() {
                push_f32(
                    &format!("decoder.blocks.0.{prefix}.{name}.weight"),
                    &[h, h],
                    &det_f32(h * h, base_seed + i as u32),
                );
                if *name != "key" {
                    push_f32(
                        &format!("decoder.blocks.0.{prefix}.{name}.bias"),
                        &[h],
                        &det_f32(h, base_seed + 10 + i as u32),
                    );
                }
            }
        }
        push_f32("decoder.blocks.0.attn_ln.weight", &[h], &vec![1.0; h]);
        push_f32("decoder.blocks.0.attn_ln.bias", &[h], &vec![0.0; h]);
        push_f32("decoder.blocks.0.cross_attn_ln.weight", &[h], &vec![1.0; h]);
        push_f32("decoder.blocks.0.cross_attn_ln.bias", &[h], &vec![0.0; h]);
        push_f32(
            "decoder.blocks.0.mlp.0.weight",
            &[4 * h, h],
            &det_f32(4 * h * h, 90),
        );
        push_f32("decoder.blocks.0.mlp.0.bias", &[4 * h], &det_f32(4 * h, 91));
        push_f32(
            "decoder.blocks.0.mlp.2.weight",
            &[h, 4 * h],
            &det_f32(h * 4 * h, 92),
        );
        push_f32("decoder.blocks.0.mlp.2.bias", &[h], &det_f32(h, 93));
        push_f32("decoder.blocks.0.mlp_ln.weight", &[h], &vec![1.0; h]);
        push_f32("decoder.blocks.0.mlp_ln.bias", &[h], &vec![0.0; h]);
        push_f32("decoder.ln.weight", &[h], &vec![1.0; h]);
        push_f32("decoder.ln.bias", &[h], &vec![0.0; h]);

        let kv: Vec<(&str, u32, Vec<u8>)> = vec![
            ("general.architecture", GGUF_STRING, {
                let mut b = Vec::new();
                write_gguf_str(&mut b, "whisper");
                b
            }),
            (
                "whisper.encoder.n_mels",
                GGUF_UINT32,
                (mel_bins as u32).to_le_bytes().to_vec(),
            ),
            (
                "whisper.encoder.n_audio_ctx",
                GGUF_UINT32,
                (max_src as u32).to_le_bytes().to_vec(),
            ),
            (
                "whisper.encoder.n_audio_state",
                GGUF_UINT32,
                (h as u32).to_le_bytes().to_vec(),
            ),
            (
                "whisper.attention.head_count",
                GGUF_UINT32,
                num_heads.to_le_bytes().to_vec(),
            ),
            (
                "whisper.encoder.attention.head_count",
                GGUF_UINT32,
                num_heads.to_le_bytes().to_vec(),
            ),
            (
                "whisper.encoder.n_audio_layer",
                GGUF_UINT32,
                1u32.to_le_bytes().to_vec(),
            ),
            (
                "whisper.decoder.n_text_ctx",
                GGUF_UINT32,
                (max_tgt as u32).to_le_bytes().to_vec(),
            ),
            (
                "whisper.decoder.n_text_state",
                GGUF_UINT32,
                (h as u32).to_le_bytes().to_vec(),
            ),
            (
                "whisper.decoder.attention.head_count",
                GGUF_UINT32,
                num_heads.to_le_bytes().to_vec(),
            ),
            (
                "whisper.decoder.n_text_layer",
                GGUF_UINT32,
                1u32.to_le_bytes().to_vec(),
            ),
            (
                "whisper.vocab_size",
                GGUF_UINT32,
                (vocab as u32).to_le_bytes().to_vec(),
            ),
        ];

        let mut buf = Vec::new();
        buf.extend_from_slice(b"GGUF");
        buf.extend_from_slice(&3u32.to_le_bytes());
        buf.extend_from_slice(&(tensors.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(kv.len() as u64).to_le_bytes());
        for (k, vtype, vbytes) in &kv {
            write_gguf_str(&mut buf, k);
            buf.extend_from_slice(&vtype.to_le_bytes());
            buf.extend_from_slice(vbytes);
        }

        let align = 32usize;
        let mut offset = 0usize;
        for (name, dims, dtype, bytes) in &tensors {
            write_gguf_str(&mut buf, name);
            buf.extend_from_slice(&(dims.len() as u32).to_le_bytes());
            for &d in dims {
                buf.extend_from_slice(&d.to_le_bytes());
            }
            buf.extend_from_slice(&dtype.to_le_bytes());
            buf.extend_from_slice(&(offset as u64).to_le_bytes());
            offset += bytes.len().div_ceil(align) * align;
        }
        let pad = (align - (buf.len() % align)) % align;
        buf.resize(buf.len() + pad, 0);
        for (_, _, _, bytes) in &tensors {
            buf.extend_from_slice(bytes);
            let p = (align - (bytes.len() % align)) % align;
            buf.resize(buf.len() + p, 0);
        }

        std::fs::write(dest, buf).expect("write synthetic whisper gguf");
    }

    #[tokio::test]
    async fn constrained_language_detection_and_bias_end_to_end() {
        use numr::runtime::cpu::{CpuDevice, CpuRuntime};

        let guard = TempDirGuard::new("axp_cu_voice_whisper_lang_test");
        let dir = &guard.0;
        let gguf = dir.join("tiny_multi.gguf");
        std::fs::write(dir.join("generation_config.json"), r#"{"max_length": 4}"#)
            .expect("write generation_config.json");
        write_synthetic_multilingual_whisper_gguf(&gguf);

        let device = CpuDevice::new();
        let client = CpuRuntime::default_client(&device);
        let bundle = WhisperBundle::<CpuRuntime>::from_gguf(&gguf, &device)
            .expect("load synthetic multilingual whisper gguf");
        let samples: Vec<f32> = (0..1600)
            .map(|i| ((i as f32) * 0.05).sin() * 0.25)
            .collect();

        // 1. Upstream boostr detect_language_logits returns exact candidate count and matches
        //    detect_language argmax.
        let mel = bundle.mel_frontend().compute(&samples).expect("mel");
        let num_frames = mel.len() / bundle.num_mel_bins;
        let mel_t = numr::tensor::Tensor::<CpuRuntime>::from_slice(
            &mel,
            &[1, bundle.num_mel_bins, num_frames],
            &device,
        )
        .expect("mel tensor");
        let encoded = bundle.model.encode(&client, &mel_t).expect("encode");
        let en_id = bundle.variant.language_token_id("en").unwrap();
        let ms_id = bundle.variant.language_token_id("ms").unwrap();
        let candidates = [en_id, ms_id];

        let logits = bundle
            .model
            .detect_language_logits(
                &client,
                &encoded,
                bundle.variant.sot_token_id(),
                &candidates,
            )
            .expect("boostr detect_language_logits");
        assert_eq!(logits.len(), 2);
        assert_eq!(logits[0].0, en_id);
        assert_eq!(logits[1].0, ms_id);

        let boostr_pick = bundle
            .model
            .detect_language(
                &client,
                &encoded,
                bundle.variant.sot_token_id(),
                &candidates,
            )
            .expect("boostr detect_language");
        let argmax_pick = if logits[1].1 > logits[0].1 {
            ms_id
        } else {
            en_id
        };
        assert_eq!(argmax_pick, boostr_pick);

        // 2. Single (or duplicate-single) allowed language pins directly without detection.
        let pinned = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "en"],
                primary_language_bias: 0.0,
            },
        )
        .expect("duplicate single allowed language");
        assert_eq!(pinned.detected_language.as_deref(), Some("en"));

        // 3. Two allowed languages (with trailing duplicate) stay strictly within {"en", "ms"}.
        let constrained = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "ms", "en"],
                primary_language_bias: 0.0,
            },
        )
        .expect("constrained allowed languages");
        assert!(
            matches!(constrained.detected_language.as_deref(), Some("en" | "ms")),
            "unexpected language: {:?}",
            constrained.detected_language
        );

        // 4. Positive/negative primary_language_bias decisively controls primary preference.
        let prefer_primary = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "ms"],
                primary_language_bias: 100.0,
            },
        )
        .expect("positive primary bias");
        assert_eq!(prefer_primary.detected_language.as_deref(), Some("en"));

        let prefer_secondary = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "ms"],
                primary_language_bias: -100.0,
            },
        )
        .expect("negative primary bias");
        assert_eq!(prefer_secondary.detected_language.as_deref(), Some("ms"));

        // 5. Explicit `language` takes precedence over `allowed_languages`.
        let forced = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: Some("ms"),
                allowed_languages: &["en"],
                primary_language_bias: 100.0,
            },
        )
        .expect("forced language");
        assert_eq!(forced.detected_language.as_deref(), Some("ms"));

        // 6. Unknown language code, zero sample rate, and >30s window return InvalidInput.
        let err = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "not-a-lang"],
                primary_language_bias: 0.0,
            },
        )
        .expect_err("unknown allowed language must fail");
        assert!(matches!(err, CuError::InvalidInput(_)), "got {err:?}");

        let zero_sr = transcribe_bundle(
            &bundle,
            &client,
            &samples,
            0,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "ms"],
                primary_language_bias: 0.0,
            },
        )
        .expect_err("sample_rate == 0 must fail");
        assert!(
            matches!(zero_sr, CuError::InvalidInput(_)),
            "got {zero_sr:?}"
        );

        let too_long = transcribe_bundle(
            &bundle,
            &client,
            &[0.0; 31],
            1,
            &TranscribePcmOptions {
                language: None,
                allowed_languages: &["en", "ms"],
                primary_language_bias: 0.0,
            },
        )
        .expect_err(">30s audio must fail");
        assert!(
            matches!(too_long, CuError::InvalidInput(_)),
            "got {too_long:?}"
        );

        // 7. Public `transcribe_pcm_f32_with_options` and `transcribe_pcm_f32` preserve parity.
        let via_options = transcribe_pcm_f32_with_options(
            &gguf,
            &samples,
            16_000,
            &TranscribePcmOptions {
                language: Some("en"),
                ..Default::default()
            },
        )
        .expect("transcribe_pcm_f32_with_options");
        let via_legacy =
            transcribe_pcm_f32(&gguf, &samples, 16_000, Some("en")).expect("transcribe_pcm_f32");
        assert_eq!(via_options.text, via_legacy);
        assert_eq!(via_options.detected_language.as_deref(), Some("en"));

        // 8. `voice_transcribe` JSON tool accepts allowed_languages + primary_language_bias
        //    and returns both `text` and `detected_language`.
        let wav_path = dir.join("probe.wav");
        let wav_bytes =
            voxr::wav::encode_wav_pcm16(&samples, 16_000).expect("encode synthetic wav");
        std::fs::write(&wav_path, wav_bytes).expect("write synthetic wav");
        let tool_out = crate::plugin::transcribe_audio_for_test(&serde_json::json!({
            "path": wav_path.to_string_lossy(),
            "model_dir": gguf.to_string_lossy(),
            "allowed_languages": ["en", "ms"],
            "primary_language_bias": 100.0
        }))
        .expect("voice_transcribe tool call");
        assert_eq!(tool_out["text"], via_options.text);
        assert_eq!(tool_out["detected_language"], "en");

        // 9. Async wrapper and serde round-trip work identically.
        let async_out = transcribe_pcm_f32_with_options_async(
            gguf.clone(),
            samples.clone(),
            16_000,
            None,
            vec!["en".to_string(), "ms".to_string()],
            100.0,
        )
        .await
        .expect("transcribe_pcm_f32_with_options_async");
        assert_eq!(async_out, via_options);
        let roundtrip: TranscribePcmOutput =
            serde_json::from_str(&serde_json::to_string(&async_out).expect("serialize"))
                .expect("deserialize");
        assert_eq!(roundtrip, async_out);
    }
}
