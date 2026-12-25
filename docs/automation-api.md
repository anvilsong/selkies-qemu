# Zero-Guest-Agent Automation API (`v1.6.5`)

`selkies-qemu` exposes a **Decision-Model-Native, pure-Rust (`#![forbid(unsafe_code)]`) HTTP/1.1 automation API** for host-side screenshots, structured UI perception (`ui.1` columnar diffs), annotated multimodal crops, clipboard/file transfer, template matching, bounded conditional micro-plans (`NEEDS_DECISION → RESUME`), and 1000 Hz HID input. It requires **no guest agent** and is **disabled by default**.

## Why it works before and outside the guest OS

Screenshots come directly from the QEMU D-Bus display pipeline (`ScanoutMap` / `ScanoutDMABUF2` via on-demand `ext_image_copy_capture_v1` / inline), an optional `FastFrame` transport, or banded X11 `GetImage` under `BACKEND=rdp` (`RDP_DISPLAY_SERVER=x11`). Input flows through `InputEvent`:

- When the optional `usbredir` composite HID device is ready (`USBREDIR_INPUT_SOCKET` or native QEMU `org.qemu.usbredir`), input uses its **1000 Hz** keyboard, absolute tablet, and relative mouse interfaces (`input_transport = "usbredir-1000hz"`).
- During BIOS/OVMF, FileVault/BitLocker PIN prompts, UAC/login screens, or when `usbredir` is absent, events transparently fall back to QEMU D-Bus (`qemu-dbus`) or X11 `XTEST` (`x11-xtest`).

Everything works across **Linux**, **Windows 11**, and **macOS (SIP ON, zero guest agent)** — including `ScanoutDMABUF2` GPU VMs (zero idle overhead; `ext_image_copy_capture_v1` triggers only on demand).

---

## Quick Start & Environment Variables

| Variable | Default | Meaning |
| --- | --- | --- |
| `AUTOMATION_SOCKET` | _(empty)_ | Unix HTTP socket path (parent dirs created, stale socket replaced, mode `0600`). |
| `AUTOMATION_LISTEN` | _(empty)_ | TCP `host:port` (e.g. `127.0.0.1:9090`). Loopback-only unless `AUTOMATION_ALLOW_REMOTE=1`. |
| `AUTOMATION_TOKEN` | _(empty)_ | Bearer token. Required when `AUTOMATION_LISTEN` is set (must be `>= 16` bytes if `AUTOMATION_ALLOW_REMOTE=1`). Redacted from debug logs. |
| `AUTOMATION_ALLOW_REMOTE` | `0` | Set `1` to permit a non-loopback `AUTOMATION_LISTEN` bind (use a trusted network or TLS tunnel). |
| `AUTOMATION_OCR_MODEL_DIR` | _(empty)_ | Optional absolute path to SHA-256-verified `ocrs` ONNX models (`text-detection.onnx`, `text-recognition.onnx`, `SHA256SUMS`) for `--features automation-ocr`. |

### Opt-in Pure-Rust OCR Image (`Dockerfile.ocr`)

The default `Dockerfile` (`ghcr.io/anvilsong/selkies-qemu:1.6.5`) contains **0 MB of ML weights** and ships pure-Rust geometry perception (`ui-tree` buttons/inputs/dirty tiles) + template matching. For built-in pure-Rust OCR (`ocrs` + `rten`, lazy-loaded on first OCR call with fail-closed `SHA256SUMS` verification and zero runtime downloads), pull the published GHCR OCR tag (`ghcr.io/anvilsong/selkies-qemu:<version>-ocr` / `:ocr`) or build `Dockerfile.ocr` locally:

```bash
docker pull ghcr.io/anvilsong/selkies-qemu:ocr
# or build locally:
docker build --platform linux/amd64 -f Dockerfile.ocr -t selkies-qemu:1.6.5-ocr .
```

`Dockerfile.ocr` pre-populates `/opt/selkies/models/ocr` in an immutable layer and sets `AUTOMATION_OCR_MODEL_DIR=/opt/selkies/models/ocr`.

### Starting the API

```bash
# Loopback TCP (recommended for local or SSH-tunneled agents)
export AUTOMATION_LISTEN=127.0.0.1:9090
export AUTOMATION_TOKEN="$(openssl rand -hex 24)"

# Optional Unix socket (local filesystem 0600 auth, no Bearer header needed)
export AUTOMATION_SOCKET=/run/vmshare/automation.sock

# Optional: enable file upload endpoint & guest clipboard
export ENABLE_FILE_TRANSFERS=upload,download
export QEMU_DBUS_CLIPBOARD=1
```

Quick smoke test:

```bash
curl -fsS -H "Authorization: Bearer $AUTOMATION_TOKEN" http://127.0.0.1:9090/api/v1/info
```

---

## Security & Resource Invariants (Fail-Closed)

- **Pre-Auth Bearer Gate (`401`):** On TCP listeners, `Authorization: Bearer <token>` is checked with constant-time comparison **immediately after headers**, before buffering request bodies (even 8 MiB uploads). Unix sockets authenticate via `0600` filesystem permissions.
- **DNS-Rebinding & CSRF Protection (`403`):** Loopback TCP listeners reject non-loopback `Host` headers and cross-origin `Origin` headers with `403`. Duplicate `Content-Length`, `Host`, `Authorization`, or `Origin` headers return `400`.
- **Transport & Isolation:** Supports persistent **HTTP/1.1 keep-alive** (`timeout=30, max=1000`) with `TCP_NODELAY`. Bounded to `Semaphore(64)` concurrent connections and `Semaphore(4)` `tokio::task::spawn_blocking` CPU workers so JPEG/PNG/perception work never stalls display or audio tasks.
- **Strict Response & Size Caps:** Every response sends `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`. Headers max `16 KiB` (`64` headers); standard JSON bodies max `256 KiB`; `/api/v1/upload` and `/api/v1/clipboard` max `8 MiB`; request read/write timeout `10 s`. `Transfer-Encoding` is rejected.
- **Zero Shell Execution:** Every endpoint and micro-plan step is strictly typed; host filesystem paths are never returned in responses.

| Status | Meaning |
| --- | --- |
| `200` | Success. |
| `400` | Invalid JSON, unknown field (`deny_unknown_fields`), bad query/geometry, or unsupported key. |
| `401` | Missing or invalid TCP Bearer token (checked pre-body). |
| `403` | Non-loopback `Host` or cross-origin `Origin` header on loopback TCP listener. |
| `404` | Unknown endpoint or missing element/template ID. |
| `405` | Wrong HTTP method for a known route. |
| `409` | Stale `epoch`/`rev` on `/ui-tree/crop`, invalid/expired `resume_token`, or conflicting idempotency key. |
| `413` | Header or body size limit exceeded. |
| `429` | In-flight idempotency or paused-plan capacity exceeded. |
| `503` | No frame captured yet, clipboard bridge disconnected, upload disabled, or input channel closed. |

---

## Endpoint Reference

All examples assume:

```bash
BASE="http://127.0.0.1:9090/api/v1"
AUTH=(-H "Authorization: Bearer $AUTOMATION_TOKEN")
```

For Unix sockets, omit `"${AUTH[@]}"` and pass `--unix-socket /run/vmshare/automation.sock http://localhost/api/v1/...`.

### 1. `GET /api/v1/info`

Returns current display geometry, backend, active input transport, framebuffer freshness, and `selkies-qemu` version.

```bash
curl -fsS "${AUTH[@]}" "$BASE/info"
```

```json
{
  "width": 1920,
  "height": 1080,
  "backend": "dbus",
  "input_transport": "usbredir-1000hz",
  "usbredir_ready": true,
  "frame_seq": 481,
  "frame_age_ms": 7,
  "version": "1.6.5"
}
```

---

### 2. `GET /api/v1/screenshot`

Fast pure-Rust JPEG (`jpeg-encoder` with runtime AVX2 `simd` dispatch) or compressed RGB PNG (`miniz_oxide`) capture with optional crop, integer downscale, and a bounded 2-slot `frame_seq`-keyed response cache (`X-Cache: hit|miss`, `0.15 ms` repeat hits on unchanged frames).

| Query | Default | Meaning |
| --- | --- | --- |
| `format` | `png` | `jpeg` (or `jpg`, fastest & smallest) or `png` (compressed 24-bit RGB). |
| `quality` | `80` | JPEG quality `1..=100` (ignored for PNG). |
| `x`, `y`, `w`, `h` | full frame | Optional crop (all four required together; clamped to frame). |
| `scale` | `1` | Nearest-neighbor downscale: `1`, `2`, or `4`. |
| `console_idx` | `0` | Console index (`0` primary). |

Response headers: `X-Frame-Seq`, `X-Frame-Width`, `X-Frame-Height`, `X-Encode-Ms`.

```bash
# Fast JPEG Q80 (~115-160 KiB @ 1080p, ~30 ms encode)
curl -fsS "${AUTH[@]}" "$BASE/screenshot?format=jpeg&quality=80" -o screen.jpg

# Cropped, 2x downscaled compressed PNG
curl -fsS "${AUTH[@]}" "$BASE/screenshot?x=100&y=80&w=640&h=480&scale=2&format=png" -o crop.png
```

---

### 3. `GET /api/v1/clipboard` & `POST /api/v1/clipboard`

Bidirectional host ↔ guest clipboard bridge. Works automatically on **both**:
- Unified SPICE `vdagent` (`-chardev dbus,id=spice0,name=com.redhat.spice.0`, `vdagent.rs`), **and**
- QEMU D-Bus clipboard (`-chardev qemu-vdagent,clipboard=on` → `org.qemu.Display1.Clipboard`, `clipboard.rs`).

Requires `QEMU_DBUS_CLIPBOARD=1` and a guest clipboard channel; returns `503` on `POST` when no guest clipboard bridge is connected (e.g. zero-agent macOS SIP ON).

```bash
# Read current guest clipboard
curl -fsS "${AUTH[@]}" "$BASE/clipboard"
# -> {"available":true,"text":"Hello from guest","png_base64":null,"seq":4}

# Write UTF-8 text (or {"png_base64":"..."} — supply exactly one)
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"text":"Hello from automation!"}' \
  "$BASE/clipboard"
# -> {"ok":true,"seq":5}
```

---

### 4. `POST /api/v1/upload`

Atomically stages a file (up to **8 MiB**) into `FILE_TRANSFER_DIR` / `VDAGENT_FILE_XFER_DIR` via a `.selkies-upload-<rand>.part` (`0600`, `O_CREAT|O_EXCL`) temp file and `rename()` — automatically triggering `VD_AGENT_FILE_XFER_*` guest Desktop delivery when `-chardev dbus,name=com.redhat.spice.0` is attached. Requires `ENABLE_FILE_TRANSFERS` permitting `upload`. Host paths are never leaked in responses.

Supports either **JSON base64** or **raw binary with `X-Filename`**:

```bash
# JSON base64
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"filename":"report.txt","content_base64":"SGVsbG8K"}' \
  "$BASE/upload"
# -> {"ok":true,"filename":"report.txt","bytes":6}

# Raw binary
curl -fsS "${AUTH[@]}" -H 'X-Filename: sample.bin' \
  --data-binary @./sample.bin \
  "$BASE/upload"
```

---

### 5. `POST /api/v1/keyboard/type` (Clipboard Paste + Fast-HID Fallback)

```bash
# Fast-HID typing (works everywhere, including BIOS & zero-agent macOS SIP ON)
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"text":"Hello, World!\n","key_delay_ms":8,"paste":false}' \
  "$BASE/keyboard/type"

# Instant clipboard paste (when clipboard bridge is active; optional paste_shortcut e.g. "ctrl+v" or "meta+v")
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"text":"Long Unicode or multi-line payload","paste":true,"paste_shortcut":"ctrl+v"}' \
  "$BASE/keyboard/type"
```

- When `paste: false` (default): types US-QWERTY printable ASCII (`0x20..=0x7e`), `\n`, and `\t` with `key_delay_ms` (`0..=500`, default `8`) over 1000 Hz HID (max `4096` bytes).
- When `paste: true`: writes `text` to the guest clipboard and triggers `paste_shortcut` (defaults to `ctrl+v`), returning `503` if the clipboard bridge is unavailable (use `paste: false` on zero-agent macOS SIP ON).

---

### 6. `POST /api/v1/wait-stable` & `POST /api/v1/wait-change`

#### `POST /api/v1/wait-stable`
Waits until the framebuffer (or optional `rect`) stays within `max_changed_ratio` (per-channel tolerance `channel_tol`) for `quiet_ms`, eliminating blind `sleep()` calls after opening apps or dialogs.

```bash
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"quiet_ms":80,"timeout_ms":5000,"max_changed_ratio":0.002,"channel_tol":6,"rect":[0,0,1920,1080],"console_idx":0}' \
  "$BASE/wait-stable"
# -> {"stable":true,"frame_seq":489,"changed_ratio":0.0,"elapsed_ms":102,"console_idx":0}
```

Defaults: `quiet_ms=80` (max `30000`), `timeout_ms=5000` (max `60000`), `max_changed_ratio=0.002`, `channel_tol=6`, `console_idx=0`.

#### `POST /api/v1/wait-change`
Blocks until at least `min_changed_pixels` change relative to the frame captured at request start (or timeout).

```bash
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"rect":[0,0,800,600],"timeout_ms":5000,"min_changed_pixels":10,"sample_step":2,"console_idx":0}' \
  "$BASE/wait-change"
# -> {"changed":true,"frame_seq":490,"changed_pixels":214,"elapsed_ms":19}
```

---

### 7. `GET /api/v1/ui-tree` (`ui.1` Compact Columnar Diffs)

Returns a token-efficient structured UI snapshot (`schema: "ui.1"`) built from pure-Rust dirty-tile diffing, geometry detection (buttons/inputs/containers), and optional `ocrs` text recognition (`--features automation-ocr`). Supports both `GET` query params and `POST` JSON body.

| Parameter | Default | Meaning |
| --- | --- | --- |
| `since` | _(none)_ | Prior `rev` integer; when matching the current `epoch`, returns an incremental diff (`added`, `updated`, `removed`) instead of the full table. |
| `scope` | `active` | `active` (focused/changed regions) or `full` (entire display). |
| `limit` | `256` | Max elements returned. |

Response fields include `schema` (`"ui.1"`), `epoch`, `rev`, `screen_hash` (full visual hash), `state_hash` (interactive UI state hash), `cols` (`["id","role","text","x","y","w","h","flags","known","ocr_conf","vis_conf","track_conf"]`), and compact `rows` / delta arrays.

```bash
# Initial full tree
curl -fsS "${AUTH[@]}" "$BASE/ui-tree?scope=active&limit=256"

# Subsequent incremental delta (tiny payload, ~5-15 ms)
curl -fsS "${AUTH[@]}" "$BASE/ui-tree?since=1&scope=active"
```

---

### 8. `GET /api/v1/ui-tree/crop` (Annotated Multimodal Decision Crop)

Renders a padded, optionally annotated JPEG/PNG crop around specific `ui.1` element IDs from an exact `(epoch, rev)` snapshot — designed for external multimodal decision models! Returns `409` if `epoch`/`rev` is stale or `404` if IDs are not found.

| Query | Default | Meaning |
| --- | --- | --- |
| `epoch` | _(required)_ | `epoch` string from `/api/v1/ui-tree` or `NEEDS_DECISION`. |
| `rev` | _(required)_ | `rev` integer from `/api/v1/ui-tree` or `NEEDS_DECISION`. |
| `ids` | _(all)_ | Comma-separated element IDs to frame & annotate (e.g. `e1,e2,e3`). |
| `pad` | `32` | Padding pixels around the union bounding box. |
| `max_edge` | `1024` | Max output width/height in pixels. |
| `annotate` | `1` | Draw bounding boxes + labels (`1`/`true` or `0`/`false`). |
| `neutral_labels` | `1` | Use neutral `A`/`B`/`C`... labels mapped in `X-Label-Map` (`1` or `0`). |
| `format` | `jpeg` | `jpeg` (default) or `png`. |
| `quality` | `80` | JPEG quality `1..=100`. |

Response headers: `X-Epoch`, `X-Rev`, `X-Frame-Width`, `X-Frame-Height`, `X-Crop-Rect`, `X-Label-Map` (JSON mapping labels → element IDs), `X-Encode-Ms`.

```bash
curl -fsS -D headers.txt "${AUTH[@]}" \
  "$BASE/ui-tree/crop?epoch=e1&rev=2&ids=el_1,el_2&pad=32&annotate=1&format=jpeg&quality=80" \
  -o decision_crop.jpg
```

---

### 9. Icon / Sprite Template Matching (`/api/v1/templates`, `/api/v1/find-template`)

Pure-Rust normalized cross-correlation (NCC) template registry for icons, glyphs, or non-text controls (dimensions `1..=256`).

```bash
# Register directly from a screen rectangle (or pass width + height + bgra_base64)
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"id":"close_btn","rect":[1880,8,24,24]}' \
  "$BASE/templates"

# Search the live framebuffer
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{"id":"close_btn","threshold":0.85,"max_matches":5,"region":[0,0,1920,120]}' \
  "$BASE/find-template"

# Remove template
curl -fsS -X DELETE "${AUTH[@]}" "$BASE/templates?id=close_btn"
```

---

### 10. Bounded Conditional Micro-Plans (`POST /api/v1/plan` & `POST /api/v1/plan/resume`)

Executes up to **64 declarative steps** (max `128` transitions, `deadline_ms` default `15000`, max `60000`) locally inside `selkies-qemu` in a single round-trip — eliminating per-step network latency while staying 100% deterministic and auditable.

Supported step `op` values:
`click`, `click_id`, `click_text`, `type_into`, `key`, `scroll`, `drag`, `clipboard_set`, `clipboard_get`, `upload`, `wait_change`, `wait_stable`, `wait_text`, `find_template`, `assert_text`, `assert_state`, `branch`, `decide`.

Key reliability & safety semantics:
- **Idempotency (`idempotency_key`):** Deduplicates retries (up to `128` cached responses / `4 MiB` cap / `300 s` TTL; rejects in-flight duplicates with `429`).
- **Irreversible Steps (`"irreversible": true`):** Never retried or re-entered via `on_fail: {"action":"jump", ...}`; if an irreversible step times out, the plan halts immediately with `"status": "outcome_unknown"` rather than guessing.
- **`NEEDS_DECISION` → `RESUME`:** When a `decide` step runs, a `click_text`/`type_into`/`find_template` step encounters ambiguity (`ambiguity_policy: "needs_decision"`, the default) or low confidence, or `on_fail: {"action": "needs_decision"}` fires, execution pauses safely (releasing held keys), emits a single-use 64-hex CSPRNG `resume_token` (`30 s` TTL, bound to `session_id` + `state_hash`), and returns `candidates` + `ui_diff`.
- **Atomic `STATE_CHANGED` Guard:** On `POST /api/v1/plan/resume`, `selkies-qemu` acquires the per-console execution lock and re-verifies `state_hash`. If the guest UI changed while paused, the action is **not** dispatched and the plan returns `"status": "state_changed"` with a fresh `ui_diff`.

#### Example: Open Notepad, paste marker, verify clipboard, and pause for decision

```bash
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{
    "plan_id": "notepad-demo",
    "session_id": "agent-1",
    "idempotency_key": "req-001",
    "console_idx": 0,
    "deadline_ms": 15000,
    "steps": [
      { "id": "open-run", "op": "key", "key": "r", "modifiers": ["win"] },
      { "id": "settle-run", "op": "wait_stable", "quiet_ms": 100, "timeout_ms": 3000 },
      { "id": "launch", "op": "type_into", "text": "notepad\n", "paste": false, "key_delay_ms": 8 },
      { "id": "settle-app", "op": "wait_stable", "quiet_ms": 120, "timeout_ms": 4000 },
      { "id": "paste-marker", "op": "type_into", "text": "HELLO-FROM-PLAN", "paste": true },
      { "id": "confirm", "op": "decide", "reason": "Verify text before closing" }
    ]
  }' \
  "$BASE/plan"
```

When `"status": "needs_decision"` returns `resume_token`, resume with `choose_id`, `choose_point`, `skip`, `abort`, or `override_step`:

```bash
curl -fsS "${AUTH[@]}" -H 'Content-Type: application/json' \
  -d '{
    "resume_token": "<64-hex-token-from-plan-response>",
    "session_id": "agent-1",
    "decision": { "action": "skip" }
  }' \
  "$BASE/plan/resume"
```

---

### 11. Low-Level Input & Batch Endpoints

All pointer/keyboard actions accept optional `"console_idx": 0` (primary) and serialize per console to prevent interleaved cursor paths:

- `POST /api/v1/mouse/move`: `{"x":640,"y":360,"steps":12,"duration_ms":120,"console_idx":0}`
- `POST /api/v1/mouse/click`: `{"x":640,"y":360,"button":"left","count":1,"hold_ms":25,"console_idx":0}` (`left`, `right`, `middle`, `side`/`back`, `extra`/`forward`)
- `POST /api/v1/mouse/drag`: `{"from":[200,200],"to":[700,500],"button":"left","steps":12,"duration_ms":120,"console_idx":0}`
- `POST /api/v1/mouse/scroll`: `{"x":640,"y":360,"dy":-3,"dx":0,"console_idx":0}`
- `POST /api/v1/mouse/rel`: `{"dx":12.5,"dy":-4.0,"button":"left","pressed":true,"console_idx":0}`
- `POST /api/v1/keyboard/key`: `{"key":"space","action":"tap","modifiers":["meta"],"hold_ms":20}` (`action`: `tap`|`down`|`up`; modifiers: `ctrl`/`lctrl`/`rctrl`, `shift`/`lshift`/`rshift`, `alt`/`option`/`lalt`/`ralt`, `meta`/`cmd`/`command`/`win`/`super`/`lmeta`/`rmeta`; raw codes: `evdev:<u32>`)
- `POST /api/v1/keyboard/release-all`: releases all held keys & mouse buttons.
- `POST /api/v1/batch`: up to 64 sequential actions (`move`, `click`, `drag`, `scroll`, `rel`, `key`, `type`, `sleep`, `wait_change`, `release_all`).

---

## Zero-Dependency MCP Server & Decision-Model Reference Kit

For out-of-the-box integration with Claude Code, Codex, Kimi, or a local calibrated System-1 decision model (zero external Python dependencies, persistent HTTP/1.1 keep-alive & Unix socket client, JSON-RPC 2.0 stdio MCP server, AA-Symmetry neutral-label permutation, and text-first + multimodal crop escalation), see [`tools/automation-mcp/README.md`](../tools/automation-mcp/README.md).

## Plugging in External Text / Multimodal Decision Models

For fast, low-token agent loops, keep deterministic UI mechanics inside `POST /api/v1/plan` and invoke your external LLM / VLM / small decision model **only when `ui.1` changes or `NEEDS_DECISION` fires**:

```python
import json
import os
import urllib.request

BASE = "http://127.0.0.1:9090/api/v1"
HEADERS = {
    "Authorization": f"Bearer {os.environ['AUTOMATION_TOKEN']}",
    "Content-Type": "application/json",
}


def api(method, path, payload=None):
    data = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(BASE + path, data=data, method=method, headers=HEADERS)
    with urllib.request.urlopen(req, timeout=35) as resp:
        return resp.read(), dict(resp.headers)


# 1. Read compact ui.1 tree (text-only decision model often needs zero pixels!)
raw, _ = api("GET", "/ui-tree?scope=active")
tree = json.loads(raw)

# 2. Dispatch a bounded local micro-plan (runs at local HID speed in 1 round-trip)
plan_raw, _ = api(
    "POST",
    "/plan",
    {
        "session_id": "orchestrator-1",
        "deadline_ms": 15000,
        "steps": [
            {"op": "click_text", "text": "Continue", "ambiguity_policy": "needs_decision"},
            {"op": "wait_stable", "quiet_ms": 100, "timeout_ms": 5000},
        ],
    },
)
res = json.loads(plan_raw)

# 3. If ambiguous or uncertain, fetch ONLY a padded annotated JPEG crop for a VLM/decision model
if res["status"] == "needs_decision":
    ids = ",".join(c["id"] for c in res.get("candidates", []))
    crop_url = (
        f"/ui-tree/crop?epoch={res['epoch']}&rev={res['rev']}"
        f"&ids={ids}&pad=32&annotate=1&neutral_labels=1&format=jpeg&quality=80"
    )
    crop_jpeg, crop_hdrs = api("GET", crop_url)
    label_map = json.loads(crop_hdrs.get("X-Label-Map", "[]"))

    # Pass (crop_jpeg, label_map, res["candidates"]) to your external decision model:
    chosen_id = res["candidates"][0]["id"]  # replace with model choice

    # 4. Resume atomically — rejected with status="state_changed" if UI moved underneath!
    resume_raw, _ = api(
        "POST",
        "/plan/resume",
        {
            "resume_token": res["resume_token"],
            "session_id": "orchestrator-1",
            "decision": {"action": "choose_id", "element_id": chosen_id},
        },
    )
    print(json.loads(resume_raw))
```

This `ui.1` → `POST /api/v1/plan` → `NEEDS_DECISION` → `GET /api/v1/ui-tree/crop` → `POST /api/v1/plan/resume` pattern keeps happy-path latency in milliseconds, sends tiny annotated crops instead of repeated full-screen PNGs, and guarantees atomic `state_hash` safety on every resumed action.
