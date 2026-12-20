//! Optional Voice (audio inspection, resampling, STT, TTS, VAD) plugin for `axp-cu`.

#[cfg(any(
    feature = "whisper",
    feature = "tts",
    feature = "kokoro",
    feature = "voxcpm",
    feature = "vad",
    feature = "smart-turn",
    test
))]
mod cache;
mod plugin;
mod preprocess;
#[cfg(all(
    feature = "wgpu",
    any(
        feature = "whisper",
        feature = "smart-turn",
        feature = "tts",
        feature = "kokoro",
        feature = "voxcpm"
    )
))]
mod runtime;
#[cfg(feature = "smart-turn")]
mod smart_turn;
#[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
mod tts;
#[cfg(feature = "whisper")]
mod whisper;

#[cfg(feature = "vad")]
pub use plugin::{StreamingVadGate, VadGateEvent};
pub use plugin::{VoicePlugin, clear_model_caches};
#[cfg(feature = "whisper")]
pub use whisper::{
    TranscribePcmOptions, TranscribePcmOutput, transcribe_pcm_f32, transcribe_pcm_f32_async,
    transcribe_pcm_f32_with_options, transcribe_pcm_f32_with_options_async,
};
pub use preprocess::{PreprocessMode, PreprocessedAudio, preprocess_turn_audio};
#[cfg(feature = "smart-turn")]
pub use smart_turn::{
    SMART_TURN_DEFAULT_MAX_SECONDS, SMART_TURN_DEFAULT_THRESHOLD, SMART_TURN_SAMPLE_RATE,
    SmartTurnConfig, SmartTurnDetector, TurnEndPrediction,
};
#[cfg(any(feature = "tts", feature = "kokoro", feature = "voxcpm"))]
pub use tts::{
    TtsEngineKind, TtsOutput, TtsStreamSummary, TtsSynthesizeOptions, TtsSynthesizer, TtsVoiceInfo,
    list_tts_voices, synthesize_pcm_f32, synthesize_pcm_f32_async, synthesize_stream,
};
pub use voxr::enhance::{
    EnhanceReport, HighpassFilter, StreamingDenoiser, StreamingDenoiserOptions,
};
