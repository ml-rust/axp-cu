# Changelog

This changelog tracks what each axp-cu release adds, changes, and fixes.

Entries follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Releases follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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

- **Word documents.** The Office plugin can read `.docx` files with `office_inspect_doc` and edit them with `office_edit_doc`. The plugin replaces the original file only after the updated file is ready. When it replaces paragraph text, the new text uses the first explicit character formatting it finds in that paragraph.
- **Plugin selection.** The server accepts a repeatable `--plugin <NAME>` flag. Enable the Office plugin with `--plugin office`.
- **Screenshot caching.** Use `If-None-Match` with the previous `ETag` to get `304 Not Modified` when `/media/screen.jpg` is unchanged. The server refreshes its screenshot cache in the background after actions that can change the screen.
- **Screen changes.** Use `GET /media/delta?since=<seq>` to see which regions changed since a cached frame. Use `/media/stream?dedup=1` to skip repeated frames. Rust clients can use `compute_frame_delta` to find changed regions directly.

### Changed

- **Publishing.** The release workflow uses crates.io retry times when publishing hits a rate limit.

## [0.1.0] - 2026-12-15

### Added

- **Desktop backends.** Agents can use Linux, macOS, and Windows desktops or connect to an OSWorld guest VM. The OSWorld backend defaults to `http://127.0.0.1:5000`.
- **Computer-use server.** `axp-cu-server` accepts AXP JSON-RPC calls at `/` and exposes the desktop accessibility tree at `desktop://a11y`. Fetch screenshots at `/media/screen.jpg` or stream JPEG frames at `/media/stream`.
- **File operations.** Use `resource_inspect_state` to check whether an app uses a file. Use `resource_coherent_exec` to coordinate file changes with the app that has it open.
- **Excel workbooks.** The optional Office plugin can inspect `.xlsx` sheets with `office_inspect_sheet` and update cells with `office_edit_cells`.
- **Rust library.** The `axp-cu` crate exposes interfaces for screenshots, keyboard and mouse input, accessibility, and shell commands. Select platform backends and vision helpers through Cargo features. Use `CuPlugin` to add app-specific capabilities.
- **Visual targets.** `axp-cu-reactive` locates targets on a grid from image bytes or raw RGB pixels.

### Security

- **Rust safety.** The workspace denies unsafe Rust code.
- **Desktop input.** The Windows, macOS, and Linux backends check input before passing it to platform tools.
- **Protocol routes.** JPEG endpoints use `/media/*`. JSON-RPC commands use `/`.

[Unreleased]: https://github.com/ml-rust/axp-cu/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/ml-rust/axp-cu/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/ml-rust/axp-cu/releases/tag/v0.1.0
