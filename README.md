# selkies-qemu

[![CI](https://github.com/selkies-qemu/selkies-qemu/actions/workflows/ci.yml/badge.svg)](https://github.com/selkies-qemu/selkies-qemu/actions/workflows/ci.yml)
[![Go 1.24+ | Zero Dependencies](https://img.shields.io/badge/Go-1.24%2B%20%7C%200%20deps-00ADD8?logo=go&logoColor=white)](go.mod)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)
[![Selkies 2.3.0](https://img.shields.io/badge/Selkies-2.3.0-6E56CF)](https://github.com/selkies-project/selkies)

**High-framerate (60 fps) HTML5 browser streaming for QEMU virtual machines powered by [Selkies 2.3.0](https://github.com/selkies-project/selkies) (pure-Rust server + XLibre `Xvfb`).**

`selkies-qemu` is a standalone, **zero-CGO, zero-dependency Go sidecar** that bridges either:

- **QEMU's native D-Bus display + QMP (`BACKEND=dbus`)** — works with Linux, macOS, BSD, and Windows guests with **no in-guest display agent**, **zero-copy `ScanoutMap` (`Unix.Map` `memfd`) reads**, and **no VNC 33 Hz polling ramp**, or
- **FreeRDP 3.x (`BACKEND=rdp`)** — a drop-in 60 fps video + low-latency audio + clipboard + dynamic-resize replacement for noVNC alongside Windows QEMU containers (such as [`dockurr/windows`](https://hub.docker.com/r/dockurr/windows))

into an embedded headless **XLibre `Xvfb` (`SELKIES-FRAMEBUFFER`) + PulseAudio + Selkies 2.3.0** (`pixelflux` + `pcmflux`) stack — with **zero Python runtime** in the container image.

---

## Architecture

```mermaid
flowchart LR
  subgraph Guests["VM Backends"]
    direction TB
    QEMU["QEMU VM<br/>-display dbus,p2p=yes<br/>-qmp unix:/run/qemu/qmp.sock<br/>(optional raw PCM audio sock)"]
    WIN["Windows / RDP VM<br/>TCP :3389 (RDP + RFX/AVC444 + Audio)"]
  end

  subgraph Sidecar["selkies-qemu Container (Zero Python Runtime)"]
    direction TB
    GO["selkies-qemu<br/>(Go stdlib, CGO_ENABLED=0)"]
    XVFB["XLibre Xvfb (:99)<br/>SELKIES-FRAMEBUFFER memfd"]
    PA["PulseAudio 17.0<br/>Null Sink (sq_audio.monitor)"]
    RDP["xfreerdp3<br/>(/from-stdin, RFX/AVC444,<br/>+dynamic-resolution, latency:30)"]
    SELKIES["Selkies 2.3.0 (Rust)<br/>pixelflux + pcmflux + embedded UI<br/>:8080"]

    GO -- "X11 PutImage (BIG-REQUESTS)<br/>& InputOnly XTEST relay" --> XVFB
    GO -- "pacat PCM feeder<br/>(drop-oldest queue)" --> PA
    GO -- "supervises" --> RDP
    RDP -- "renders frames" --> XVFB
    RDP -- "plays RDP audio" --> PA
    GO -- "supervises + locks env" --> SELKIES
    XVFB -- "SELKIES-FRAMEBUFFER memfd<br/>+ XTEST input" --> SELKIES
    PA -- "sq_audio.monitor" --> SELKIES
  end

  BROWSER["Browser<br/>WebSocket / WebRTC HTML5 Client"]

  QEMU <-- "QMP + p2p D-Bus<br/>(SCM_RIGHTS + ScanoutMap memfd)" --> GO
  WIN <-- "RDP + CLIPRDR + RDPSND" --> RDP
  SELKIES <-- "HTTP / WS / WebRTC<br/>(Basic Auth)" --> BROWSER
```

---

## Why `selkies-qemu` Exists

Upstream [`selkies-project/selkies`](https://github.com/selkies-project/selkies) is intentionally focused on Linux-native desktop and container streaming. Bundling QEMU/libvirt into core Selkies was explicitly declined upstream ([`selkies-project/selkies#178`](https://github.com/selkies-project/selkies/issues/178)), while users running QEMU VMs and containerized Windows desktops (e.g., [`dockur/windows#2262`](https://github.com/dockur/windows/issues/2262)) remain stuck on legacy noVNC consoles with 30–33 Hz caps, idle poll ramps, no audio, and flaky clipboard sync.

`selkies-qemu` solves this as a **clean, out-of-process companion sidecar**:

- Keeps core Selkies untouched and uncoupled from virtualization.
- Ships as a single static Go binary (`CGO_ENABLED=0`, zero third-party Go modules) alongside the SHA-256-pinned **Selkies 2.3.0 pure-Rust bundle** on `debian:trixie-slim` with clean **Apache-2.0 / MPL-2.0** licensing (no GPL-3.0 base images, no Python runtime).
- Speaks QEMU's `org.qemu.Display1` D-Bus protocol (including `Unix.Map` `ScanoutMap` / `UpdateMap` `memfd` zero-copy reads), QMP, and X11 wire protocol directly from pure Go stdlib.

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
     -device usb-tablet,bus=xhci.0,port=4,id=mac-tab0
   ```

2. Run `selkies-qemu` with Docker Compose ([`examples/docker-compose.qemu-dbus.yml`](examples/docker-compose.qemu-dbus.yml)):

   ```bash
   export SELKIES_AUTH_USER=admin
   export SELKIES_AUTH_PASSWORD=change-me-please
   docker compose -f examples/docker-compose.qemu-dbus.yml up --build
   ```

3. Open `http://127.0.0.1:8080` in your browser and authenticate with your credentials.

> **macOS guests (`dockurr/macos`):** Pin `-device usb-tablet,bus=xhci.0,port=4,id=mac-tab0` (so `AUDIO=Y`'s `usb-audio` never shifts the HID tablet off USB2 port 4), mount a shared named IPC volume at **both** `/run/vmshare` and `/run/shm` on both containers, set `G_DBUS_COOKIE_SHA1_KEYRING_DIR=/run/vmshare/dbus-keyrings` on both containers (GLib >= 2.84 cross-container auth), and set `SELKIES_MAC_CMD_AS_CTRL=false|locked` so Command shortcuts reach macOS cleanly. Selkies 2.3.0 keeps `capture_cursor` off by default (`SELKIES_USE_BROWSER_CURSORS=true`) while `selkies-qemu` blanks the Xvfb root cursor with `xsetroot` so no ghost cursor overlays macOS's composited pointer. See [`examples/test-harness/`](examples/test-harness/README.md) for the complete golden-image `dockurr/macos` and `dockurr/windows` test harness.

---

### Mode 2: Windows / FreeRDP 3.x (`BACKEND=rdp`)

Replace noVNC on a Windows QEMU container (`dockurr/windows`) with 60 fps Selkies video, low-latency PulseAudio sound, dynamic browser resize, and clipboard sync ([`examples/docker-compose.rdp-windows.yml`](examples/docker-compose.rdp-windows.yml)):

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

> **Golden-image testing (`dockurr/windows` + `dockurr/macos`):** For sub-second Copy-on-Write Windows `qcow2` clones (`DISK_FMT=qcow2`, `DISK_TYPE=sata`, 0-byte `windows.boot`), sparse macOS clones, reset scripts, and E2E verification, see [`examples/test-harness/`](examples/test-harness/README.md).

---

## Configuration (Environment Variables)

All configuration is environment-first for container deployments.

| Variable | Default | Required | Description |
| --- | --- | --- | --- |
| `BACKEND` | `dbus` | No | Capture/render backend: `dbus` (QEMU D-Bus + QMP) or `rdp` (FreeRDP 3.x). |
| `QMP_SOCKET` | _(empty)_ | When `BACKEND=dbus` | Path to QEMU's QMP Unix socket (e.g. `/run/qemu/qmp.sock`). |
| `AUDIO_SOCKET` | _(empty)_ | No | Optional Unix socket streaming raw 48 kHz s16le stereo PCM audio from QEMU (`BACKEND=dbus`). |
| `QEMU_HEAL_XHCI_TABLET` | `0` | No | Set `1` to hot-add `usb-tablet` on `xhci.0` (`port=4`) via QMP if missing (useful for macOS guests without an explicit tablet). |
| `G_DBUS_COOKIE_SHA1_KEYRING_DIR` | _(auto)_ | No | Keyring directory override for cross-container `DBUS_COOKIE_SHA1` authentication (e.g. `/run/vmshare/dbus-keyrings`, mode `0700`, on a shared IPC volume mounted at both `/run/vmshare` and `/run/shm`). |
| `RDP_HOST` | `127.0.0.1` | When `BACKEND=rdp` | Hostname or IP of the target RDP server. |
| `RDP_PORT` | `3389` | No | TCP port of the target RDP server. |
| `RDP_USER` | _(empty)_ | No | RDP username passed to `xfreerdp3`. |
| `RDP_PASSWORD` | _(empty)_ | No | RDP password (piped via `/from-stdin`, never placed in `argv`). |
| `RDP_PASSWORD_FILE` | _(empty)_ | No | Path to a file containing the RDP password (overrides `RDP_PASSWORD`; trailing CR/LF stripped). |
| `RDP_GFX_MODE` | `rfx` | No | FreeRDP GFX pipeline mode: `rfx` (default), `avc444` (crisp 4:4:4 text), `progressive`, or `avc420`. |
| `DISPLAY_NUM` | `:99` | No | XLibre `Xvfb` display number (must start with `:`). |
| `DISPLAY_WIDTH` | `1920` | No | Virtual display width in pixels (`1`–`16384`). |
| `DISPLAY_HEIGHT` | `1080` | No | Virtual display height in pixels (`1`–`16384`). |
| `FPS` | `60` | No | Target stream framerate (`1`–`240`). |
| `SELKIES_PORT` | `8080` | No | TCP port Selkies 2.3.0 listens on. |
| `SELKIES_BIND_HOST` | `0.0.0.0` | No | Bind host for Selkies (`0.0.0.0` passes `--public`; `127.0.0.1`/`localhost` omits `--public` so Selkies binds loopback). |
| `SELKIES_AUTH_USER` | _(empty)_ | Paired with password | Basic auth username for Selkies. Must be set together with `SELKIES_AUTH_PASSWORD`. |
| `SELKIES_AUTH_PASSWORD` | _(empty)_ | Paired with user | Basic auth password for Selkies. Forces `SELKIES_MASTER_TOKEN=""` to prevent WS auth bypass. |
| `SELKIES_ENCODER` | `h264enc` | No | Video encoder passed to Selkies (`h264enc`, `h265enc`, `vp8enc`, `vp9enc`, `av1enc`, `jpeg`; legacy `x264enc` aliases to `h264enc`). |
| `SELKIES_BITRATE` | _(empty)_ | No | Optional encoder bitrate cap in kbps. |
| `LOG_LEVEL` | `info` | No | Log verbosity: `debug`, `info`, `warn`, or `error`. |

---

## Technical Deep-Dive

### 1. Selkies 2.3.0 Pure-Rust Stack & XLibre `SELKIES-FRAMEBUFFER`

The container installs the official SHA-256-verified **Selkies 2.3.0** glibc bundle (`/opt/selkies`) with zero Python runtime:

- **Zero-copy X11 capture (`SELKIES-FRAMEBUFFER`):** `/usr/local/bin/Xvfb` resolves to the bundled patched **XLibre `Xvfb`** (started without `-shmem` or `-fbdir`), which keeps the virtual framebuffer in a sealed `memfd` paired with a 16×16 tile dirty-bitmap and `eventfd`. `pixelflux` 2.3.0 reads only changed tiles straight into the encoder's 4:2:0 planes — eliminating `XShmGetImage` copies and `XDamage` round trips (dropping draw-to-grab latency from ~4.7 ms to ~0.2 ms median).
- **16×16 stillness block ledger & congestion control:** Static UI text beside moving video is progressively refined (+9–13 dB PSNR on x264/NVENC), while CBR + congestion control (`TCP_NOTSENT_LOWAT` + 200 ms WS audio drop cap) keep streams responsive and audio live under bandwidth drops.
- **Native upstream clipboard & loopback:** Selkies 2.3.0 embeds the TypeScript web client directly in the Rust binary, implements one-gesture `Ctrl/Cmd+V` paste ordering natively across browsers, and defaults to `--addr=localhost` unless `--public` is passed — retiring legacy JS bundle and Selkies 1.x bind-host patches.

### 2. Zero-Copy `ScanoutMap` (`Unix.Map` `memfd`) & 60 Hz QMP Pump

Unlike QEMU's VNC backend (which polls on a 30 ms timer and ramps down to 3 s when idle), QEMU's `-display dbus,p2p=yes` pushes frames through `org.qemu.Display1.Listener`:

- **Zero-copy `Unix.Map` (`ScanoutMap` / `UpdateMap`):** `selkies-qemu` advertises the `org.qemu.Display1.Listener.Unix.Map` interface during `RegisterListener`, allowing QEMU to share its framebuffer `memfd` via `SCM_RIGHTS` and send lightweight dirty-rect `UpdateMap` notifications instead of serializing ~8.3 MB/frame byte arrays over D-Bus (automatically falling back to inline `Scanout`/`Update` on older QEMU builds).
- **Viewer-gated 60 Hz QMP `screendump /dev/null` pump:** On guests whose virtual GPU does not continuously emit scanout ticks while compositing (notably macOS), the pump runs only while at least one `ESTABLISHED` TCP connection is active on `SELKIES_PORT` (via `/proc/net/tcp{,6}`) and idles completely when nobody is watching.
- **Leading-edge `KickPump`:** Pointer moves, clicks, wheel detents, and key presses immediately wake the pump so interactive latency is not bounded by idle backoff.
- **Non-blocking 3-goroutine display pipeline:** Socket reads, latest-frame coalescing, and X11 flushes are decoupled so a slow Xvfb write never stalls the D-Bus reader or input dispatch.

### 3. `DBUS_COOKIE_SHA1` Cross-PID-Namespace Handshake

To attach to QEMU's peer-to-peer D-Bus display without running a `dbus-daemon`, `selkies-qemu` creates a Unix socket pair, passes one end to QEMU over QMP (`getfd` + `add_client("@dbus-display")`), and speaks the D-Bus wire protocol directly over the other end:

- Tries `EXTERNAL` SASL authentication first.
- Automatically falls back to **`DBUS_COOKIE_SHA1`** when QEMU and `selkies-qemu` live in separate container PID namespaces (where peer credentials cannot always match cleanly), while negotiating `NEGOTIATE_UNIX_FD` (`SCM_RIGHTS`) for shared-memory/DMA-BUF descriptor passing.

### 4. Zero-CGO X11 `BIG-REQUESTS` Writer & `InputOnly` XTEST Relay

Because Selkies captures Xvfb and injects browser input via XTEST:

- **Display path (`xframe.go`):** A pure-Go X11 client enables the `BIG-REQUESTS` extension and blits incoming QEMU dirty rects directly into the XLibre `Xvfb` root window with `PutImage` (draining unsolicited X11 events such as `MappingNotify` cleanly) — no `libX11`, no CGO, and no intermediate VNC viewer window. The Xvfb root cursor is blanked with a valid 1×1 transparent XBM bitmap (`xsetroot`) so the browser never renders a frozen ghost cursor over a guest-drawn pointer.
- **Input path (`xinput.go` + `keymap.go`):** A pure-Go X11 client creates a full-screen, override-redirect `InputOnly` window (invisible to screen capture) that receives Selkies' XTEST keyboard, pointer, and wheel events:
  - Queries the live X server keyboard mapping (`GetKeyboardMapping`) to resolve modifiers accurately (including macOS Option/Command keys).
  - Maps physical keycodes (`evdev + 8`) → DOM `KeyboardEvent.code` → QEMU AT set-1 scancodes.
  - Disables Xvfb key autorepeat (so the guest handles repeat cleanly) and paces HID writes (≥2 ms apart) so QEMU's 16-entry HID queue never silently drops modifier bursts.
  - Releases all held keys/buttons automatically on display disconnect.

### 5. FreeRDP 3.x Security, Low-Latency Audio, Dynamic Resize & GFX Tuning

When running in `BACKEND=rdp` mode:

- **Zero credentials in `argv`:** `xfreerdp3` is always invoked with `/from-stdin` and the password written over an anonymous pipe, never via `/p:` on the command line (invisible in `ps` / `/proc/<pid>/cmdline`).
- **Low-latency audio & deterministic PulseAudio startup:** `selkies-qemu` starts `pulseaudio --system` with a container-local anonymous Unix socket (`/tmp/pulse-native`) and null sink (`sq_audio`), gates `xfreerdp3` startup on `pactl info` readiness, and configures `rdpsnd` with `latency:30` (~70 ms lower audio lag than the default `100` ms).
- **Dynamic resize, GFX codecs & hardened clipboard:** `BACKEND=rdp` enables `SELKIES_ENABLE_RESIZE=true` alongside `+dynamic-resolution`, supports `RDP_GFX_MODE=rfx|avc444|progressive|avc420`, and pins `/clipboard:direction-to:all,files-to:off` so text/image clipboard flows bidirectionally without exposing RDP file-copy redirection.
- **Selkies auth hardening:** When `SELKIES_AUTH_USER` and `SELKIES_AUTH_PASSWORD` are set, `selkies-qemu` locks `SELKIES_ENABLE_BASIC_AUTH=true|locked`, pins `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD=""`, and pins `SELKIES_MASTER_TOKEN=""` so WebSocket handshakes cannot bypass Basic authentication.

---

## Container Runtime & Security Notes

- **PulseAudio runtime directory:** The image pre-creates `/var/run/pulse` (`0755`) and supervises `pulseaudio --system --disable-shm` with a container-local Unix socket at `/tmp/pulse-native` (`XDG_RUNTIME_DIR=/var/run/pulse`). Do **not** bind-mount `/tmp` from the host into the container.
- **Shared memory:** Allocate at least `shm_size: "512m"` in Docker Compose so XLibre `Xvfb`, `pixelflux`, and FreeRDP have ample shared memory at 1080p/1440p 60 fps.
- **Network exposure:** Bind port `8080` to `127.0.0.1` (`127.0.0.1:8080:8080`) and place a TLS reverse proxy in front of `selkies-qemu` for remote access (or configure Selkies' `--https-port` directly). Always set `SELKIES_AUTH_USER` and `SELKIES_AUTH_PASSWORD` on shared networks.
- **Healthcheck:** The Dockerfile probes `http://127.0.0.1:${SELKIES_PORT:-8080}/api/health`, which Selkies 2.3.0 serves unauthenticated even when Basic auth is enabled.
- **Platform:** The SHA-256-pinned Selkies 2.3.0 glibc bundle targets `linux/amd64` (`x86_64`).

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
| `selkies-qemu` (Go binary & harness scripts) | **Apache-2.0** | Original code in this repository |
| [`selkies`](https://github.com/selkies-project/selkies) 2.3.0, `pixelflux`, `pcmflux` | **MPL-2.0** | Official SHA-256-verified release bundle (weak file-level copyleft, compatible with Apache-2.0) |
| [`FreeRDP`](https://github.com/FreeRDP/FreeRDP) 3.x (`freerdp3-x11`) | **Apache-2.0** | Installed from Debian `trixie` packages |
| QEMU (`org.qemu.Display1` D-Bus / QMP) | Out-of-process IPC | Communicates strictly over Unix sockets; no QEMU source or GPL code is linked or bundled |

Official Go and Debian base images are used exclusively — no GPL-3.0 desktop base images and no Python runtime are included.

---

## Roadmap

- [ ] Multi-arch (`linux/arm64`) Selkies 2.3.0 bundle selection and Docker manifest support
- [ ] Pure-Go Wayland client feeding QEMU `ScanoutMap` `memfd` directly into `pixelflux`'s embedded Smithay compositor (eliminating Xvfb + X11 `PutImage` entirely)
- [ ] Hardware cursor plane (`org.qemu.Display1.Listener.CursorDefine` / `MouseSet`) + dynamic QEMU `UIInfo.Apply` resolution scaling
- [ ] Optional QEMU `org.qemu.Display1.Audio` & `org.qemu.Display1.Clipboard` (`qemu-vdagent`) integration for D-Bus guests
- [ ] GPU zero-copy path (`ScanoutDMABUF2` → `zwp_linux_dmabuf_v1` → VA-API / NVENC) for GPU-equipped KVM hosts
