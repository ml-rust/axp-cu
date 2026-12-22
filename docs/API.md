# `axp-cu-server` API & CLI Reference

`axp-cu-server` exposes an [AXP](https://github.com/ml-rust/axp) JSON-RPC control plane on `POST /`, a multiplexed WebSocket session endpoint on `GET /ws/session`, and a media plane on `/media/screen.jpg`, `/media/crop`, `/media/delta`, `/media/history`, and `/media/stream`.

## Server CLI flags

| Flag | Default | Purpose |
| :--- | :--- | :--- |
| `--backend` | `auto` | Computer-use backend (`auto`, `osworld`, `linux`, `macos`, `windows`); global across subcommands |
| `--vm-url` | `None` (uses `http://127.0.0.1:5000` for `osworld`) | OSWorld guest VM HTTP server URL; global across subcommands |
| `--listen` | `127.0.0.1:7878` | TCP address to listen on |
| `--plugin <NAME>` | None (repeatable) | Enable a Layer-3 plugin (supported: `office`, `browser`, `voice`) |
| `--dry-run` | `false` | Validate mutating actions and return `{ dry_run: true, planned }` without executing them on the backend |
| `--ocr-models-dir <DIR>` | `AXP_CU_OCR_MODELS_DIR` | Directory containing PP-OCRv6 model files for `desktop://scene` OCR fallback |
| `--ocr-tier <TIER>` | `tiny` | OCR model tier when `--ocr-models-dir` is set (`tiny` or `small`) |
| `--min-protocol-version <VER>` | `0.2.0` | Minimum accepted AXP protocol version (`0.2.0` or `1.0.0`) |
| `--mcp` | `false` | Enable the inbound MCP edge (`POST /mcp`) and expose `desktop://` state resources |
| `--allow-code-jobs` | `false` | Enable in-process `code` jobs on AXP 1.x sessions |
| `--bootstrap-token <TOKEN>` | `AXP_BOOTSTRAP_TOKEN` | Bearer token required on `session.open` (mandatory on non-loopback `--listen`) |
| `--state-dir <DIR>` | `None` | Directory for durable AXP 1.0 host state across restarts |
| `--host-id <ID>` | auto | Stable host identifier for durable state (`--state-dir`) |
| `--session-idle-timeout-secs <SECS>` | AXP default | Sliding session inactivity timeout (`0` disables idle expiry) |
| `--max-sessions <N>` | AXP default | Maximum number of concurrent open sessions, including automatic MCP sessions (must be at least `1`) |
| `--allowed-host <HOST>` | loopback only (repeatable) | Additional allowed hostnames or IP addresses (without ports) for non-loopback or reverse-proxied deployments |
| `--channel-allowed-origin <ORIGIN>` | loopback only (repeatable) | Additional allowed browser `Origin` values for `/ws/session`, `/channel/desktop`, and `/media/stream` |
| `--max-capability <CAP>` | None (repeatable) | Cap the capabilities any session can request (strict `1.x` syntax, e.g. `tool:screen_capture`); also caps default session capabilities |
| `--approve <CAP>` | None (repeatable) | Require pre-spawn approval (`job.respond`) before executing matching capabilities (e.g. `tool:shell_exec`, `tool:ui_click`; exact `tool:<name>` only, no wildcards; `/mcp` rejects approval-gated tools with `isError: true`, while `/ws/session` and `/channel/desktop` return `status: "awaiting_approval"` for out-of-band `job.respond`) |
| `--no-local-discovery` | `false` | Disable local endpoint manifest publishing (`LocalEndpointGuard`) on loopback |

### Diagnostics (`axp-cu-server doctor`)

Check host environment variables, compiled plugins, and live screen-capture readiness without starting the HTTP server:

```sh
axp-cu-server doctor
axp-cu-server doctor --json
axp-cu-server --backend osworld --vm-url http://127.0.0.1:5000 doctor --json
```

`doctor` probes raw capture first, falls back to PNG capture when raw capture is unavailable, reports capture latency, frame dimensions, and display geometry, prints platform-specific remediation hints on failure, and exits non-zero when unhealthy.

## Control plane (`POST /`)

### 1. Open a session (`session.open`)

Returns `session_id` and `cap_token`.

```sh
curl -sS -X POST http://127.0.0.1:7878/ \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 1,
    "method": "session.open",
    "params": {
      "protocol_version": "1.0.0",
      "resources": [],
      "profiles": {
        "axp.execution": ["1.0"],
        "axp.state": ["1.0"],
        "x-axp-cu.desktop": ["0.1"]
      },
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
```

### 2. Discover capabilities (`axp.index`)

```sh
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
```

### 3. Invoke a capability (`job.start`)

Set `kind` to `"capability"`. `wait_ms` waits for synchronous completion.

```sh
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
```

### 4. Read desktop accessibility state (`state.read`)

`axp-cu-server` caches accessibility snapshots (with proactive invalidation and OS push events) and serves five URIs:

| URI | Payload | Purpose |
| :--- | :--- | :--- |
| `desktop://a11y` | Raw `A11ySnapshot` (`{ nodes, truncated }`) | Full backwards-compatible accessibility tree |
| `desktop://a11y/compact` / `?format=lines` | `{ seq, nodes, total_nodes, truncated? }` (or line-delimited text) | Filtered interactive controls with deterministic short IDs, `[x, y, w, h]` bounds, and truncated text (empty `name`/`text` omitted); `?format=lines` returns compact line-delimited text |
| `desktop://a11y/delta` / `desktop://a11y/delta?since=<seq>&format=lines` | `A11yDelta` (`{ seq, since_seq?, unchanged, full_reset?, added?, changed?, removed?, total_nodes }`) | Incremental diff against cached `since` sequence (`unchanged: true` when current, `full_reset: true` when `since` is omitted or evicted from history); `?format=lines` returns compact line-delimited text |
| `desktop://scene` / `desktop://scene?format=lines\|json&ocr=auto\|on\|off&since=<seq>` | `{ format, text, has_modal, regions, candidates }` (or full `UiScene` JSON) | Compartmented UI scene analysis (modal/primary/chrome/peripheral regions + saliency-weighted candidates); `since=<seq>` returns unchanged marker when screen is static; `ocr=auto` runs local `qppocr` when `--ocr-models-dir` is set and a11y yields `< 3` candidates |
| `desktop://monitors` | `{ monitors: MonitorInfo[] }` | Connected display monitors with stable IDs, names, primary flag, and physical/logical `DisplayGeometry` |

```sh
curl -sS -X POST http://127.0.0.1:7878/ \
  -H 'content-type: application/json' \
  -d '{
    "jsonrpc": "2.0",
    "id": 4,
    "method": "state.read",
    "params": {
      "session_id": "<SESSION_ID>",
      "cap_token": "<CAP_TOKEN>",
      "uri": "desktop://a11y/delta?since=1"
    }
  }'
```

## Core capabilities (23)

`coord_space` supports `"physical"`, `"logical"`, `"image"`, and `"window_norm"` (normalized `[0.0, 1.0]` coordinates relative to the active window). Visual-verification actions also support `diff_crop: true` to return a JPEG crop of the changed region.

| Capability | Arguments | Purpose |
| :--- | :--- | :--- |
| `ui_click` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `button?` (`left`\|`right`\|`middle`), `double?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?`, `diff_crop?` | Click at screen coordinates; supports `frame_seq` staleness guard and optional visual verification |
| `ui_mouse_move` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `frame_seq?`, `stale_mode?` | Move pointer to screen coordinates |
| `ui_mouse_move_rel` | `dx`, `dy` | Move pointer by a relative `(dx, dy)` offset |
| `ui_mouse_down` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `frame_seq?`, `stale_mode?` | Press and hold a mouse button at screen coordinates |
| `ui_mouse_up` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `frame_seq?`, `stale_mode?` | Release a held mouse button at screen coordinates |
| `ui_mouse_drag` | `from_x`, `from_y`, `to_x`, `to_y`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `duration_ms?`, `steps?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?`, `diff_crop?` | Drag the mouse from `(from_x, from_y)` to `(to_x, to_y)` |
| `ui_drag_path` | `points: [x, y][]`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `duration_ms?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?`, `diff_crop?` | Drag the mouse along a sequence of `2..=256` waypoints |
| `ui_type` | `text`, `press_enter?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?`, `diff_crop?` | Type text into the focused element |
| `ui_hotkey` | `keys: string[]`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?`, `diff_crop?` | Press a keyboard shortcut combination |
| `ui_key_press` | `key`, `hold_ms?` | Press and release a single keyboard key |
| `ui_key_down` | `key` | Press and hold a keyboard key |
| `ui_key_up` | `key` | Release a previously held keyboard key |
| `ui_release_all` | `—` | Release all currently held mouse buttons and keyboard keys |
| `ui_scroll` | `x`, `y`, `clicks`, `coord_space?`, `image_width?`, `image_height?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?`, `diff_crop?` | Scroll at screen coordinates |
| `shell_exec` | `command` | Execute a shell command in the target environment |
| `screen_capture` | `—` | Capture a full-screen screenshot (PNG, or compressed to JPEG automatically when larger than 4 MiB so MCP clients receive a native image) |
| `screen_observe` | `q?`, `max_w?`, `include_image?` | Capture a resized JPEG screenshot (delivered as a native image over MCP when `include_image` is true) along with display geometry, cursor position, and active window details |
| `screen_crop` | `x`, `y`, `w`, `h`, `coord_space?`, `image_width?`, `image_height?`, `frame_seq?`, `allow_recapture?`, `grid?`, `format?`, `q?` | Crop a region from the current or a recent frame with an optional coordinate ruler (delivered as a native image over MCP; images over 4 MiB are omitted by MCP) |
| `screen_monitors` | `—` | List connected monitors with IDs, names, primary flag, and `DisplayGeometry` |
| `ui_a11y_invoke` | `node_id` | Invoke the default accessibility action on a node without stealing focus |
| `ui_a11y_set_value` | `node_id`, `text` | Set text/value on an editable accessibility node without stealing focus |
| `resource_inspect_state` | `path` | Inspect file locks, open handles, and sync strategy |
| `resource_coherent_exec` | `path?`, `command`, `reopen?`, `readiness_command?`, `verify_command?`, `verify_timeout_ms?`, `verify_poll_interval_ms?` | Close owning app (if `path` set), run command, reopen cleanly, and report 4-stage postcondition verification (`applied` → `persisted` → `effective` → `verified`) |

## WebSocket session (`GET /ws/session`)

Multiplexed WebSocket endpoint for subscribing to live frames/a11y events and invoking capabilities on a single connection.

- **Authentication**: Pass `Authorization: Bearer <cap_token>` and `X-Axp-Session-Id` headers (query-string tokens are rejected).
- **CSWSH & Host protection**: Non-loopback `Host` headers require `--allowed-host`, and non-loopback browser `Origin` headers require `--channel-allowed-origin`.
- **Client messages (JSON)**:
  - `{"type":"subscribe","frames":true,"a11y":true,"quality":75,"format":"lines"}`
  - `{"type":"call","id":"1","capability":"ui_click","args":{"x":120,"y":240}}`
  - `{"type":"ping"}`

## AXP binary channel (`GET /channel/desktop`)

Native `axp.channel` 0.1 WebSocket endpoint using `axp_proto`'s RFC 0003 binary frame codec (`[seq: u64 BE | payload...]`) and JSON `ChannelControlFrame` text frames (`Hello`, `Ack`, `End`).

- **Authentication & concurrency**: Same `Authorization: Bearer <cap_token>` + `X-Axp-Session-Id` headers and loopback `Origin` CSWSH validation as `/ws/session` (query-string tokens rejected). Bounded to `8` concurrent connections and `1 MiB` (`1_048_576` bytes) max frame size.
- **Control frames (`Message::Text`)**:
  - Server sends `Hello` on connect (`role: "control"`, `down_next_seq: 1`, `up_next_seq: 1`, `window_bytes: 2_097_152`, `max_frame_bytes: 1_048_576`).
  - Client sends `Ack { dir: "down", seq }` to advance the `2 MiB` downstream flow-control window; when full, intermediate video frames are coalesced (latest-frame-wins).
  - Server sends `Ack { dir: "up", seq }` for each monotonic upstream binary frame and `End { close_reason, detail }` on shutdown.
- **Binary payload tags (`Message::Binary`, after 8-byte BE `seq`)**:
  - `0x01` (JPEG): `[0x01 | frame_seq: u64 LE | width: u32 LE | height: u32 LE | jpeg_bytes...]`
  - `0x02` (H.264 Annex-B, `video-h264` feature): `[0x02 | frame_seq: u64 LE | width: u32 LE | height: u32 LE | h264_bytes...]`
  - `0x03` (`a11y/delta` lines): `[0x03 | a11y_seq: u64 LE | utf8_bytes...]`
  - `0x04` (reserved for future `scene` lines): `[0x04 | scene_seq: u64 LE | utf8_bytes...]`
  - `0x05` (Upstream call result): `[0x05 | utf8_json_bytes...]`
- **Upstream binary payloads**: JSON matching `{"type":"subscribe","frames":true,"a11y":true,"quality":75,"codec":"jpeg"}` (or `"h264"`) or `{"type":"call","id":"1","capability":"ui_click","args":{"x":120,"y":240}}`; results return on `0x05`. On disconnect, held inputs are released via `release_all_inputs()`.

## Binary media plane

When a bootstrap token is configured (`--bootstrap-token` or `AXP_BOOTSTRAP_TOKEN`), every `/media/*` request must send the `Authorization: Bearer <cap_token>` and `X-Axp-Session-Id` headers of a live session (query-string tokens are rejected); otherwise the server returns `401`. Loopback servers without a bootstrap token serve these endpoints without authentication.

| Endpoint | Query parameters | Purpose |
| :--- | :--- | :--- |
| `GET /media/screen.jpg` | `q` (`1..=100`, default `75`), `max_w` (`64..=3840`, default `1280`), `monitor` (optional monitor ID) | Cached resized JPEG frame with `ETag: "<seq>"`, `Cache-Control: no-cache`, `X-Frame-Seq`, `X-Image-Width`, `X-Image-Height`, and `X-Display-*` geometry headers (`If-None-Match` returns `304 Not Modified`); when `monitor=<id>` is set, bypasses primary cache and returns the target monitor's JPEG, weak monitor `ETag`, and monitor `X-Display-*` headers |
| `GET /media/crop` | `x`, `y`, `w`, `h`, `q` (`1..=100`, default `85`), `seq` (optional) | Crop a region from the current or cached `seq` frame as JPEG |
| `GET /media/delta` | `since` (optional `seq`), `q` (`1..=100`, default `75`), `max_w` (`64..=3840`, default `1280`) | JSON tile delta (`{ seq, unchanged, width, height, changed_ratio, dirty_rects, changed_tiles, total_tiles, jpeg_bytes_len }`) against cached `since` frame (falls back to full-frame if `since` is absent, evicted, or resized) |
| `GET /media/history` | `n` (default `5`), `stride_ms`, `q` (`1..=100`), `max_w` (`64..=3840`) | List recent cached frames (`seq`, `timestamp_ms`, `width`, `height`, `jpeg_base64`) |
| `GET /media/stream` | `codec` (`jpeg`\|`h264`, default `jpeg`), `q` (`1..=100`), `max_w` (`64..=3840`), `fps` (`1..=30`, default `10`), `dedup` (`0`\|`1`, default `1`) | Continuous WebSocket stream of binary JPEG or H.264 frames (`h264` requires `--features video-h264`); skips duplicate unchanged frames when `dedup != 0` |

```sh
curl -sS -D - "http://127.0.0.1:7878/media/screen.jpg?q=75&max_w=1280" -o screen.jpg
curl -sS -H 'If-None-Match: "1"' -i "http://127.0.0.1:7878/media/screen.jpg"
curl -sS "http://127.0.0.1:7878/media/delta?since=1&q=75&max_w=1280"
```
