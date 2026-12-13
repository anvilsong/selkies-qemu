# Zero-Guest-Agent Automation API

`selkies-qemu` can expose host-side screenshots and UI input through a small HTTP/1.1 API. It is implemented in pure Rust, uses no guest agent, and adds no dependencies. The API is **disabled by default**.

## Why it works before and outside the guest OS

Screenshots come from the same QEMU D-Bus display events that drive Selkies, or from an explicitly configured FastFrame transport. Input is sent through the existing `InputEvent` channel to `DBusInputState`:

- When the optional `usbredir` composite HID device is ready, input uses its 1000 Hz keyboard, absolute tablet, and relative mouse interfaces.
- Before that device is ready, during early boot, or after a disconnect, the same events automatically fall back to QEMU D-Bus input.

Neither path needs software inside the guest. The API therefore works at BIOS/OVMF prompts, FileVault and BitLocker PIN screens, login and UAC screens, macOS with SIP enabled, and ordinary Windows or Linux desktops. Screenshot capture and input do not depend on guest drivers for an automation agent.

When automation is enabled on `BACKEND=dbus`, the D-Bus listener advertises CPU-readable `ScanoutMap`/inline capture instead of DMA-BUF so the safe Rust tap can always read pixels. The existing zero-copy shared-memory display path remains in use. With both automation variables empty, there is no hub, listener task, framebuffer copy, or change to display negotiation.

Only the primary console (`console_idx=0`) is exposed by this API.

## Enable and secure the API

| Variable | Default | Meaning |
| --- | --- | --- |
| `AUTOMATION_SOCKET` | _(empty)_ | Unix HTTP socket path. Empty disables this listener. Parent directories are created; stale sockets are replaced; the socket is chmod `0600`. |
| `AUTOMATION_LISTEN` | _(empty)_ | TCP `host:port`, for example `127.0.0.1:9090`. Empty disables this listener. |
| `AUTOMATION_TOKEN` | _(empty)_ | Bearer token. Required and must be non-empty when `AUTOMATION_LISTEN` is set. Redacted from `Config` debug output. |
| `AUTOMATION_ALLOW_REMOTE` | `0` | Set to `1` to permit a non-loopback TCP bind. Loopback-only otherwise. |

Security rules are fail-closed:

- **Unix socket:** local filesystem permissions (`0600`) authenticate access as the local user. Requests do not need an Authorization header, even when `AUTOMATION_TOKEN` is also set for a TCP listener.
- **TCP:** every request always requires `Authorization: Bearer <AUTOMATION_TOKEN>`. Missing or incorrect credentials receive `401`. Token comparison is constant-time with respect to token contents.
- TCP accepts only `127.0.0.1`, `[::1]`, or `localhost` unless `AUTOMATION_ALLOW_REMOTE=1` is explicitly configured. Other hostnames are not resolved to decide whether they are loopback.
- Automation is supported only with `BACKEND=dbus`; configuring it with another backend is rejected.
- The TCP server is plaintext HTTP. If remote access is enabled, use a trusted isolated network or an authenticated TLS tunnel/proxy and protect the token as a secret.

Unix-only example:

```sh
export AUTOMATION_SOCKET=/run/vmshare/automation.sock
```

Loopback TCP example:

```sh
export AUTOMATION_LISTEN=127.0.0.1:9090
export AUTOMATION_TOKEN='replace-with-a-long-random-token'
```

The examples below use `http://localhost` as the dummy URL host for Unix sockets. TCP examples use the required Bearer header:

```sh
curl --unix-socket /run/vmshare/automation.sock http://localhost/api/v1/info
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" http://127.0.0.1:9090/api/v1/info
```

Example `info` response:

```json
{
  "width": 1920,
  "height": 1080,
  "backend": "dbus",
  "input_transport": "usbredir-1000hz",
  "usbredir_ready": true,
  "frame_seq": 481,
  "frame_age_ms": 7,
  "version": "0.2.0"
}
```

`input_transport` is `usbredir-1000hz` only while the HID device is ready; otherwise it is `qemu-dbus`. Before the first frame, configured display dimensions are returned, `frame_seq` is `0`, and `frame_age_ms` is `null`.

## Request bounds and errors

- Headers: at most 16 KiB; body: at most 256 KiB; request read timeout: 10 seconds.
- One request is handled per connection (`Connection: close`). `Transfer-Encoding` is not supported; use `Content-Length` for JSON bodies.
- Batch: at most 64 actions. Batch sleep: at most 10,000 ms.
- Move/drag: `steps` is `1..=256`, `duration_ms` is at most 5,000 ms.
- Wait-change: timeout is clamped to `1..=30_000` ms; `sample_step` is clamped to `1..=16`.
- JSON endpoints return errors as `{ "error": "description" }`.

| Status | Meaning |
| --- | --- |
| `200` | Success. |
| `400` | Invalid JSON, unknown field, unsupported key/character, invalid geometry, or out-of-range action value. |
| `401` | TCP Bearer credentials are missing or invalid. |
| `404` | Unknown endpoint. |
| `405` | Wrong HTTP method for a known endpoint. |
| `413` | Header or body limit exceeded. |
| `503` | No frame is available yet, or the QEMU input channel is closed. |

Successful input responses include `"ok": true` and may include action-specific fields such as coordinates, `evdev_code`, or `characters`.

## Endpoints

### `GET /api/v1/info`

No request body. Returns display geometry, active input transport, readiness, frame sequence/age, and bridge version as shown above.

```sh
curl --unix-socket /run/vmshare/automation.sock http://localhost/api/v1/info
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" http://127.0.0.1:9090/api/v1/info
```

### `GET /api/v1/screenshot`

Query parameters:

| Name | Default | Meaning |
| --- | --- | --- |
| `x`, `y`, `w`, `h` | full frame | Optional crop. All four must be supplied together. `w`/`h` are clamped at the right/bottom edge; empty or out-of-frame crops are rejected. |
| `scale` | `1` | Integer nearest-neighbor downscale: `1`, `2`, or `4`. Output dimensions use ceiling division. |
| `format` | `png` | Must be `png`. |

Returns `200 image/png`, or `503` before any frame. The PNG is standard 24-bit RGB (color type 2, bit depth 8), encoded with pure-Rust zlib stored-deflate blocks. Response headers:

- `X-Frame-Seq`: source framebuffer sequence.
- `X-Frame-Width`: returned image width after crop and scale.
- `X-Frame-Height`: returned image height after crop and scale.

```sh
curl --unix-socket /run/vmshare/automation.sock \
  'http://localhost/api/v1/screenshot?x=100&y=80&w=640&h=480&scale=2&format=png' \
  --output screen.png
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" \
  'http://127.0.0.1:9090/api/v1/screenshot?x=100&y=80&w=640&h=480&scale=2&format=png' \
  --output screen.png
```

### `POST /api/v1/wait-change`

Request schema (every field optional):

```json
{
  "rect": [0, 0, 800, 600],
  "timeout_ms": 5000,
  "min_changed_pixels": 1,
  "sample_step": 1
}
```

`rect` is `[x, y, width, height]` and is clamped to the frame. Omitting it watches the full frame. The baseline is captured when the request starts. Each new frame sequence is compared against that baseline, ignoring the alpha/X byte. `sample_step` samples every Nth pixel in both axes. The call returns immediately when the threshold is reached, or at timeout.

```json
{
  "changed": true,
  "frame_seq": 482,
  "changed_pixels": 137,
  "elapsed_ms": 21
}
```

On timeout, `changed` is `false` and `changed_pixels` contains the last observed difference count. Waiting for the first captured frame is supported.

```sh
curl --unix-socket /run/vmshare/automation.sock \
  -H 'Content-Type: application/json' \
  -d '{"rect":[0,0,800,600],"timeout_ms":5000,"min_changed_pixels":10,"sample_step":2}' \
  http://localhost/api/v1/wait-change
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"rect":[0,0,800,600],"timeout_ms":5000,"min_changed_pixels":10,"sample_step":2}' \
  http://127.0.0.1:9090/api/v1/wait-change
```

### `POST /api/v1/mouse/move`

```json
{ "x": 640, "y": 360, "steps": 12, "duration_ms": 120 }
```

`x` and `y` are required integer coordinates. `steps` defaults to `1`; `duration_ms` defaults to `0`. Motion is linearly interpolated from the API's last cursor position. Coordinates are clamped to the current display.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"x":640,"y":360,"steps":12,"duration_ms":120}' \
  http://localhost/api/v1/mouse/move
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"x":640,"y":360,"steps":12,"duration_ms":120}' \
  http://127.0.0.1:9090/api/v1/mouse/move
```

### `POST /api/v1/mouse/click`

All fields optional:

```json
{ "x": 640, "y": 360, "button": "left", "count": 1, "hold_ms": 25 }
```

If `x` or `y` is present, the pointer moves first; an omitted coordinate uses the last API cursor position. Buttons are `left`, `right`, `middle`, `side`/`back`, and `extra`/`forward`. `count` is `1..=5`; `hold_ms` is `0..=5000`.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"x":640,"y":360,"button":"left","count":2,"hold_ms":25}' \
  http://localhost/api/v1/mouse/click
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"x":640,"y":360,"button":"left","count":2,"hold_ms":25}' \
  http://127.0.0.1:9090/api/v1/mouse/click
```

### `POST /api/v1/mouse/drag`

```json
{
  "from": [200, 200],
  "to": [700, 500],
  "button": "left",
  "steps": 12,
  "duration_ms": 120
}
```

Moves to `from`, presses the button, interpolates to `to`, then releases the button. `from` and `to` are required. `steps` defaults to `12`; `duration_ms` defaults to `120`.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"from":[200,200],"to":[700,500],"button":"left","steps":12,"duration_ms":120}' \
  http://localhost/api/v1/mouse/drag
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"from":[200,200],"to":[700,500],"button":"left","steps":12,"duration_ms":120}' \
  http://127.0.0.1:9090/api/v1/mouse/drag
```

### `POST /api/v1/mouse/scroll`

```json
{ "x": 640, "y": 360, "dy": -3, "dx": 0 }
```

Optional `x`/`y` move first. `dy` is vertical wheel detents (positive up, negative down); `dx` is horizontal detents (positive right, negative left). Both default to `0`.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"x":640,"y":360,"dy":-3,"dx":0}' \
  http://localhost/api/v1/mouse/scroll
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"x":640,"y":360,"dy":-3,"dx":0}' \
  http://127.0.0.1:9090/api/v1/mouse/scroll
```

### `POST /api/v1/mouse/rel`

```json
{ "dx": 12.5, "dy": -4.0, "button": "left", "pressed": true }
```

`dx` and `dy` are required finite relative deltas. `button` and `pressed` are optional; when supplied, they emit a button event after motion. `pressed` defaults to `true` when `button` is present and cannot be supplied without `button`.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"dx":12.5,"dy":-4.0,"button":"left","pressed":true}' \
  http://localhost/api/v1/mouse/rel
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"dx":12.5,"dy":-4.0,"button":"left","pressed":true}' \
  http://127.0.0.1:9090/api/v1/mouse/rel
```

### `POST /api/v1/keyboard/key`

```json
{
  "key": "enter",
  "action": "tap",
  "modifiers": ["ctrl", "shift"],
  "hold_ms": 20
}
```

`action` is `tap` (default), `down`, or `up`. A tap presses modifiers, presses the key, waits `hold_ms` (default `20`, maximum `5000`), releases the key, then releases modifiers in reverse order. Modifiers are allowed only for `tap`.

Key names are case-insensitive:

- `enter`/`return`, `esc`/`escape`, `tab`, `backspace`, `delete`/`del`, `insert`/`ins`, `space`.
- `up`, `down`, `left`, `right`, `home`, `end`, `pageup`/`pgup`, `pagedown`/`pgdn`.
- `capslock`, `numlock`, `scrolllock`, `printscreen`/`prtsc`, `pause`, `menu`/`compose`.
- `f1` through `f24`, letters `a` through `z`, digits `0` through `9`.
- `minus`, `equal`, `leftbrace`, `rightbrace`, `backslash`, `semicolon`, `apostrophe`, `grave`, `comma`, `dot`/`period`, `slash`.
- Modifiers: `ctrl`/`lctrl`/`rctrl`, `shift`/`lshift`/`rshift`, `alt`/`option`/`lalt`/`ralt`, `meta`/`cmd`/`command`/`win`/`super`/`lmeta`/`rmeta`.
- Raw Linux codes: `evdev:<u32>`.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"key":"a","action":"tap","modifiers":["ctrl"],"hold_ms":20}' \
  http://localhost/api/v1/keyboard/key
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"key":"a","action":"tap","modifiers":["ctrl"],"hold_ms":20}' \
  http://127.0.0.1:9090/api/v1/keyboard/key
```

### `POST /api/v1/keyboard/type`

```json
{ "text": "Hello, World!\n", "key_delay_ms": 8 }
```

Types US-QWERTY printable ASCII (`0x20..=0x7e`), newline, and tab, with explicit Shift events where needed. `key_delay_ms` defaults to `8` and is clamped to `0..=500`. Text is limited to 4096 bytes. Any non-ASCII or unsupported control character returns `400` before any key is sent; the API does not pretend to provide guest IME or clipboard support.

Response example: `{ "ok": true, "characters": 14 }`.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"text":"Hello, World!\n","key_delay_ms":8}' \
  http://localhost/api/v1/keyboard/type
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"text":"Hello, World!\n","key_delay_ms":8}' \
  http://127.0.0.1:9090/api/v1/keyboard/type
```

### `POST /api/v1/keyboard/release-all`

No request body. Releases held keyboard keys and pointer buttons on the active input path.

```sh
curl --unix-socket /run/vmshare/automation.sock -X POST \
  http://localhost/api/v1/keyboard/release-all
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -X POST \
  http://127.0.0.1:9090/api/v1/keyboard/release-all
```

### `POST /api/v1/batch`

Up to 64 actions execute sequentially. Action payloads use the same fields as the individual endpoints, with `"type"` selecting the action: `move`, `click`, `drag`, `scroll`, `rel`, `key`, `type`, `sleep`, `wait_change`, or `release_all`.

- `sleep` uses `{ "type": "sleep", "ms": 100 }`, maximum 10,000 ms.
- `wait_change` uses `{ "type": "wait_change", "timeout_ms": 1000, ... }`.
- `release_all` uses `{ "type": "release_all" }`.

```json
{
  "actions": [
    { "type": "move", "x": 400, "y": 300 },
    { "type": "click", "button": "left", "hold_ms": 25 },
    { "type": "type", "text": "Hello\n", "key_delay_ms": 8 },
    { "type": "wait_change", "timeout_ms": 1000, "min_changed_pixels": 1 },
    { "type": "release_all" }
  ]
}
```

Success response:

```json
{
  "ok": true,
  "steps_executed": 5,
  "results": [
    { "action": "move", "result": { "ok": true, "x": 400.0, "y": 300.0 } }
  ],
  "frame_seq": 483
}
```

The `results` array contains one entry per completed action; the abbreviated example above shows its shape. Execution stops at the first error and returns the corresponding HTTP error. Earlier actions may already have been applied, so agents should inspect the next screenshot before retrying. Input actions and batches are serialized to prevent cursor paths from interleaving.

```sh
curl --unix-socket /run/vmshare/automation.sock -H 'Content-Type: application/json' \
  -d '{"actions":[{"type":"move","x":400,"y":300},{"type":"click","hold_ms":25},{"type":"type","text":"Hello\n","key_delay_ms":8},{"type":"release_all"}]}' \
  http://localhost/api/v1/batch
curl -H "Authorization: Bearer $AUTOMATION_TOKEN" -H 'Content-Type: application/json' \
  -d '{"actions":[{"type":"move","x":400,"y":300},{"type":"click","hold_ms":25},{"type":"type","text":"Hello\n","key_delay_ms":8},{"type":"release_all"}]}' \
  http://127.0.0.1:9090/api/v1/batch
```

## Minimal Python / VLM agent loop

This example uses only Python's standard library. Replace `vlm_or_ocr_and_choose_action` with a VLM, OCR, MCP client, or deterministic policy. The wait runs concurrently with input so its baseline precedes the UI update.

```python
import json
import os
import urllib.request
from concurrent.futures import ThreadPoolExecutor

BASE = "http://127.0.0.1:9090/api/v1"
TOKEN = os.environ["AUTOMATION_TOKEN"]


def request(method, path, payload=None):
    body = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(
        BASE + path,
        data=body,
        method=method,
        headers={
            "Authorization": f"Bearer {TOKEN}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(req, timeout=35) as response:
        return response.read(), response.headers


def vlm_or_ocr_and_choose_action(png_bytes):
    # Send the standard RGB PNG to any external VLM/OCR/MCP client and return
    # a batch-compatible action, for example {"type": "click", "x": 640, "y": 360}.
    raise NotImplementedError


with ThreadPoolExecutor(max_workers=2) as pool:
    while True:
        png, _ = request("GET", "/screenshot")
        action = vlm_or_ocr_and_choose_action(png)

        pending = pool.submit(
            request,
            "POST",
            "/wait-change",
            {"timeout_ms": 5000, "min_changed_pixels": 1, "sample_step": 2},
        )
        _, _ = request("POST", "/batch", {"actions": [action]})
        changed, _ = pending.result()
        print(json.loads(changed))
```

For a Unix socket, use `curl --unix-socket` from the agent host or an HTTP client with Unix-socket support; no Bearer header is needed on that transport.
