# Changelog

This changelog tracks what each axp-cu release adds, changes, and fixes.

Entries follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Releases follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
