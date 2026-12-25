# Changelog

This changelog tracks what each axp-cu release adds, changes, and fixes.

Entries follow [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Releases follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed
- **Windows number boxes and fields such as "Shipping" show their value again.** The accessibility tree hides values of PIN fields, but matched the letters "pin" anywhere in the control type or label. Every `Spinner` control and labels such as "Shipping" or "Opinion" therefore appeared empty. "pin" now has to start or end a word ("PIN", "userpin", "PinCode"), and ordinary words such as "Shipping" and "Pinned" do not count. An edit field with "pin" elsewhere in its label is also hidden while it holds 4 to 8 digits. Password fields stay hidden.
- **Accessibility events on Linux survive a slow or restarted accessibility service.** The event listener registered once, at server start, with 250 ms per call. If the service was busy or not running yet, or its bus connection closed later, the server received no accessibility events until it was restarted, so `desktop://a11y` could miss newly opened windows. The listener now keeps trying in the background and refreshes the tree after it connects.
- **Accessibility tree no longer goes stale after windows open or close.** OS accessibility events that arrived while the tree was being refreshed, or within 450 ms afterwards, were dropped, so `desktop://a11y` could keep serving a tree without a newly opened window until the next event or action. These events are now deferred to a follow-up refresh, with a growing delay when refreshes find nothing new.
- **Accessibility reads no longer return an old tree indefinitely.** `desktop://a11y` and `desktop://scene` served the cached tree until an event or action marked it as changed. Changes that produce no such event, such as moving a window or an application updating its own text, stayed invisible, and clicks used the old positions. A cached tree older than one second is now read again.
- **Typing through the clipboard on Windows no longer pastes the previous clipboard content.** When another program kept the clipboard busy, `ui_type` in clipboard mode still pressed Ctrl+V, and Enter if requested, and reported success. It now checks that the clipboard holds the text before pasting and returns an error otherwise. The old content is also restored later, so that a slow program does not paste it.

## [0.20.0] - 2026-12-22

### Added
- **Native image responses over MCP.** Desktop and browser screenshots (`screen_capture`, `screen_observe`, `screen_crop`, and `browser_screenshot`) are now delivered as native MCP image blocks instead of raw base64 text, keeping tool responses compact and directly viewable by MCP clients.
- **JPEG quality option for browser screenshots.** `browser_screenshot` now accepts an optional `quality` setting (`1`–`100`) when capturing JPEG images so full-page captures stay fast and lightweight.
- **Automatic compression for oversized full-screen captures.** Full-screen screenshots larger than 4 MiB (such as 4K or Retina PNGs) are automatically compressed to JPEG so MCP clients still receive a clear image instead of having it dropped.

### Changed
- **Upgraded to AXP 1.0.0-beta.6.** Updated the underlying AXP runtime and transport for native MCP image handling, stricter wildcard rejection in tool permissions, and richer execution context.
- **Consistent screenshot response format.** All desktop and browser screenshot tools now use the same `mime_type` and `image_base64` fields, and large image encoding now runs on background worker threads so the server stays responsive during captures.

### Fixed
- **Accurate screenshot documentation.** Updated the API and plugin guides so `screen_observe`, `screen_crop`, and `browser_screenshot` list their real options and explain native MCP image delivery.

## [0.19.0] - 2026-12-21

### Added
- **Concurrent session limits.** Added `--max-sessions <N>` to cap how many sessions can stay open at once, including automatic MCP sessions, preventing runaway client connections from exhausting host resources.

### Changed
- **Upgraded to AXP 1.0.0-beta.5.** Updated the underlying AXP runtime and transport for improved host validation, session limits, and discovery behavior.
- **Cleaner server discovery and MCP identity.** The server now advertises only the capabilities it actually provides (removing unused artifact and terminal-channel entries), includes a ready-to-run desktop quickstart guide on the discovery endpoint, and identifies itself cleanly as `axp-cu` to MCP clients.
- **Strict desktop-only sessions.** Because `axp-cu-server` is a desktop bridge rather than a filesystem sandbox, sessions can no longer attach host workspace folders, and `--allowed-host` now validates and normalizes hostnames and IPv6 addresses at startup (rejecting entries that include port numbers).

### Fixed
- **Consistent host checking across live streams and media endpoints.** IPv6 addresses, uppercase hostnames, and trailing dots in `Host` headers are now handled consistently across the control plane, media routes, and WebSocket streams, with clearer rejection messages.
- **Working session examples in discovery and API docs.** Updated the documented and advertised session-open examples so follow-up tool calls and desktop state reads work out of the box.

## [0.18.0] - 2026-12-20

### Added
- **Constrained Whisper language detection & primary-language bias.** Multilingual speech transcription can now be restricted to a ranked list of allowed languages (for example, `["en", "ms"]`) with an optional primary-language bias so accented speech is not mis-detected as another language. Both `voice_transcribe` and the new `transcribe_pcm_f32_with_options` API also return the detected language alongside the transcript.
- **Session capability limits and approval gates.** Added `--max-capability` to cap which tools any session (including automatic MCP sessions) can request, and `--approve` to pause sensitive actions until explicitly approved via `job.respond`. Unsupported wildcards and unknown tool names fail fast at startup.
- **Read-only and destructive tool hints.** Every built-in desktop tool and plugin capability now publishes safety annotations (`read_only`, `idempotent`, `destructive`), surfacing accurate `readOnlyHint` and `destructiveHint` metadata over `/mcp` and `axp.describe`.

### Changed
- **Updated AXP and voice runtimes.** Upgraded to AXP `1.0.0-beta.4` (`axp-core` / `axp-transport` `0.11.0-beta.4`) and `voxr 0.13` / `boostr 0.15`, delegating constrained Whisper language detection directly to `voxr`.

### Fixed
- **Accurate safety classification for `browser_wait`.** Because `browser_wait` can evaluate arbitrary JavaScript expressions, it is no longer classified as read-only.

## [0.17.1] - 2026-12-19

### Fixed
- **Silent Windows background commands.** Focusing windows, reading the clipboard, running shell commands, and opening files or links on Windows no longer flash an empty console window.
- **Safer file and link launching.** Paths and URLs containing curly quotes are now escaped safely on Windows, and background launcher processes on Linux and macOS are cleaned up cleanly when they finish.
- **Linux window capture and listing timeouts.** Wayland window captures and X11 window listing now enforce timeouts and terminate stalled helper processes instead of hanging.
- **More reliable Windows startup timeouts.** Window focus and accessibility permission checks on Windows now allow more time for cold startup under system load.

## [0.17.0] - 2026-12-18

### Added
- **Window-scoped capture (`ScreenCapture::{capture_window, capture_window_raw}`).** Added per-window PNG and raw pixel capture across `axp-cu-core`, `HostBackend`, `CuBackend`, Linux (X11 `GetImage` with `BadMatch` clipped fallback and Wayland `grim`), macOS (`xcap::Window` with monitor scale factor), Windows (`xcap::Window` with HiDPI display geometry), and OSWorld (`import -window` with host-side cropped `/screenshot` fallback).
- **Window-scoped accessibility (`A11yReader::read_a11y_for_window`).** Added per-window accessibility tree snapshots across Linux (AT-SPI2 bus `GetConnectionUnixProcessID` + frame scoring with `a11y_refs` preservation), macOS (`AXUIElement::application(pid)` with fail-closed permissions and password redaction), Windows (UIA `ElementFromHandle` on `UiaWorker`), and OSWorld (filtered AT-SPI XML subtree with entity unescaping and password redaction).
- **Process start-time identity (`WindowInfo.process_start_time_ms`).** Added `#[serde(default)] pub process_start_time_ms: Option<u64>` to `WindowInfo` for PID-reuse detection across turns, populated on Linux (`/proc/<pid>/stat` + `/proc/stat` `btime`), macOS & Windows (`sysinfo`), and OSWorld, plus `parse_window_id_u64` and `window_id_matches` helpers in `axp-cu-core` with hex/decimal cross-matching.

## [0.16.0] - 2026-12-18

### Added
- **Multi-engine neural TTS (`axp-cu-plugin-voice`).** Added Kokoro-82M (`kokoro`), VITS/MMS-TTS (`tts`), and VoxCPM2 (`voxcpm`) synthesis backends with `tts-all` convenience feature, automatic checkpoint detection, `wgpu` GPU execution with panic-free CPU fallback, in-memory (`TtsSynthesizer`, `synthesize_pcm_f32`) and streaming (`synthesize_stream`) Rust APIs, `voice_tts_voices`, and `voice_smart_turn` plugin capabilities.
- **Async voice wrappers and feature passthrough parity.** Added `spawn_blocking` async helpers (`transcribe_pcm_f32_async`, `TtsSynthesizer::{load_async, synthesize_async}`, `synthesize_pcm_f32_async`, `SmartTurnDetector::{load_async, predict_turn_end_async}`) and matching feature flags on `axp-cu` (`voice-*`, `voice-all`) and `axp-cu-server` (`plugin-voice`, `plugin-voice-{whisper,tts,kokoro,voxcpm,vad,smart-turn,wgpu,full}`).
- **Per-backend `A11yReader::focused_node()`.** Implemented `focused_node()` across Linux, macOS, Windows, and OSWorld backends, including native password redaction on macOS and Windows.

### Changed
- **Zero-copy `PreprocessedAudio` buffers and fallback observability.** Changed `vad_pcm`, `turn_pcm`, and `asr_pcm` from `Vec<f32>` to `Arc<[f32]>` to eliminate redundant full-buffer clones (callers moving a `Vec<f32>` call `.to_vec()`) and added `enhance_fallback: bool`.
- **Voice cache concurrency and client reuse.** Updated `SingleSlotCache` with a zero-syscall raw-key fast path, non-blocking model loads, and generation-fenced `clear()`, and cached `CpuClient` inside `CachedWhisperRuntime::Cpu` and `CachedVad`.

### Fixed
- **VITS default voice resolution.** Omitting `voice` or passing `"default"` in `voice_speak` now resolves the loaded checkpoint's canonical default voice instead of rejecting literal `"default"`.
- **`voice_speak` voice-ID path-traversal hardening.** Restricted `voice_speak` to bare voice IDs, rejecting path separators, `..`, `:`, `\0`, and model file suffixes (`.safetensors`, `.pt`, `.pth`).
- **Non-blocking Linux `ydotool` probing.** Bounded `ydotool --version` checks with a timeout and moved socket/metadata probing onto `spawn_blocking` in Linux `check_permissions()`.
- **FP16 Whisper `wgpu` loading and TTS `config.json` validation.** Whisper directory loading on `wgpu` now casts checkpoints to `F32` cleanly, and malformed TTS `config.json` files now fail with `CuError::InvalidInput` instead of falling through to layout heuristics.

## [0.15.0] - 2026-12-18

### Added
- **Semantic end-of-turn detection (`smart-turn` feature).** Added `SmartTurnDetector`, `SmartTurnConfig`, and `TurnEndPrediction` in `axp-cu-plugin-voice` (and re-exported via `axp-cu`'s new `voice` and `smart-turn` features), powered natively by `voxr 0.12` / `boostr 0.14` (`SmartTurnBundle`) with CPU and optional `wgpu` GPU execution, automatic CPU fallback, and model cache clearing via `clear_model_caches()`.
- **Turn audio preprocessing and causal streaming denoising.** Added `PreprocessMode`, `PreprocessedAudio`, and `preprocess_turn_audio()` (`raw`, `hpf`, `hpf_gated_norm`, `voxr_enhance`, `streaming_denoise`, `dual_path`), re-exported `voxr::enhance::{EnhanceReport, HighpassFilter, StreamingDenoiser, StreamingDenoiserOptions}`, and added the `voice_eval` multi-voice evaluation example in `axp-cu-plugin-voice`.
- **Cursor-drift disarm for LLM waits.** Added `UserTakeoverMonitor::disarm_cursor_drift()` in `axp-cu-core` so callers can clear expected-cursor drift checks during multi-second LLM round-trips without stopping the monitor or disarming `DoubleEscape`.

### Fixed
- **Windows and macOS active-window identity metadata.** `active_window()` in `axp-cu-windows` and `axp-cu-macos` now populates `window_id`, `app_name`, and `pid` from the active OS window (matching `list_windows()`), letting callers distinguish real window switches from browser tab title updates.
- **Dynamic VAD chunk size reporting.** `StreamingVadGate::chunk_samples()` now reports the active gate's configured chunk size instead of hardcoding `512`.

## [0.14.0] - 2026-12-17

### Added
- **AXP 1.0 protocol support.** Upgraded the server stack to AXP 1.0 (`1.0.0-beta.1` / `0.11.0-beta.1`) with configurable minimum protocol version enforcement, optional code-job support, and desktop vendor profile negotiation (`x-axp-cu.desktop`).
- **Built-in MCP endpoint with zero-config local sessions.** Passing `--mcp` now exposes desktop tools and accessibility/monitor state resources directly over `/mcp`, with automatic loopback session setup and strict default tool grants.
- **Durable session state and local discovery.** Added `--state-dir` and `--host-id` so sessions survive server restarts, idle-session cleanup (`--session-idle-timeout-secs`), and automatic local endpoint discovery for local AXP clients (opt-out via `--no-local-discovery`).
- **Authentication and allowlist controls.** Added `--bootstrap-token` (or `AXP_BOOTSTRAP_TOKEN`) for session authentication, `--allowed-host` for reverse-proxied or non-loopback `Host` headers, and `--channel-allowed-origin` for desktop WebView and browser clients.

### Fixed
- **DNS rebinding and WebSocket origin hardening.** Enforced `Host` validation across all media, session, and desktop channel endpoints, tightened loopback `Origin` parsing, required explicit allowlisting for non-loopback WebSocket origins, rejected duplicate auth headers, and capped inbound `/media/stream` frames to 64 KiB.
- **Fail-closed non-loopback startup.** Non-loopback bindings now require a bootstrap token before the server starts, and empty `--bootstrap-token`, `--state-dir`, or `--host-id` values fail fast at startup.

## [0.13.0] - 2026-12-17

### Added
- **Richer accessibility context and spatial queries.** Accessibility snapshots now track whether each element is editable or focused, carry a monotonic generation counter for staleness checks, and support direct lookup by ID, innermost hit-testing at a coordinate, active-focus lookup, and nearby static-text extraction for safer web and dialog targeting.
- **Safer user-takeover handling and targeted screen streaming.** The takeover monitor can now suppress false double-Escape triggers during agent-sent Escape hotkeys and pause/resume cleanly while waiting on user confirmation prompts. Screen streams can now target a specific monitor and pause polling during idle waits without tearing down the stream.
- **Noise-tolerant structural screen hashing.** Added a quantized structural luma hash that ignores menu-bar/taskbar clock updates and single-pixel caret blinks while still catching real UI changes.
- **Graduated repeat-loop protection.** The reactive repeat guard now tracks drag actions, detects 2-step and 3-step oscillation cycles, enforces optional per-window action rate limits, and surfaces graduated stall, oscillation, and rate-limit verdicts for tiered escalation.

### Fixed
- **macOS Retina multi-monitor coordinates and accessibility metadata.** Primary screen capture now scales negative-origin Retina display offsets to physical pixels consistently, and native macOS accessibility trees report editable and focused states.
- **Windows UI Automation duplicate IDs and text roles.** Duplicate element IDs now match compact snapshot formatting so background invoke and set-value calls resolve reliably, static text labels are clearly distinguished from editable fields, and cached focus and read-only states are populated.
- **Linux Wayland input fallback and AT-SPI2 focus state.** XInput2 hardware input listening is now gated to X11 sessions so Wayland sessions keep their takeover fallback active, and Linux accessibility trees now report editable and focused states accurately.

## [0.12.1] - 2026-12-17

### Added
- **GPU-accelerated Whisper, GGUF auto-detection, and stateful Silero VAD streaming gate (`axp-cu-plugin-voice`).** Upgraded to `voxr 0.11` and `boostr 0.13`, added the opt-in `wgpu` feature with automatic GPU-to-CPU fallback (`WhisperBackend::wgpu_or_cpu`), added `.gguf` file and directory auto-detection alongside in-memory `transcribe_pcm_f32()`, and exported `StreamingVadGate` / `VadGateEvent` wrapping `voxr::vad::VadStreamGate` for 512-sample (16 kHz) pre-stream speech gating.

## [0.12.0] - 2026-12-17

### Added
- **Zero-spawn native macOS accessibility and event push.** `axp-cu-macos` now reads the accessibility tree, invokes elements (`a11y_invoke`), and sets field values (`a11y_set_value`) directly via macOS Accessibility APIs with per-element timeouts, `AXRole`+`AXSubrole` password redaction, and automatic `osascript` fallback, plus a native focus-change event watcher (`subscribe_a11y_events`) bringing all three desktop operating systems to native accessibility parity.
- **Wayland XDG Desktop Portal capture and input on Linux.** `axp-cu-linux` now uses `org.freedesktop.portal.Screenshot` via pure-Rust `ashpd` (enabled by default via `wayland-portal`) with a bounded timeout and automatic fallback to `grim`/`spectacle`/`gnome-screenshot`, plus opt-in `RemoteDesktop` + `ScreenCast` portal input (`AXP_CU_WAYLAND_PORTAL_INPUT=1` or `with_wayland_portal_input(true)`) using native Linux evdev keycodes and pointer events.
- **Native `axp.channel` 0.1 binary frame stream (`GET /channel/desktop`).** `axp-cu-server` now exposes an RFC 0003 binary WebSocket channel using `axp_proto` binary framing and `Hello`/`Ack`/`End` control frames, streaming resized JPEG frames, optional H.264 Annex-B NAL units (`--features video-h264`), and incremental `a11y/delta` lines with sliding-window backpressure and latest-frame-wins coalescing alongside authenticated upstream capability dispatch.

### Fixed
- **WebSocket authentication documentation.** Aligned `/ws/session` client message examples and required auth headers (`Authorization: Bearer <cap_token>` and `X-Axp-Session-Id`) in `docs/API.md` with the server implementation.

## [0.11.0] - 2026-12-16

### Added
- **Multi-monitor enumeration and targeted capture.** Added `MonitorInfo` and `ScreenCapture::{list_monitors, capture_monitor, capture_monitor_raw}` across Linux (X11 RandR and Wayland), macOS, Windows, OSWorld, and `HostBackend`, plus `desktop://monitors`, `screen_monitors`, and `GET /media/screen.jpg?monitor=<id>` (isolated from the primary frame cache) in `axp-cu-server`.
- **Event-driven OS accessibility push.** Added `A11yEvent`, `A11yEventKind`, `A11yEventSubscription`, and `A11yReader::subscribe_a11y_events` with native Linux D-Bus AT-SPI2 signal subscriptions (`zbus`, zero new crates) and native Windows UI Automation focus-change listeners on the dedicated MTA worker thread.
- **Server-side debounced accessibility push.** `axp-cu-server` now subscribes to OS accessibility events on startup and proactively refreshes `A11yCache` (with 120 ms trailing debounce and 450 ms post-refresh self-trigger cooldown) so `/ws/session` clients receive live UI updates even when changes happen outside AXP actions.
- **Wayland capture, window management, and `ydotool` hardening on Linux.** Added KDE `spectacle` and GNOME `gnome-screenshot` fallbacks using private `0700` temp directories, pure-Wayland `list_windows` / `focus_window` support for Hyprland and Sway with strict window-ID validation, and `check_permissions()` diagnostics for world-writable `/tmp/.ydotool_socket` and incompatible `ydotool 0.1.x`.

## [0.10.0] - 2026-12-16

### Added
- **Hardware-vs-synthetic user takeover detection on Linux (X11 XI2).** `axp-cu-linux` now listens to XInput2 raw input events and filters out `XTEST`/virtual slave devices, eliminating false takeover triggers during agent mouse drags while detecting physical user mouse movement and keystrokes immediately without polling.
- **Monotonic takeover fencing (`generation_id`).** `UserTakeoverMonitor` and `TieredController` now fence in-flight decisions with an atomic `generation_id` so stale actions computed before a user takeover or pause are rejected automatically.
- **Cancellation-safe RAII input cleanup (`OwnedInputGuard`).** Added `OwnedInputGuard<B>` and LIFO `InputState::drain_lifo()` in `axp-cu-core` plus `InputInjector::mouse_up_current()` so held keys and mouse buttons release cleanly in reverse press order even if an async task is cancelled mid-drag, plus mid-chord rollback on Windows hotkeys.
- **Observation-aware repeat-loop guard (`RepeatGuard`).** `axp-cu-reactive` now detects stuck click/action loops (blocking after 3 identical actions on an unchanged screen while allowing up to 12 legitimate repeating clicks on changing UIs like scrollbars and steppers) and automatically escalates to the planner.
- **OS-predicate-first post-action verification (`PostActionCheck`).** Added `ProbeTarget`, `capture_pre_action`, and `verify_post_action` in `axp-cu-core` so callers can verify `WindowTitleContains`, `ActiveWindowChanged`, `ClipboardDigestChanged`, and `PatchChanged` in milliseconds before spending an LLM turn.
- **Zero-spawn native Windows UI Automation (`uiautomation`).** `axp-cu-windows` now runs a dedicated MTA COM worker thread with `UICacheRequest` batching for `read_a11y`, `a11y_invoke`, and `a11y_set_value` (with automatic PowerShell fallback), removing subprocess spawn overhead on Windows while keeping Tokio's blocking pool unpoisoned.

## [0.9.0] - 2026-12-16

### Added
- **User-takeover safety monitor.** `axp-cu-core` now provides `UserTakeoverMonitor` to detect physical user mouse drift (with in-flight agent drag suppression) and global double-Escape killswitch presses (`ScreenCapture::is_escape_pressed`), letting desktop apps pause automation immediately when a human takes over.
- **Pre-click pixel-patch verification.** Added `verify_patch(frame_a, frame_b, x, y, config)` in `axp-cu-core` so library callers can verify local pixels around a target coordinate did not shift between planning and click injection without full-frame allocation.
- **Continuous change-gated frame stream.** Added `ScreenStream` in `axp-cu-core` to keep the latest `RawFrame` warm in memory via a `tokio::sync::watch` channel (~0 ms on-demand reads) with luma-grid change-gating and adaptive idle backoff.
- **Structured OS permissions check API.** Added `PermissionReport` (`PermissionState`, `PermissionCheck`) and `ScreenCapture::check_permissions()` across Linux, macOS, Windows, OSWorld, `HostBackend`, and `axp-cu-server doctor` so embedders can inspect Screen Recording, Accessibility, and Input readiness without platform FFI boilerplate.
- **Focus-free background accessibility actions.** Added `A11yReader::a11y_invoke` and `a11y_set_value` with native Linux D-Bus AT-SPI2 support (`Action.DoAction` / `EditableText.SetTextContents`) and `ui_a11y_invoke` / `ui_a11y_set_value` capabilities in `axp-cu-server`.
- **Cached `desktop://scene?since=<seq>` reads.** `desktop://scene` now includes a monotonic `seq` and short-circuits unchanged frames (`{"seq": ..., "unchanged": true}`) before running OCR or window/cursor probes.

## [0.8.0] - 2026-12-16

### Added
- **Pure-Rust local OCR (`qppocr`).** Enabled by default in `axp-cu-reactive` with Apache-2.0 PP-OCRv6 model support (`Tiny` and `Small` tiers, zero C++/Python dependencies), plus `candidates_from_ocr`, `merge_candidates`, and `OcrBox` for canvas, web, and game UIs where accessibility trees are empty.
- **Universal UI scene compartmentalization (`analyze_scene`).** Classifies any desktop GUI or game screen into weighted regions (`ForegroundModal`, `PrimaryContent`, `Chrome`, `Peripheral`, `Background`) in under 100 µs with zero LLM calls, detecting dimmed-backdrop modals and boost-ranking active foreground controls ahead of dimmed background or peripheral distractors.
- **Server `desktop://scene` state provider & optional OCR fallback.** `axp-cu-server` now exposes `desktop://scene` (`?format=lines|json&ocr=auto|on|off`) and `--ocr-models-dir` / `--ocr-tier` (or `AXP_CU_OCR_MODELS_DIR`), bringing compartmented scene analysis and optional local OCR directly to remote AXP clients and OSWorld agents.
- **Full default feature set.** `axp-cu` now enables `axp-cu-reactive` (including `qppocr` OCR) and native host backends by default for zero-boilerplate embedding.

## [0.7.0] - 2026-12-16

### Added

- **One-line host backend auto-selection.** `axp_cu::HostBackend::new()` automatically selects the native Linux, macOS, or Windows backend at compile time and implements all six core desktop traits without platform `#[cfg]` boilerplate.
- **Cross-platform clipboard and window management.** Added `Clipboard` (`read_clipboard`, `write_clipboard`) and `WindowManager` (`list_windows`, `focus_window`, plus `match_window`) across Linux, macOS, Windows, OSWorld, `HostBackend`, and `axp-cu-server`.
- **Library-level ROI cropping and coordinate ruler.** Moved `crop_frame`, `render_echo_crop`, and the 28 px coordinate ruler into `axp-cu-core` so in-process callers can crop raw frames without running `axp-cu-server`.
- **Model-agnostic System-1 action policies and tiered execution.** `axp-cu-reactive` now provides `ActionCandidate`, `candidates_from_a11y`, `ActionPolicy`, `PolicyDecision`, `LabelMatchPolicy`, `TieredController` (Tier 0 rules → Tier 1 policy → Tier 2 escalation), and zero-pixel-blob `TrajectoryRecord` logging for offline training.

### Fixed

- **Strict subprocess error checking and cleanup.** Checked non-zero exit codes across OSWorld clipboard/window calls and Windows clipboard/focus calls, added `kill_on_drop(true)` on timed-out window-focus commands, and made `PolicyDecision::should_escalate` NaN-safe.

## [0.6.0] - 2026-12-16

### Added

- **Native Rust Linux accessibility.** `axp-cu-linux` now reads desktop accessibility trees directly over D-Bus AT-SPI2 using pure Rust (`zbus`) with active-application prioritization and per-app traversal budgets, removing the requirement for `python3-gi` / `pyatspi` (while retaining it as a fallback).
- **Library-level JPEG capture, dimensions, and settle helpers.** `axp-cu-core` now exposes `Screenshot.width`/`height` and `Screenshot::dimensions()`, non-blocking `encode_resized_jpeg` / `capture_jpeg(backend, max_width, quality)`, and `wait_for_frame_settle` for in-process callers without going through `axp-cu-server`.
- **Cross-platform detached launcher.** Added `open_target` in `axp-cu-core` (and OSWorld backend) to launch URLs and files without hanging on GUI apps such as Chrome, using safe encoded PowerShell invocation on Windows.

### Fixed

- **W3C key-name parity across all four backends.** Normalized `ArrowUp`, `ArrowDown`, `ArrowLeft`, `ArrowRight`, `Enter`, `Esc`, `Backspace`, `Space`, punctuation aliases, and `Cmd`/`Meta`/`Super` modifiers consistently across Linux, macOS, Windows, and OSWorld.
- **Windows hotkey and SendKeys handling.** Fixed uppercase single-letter SendKeys tokens (`ctrl+C`), rejected mixed `keybd_event`/SendKeys hotkeys cleanly, and passed `KEYEVENTF_EXTENDEDKEY` for Windows/arrow/navigation keys.

## [0.5.0] - 2026-12-16

### Added

- **Bidirectional WebSocket session channel.** Connect to `GET /ws/session` with `Authorization: Bearer <token>` and `X-Axp-Session-Id` headers to stream live screen frames and accessibility deltas while sending capability calls over a single socket. Enforces same-origin/loopback CSWSH checks, rejects URL token parameters, caps per-socket concurrency, and releases held inputs automatically on disconnect.
- **Compact line-formatted accessibility.** Append `?format=lines` to `desktop://a11y/compact` or `desktop://a11y/delta?since=<seq>` for compact, one-node-per-line output that cuts accessibility prompt tokens dramatically while keeping default JSON responses backwards-compatible.
- **Window-relative coordinates and multi-waypoint drags.** Use `coord_space: "window_norm"` (`[0..1000]` relative to the active window) across pointer tools, draw polylines and strokes with `ui_drag_path`, and request `diff_crop: true` alongside `verify_visual: true` for a 1:1 lossless crop of the changed screen region.

### Fixed

- **Backend forwarding and cross-platform parity.** Forwarded all extended pointer, keyboard, cursor, and active-window methods through the unified server backend, preferred focused windows on macOS and Windows, added `active_window()` and single-RTT atomic `mouse_drag_path` to OSWorld, and replaced blocking sleep in default `mouse_drag_path` with async sleep.
- **Non-zero monitor origin crops and escaping.** Fixed `diff_crop` on displays with non-zero physical origins and properly escaped backslashes and roles in line-formatted accessibility output.

## [0.4.0] - 2026-12-16

### Added

- **Precision zoom-crop and observation.** Use `/media/crop` or `screen_crop` to fetch a lossless region crop with an optional 28 px coordinate ruler, `/media/history` for recent frame metadata, and `screen_observe` for active window, cursor position, and display geometry in one call.
- **Post-action visual verification.** Pass `verify_visual: true` and `echo_crop: true` to `ui_click`, `ui_drag`, `ui_type`, `ui_key_press`, or `ui_hotkey` to confirm screen changes with dirty rectangles and a post-click verification crop. `ui_click` also supports `hover_ms` and `stale_mode` (`structural`, `strict`, or `off`) so animations do not trigger false stale-target aborts.
- **Full mouse, keyboard, Unicode, and game input.** Added `ui_mouse_move`, `ui_mouse_down`, `ui_mouse_up`, `ui_drag`, `ui_key_press`, `ui_key_down`, `ui_key_up`, `ui_release_all`, and `ui_mouse_move_rel`, plus clipboard-backed Unicode typing and automatic key/button release on server shutdown.
- **Model-agnostic visual grounders.** `axp-cu-reactive` now provides a pluggable `Grounder` trait with opt-in `remote` (OpenAI-compatible endpoint) and `onnx` (local ONNX model via `tract-onnx`) adapters.
- **PowerPoint presentations.** The Office plugin can now read slides with `office_inspect_slides` and update text or formatting with `office_edit_slides` (`.pptx`).
- **Voice plugin and H.264 streaming.** Enable `--features plugin-voice --plugin voice` for audio inspection, resampling, speech-to-text, text-to-speech, and voice-activity detection backed by `voxr`. Enable `--features video-h264` for H.264 video streaming at `/media/stream?codec=h264`.

### Changed

- **Browser Shadow DOM support.** `browser_dom_snapshot` and `browser_click` now traverse open Shadow DOM roots natively while redacting password attributes on custom elements.
- **HiDPI and multi-monitor coordinates.** Separated physical and logical display geometry, added a PerMonitorV2 Windows manifest, and enabled signed multi-monitor coordinates and `coord_space: "image"` mapping.
- **Minimum supported Rust version.** Raised MSRV to Rust 1.95 and updated `axp` protocol dependencies to `0.10`.

### Fixed

- **Cross-platform key handling and cache invalidation.** Normalized arrow, space, and punctuation key aliases across Windows and OSWorld, invalidated screenshot and accessibility caches after held mouse/key actions, and prevented `office_edit_slides` from closing unrelated LibreOffice windows.

## [0.3.1] - 2026-12-15

### Fixed

- **Browser settings navigation.** `browser_navigate` and `browser_tabs` now allow `chrome://settings` (including subpaths such as `chrome://settings/cookies`) and `about:blank` while continuing to block `chrome://extensions`, `chrome://flags`, `chrome-extension://`, `file://`, `javascript:`, and `data:` URLs.
- **Browser tab identifier compatibility.** Browser plugin capabilities now accept `tab_id` as a fallback alias when `target_id` is omitted.

## [0.3.0] - 2026-12-15

### Added

- **Native OS capture and input.** Linux, macOS, and Windows backends now capture screens and send mouse and keyboard input through native OS APIs instead of shelling out to CLI tools, falling back to CLI helpers automatically when native APIs are unavailable.
- **Browser plugin.** Enable `--plugin browser` to control Chromium over CDP with `browser_tabs`, `browser_navigate`, `browser_dom_snapshot`, `browser_click`, `browser_type`, `browser_eval`, `browser_screenshot`, and `browser_wait`. Configure the endpoint with `AXP_CU_CDP_URL`; remote endpoints are blocked by default unless `AXP_CU_CDP_ALLOW_REMOTE=1` is set.
- **Compact and incremental accessibility.** Read `desktop://a11y/compact` for a filtered interactive UI tree, or `desktop://a11y/delta?since=<seq>` to receive only added, changed, and removed elements. The server caches snapshots and refreshes them in the background after mutating actions.
- **Postcondition verification.** `resource_coherent_exec` now accepts optional `path`, `readiness_command`, and `verify_command` parameters to confirm changes across four stages (`applied`, `persisted`, `effective`, and `verified`) within a bounded timeout.
- **Stale-target protection and display metadata.** `/media/screen.jpg` returns frame sequence and HiDPI display geometry headers (`X-Frame-Seq`, `X-Image-Width`, `X-Image-Height`, `X-Display-*`). Pass `frame_seq` to `ui_click` or `ui_scroll` to abort with `stale_target` if the region changed since capture.
- **Diagnostics and dry-run mode.** Run `axp-cu-server doctor` (or `doctor --json`) to check desktop capture, input, and accessibility prerequisites. Start the server with `--dry-run` to validate inputs without executing mutating actions.

### Security

- **Password redaction.** Desktop accessibility snapshots on Linux, macOS, Windows, and OSWorld—as well as `browser_dom_snapshot`—now exclude and redact password and secure text fields before data leaves the server.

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

[Unreleased]: https://github.com/ml-rust/axp-cu/compare/v0.12.0...HEAD
[0.12.0]: https://github.com/ml-rust/axp-cu/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/ml-rust/axp-cu/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/ml-rust/axp-cu/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/ml-rust/axp-cu/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/ml-rust/axp-cu/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/ml-rust/axp-cu/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/ml-rust/axp-cu/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/ml-rust/axp-cu/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/ml-rust/axp-cu/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/ml-rust/axp-cu/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/ml-rust/axp-cu/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/ml-rust/axp-cu/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/ml-rust/axp-cu/releases/tag/v0.1.0
