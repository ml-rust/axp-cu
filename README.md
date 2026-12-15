<div align="center">

# axp-cu

<h3>Hybrid computer-use engine built on AXP.</h3>

<p>
Structured accessibility, resource-coherent native operations, binary JPEG frame streaming, and GUI input — exposed over the <a href="https://github.com/ml-rust/axp">Agent Execution Protocol (AXP)</a> for Linux, macOS, Windows, and OSWorld.
</p>

<p>
  <a href="#install"><strong>Install</strong></a>
  ·
  <a href="#using-axp-cu-in-your-agent-or-harness"><strong>Integration</strong></a>
  ·
  <a href="#capabilities--endpoints"><strong>Capabilities</strong></a>
  ·
  <a href="#supported-backends"><strong>Backends</strong></a>
  ·
  <a href="CONTRIBUTING.md"><strong>Contributing</strong></a>
  ·
  <a href="https://discord.gg/jBhFk9kHPg"><strong>Discord</strong></a>
</p>

<p>
  <img src="docs/assets/axp-cu-overview.svg" alt="Agent harnesses connect to axp-cu over AXP's JSON-RPC control plane and binary JPEG media plane, reaching Linux, macOS, Windows, and OSWorld backends." width="620">
</p>

</div>

## Architecture (3 layers)

`axp-cu` is organized into three strictly separated layers:

1. **Protocol (`axp`)** — `axp-proto`, `axp-core`, and `axp-transport` provide the JSON-RPC control plane (`POST /`) and binary JPEG media plane (`GET /media/screen.jpg`, `GET /media/stream`).
2. **Platform (`axp-cu`)** — `crates/axp-cu-core`, `crates/axp-cu-server`, `crates/axp-cu-reactive`, and the OS backends (`linux`, `macos`, `windows`, `osworld`) form a 100% app-agnostic computer-use runtime with 8 core capabilities.
3. **Plugins (`plugins/*`)** — Optional application-specific extensions implement `axp_cu_core::CuPlugin` and live outside the core server (e.g. `plugins/office` / `axp-cu-plugin-office`).

It does not bundle display servers, accessibility daemons, or hidden fallback drivers: each platform backend requires its native OS tools and permissions.

**Roadmap (not yet shipped):**
- Direct PipeWire / X11-SHM capture and `uinput` / XTest input without CLI subprocesses.
- Additional optional application plugins beyond `.xlsx` (e.g., `.docx`, `.pptx`, browser workflows).
- Local neural UI grounding.

## Using `axp-cu` in your agent or harness

### 1. Any language / existing agent harness (HTTP + JSON-RPC + binary media)

Start the server:

```sh
axp-cu-server --backend auto --listen 127.0.0.1:7878
```

Expected startup output:

```text
axp-cu-server listening on 127.0.0.1:7878 (backend: linux)
```

Open an AXP session, discover capabilities, invoke a tool, read accessibility state, and fetch a raw JPEG frame:

```sh
# 1. Open a session (returns session_id and cap_token)
curl -sS -X POST http://127.0.0.1:7878/ \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "session.open",
    "params": {
      "workspace": "/tmp",
      "sandbox_tier": "dev-none",
      "capabilities": [
        "tool:ui_click",
        "tool:ui_type",
        "tool:ui_hotkey",
        "tool:ui_scroll",
        "tool:shell_exec",
        "tool:screen_capture",
        "tool:resource_inspect_state",
        "tool:resource_coherent_exec"
      ]
    }
  }'

# 2. Discover available capabilities
curl -sS -X POST http://127.0.0.1:7878/ \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 2,
    "method": "axp.index",
    "params": {
      "session_id": "<SESSION_ID>",
      "cap_token": "<CAP_TOKEN>"
    }
  }'

# 3. Invoke a computer-use capability (wait_ms waits for synchronous completion)
curl -sS -X POST http://127.0.0.1:7878/ \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 3,
    "method": "job.start",
    "params": {
      "session_id": "<SESSION_ID>",
      "cap_token": "<CAP_TOKEN>",
      "kind": "capability",
      "name": "ui_click",
      "params": { "x": 120, "y": 240, "button": "left" },
      "wait_ms": 5000
    }
  }'

# 4. Read the desktop accessibility tree
curl -sS -X POST http://127.0.0.1:7878/ \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 4,
    "method": "state.read",
    "params": {
      "session_id": "<SESSION_ID>",
      "cap_token": "<CAP_TOKEN>",
      "uri": "desktop://a11y"
    }
  }'

# 5. Fetch a raw JPEG frame from the binary media plane
curl -sS "http://127.0.0.1:7878/media/screen.jpg?q=75&max_w=1280" -o screen.jpg
```

### 2. Rust agent / harness (`axp-cu` library)

Add `axp-cu` with the feature flags you need (`reactive`, `osworld`, `linux`, `macos`, `windows`, or `all-backends`):

```sh
cargo add axp-cu --features osworld,reactive
```

Call `ScreenCapture`, `InputInjector`, `A11yReader`, or `ShellExecutor` directly:

```rust
use axp_cu::osworld::OsWorldBackend;
use axp_cu::{ScreenCapture, ShellExecutor};

async fn run() -> axp_cu::CuResult<()> {
    let backend = OsWorldBackend::new("http://127.0.0.1:5000")?;
    let shot = backend.capture_screen().await?;
    let exec = backend.exec_shell("uname -a").await?;
    println!("{}, {} bytes, exit={}", shot.mime_type, shot.bytes.len(), exec.returncode);
    Ok(())
}
```

### 3. Per-platform setup

| Platform | Prerequisites | Command |
| :--- | :--- | :--- |
| **Linux** (X11 / XWayland) | `xdotool`, `scrot` (or ImageMagick `import`), AT-SPI2 (`python3-gi` / `at-spi2-core`) | `axp-cu-server --backend linux` |
| **macOS** | Grant **Screen Recording** and **Accessibility** permissions to your terminal/binary | `axp-cu-server --backend macos` |
| **Windows** | Standard Windows desktop session (PowerShell + Win32 / UI Automation) | `axp-cu-server --backend windows` |
| **OSWorld / Docker / Podman** | Running OSWorld guest HTTP server (default `http://127.0.0.1:5000`) | `axp-cu-server --backend osworld --vm-url http://127.0.0.1:5000` |

## Capabilities & endpoints

### Capabilities (`job.start` with `kind: "capability"`)

| Capability | Arguments | Purpose |
| :--- | :--- | :--- |
| `ui_click` | `x`, `y`, `button?` (`left`\|`right`\|`middle`), `double?` | Click at screen coordinates |
| `ui_type` | `text`, `press_enter?` | Type text into the focused element |
| `ui_hotkey` | `keys: string[]` | Press a keyboard shortcut combination |
| `ui_scroll` | `x`, `y`, `clicks` | Scroll at screen coordinates |
| `shell_exec` | `command` | Execute a shell command in the target environment |
| `screen_capture` | `—` | Capture a PNG screenshot (`{ mime_type, base64 }`) |
| `resource_inspect_state` | `path` | Inspect file locks, open handles, and sync strategy |
| `resource_coherent_exec` | `path`, `command`, `reopen?` | Close owning app, run command, reopen cleanly |

### Plugins (Layer 3)

`crates/axp-cu-server` exposes only the 8 app-agnostic core capabilities above. Application-specific capabilities live in **Layer 3** as `axp_cu_core::CuPlugin` implementations:

- **First-party plugins (`plugins/`):** Official plugins live under `plugins/`—completely decoupled from `crates/axp-cu-server`. For example, `plugins/office` (`axp-cu-plugin-office`) provides `OfficePlugin` with `office_inspect_sheet` and `office_edit_cells` for `.xlsx` workbooks.
- **Custom user plugins:** Implement `axp_cu_core::CuPlugin` (`metadata`, `capabilities`, `invoke`) and register your plugin in a `PluginRegistry` passed to `build_cu_provider_with_plugins`:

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

### State & media endpoints

| Surface | Endpoint / URI | Purpose |
| :--- | :--- | :--- |
| **Control plane** | `POST /` | AXP JSON-RPC (`session.open`, `axp.index`, `job.start`, `state.read`) |
| **Accessibility state** | `desktop://a11y` (via `state.read`) | Pruned desktop accessibility tree snapshot |
| **JPEG snapshot** | `GET /media/screen.jpg?q=75&max_w=1280` | On-demand resized JPEG frame (`q`: `1..=100`, `max_w`: `64..=3840`) |
| **WebSocket stream** | `GET /media/stream?q=75&max_w=1280&fps=10` | Continuous binary JPEG frames (`fps`: `1..=30`) |

## Supported backends

| Backend | Capture | Input | Accessibility | Shell | OS Requirement |
| :--- | :--- | :--- | :--- | :--- | :--- |
| `linux` | `scrot` / `import` | `xdotool` | AT-SPI2 | `sh` | Linux (X11 / XWayland) |
| `macos` | `screencapture` | JXA CoreGraphics | `AXUIElement` | `sh` | macOS |
| `windows` | Win32 / PowerShell | PowerShell / Win32 | UI Automation | PowerShell | Windows |
| `osworld` | Guest HTTP `/screenshot` | Guest HTTP `/execute` | Guest HTTP `/accessibility` | Guest HTTP | Any host + OSWorld VM |

## Install

Rust 1.85 or later is required.

```sh
cargo install axp-cu-server
```

Or add the library crate to an existing Rust project:

```sh
cargo add axp-cu
```

### Workspace crates & features

| Crate | Role | Features |
| :--- | :--- | :--- |
| `axp-cu` | Umbrella re-export crate | `reactive` *(default)*, `osworld` *(default)*, `linux`, `macos`, `windows`, `all-backends` |
| `axp-cu-core` | Core traits (`ScreenCapture`, `InputInjector`, `A11yReader`, `ShellExecutor`), `CuPlugin`, `PluginRegistry`, types, coherence, `CuError` | — |
| `axp-cu-reactive` | Reactive vision and grid target detection | — |
| `axp-cu-linux` | Linux desktop backend | — |
| `axp-cu-macos` | macOS desktop backend | — |
| `axp-cu-windows` | Windows desktop backend | — |
| `axp-cu-osworld` | OSWorld guest VM HTTP backend | — |
| `axp-cu-server` | Standalone app-agnostic AXP bridge server binary | — |
| `axp-cu-plugin-office` | Optional Layer-3 Office (`.xlsx`) plugin (`plugins/office`) | — |

## Server options

| Flag | Default | Purpose |
| :--- | :--- | :--- |
| `--backend` | `auto` | Computer-use backend (`auto`, `osworld`, `linux`, `macos`, `windows`) |
| `--vm-url` | `None` (uses `http://127.0.0.1:5000` for `osworld`) | OSWorld guest VM HTTP server URL |
| `--listen` | `127.0.0.1:7878` | TCP address to listen on |

## Security & coherence model

- **Zero `unsafe`:** Workspace-wide `unsafe_code = "deny"` and no `unwrap()`, `expect()`, or `panic!` in non-test code.
- **Input & script hardening:** Strict key/coordinate validation and escaping across PowerShell (`axp-cu-windows`), JXA (`axp-cu-macos`), and `xdotool` (`axp-cu-linux`).
- **Resource coherence:** Lock inspection and atomic save/reopen prevent torn reads/writes on shared files.
- **Control/media separation:** Raw JPEG frames travel over `/media/screen.jpg` and `/media/stream`, keeping binary payloads off the JSON-RPC control plane.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Join the Discord at <https://discord.gg/jBhFk9kHPg>.

## License

Apache-2.0. See [LICENSE](LICENSE).
