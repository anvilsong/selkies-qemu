# selkies-qemu

[![CI](https://github.com/anvilsong/selkies-qemu/actions/workflows/ci.yml/badge.svg)](https://github.com/anvilsong/selkies-qemu/actions/workflows/ci.yml)
[![Release](https://img.shields.io/badge/Release-v1.10.1-2EA043)](CHANGELOG.md)
[![Rust 1.89+ | Edition 2024](https://img.shields.io/badge/Rust-1.89%2B%20%7C%20Edition%202024-DEA584?logo=rust&logoColor=white)](Cargo.toml)
[![License: MPL-2.0](https://img.shields.io/badge/License-MPL--2.0-brightgreen.svg)](LICENSE)
[![Selkies 2.3.1](https://img.shields.io/badge/Selkies-2.3.1-6E56CF)](https://github.com/selkies-project/selkies)

**High-framerate (60 fps) HTML5 browser streaming for QEMU virtual machines powered by a pure-Rust sidecar and [Selkies 2.3.1](https://github.com/selkies-project/selkies) (pure-Rust server + embedded Smithay Wayland compositor + patched XLibre `Xvfb`).**

`selkies-qemu` is a standalone, **pure-Rust (MPL-2.0, zero C-FFI)** sidecar that bridges either:

- **QEMU's native D-Bus display + QMP (`BACKEND=dbus`)** — feeds QEMU's `ScanoutMap` (`Unix.Map` `memfd`) and `ScanoutDMABUF2` straight into Selkies 2.3.1's embedded **Smithay Wayland compositor** (`wl_shm` / `zwp_linux_dmabuf_v1`) with **zero `Xvfb`**, **zero pixel copies**, **audio-safe BQL-paced refresh**, native **`org.qemu.Display1.Audio`** + `/run/shm/audio.sock` fallback, **`CursorDefine` hardware cursor plane**, and **`Console.SetUIInfo` dynamic resize**, or
- **FreeRDP 3.x (`BACKEND=rdp`)** — a drop-in 60 fps video + low-latency audio (`rdpsnd latency:30`) + bidirectional `CLIPRDR` clipboard + dynamic browser resize replacement for noVNC alongside Windows QEMU containers (such as [`dockurr/windows`](https://hub.docker.com/r/dockurr/windows)), supporting both `xfreerdp3` (on XLibre `Xvfb` `SELKIES-FRAMEBUFFER`, default) and `wlfreerdp3` (opt-in Wayland), or
- **Existing X11 / Xvfb Display (`BACKEND=x11`)** — attaches directly to an existing `/tmp/.X11-unix/X<display>` socket (`DISPLAY`, default `:1`) via pure-Rust X11 `GetImage` + `XTEST` with **zero QEMU and zero FreeRDP**, exposing the full `/api/v1/*` automation plane (screenshots/`304`, `ui-tree` + optional `ocrs` OCR, `crop`, templates, `plan`, `actions/batch`, `wait/settle`, `stream` WS, `2fa/totp`, `files/*`, `clipboard`) and the built-in HTTP/MJPEG console (`UI_MODE=builtin`).

into an embedded headless **Selkies 2.3.1** (`pixelflux` + `pcmflux` + embedded web client) + PulseAudio stack — with **zero Python runtime** in the container image.

---

## Architecture

```mermaid
flowchart LR
  subgraph Guests["VM Backends"]
    direction TB
    QEMU["QEMU VM<br/>-display dbus,p2p=yes<br/>-qmp unix:/run/vmshare/qmp.sock<br/>(-audiodev dbus or /run/shm/audio.sock)"]
    WIN["Windows / RDP VM<br/>TCP :3389 (RDP + AVC444/RFX + Audio)"]
  end

  subgraph Sidecar["selkies-qemu Container (Pure Rust, Zero Python)"]
    direction TB
    RS["selkies-qemu<br/>(Pure Rust, Tokio + wayland-client)"]
    WL["Selkies 2.3.1 --wayland<br/>(Smithay Compositor, 0 Xvfb)<br/>wl_shm / dmabuf / wl_seat"]
    XVFB["XLibre Xvfb (:99)<br/>SELKIES-FRAMEBUFFER memfd<br/>(RDP default)"]
    PA["PulseAudio 17.0<br/>Null Sink (sq_audio.monitor)"]
    RDP["xfreerdp3 / wlfreerdp3<br/>(/from-stdin, AVC444/RFX,<br/>+dynamic-resolution, latency:30)"]
    SELKIES["Selkies 2.3.1 (Rust)<br/>pixelflux + pcmflux + embedded UI<br/>:8080"]

    RS -- "wl_shm memfd / dmabuf<br/>+ wl_seat input / CursorDefine" --> WL
    RS -- "pacat PCM feeder<br/>(drop-oldest ring)" --> PA
    RS -- "supervises" --> RDP
    RDP -- "renders frames" --> XVFB
    RDP -- "plays RDP audio" --> PA
    RS -- "supervises + locks env" --> SELKIES
    XVFB -- "SELKIES-FRAMEBUFFER memfd<br/>+ XTEST input" --> SELKIES
    PA -- "sq_audio.monitor" --> WL
    PA -- "sq_audio.monitor" --> SELKIES
  end

  BROWSER["Browser<br/>WebSocket / WebRTC HTML5 Client"]

  QEMU <-- "QMP + p2p D-Bus<br/>(SCM_RIGHTS + ScanoutMap / DMABUF2 / Audio)" --> RS
  WIN <-- "RDP + CLIPRDR + RDPSND + DISP" --> RDP
  WL <-- "HTTP / WS / WebRTC<br/>(Basic Auth)" --> BROWSER
  SELKIES <-- "HTTP / WS / WebRTC<br/>(Basic Auth)" --> BROWSER
```

---

## Relationship to Upstream `selkies qemu`

Core QEMU D-Bus streaming (zero-copy `ScanoutMap` / `ScanoutDMABUF2`, Wayland input, multi-head, clipboard, and audio) was upstreamed into [`selkies-project/selkies`](https://github.com/selkies-project/selkies) via [`selkies-project/selkies#753`](https://github.com/selkies-project/selkies/pull/753) (`selkies qemu`), and we continue contributing generic core improvements upstream — including [`#846`](https://github.com/selkies-project/selkies/pull/846), [`#854`](https://github.com/selkies-project/selkies/pull/854), [`#856`](https://github.com/selkies-project/selkies/pull/856), and [`#857`](https://github.com/selkies-project/selkies/pull/857) (all merged into `selkies-project/selkies:main`).

Use **`selkies-qemu`** when you want a turnkey, standalone **MPL-2.0** VM sidecar and prebuilt multi-arch (`linux/amd64` + `linux/arm64`) container image consuming official SHA-256-pinned Selkies releases with features outside upstream `selkies`' scope:

- **Decision-Model-Native `:9090` Automation API**, pure-Rust OCR (`Dockerfile.ocr` / `:ocr`), and zero-dependency MCP server (`tools/automation-mcp/`)
- **FreeRDP 3.x Windows backend (`BACKEND=rdp`)** with configurable guest-visible printer, drive, and hostname labels
- **Zero-driver pure-Rust `usbredir`** (`1000 Hz` stealth-profile composite HID via `USBREDIR_*` / `USBREDIR_PROFILE_FILE`, UVC 1.1 webcam, and DS4 gamepad)
- **`FastFrame` 120 Hz `SQFF`/`SQSH v2` (`ivshmem-plain`)**, unified `com.redhat.spice.0` `vdagent` (16 MiB PNG clipboard + streaming file upload), **3-state safe-Rust ASRC**, and audio-safe macOS QMP BQL refresh pacing

---

## Quick Start

Prebuilt multi-arch (`linux/amd64` + `linux/arm64`) container images (with BuildKit SBOM and provenance attestations) are published to GitHub Container Registry — see [`CHANGELOG.md`](CHANGELOG.md) for full `v1.10.1` release notes:

```bash
docker pull ghcr.io/anvilsong/selkies-qemu:1.10.1      # weight-free default (or :latest)
docker pull ghcr.io/anvilsong/selkies-qemu:1.10.1-ocr  # opt-in pure-Rust OCR (or :ocr)
```

### Mode 1: QEMU D-Bus + QMP (`BACKEND=dbus`, Wayland Zero-Copy Default)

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

3. Open `http://127.0.0.1:8080` in your browser and authenticate with your credentials. No `Xvfb` process runs — `selkies-qemu` attaches directly to `selkies --wayland`'s Smithay compositor (`wayland-0`).

> **macOS guests (`dockurr/macos`):** Pin `-device usb-tablet,bus=xhci.0,port=4,id=mac-tab0` (so `AUDIO=Y`'s `usb-audio` never shifts the HID tablet off USB2 port 4), mount a shared named IPC volume at **both** `/run/vmshare` and `/run/shm` on both containers, set `G_DBUS_COOKIE_SHA1_KEYRING_DIR=/run/vmshare/dbus-keyrings` on both containers (GLib >= 2.84 cross-container auth), and set `SELKIES_MAC_CMD_AS_CTRL=false|locked` so Command shortcuts reach macOS cleanly. `QEMU_HW_CURSOR=auto` (default) hides the Wayland cursor until QEMU supplies a non-empty sprite; set `QEMU_HW_CURSOR=off` for macOS EFI GOP guests whose composited cursor is baked into scanout and must never be duplicated.

> **Optional [`qemu-dbus`](https://github.com/anvilsong/qemu-dbus) Drop-In (`v11.1.1-dbus.6`, Zero Patches Required for `selkies-qemu`):** Stock QEMU works out of the box. For maximum D-Bus smoothness (bundled `virglrenderer 1.2.0` with `VIRGL_RENDERER_ASYNC_FENCE_CB` plus `0016`/`0017` low-latency audio — **`951.44 / 1000` ALL-GREEN Full-6 GPU NVENC** and **`943.57 / 1000` ALL-GREEN Zero-GPU CPU `x264`**, **`119.8–120.0 FPS` / `95.4` 1% low / `8.52 ms` mouse / `150/150` S3 / `180/180` PERFECT S4 / `12.17 ms` A/V with `0` ASRC drops**), zero-copy EFI GOP `ScanoutMap`, and 3-state ASRC audio residence, drop in the companion `qemu-dbus` binary and pass:
> ```bash
> -display dbus,p2p=yes,refresh-rate=120 \
> -global vmware-svga.force-shadow=on \
> -device usb-kbd,poll-interval-ms=1 \
> -audiodev dbus,id=snd0,timer-period=5000,nsamples=720
> ```
> For **120 Hz CBR / tight-VBV** streaming (eliminating CRF burst hitches on both NVENC and CPU `x264`), pass `FPS=125` (or `FPS=120` to cut beat dupes `21×` from `4.4%` to `0.2%`), `SELKIES_RATE_CONTROL_MODE=cbr,crf`, `SELKIES_BITRATE=40000,10000-50000`, and `SELKIES_VIDEO_MIN_QP=0`.
> - **GPU Flagship Crisp Text / IDE 4:4:4 (`994.4 / 1000` PASS)**: set `SELKIES_ENCODER=h265enc,h264enc,vp8enc,vp9enc,av1enc,jpeg` + `SELKIES_VIDEO_FULLCOLOR=true` (`51.75 dB` PSNR, `15.78 Mbps`, `5.77 ms` drag lag; requires client HEVC 4:4:4 decode — use `h264enc` + `video_fullcolor=true` for browsers without HEVC 4:4:4).
> - **Zero-GPU CPU Default (`943.57 / 1000` PASS)**: keep `h264enc` (`libx264` 4t) first — avoid `h265enc` (`libx265`) at 120 Hz on CPU (`55 FPS`, `360%` CPU); `jpeg` (`Q85`) is a specialized 2.5/10 GbE LAN profile (`953.2 / 1000` PASS at `810 Mbps`).
> For **macOS 12–15 (SIP ON) zero-kext in-box Apple drivers**:
> - **Audio (`AppleVirtIOSound.driver`)**: attach `-device virtio-sound-pci,audiodev=snd0,streams=2` alongside `-audiodev dbus,id=snd0,timer-period=5000,nsamples=720` (native 2ch out + 2ch in @ `48 kHz`, zero custom HAL).
> - **Display (`AppleBochVGAFB` vs `vmware-svga`)**: `-vga vmware -global vmware-svga.force-shadow=on` gives peak fixed-1080p software FPS (`29.1 FPS`), whereas `-device VGA,vgamem_mb=64,edid=on,xres=1920,yres=1080 -global VGA.force-shadow=on` natively binds Apple's signed `AppleVirtualGraphics.kext` (`AppleBochVGAFB`, clearing `IOFB0Hz` and unlocking **10 native live display modes up to 5K `5120×2880 @ 85 Hz` + 2× Retina HiDPI** with zero kext!).

---

### Mode 2: Windows / FreeRDP 3.x (`BACKEND=rdp`)

Replace noVNC on a Windows QEMU container (`dockurr/windows`) with 60 fps Selkies video, low-latency PulseAudio sound, dynamic browser resize, and bidirectional clipboard sync ([`examples/docker-compose.rdp-windows.yml`](examples/docker-compose.rdp-windows.yml)):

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

### Mode 3: Existing X11 / Xvfb Display (`BACKEND=x11`, Zero QEMU / Zero FreeRDP)

Attach `selkies-qemu` directly to an existing X11 or `Xvfb` display (`/tmp/.X11-unix/X<display>`) without launching QEMU, FreeRDP, or a second `Xvfb`:

```bash
export BACKEND=x11
export DISPLAY=:1                       # default :1 (override via DISPLAY or DISPLAY_NUM)
export UI_MODE=builtin                  # pure-Rust HTTP/MJPEG console on :8080 (or auto)
export AUTOMATION_LISTEN=127.0.0.1:9090
export AUTOMATION_TOKEN="$(openssl rand -hex 24)"
selkies-qemu
```

Frames are captured directly via pure-Rust X11 `GetImage` (on-demand at `0%` idle CPU, plus lightweight `50 ms` periodic refresh while `/api/v1/stream`, `/api/v1/wait/settle`, or built-in MJPEG viewers are active), and all pointer, drag, scroll, touch, keyboard, and TOTP inputs route through pure-Rust X11 `XTEST` (`input_transport = "x11-xtest"`). The entire `/api/v1/*` automation plane (`screenshot`/`304`, `ui-tree` + `ocrs` OCR, `crop`, `templates`, `find-template`, `plan`, `actions/batch`, `wait/settle`, `stream` WS, `2fa/totp`, `files/*`, `clipboard`) works identically to QEMU VMs.

### WebRTC Deployment (`SELKIES_MODE=webrtc`)

WebRTC uses `SELKIES_PORT` (default `8080/tcp`) for the web interface and signaling, plus UDP for media. Expose a bounded media range and forward the same ports without remapping; size the range for the expected concurrent sessions. For example, `SELKIES_WEBRTC_PORT_RANGE=50000-50063` requires `50000-50063:50000-50063/udp` in Compose. A single shared port can instead use `SELKIES_WEBRTC_UDP_MUX_PORT`; a configured mux port takes precedence over the range.

- **Public IP / ICE candidates:** On static 1:1 NAT, set `SELKIES_WEBRTC_PUBLIC_IP` to the externally reachable IPv4 and/or IPv6 address (comma- or space-separated). This replaces the private address in host ICE candidates while leaving STUN-reflexive and TURN-relayed candidates intact. Older GStreamer-based deployments call this mapping `SELKIES_NAT_1TO1_IPS`; the bundled Selkies 2.3.1 uses `SELKIES_WEBRTC_PUBLIC_IP`, so set the latter for this image. Leave both unset when no static NAT mapping exists.
- **STUN:** Optionally override `SELKIES_STUN_HOST` and `SELKIES_STUN_PORT` when the default STUN service is unsuitable or unreachable.
- **TURN:** Set `SELKIES_TURN_HOST` and `SELKIES_TURN_PORT`, then authenticate with `SELKIES_TURN_USERNAME` + `SELKIES_TURN_PASSWORD`, or with `SELKIES_TURN_SHARED_SECRET` for time-limited credentials. Supply credentials through your deployment secret store, not committed Compose files. Open the TURN listener and its separately configured relay range on the TURN server; those relay ports are distinct from the sidecar's WebRTC range.

Example with the reserved documentation address `203.0.113.10` (replace it with your public address):

```yaml
environment:
  SELKIES_MODE: webrtc
  SELKIES_WEBRTC_PORT_RANGE: "50000-50063"
  SELKIES_WEBRTC_PUBLIC_IP: "203.0.113.10"
  SELKIES_TURN_HOST: turn.example.com
  SELKIES_TURN_PORT: "3478"
ports:
  - "8080:8080/tcp"
  - "50000-50063:50000-50063/udp"
```

---

## Configuration (Environment Variables)

All configuration is environment-first for container deployments.

| Variable | Default | Required | Description |
| --- | --- | --- | --- |
| `BACKEND` | `dbus` | No | Capture/render backend: `dbus` (QEMU D-Bus + QMP), `rdp` (FreeRDP 3.x), or `x11` (attach directly to an existing X11/Xvfb display via `DISPLAY`, zero QEMU/FreeRDP). |
| `DBUS_DISPLAY_SERVER` | `wayland` | No | Display server for `BACKEND=dbus`: `wayland` (embedded Smithay 0-copy, 0 `Xvfb`, default) or `x11`. |
| `QMP_SOCKET` | _(empty)_ | When `BACKEND=dbus` | Path to QEMU's QMP Unix socket (e.g. `/run/vmshare/qmp.sock`). Also unlocks Tier-1 `/api/v1/vm/*` control/telemetry endpoints and live `vm_event` broadcasts on `GET /api/v1/stream`. |
| `QGA_SOCKET` | _(empty)_ | No | Optional QEMU Guest Agent Unix socket for automatic post-restore and post-`vm/resume` guest UTC clock sync (`guest-sync-delimited` + `guest-set-time`, `3 s` timeout, non-fatal fallback). |
| `MEDIA_DIR` | _(empty)_ | No | Optional explicit host directory allowlist (single absolute path or `:`-separated list) permitted for `POST /api/v1/vm/media` ISO/media insertion alongside `FILE_TRANSFER_DIR`. |
| `QEMU_AUDIO_MODE` | `auto` | No | Guest audio mode for `BACKEND=dbus`: `auto` (probes `org.qemu.Display1.Audio` asynchronously with 500 ms timeout, falls back to `AUDIO_SOCKET` with RAII dual-feeder guard so socket audio never collides with active D-Bus audio), `socket`, or `dbus`. |
| `QEMU_AUDIO_LATENCY_MSEC` | `4` | No | PulseAudio target stream latency in milliseconds (`4`–`200`, clamped; paired with native `48 kHz` `sq_audio` and `4 KiB` `pacat` pipe). |
| `QEMU_AUDIO_PROCESS_TIME_MSEC` | `2` | No | PulseAudio request/fragment period in milliseconds (`2`–`50`, clamped). |
| `AUDIO_SOCKET` | _(empty)_ | No | Optional Unix socket streaming raw 48 kHz s16le stereo PCM audio from QEMU (e.g. `/run/shm/audio.sock`). |
| `QEMU_HEAL_XHCI_TABLET` | `0` | No | Set `1` to hot-add `usb-tablet` on `xhci.0` (`port=4`) via QMP if missing (detects existing named `/machine/peripheral/*` tablets like `mac-tab0`). |
| `QEMU_HW_CURSOR` | `auto` | No | `auto` captures QEMU `CursorDefine`/`MouseSet` sprites once a non-empty sprite arrives and unlocks instant browser CSS cursors; `on` always enables the cursor plane; `off` keeps it hidden and locks CSS cursors off. `FastFrame`/`SQSH` activity suppresses the separate cursor plane to prevent doubles. |
| `QEMU_INPUT_PACING` | `usbhid` | No | Keyboard pacing policy for `org.qemu.Display1.Keyboard`: `usbhid` (default, burst-credit 2 ms gap protecting QEMU's 16-entry USB HID queue) or `virtio`/`none` (zero-delay synchronous MSI-X path for native `virtio-keyboard-pci`). |
| `QEMU_DBUS_RESIZE` | `0` | No | Set `1` to unlock `SELKIES_ENABLE_RESIZE=true` on `BACKEND=dbus`. Browser drag-resizes live-scale immediately and trail by 175 ms before QEMU `Console.SetUIInfo` (plus a single `1.5 s` `width_mm + 1` follow-up nudge for Windows `viogpudo`); fractional scale produces aligned physical-pixel modes and EDID dimensions. Keep `0` on stock macOS EFI GOP. For Windows `BACKEND=dbus` dynamic resize, install `virtio-win-guest-tools.exe`, copy `vgpusrv.exe` and `viogpuap.exe` from `viogpudo` on the `virtio-win` ISO, and run `vgpusrv.exe -i` as Administrator. |
| `QEMU_DBUS_CLIPBOARD` | `0` | No | Set `1` to bridge Selkies Wayland clipboard (`ext_data_control`) to QEMU `org.qemu.Display1.Clipboard` (`qemu-vdagent`) **or** directly to unified `com.redhat.spice.0` D-Bus chardev (`vdagent.rs`: bidirectional UTF-8 text and multi-chunk `image/png`, capped at 16 MiB, with echo-loop suppression). |
| `VDAGENT_FILE_XFER_DIR` | _(auto: `FILE_TRANSFER_DIR`)_ | No | Optional directory watched by the pure-Rust SPICE `vdagent` bridge (`com.redhat.spice.0`) for atomic Browser → Guest file upload (`VD_AGENT_FILE_XFER_*`, `< 300 KiB` RAM, ignores `.selkies-upload-*.part`). Strictly gated on `ENABLE_FILE_TRANSFERS` allowing `upload`. |
| `QEMU_REFRESH_PUMP` | `auto` | No | QMP `screendump /dev/null` fallback refresh pump mode: `auto` (suppresses redundant dumps when native QEMU updates arrive fast), `on`, or `off`. |
| `QEMU_REFRESH_BREATHING_GAP_MS` | `60` | No | Minimum delay (`4`–`250` ms) after each fallback QMP `screendump` to protect QEMU BQL headroom for guest audio. |
| `AUTOMATION_SOCKET` | _(empty)_ | No | Opt-in Decision-Model-Native host automation HTTP/1.1 API on a Unix socket (mode `0600`). Supported on `BACKEND=dbus`, `BACKEND=x11`, and `BACKEND=rdp` (`RDP_DISPLAY_SERVER=x11`); disabled by default. See [`docs/automation-api.md`](docs/automation-api.md). |
| `AUTOMATION_LISTEN` | _(empty)_ | No | Opt-in automation TCP listen address (`127.0.0.1`, `[::1]`, or `localhost` by default; enforces loopback `Host`/`Origin` `403` guard) on `BACKEND=dbus`, `BACKEND=x11`, or `BACKEND=rdp` (`RDP_DISPLAY_SERVER=x11`); requires `AUTOMATION_TOKEN`. |
| `AUTOMATION_TOKEN` | _(empty)_ | With `AUTOMATION_LISTEN` | Non-empty Bearer token verified pre-body with constant-time comparison (`>= 16` bytes when `AUTOMATION_ALLOW_REMOTE=1`; redacted from debug output). Unix sockets use `0600` filesystem permissions instead. |
| `AUTOMATION_ALLOW_REMOTE` | `0` | No | Set `1` to explicitly permit a non-loopback automation TCP bind; use a trusted network or authenticated TLS tunnel. |
| `AUTOMATION_ENABLE_SERIAL` | `0` | No | Set `1` on `BACKEND=dbus` to enable the native QEMU D-Bus serial console & structured command execution plane (`POST /api/v1/serial/exec`, `/v1/serial/*`, and `/sq/serial/ws`; requires `AUTOMATION_TOKEN` unless running `:8080`-only with `UI_TOOLS_AUTH=basic` + Basic auth). |
| `AUTOMATION_INPUT_STYLE` | `deterministic` | No | Default `:9090` HID kinematics style: `deterministic` (exact linear/fixed timing) or `human` (curved cubic-Bezier paths, Fitts's-law easing, variable key/click dwell, chunked scroll). Overridable per request via `"humanize": true\|false`. |
| `AUTOMATION_OCR_MODEL_DIR` | _(empty)_ | No | Optional absolute path to SHA-256-verified `ocrs` ONNX weights (`SHA256SUMS`) for opt-in `--features automation-ocr` / `Dockerfile.ocr` builds (lazy-loaded, zero runtime downloads). |
| `CHECKPOINTS_ENABLED` | `0` | No | Set `1` on `BACKEND=dbus` to enable live QMP `qcow2` Time Machine checkpoints (`snapshot-save`/`snapshot-load`/`snapshot-delete`; requires `AUTOMATION_TOKEN` unless running `:8080`-only with `UI_TOOLS_AUTH=basic` + Basic auth; state stored in `CHECKPOINT_STATE_DIR`). |
| `FASTFRAME_LISTEN` | _(empty)_ | No | Opt-in `SQFF` v1 TCP listen address (`host:port`) for 120 Hz guest capture agents ([`docs/fastframe-120hz.md`](docs/fastframe-120hz.md)). |
| `FASTFRAME_SHM_PATH` | _(empty)_ | No | Opt-in `SQSH` v1/v2 `ivshmem-plain` backing file (e.g. `/run/vmshare/fastframe.shm`) for zero-copy guest-to-`wl_shm` 120 Hz video with SQSH v2 `wl_buffer.release` lease lifetime, demand-driven `:9090` capture (`0%` idle copy), and dedicated `250 µs` `"sqsh-poller"` OS thread ([`docs/fastframe-120hz.md`](docs/fastframe-120hz.md)). |
| `FASTFRAME_SHM_POLL_MS` | `1` | No | Active `SQSH` poll cadence in milliseconds (`1`–`100`, clamped; backs off `4×` when idle). |
| `FASTFRAME_MAX_FRAME_BYTES` | `67108864` | No | Maximum accepted `SQFF` frame payload in bytes (`1048576`–`67108864`). |
| `USBREDIR_SOCKET` | _(empty)_ | No | Opt-in QEMU `usb-redir` chardev Unix socket(s) (`path` or comma-separated `gamepad=/path,mouse=/path,webcam=/path`) for zero-driver virtual USB devices on xHCI ([`docs/usbredir.md`](docs/usbredir.md)). |
| `USBREDIR_DEVICE` | `gamepad` | No | Default virtual USB personality for `USBREDIR_SOCKET`: `gamepad`, `mouse`, `webcam`, `all`, `keyboard`, `tablet`, or `hid-composite` (alias `hid`). |
| `USBREDIR_INPUT_SOCKET` | _(empty)_ | No | Dedicated single-chardev 1000 Hz composite keyboard + absolute tablet + relative mouse (default `0x413c:0x2113` Dell `hid-generic`, overridable via `USBREDIR_*`) with automatic pre-boot/disconnect fallback ([`docs/usbredir.md`](docs/usbredir.md)). |
| `USBREDIR_VENDOR_ID` | _(model default)_ | No | Optional hex USB Vendor ID override (`0xXXXX` or `XXXX`, rejects `0x0000`/`0xFFFF`; highest precedence over `USBREDIR_PROFILE_FILE`). |
| `USBREDIR_PRODUCT_ID` | _(model default)_ | No | Optional hex USB Product ID override (`0xXXXX` or `XXXX`, rejects `0x0000`/`0xFFFF`). |
| `USBREDIR_MANUFACTURER` | _(model default)_ | No | Optional UTF-8 USB manufacturer string override (<= 126 UTF-16 code units). |
| `USBREDIR_PRODUCT` | _(model default)_ | No | Optional UTF-8 USB product string override (<= 126 UTF-16 code units). |
| `USBREDIR_SERIAL` | _(model default)_ | No | Optional USB serial override (`""`/`none` omits `iSerialNumber`, `random` generates a per-boot 12-hex serial, or an explicit string <= 126 UTF-16 code units). |
| `USBREDIR_PROFILE_FILE` | _(empty)_ | No | Optional path to a strict JSON file providing top-level and/or per-device (`hid-composite`, `keyboard`, `mouse`, `tablet`, `webcam`, `all`, `gamepad`) USB identity overrides. |
| `USBREDIR_WEBCAM_SOURCE` | _(auto)_ | No | Raw MJPEG Unix socket, FIFO, or file feeding the UVC 1.1 virtual webcam (auto-discovers `selkies_webcam0.sock` when `ENABLE_WEBCAM=1`). |
| `USBREDIR_RUMBLE_SOCKET` | _(empty)_ | No | Optional Unix-stream socket receiving rate-limited (`16 ms`) newline-JSON DS4 v2 motor/lightbar rumble updates. |
| `G_DBUS_COOKIE_SHA1_KEYRING_DIR` | _(auto)_ | No | Keyring directory override for cross-container `DBUS_COOKIE_SHA1` authentication (e.g. `/run/vmshare/dbus-keyrings`, mode `0700`, on a shared IPC volume mounted at both `/run/vmshare` and `/run/shm`). |
| `RDP_HOST` | `127.0.0.1` | When `BACKEND=rdp` | Hostname or IP of the target RDP server. |
| `RDP_PORT` | `3389` | No | TCP port of the target RDP server. |
| `RDP_USER` | _(empty)_ | No | RDP username passed to FreeRDP 3.x. |
| `RDP_PASSWORD` | _(empty)_ | No | RDP password (piped via `/from-stdin`, never placed in `argv`). |
| `RDP_PASSWORD_FILE` | _(empty)_ | No | Path to a file containing the RDP password (overrides `RDP_PASSWORD`; trailing CR/LF stripped). |
| `RDP_GFX_MODE` | `rfx` | No | FreeRDP GFX pipeline mode: `rfx` (default), `avc444` (crisp 4:4:4 text), `progressive`, or `avc420`. |
| `RDP_DISPLAY_SERVER` | `x11` | No | Display server for `BACKEND=rdp`: `x11` (`xfreerdp3` + XLibre `SELKIES-FRAMEBUFFER`, default per live A/B benchmark) or `wayland` (`wlfreerdp3`, opt-in). |
| `RDP_CERT_MODE` | `tofu` | No | FreeRDP TLS certificate verification policy: `tofu` (`/cert:tofu`, default) or `ignore` (`/cert:ignore`, useful across Windows OOBE hostname renames). |
| `RDP_PRINTER_NAME` | `HP_LaserJet_Pro_M404n` | No | Guest-visible FreeRDP redirected printer queue name (`/printer:<name>,Microsoft IPP Class Driver`, `[A-Za-z0-9_.-]{1,63}`; automatically aliased in bundled CUPS). |
| `RDP_DRIVE_NAME` | `Shared` | No | Guest-visible FreeRDP redirected share name (`/drive:<name>,<FILE_TRANSFER_DIR>`, `[A-Za-z0-9_.-]{1,31}`, visible as `\\tsclient\<name>`). |
| `RDP_CLIENT_HOSTNAME` | `WORKSTATION` | No | Guest-visible RDP client hostname (`/client-hostname:<name>`, `[A-Za-z0-9-]{1,15}`, exposed in `%CLIENTNAME%` instead of the container hostname). |
| `RDP_RESIZE` | `1` | No | Dynamic browser-driven resolution resize on `BACKEND=rdp` (`+dynamic-resolution` + `SELKIES_ENABLE_RESIZE=true`). Set `0`/`false` to lock fixed `DISPLAY_WIDTH`×`DISPLAY_HEIGHT` (`SELKIES_MANUAL_RESOLUTION=true\|locked` and omit `+dynamic-resolution`). |
| `ENABLE_UI_TOOLS` | `1` | No | Fronts `SELKIES_PORT` with the transparent `/sq/*` UI proxy (moving `selkies` to `127.0.0.1:<SELKIES_INTERNAL_PORT>`) injecting the subpath-safe Shell / Files / Time Machine drawer on both `BACKEND=dbus` and `BACKEND=rdp`. Set `0`/`false` to expose `selkies` directly on `SELKIES_PORT`. |
| `UI_TOOLS_AUTH` | `bearer` | No | Auth mode for `:8080` `/sq/*` drawer endpoints: `bearer` (default, requires `AUTOMATION_TOKEN`) or `basic` (accepts read-write Basic auth at `:8080` without exposing `AUTOMATION_TOKEN` in the browser; view-only Basic auth always skips drawer injection and receives `403`, and `:9090` remains strictly `AUTOMATION_TOKEN`-only). |
| `ENABLE_FILE_TRANSFERS` | `upload,download` | No | Confined browser file transfer directions (`upload,download` / `both` by default, `upload`, `download`, or `none`; also reads `SELKIES_FILE_TRANSFERS`). On RDP, maps `/drive:<RDP_DRIVE_NAME>,<FILE_TRANSFER_DIR>`. |
| `FILE_TRANSFER_DIR` | `/transfer` | No | Strictly confined transfer directory (must be absolute, never `/` or containing `..`). Shared with Selkies `SELKIES_FILE_MANAGER_PATH` and FreeRDP `/drive:<RDP_DRIVE_NAME>`. |
| `ENABLE_MICROPHONE` | `1` | No | Browser microphone uplink (`SelkiesVirtualMic` PulseAudio source -> FreeRDP `/microphone:sys:pulse` or QEMU `AudioInListener`). Set `0`/`false` to lock off. |
| `ENABLE_WEBCAM` | `1` (`dbus`) / `0` (`rdp`) | No | Browser webcam uplink (defaults to `1` on `BACKEND=dbus` via `selkies_webcam0.sock` / UVC `usbredir`, `0` on `BACKEND=rdp` via `selkies_v4l2_interposer.so` + `/dvc:rdpecam`). Set `0`/`false` to lock off. |
| `ENABLE_PRINTING` | `0` | No | Set `1` to enable bundled Selkies CUPS PDF print-to-browser (`SELKIES_PRINTING_ENABLED=true`) + FreeRDP `/printer:<RDP_PRINTER_NAME>` (`BACKEND=rdp`). |
| `ENABLE_MULTITOUCH` | `0` | No | Set `1` to enable multi-touch input (`+multitouch` on FreeRDP, `wl_touch` & `:9090` `POST /api/v1/touch` -> `org.qemu.Display1.MultiTouch` on QEMU D-Bus with `virtio-multitouch-pci`). |
| `POINTER_TO_TOUCH` | `0` | No | Set `1` (with `ENABLE_MULTITOUCH=1`) to route pointer clicks/drags onto `org.qemu.Display1.MultiTouch` for cursor-free touchscreen guests without a `usb-tablet`. |
| `ENABLE_GAMEPAD` | `0` | No | Set `1` on `BACKEND=dbus` (Linux/Windows guests) to bridge Selkies private gamepad sockets (`selkies_event1000..1003.sock`) into per-VM `/dev/uinput` nodes and QMP-hotplug `virtio-input-host-pci` (requires `/dev/uinput` on sidecar and `/dev/input` + `c 13:* rwm` on QEMU). Always locked off on `BACKEND=rdp` and macOS. |
| `GAMEPAD_PROFILE` | `xbox360` | No | Virtual gamepad profile when `ENABLE_GAMEPAD=1`: `xbox360` (Linux `virtio-input.ko`: `BTN_A..BTN_THUMBR` + 8 axes) or `windows-joystick` (Windows `vioinput` `HidJoystick.c`: 15 buttons in `0x120..0x12E` including D-pad + 6 axes). |
| `QEMU_GAMEPAD_BUS` | `sq-rp0` | No | Q35 PCIe root-port `id` passed to QMP `device_add driver=virtio-input-host-pci,bus=<id>` (e.g. `-device pcie-root-port,id=sq-rp0,chassis=10`). Empty omits `bus=`. |
| `GAMEPAD_SLOTS` | `1` | No | Number of virtual gamepad slots (`1`–`4`) exposed when `ENABLE_GAMEPAD=1`. Also gates `#player2..4` sharing links (`SELKIES_ENABLE_PLAYER{2,3,4}` are locked off unless `ENABLE_GAMEPAD=1` and `GAMEPAD_SLOTS >= n`). |
| `ENABLE_SECOND_SCREEN` | `0` | No | Set `1` on `BACKEND=dbus` with multi-head `virtio-vga,max_outputs=2` to unlock Selkies `Add Screen +` and bridge a dynamic 2nd Wayland `wl_output` (`xdg_toplevel`) to `/org/qemu/Display1/Console_1`. Locked off (`SELKIES_SECOND_SCREEN=false\|locked`) on single-console VMs and `BACKEND=rdp`. |
| `ENABLE_RAW_POINTER` | `0` | No | Set `1` on `BACKEND=dbus` (with `/dev/uinput` + `/dev/input`) to hotplug a per-VM `/dev/uinput` relative mouse (`EV_REL` `REL_X`/`REL_Y`, `virtio-input-host-pci`) so pointer-lock 3D/FPS/CAD apps get unbounded relative deltas even while a desktop `usb-tablet` is attached. When `0`, `zwp_relative_pointer_v1` routes to `Mouse.RelMotion` on relative-only VMs and smoothly integrates into `SetAbsPosition` when a tablet is attached. |
| `QEMU_RAW_POINTER_BUS` | _(auto)_ | No | Optional Q35 PCIe root-port `id` for `ENABLE_RAW_POINTER=1` (defaults to the next root port after `QEMU_GAMEPAD_BUS` + `GAMEPAD_SLOTS`, e.g. `sq-rp1`). |
| `DISPLAY_NUM` | `:99` (`:1` for `x11`) | No | X11 display number (must start with `:`). On `BACKEND=x11`, falls back to `DISPLAY` (default `:1`) and attaches to `/tmp/.X11-unix/X<display>` without launching `Xvfb`. |
| `DISPLAY_WIDTH` | `1920` | No | Virtual display width in pixels (`1`–`16384`). |
| `DISPLAY_HEIGHT` | `1080` | No | Virtual display height in pixels (`1`–`16384`). |
| `FPS` | `60` | No | Target stream framerate (`1`–`240`). |
| `XDG_RUNTIME_DIR` | `/tmp/selkies-runtime` | No | Runtime directory (`0700`) hosting Selkies' embedded Wayland socket (`wayland-0`), CUPS socket, and webcam interposer socket. |
| `SELKIES_PORT` | `8080` | No | TCP port Selkies 2.3.1 listens on. |
| `SELKIES_BIND_HOST` | `0.0.0.0` | No | Bind host for Selkies (`0.0.0.0` passes `--public`; `127.0.0.1`/`localhost` omits `--public` so Selkies binds loopback). |
| `SELKIES_MODE` | `websockets` | No | Primary Selkies transport: `websockets` (default) or `webrtc`. (`SELKIES_WEBRTC_*`, `SELKIES_STUN_*`, `SELKIES_TURN_*` pass through untouched.) |
| `SELKIES_ENABLE_DUAL_MODE` | `0` | No | Set `1` to allow live browser switching between WebSockets and WebRTC in the Selkies UI. |
| `SELKIES_ENABLE_SHARED` | `0` | No | Set `1` to enable view-only sharing links in Selkies. |
| `SELKIES_ENABLE_COLLAB` | `0` | No | Set `1` to enable collaborative read-write viewers (requires secure token mode). |
| `SELKIES_AUTH_USER` | _(empty)_ | Paired with password | Basic auth username for Selkies. Must be set together with `SELKIES_AUTH_PASSWORD`. |
| `SELKIES_AUTH_PASSWORD` | _(empty)_ | Paired with user | Basic auth password for Selkies. Forces `SELKIES_MASTER_TOKEN=""` to prevent WS auth bypass. |
| `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD` | _(empty)_ | No | Optional second Basic-auth password granting view-only access (also supports `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE`; fail-closed empty by default). |
| `SELKIES_ENCODER` | `h264enc,h265enc,vp8enc,vp9enc,av1enc,jpeg` | No | Comma-separated video encoders unlocked in the Selkies sidebar (first entry is the initial default; legacy `x264enc` tokens normalize to `h264enc`). |
| `SELKIES_RATE_CONTROL_MODE` | `crf,cbr` | No | Rate-control modes offered in the sidebar (`crf,cbr` starts in CRF Constant Quality; set `cbr,crf` with `SELKIES_BITRATE=40000,10000-50000` and `SELKIES_VIDEO_MIN_QP=0` for the 120 Hz CBR / tight-VBV profile; single value locks). |
| `SELKIES_FRAMERATE` | _(auto from `FPS`)_ | No | Optional Selkies framerate slider range override (default emits `FPS`, keeping `[8, 240]` unlocked with `default = FPS`; e.g. `60,8-120` or `60-60` to lock). |
| `SELKIES_BITRATE` | _(empty)_ | No | Optional CBR encoder bitrate cap/range in kbps (`SELKIES_VIDEO_BITRATE`; e.g. `40000,10000-50000` for 120 Hz CBR; omitted by default so sliders stay unlocked). |
| `SELKIES_VIDEO_MIN_QP` | _(empty)_ | No | Optional encoder minimum QP override passed through to Selkies (e.g. `0` for crisp CBR text/motion). |
| `SELKIES_VIDEO_FULLCOLOR` | _(empty)_ | No | Optional H.264 4:4:4 chroma override (`true` enables full-color chroma when supported by the encoder). |
| `SELKIES_AUDIO_FRAME_DURATION_MS` | `5` | No | Opus audio packet duration in milliseconds passed to Selkies (`5` ms default for sub-15 ms A/V sync; caller env overrides). |
| `SELKIES_CLIPBOARD_CRLF` | `true` | No | Overridable default passed to Selkies for clipboard CRLF handling (`true` by default for Windows/guest compatibility; set `false` to override). |
| `SELKIES_MAC_CMD_AS_CTRL` | *(Selkies default)* | No | Pass `SELKIES_MAC_CMD_AS_CTRL=false` when connecting from a macOS browser to a macOS guest so the Command (`Meta`) key is forwarded natively instead of remapped to Control. |
| `LOG_LEVEL` | `info` | No | Log verbosity: `debug`, `info`, `warn`, or `error`. |

---

## Benchmarks & Stock Linux Selkies Parity

Measured end-to-end on Linux x86_64 KVM hosts (both Zero-GPU CPU-only `x264` and **RTX 3060 Ti NVENC**) comparing **Stock Linux Selkies 2.3.0**, **Stock QEMU VNC**, and **`selkies-qemu` `v1.6.2`** (pure Rust, zero-copy Wayland Smithay + FreeRDP 3.15):

- **Linux GPU `virtio-vga-gl` → `ScanoutDMABUF2` → RTX 3060 Ti NVENC (`v1.6.2` + `qemu-dbus v11.1.1-dbus.6`, `CBR 40 Mbps`):** **All-Time Full-6 Record — `951.44 / 1000` (`14/14` ALL-GREEN PASS, `~991–994` warm S1/S2/S4/S6)** — **`119.77–120.00 unique FPS`** (`95.43–98.86 FPS` 1% low, `0.0%` hitch), **`8.28 ms` abs / `6.68–7.76 ms` rel / `6.35 ms` track mouse** (**2.2× faster than Stock Linux X11's `18.5 ms`**!), **`150.00/150` PERFECT S3**, **`180.00/180` PERFECT S4 drag** (`120.00 FPS` / `113.97–115.09` 1% low / `5.77 ms` lag on H.265 4:4:4 / `SSIM 1.0000`), **`12.17 ms` A/V (`20/20`, `0` ASRC drops)**, and `selkies-qemu` sidecar at **`2.3–2.65%` CPU**.
  - **High-Resolution GPU Ceiling (`RTX 3060 Ti`)**: **`1440p @ 120 Hz`** **`959.6 / 1000` PASS** (`120.05 FPS`, `84.42` 1% low, `0%` drop, `8.06 ms` track, `48.86 dB`, `44.8%` NVENC, `22.6%` CPU) and **`4K @ 60 Hz`** locked **`60.01 FPS`** (`0%` dup/drop, `12.91 ms` track, `48.64 dB`, `49.5%` NVENC, `19.2%` CPU).
  - **6-Encoder Matrix (`1080p120` GPU vs Zero-GPU CPU)**: **GPU #1 `NVENC H.265 4:4:4`** (`994.4` PASS, `51.75 dB`, `15.78 Mbps`, `5.77 ms` drag lag), **GPU Universal `NVENC H.264 4:2:0`** (`988.6–991.2` PASS, `26.6%` NVENC ~3.7× multi-session headroom), **CPU Universal `H.264 x264`** (`933.3–943.6` PASS, `101%` CPU), **CPU 10 GbE LAN `JPEG Q85`** (`953.2` PASS, `74.4` 1% low, `37.07 dB`, `810 Mbps`).
- **Linux Zero-GPU CPU-Only `x264` (`virtio-vga` no GL, Pixman + `x264` 4t, `DBUS_DMABUF=0`, `CBR 40 Mbps`):** **All-Time Zero-GPU Record — `943.57 / 1000` (`14/14` ALL-GREEN PASS, within `0.8%` of RTX 3060 Ti!)** — in `v1.6.2`, switching QEMU D-Bus to demand-driven `:9090` taps and removing the `router_mailbox` hop slashed `selkies-qemu` CPU **`15.6×`** (**`36.12% → 2.32%`** active 120 Hz, **`32.76% → 1.99%`** idle), cutting total host stack CPU **`−64%`** (`256.2% → 192.2%`, `0.64` core freed) and dropping CPU `x264` S2 `abs` mouse **`9.46 → 8.37 ms`** (`119.92` unique FPS, `0.08%` dup/drop, `14.41 ms` A/V `20/20`, `0` ASRC drops, `-8.84 MiB/hr` RSS).
- **Windows 11 Zero-Copy 120 Hz `SQSH v2` (`win-dbus`, `ivshmem-plain` + 3-Slot Lease + Demand-Driven `:9090`):** Live-verified `SQSH v2` 3-slot `wl_buffer.release` lease rotation (`drop=0`, `0.48–0.78 ms` avg copy), demand-driven `:9090` screenshot (`0%` idle copy), **`16.64 ms` A/V (`20/20`, `0` ASRC drops)**, **`-141.32 MiB/hr` RSS (`40/40`)**, and **`SSIM 0.9995 / 48.99 dB`** (`14/14` PASS), alongside peak **`583.2 / 1000` PASS** on 120 Hz DXGI VDD → NVENC (**`93.5 unique FPS`**, `66.25 FPS` 1% low, **`14.41 ms` rel / `15.09 ms` track**, **`1.32 ms` A/V**, **`70.30 dB` PSNR**, `16.2%` sidecar CPU) and **`572.9 / 1000` PASS** on CPU `x264`.
- **Decision-Model-Native `:9090` Automation ([`docs/automation-api.md`](docs/automation-api.md)):** **`v1.6.2` Mega Cook latencies (`1080p` keep-alive on CPU `ScanoutMap`)**: **`0.15 ms`** cached JPEG/PNG (`X-Cache: hit`, **`104–140×` faster**), **`0.15 ms`** unchanged `ui.1` full/delta (`since_rev`, **`87–89×` faster**), **`8.74 ms`** cold PNG / **`8.23 ms`** cold `ui.1`, event-driven **`wait-stable(50)` `51.48 ms`** (`+1.48 ms` overshoot vs `+13.7 ms`, **`9.2×` tighter**), AVX2 SIMD `jpeg-encoder`, published **`ghcr.io/anvilsong/selkies-qemu:ocr`** image, and zero-dependency Python MCP server + Decision-Model client ([`tools/automation-mcp/`](tools/automation-mcp/README.md)) — live autonomous E2E verified on **Linux RTX 3060 Ti**, **Windows 11**, and **macOS 14.8.9 Sonoma (SIP ON, zero agent)**.
- **30-Minute Endurance Soak (`sq-relmouse` 58× Audio-Gap Fix):** Eliminating non-retryable QEMU `/dev/input/event*` QMP retry storms cut 30-minute soak `audio_max_gap` by **58×** (`2388.7 ms → 40.8 ms`).
- **macOS 14 (`mac-dbus`, SIP ON):** **`535.1 / 1000` PASS** (`65.53 dB` PSNR, `0` drops, `29.1 FPS` on `vmware-svga`), plus **zero-kext in-box Apple drivers** verified on macOS 14.8.9 SIP ON: `virtio-sound-pci,streams=2` (`AppleVirtIOSound.driver`, 2ch out + 2ch in @ `48 kHz`) and `VGA=std` (`AppleBochVGAFB`, clearing `IOFB0Hz` and unlocking **10 native live modes up to 5K `5120×2880 @ 85 Hz` + 2× Retina HiDPI**).
- **Windows 11 FreeRDP 3.15 (`win-rdp`):** **`372.5 / 1000`** (**16/16 PASS**) on `xfreerdp3` + XLibre `Xvfb` + pure-Rust X11 RANDR HiDPI resize watcher (`51.5 FPS` sustained `rfx`).
- **Full Codec & Streaming Mode Parity:** **48/48** live matrix combinations verified with zero crashes across `H.264`/`H.265`/`VP8`/`VP9`/`AV1`/`JPEG`, `CRF`/`CBR`, true `4:4:4` (`I444`), `10-bit`, `Turbo`, `Paint-Overs`, `Multithreaded CPU` (`2.28×` faster encode), `FPS [8–240]`, Dual-Mode WebRTC, and all 7 Webcam Encoders.

![v1.6.2 6-Encoder Matrix (GPU NVENC & Zero-GPU CPU) and Mega Cook Latency & CPU Reductions](docs/benchmarks/10_v162_encoders_and_mega_cook.png)

![RSI Wave Progression: Baseline through v1.6.2 (951.4 GPU NVENC, 959.6 1440p120, 994.4 H.265 4:4:4 & 943.6 Zero-GPU CPU x264)](docs/benchmarks/07_rsi_wave_progression.png)

![Stock Linux Selkies 2.3.0 Floor vs. selkies-qemu v1.6.2 Stacks (GPU NVENC & Zero-GPU CPU x264)](docs/benchmarks/08_stock_floor_vs_wave6_gaming.png)

![Endurance Audio, 3-State ASRC (12.2 ms A/V, 0 Drops), Static IQ & 120.0 FPS Roofline (v1.6.2)](docs/benchmarks/09_endurance_audio_and_120fps_roofline.png)

![Stock Linux Selkies vs. selkies-qemu Performance Scorecard](docs/benchmarks/05_stock_linux_vs_selkies_qemu_perf.png)

![Stock Linux Selkies 2.3.0 vs. selkies-qemu v1.6.2 Feature and Codec Parity Matrix](docs/benchmarks/06_stock_linux_vs_qemu_feature_heatmap.png)

<details>
<summary>Detailed latency, FPS/TTFF/bandwidth, audio &amp; memory charts</summary>

![Input-to-Video Latency Breakdown](docs/benchmarks/01_input_to_video_latency.png)

![Sustained FPS, Time-to-First-Frame, and Bandwidth](docs/benchmarks/02_fps_ttff_bandwidth.png)

![Audio Onset Latency and Jitter](docs/benchmarks/03_audio_latency_and_jitter.png)

![Sidecar Resources and Frontier Roadmap](docs/benchmarks/04_resources_and_frontier_roadmap.png)

</details>

---

## 120 Hz FastFrame & Universal USB Redirection

- **FastFrame 120 Hz Capture ([`docs/fastframe-120hz.md`](docs/fastframe-120hz.md)):** Direct guest-agent capture (`SQFF` v1 over TCP and zero-copy `SQSH` v1/v2 over `ivshmem-plain` with `wl_buffer.release` lease lifetime, demand-driven `:9090` snapshots, and dedicated `250 µs` `"sqsh-poller"` OS thread) with automatic QEMU `-display dbus` fallback for BIOS, boot, login, and UAC screens.
  - **macOS Guest Clipboard & Resize Agent ([`guests/macos/README.md`](guests/macos/README.md)):** Optional lightweight MPL-2.0 user-space macOS 13+ helper (`guests/macos/selkies-mac-agent`) providing bidirectional UTF-8 / PNG clipboard sync (`NSPasteboard`, 16 MiB cap, FNV-1a echo suppression) and optional `CGVirtualDisplay` resize over `FASTFRAME_LISTEN`, with Bash 3.2-safe `install.sh` / `uninstall.sh` (`--version`, `--check`, `--self-test`). Display capture and audio stay 100% agentless via QEMU D-Bus `ScanoutMap` and Apple's in-box `AppleVirtIOSound.driver`.
  - **Windows DXGI capture agent (WIP on [`wip/guest-agents`](https://github.com/anvilsong/selkies-qemu/tree/wip/guest-agents/guests)):** Optional Windows 10/11 DXGI VDD capture agent (`guests/windows/selkies-win-capture/`) remains on `wip/guest-agents` until finalized.
- **Universal Zero-Driver USB Redirection ([`docs/usbredir.md`](docs/usbredir.md)):** Pure-Rust (zero `unsafe`) SPICE `usbredir` v0.7+ engine (`src/usbredir.rs`) attaching directly onto QEMU's `xhci.0` controller across macOS (SIP ON), Windows, and Linux with zero guest drivers or QEMU patches:
  - **1000 Hz Composite HID (`USBREDIR_INPUT_SOCKET`, default `0x413c:0x2113` Dell `hid-generic`):** Single-chardev High-Speed (`1 ms`) Boot Keyboard + Absolute 5-Button Tablet + Relative Mouse with automatic pre-boot QEMU D-Bus fallback and full `USBREDIR_*` / `USBREDIR_PROFILE_FILE` customization.
  - **Peripherals (`USBREDIR_SOCKET`):** Sony DualShock 4 v2 gamepad (`054C:09CC`) with `0x05` rumble JSON output, 7-byte HID relative mouse (`EV_REL`), and UVC 1.0/1.1/1.5 MJPEG webcam (`640x480` / `1280x720` @ 30 fps, decoded natively by macOS `AVFoundation`).
- **Decision-Model-Native Host Automation, QMP Tier-1 VM Control, Low-Latency Frame Streaming, Humanized HID, 2FA TOTP & Time Machine Checkpoints ([`docs/automation-api.md`](docs/automation-api.md)):** Opt-in, fail-closed pure-Rust HTTP/1.1 keep-alive + full-duplex WebSocket API (`AUTOMATION_SOCKET` `0600` Unix socket and/or `AUTOMATION_LISTEN` + pre-auth Bearer `AUTOMATION_TOKEN` + loopback `Host`/`Origin` `403` guard) delivering SHA-256 frame-hash / ETag `304 Not Modified` zero-re-encode screenshots (`since_hash` / `If-None-Match` + proportional `max_width`), in-process frame-rate visual settle (`POST /api/v1/wait/settle`), single-RTT humanized multi-action batches (`POST /api/v1/actions/batch`, including `vm_pause`/`vm_resume`), pure-Rust RFC 6238 TOTP generation + optional humanized HID typing/submit (`POST /api/v1/2fa/totp`), full-duplex hash-gated frame/command WebSocket streaming (`GET /api/v1/stream`) with real-time QMP `vm_event` broadcasts (`SHUTDOWN`, `RESET`, `STOP`, `RESUME`, `BLOCK_IO_ERROR`, `NIC_RX_FILTER_CHANGED`), QMP Tier-1 VM control & telemetry (`/api/v1/vm/{status,pause,resume,power,network/link,media,screendump}` with pure-Rust PPM P6 decoding for early BIOS/UEFI boot captures and allowlisted media insertion), `ui.1` columnar diffs, annotated multimodal crops (`/api/v1/ui-tree/crop`), icon NCC templates, bounded conditional micro-plans (`POST /api/v1/plan` + `NEEDS_DECISION → RESUME`), opt-in humanized mouse/keyboard kinematics (`AUTOMATION_INPUT_STYLE=human` / `"humanize": true`), bidirectional clipboard (`com.redhat.spice.0` + `org.qemu.Display1.Clipboard`), atomic `/api/v1/upload`, `wait-stable`, optional pure-Rust `Dockerfile.ocr` / `--features automation-ocr` (`ghcr.io/anvilsong/selkies-qemu:ocr`), a 39-tool zero-dependency MCP server ([`tools/automation-mcp/`](tools/automation-mcp/README.md)), and live QMP `qcow2` Time Machine checkpoints (`CHECKPOINTS_ENABLED=true`). Use [`scripts/prepare-checkpoint-qcow2.sh`](scripts/prepare-checkpoint-qcow2.sh) to convert writable raw OVMF `pflash1` NVRAM to `qcow2` and wrap raw OS disks with a `qcow2` overlay; on Windows 11 (`dockurr/windows`), replace `-cpu ...,hv_passthrough` (which blocks QEMU migration/`snapshot-save`) with explicit Hyper-V flags such as `hv_relaxed,hv_vapic,hv_spinlocks=0x1fff`.

---

## Feature Matrix

High-risk or host-device capabilities (printing, multitouch, gamepad, raw pointer, second screen, serial console, checkpoints, automation API) default to **fail-closed (`0`)** unless explicitly opted in; jailed file transfers (`ENABLE_FILE_TRANSFERS=upload,download`), microphone (`ENABLE_MICROPHONE=1`), D-Bus webcam (`ENABLE_WEBCAM=1` on `dbus`, `0` on `rdp`), and the `:8080` UI drawer (`ENABLE_UI_TOOLS=1`, `UI_TOOLS_AUTH=bearer`) are enabled by default and can be locked off explicitly.

| Feature | Windows (`BACKEND=rdp`, FreeRDP 3.15) | Linux / Windows QEMU D-Bus (`BACKEND=dbus`, `virtio-gpu` + `qemu-vdagent` + `hda-duplex`) | Stock `dockurr/macos` (`BACKEND=dbus`) |
| --- | --- | --- | --- |
| **Video (60 fps)** | **Supported** (`xfreerdp3` + XLibre `SELKIES-FRAMEBUFFER`, `rfx`/`avc444`/`progressive`/`avc420`) | **Supported** (Wayland Smithay 0-copy `ScanoutMap` / `ScanoutDMABUF2`, 0 `Xvfb`) | **Supported** (Wayland Smithay 0-copy, 0 `Xvfb`, audio-safe BQL pump) |
| **Audio Output** | **Supported** (`rdpsnd latency:30` → `sq_audio.monitor`) | **Supported** (`org.qemu.Display1.Audio` `-audiodev dbus` or `/run/shm/audio.sock`) | **Supported** (`virtio-sound-pci,streams=2` + `-audiodev dbus` native `AppleVirtIOSound.driver` on macOS 12–15 SIP ON, or `/run/shm/audio.sock`) |
| **Dynamic Resize** | **Supported** (`RDP_RESIZE=1` default: `+dynamic-resolution` + `SELKIES_ENABLE_RESIZE=true`; set `RDP_RESIZE=0` to lock fixed resolution) | **Opt-in** (`QEMU_DBUS_RESIZE=1` → `Console.SetUIInfo` + `VD_AGENT_MONITORS_CONFIG`) | **Native 10-Mode 5K @ 85 Hz** (`VGA=std` `AppleBochVGAFB`, zero kext, SIP ON) or Fixed (`vmware_vga` peak FPS) |
| **Clipboard (UTF-8 Text)** | **Supported** (bidirectional `CLIPRDR`, `/clipboard:direction-to:all,files-to:off`) | **Opt-in** (`QEMU_DBUS_CLIPBOARD=1` → unified `com.redhat.spice.0` `vdagent.rs` or `org.qemu.Display1.Clipboard`) | Not built-in (macOS has no stock `vdagent`; optional `utmapp/vd_agent`) |
| **Clipboard (Binary Images)** | **Locked Off** (`SELKIES_ENABLE_BINARY_CLIPBOARD=false\|locked`; the bundled FreeRDP X11 build has no PNG encoder) | **Opt-in** (`QEMU_DBUS_CLIPBOARD=1` → bidirectional multi-chunk `image/png`, 16 MiB cap) | **Locked Off** (unless `utmapp/vd_agent` is installed) |
| **Dual-Monitor (`Add Screen +`)** | **Locked Off** (`SELKIES_SECOND_SCREEN=false\|locked`; single-head RDP) | **Opt-in** (`ENABLE_SECOND_SCREEN=1` + `virtio-vga,max_outputs=2..8` → dynamic `wl_output` bridged to `Console_1..7` via `VM.ConsoleIDs`) | **Locked Off** (single EFI GOP output) |
| **Raw Pointer Motion** | **Partial** (XTEST deltas on `Xvfb`; MS-RDP wire is absolute) | **Supported** (`zwp_relative_pointer_v1` → `Mouse.RelMotion` when relative-only, clamped abs fallback with tablet, or **Opt-in** `ENABLE_RAW_POINTER=1` per-VM `/dev/uinput` `EV_REL` `virtio-input-host-pci` for true 3D/FPS unbounded deltas) | **Supported** (`zwp_relative_pointer_v1` → smooth clamped `SetAbsPosition` fallback alongside `usb-tablet`; zero `"Mouse is not relative"` errors) |
| **Files (`ENABLE_FILE_TRANSFERS`)** | **Default On** (`/transfer` ↔ `\\tsclient\Shared` via `/drive:<RDP_DRIVE_NAME>,/transfer`, strictly confined; `none` disables) | **Default On** (zero-agent Browser → Guest `VD_AGENT_FILE_XFER_*` over `-chardev dbus,name=com.redhat.spice.0`, or bind-mount `/transfer` to `virtiofs` / Samba; `none` disables) | **Default On** (bind-mount `/transfer` to `/storage/shared` exposed via Samba `\\host.lan\Data`; `none` disables) |
| **Microphone (`ENABLE_MICROPHONE`)** | **Default On** (`SelkiesVirtualMic` → `/microphone:sys:pulse`; `0` disables) | **Default On** (`SelkiesVirtualMic` → dynamic-rate `parec` → non-blocking `AudioInListener::Read` with `-device hda-duplex`; `0` disables) | **Default On** (macOS 12–15 SIP ON: `-device virtio-sound-pci,audiodev=snd0,streams=2` + `-audiodev dbus` native `AppleVirtIOSound.driver` 2ch mic; `0` disables) |
| **Webcam (`ENABLE_WEBCAM`)** | **Opt-in** (`0` default; `/dvc:rdpecam` + `LD_PRELOAD` `selkies_v4l2_interposer.so`; **no host `v4l2loopback` needed**) | **Default On** (pure-Rust UVC 1.10 `usbredir` `04F2:B604` + safe-Rust `SKWC` `selkies_webcam0.sock` feeder; `0` disables) | **Locked Off** (set `ENABLE_WEBCAM=0`; macOS requires a signed in-guest `CMIOExtension`) |
| **Printing (`ENABLE_PRINTING`)** | **Opt-in** (bundled Selkies CUPS PDF spool + `/printer:<RDP_PRINTER_NAME>` → opens PDF in browser) | **Opt-in** (bundled CUPS PDF spool if guest prints to CUPS/spool) | **Opt-in** (bundled CUPS PDF spool if guest prints to CUPS/spool) |
| **Multi-Touch (`ENABLE_MULTITOUCH`)** | **Opt-in** (`+multitouch` / MS-RDPEI) | **Opt-in** (`wl_touch` → `org.qemu.Display1.MultiTouch` with `-device virtio-multitouch-pci`) | N/A (macOS has no touchscreen HID stack) |
| **WebRTC & Dual-Mode** | **Opt-in** (`SELKIES_MODE=webrtc` / `SELKIES_ENABLE_DUAL_MODE=1`) | **Opt-in** (`SELKIES_MODE=webrtc` / `SELKIES_ENABLE_DUAL_MODE=1`) | **Opt-in** (`SELKIES_MODE=webrtc` / `SELKIES_ENABLE_DUAL_MODE=1`) |
| **Sharing (`#shared` / `#player2..4`)** | **Opt-in** (`SELKIES_ENABLE_SHARED=1` server-enforced view-only `Role::Viewer`, `SELKIES_ENABLE_COLLAB=1`; `#player2..4` locked off) | **Opt-in** (`SELKIES_ENABLE_SHARED=1`, `SELKIES_ENABLE_COLLAB=1`; `#player2..4` unlocked only for `ENABLE_GAMEPAD=1` + `GAMEPAD_SLOTS >= n`) | **Opt-in** (`SELKIES_ENABLE_SHARED=1`, `SELKIES_ENABLE_COLLAB=1`; `#player2..4` locked off) |
| **Gamepads (`ENABLE_GAMEPAD`)** | **Locked Off** (no standard MS-RDP gamepad channel) | **Opt-in** (`selkies_event1000..1003.sock` → per-VM `/dev/uinput` → QMP hotplug `virtio-input-host-pci` on `pcie-root-port`; `xbox360` for Linux `virtio-input.ko`, `windows-joystick` for Windows `vioinput`; browser Touch Gamepad works natively) | **Locked Off** (macOS has no `virtio-input` driver and QEMU 11.1 has no emulated USB gamepad device) |

> **Zero Fake Toggles & Upstream Honesty:**
> - Optional guest capabilities are exposed only where a real guest-visible transport exists. `#player2..4` sharing links, `Add Screen +`, and binary image clipboard without `QEMU_DBUS_CLIPBOARD=1` are locked off (`false|locked`); remote CSS cursors are locked off only by explicit `QEMU_HW_CURSOR=off`.
> - **Selkies `STATS` Panel Scope:** `CPU %` and `MEM (GiB / GiB)` in the Selkies sidebar reflect the `selkies-qemu` sidecar container's cgroup limit (or the full Linux host when unlimited) — **never** the separate QEMU VM container's guest CPU/RAM. Likewise, `Capture to encoded` / `Capture to sent` measure sidecar `pixelflux`→WebSocket latency (excluding QEMU scanout cadence and FreeRDP hops), and `LATENCY` is browser-to-sidecar network RTT.
> - **Gamepad Force Feedback (`Rumble`):** Upstream QEMU `hw/input/virtio-input-host.c` does not advertise or implement `EV_FF`, and Windows `vioinput` has no HID PID Force Feedback support, so in-guest rumble cannot transit `virtio-input-host-pci`.

---

## Technical Deep-Dive

### 1. Zero-Copy Wayland Smithay Pipeline (`BACKEND=dbus`, 0 `Xvfb`)

On `BACKEND=dbus` (`DBUS_DISPLAY_SERVER=wayland`, default), `selkies-qemu` launches `selkies 2.3.1 --wayland` (pinning `SELKIES_WAYLAND_SOCKET_INDEX=0` under `/tmp/selkies-runtime`) and connects as a pure-Rust Wayland client (`src/wayland/`):

- **Zero `Xvfb` & zero pixel copies:** QEMU's `org.qemu.Display1.Listener.Unix.Map` (`ScanoutMap`) `memfd` is handed directly to `wl_shm::create_pool(fd)` (matching QEMU's `PIXMAN_x8r8g8b8` / `0x20020888` 1:1 to Wayland `XRGB8888`). Consecutive DWM dirty rectangles share one damage batch and one `wl_surface::commit`, with an immediate flush at every ordering boundary. `ScanoutDMABUF2` is advertised only when the compositor supports `zwp_linux_dmabuf_v1` v2+, imports sub-rectangles through `wp_viewport::set_source`, and acknowledges `UpdateDMABUF` only after the Wayland flush (100 ms bounded fallback); otherwise QEMU cleanly uses `ScanoutMap` or inline scanout.
- **Native Wayland input, cursor & HiDPI drag-resize:** `wl_seat` delivers raw Linux evdev keycodes, absolute pointer motion, clicks, and scroll detents straight to QEMU D-Bus (with 2 ms HID pacing and `ReleaseAll` on disconnect). `QEMU_HW_CURSOR=auto` attaches the first non-empty `CursorDefine` sprite for instant browser CSS cursors and suppresses it during `FastFrame` capture; `off` always hides it. `wp_fractional_scale_v1` and `wp_viewport` produce sharp physical-pixel scanouts on Retina displays. Browser drags live-scale the existing buffer, emit `Console.SetUIInfo` after a 175 ms trailing pause, and preserve the last valid buffer across primary mode switches for up to 300 ms.
- **Measured footprint (live macOS 14 E2E):** `selkies-mac-test` connects in **15 ms**, runs **0 `Xvfb` processes**, uses **36.6 MiB RAM idle** (-55% vs X11/Go) and **101 MiB RAM streaming** (-23%).

### 2. Audio-Safe Synchronous QMP Pump & `org.qemu.Display1.Audio`

Continuous blind 60 Hz QMP `screendump /dev/null` calls can contend on QEMU's Big QEMU Lock (BQL) and starve guest `usb-audio` DMA. `selkies-qemu` solves this in `src/qmp.rs` and `src/dbus/audio.rs`:

- **Synchronous in-flight=1 + BQL breathing gap + activity gate:** Each `screendump /dev/null` waits synchronously for its QMP JSON response, sleeps a `>= 60 ms` BQL breathing gap afterward, and runs only during a `400 ms` activity window armed by input events or initial `Scanout*` mode switches (never self-re-arming on dirty rects) — yielding **0% BQL overhead** during idle/audio playback and **>75% free BQL headroom** during active mouse motion (verified lossless `peak=6412` / `peak=6137` PCM during simultaneous WebSocket streaming + macOS `afplay`).
- **Dual audio ingestion (`QEMU_AUDIO_MODE=auto`):** Asynchronously probes QEMU's native `org.qemu.Display1.Audio` (`-audiodev dbus`, 500 ms timeout with 0 ms startup delay when absent) and seamlessly falls back to `/run/shm/audio.sock` (4-byte frame-aligned 48 kHz s16le stereo PCM through a bounded drop-oldest ring into `pacat` → `sq_audio.monitor`).
- **3-State Pure-Rust ASRC Audio Rate-Matcher & Native `48 kHz` / `5 ms` Opus Pipeline:** Use `-audiodev dbus,id=snd0,timer-period=5000,nsamples=720` alongside `qemu-dbus v11.1.1-dbus.6` (`0016`/`0017`). `src/dbus/audio.rs` runs a zero-`unsafe` 3-state (`IDLE` / `UNOBSERVABLE` / `TRACKING`) continuous variable-ratio linear resampler (`f64` phase accumulator with carried boundary frame, pre-pop residual occupancy, `3 ms` target, `±0.5 ms` deadband, critically damped `Kp=300 / Ki=22.5`, clamp + slew anti-windup freeze, and saturated-only `>20 ms → 8 ms` emergency fallback) into a `4 KiB` `pacat` pipe (`--latency-msec=4 --process-time-msec=2`), native `48 kHz` `sq_audio`, and `5 ms` Opus (`SELKIES_AUDIO_FRAME_DURATION_MS=5`) — achieving **`12.17 ms` GPU / `14.41 ms` CPU / `16.64 ms` Win11 A/V** with **`0` drops**.

### 3. `DBUS_COOKIE_SHA1` Cross-PID-Namespace Handshake

`src/dbus/wire.rs` implements a custom async Tokio D-Bus wire codec over a Unix socket pair handed to QEMU via QMP (`getfd` + `add_client("@dbus-display")`):

- Tries `EXTERNAL` SASL first, then automatically falls back to **`DBUS_COOKIE_SHA1`** with `G_DBUS_COOKIE_SHA1_KEYRING_DIR` (`0700`) and a 2-second retry on cold-start `ENOENT`/cookie races across container PID namespaces.
- Negotiates `NEGOTIATE_UNIX_FD` (`SCM_RIGHTS`) for zero-copy `ScanoutMap` `memfd` and `ScanoutDMABUF2` descriptor passing.

### 4. FreeRDP 3.x (`BACKEND=rdp`): Security, Tuning & `xfreerdp3` vs `wlfreerdp3` A/B

When running in `BACKEND=rdp` mode (`src/rdp.rs`):

- **Zero credentials in `argv`:** FreeRDP is always invoked with `/from-stdin` and the password written over an anonymous pipe, never via `/p:` on the command line (invisible in `ps` / `/proc/<pid>/cmdline`).
- **Low-latency audio, dynamic resize, GFX codecs & hardened clipboard:** Configures `rdpsnd` with `latency:30`, enables `SELKIES_ENABLE_RESIZE=true` alongside `+dynamic-resolution` (omitting `SELKIES_MANUAL_{WIDTH,HEIGHT}` so Selkies 2.3.1 resizes dynamically across `1024x768 ↔ 1600x900 ↔ 1920x1080`), supports `RDP_GFX_MODE=rfx|avc444|progressive|avc420`, and pins `/clipboard:direction-to:all,files-to:off`.
- **Why `RDP_DISPLAY_SERVER=x11` is the default (live A/B benchmark on Windows 11 Pro):** On CPU-only KVM hosts, `xfreerdp3` on bundled XLibre `Xvfb` (`SELKIES-FRAMEBUFFER` in-place tile capture) streams at **7.39% CPU / 328 MiB RAM** with clean dynamic resize and bidirectional `CLIPRDR`, whereas `wlfreerdp3 3.15` on software Pixman hit **64.77% CPU** (8.7x higher) and exhibited multi-resolution surface artifacts after resize. `RDP_DISPLAY_SERVER=wayland` remains available as an opt-in knob for GPU/Wayland testing.
- **Selkies auth hardening:** When `SELKIES_AUTH_USER` and `SELKIES_AUTH_PASSWORD` are set, `selkies-qemu` locks `SELKIES_ENABLE_BASIC_AUTH=true|locked`, pins `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD=""`, and pins `SELKIES_MASTER_TOKEN=""` so WebSocket handshakes cannot bypass Basic authentication.

---

## Container Runtime & Security Notes

- **PulseAudio & Wayland runtime directories:** The image pre-creates `/var/run/pulse` (`0755`), `/var/lib/xkb` (`1777`), and `/tmp/selkies-runtime` (`0700`, `XDG_RUNTIME_DIR`). Do **not** bind-mount `/tmp` from the host into the container.
- **Shared memory:** Allocate at least `shm_size: "512m"` in Docker Compose so Smithay/XLibre `Xvfb`, `pixelflux`, and FreeRDP have ample shared memory at 1080p/1440p 60 fps.
- **Network exposure:** Bind port `8080` to `127.0.0.1` (`127.0.0.1:8080:8080`) and place a TLS reverse proxy in front of `selkies-qemu` for remote access (or configure Selkies' `--https-port` directly). Always set `SELKIES_AUTH_USER` and `SELKIES_AUTH_PASSWORD` on shared networks.
- **Healthcheck:** The Dockerfile probes `http://127.0.0.1:${SELKIES_PORT:-8080}/api/health`, which Selkies 2.3.1 serves unauthenticated even when Basic auth is enabled.
- **Platform:** Multi-arch (`linux/amd64` / `x86_64` and `linux/arm64` / `aarch64`) with per-architecture SHA-256-pinned Selkies 2.3.1 glibc bundles (`Dockerfile` and `Dockerfile.ocr`).

---

## Building Locally

```bash
# Format, lint, test, and build the pure-Rust binary (compiles on macOS & Linux)
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --locked
cargo test --locked --features automation-ocr
cargo build --release --locked --bin selkies-qemu
# Optional: build with pure-Rust OCR (`ocrs` + `rten`; requires `AUTOMATION_OCR_MODEL_DIR`)
cargo build --release --locked --features automation-ocr --bin selkies-qemu

# Build the container image (linux/amd64 or linux/arm64)
docker build --platform linux/amd64 -t selkies-qemu:local .
docker build --platform linux/arm64 -t selkies-qemu:local-arm64 .
```

---

## Licensing

`selkies-qemu` is licensed under the **Mozilla Public License 2.0** (see [`LICENSE`](LICENSE)), matching upstream [`selkies-project/selkies`](https://github.com/selkies-project/selkies).

Component license boundaries in the container image:

| Component | License | Relationship |
| --- | --- | --- |
| `selkies-qemu` (Rust binary & harness scripts) | **MPL-2.0** | Original code in this repository; runs as a separate process |
| [`selkies`](https://github.com/selkies-project/selkies) 2.3.1, `pixelflux`, `pcmflux` | **MPL-2.0** (+ upstream bundle codecs) | Official SHA-256-verified release bundle invoked out-of-process |
| [`FreeRDP`](https://github.com/FreeRDP/FreeRDP) 3.x (`freerdp3-x11`, `freerdp3-wayland`) | **Apache-2.0** | Installed from Debian `trixie` packages |
| QEMU (`org.qemu.Display1` D-Bus / QMP) | Out-of-process IPC | Communicates strictly over Unix sockets; no QEMU source is linked or bundled |

Official Rust and Debian base images are used exclusively — no GPL-derived desktop base images and no Python runtime are included.

---

## Roadmap

- [x] Multi-arch (`linux/amd64` + `linux/arm64`) Selkies 2.3.1 bundle selection and Docker manifest support
- [x] Graduate optional macOS guest clipboard/resize agent (`guests/macos/selkies-mac-agent`) onto `main`
- [ ] Graduate optional Windows DXGI capture agent (`guests/windows/selkies-win-capture`) from `wip/guest-agents` into versioned release artifacts
- [ ] Hardware encoder passthrough verification (`ScanoutDMABUF2` → `zwp_linux_dmabuf_v1` → VA-API / NVENC) on GPU-equipped KVM hosts
- [ ] Direct `ironrdp-egfx` `AVC420` NALU passthrough exploration for zero-re-encode Windows streaming
