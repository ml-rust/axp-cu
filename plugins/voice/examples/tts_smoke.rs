//! Minimal CLI smoke test for multi-engine neural TTS synthesis and streaming.
//!
//! Usage:
//!   cargo run -p axp-cu-plugin-voice --features tts-all --example tts_smoke -- \
//!     <model_path> <text> [output.wav] [voice]

use std::path::Path;

use axp_cu_plugin_voice::{TtsEngineKind, TtsSynthesizeOptions, TtsSynthesizer};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let model_path = args
        .next()
        .ok_or("usage: tts_smoke <model_path> <text> [output.wav] [voice]")?;
    let text = args
        .next()
        .ok_or("usage: tts_smoke <model_path> <text> [output.wav] [voice]")?;
    let output_path = args.next().unwrap_or_else(|| "tts_smoke.wav".to_string());
    let voice = args.next();

    let synth = TtsSynthesizer::load(Path::new(&model_path), TtsEngineKind::Auto)?;
    println!(
        "Loaded engine={} sample_rate={} voices={}",
        synth.engine().as_str(),
        synth.sample_rate(),
        synth.voices().len()
    );
    for v in synth.voices().iter().take(5) {
        println!("  - {} ({}): {}", v.id, v.language, v.display_name);
    }

    let opts = TtsSynthesizeOptions {
        voice,
        speed: 1.0,
        engine: synth.engine(),
    };

    let out = synth.synthesize(&text, &opts)?;
    let wav = voxr::wav::encode_wav_pcm16(&out.samples, out.sample_rate)?;
    std::fs::write(&output_path, wav)?;
    println!(
        "Synthesized {} samples ({} Hz, voice={}) -> {}",
        out.samples.len(),
        out.sample_rate,
        out.voice,
        output_path
    );

    let summary = synth.synthesize_stream(&text, &opts, |_chunk| Ok(()))?;
    println!(
        "Streamed {} chunks / {} samples ({} Hz, voice={})",
        summary.num_chunks, summary.num_samples, summary.sample_rate, summary.voice
    );

    Ok(())
}
