//! Optional Voice (audio inspection, resampling, STT, TTS, VAD) plugin for `axp-cu`.

mod plugin;

pub use plugin::{VoicePlugin, clear_model_caches};
