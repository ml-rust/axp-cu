<div align="center">

# axp-cu

<h3>Hybrid computer-use engine built on AXP.</h3>

<p>
Structured accessibility, binary JPEG frame streaming, resource-coherent file operations, and GUI input — exposed over the <a href="https://github.com/ml-rust/axp">Agent Execution Protocol (AXP)</a>.
</p>

<p>
  <a href="#install"><strong>Install</strong></a>
  ·
  <a href="#quick-start"><strong>Quick start</strong></a>
  ·
  <a href="#platforms"><strong>Platforms</strong></a>
  ·
  <a href="#plugins"><strong>Plugins</strong></a>
  ·
  <a href="CONTRIBUTING.md"><strong>Contributing</strong></a>
  ·
  <a href="https://discord.gg/jBhFk9kHPg"><strong>Discord</strong></a>
</p>

<p>
  <img src="docs/assets/axp-cu-overview.svg" alt="Agent harnesses connect to axp-cu over AXP's JSON-RPC control plane and binary JPEG media plane, reaching Linux, macOS, Windows, and OSWorld backends." width="620">
</p>

</div>

## What it gives your agent

- **Structured accessibility** — Read the live desktop accessibility tree instead of guessing from pixels alone.
- **Binary JPEG media plane** — Stream or fetch resized frames without bloating JSON-RPC payloads.
- **Safe file & app coherence** — Inspect locks and coordinate app close/reopen around file edits.
- **Plugin extensibility** — Keep the core server app-agnostic and add domain workflows as plugins.

It does not bundle display servers or hidden drivers; each platform uses its native desktop permissions and tools.

## Install

Requires **Rust 1.85+**.

```sh
cargo install axp-cu-server
cargo add axp-cu
```

## Quick start

1. Check host permissions and screen-capture readiness:

```sh
axp-cu-server doctor
```

2. Start the server:

```sh
axp-cu-server --backend auto --listen 127.0.0.1:7878
```

```text
axp-cu-server listening on 127.0.0.1:7878 (backend: linux)
```

3. Connect your agent over AXP (`POST /`) to open a session and invoke capabilities (`ui_click`, `ui_type`, `ui_hotkey`, `ui_scroll`, `shell_exec`, `screen_capture`, `resource_inspect_state`, `resource_coherent_exec`).
4. Grab a live JPEG frame:

```sh
curl -sS "http://127.0.0.1:7878/media/screen.jpg?q=75&max_w=1280" -o screen.jpg
```

See [docs/API.md](docs/API.md) for full JSON-RPC payloads, WebSocket streaming, and CLI flags.

## Platforms

- **Linux** — Desktop session with native display/accessibility tools installed.
- **macOS** — Grant **Screen Recording** and **Accessibility** permissions to your terminal or binary.
- **Windows** — Standard Windows desktop session.
- **OSWorld** — Running OSWorld guest VM (`--backend osworld --vm-url http://127.0.0.1:5000`).

## Plugins

Application-specific capabilities live outside the core server in `plugins/`:

- `plugins/office` — `.xlsx` workbook and `.docx` document inspection and editing (`--plugin office`)
- `plugins/browser` — Chrome DevTools Protocol (CDP) browser automation (`--plugin browser`)

You can also build and mount your own plugins — see [docs/PLUGINS.md](docs/PLUGINS.md).

## Documentation

- [API & CLI Reference](docs/API.md) — JSON-RPC methods, capability arguments, media endpoints, and server flags.
- [Plugins Guide](docs/PLUGINS.md) — First-party plugins and writing custom `CuPlugin` extensions.

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md), or join [Discord](https://discord.gg/jBhFk9kHPg).

Licensed under Apache-2.0. See [LICENSE](LICENSE).
