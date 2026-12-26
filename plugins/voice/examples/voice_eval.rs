//! Evaluation harness for `axp-cu-plugin-voice` preprocessing modes across
//! VAD, Smart Turn v3, and Whisper STT under controlled acoustic conditions.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use axp_cu_core::{CuError, CuResult};
#[cfg(feature = "whisper")]
use axp_cu_plugin_voice::transcribe_pcm_f32;
use axp_cu_plugin_voice::{PreprocessMode, PreprocessedAudio, preprocess_turn_audio};
#[cfg(feature = "smart-turn")]
use axp_cu_plugin_voice::{SmartTurnConfig, SmartTurnDetector};
#[cfg(feature = "vad")]
use axp_cu_plugin_voice::{StreamingVadGate, VadGateEvent};
use serde::{Deserialize, Serialize};

const SAMPLE_RATE: u32 = 16_000;
#[cfg(feature = "whisper")]
const WHISPER_MAX_SAMPLES: usize = 30 * SAMPLE_RATE as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    Complete,
    Incomplete,
    MultiTurn,
    #[serde(rename = "long_gt_8s", alias = "long_gt8s")]
    LongGt8s,
    NonSpeech,
}

#[derive(Debug, Clone, Deserialize)]
struct ManifestItem {
    wav: PathBuf,
    #[cfg_attr(not(feature = "smart-turn"), allow(dead_code))]
    #[serde(default)]
    complete: bool,
    #[cfg_attr(not(feature = "whisper"), allow(dead_code))]
    #[serde(default)]
    expected_text: Option<String>,
    #[serde(default)]
    speaker: Option<String>,
    #[cfg_attr(
        not(any(feature = "vad", feature = "smart-turn", feature = "whisper")),
        allow(dead_code)
    )]
    scenario: Scenario,
    #[serde(default)]
    prev_wav: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Condition {
    Clean,
    Snr20Db,
    Snr10Db,
    Snr5Db,
    Snr0Db,
    QuietM24Db,
    HotClip,
}

impl Condition {
    const ALL: [Self; 7] = [
        Self::Clean,
        Self::Snr20Db,
        Self::Snr10Db,
        Self::Snr5Db,
        Self::Snr0Db,
        Self::QuietM24Db,
        Self::HotClip,
    ];
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::Clean => "clean",
            Self::Snr20Db => "snr_20db",
            Self::Snr10Db => "snr_10db",
            Self::Snr5Db => "snr_5db",
            Self::Snr0Db => "snr_0db",
            Self::QuietM24Db => "quiet_m24db",
            Self::HotClip => "hot_clip",
        };
        f.write_str(name)
    }
}

impl FromStr for Condition {
    type Err = CuError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let norm = s.trim().to_ascii_lowercase().replace('-', "_");
        match norm.as_str() {
            "clean" => Ok(Self::Clean),
            "snr_20db" | "snr20db" => Ok(Self::Snr20Db),
            "snr_10db" | "snr10db" => Ok(Self::Snr10Db),
            "snr_5db" | "snr5db" => Ok(Self::Snr5Db),
            "snr_0db" | "snr0db" => Ok(Self::Snr0Db),
            "quiet_m24db" | "quietm24db" => Ok(Self::QuietM24Db),
            "hot_clip" | "hotclip" => Ok(Self::HotClip),
            _ => Err(CuError::InvalidInput(format!(
                "unknown condition '{s}' (expected clean, snr_20db, snr_10db, snr_5db, snr_0db, quiet_m24db, hot_clip)"
            ))),
        }
    }
}

#[derive(Debug)]
struct CliArgs {
    manifest: PathBuf,
    smart_turn: Option<PathBuf>,
    vad: Option<PathBuf>,
    whisper: Option<PathBuf>,
    #[cfg_attr(not(feature = "whisper"), allow(dead_code))]
    language: Option<String>,
    modes: Vec<PreprocessMode>,
    conditions: Vec<Condition>,
    json_out: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize)]
struct VadMetrics {
    speech_items: usize,
    speech_detected: usize,
    speech_recall: Option<f64>,
    non_speech_items: usize,
    non_speech_triggered: usize,
    non_speech_false_trigger_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct IsolationMetrics {
    checked: usize,
    isolated_accuracy: f64,
    leaked_accuracy: f64,
    decision_flip_rate: f64,
    mean_abs_prob_delta: f64,
}

#[derive(Debug, Clone, Serialize)]
struct SmartTurnMetrics {
    evaluated_items: usize,
    tp: usize,
    fp: usize,
    fn_count: usize,
    tn: usize,
    accuracy: f64,
    f1: f64,
    false_cutoff_rate: Option<f64>,
    false_wait_rate: Option<f64>,
    p50_ms: f64,
    p95_ms: f64,
    multi_turn_isolation: Option<IsolationMetrics>,
}

#[derive(Debug, Clone, Serialize)]
struct AsrMetrics {
    scored_utterances: usize,
    skipped_gt_30s: usize,
    reference_words: usize,
    substitutions: usize,
    deletions: usize,
    insertions: usize,
    hits: usize,
    wer: Option<f64>,
    non_speech_items: usize,
    non_speech_hallucinations: usize,
    hallucination_rate: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct EvalCellReport {
    mode: PreprocessMode,
    condition: Condition,
    total_items: usize,
    vad: Option<VadMetrics>,
    smart_turn: Option<SmartTurnMetrics>,
    asr: Option<AsrMetrics>,
}

#[derive(Debug, Serialize)]
struct EvalReport {
    manifest: PathBuf,
    item_count: usize,
    unique_speakers: usize,
    results: Vec<EvalCellReport>,
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_unit_signed(&mut self) -> f64 {
        let bits = self.next_u64() >> 11;
        let unit = (bits as f64) * (1.0 / ((1u64 << 53) as f64));
        unit * 2.0 - 1.0
    }
}

/// Deterministic unit-RMS pink noise generator using Paul Kellet's filter.
fn generate_unit_pink_noise(len: usize, seed: u64) -> Vec<f64> {
    if len == 0 {
        return Vec::new();
    }
    let mut rng = SplitMix64::new(seed);
    let mut b0 = 0.0f64;
    let mut b1 = 0.0f64;
    let mut b2 = 0.0f64;
    let mut b3 = 0.0f64;
    let mut b4 = 0.0f64;
    let mut b5 = 0.0f64;
    let mut b6 = 0.0f64;

    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let white = rng.next_unit_signed();
        b0 = 0.99886 * b0 + white * 0.0555179;
        b1 = 0.99332 * b1 + white * 0.0750759;
        b2 = 0.96900 * b2 + white * 0.1538520;
        b3 = 0.86650 * b3 + white * 0.3104856;
        b4 = 0.55000 * b4 + white * 0.5329522;
        b5 = -0.7616 * b5 - white * 0.0168980;
        let pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362;
        b6 = white * 0.115926;
        out.push(pink);
    }

    let mean = out.iter().sum::<f64>() / len as f64;
    let mut sum_sq = 0.0f64;
    for sample in &mut out {
        *sample -= mean;
        sum_sq += *sample * *sample;
    }
    let rms = (sum_sq / len as f64).sqrt();
    if rms > 0.0 {
        for sample in &mut out {
            *sample /= rms;
        }
    }
    out
}

fn active_speech_rms(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let frame_len = (SAMPLE_RATE as usize * 20) / 1000;
    let mut frame_rms = Vec::new();
    for chunk in samples.chunks(frame_len) {
        let mean_sq = chunk
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / chunk.len() as f64;
        frame_rms.push(mean_sq.sqrt());
    }
    let max_rms = frame_rms.iter().copied().fold(0.0f64, f64::max);
    if max_rms <= 1e-8 {
        return max_rms;
    }
    let gate = max_rms * 0.1;
    let active: Vec<f64> = frame_rms.into_iter().filter(|&r| r >= gate).collect();
    if active.is_empty() {
        let mean_sq = samples
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / samples.len() as f64;
        mean_sq.sqrt()
    } else {
        let mean_sq = active.iter().map(|&r| r * r).sum::<f64>() / active.len() as f64;
        mean_sq.sqrt()
    }
}

fn apply_condition(clean: &[f32], condition: Condition, seed: u64) -> Vec<f32> {
    match condition {
        Condition::Clean => clean.to_vec(),
        Condition::Snr20Db => mix_snr(clean, 20.0, seed),
        Condition::Snr10Db => mix_snr(clean, 10.0, seed),
        Condition::Snr5Db => mix_snr(clean, 5.0, seed),
        Condition::Snr0Db => mix_snr(clean, 0.0, seed),
        Condition::QuietM24Db => {
            let gain = 10f64.powf(-24.0 / 20.0);
            clean
                .iter()
                .map(|&s| (f64::from(s) * gain).clamp(-1.0, 1.0) as f32)
                .collect()
        }
        Condition::HotClip => {
            let gain = 10f64.powf(12.0 / 20.0);
            clean
                .iter()
                .map(|&s| (f64::from(s) * gain).clamp(-1.0, 1.0) as f32)
                .collect()
        }
    }
}

fn mix_snr(clean: &[f32], snr_db: f64, seed: u64) -> Vec<f32> {
    let speech_rms = active_speech_rms(clean);
    let noise_rms = if speech_rms > 1e-6 {
        speech_rms * 10f64.powf(-snr_db / 20.0)
    } else {
        0.01 * 10f64.powf(-snr_db / 20.0)
    };
    let noise = generate_unit_pink_noise(clean.len(), seed);
    clean
        .iter()
        .zip(noise.iter())
        .map(|(&s, &n)| (f64::from(s) + n * noise_rms).clamp(-1.0, 1.0) as f32)
        .collect()
}

fn print_usage() {
    eprintln!(
        "Usage: voice_eval --manifest <path.jsonl> [options]\n\
         \n\
         Options:\n\
         \x20 --manifest <path.jsonl>     JSONL evaluation manifest (required)\n\
         \x20 --smart-turn <path>         Smart Turn v3 .safetensors file or directory (requires --features smart-turn)\n\
         \x20 --vad <path>                Silero VAD dir or .safetensors (requires --features vad)\n\
         \x20 --whisper <path>            Whisper dir or .gguf (requires --features whisper)\n\
         \x20 --language <code>           Optional Whisper language code (e.g. en)\n\
         \x20 --modes <comma-list>        Subset of: raw,hpf,hpf_gated_norm,voxr_enhance,streaming_denoise,dual_path\n\
         \x20 --conditions <comma-list>   Subset of: clean,snr_20db,snr_10db,snr_5db,snr_0db,quiet_m24db,hot_clip\n\
         \x20 --json-out <path>           Write structured JSON report to file\n\
         \x20 -h, --help                  Show this help"
    );
}

fn next_arg_value(args: &mut std::env::Args, flag: &str) -> CuResult<String> {
    args.next()
        .ok_or_else(|| CuError::InvalidInput(format!("missing value for {flag}")))
}

fn parse_csv_list<T: FromStr<Err = CuError>>(raw: &str) -> CuResult<Vec<T>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.parse::<T>()?);
        }
    }
    if out.is_empty() {
        return Err(CuError::InvalidInput("empty list argument".to_string()));
    }
    Ok(out)
}

fn parse_args() -> CuResult<CliArgs> {
    let mut args = std::env::args();
    let _bin = args.next();

    let mut manifest: Option<PathBuf> = None;
    let mut smart_turn: Option<PathBuf> = None;
    let mut vad: Option<PathBuf> = None;
    let mut whisper: Option<PathBuf> = None;
    let mut language: Option<String> = None;
    let mut modes: Option<Vec<PreprocessMode>> = None;
    let mut conditions: Option<Vec<Condition>> = None;
    let mut json_out: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--manifest" => {
                manifest = Some(PathBuf::from(next_arg_value(&mut args, "--manifest")?))
            }
            "--smart-turn" => {
                smart_turn = Some(PathBuf::from(next_arg_value(&mut args, "--smart-turn")?));
            }
            "--vad" => vad = Some(PathBuf::from(next_arg_value(&mut args, "--vad")?)),
            "--whisper" => whisper = Some(PathBuf::from(next_arg_value(&mut args, "--whisper")?)),
            "--language" => language = Some(next_arg_value(&mut args, "--language")?),
            "--modes" => modes = Some(parse_csv_list(&next_arg_value(&mut args, "--modes")?)?),
            "--conditions" => {
                conditions = Some(parse_csv_list(&next_arg_value(&mut args, "--conditions")?)?);
            }
            "--json-out" => {
                json_out = Some(PathBuf::from(next_arg_value(&mut args, "--json-out")?))
            }
            other => {
                return Err(CuError::InvalidInput(format!("unknown flag '{other}'")));
            }
        }
    }

    let manifest = manifest
        .ok_or_else(|| CuError::InvalidInput("--manifest <path.jsonl> is required".to_string()))?;

    Ok(CliArgs {
        manifest,
        smart_turn,
        vad,
        whisper,
        language,
        modes: modes.unwrap_or_else(|| PreprocessMode::ALL.to_vec()),
        conditions: conditions.unwrap_or_else(|| Condition::ALL.to_vec()),
        json_out,
    })
}

fn resolve_manifest_path(manifest_dir: &Path, entry_path: &Path) -> PathBuf {
    if entry_path.is_absolute() {
        return entry_path.to_path_buf();
    }
    let relative_to_manifest = manifest_dir.join(entry_path);
    if relative_to_manifest.exists() {
        relative_to_manifest
    } else {
        entry_path.to_path_buf()
    }
}

fn load_manifest(path: &Path) -> CuResult<Vec<ManifestItem>> {
    let file = File::open(path).map_err(|e| {
        CuError::InvalidInput(format!("failed to open manifest '{}': {e}", path.display()))
    })?;
    let manifest_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let reader = BufReader::new(file);

    let mut items = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res.map_err(|e| {
            CuError::InvalidInput(format!("failed reading manifest line {}: {e}", idx + 1))
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut item: ManifestItem = serde_json::from_str(trimmed).map_err(|e| {
            CuError::InvalidInput(format!("invalid JSON on manifest line {}: {e}", idx + 1))
        })?;
        item.wav = resolve_manifest_path(manifest_dir, &item.wav);
        item.prev_wav = item
            .prev_wav
            .map(|p| resolve_manifest_path(manifest_dir, &p));
        items.push(item);
    }

    if items.is_empty() {
        return Err(CuError::InvalidInput(format!(
            "manifest '{}' contains no items",
            path.display()
        )));
    }
    Ok(items)
}

fn decode_all_audio(items: &[ManifestItem]) -> CuResult<HashMap<PathBuf, Vec<f32>>> {
    let mut cache = HashMap::new();
    for item in items {
        for path in std::iter::once(&item.wav).chain(item.prev_wav.iter()) {
            if !cache.contains_key(path) {
                let pcm =
                    voxr::decode::decode_audio_file_mono_at(path, SAMPLE_RATE).map_err(|e| {
                        CuError::Backend(format!(
                            "failed decoding '{}' at {SAMPLE_RATE} Hz: {e}",
                            path.display()
                        ))
                    })?;
                cache.insert(path.clone(), pcm);
            }
        }
    }
    Ok(cache)
}

#[cfg(feature = "vad")]
fn run_vad_item(gate: &mut StreamingVadGate, vad_pcm: &[f32]) -> CuResult<bool> {
    gate.reset()?;
    let chunk_size = gate.chunk_samples();
    let mut triggered = false;
    let mut padded = vec![0.0f32; chunk_size];

    for chunk in vad_pcm.chunks(chunk_size) {
        let slice = if chunk.len() == chunk_size {
            chunk
        } else {
            padded.fill(0.0);
            padded[..chunk.len()].copy_from_slice(chunk);
            &padded
        };
        if matches!(gate.process_chunk(slice)?, VadGateEvent::SpeechEnd { .. }) {
            triggered = true;
        }
    }

    if matches!(gate.flush(), Some(VadGateEvent::SpeechEnd { .. })) {
        triggered = true;
    }
    gate.reset()?;
    Ok(triggered)
}

#[cfg(feature = "smart-turn")]
fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[cfg(not(feature = "vad"))]
fn ensure_vad_feature(vad_arg: Option<&Path>) -> CuResult<()> {
    if vad_arg.is_some() {
        return Err(CuError::Unsupported(
            "--vad was provided, but voice_eval was built without --features vad".to_string(),
        ));
    }
    Ok(())
}

#[cfg(not(feature = "smart-turn"))]
fn ensure_smart_turn_feature(smart_turn_arg: Option<&Path>) -> CuResult<()> {
    if smart_turn_arg.is_some() {
        return Err(CuError::Unsupported(
            "--smart-turn was provided, but voice_eval was built without --features smart-turn"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(not(feature = "whisper"))]
fn ensure_whisper_feature(whisper_arg: Option<&Path>) -> CuResult<()> {
    if whisper_arg.is_some() {
        return Err(CuError::Unsupported(
            "--whisper was provided, but voice_eval was built without --features whisper"
                .to_string(),
        ));
    }
    Ok(())
}

fn evaluate(args: &CliArgs) -> CuResult<EvalReport> {
    #[cfg(not(feature = "vad"))]
    ensure_vad_feature(args.vad.as_deref())?;
    #[cfg(not(feature = "smart-turn"))]
    ensure_smart_turn_feature(args.smart_turn.as_deref())?;
    #[cfg(not(feature = "whisper"))]
    ensure_whisper_feature(args.whisper.as_deref())?;

    let items = load_manifest(&args.manifest)?;
    let audio_cache = decode_all_audio(&items)?;

    #[cfg(feature = "vad")]
    let mut vad_gate = args
        .vad
        .as_deref()
        .map(StreamingVadGate::from_dir)
        .transpose()?;

    #[cfg(feature = "smart-turn")]
    let smart_turn_detector = args
        .smart_turn
        .as_deref()
        .map(|p| SmartTurnDetector::load(p, SmartTurnConfig::default()))
        .transpose()?;

    let mut speakers = std::collections::HashSet::new();
    for item in &items {
        if let Some(s) = &item.speaker
            && !s.trim().is_empty()
        {
            speakers.insert(s.as_str());
        }
    }

    let mut results = Vec::with_capacity(args.modes.len() * args.conditions.len());

    for &mode in &args.modes {
        for &condition in &args.conditions {
            #[cfg(feature = "vad")]
            let mut vad_speech_items = 0usize;
            #[cfg(feature = "vad")]
            let mut vad_speech_detected = 0usize;
            #[cfg(feature = "vad")]
            let mut vad_non_speech_items = 0usize;
            #[cfg(feature = "vad")]
            let mut vad_non_speech_triggered = 0usize;

            #[cfg(feature = "smart-turn")]
            let (
                mut turn_tp,
                mut turn_fp,
                mut turn_fn,
                mut turn_tn,
                mut turn_latencies_ms,
                mut isol_checked,
                mut isol_correct,
                mut leak_correct,
                mut isol_flips,
                mut isol_prob_deltas,
            ) = (
                0usize,
                0usize,
                0usize,
                0usize,
                Vec::<f64>::new(),
                0usize,
                0usize,
                0usize,
                0usize,
                Vec::<f64>::new(),
            );

            #[cfg(feature = "whisper")]
            let (
                mut asr_pairs,
                mut asr_skipped_gt_30s,
                mut asr_non_speech_items,
                mut asr_hallucinations,
            ) = (Vec::<(String, String)>::new(), 0usize, 0usize, 0usize);

            for (idx, item) in items.iter().enumerate() {
                let clean = &audio_cache[&item.wav];
                let item_seed = 0xA5A5_5A5A_1234_5678u64 ^ ((idx as u64 + 1) * 0x9E37_79B9);
                let conditioned = apply_condition(clean, condition, item_seed);
                let prep: PreprocessedAudio =
                    preprocess_turn_audio(&conditioned, SAMPLE_RATE, mode)?;
                #[cfg(not(any(feature = "vad", feature = "smart-turn", feature = "whisper")))]
                let _ = (&prep.vad_pcm, &prep.turn_pcm, &prep.asr_pcm);

                #[cfg(feature = "vad")]
                if let Some(gate) = vad_gate.as_mut() {
                    let triggered = run_vad_item(gate, &prep.vad_pcm)?;
                    if item.scenario == Scenario::NonSpeech {
                        vad_non_speech_items += 1;
                        if triggered {
                            vad_non_speech_triggered += 1;
                        }
                    } else {
                        vad_speech_items += 1;
                        if triggered {
                            vad_speech_detected += 1;
                        }
                    }
                }

                #[cfg(feature = "smart-turn")]
                if let Some(detector) = smart_turn_detector.as_ref()
                    && item.scenario != Scenario::NonSpeech
                {
                    let t0 = std::time::Instant::now();
                    let pred = detector.predict_turn_end(&prep.turn_pcm)?;
                    turn_latencies_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

                    match (item.complete, pred.complete) {
                        (true, true) => turn_tp += 1,
                        (false, true) => turn_fp += 1,
                        (true, false) => turn_fn += 1,
                        (false, false) => turn_tn += 1,
                    }

                    if item.scenario == Scenario::MultiTurn
                        && let Some(prev_wav) = &item.prev_wav
                    {
                        let prev_clean = &audio_cache[prev_wav];
                        let prev_cond =
                            apply_condition(prev_clean, condition, item_seed ^ 0xDEAD_BEEF);
                        let prev_prep = preprocess_turn_audio(&prev_cond, SAMPLE_RATE, mode)?;
                        let mut concat =
                            Vec::with_capacity(prev_prep.turn_pcm.len() + prep.turn_pcm.len());
                        concat.extend_from_slice(&prev_prep.turn_pcm);
                        concat.extend_from_slice(&prep.turn_pcm);
                        let leaked = detector.predict_turn_end(&concat)?;

                        isol_checked += 1;
                        if pred.complete == item.complete {
                            isol_correct += 1;
                        }
                        if leaked.complete == item.complete {
                            leak_correct += 1;
                        }
                        if pred.complete != leaked.complete {
                            isol_flips += 1;
                        }
                        isol_prob_deltas
                            .push(f64::from((pred.probability - leaked.probability).abs()));
                    }
                }

                #[cfg(feature = "whisper")]
                if let Some(whisper_path) = &args.whisper {
                    if prep.asr_pcm.len() > WHISPER_MAX_SAMPLES {
                        asr_skipped_gt_30s += 1;
                    } else if item.scenario == Scenario::NonSpeech {
                        asr_non_speech_items += 1;
                        let hyp = transcribe_pcm_f32(
                            whisper_path,
                            &prep.asr_pcm,
                            SAMPLE_RATE as usize,
                            args.language.as_deref(),
                        )?;
                        if !voxr::eval::normalize(&hyp).is_empty() {
                            asr_hallucinations += 1;
                        }
                    } else if let Some(expected) = &item.expected_text
                        && !expected.trim().is_empty()
                    {
                        let hyp = transcribe_pcm_f32(
                            whisper_path,
                            &prep.asr_pcm,
                            SAMPLE_RATE as usize,
                            args.language.as_deref(),
                        )?;
                        asr_pairs.push((expected.clone(), hyp));
                    }
                }
            }

            #[cfg(feature = "vad")]
            let vad_metrics = vad_gate.as_ref().map(|_| VadMetrics {
                speech_items: vad_speech_items,
                speech_detected: vad_speech_detected,
                speech_recall: (vad_speech_items > 0)
                    .then_some(vad_speech_detected as f64 / vad_speech_items as f64),
                non_speech_items: vad_non_speech_items,
                non_speech_triggered: vad_non_speech_triggered,
                non_speech_false_trigger_rate: (vad_non_speech_items > 0)
                    .then_some(vad_non_speech_triggered as f64 / vad_non_speech_items as f64),
            });
            #[cfg(not(feature = "vad"))]
            let vad_metrics: Option<VadMetrics> = None;

            #[cfg(feature = "smart-turn")]
            let smart_turn_metrics = smart_turn_detector.as_ref().map(|_| {
                let eval_count = turn_tp + turn_fp + turn_fn + turn_tn;
                let accuracy = if eval_count > 0 {
                    (turn_tp + turn_tn) as f64 / eval_count as f64
                } else {
                    0.0
                };
                let f1_denom = 2 * turn_tp + turn_fp + turn_fn;
                let f1 = if f1_denom > 0 {
                    (2 * turn_tp) as f64 / f1_denom as f64
                } else {
                    0.0
                };
                let neg_total = turn_fp + turn_tn;
                let pos_total = turn_tp + turn_fn;
                turn_latencies_ms.sort_by(f64::total_cmp);

                let isolation = (isol_checked > 0).then(|| IsolationMetrics {
                    checked: isol_checked,
                    isolated_accuracy: isol_correct as f64 / isol_checked as f64,
                    leaked_accuracy: leak_correct as f64 / isol_checked as f64,
                    decision_flip_rate: isol_flips as f64 / isol_checked as f64,
                    mean_abs_prob_delta: isol_prob_deltas.iter().sum::<f64>()
                        / isol_prob_deltas.len() as f64,
                });

                SmartTurnMetrics {
                    evaluated_items: eval_count,
                    tp: turn_tp,
                    fp: turn_fp,
                    fn_count: turn_fn,
                    tn: turn_tn,
                    accuracy,
                    f1,
                    false_cutoff_rate: (neg_total > 0).then_some(turn_fp as f64 / neg_total as f64),
                    false_wait_rate: (pos_total > 0).then_some(turn_fn as f64 / pos_total as f64),
                    p50_ms: percentile_sorted(&turn_latencies_ms, 0.50),
                    p95_ms: percentile_sorted(&turn_latencies_ms, 0.95),
                    multi_turn_isolation: isolation,
                }
            });
            #[cfg(not(feature = "smart-turn"))]
            let smart_turn_metrics: Option<SmartTurnMetrics> = None;

            #[cfg(feature = "whisper")]
            let asr_metrics = args.whisper.as_ref().map(|_| {
                let err = voxr::eval::total(
                    asr_pairs.iter().map(|(r, h)| (r.as_str(), h.as_str())),
                    voxr::eval::canonical_word_error_rate,
                );
                let ref_len = err.reference_len();
                AsrMetrics {
                    scored_utterances: asr_pairs.len(),
                    skipped_gt_30s: asr_skipped_gt_30s,
                    reference_words: ref_len,
                    substitutions: err.substitutions,
                    deletions: err.deletions,
                    insertions: err.insertions,
                    hits: err.hits,
                    wer: (ref_len > 0).then(|| err.rate()),
                    non_speech_items: asr_non_speech_items,
                    non_speech_hallucinations: asr_hallucinations,
                    hallucination_rate: (asr_non_speech_items > 0)
                        .then_some(asr_hallucinations as f64 / asr_non_speech_items as f64),
                }
            });
            #[cfg(not(feature = "whisper"))]
            let asr_metrics: Option<AsrMetrics> = None;

            results.push(EvalCellReport {
                mode,
                condition,
                total_items: items.len(),
                vad: vad_metrics,
                smart_turn: smart_turn_metrics,
                asr: asr_metrics,
            });
        }
    }

    Ok(EvalReport {
        manifest: args.manifest.clone(),
        item_count: items.len(),
        unique_speakers: speakers.len(),
        results,
    })
}

fn fmt_opt_pct(val: Option<f64>) -> String {
    val.map_or_else(|| "-".to_string(), |v| format!("{:.1}%", v * 100.0))
}

fn print_markdown_table(report: &EvalReport) {
    println!(
        "| Mode | Condition | Items | VAD Recall | VAD FalseTrig | Turn Acc | Turn F1 | FalseCut | FalseWait | Turn p50/p95 ms | Isol Acc (Leak) | WER | Halluc |"
    );
    println!("|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");

    for row in &report.results {
        let vad_rec = fmt_opt_pct(row.vad.as_ref().and_then(|v| v.speech_recall));
        let vad_ft = fmt_opt_pct(
            row.vad
                .as_ref()
                .and_then(|v| v.non_speech_false_trigger_rate),
        );

        let (turn_acc, turn_f1, false_cut, false_wait, lat, isol) = match &row.smart_turn {
            Some(st) => {
                let isol_str = st.multi_turn_isolation.as_ref().map_or_else(
                    || "-".to_string(),
                    |iso| {
                        format!(
                            "{:.1}% ({:.1}%)",
                            iso.isolated_accuracy * 100.0,
                            iso.leaked_accuracy * 100.0
                        )
                    },
                );
                (
                    format!("{:.1}%", st.accuracy * 100.0),
                    format!("{:.1}%", st.f1 * 100.0),
                    fmt_opt_pct(st.false_cutoff_rate),
                    fmt_opt_pct(st.false_wait_rate),
                    format!("{:.1}/{:.1}", st.p50_ms, st.p95_ms),
                    isol_str,
                )
            }
            None => (
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
            ),
        };

        let wer = fmt_opt_pct(row.asr.as_ref().and_then(|a| a.wer));
        let halluc = fmt_opt_pct(row.asr.as_ref().and_then(|a| a.hallucination_rate));

        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            row.mode,
            row.condition,
            row.total_items,
            vad_rec,
            vad_ft,
            turn_acc,
            turn_f1,
            false_cut,
            false_wait,
            lat,
            isol,
            wer,
            halluc
        );
    }
}

fn main() {
    let args = match parse_args() {
        Ok(args) => args,
        Err(err) => {
            eprintln!("error: {err}");
            print_usage();
            std::process::exit(2);
        }
    };

    let report = match evaluate(&args) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("evaluation failed: {err}");
            std::process::exit(1);
        }
    };

    print_markdown_table(&report);

    if let Some(json_path) = &args.json_out {
        match serde_json::to_string_pretty(&report) {
            Ok(json) => {
                if let Err(err) = std::fs::write(json_path, json) {
                    eprintln!("failed writing json '{}': {err}", json_path.display());
                    std::process::exit(1);
                }
            }
            Err(err) => {
                eprintln!("failed serializing json report: {err}");
                std::process::exit(1);
            }
        }
    }
}
