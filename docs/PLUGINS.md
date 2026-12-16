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
    - `browser_screenshot` — capture a PNG or JPEG screenshot of a tab
    - `browser_wait` — wait for a CSS selector or JavaScript condition
- `plugins/voice` (`axp-cu-plugin-voice`) provides `VoicePlugin`, an opt-in plugin (build with `--features plugin-voice`, enable via `--plugin voice`) for local speech-to-text (`voxr`) and voice-driven input, exposing `voice_*` capabilities.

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
