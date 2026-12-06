# selkies-qemu

[![CI](https://github.com/selkies-qemu/selkies-qemu/actions/workflows/ci.yml/badge.svg)](https://github.com/selkies-qemu/selkies-qemu/actions/workflows/ci.yml)
[![Go 1.24+ | Zero Dependencies](https://img.shields.io/badge/Go-1.24%2B%20%7C%200%20deps-00ADD8?logo=go&logoColor=white)](go.mod)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)
[![Selkies 2.0](https://img.shields.io/badge/Selkies-2.0.0-6E56CF)](https://github.com/selkies-project/selkies)

**High-framerate (60 fps) HTML5 browser streaming for QEMU virtual machines powered by [Selkies 2.0](https://github.com/selkies-project/selkies).**

`selkies-qemu` is a standalone, **zero-CGO, zero-dependency Go sidecar** that bridges either:

- **QEMU's native D-Bus display + QMP (`BACKEND=dbus`)** — works with Linux, macOS, BSD, and Windows guests with **no in-guest display agent** and **no VNC 33 Hz polling ramp**, or
- **FreeRDP 3.x (`BACKEND=rdp`)** — a drop-in 60 fps video + audio + clipboard replacement for noVNC alongside Windows QEMU containers (such as [`dockurr/windows`](https://hub.docker.com/r/dockurr/windows))

into an embedded headless **Xvfb + PulseAudio + Selkies 2.0** (`pixelflux` + `pcmflux`) stack.

---

## Architecture

```mermaid
flowchart LR
  subgraph Guests["VM Backends"]
    direction TB
    QEMU["QEMU VM<br/>-display dbus,p2p=yes<br/>-qmp unix:/run/qemu/qmp.sock<br/>(optional raw PCM audio sock)"]
    WIN["Windows / RDP VM<br/>TCP :3389 (RDP + RFX + Audio)"]
  end

  subgraph Sidecar["selkies-qemu Container"]
    direction TB
    GO["selkies-qemu<br/>(Go stdlib, CGO_ENABLED=0)"]
    XVFB["Xvfb (:99)<br/>Virtual Framebuffer"]
    PA["PulseAudio<br/>Null Sink (sq_audio.monitor)"]
    RDP["xfreerdp3<br/>(/from-stdin, RFX)"]
    SELKIES["Selkies 2.0<br/>(pixelflux + pcmflux)<br/>:8080"]

    GO -- "X11 PutImage (BIG-REQUESTS)<br/>& InputOnly XTEST relay" --> XVFB
    GO -- "pacat PCM feeder<br/>(drop-oldest queue)" --> PA
    GO -- "supervises" --> RDP
    RDP -- "renders frames" --> XVFB
    RDP -- "plays RDP audio" --> PA
    GO -- "supervises + locks env" --> SELKIES
    XVFB -- "capture + XTEST input" --> SELKIES
    PA -- "sq_audio.monitor" --> SELKIES
  end

  BROWSER["Browser<br/>WebRTC / WebSocket HTML5 Client"]

  QEMU <-- "QMP + p2p D-Bus (SCM_RIGHTS)" --> GO
  WIN <-- "RDP + CLIPRDR + RDPSND" --> RDP
  SELKIES <-- "HTTP / WS / WebRTC<br/>(Basic Auth)" --> BROWSER
```

---

## Why `selkies-qemu` Exists

Upstream [`selkies-project/selkies`](https://github.com/selkies-project/selkies) is intentionally focused on Linux-native desktop and container streaming. Bundling QEMU/libvirt into core Selkies was explicitly declined upstream ([`selkies-project/selkies#178`](https://github.com/selkies-project/selkies/issues/178)), while users running QEMU VMs and containerized Windows desktops (e.g., [`dockur/windows#2262`](https://github.com/dockur/windows/issues/2262)) remain stuck on legacy noVNC consoles with 30–33 Hz caps, idle poll ramps, no audio, and flaky clipboard sync.

`selkies-qemu` solves this as a **clean, out-of-process companion sidecar**:

- Keeps core Selkies untouched and uncoupled from virtualization.
- Ships as a single static Go binary (`CGO_ENABLED=0`, zero third-party Go modules) packaged on official Debian/Python base images with clean **Apache-2.0 / MPL-2.0** licensing (no GPL-3.0 base images).
- Speaks QEMU's `org.qemu.Display1` D-Bus protocol, QMP, and X11 wire protocol directly from pure Go stdlib.

---

## Quick Start

### Mode 1: QEMU D-Bus + QMP (`BACKEND=dbus`)

1. Start QEMU with `-display dbus,p2p=yes`, a QMP Unix socket, and an absolute USB tablet (see [`examples/qemu-launch.sh`](examples/qemu-launch.sh)):

   ```bash
   DISK_IMAGE=/path/to/guest.qcow2 ./examples/qemu-launch.sh
   ```

   Minimal QEMU flags required:

   ```bash
   qemu-system-x86_64 \
     -display dbus,p2p=yes \
     -qmp unix:/run/qemu/qmp.sock,server=on,wait=off \
     -device qemu-xhci,id=xhci.0 \
     -device usb-tablet,bus=xhci.0
   ```

2. Run `selkies-qemu` with Docker Compose ([`examples/docker-compose.qemu-dbus.yml`](examples/docker-compose.qemu-dbus.yml)):

   ```bash
   export SELKIES_AUTH_USER=admin
   export SELKIES_AUTH_PASSWORD=change-me-please
   docker compose -f examples/docker-compose.qemu-dbus.yml up --build
   ```

3. Open `http://127.0.0.1:8080` in your browser and authenticate with your credentials.

> **macOS guests:** Set `QEMU_HEAL_XHCI_TABLET=1` if your QEMU wrapper does not attach `usb-tablet` on `xhci.0` automatically. `selkies-qemu` also disables `SELKIES_MAC_CMD_AS_CTRL` when appropriate so Command shortcuts reach the guest cleanly.

---

### Mode 2: Windows / FreeRDP 3.x (`BACKEND=rdp`)

Replace noVNC on a Windows QEMU container (`dockurr/windows`) with 60 fps Selkies video, PulseAudio sound, and clipboard sync ([`examples/docker-compose.rdp-windows.yml`](examples/docker-compose.rdp-windows.yml)):

1. Store the Windows RDP password in a secret file (never passed in process `argv`):

   ```bash
   mkdir -p examples/secrets
   printf '%s' 'change-me-windows-pw' > examples/secrets/rdp_password
   chmod 600 examples/secrets/rdp_password
   ```

2. Start both services:

   ```bash
   export RDP_PASSWORD=change-me-windows-pw
   export SELKIES_AUTH_USER=admin
   export SELKIES_AUTH_PASSWORD=change-me-console-pw
   docker compose -f examples/docker-compose.rdp-windows.yml up --build
   ```

3. Wait for Windows to boot and open `http://127.0.0.1:8080`. Neither port `8006` (noVNC) nor port `3389` (RDP) needs to be exposed on the host.

---

## Configuration (Environment Variables)

All configuration is environment-first for container deployments.

| Variable | Default | Required | Description |
| --- | --- | --- | --- |
| `BACKEND` | `dbus` | No | Capture/render backend: `dbus` (QEMU D-Bus + QMP) or `rdp` (FreeRDP 3.x). |
| `QMP_SOCKET` | _(empty)_ | When `BACKEND=dbus` | Path to QEMU's QMP Unix socket (e.g. `/run/qemu/qmp.sock`). |
| `AUDIO_SOCKET` | _(empty)_ | No | Optional Unix socket streaming raw 48 kHz s16le stereo PCM audio from QEMU (`BACKEND=dbus`). |
| `QEMU_HEAL_XHCI_TABLET` | `0` | No | Set `1` to hot-add `usb-tablet` on `xhci.0` via QMP if missing (useful for macOS guests). |
| `G_DBUS_COOKIE_SHA1_KEYRING_DIR` | _(auto)_ | No | Optional keyring directory override for `DBUS_COOKIE_SHA1` authentication. |
| `RDP_HOST` | `127.0.0.1` | When `BACKEND=rdp` | Hostname or IP of the target RDP server. |
| `RDP_PORT` | `3389` | No | TCP port of the target RDP server. |
| `RDP_USER` | _(empty)_ | No | RDP username passed to `xfreerdp3`. |
| `RDP_PASSWORD` | _(empty)_ | No | RDP password (piped via `/from-stdin`, never placed in `argv`). |
| `RDP_PASSWORD_FILE` | _(empty)_ | No | Path to a file containing the RDP password (overrides `RDP_PASSWORD`; trailing CR/LF stripped). |
| `RDP_GFX_MODE` | `rfx` | No | FreeRDP GFX pipeline mode: `rfx` (default) or `avc420`. |
| `DISPLAY_NUM` | `:99` | No | Xvfb display number (must start with `:`). |
| `DISPLAY_WIDTH` | `1920` | No | Virtual display width in pixels (`1`–`16384`). |
| `DISPLAY_HEIGHT` | `1080` | No | Virtual display height in pixels (`1`–`16384`). |
| `FPS` | `60` | No | Target stream framerate (`1`–`240`). |
| `SELKIES_PORT` | `8080` | No | TCP port Selkies 2.0 listens on. |
| `SELKIES_BIND_HOST` | `0.0.0.0` | No | Bind host for Selkies (`0.0.0.0` passes `--public`; `127.0.0.1` binds loopback). |
| `SELKIES_AUTH_USER` | _(empty)_ | Paired with password | Basic auth username for Selkies. Must be set together with `SELKIES_AUTH_PASSWORD`. |
| `SELKIES_AUTH_PASSWORD` | _(empty)_ | Paired with user | Basic auth password for Selkies. Forces `SELKIES_MASTER_TOKEN=""` to prevent WS auth bypass. |
| `SELKIES_ENCODER` | `x264enc` | No | Video encoder selector passed to Selkies. |
| `SELKIES_BITRATE` | _(empty)_ | No | Optional encoder bitrate cap in kbps. |
| `LOG_LEVEL` | `info` | No | Log verbosity: `debug`, `info`, `warn`, or `error`. |

---

## Technical Deep-Dive

### 1. 60 Hz Viewer-Gated QMP Screendump Pump + `KickPump`

Unlike QEMU's VNC backend (which polls on a 30 ms timer and ramps down to 3 s when idle), QEMU's `-display dbus,p2p=yes` pushes frames through `org.qemu.Display1.Listener.Update` / `Scanout`. On guests whose virtual GPU does not continuously emit scanout ticks while compositing (notably macOS and certain non-virtio-gpu displays), `selkies-qemu` drives a **60 Hz QMP `screendump /dev/null` pump**:

- **Viewer-gated via `/proc/net/tcp{,6}`:** The pump runs only while at least one `ESTABLISHED` TCP connection is active on `SELKIES_PORT` (cached briefly so 60 Hz checks are near-zero overhead). When nobody is watching, the pump idles completely.
- **Leading-edge `KickPump`:** Pointer moves, clicks, wheel detents, and key presses immediately trigger a burst wake on the pump so interactive latency is not bounded by idle backoff.
- **Non-blocking 3-goroutine display pipeline:** Socket reads, latest-frame coalescing, and X11 flushes are decoupled so a slow Xvfb write never stalls the D-Bus reader or input dispatch.

### 2. `DBUS_COOKIE_SHA1` Cross-PID-Namespace Handshake

To attach to QEMU's peer-to-peer D-Bus display without running a `dbus-daemon`, `selkies-qemu` creates a Unix socket pair, passes one end to QEMU over QMP (`getfd` + `add_client("@dbus-display")`), and speaks the D-Bus wire protocol directly over the other end:

- Tries `EXTERNAL` SASL authentication first.
- Automatically falls back to **`DBUS_COOKIE_SHA1`** when QEMU and `selkies-qemu` live in separate container PID namespaces (where peer credentials cannot always match cleanly), while negotiating `NEGOTIATE_UNIX_FD` (`SCM_RIGHTS`) for shared-memory/DMA-BUF descriptor passing.

### 3. Zero-CGO X11 `BIG-REQUESTS` Writer & `InputOnly` XTEST Relay

Because Selkies 2.0 captures Xvfb and injects browser input via XTEST:

- **Display path (`xframe.go`):** A pure-Go X11 client enables the `BIG-REQUESTS` extension and blits incoming QEMU framebuffers directly into the Xvfb root window with `PutImage` — no `libX11`, no CGO, and no intermediate VNC viewer window. The Xvfb root cursor is blanked with a valid 1×1 transparent XBM bitmap (`xsetroot`) so the browser never renders a frozen ghost cursor over a guest-drawn pointer.
- **Input path (`xinput.go` + `keymap.go`):** A pure-Go X11 client creates a full-screen, override-redirect `InputOnly` window (invisible to screen capture) that receives Selkies' XTEST keyboard, pointer, and wheel events:
  - Queries the live X server keyboard mapping (`GetKeyboardMapping`) to resolve modifiers accurately (including macOS Option/Command keys).
  - Maps physical keycodes (`evdev + 8`) → DOM `KeyboardEvent.code` → QEMU AT set-1 scancodes.
  - Disables Xvfb key autorepeat (so the guest handles repeat cleanly) and paces HID writes (≥2 ms apart) so QEMU's 16-entry HID queue never silently drops modifier bursts.
  - Releases all held keys/buttons automatically on display disconnect.

### 4. FreeRDP 3.x `/from-stdin` Security & PulseAudio Ordering

When running in `BACKEND=rdp` mode:

- **Zero credentials in `argv`:** `xfreerdp3` is always invoked with `/from-stdin` and the password written over an anonymous pipe, never via `/p:` on the command line (invisible in `ps` / `/proc/<pid>/cmdline`).
- **Deterministic PulseAudio startup:** `selkies-qemu` starts `pulseaudio --system` with a container-local anonymous Unix socket (`/tmp/pulse-native`) and null sink (`sq_audio`), then gates `xfreerdp3` startup on `pactl info` readiness — preventing FreeRDP 3.x's PulseAudio backend from aborting on connect races.
- **Selkies auth hardening:** When `SELKIES_AUTH_USER` and `SELKIES_AUTH_PASSWORD` are set, `selkies-qemu` locks `SELKIES_ENABLE_BASIC_AUTH=true|locked`, pins `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD=""`, and pins `SELKIES_MASTER_TOKEN=""` so WebSocket handshakes cannot bypass Basic authentication.

### 5. Optional Helper Scripts (`scripts/`)

- [`scripts/patch_selkies_clipboard.py`](scripts/patch_selkies_clipboard.py) — Applied by default during `docker build` (`--build-arg APPLY_CLIPBOARD_PATCH=0` to disable). Fixes cold one-gesture `Ctrl/Cmd+V` host→guest paste ordering across browsers and adds Chromium clipboard-read priming on user gestures, with cache-busting asset renames.
- [`scripts/patch_selkies_loopback.py`](scripts/patch_selkies_loopback.py) — Standalone helper for users running **Selkies 1.x** deployments where `"0.0.0.0"` is hardcoded in `selkies.py`; rewrites the WebSocket and control-plane binds to honor `SELKIES_BIND_HOST` (default `127.0.0.1`). Not needed on Selkies 2.0 (which supports loopback vs `--public` natively).

---

## Container Runtime & Security Notes

- **PulseAudio runtime directory:** The image pre-creates `/var/run/pulse` (`0755`) and supervises `pulseaudio --system --disable-shm` with a container-local Unix socket at `/tmp/pulse-native` (`XDG_RUNTIME_DIR=/var/run/pulse`). Do **not** bind-mount `/tmp` from the host into the container.
- **Shared memory:** Allocate at least `shm_size: "512m"` in Docker Compose so Xvfb, `pixelflux`, and FreeRDP have ample shared memory at 1080p/1440p 60 fps.
- **Network exposure:** Bind port `8080` to `127.0.0.1` (`127.0.0.1:8080:8080`) and place a TLS reverse proxy in front of `selkies-qemu` for remote access. Always set `SELKIES_AUTH_USER` and `SELKIES_AUTH_PASSWORD` on shared networks.
- **Healthcheck:** The Dockerfile probes `http://127.0.0.1:${SELKIES_PORT:-8080}/api/health`, which Selkies 2.0 serves unauthenticated even when Basic auth is enabled.
- **Platform:** The hash-locked Python wheel closure in [`scripts/selkies-requirements.txt`](scripts/selkies-requirements.txt) and the pinned `pixelflux`/`pcmflux` wheels target `linux/amd64` (`x86_64`).

---

## Building Locally

```bash
# Run Go checks and unit tests (zero external dependencies)
CGO_ENABLED=0 go vet ./...
go test -race -count=1 ./...
CGO_ENABLED=0 go build -trimpath -ldflags="-s -w" -o ./selkies-qemu ./cmd/selkies-qemu

# Build the container image (linux/amd64)
docker build --platform linux/amd64 -t selkies-qemu:local .
```

---

## Licensing

`selkies-qemu` is licensed under the **Apache License 2.0** (see [`LICENSE`](LICENSE)).

Component license boundaries in the container image:

| Component | License | Relationship |
| --- | --- | --- |
| `selkies-qemu` (Go binary & scripts) | **Apache-2.0** | Original code in this repository |
| [`selkies`](https://github.com/selkies-project/selkies) 2.0, `pixelflux`, `pcmflux` | **MPL-2.0** | Installed from official PyPI / GitHub releases; weak file-level copyleft, compatible with Apache-2.0 |
| [`FreeRDP`](https://github.com/FreeRDP/FreeRDP) 3.x (`freerdp3-x11`) | **Apache-2.0** | Installed from Debian `trixie` packages |
| QEMU (`org.qemu.Display1` D-Bus / QMP) | Out-of-process IPC | Communicates strictly over Unix sockets; no QEMU source or GPL code is linked or bundled |

Official Debian, Go, and Python base images are used exclusively — no GPL-3.0 desktop base images are referenced.

---

## Roadmap

- [ ] Multi-arch (`linux/arm64`) wheel lockfile and Docker manifest support
- [ ] Optional QEMU `org.qemu.Display1.Clipboard` integration for Linux/Windows D-Bus guests
- [ ] Hardware encoder passthrough documentation (VA-API / NVENC) for `pixelflux`
- [ ] Direct Wayland / headless Smithay compositor path once Selkies 2.x external framebuffer ingestion matures
- [ ] Upstream generic web-client clipboard improvements to [`selkies-project/selkies`](https://github.com/selkies-project/selkies)
