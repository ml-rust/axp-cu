# Plugins (`CuPlugin`)

`crates/axp-cu-server` exposes 19 app-agnostic core capabilities. Application-specific capabilities live in **Layer 3** as `axp_cu_core::CuPlugin` implementations.

## First-party plugins (`plugins/`)

Official plugins live under `plugins/` and are decoupled from `crates/axp-cu-server`:

- `plugins/office` (`axp-cu-plugin-office`) provides `OfficePlugin`, enabled via `--plugin office` on `axp-cu-server` (built with feature `plugin-office` by default), exposing 6 capabilities:
  - `office_inspect_sheet` and `office_edit_cells` for `.xlsx` workbooks
  - `office_inspect_doc` and `office_edit_doc` for `.docx` documents
  - `office_inspect_slides` and `office_edit_slides` for `.pptx` presentations
- `plugins/browser` (`axp-cu-plugin-browser`) provides `BrowserPlugin`, enabled via `--plugin browser` on `axp-cu-server` (built with feature `plugin-browser` by default), automating Chromium-based browsers over Chrome DevTools Protocol (CDP) with Shadow DOM piercing and `chrome://settings` support:
  - **CDP endpoint**: defaults to `http://127.0.0.1:9222`, overridable via `AXP_CU_CDP_URL` or per-call `cdp_url`.
  - **SSRF protection**: non-loopback CDP hosts are blocked by default; set `AXP_CU_CDP_ALLOW_REMOTE=1` only when intentionally connecting to a remote CDP endpoint.
  - **Capabilities (8)**:
    - `browser_tabs` — list, create, activate, or close tabs
    - `browser_navigate` — navigate a tab to an `http`/`https`, `file://`, or `chrome://settings` URL
    - `browser_dom_snapshot` — capture a pruned accessibility DOM snapshot with ref IDs, Shadow DOM traversal, and password redaction
    - `browser_click` — click by CSS selector, Shadow DOM piercing selector, or viewport coordinates
    - `browser_type` — type text into a selector or focused element
    - `browser_eval` — evaluate JavaScript with bounded output size
    - `browser_screenshot` — capture a PNG or JPEG screenshot of a tab (supports `full_page` and optional JPEG `quality`; delivered as a native image over MCP up to 4 MiB)
    - `browser_wait` — wait for a CSS selector or JavaScript condition
- `plugins/voice` (`axp-cu-plugin-voice`) provides `VoicePlugin`, an opt-in plugin (enable via `--plugin voice`) for local speech-to-text, multi-engine neural TTS, VAD, and semantic end-of-turn detection (`voxr`):
  - **Server feature flags (`axp-cu-server`)**: `plugin-voice` (base plugin), `plugin-voice-whisper`, `plugin-voice-tts` (VITS/MMS-TTS), `plugin-voice-kokoro`, `plugin-voice-voxcpm`, `plugin-voice-vad`, `plugin-voice-smart-turn`, `plugin-voice-wgpu`, and `plugin-voice-full` (all voice backends except `wgpu`).
  - **Facade feature flags (`axp-cu`)**: `voice`, `voice-whisper`, `voice-tts`, `voice-kokoro`, `voice-voxcpm`, `voice-tts-all`, `voice-vad`, `voice-smart-turn` (alias: `smart-turn`), `voice-wgpu`, and `voice-all`.
  - **Capabilities (7)**:
    - `voice_inspect_audio` — inspect audio file metadata (sample rate, channels, duration)
    - `voice_resample` — resample audio files to a target sample rate
    - `voice_transcribe` — transcribe speech audio using local Whisper models, with optional `language`, ranked `allowed_languages`, and `primary_language_bias` logit prior, returning `{ "text", "detected_language" }`
    - `voice_speak` — synthesize speech to `pcm16` or `f32` WAV (`format`), supporting `engine` (`auto`, `kokoro`, `vits`, `voxcpm`/`voxcpm2`), `voice`, and `speed` (`(0.0, 4.0]`, default `1.0`; `voxcpm`/`voxcpm2` requires `speed: 1.0`). For security, `voice_speak` accepts bare voice IDs only (rejects `/`, `\`, `\0`, `:`, `..`, and `.safetensors`/`.pt`/`.pth` suffixes) to prevent arbitrary filesystem probing.
    - `voice_tts_voices` — list available voices and sample rate for a TTS model directory or file (read-only)
    - `voice_vad` — run Silero voice activity detection on an audio file
    - `voice_smart_turn` — predict semantic end-of-turn probability with configurable preprocessing and threshold (read-only)
  - **Kokoro layout requirement**: Kokoro-82M model directories must include `g2p/tagger/{tagger.safetensors, tagger.json}` alongside `config.json`, weights, and `voices/`.

## Writing a custom plugin

Implement `axp_cu_core::CuPlugin` (`metadata`, `capabilities`, `invoke`) and register your plugin in a `PluginRegistry`:

```rust
use std::sync::Arc;

use async_trait::async_trait;
use axp_cu_core::{
    CuPlugin, CuResult, PluginCapabilitySpec, PluginMetadata, PluginRegistry, ShellExecutor,
};
use serde_json::{Value, json};

struct MyAppPlugin;

#[async_trait]
impl CuPlugin for MyAppPlugin {
    fn metadata(&self) -> PluginMetadata {
        PluginMetadata {
            name: "my-app".into(),
            version: "0.1.0".into(),
            description: "Custom app automation plugin".into(),
        }
    }

    fn capabilities(&self) -> Vec<PluginCapabilitySpec> {
        vec![PluginCapabilitySpec {
            name: "my_app_ping".into(),
            description: "Run a custom shell check".into(),
            input_schema: json!({ "type": "object", "properties": {} }),
        }]
    }

    async fn invoke(
        &self,
        capability: &str,
        _params: Value,
        shell: &dyn ShellExecutor,
    ) -> CuResult<Value> {
        let res = shell.exec_shell("echo ok").await?;
        Ok(json!({ "capability": capability, "output": res.output.trim() }))
    }
}

fn mount_plugins(registry: &mut PluginRegistry) -> CuResult<()> {
    registry.register(Arc::new(MyAppPlugin))
}
```

## Collision and shadowing rules

`PluginRegistry::register` validates every capability advertised by a plugin:

- Rejects empty or whitespace-only capability names with `CuError::InvalidInput`.
- Rejects duplicate capability names—both within the same plugin and across already-registered plugins—preventing silent shadowing.

## Mounting into an AXP server

Pass your populated `PluginRegistry` to `build_cu_provider_with_plugins_and_cache` when constructing the AXP provider so registered plugin capabilities are advertised in `axp.index` and dispatched through `job.start`.
