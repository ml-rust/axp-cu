# `axp-cu-server` API & CLI Reference

`axp-cu-server` exposes an [AXP](https://github.com/ml-rust/axp) JSON-RPC control plane on `POST /` and a media plane on `/media/screen.jpg`, `/media/crop`, `/media/delta`, `/media/history`, and `/media/stream`.

## Server CLI flags

| Flag | Default | Purpose |
| :--- | :--- | :--- |
| `--backend` | `auto` | Computer-use backend (`auto`, `osworld`, `linux`, `macos`, `windows`); global across subcommands |
| `--vm-url` | `None` (uses `http://127.0.0.1:5000` for `osworld`) | OSWorld guest VM HTTP server URL; global across subcommands |
| `--listen` | `127.0.0.1:7878` | TCP address to listen on |
| `--plugin <NAME>` | None (repeatable) | Enable a Layer-3 plugin (supported: `office`, `browser`, `voice`) |
| `--dry-run` | `false` | Validate mutating actions and return `{ dry_run: true, planned }` without executing them on the backend |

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

`axp-cu-server` caches accessibility snapshots (with proactive invalidation after mutating capabilities) and serves three URIs:

| URI | Payload | Purpose |
| :--- | :--- | :--- |
| `desktop://a11y` | Raw `A11ySnapshot` (`{ nodes, truncated }`) | Full backwards-compatible accessibility tree |
| `desktop://a11y/compact` | `{ seq, nodes, total_nodes, truncated? }` | Filtered interactive controls with deterministic short IDs, `[x, y, w, h]` bounds, and truncated text (empty `name`/`text` omitted) |
| `desktop://a11y/delta` / `desktop://a11y/delta?since=<seq>` | `A11yDelta` (`{ seq, since_seq?, unchanged, full_reset?, added?, changed?, removed?, total_nodes }`) | Incremental diff against cached `since` sequence (`unchanged: true` when current, `full_reset: true` when `since` is omitted or evicted from history) |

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

## Core capabilities (19)

| Capability | Arguments | Purpose |
| :--- | :--- | :--- |
| `ui_click` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `button?` (`left`\|`right`\|`middle`), `double?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?` | Click at screen coordinates; supports `frame_seq` staleness guard and optional visual verification |
| `ui_move` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `frame_seq?`, `stale_mode?` | Move pointer to screen coordinates |
| `ui_mouse_down` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `frame_seq?`, `stale_mode?` | Press and hold a mouse button at screen coordinates |
| `ui_mouse_up` | `x`, `y`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `frame_seq?`, `stale_mode?` | Release a held mouse button at screen coordinates |
| `ui_mouse_drag` | `from_x`, `from_y`, `to_x`, `to_y`, `coord_space?`, `image_width?`, `image_height?`, `button?`, `duration_ms?`, `steps?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?` | Drag the mouse from `(from_x, from_y)` to `(to_x, to_y)` |
| `ui_type` | `text`, `press_enter?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?` | Type text into the focused element |
| `ui_hotkey` | `keys: string[]`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?` | Press a keyboard shortcut combination |
| `ui_key_down` | `key` | Press and hold a keyboard key |
| `ui_key_up` | `key` | Release a previously held keyboard key |
| `ui_release_all` | `—` | Release all currently held mouse buttons and keyboard keys |
| `ui_scroll` | `x`, `y`, `clicks`, `coord_space?`, `image_width?`, `image_height?`, `frame_seq?`, `stale_mode?`, `verify_visual?`, `settle_ms?`, `max_wait_ms?`, `echo_crop?` | Scroll at screen coordinates |
| `ui_wait_visual` | `x?`, `y?`, `width?`, `height?`, `coord_space?`, `image_width?`, `image_height?`, `baseline_seq?`, `timeout_ms?`, `poll_interval_ms?`, `min_changed_ratio?`, `echo_crop?` | Wait until the screen or a region visually changes |
| `ui_wait_idle` | `quiet_ms?`, `timeout_ms?`, `poll_interval_ms?`, `max_changed_ratio?` | Wait until the screen stops changing for `quiet_ms` |
| `screen_capture` | `—` | Capture a PNG screenshot (`{ mime_type, base64 }`) |
| `clipboard_read` | `—` | Read the current system clipboard text |
| `clipboard_write` | `text` | Write text to the system clipboard |
| `shell_exec` | `command` | Execute a shell command in the target environment |
| `resource_inspect_state` | `path` | Inspect file locks, open handles, and sync strategy |
| `resource_coherent_exec` | `path?`, `command`, `reopen?`, `readiness_command?`, `verify_command?`, `verify_timeout_ms?`, `verify_poll_interval_ms?` | Close owning app (if `path` set), run command, reopen cleanly, and report 4-stage postcondition verification (`applied` → `persisted` → `effective` → `verified`) |

## Binary media plane

| Endpoint | Query parameters | Purpose |
| :--- | :--- | :--- |
| `GET /media/screen.jpg` | `q` (`1..=100`, default `75`), `max_w` (`64..=3840`, default `1280`) | Cached resized JPEG frame with `ETag: "<seq>"`, `Cache-Control: no-cache`, `X-Frame-Seq`, `X-Image-Width`, `X-Image-Height`, and (when reported by the backend) `X-Display-Origin-X`, `X-Display-Origin-Y`, `X-Physical-Width`, `X-Physical-Height`, `X-Display-Width-Pt`, `X-Display-Height-Pt`, and `X-Display-Scale`; `If-None-Match` returns `304 Not Modified` with `ETag`, `Cache-Control`, and `X-Frame-Seq` |
| `GET /media/crop` | `x`, `y`, `w`, `h`, `q` (`1..=100`, default `85`), `seq` (optional) | Crop a region from the current or cached `seq` frame as JPEG |
| `GET /media/delta` | `since` (optional `seq`), `q` (`1..=100`, default `75`), `max_w` (`64..=3840`, default `1280`) | JSON tile delta (`{ seq, unchanged, width, height, changed_ratio, dirty_rects, changed_tiles, total_tiles, jpeg_bytes_len }`) against cached `since` frame (falls back to full-frame if `since` is absent, evicted, or resized) |
| `GET /media/history` | `limit` (optional) | List recent cached frame metadata (`seq`, `timestamp_ms`, `width`, `height`) |
| `GET /media/stream` | `codec` (`jpeg`\|`h264`, default `jpeg`), `q` (`1..=100`), `max_w` (`64..=3840`), `fps` (`1..=30`, default `10`), `dedup` (`0`\|`1`, default `1`) | Continuous WebSocket stream of binary JPEG or H.264 frames (`h264` requires `--features video-h264`); skips duplicate unchanged frames when `dedup != 0` |

```sh
curl -sS -D - "http://127.0.0.1:7878/media/screen.jpg?q=75&max_w=1280" -o screen.jpg
curl -sS -H 'If-None-Match: "1"' -i "http://127.0.0.1:7878/media/screen.jpg"
curl -sS "http://127.0.0.1:7878/media/delta?since=1&q=75&max_w=1280"
```
