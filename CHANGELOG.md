# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Native OS raw-capture and input fast paths across `axp-cu-macos`, `axp-cu-linux`, and `axp-cu-windows` (with automatic fallback to CLI capture/input paths).
- `axp-cu-core`: `RawFrame`, `DisplayGeometry`, `ScreenCapture::capture_raw()`, and `LumaGrid` fast downsampled change detection.
- `axp-cu-server`: raw-frame `MediaCache` integration, `LumaGrid` pre-filtering, `/media/screen.jpg` geometry and sequence headers (`X-Frame-Seq`, `X-Image-Width`, `X-Image-Height`, `X-Display-Width-Pt`, `X-Display-Height-Pt`, `X-Display-Scale`), optional `frame_seq` staleness guard (`stale_target`) on `ui_click` and `ui_scroll`, `--dry-run` validation mode, and `axp-cu-server doctor [--json]` diagnostics subcommand.
- `axp-cu-plugin-browser` (`plugins/browser`): optional Layer-3 CDP browser automation plugin (`--plugin browser`, feature `plugin-browser`) exposing 8 `browser_*` capabilities (`browser_tabs`, `browser_navigate`, `browser_dom_snapshot`, `browser_click`, `browser_type`, `browser_eval`, `browser_screenshot`, `browser_wait`) with `AXP_CU_CDP_URL` configuration and loopback-only SSRF protection (`AXP_CU_CDP_ALLOW_REMOTE=1`).

### Security

- Redacted and pruned password / secure text fields from desktop accessibility snapshots across `axp-cu-linux`, `axp-cu-macos`, `axp-cu-windows`, and `axp-cu-osworld`, as well as `browser_dom_snapshot`.

## [0.2.0] - 2026-12-15

### Added

- `axp-cu-core`: tile-based `frame_delta` computation (`PixelFormat`, `DirtyRect`, `FrameDeltaConfig`, `FrameDelta`, `compute_frame_delta`, `hash_frame`).
- `axp-cu-server`: `MediaCache` with single-flight generation tracking, `ETag`/`If-None-Match` (`304 Not Modified`) on `/media/screen.jpg`, `GET /media/delta?since=<seq>`, `/media/stream?dedup=1`, post-action async prefetch, and repeatable `--plugin <NAME>` CLI flag (`--plugin office`).
- `axp-cu-plugin-office`: `.docx` support (`office_inspect_doc`, `office_edit_doc`) with multi-run XML preservation and atomic coherence.

### Changed

- CI/Release: `Retry-After` handling on crates.io 429 rate limits.

## [0.1.0] - 2026-12-15

### Added

- `axp-cu` umbrella crate re-exporting core traits, reactive vision helpers, and platform backends behind feature flags (`reactive`, `osworld`, `linux`, `macos`, `windows`, `all-backends`).
- `axp-cu-core`: core computer-use traits (`ScreenCapture`, `InputInjector`, `A11yReader`, `ShellExecutor`), Layer-3 plugin seam (`CuPlugin`, `PluginRegistry`, `PluginMetadata`, `PluginCapabilitySpec`), typed geometry/button/key/screenshot models, coherence primitives, and structured `CuError`.
- `axp-cu-reactive`: reactive vision and grid target detection (`DetectedTarget`, `GridSpec`, `detect_grid_target_from_bytes`, `detect_grid_target_from_rgb`).
- `axp-cu-linux`: Linux desktop backend (`xdotool`, `scrot`/`import`, AT-SPI2 accessibility tree with delta deduplication).
- `axp-cu-macos`: macOS desktop backend (`screencapture`, JXA CoreGraphics input & `AXUIElement` accessibility).
- `axp-cu-windows`: Windows desktop backend (PowerShell / Win32 screen capture, input injection, and UI Automation accessibility).
- `axp-cu-osworld`: OSWorld guest VM HTTP backend (`http://127.0.0.1:5000` default).
- `axp-cu-server`: app-agnostic AXP bridge server (`axp-cu-server --backend auto|osworld|linux|macos|windows --vm-url <URL> --listen <ADDR>`) exposing the AXP JSON-RPC control plane (`/`), `desktop://a11y` state provider, binary JPEG media endpoints (`/media/screen.jpg` and `/media/stream`), 8 core capabilities including resource coherence (`resource_inspect_state`, `resource_coherent_exec`), and `build_cu_provider_with_plugins` for mounting `CuPlugin` extensions.
- `axp-cu-plugin-office` (`plugins/office`): optional Layer-3 `CuPlugin` providing `.xlsx` inspection and coherent cell editing (`office_inspect_sheet`, `office_edit_cells`).

### Security

- Workspace-wide `#![forbid(unsafe_code)]` / `unsafe_code = "deny"` and zero `unwrap()`/`expect()`/`panic!` in non-test code.
- Input validation and shell/script injection hardening across PowerShell (`axp-cu-windows`), JXA (`axp-cu-macos`), and `xdotool` (`axp-cu-linux`).
- Strict separation of the binary JPEG media plane (`/media/*`) from the JSON-RPC control plane.

[Unreleased]: https://github.com/ml-rust/axp-cu/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/ml-rust/axp-cu/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/ml-rust/axp-cu/releases/tag/v0.1.0
