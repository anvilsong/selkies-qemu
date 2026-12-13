# Changelog

All notable changes to `selkies-qemu` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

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
