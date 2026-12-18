//! Optional Voice (audio inspection, resampling, STT, TTS, VAD) plugin for `axp-cu`.

mod plugin;
mod preprocess;
#[cfg(feature = "smart-turn")]
mod smart_turn;

#[cfg(feature = "whisper")]
pub use plugin::transcribe_pcm_f32;
#[cfg(feature = "vad")]
pub use plugin::{StreamingVadGate, VadGateEvent};
pub use plugin::{VoicePlugin, clear_model_caches};
pub use preprocess::{PreprocessMode, PreprocessedAudio, preprocess_turn_audio};
#[cfg(feature = "smart-turn")]
pub use smart_turn::{SmartTurnConfig, SmartTurnDetector, TurnEndPrediction};
pub use voxr::enhance::{
    EnhanceReport, HighpassFilter, StreamingDenoiser, StreamingDenoiserOptions,
};
