# `axp-cu-server` API & CLI Reference

`axp-cu-server` exposes an [AXP](https://github.com/ml-rust/axp) JSON-RPC control plane on `POST /` and a media plane on `/media/screen.jpg`, `/media/delta`, and `/media/stream`.

## Server CLI flags

| Flag | Default | Purpose |
| :--- | :--- | :--- |
| `--backend` | `auto` | Computer-use backend (`auto`, `osworld`, `linux`, `macos`, `windows`) |
| `--vm-url` | `None` (uses `http://127.0.0.1:5000` for `osworld`) | OSWorld guest VM HTTP server URL |
| `--listen` | `127.0.0.1:7878` | TCP address to listen on |
| `--plugin <NAME>` | None (repeatable) | Enable a Layer-3 plugin (supported: `office`) |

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

## Core capabilities

| Capability | Arguments | Purpose |
| :--- | :--- | :--- |
| `ui_click` | `x`, `y`, `button?` (`left`\|`right`\|`middle`), `double?` | Click at screen coordinates |
| `ui_type` | `text`, `press_enter?` | Type text into the focused element |
| `ui_hotkey` | `keys: string[]` | Press a keyboard shortcut combination |
| `ui_scroll` | `x`, `y`, `clicks` | Scroll at screen coordinates |
| `shell_exec` | `command` | Execute a shell command in the target environment |
| `screen_capture` | `—` | Capture a PNG screenshot (`{ mime_type, base64 }`) |
| `resource_inspect_state` | `path` | Inspect file locks, open handles, and sync strategy |
| `resource_coherent_exec` | `path?`, `command`, `reopen?`, `readiness_command?`, `verify_command?`, `verify_timeout_ms?`, `verify_poll_interval_ms?` | Close owning app (if `path` set), run command, reopen cleanly, and report 4-stage postcondition verification (`applied` → `persisted` → `effective` → `verified`) |

## Binary media plane

| Endpoint | Query parameters | Purpose |
| :--- | :--- | :--- |
| `GET /media/screen.jpg` | `q` (`1..=100`, default `75`), `max_w` (`64..=3840`, default `1280`) | Cached resized JPEG frame with `ETag: "<seq>"` and `Cache-Control: no-cache`; `If-None-Match` returns `304 Not Modified` with an empty body |
| `GET /media/delta` | `since` (optional `seq`), `q` (`1..=100`, default `75`), `max_w` (`64..=3840`, default `1280`) | JSON tile delta (`{ seq, unchanged, width, height, changed_ratio, dirty_rects, changed_tiles, total_tiles, jpeg_bytes_len }`) against cached `since` frame (falls back to full-frame if `since` is absent, evicted, or resized) |
| `GET /media/stream` | `q` (`1..=100`), `max_w` (`64..=3840`), `fps` (`1..=30`, default `10`), `dedup` (`0`\|`1`, default `1`) | Continuous WebSocket stream of binary JPEG frames; skips duplicate unchanged frames when `dedup != 0` |

```sh
curl -sS -D - "http://127.0.0.1:7878/media/screen.jpg?q=75&max_w=1280" -o screen.jpg
curl -sS -H 'If-None-Match: "1"' -i "http://127.0.0.1:7878/media/screen.jpg"
curl -sS "http://127.0.0.1:7878/media/delta?since=1&q=75&max_w=1280"
```
