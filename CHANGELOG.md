# Changelog

All notable changes to `selkies-qemu` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.1.0] - 2026-12-15

Adds **1000 Hz zero-QEMU-patch `usbredir` Composite HID input** (`USBREDIR_INPUT_SOCKET`) and a **100% pure-Rust, zero-guest-agent Host UI Control & Screenshot API** (`src/automation.rs`) with zero `unsafe` code and zero new crate dependencies (`203/203` Rust tests passing on Rust 1.100).

### Added

- **1000 Hz Zero-QEMU-Patch `usbredir` Composite HID (`USBREDIR_INPUT_SOCKET`, `src/usbredir.rs`, `#![forbid(unsafe_code)]`)**:
  - Single-chardev High-Speed composite HID device (`1D6B:0109`, `"Selkies 1000Hz HID Composite"`, `SQ-HID-0001`, `bInterval=4` = **1 ms / 1000 Hz** on all 3 interrupt IN endpoints) exposing:
    - **IF 0 — Boot Keyboard (`0x81`)**: 63-byte QEMU-matched boot keyboard descriptor, full USB HUT 1.4 evdev→HID usage table (modifiers, F1–F24, numpad, ISO `102ND`, JIS `RO`/`YEN`), 256-entry report queue, 6KRO + `0x01` rollover/recovery, and `SET_REPORT` LEDs / `IDLE` / `PROTOCOL` control requests.
    - **IF 1 — Absolute 5-Button Tablet (`0x82`)**: 7-byte report (`0..32767` X/Y, 5 buttons, vertical `Wheel`, horizontal `AC Pan`) with motion coalescing, wheel accumulation, and non-dropped click queuing.
    - **IF 2 — Relative Mouse (`0x83`)**: 7-byte relative pointer (`EV_REL`) eliminating `/dev/uinput` / `virtio-input-host-pci` for pointer-lock 3D/FPS apps.
  - Also supports standalone `USBREDIR_DEVICE=keyboard` (`1D6B:010A`) and `tablet` (`1D6B:010B`) personalities.
  - **Seamless Pre-Boot D-Bus Fallback (`src/dbus/display.rs`)**: Routes input through `1000 Hz` `usbredir` only once configured (`SET_CONFIGURATION(1)`) and actively polled by the guest OS driver (`ready=true`), automatically falling back to QEMU D-Bus during BIOS/OVMF/FileVault/disconnect and flushing `release_all()` on transitions so zero keys or buttons stick (`docs/usbredir.md`).
- **Pure-Rust Zero-Guest-Agent Host Automation & Screenshot API (`src/automation.rs`, `#![forbid(unsafe_code)]`)**:
  - **Fail-closed security (`src/config.rs`)**: Disabled by default (`AUTOMATION_SOCKET=""`, `AUTOMATION_LISTEN=""`, zero background tasks or frame copies when off). Unix socket enforces mode `0600` and verifies `file_type().is_socket()` before unlinking stale paths; TCP listener requires a non-empty redacted `AUTOMATION_TOKEN` (constant-time `Authorization: Bearer` compare) and loopback-only binding unless `AUTOMATION_ALLOW_REMOTE=1`. Enforces strict bounds (`16 KiB` headers, `256 KiB` body, `10 s` read timeout, `<= 64` batch actions, `<= 30 s` `wait-change`, rejects `Transfer-Encoding`).
  - **Live Framebuffer Tap & Pure-Rust PNG Encoder**: Taps primary-console D-Bus (`Scanout`/`ScanoutMap`/`Update`/`UpdateMap` via safe `FileExt::read_at`) and FastFrame (`SQFF`/`SQSH`) frames, encoding valid 24-bit RGB PNGs (RFC 1950 zlib + RFC 1951 stored deflate + Adler32 + IEEE CRC32) with ROI cropping and `scale=1|2|4`.
  - **12 HTTP/1.1 Endpoints (`docs/automation-api.md`)**: `GET /api/v1/info`, `GET /api/v1/screenshot`, `POST /api/v1/wait-change` (ROI pixel-diff watcher), `POST /api/v1/mouse/{move,click,drag,scroll,rel}`, `POST /api/v1/keyboard/{key,type,release-all}`, and `POST /api/v1/batch` — injecting into `DBusInputState` (`1000 Hz` `usbredir` when ready, D-Bus fallback otherwise).

### Fixed

- **Deterministic `wait-change` Subscription & Rust 1.100 Lint Compliance**: Captured pixel baseline prior to `watch::Sender::subscribe()` in `wait_change`, eliminated a parallel Linux CI test timing race, and fixed Rust 1.100 clippy warnings (`203/203` tests PASS).

### Verified Live Results

- **macOS 14.8.9 Sonoma (SIP ON, zero VM reboot)**: `Selkies 1000Hz HID Composite` (`1D6B:0109`) enumerated natively alongside DS4 + UVC Webcam (`AppleUserHIDEventDriver`, 0 drivers, `ready=true` in `307 ms`); live `mac-dbus` RSI **`16/16` PASS (`448.7 / 1000`)** with **`rel p50 = 47.59 ms` (`-11.35 ms`)**, **`keyup p50 = 47.22 ms` (`-13.5 ms`)**, **`abs p99 = 80.28 ms` (`-13.6 ms`)**, and **`22.94 ms` `audio_max_gap`**. Automation API verified `0600` Unix + `401`/`200`/`400` Bearer TCP auth, `1920x1080` PNG screenshot (`223 ms`), and 9-step Spotlight `batch` + `wait_change` (`20 ms`).
- **Windows 11 (`SQSH` `ivshmem`, zero VM reboot)**: **7/7 PnP nodes `Status = OK`** (`VID_1D6B&PID_0109`), `abs p99 = 29.58 ms` (`2.5 ms` p50→p99 spread), `rel p50 = 23.24 ms` (zero `/dev/uinput`), soak interactive lag `81.27 ms`, plus live Automation API `SQSH` screenshot and 6-step `batch` + `wait_change` verified.

## [1.0.0] - 2026-12-13

First general-availability release of `selkies-qemu` — a pure-Rust (Apache-2.0, zero C-FFI, zero Python runtime) companion sidecar bridging QEMU virtual machines (`BACKEND=dbus`) and Windows FreeRDP 3.x desktops (`BACKEND=rdp`) into [Selkies 2.3.0](https://github.com/selkies-project/selkies).

### Added

- **Pure-Rust QEMU D-Bus & QMP Bridge (`BACKEND=dbus`)**:
  - Custom async Tokio D-Bus wire codec (`src/dbus/wire.rs`) with `EXTERNAL` + `DBUS_COOKIE_SHA1` cross-container keyring auth (`G_DBUS_COOKIE_SHA1_KEYRING_DIR`), `NEGOTIATE_UNIX_FD` (`SCM_RIGHTS`), and zero-allocation encoding.
  - Zero-copy Wayland Smithay pipeline (`DBUS_DISPLAY_SERVER=wayland`, default, zero `Xvfb`): direct `ScanoutMap` (`Unix.Map` `memfd`) via 2-slot `ScanoutMapPool` and multi-plane `ScanoutDMABUF2` (`zwp_linux_dmabuf_v1`), with inline `Scanout`/`Update` fallback and `ScanoutMap` coalescing.
  - Fair `tokio::select!` Wayland seat input routing (`wl_seat` raw Linux evdev keycodes, `HidKeyPacer` burst credit, `ReleaseAll` on disconnect, `CursorDefine` hardware cursor plane, `UIInfo.Apply` dynamic resize, `org.qemu.Display1.MultiTouch`, and `org.qemu.Display1.Clipboard` via `qemu-vdagent`).
  - Dual audio ingestion (`QEMU_AUDIO_MODE=auto`): native `org.qemu.Display1.Audio` (`-audiodev dbus`) with automatic fallback to `/run/shm/audio.sock` (4-byte frame-aligned 48 kHz s16le stereo PCM via drop-oldest ring into PulseAudio `sq_audio.monitor`), plus `AudioInListener` microphone uplink and periodic audio telemetry.
  - Native dual-monitor support (`ENABLE_SECOND_SCREEN=1`) bridging a second Wayland `wl_output` to `/org/qemu/Display1/Console_1` with automatic retry/recovery.
  - Per-VM `/dev/uinput` virtual gamepad (`ENABLE_GAMEPAD=1`, `xbox360` and `windows-joystick` profiles, 1–4 slots) and raw relative pointer (`ENABLE_RAW_POINTER=1`) hotplug via QMP `virtio-input-host-pci`.
- **FastFrame 120 Hz Guest Capture (`FASTFRAME_LISTEN` / `FASTFRAME_SHM_PATH`)**:
  - `SQFF` v1 TCP protocol (LZ4 dirty tiles, bidirectional clipboard text + PNG, dynamic resize, 48 kHz stereo PCM audio) and zero-copy `SQSH` v1 `ivshmem-plain` double-buffered capture (`250 µs` adaptive hot polling, partial dirty-rect `damage_buffer`, idle keepalive).
  - Automatic P0-1 UAC / secure-desktop / BIOS fallback back to QEMU `-display dbus` when the guest capture surface pauses or disconnects.
  - Optional Windows 10/11 DXGI VDD capture agent (`guests/windows/selkies-win-capture/`) and macOS 14/15 `CGVirtualDisplay` + ScreenCaptureKit + CoreAudio HAL (`guests/macos/`) are maintained on the [`wip/guest-agents`](https://github.com/anvilsong/selkies-qemu/tree/wip/guest-agents/guests) branch so `main` stays strictly host-side pure Rust.
- **Pure-Rust SPICE `usbredir` Virtual USB Engine (`USBREDIR_SOCKET`, zero `unsafe`)**:
  - Zero-driver virtual USB devices attached directly to QEMU `xhci.0` (`nec-usb-xhci` / `qemu-xhci`), verified on macOS with SIP enabled:
    - Sony DualShock 4 v2 gamepad (`054C:09CC`) with `0x05` motor/lightbar rumble JSON output (`USBREDIR_RUMBLE_SOCKET`).
    - 7-byte HID relative mouse (`EV_REL`).
    - UVC 1.0/1.1/1.5 MJPEG webcam (`640x480` / `1280x720` @ 30 fps) with 26B/34B/48B `VS_PROBE`/`VS_COMMIT` negotiation and `0xFF 0xFE` COM-segment `16 KiB` bulk padding for macOS `AVFoundation` decoding.
- **Windows / FreeRDP 3.x Sidecar (`BACKEND=rdp`)**:
  - Supervised `xfreerdp3` (on XLibre `Xvfb` `SELKIES-FRAMEBUFFER`, default) and opt-in `wlfreerdp3` with `/from-stdin` password piping (zero credentials in `argv`), `rdpsnd latency:30`, `rfx`/`avc444`/`progressive`/`avc420`, bidirectional `CLIPRDR`, `/drive:Selkies` confined file transfer, `/dvc:rdpecam` (`selkies_v4l2_interposer.so`), and `/printer:Selkies` CUPS PDF spool.
  - Pure-Rust X11 RANDR root-resize watcher (`src/x11_resize.rs`) for seamless dynamic browser resize and HiDPI scaling.
- **Deployment, Security & CI/CD**:
  - Fail-closed defaults across all optional guest capabilities, Basic auth hardening (`SELKIES_MASTER_TOKEN=""`), and WebRTC UDP/NAT/STUN/TURN deployment documentation.
  - GitHub Container Registry (`ghcr.io/anvilsong/selkies-qemu`) release workflow (`.github/workflows/release.yml`) with `cargo fmt`/`clippy`/`test` gate (`178/178` Rust unit tests), `linux/amd64` multi-tag image publishing (`:1.0.0`, `:1.0`, `:latest`), BuildKit SBOM, and SLSA provenance attestations.

### Fixed

- **58× Audio-Gap Endurance Improvement (`src/gamepad.rs`)**: Classified non-retryable QEMU `/dev/input/event*` open errors in `is_non_retryable_uinput_error`, eliminating the 5-second `sq-relmouse` QMP retry storm and cutting 30-minute soak `audio_max_gap` from `2388.7 ms` to `40.8 ms`.
- **macOS `usbredir` Spec Compliance (`src/usbredir.rs`)**: Fixed 6 macOS xHCI/HID/UVC protocol edge cases (including 34-byte UVC 1.1 `VS_PROBE` STALLs and short Bulk IN packet drops) so all 3 virtual USB devices enumerate and stream cleanly on macOS with SIP enabled.
- **Audio-Safe QMP Pump & `pacat` Stderr Deadlock**: Added synchronous `in-flight=1` QMP refresh pacing with BQL breathing gap + activity gate and non-blocking `pacat` stderr draining.

### Verified Performance Highlights

- **`win-dbus` (`SQSH` zero-copy `ivshmem` 120 Hz)**: `572.9 / 1000` (`16/16` hard gates PASS), `53.6–54.4` unique FPS (`97–98.5%` of Stock Linux Selkies `55.2 FPS` CPU floor), `19.9 ms` 250 Hz mouse tracking (beating Stock Linux Wayland `20.3 ms`), `22.8 ms` keydown, `SSIM 0.9998`, `0 KiB` RSS leak, `40.8 ms` 30-min soak `audio_max_gap`.
- **`mac-dbus` (macOS 14, SIP ON)**: First-ever `16/16` GREEN (`452.5 / 1000`) with `wip/guest-agents` loopback-TCP `SelkiesAudio.driver` (`15.2–22.7 ms` `audio_max_gap` — `219×` better than stock QEMU `usb-audio` `4992 ms` — and `12.7 ms` A/V sync) plus 3/3 zero-driver `usbredir` devices (DS4 v2 + rumble, HID relative mouse, `720p30` UVC 1.1 webcam).
- **`win-rdp` (`xfreerdp3` + X11 RANDR HiDPI)**: `372.5 / 1000` (`16/16` PASS).
