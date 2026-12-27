# Changelog

All notable changes to `selkies-qemu` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/SemanticVersioning).

## [1.10.1] - 2026-12-26

**12-Commit Upstream Sync (`5c443e7b89`) & Live-Verified Zero-Install `SQC1` Bootstrap/Clipboard Fixes** — backports `@ehfd`'s full 12-commit `crates/selkies-qemu` hardening batch (`442466ddfe..5c443e7b89`) and fixes all 4 zero-agent bootstrap & `SQC1` clipboard bugs uncovered during live macOS 14.8.9 & Windows 11 Pro KVM E2E (`427/427` Rust tests, `0` clippy warnings, zero new crates).

### Fixed

- **Zero-Install `SQC1` Bootstrap & Live Bidirectional Clipboard (`src/dbus/serial.rs`, `src/automation.rs`, `src/dbus/display.rs`, `src/main.rs`, `src/ui_proxy.rs`)**:
  - **Chicken-and-egg `bootstrap` paste bug**: Always passes `paste: false` and `key_delay_ms = 20` (`hold_ms = 15`) during serial bootstrap so `QEMU_DBUS_CLIPBOARD=1` without `vdagent` never pastes an empty clipboard into `Win+R` or drops characters on `usb-kbd`.
  - **Windows `COM1`/`COM2` auto-discovery & CLR `PreserveSig`**: Windows Stage-1 (`257 <= 259 B`) now probes `[IO.Ports.SerialPort]::GetPortNames()` (`COM1`, `COM2`, etc.) automatically for `dockurr/windows` compatibility, and sets `SetImplementationFlags('PreserveSig')` on `GetClipboardSequenceNumber` so guest→host polling fires reliably with zero `csc.exe` / `.cs` / `.dll` temp files.
  - **macOS & Linux 2-stage bootstrap + BSD `stty` fix**: Converted macOS (`141 B` Stage-1 probing `/dev/cu.serial*(N)`) and Linux (`124 B` Stage-1) to 2-stage serial delivery; runs `exec<$d>$d 2>&1` BEFORE `stty 115200 raw -echo clocal` so BSD does not reset termios on FD close (proving 10/10 exact 2,000-char unpaced `exec` and restoring full `64 KiB` UTF-8 + `256 KiB` PNG H→G on macOS); base64-encodes JXA scripts (verified by `/bin/zsh -n` in unit tests) and launches `Terminal.app` deterministically via Finder (`Cmd+Option+Space` → `Cmd+Shift+U` → `Terminal` → `Cmd+O`).
  - **`bridge_ready` / `__SQ_BYE__` gate & `:9090` wiring**: Gates all host→guest `SQC1` / `__SQ_CLIP_ON__` writes on `bridge_ready` (zero serial bytes before `__SQ_READY__` or after `__SQ_BYE__`), scopes `clipboard_sync` to its WS write lease, auto-sends `__SQ_CLIP_ON__` on `__SQ_READY__`, and wires `:9090` `POST`/`GET /api/v1/clipboard` bidirectionally into `SQC1` — live-verified on macOS 14.8.9 (`"Hello 日本語 🚀\nLine 2"`, `A→B→A`, zero temp files, `HIDIdleTime < 30 s`, zero post-`__SQ_BYE__` TX).

### Changed

- **Upstream `selkies-project/selkies` Sync Through `5c443e7b89` (`src/types.rs`, `src/wayland/{surface,mod}.rs`, `src/dbus/{vdagent,audio}.rs`, `src/selkies.rs`, `UPSTREAM_SYNC.toml`)**:
  - Backported `442466ddfe` (exact 32-bit Pixman channel codes & 8-order swizzling), `aa45fc8939` (bottom-up partial damage tests), `413d0f37c5` (`AsyncFd(READABLE | WRITABLE)` pausing frame drains cleanly during compositor backpressure), `e99b2578e2` (log-once GPU DMA-BUF refusal reasons).
  - Backported `fbe46bc864` & `b056af8e69` (draining host clipboard before each 64 KiB `vdagent` upload chunk so copy/paste never stalls behind uploads + `SECONDARY` selection backpressure with clipboard off), `077c2dae86` (preserving last guest copy across resets & ignoring stale replies), `dfd0c1dc82` (`pacat` stderr failure diagnostics), and `5c443e7b89` (`SELKIES_MIDI_ENABLED=false|locked`).
  - Advanced `UPSTREAM_SYNC.toml` watermark to `5c443e7b89` (`0` un-triaged commits).

## [1.10.0] - 2026-12-26

**Zero-Agent RSI Breakthroughs (Aspect-Safe Fixed-Mode Viewport, In-Band `SQC1` Zero-Install Clipboard, Zero-Bootstrap `Paste Text`, Adaptive Frame Pacing & Viewer-Gated Anti-Sleep Keepalive), QEMU Edge-Case Hardening & Graduated `selkies-mac-agent`** — closes the remaining zero-guest-install UX gaps with **zero new Rust crates** and **zero VM hardware / `loadvm` breakage** (`423/423` Rust tests, `21/21` MCP, `8/8` sync, `0` clippy warnings, live-verified on macOS 14.8.9 KVM).

### Added

- **Host-Only Fixed-Mode Resize & Aspect-Safe Letterbox Viewport (`src/wayland/surface.rs`, `src/wayland/mod.rs`)**:
  - Tracks per-console `FixedModeTracker` with a `3.5 s` grace window (strictly above the `1.5 s` Windows `viogpudo` nudge delay): when a guest ignores `SetUIInfo` (UEFI GOP macOS 14 / Windows `BasicDisplay.sys`), switches `wp_viewport` from anisotropic stretching to exact aspect-preserving letterboxing, clamps pointer mapping within `±1 px`, suppresses redundant `SetUIInfo` emits, re-arms on snapped partial resizes, and clears immediately if the guest later resizes (Linux `virtio-vga` untouched).
- **In-Band Zero-Install Bidirectional Clipboard (`SQC1`) over Existing Serial (`src/dbus/serial.rs`, `src/dbus/display.rs`, `src/ui_proxy.rs`, `src/main.rs`, `ui/drawer.js`, `ui/drawer.css`)**:
  - Multiplexes `SQC1 T/P/R` clipboard frames (`<= 64 KiB` UTF-8, `<= 256 KiB` magic-verified PNG) in-band on the existing ISA serial port (zero 2nd serial device — preserves `loadvm` on all existing checkpoints/goldens), with cross-cleared SHA-1 echo suppression (`A→B→A` safe), byte-exact `exec` demuxing, per-session `Clipboard Sync` + `Guest → Host` UI controls, and auto-teardown on lease release.
  - Zero-disk guest Stage-2 scripts: Windows PowerShell 5.1 gates polling on in-memory `Reflection.Emit` `GetClipboardSequenceNumber` (zero `Add-Type` / zero `csc.exe`, `60 s` `WriteTimeout`, `3×20 ms` retry); macOS runs a 4 Hz JXA `NSPasteboard` `zsh` `coproc` with `zsh` as sole tty writer and `LANG=en_US.UTF-8 /usr/bin/pbcopy` for CJK/emoji fidelity.
- **Zero-Bootstrap `POST /sq/vm/paste-type` & `Paste Text` `<dialog>` (`src/ui_proxy.rs`, `ui/drawer.js`, `ui/drawer.css`)**:
  - Explicit click-only modal (`<= 1024 B`, never wired to `Ctrl/Cmd+V`) for UEFI / login / lock screens: rejects non-ASCII/control bytes with `400` (never drops silently), enforces Basic/Bearer write-role + `Origin` + `X-Selkies-CSRF: 1`, single-flight `409 Conflict`, RAII `ReleaseAll` on drop, and lossless `12 ms` `usb-kbd` typing.
- **Adaptive Zero-Agent Breathing Gap & Viewer-Gated `IDLE_KEEPALIVE_SECS` (`src/config.rs`, `src/dbus/display.rs`, `docs/automation-api.md`)**:
  - `AdaptiveBreathingGap` steps `QEMU_REFRESH_PUMP=auto` down from `60 ms` toward `16 ms` under sustained `< 12 ms` BQL latency with instant backoff `> 20 ms` (plus `QEMU_REFRESH_BREATHING_ADAPTIVE=0` kill switch), verified with zero `usb-audio` underruns.
  - Opt-in `IDLE_KEEPALIVE_SECS` (`0` = off; `30..=3600 s`) emits a benign `1 px` round-trip **only while a viewer is connected** to prevent display sleep freezes without keeping unattended desktops awake.
- **Graduated Lean `guests/macos/selkies-mac-agent` (`guests/macos/**`, `.github/workflows/ci.yml`, `README.md`)**:
  - Graduated the optional `MPL-2.0` macOS clipboard & display-resize agent onto `main` (universal `x86_64 + arm64` build, `13/13` `--self-test` pass, CI `shellcheck` wired).

### Fixed

- **Pre-Emptive QEMU Edge-Case Hardening (`src/wayland/{surface,mod}.rs`, `src/dbus/vdagent.rs`, `src/automation.rs`, `UPSTREAM_SYNC.toml`)**:
  - Added bounds-checked 24-bit `PIXMAN_R8G8B8`/`PIXMAN_B8G8R8` and 16-bit `PIXMAN_R5G6B5` scanout conversion.
  - Cleared stale guest-owned `vdagent` clipboard selections on EOF/reconnect and masked clipboard caps when clipboard is disabled so SPICE uploads work standalone.
  - Made Wayland `conn.flush()` non-blocking (`WouldBlock` deferred) to prevent compositor stalls from wedging shutdown.
  - Raised `:9090` `Action::Type` default pacing to `12 ms` hold + `12 ms` gap (`~41.7 chars/sec`, optional `hold_ms`) so synthetic bursts stay lossless against QEMU's 16-slot `usb-kbd` FIFO on macOS `xhci`.
  - Triaged upstream `887f0fc0bb` (`0` un-triaged commits).

## [1.9.2] - 2026-12-26

**Zero-Agent Guest OS Auto-Detection for Shell Options & Full-Viewport Drawer Expand Toggle** — detects the running guest OS automatically via QMP hardware/block fingerprinting so the Shell dropdown shows only that OS's shells, and replaces `"↗ Open in New Tab"` across Shell, Files, and Checkpoints with a full-viewport (`100dvh`) Expand/Restore toggle — with **zero new Rust crates**.

### Added

- **Zero-Agent Running Guest OS Detection (`src/config.rs`, `src/qmp.rs`, `src/ui_proxy.rs`)**:
  - Added `QmpClient::qom_list()` and cached `detect_guest_os()` exposed as `"detected_os": "windows" | "macos" | "linux" | "unknown"` in `GET /sq/meta`.
  - Detection priority: explicit `GUEST_OS` env override → `BACKEND=rdp` (`"windows"`) → `SharedQmp` hardware & block fingerprint (`applesmc` / `macos`/`opencore` → `"macos"`, vCPU Hyper-V `hv-*` / `windows`/`win11` → `"windows"`, `/machine` `kernel` / Linux disk images → `"linux"`, fallback `"unknown"`).

### Changed

- **OS-Filtered Shell Options (`ui/drawer.js`)**:
  - Replaced the static cross-OS dropdown with an OS-aware target shell selector showing only the running guest's shells (`PowerShell` / `Command Prompt` on Windows `COM1`, `zsh` / `sh` / `bash` on macOS `cu.serial1`, `bash` / `sh` / `zsh` on Linux `ttyS0`, with a safe cross-OS fallback when `unknown`).
- **Full-Viewport Expand/Restore Toggle (`ui/drawer.js`, `ui/drawer.css`)**:
  - Replaced `"↗ Open in New Tab"` across Shell, Files, and Checkpoints with a synchronized accessible **`⤢ Expand` / `⤡ Restore`** (`aria-pressed`) toggle expanding `.sq-drawer` smoothly to `100dvh`, hiding/guarding the resize handle while expanded, restoring the saved drawer height on collapse, and returning focus to the terminal in Shell.

## [1.9.1] - 2026-12-26

**`MPL-2.0` License Alignment, Dynamic `Mouse.IsAbsolute` Tracking, ACPI Power & Hard Reset UI Controls (`SharedQmp`), Windows `1.5 s` Resize Nudge & Upstream Sync (`64ea7cab71`)** — aligns licensing with upstream `selkies-project/selkies` (`MPL-2.0`), fixes macOS USB tablet hot-plug mouse desync via live `PropertiesChanged`, wires confirmation-guarded ACPI Power and Hard Reset controls into the `:8080` drawer backed by single-client-safe `SharedQmp`, adds Windows `viogpudo` resize nudging and extension-preserving `vdagent` filename truncation, and syncs upstream tracking through `64ea7cab71` — with **zero new Rust crates**.

### Added

- **ACPI Power & Hard Reset UI Controls (`src/ui_proxy.rs`, `src/qmp.rs`, `src/main.rs`, `ui/drawer.js`, `ui/drawer.css`)**:
  - Added `POST /sq/vm/powerdown` (`system_powerdown`) and `POST /sq/vm/reset` (`system_reset`) plus `"power_controls_available"` in `GET /sq/meta`, protected by the same fail-closed Basic/Bearer write-role, same-origin `Origin`, and `X-Selkies-CSRF: 1` guards as `POST /sq/vm/cad`.
  - Added `SharedQmp` (`src/qmp.rs`) shared across `dbus/display.rs`, `checkpoints.rs`, and `ui_proxy.rs` so live power/reset requests never contend on QEMU's single-client `-qmp unix:...,server=on,wait=off` socket (verified live on QEMU 11.1.4: `1.6 ms` powerdown, `8.9 ms` reset).
  - Added accessible **Power** and **Reset** buttons next to **Ctrl+Alt+Del** in the `:8080` drawer header gated behind a native `<dialog>` confirmation modal (`Cancel` focused by default).
- **Dynamic `Mouse.IsAbsolute` Tracking (`src/dbus/display.rs`)**:
  - Parses incoming `org.freedesktop.DBus.Properties.PropertiesChanged` signals on `org.qemu.Display1.Mouse` (`IsAbsolute`) at runtime, flipping live between `RelMotion` and `SetAbsPosition` (and auto `pointer_to_touch`) without restarting `selkies-qemu` — visually E2E verified on macOS 14.8.9 Sonoma (boot `false → true` in `3.89 s`, 2 smooth window drags, `32.8 chars/sec` 64-char typing, `32.9/sec` 32-char Backspace).
- **Windows `viogpudo` `1.5 s` Delayed Resize Nudge (`src/dbus/display.rs`, `README.md`)**:
  - Schedules one per-console debounced follow-up `SetUIInfo`/`UIInfo.Apply` `1.5 s` after the last resize with `width_mm + 1` (`0 → 1`) so QEMU's `dpy_set_ui_info` never deduplicates it, addressing Windows `viogpudo` aspect-ratio swap latching; documented `vgpusrv.exe -i` + `viogpuap.exe` and `SELKIES_MAC_CMD_AS_CTRL=false`.
- **Android / ACPI Key Aliases (`src/automation.rs`)**:
  - Added `:9090` key aliases (`power`, `android_menu`/`app_menu`, `sleep`, `wakeup`/`wake`, `back`/`android_back`, `homepage`/`android_home`) matching `src/keymap.rs`.

### Changed

- **Relicensed to `MPL-2.0` (`LICENSE`, `Cargo.toml`, `Dockerfile`, `Dockerfile.ocr`, `README.md`, `CONTRIBUTING.md`, SPDX headers)**:
  - Switched `selkies-qemu` from `Apache-2.0` to **Mozilla Public License 2.0** (`MPL-2.0`), matching upstream `selkies-project/selkies`.
- **Extension-Preserving `vdagent` Filename Truncation (`src/dbus/vdagent.rs`, `UPSTREAM_SYNC.toml`)**:
  - Backported `d67bef6074`: truncates SPICE `vdagent` upload filenames `> 200` bytes on valid UTF-8 boundaries while preserving extensions (including `.tar.*` compounds) so Windows `Desktop` paths stay under `MAX_PATH` (`260` chars).
  - Audited monorepo-only commits `30ede96037`, `de22fb2b07`, `60e1bc42ac`, `977d918126`, and `64ea7cab71`; advanced `UPSTREAM_SYNC.toml` to `64ea7cab71` (`0` un-triaged commits).

### Fixed

- **`:8080` Proxy Keep-Alive & `HEAD` Handling (`src/ui_proxy.rs`)**:
  - Forced `Connection: close` on non-upgrade HTTP passthrough responses and added `HEAD` support for `/sq` assets and `/sq/meta`.
- **Idle Audio Log Noise (`src/dbus/audio.rs`)**:
  - Downgraded pure idle `mic_overruns`-only deltas from `WARN` to `DEBUG` while keeping real playback drops and mic underruns at `WARN`.

## [1.9.0] - 2026-12-26

**Native MultiTouch Automation (`POST /api/v1/touch`), Cursor-Free `POINTER_TO_TOUCH`, Proactive `hv-passthrough` Pre-Flight, `QGA_SOCKET` Post-Restore Clock Sync, Bidirectional BMP/`CF_DIB` Clipboard & Node 24 Actions** — adds full multi-finger touch gesture automation (`tap`, `swipe`, `pinch`, `sequence`) and cursor-free `POINTER_TO_TOUCH` over `org.qemu.Display1.MultiTouch`, proactive QOM `hv-passthrough` checkpoint pre-flight detection, automatic post-restore guest clock sync via `QGA_SOCKET`, hardened pure-Rust BMP / Windows `CF_DIB` → PNG clipboard transcoding, and Node 24-native GitHub Actions workflows — with **zero new Rust crates**.

### Added

- **Native MultiTouch Automation & Cursor-Free `POINTER_TO_TOUCH` (`src/automation.rs`, `src/dbus/display.rs`, `src/config.rs`, `docs/automation-api.md`)**:
  - Added `POST /api/v1/touch` supporting `tap`, `swipe`, 2-finger `pinch` (zoom/rotate), and multi-finger `sequence` gestures, plus `BatchAction::Touch` in `POST /api/v1/batch`, and exposed `multitouch_enabled` / `multitouch_max_slots` in `GET /api/v1/capabilities`.
  - Added opt-in `POINTER_TO_TOUCH` routing mouse clicks/drags onto `org.qemu.Display1.MultiTouch` (`-device virtio-multitouch-pci`) for cursor-free touchscreen guests with zero `usb-tablet` attached.
  - Enforced pre-flight validation of finite coordinates, probed `max_slots` (`<= 10`), and cumulative `sequence` delay budget (`<= 30 s`), RAII `InputReleaseGuard` + `release_dbus_touches()` slot cleanup on error/timeout/disconnect, and `TouchKind::End` display refresh wake.
  - Visually E2E verified on QEMU 11.1.4 KVM (`virtio-multitouch-pci`, `multitouch_max_slots=10`, tap, swipe, 2-finger pinch zoom, 3-finger sequence, cursor-free `pointer_to_touch`, and `400` negative bounds).
- **Proactive `hv-passthrough` Checkpoints Pre-Flight Detection (`src/qmp.rs`, `src/checkpoints.rs`)**:
  - Added `QmpClient::query_cpus_fast()` and `QmpClient::qom_get(path, property)` and wired `CheckpointManager::discover_capabilities()` to probe the first vCPU's `hv-passthrough` QOM property before save is attempted, surfacing an actionable `hv_passthrough_cpu` blocker (`hv_relaxed,hv_vapic,hv_spinlocks=0x1fff`) while failing open cleanly on non-Hyper-V/macOS/Linux VMs.
- **Post-Restore Guest Clock Sync via `QGA_SOCKET` (`src/qga.rs`, `src/config.rs`, `src/checkpoints.rs`, `src/main.rs`)**:
  - Added pure-Rust `#![forbid(unsafe_code)]` `qga::sync_guest_clock()` implementing `0xFF` sentinel + `guest-sync-delimited` + `guest-set-time` (host UTC epoch nanoseconds) with a strict `3 s` overall deadline and `64 KiB` pre-sentinel/line anti-OOM caps.
  - Runs outside the checkpoint state mutex after `snapshot-load`, setting `clock_sync: "synced"` on success or non-fatal `clock_sync: "qga_failed"` + `warning` on error (preserving `"unverified"` when `QGA_SOCKET` is unset).
- **Bidirectional BMP / Windows `CF_DIB` → PNG Clipboard Bridge (`src/dbus/vdagent.rs`, `src/wayland/surface.rs`)**:
  - Added hardened pure-Rust `bmp_or_dib_to_png()` (supporting 14-byte `BM` files, headerless Windows `CF_DIB` V1–V5, 24-bit BGR, 32-bit BGRA/BGRX, `BI_BITFIELDS`, bottom-up/top-down rows, and opaque `BGRX` detection) with strict pre-allocation `8192` dimension, `16_777_216` pixel, and `16 MiB` PNG output caps.
  - Wired Guest → Host `VD_AGENT_CLIPBOARD_IMAGE_BMP` and Host → Guest Wayland `image/bmp` fallback transcoding cleanly into `ClipboardEvent::GrabPng`.

### Changed

- **Node 24-Native GitHub Actions Workflows (`.github/workflows/{ci,release,upstream-watch}.yml`)**:
  - Upgraded all 7 workflow actions to verified Node 24-native majors (`actions/checkout@v7`, `actions/upload-artifact@v7`, `actions/download-artifact@v8`, `docker/setup-buildx-action@v4`, `docker/login-action@v4`, `docker/metadata-action@v6`, `docker/build-push-action@v7`), eliminating Node 20 deprecation warnings.

## [1.8.0] - 2026-12-26

**Humanized HID Kinematics, Phase 2 Multi-OS Checkpoints Hardening, 20/20 Red-Team Closure & Upstream Sync (`254c49c0ea`)** — adds an opt-in pure-Rust humanized mouse/keyboard input engine (`AUTOMATION_INPUT_STYLE=deterministic|human` + per-request `"humanize"` across `:9090` and 39-tool MCP), hardens live `qcow2` Time Machine checkpoints for Windows 11 Pro and macOS 14.8.9 on QEMU 11.1.4 (with `scripts/prepare-checkpoint-qcow2.sh`), closes all **20/20** pre-release red-team findings (1 P0, 3 P1, 12 P2, 4 P3), and syncs upstream `selkies-project/selkies` improvements through `254c49c0ea` — with **zero new Rust crates**.

### Added

- **Opt-In Humanized Mouse & Keyboard Kinematics (`src/human_input.rs`, `src/automation.rs`, `src/automation_plan.rs`, `src/config.rs`)**:
  - Configurable globally via `AUTOMATION_INPUT_STYLE=deterministic|human` (default `deterministic`, advertised as `"input_style"` in `GET /api/v1/capabilities`) and overridable per request via `"humanize": true | false` across `/api/v1/mouse/*`, `/api/v1/keyboard/*`, `/api/v1/batch`, and `/api/v1/plan`.
  - Pure-Rust deterministic-seedable kinematics engine featuring curved cubic-Bezier pointer paths, Fitts's-law pacing, minimum-jerk easing, subtle overshoot/settle with exact target landing, chunked multi-notch scroll cadence, and realistic key dwell, modifier lead/trail, and typing rhythm.
- **39-Tool MCP Server (`tools/automation-mcp/{client.py,selkies_mcp.py}`)**:
  - Exposed 7 direct HID tools (`desktop_mouse_move`, `desktop_mouse_click`, `desktop_mouse_drag`, `desktop_mouse_scroll`, `desktop_key`, `desktop_type`, `desktop_batch`) with optional `humanize` forwarding (omitted when unset for backwards compatibility) and bumped MCP server version to `1.8.0`.
- **Offline `qcow2` Checkpoint Preparation Helper (`scripts/prepare-checkpoint-qcow2.sh`)**:
  - Safely wraps `raw` OS disks in a `qcow2` overlay (`--wrap-raw`) and converts writable `raw` OVMF `pflash1` NVRAM images to `qcow2` (`--convert-pflash`) with atomic `mktemp` (`0600`) + `mv -n`, dangling-symlink rejection, leading-`-` option-injection protection, JSON format parsing (`python3`/`jq`), and fail-closed in-use checks (`--force-no-lsof` override).

### Changed

- **Upstream `selkies-project/selkies` Sync Through `254c49c0ea` (`UPSTREAM_SYNC.toml`, `src/selkies.rs`, `src/dbus/vdagent.rs`, `src/dbus/chardev.rs`)**:
  - Backported `b55cd1fccd`: sets `SELKIES_CLIPBOARD_CRLF=true` as an overridable default in `src/selkies.rs`.
  - Selectively backported SPICE `vdagent` improvements from `e36ff2f26e`: guest CRLF/LF line-end adaptation (`VD_AGENT_CAP_GUEST_LINEEND_{LF,CRLF}`), BMP/TIFF/JPEG image clipboard format parity & magic validation alongside PNG, `128 KiB` per-type anti-OOM control-message ceiling + invalid-port/protocol rejection, 1-byte `VD_AGENT_CLIPBOARD_RELEASE` / 4-byte `ANNOUNCE_CAPABILITIES` compatibility, and `com.redhat.spice.0` D-Bus chardev matching helpers.
  - Audited monorepo-only commits `523e0977ba` and `254c49c0ea` and advanced `UPSTREAM_SYNC.toml` watermark to `254c49c0ea`.

### Fixed & Security

- **Phase 2 Checkpoints Empirical QEMU 11.1.4 Hardening (`src/checkpoints.rs`, `docs/automation-api.md`)**:
  - Fixed Q35 `pflash1` detection to match **basename only** (`nvram`/`NVRAM`/`.vars`/`OVMF_VARS`) so OS disks under paths like `/srv/nvram-lab/os.raw` are never misclassified as `pflash`; removed the `pflash` `vmstate` fallback (now emits explicit `no_qcow2_os_disk` blocker) and removed the unused `query-named-block-nodes` QMP call.
  - Added actionable Hyper-V CPU flag guidance (`hv_relaxed,hv_vapic,hv_spinlocks=0x1fff`) when QEMU `snapshot-save` rejects stock `dockurr/windows` `hv_passthrough`.
  - Live-verified 3-cycle multi-generation save/restore/pin/stale-gen/delete E2E on both **Windows 11 Pro** and **macOS 14.8.9** under QEMU 11.1.4.
- **Pre-Release Red-Team Hardening (20/20 Findings Closed)**:
  - **Input DoS & Stuck-Key Prevention (`src/human_input.rs`, `src/automation.rs`, `src/automation_plan.rs`)**: Bounded scroll `dx`/`dy` to `-100..=100` (`400 Bad Request` + overflow-safe `MAX_HUMAN_SCROLL_TICKS=100`), capped non-paste humanized `type` at `256` chars, added a `30 s` timeout guard on single/batch input, added RAII `InputReleaseGuard` + `release_all_bounded` on timed-out/cancelled actions, sanitized `NaN`/`Inf` coordinates, fixed `HumanRng::range_u64(0, u64::MAX)` overflow and move-duration distribution, and respected explicit `hold_ms` on humanized keys.
  - **MCP Strict Schema & Type Enforcement (`tools/automation-mcp/{client.py,selkies_mcp.py}`)**: Added `_require_int` (rejecting Python `bool`-as-`int`) and server-aligned bounds across all HID methods/tools, and enforced `additionalProperties: False` across all 39 MCP tools so typos (e.g. `"humanized": true`) fail closed.
  - **Upstream Sync Hardening (`scripts/upstream_sync.py`)**: Added `Link: rel="next"` pagination + explicit truncation warnings (`ahead_by > 250` / `per_page=100`), `tempfile.NamedTemporaryFile` + `fsync` + `os.replace` in `save_config`, `upstream_repo` format validation, Compare API ancestry/non-regression validation in `advance`, and SemVer 2.0.0 pre-release precedence (`2.4.0 > 2.4.0-rc.1`).

## [1.7.3] - 2026-12-25

**Selkies 2.3.1 Upgrade, Upstream QEMU Backports & Automated Upstream Tracker** — upgrades the embedded Selkies runtime to **2.3.1** (SHA-256 verified for `linux/amd64` + `linux/arm64`), backports multi-stream guest audio, Wayland physical DPI & QEMU 11.2 refresh-rate propagation, browser IME/media-player isolation, and adds automated daily upstream tracking against `selkies-project/selkies` — with **zero new Rust crates**. (`380/380` Rust tests + `19/19` MCP tests + `4/4` upstream-sync tests passing on Linux `rust:1-trixie`, `0` clippy warnings on both default and `--features automation-ocr`.)

### Added

- **Automated Upstream Sync Tracker (`UPSTREAM_SYNC.toml`, `scripts/upstream_sync.py`, `scripts/upstream-sync.sh`, `.github/workflows/upstream-watch.yml`)**:
  - Tracks both upstream `selkies-project/selkies` releases and commits touching `crates/selkies-qemu/**` or `crates/selkies/src/commands/qemu.rs` with zero external dependencies, local path mapping, filtered unified diffs, and a daily GitHub Actions workflow maintaining a single rolling `upstream-sync` issue that auto-closes when synced.
- **Wayland Physical DPI & QEMU 11.2 Refresh-Rate Propagation (`src/types.rs`, `src/wayland/surface.rs`, `src/dbus/display.rs`)**:
  - Backported upstream `71198f4765`: tracks `wl_output` scale, physical dimensions (`width_mm`/`height_mm`, `50..=600` DPI sanity gate), and refresh rate (`refresh_mhz`); probes `org.qemu.Display1.UIInfo` via `Introspectable` to invoke `UIInfo.Apply` on QEMU 11.2+ with automatic fallback to `Console.SetUIInfo` on QEMU `<= 11.1`.
- **QMP Reset & Powerdown Helpers (`src/qmp.rs`)**:
  - Added `QmpClient::system_reset()` and `QmpClient::system_powerdown()` helpers with unit tests.

### Changed

- **Selkies 2.3.1 Runtime Upgrade (`Dockerfile`, `Dockerfile.ocr`, `README.md`)**:
  - Bumped pinned official glibc bundles from `2.3.0` to **`2.3.1`** (bringing in starved-bandwidth WebSocket audio/video interleaving `#776` and improved congestion control).
- **Guest IME, Media Player & Standalone VM Controls Isolation (`src/selkies.rs`)**:
  - Backported upstream `0263f7100b`, `756e131e9f`, and `185223c146`: sets `SELKIES_KEYBOARD_KEYS_ONLY=true|locked` on D-Bus sessions (keeping browser IME out of the guest), `SELKIES_MEDIA_PLAYER=false` (hiding host media players), and `SELKIES_VM_CONTROLS=false` (standalone sidecar uses `:8080` drawer `POST /sq/vm/cad`).

### Fixed

- **Multi-Stream Guest Audio (`src/dbus/audio.rs`)**:
  - Backported upstream `31c851fb5f`: keyed `AudioOutStreams` (`MAX_AUDIO_STREAMS=16`) by QEMU `AudioOutListener` stream `id` so simultaneous guest playback streams each get their own queue and `pacat` sink (mixed by PulseAudio) while preserving the eagerly-primed primary stream's 3-state safe-Rust ASRC and `/run/shm/audio.sock` fallback; added `AudioInStreams` mic handoff and frame-aligned `PcmFormat::silence()` (`0x80` midpoint for `u8`, `0x00` for signed/float).

## [1.7.2] - 2026-12-25

**Full-Stack Security Hardening Release** — closes all **32/32 findings** (1 P0 Critical, 11 P1 High, 15 P2 Medium, 5 P3 Low) from an end-to-end defensive red-team audit covering the `:8080` UI proxy, 100 GB+ file transfer API, QMP checkpoints, D-Bus serial console, `:9090` automation API, MCP client, and core QEMU/Wayland/USBRedir/FreeRDP bridges — with **zero new Rust crates**. (`372/372` Rust tests + `19/19` MCP tests passing on Linux `rust:1-trixie`, `0` clippy warnings on both default and `--features automation-ocr`.)

### Security

- **`:8080` Proxy Auth, CSRF & DoS Hardening (`src/ui_proxy.rs`, `ui/drawer.js`)**:
  - **Enforced HTTP Basic Auth on `/sq/*` (P0)**: When `SELKIES_AUTH_USER`/`SELKIES_AUTH_PASSWORD` is configured, every `/sq/*` route (except capability-ticketed `GET|HEAD /sq/files/download?ticket=...`) now requires constant-time HTTP Basic Auth (`401` + `WWW-Authenticate: Basic realm="selkies"`) or a valid `AUTOMATION_TOKEN` Bearer credential.
  - **Same-Origin `Origin` + CSRF Header Defense (P1)**: Enforced strict same-origin `Origin` vs `Host` validation on `/sq/serial/ws` and all mutating `/sq/*` methods (`POST`/`PUT`/`PATCH`/`DELETE`), requiring `X-Selkies-CSRF: 1` or `Authorization` (`403 Forbidden` otherwise).
  - **Connection & Timeout Bounds (P1)**: Added `Semaphore(256)` proxy connection cap (`503` on saturation), `15 s` header/upstream HTML timeouts, `60 s` body & streaming upload/download idle timeouts (`408 Request Timeout`, releasing transfer concurrency permits cleanly), `30 s` WebSocket auth timeout, and `15 s` WebSocket write timeout.
  - **HTTP/WebSocket Framing & Headers (P2/P3)**: Strict 3-token `HTTP/1.0|1.1` request-line parsing, rejection of duplicate `Content-Length`/`Transfer-Encoding`/`Host`/`Authorization`/`X-Upload-Offset` headers (`400`), rejection of `Transfer-Encoding` on `/sq/*`, path normalization before `/sq/` dispatch, RFC 6455 client masking/RSV/control-frame/fragmentation validation (`64 KiB` cap), CSP headers on `/sq/*` HTML assets, and sanitized public I/O errors.
- **100 GB+ File Transfer Jail & Quota Hardening (`src/files_api.rs`, `src/automation.rs`)**:
  - **Symlink & TOCTOU Protection (P1)**: Added `open_regular_nofollow` (`O_NOFOLLOW | O_CLOEXEC` + `fstat` regular-file verification) for downloads and ticket redemptions, component-wise path containment re-validation before commit/finalize, and atomic no-clobber finalize (`hard_link` + `remove_file`) for `overwrite=false`.
  - **Staging Quota, TTL Janitor & Disk Reservation Ledger (P1)**: Capped concurrent `.sqpart` staging sessions (`MAX_STAGING_SESSIONS=64`), added startup + periodic `24 h` TTL cleanup (skipping active locked sessions), prevented nonexistent `upload_id` lock-map leaks, and added a synchronized `ReservationLedger` with RAII drop guards to eliminate concurrent `statvfs` oversubscription.
  - **Tickets, Filenames & Overwrite Defaults (P2/P3)**: Added `600 s` hard absolute download-ticket expiry + mode/containment re-check on redemption, sanitized ASCII + RFC 5987 `Content-Disposition`, preserved literal `+` in `percent_decode`, rejected duplicate query params (`400`), capped directory listing at `10_000` entries, and defaulted `PUT /api/v1/files/upload` to `overwrite=false`.
- **QMP, Time Machine Checkpoints, Serial & Automation Hardening (`src/qmp.rs`, `src/checkpoints.rs`, `src/dbus/serial.rs`, `src/automation.rs`, `src/automation_plan.rs`)**:
  - **QMP Command Timeouts & Wedged-Socket Recovery (P1)**: Added `15 s` default and `60 s` snapshot QMP command timeouts (dropping wedged sockets on timeout/I/O error) and bounded `run_qmp_job` waits so checkpoints never deadlock at `423 Locked`.
  - **Checkpoint Delete, Auto-Prune & Free-Space Safety (P1)**: Enforced mandatory `allow_irreversible: true` + `confirm_checkpoint_id` (`400`) and pinned protection (`409` until unpinned) on `DELETE .../checkpoints/{id}`; moved auto-prune inside `active_job` using each pruned checkpoint's own `devices` and removing manifest records only after QMP success; evaluated `statvfs` on the discovered `qcow2` path (fail-closed `507`) and treated vanished `query-jobs` entries as `outcome_unknown`.
  - **Cross-Rollback `vm_generation` & Serial Lease Revocation (P1)**: Enforced `expected_vm_generation` on `/api/v1/plan` and `/api/v1/plan/resume` (`409 vm_generation_mismatch`), invalidated pre-rollback paused `resume_token`s, and revoked all active serial writer leases on `snapshot-load` completion.
  - **Serial, QOM, Memory & ANSI Safety (P2/P3)**: Clamped ANSI CSI parameters in `ui/drawer.js` (`MAX_TERM_COLS=512`, `MAX_LINE_LEN=2048`), inspected `/machine/peripheral-anon` in QOM blocker discovery, auto-extended active serial leases across `exec`, rejected CR/LF/NUL in `exec` (`400`) with subshell/ScriptBlock wrapping, preserved UTF-8 char boundaries in `serial::read`/`exec`, capped bootstrap output at `64 KiB` and retained checkpoint jobs at `64`, and rejected non-digit `Content-Length` headers.
- **MCP Client & Subprocess Hygiene (`tools/automation-mcp/`, `src/config.rs`, `src/selkies.rs`, `src/rdp.rs`)**:
  - **Bounded Downloads & Fail-Closed Local Roots (P1)**: Bounded `files_download` reads to `max_bytes + 1` bytes, changed `MCP_FILES_ALLOWED_ROOTS` to fail-closed when unset/empty, created download temp files with `O_WRONLY|O_CREAT|O_EXCL|O_NOFOLLOW` (`0o600`), and bounded `files_upload_from_path` reads to `file_size`.
  - **Credential Hygiene & Input Validation (P2)**: Stripped `AUTOMATION_TOKEN`, `RDP_PASSWORD*`, and `SELKIES_AUTH_*` from the supervised `selkies` child environment; rejected control chars/`:` in auth/RDP credentials; zeroized temporary `xfreerdp` stdin password buffers; verified `/tmp/selkies-print` symlink safety before `chmod`.
- **Core Bridge Hardening (`src/dbus/{display,vdagent,wire}.rs`, `src/usbredir.rs`, `src/wayland/surface.rs`, `src/rdp.rs`)**:
  - Checked stride/overflow arithmetic in `FrameReplayCache::apply_inline_update` and D-Bus wire framing, added `5 s` write timeouts to `vdagent` and `usbredir` (plus `2 s` timeout on D-Bus clipboard channel sends), shrank `usbredir` buffers after `> 1 MiB` spikes, checked `u16` bounds and `64 KiB` cap on local `cupsd` IPP responses, and capped Wayland offer MIME lists at `64` entries.

## [1.7.1] - 2026-12-25

**Zero-Config Smart UI Defaults** — eliminates tedious boilerplate flags so safe, expected browser UI features work out of the box while keeping privileged planes (`AUTOMATION_ENABLE_SERIAL`, `CHECKPOINTS_ENABLED`) strictly opt-in + token-gated.

### Changed

- **Enabled Safe UI Controls by Default (`src/config.rs`)**:
  - `ENABLE_UI_TOOLS`: defaults to **`true`** (surfaces the `:8080` resizable bottom drawer, `Ctrl+Alt+Del`, inline `Files`, and auto-shows `>_ Shell` / `Time Machine` the instant they are opted in; set `ENABLE_UI_TOOLS=false` to disable).
  - `ENABLE_MICROPHONE`: defaults to **`true`** (matches stock Selkies; browser still gates capture behind user click + permission; set `ENABLE_MICROPHONE=false` to disable).
  - `ENABLE_WEBCAM`: defaults to **`true`** on `BACKEND=dbus` (`false` on `BACKEND=rdp`; 0% idle CPU via on-demand `SKWC` 1-byte handshake; set `ENABLE_WEBCAM=false` to disable).
  - `ENABLE_FILE_TRANSFERS`: defaults to **`both`** (jailed inside `FILE_TRANSFER_DIR` `/transfer`, replacing stock Selkies' duplicate popup with our 100 GB+ zero-OOM inline `Files` drawer; set `ENABLE_FILE_TRANSFERS=none` to disable).
- **Security-Sensitive Features Remain Strictly Opt-In**: `AUTOMATION_ENABLE_SERIAL=false` (+ mandatory `AUTOMATION_TOKEN`), `CHECKPOINTS_ENABLED=false` (+ mandatory `AUTOMATION_TOKEN`), `SELKIES_ENABLE_SHARED=false`, `SELKIES_ENABLE_COLLAB=false`, `ENABLE_PRINTING=false`, `ENABLE_GAMEPAD=false`, and `ENABLE_SECOND_SCREEN=false`.

## [1.7.0] - 2026-12-25

**Zero-Install Shell, 100 GB+ Zero-OOM Files, Agent Time Machine & `:8080` Drawer UI Release** — adds an opt-in native QEMU D-Bus serial shell plane (Linux headless pre-login via SMBIOS Type 11 + Windows `COM1` 2-stage / macOS `/dev/cu.serial1` unlocked bootstrap), a zero-upstream-fork `:8080` resizable bottom drawer & standalone new-tab UI (`>_ Shell`, `Files`, `Time Machine`, `Ctrl+Alt+Del`), a `64 KiB` streaming `TransferManager` supporting uncapped 100 GB+ resumable uploads & native capability-ticket downloads with `0.0 MiB` RSS growth, Tier 1 incremental `qcow2` QMP checkpoints (`snapshot-save`/`load`/`delete`), and an expanded 32-tool hybrid Shell+Files+Vision+Checkpoints MCP server — all with **zero new Rust crates**. (`362/362` Rust tests + `19/19` MCP tests passing on Linux `rust:1-trixie`, `0` clippy warnings on default & `--features automation-ocr`.)

### Added

- **Native QEMU D-Bus Serial Console & Zero-Install Shell Plane (`src/dbus/{chardev,serial,display}.rs`, `src/automation.rs`)**:
  - Opt-in (`AUTOMATION_ENABLE_SERIAL=true`, fail-closed without non-empty `AUTOMATION_TOKEN`): discovers `org.qemu.console.serial.*` / `hvc.*` via `/org/qemu/Display1` `ObjectManager`, attaches via `Chardev.Register(fd)` + `SendBreak()`, bounded `256 KiB` RX ring, event-driven `Notify` reads, exclusive writer leases (`409 Conflict`, `lease_id` redacted from status & logs), randomized-sentinel `/v1/serial/exec` (`posix`/`powershell`/`cmd`), and pure-ASCII one-shot `/v1/serial/bootstrap` (160-char 2-stage Windows `Win+R` → `COM1` PowerShell 5.1, stock macOS `/bin/zsh` + `stty` on `/dev/cu.serial1` with zero Xcode CLT stubs, Linux `/dev/ttyS0`).
  - Live-verified headless Debian 13 pre-login `root` shell (`31–36 ms` `exec`, `-net none`, zero SSH/agent/disk edit).
- **100 GB+ Zero-OOM Resumable File Transfers (`src/files_api.rs`, `src/ui_proxy.rs`, `src/automation.rs`)**:
  - Shared `64 KiB` streaming `TransferManager` (`FILE_TRANSFER_MAX_BYTES=0` uncapped, private `.sqpart/` staging hidden & jailed inside `FILE_TRANSFER_DIR`, `statvfs` disk-headroom `507` admission, pure-Rust streaming `SHA-256`, atomic rename).
  - Sequential resumable `16 MiB` `File.slice()` uploads (`POST`/`GET`/`PATCH` with `409` authoritative offset sync & interrupted-chunk truncation/`commit`/`DELETE`), streaming `PUT`/`GET`/`HEAD` over TCP & UDS with RFC 9110 `Range` (`206`/`416`) + `ETag` + `If-Range`, and 256-bit opaque capability download tickets (`POST /sq/files/download-ticket` → native browser streaming download, `0 MB` browser RAM).
  - Live-verified `272 MiB` resumable upload & full download with **`0.0 MiB` `VmRSS` delta** (`13.2 → 13.2 MiB`), `409` offset resume, `507` quota rejection, and `400`/`403` traversal/symlink rejection.
- **Tier 1 Agent Checkpoints / "Time Machine" (`src/checkpoints.rs`, `src/dbus/display.rs`, `src/automation.rs`, `src/ui_proxy.rs`)**:
  - Opt-in (`CHECKPOINTS_ENABLED=true`, fail-closed without `AUTOMATION_TOKEN`): live QMP `qcow2` compatibility discovery & actionable blockers, async `snapshot-save` / `snapshot-load` / `snapshot-delete` (`query-jobs` polling + `job-dismiss`), durable `checkpoints.json`, per-VM lock (`423`), HID `ReleaseAll` before save, `vm_generation` bump (`409` on stale restore), irreversible confirmation gate, bounded unpinned auto-prune (`CHECKPOINT_MAX_UNPINNED=3`), and `clock_sync` reporting.
  - Live-verified on QEMU 11.1.1 (`1.77 s` save, `1.18 s` full RAM+disk rollback restoring disk & processes cleanly while `selkies-qemu` D-Bus display + serial stay live).
- **Opt-In `:8080` Unified Drawer & Standalone New-Tab UI (`src/ui_proxy.rs`, `ui/{drawer.css,drawer.js,serial.html,files.html,checkpoints.html}`)**:
  - Transparent `:8080` HTTP + raw WebSocket proxy (`ENABLE_UI_TOOLS=true`, loopback `selkies` on `SELKIES_INTERNAL_PORT`) injecting a zero-CDN, XSS-safe Selkies-dark resizable bottom drawer (`Ctrl+Shift+\``) with **`>_ Shell`** (RFC 6455 `/sq/serial/ws`, ANSI/VT100, drawer→tab lease handoff), **`Files`** (inline sortable list + drag-and-drop multi-file resumable upload + native ticket download), **`Time Machine`** timeline, **`Ctrl+Alt+Del`** (`POST /sq/vm/cad`), and **`↗ Open in New Tab`** (`/sq/serial`, `/sq/files`, `/sq/checkpoints`).
- **32-Tool Hybrid MCP Server & Capabilities API (`tools/automation-mcp/`, `docs/automation-api.md`)**:
  - Added `GET /api/v1/health`, `GET /api/v1/capabilities`, streaming `files_upload_from_path` / `files_download_to_path`, `serial_*`, and 7 `vm_checkpoint_*` MCP tools (plus Unix-socket Bearer auth fix).

### Fixed

- **Packed Shared `ScanoutMap` Prefix Offset (`src/types.rs`, `src/dbus/display.rs`, `src/wayland/surface.rs`)**: Backported `selkies#872` (`scanout_left_bytes`) so packed rows (`width * 4 == stride`) preserve byte header prefixes instead of misinterpreting them as horizontal crops.
- **UI Sidebar Hygiene (`src/selkies.rs`)**: Hidden the inert container-local `Apps` sidebar item (`SELKIES_UI_SIDEBAR_SHOW_APPS=false|locked`) and suppressed Selkies' duplicate popup `Files` item when the `:8080` inline `Files` drawer (`ENABLE_UI_TOOLS=true`) is active.

## [1.6.5] - 2026-12-24

**Upstream `#856` & `#857` Backport Release** — pulls `@ehfd`'s merged upstream improvements into `selkies-qemu` while preserving all `selkies-qemu`-exclusive capabilities (`:9090` automation + OCR, OEM stealth USB profiles, 1000 Hz HID + DS4 gamepad, FreeRDP, `SQSH v2`, ASRC, `vdagent.rs`). (`345/345` Rust tests passing on Linux `rust:1-trixie` `rustc 1.100.1`, `0` clippy warnings on both default and `--features automation-ocr`.)

### Fixed

- **On-Demand `SKWC` Webcam 1-Byte Reader Handshake & UVC Bulk Stop/Reopen (`src/usbredir.rs`)**:
  - Updated `feed_unix_webcam_socket` / `run_webcam_mjpeg_feeder` to connect passively to `selkies_webcam0.sock`, skip stale pre-existing ring frames, send the `0x01` reader handshake byte only when the guest actively streams (enabling Selkies demand-mode browser webcam activation), and close/reconnect cleanly as a passive probe on guest stop (with zero backoff).
  - Updated UVC `CLEAR_FEATURE(ENDPOINT_HALT)` on bulk IN (`0x81`) to stop streaming, cancel pending bulk URBs, clear stale cached frames, and resume cleanly on subsequent guest open/reopen (verified live against Windows 11 `usbvideo.sys` + WinRT `MediaCapture`).
- **Unified Input + Clipboard Queue Ordering & `20 ms` Guest Agent Settle (`src/types.rs`, `src/wayland/{mod,seat,surface}.rs`, `src/dbus/{clipboard,display}.rs`, `src/x11_resize.rs`)**:
  - Replaced the QWERTY-only `Ctrl+V` / `Cmd+V` deferred-paste gate with a unified `InputEvent::Clipboard` queue + `InputOutbox::hold()` (`80 ms` cap) so **every** paste path (`Ctrl+V`, `Cmd+V`, `Shift+Insert`, non-QWERTY keymaps, and right-click → Paste) orders strictly behind the host clipboard grab and clears the guest clipboard on unreadable/oversized copies instead of pasting stale text.
  - Added a `20 ms` guest agent settle barrier after D-Bus / `vdagent` `Grab` so the guest agent claims the clipboard before following keystrokes arrive on either QEMU D-Bus input or 1000 Hz `usbredir` HID.

### Docs

- Updated `README.md` to reflect that upstream `selkies-project/selkies` PRs `#846`, `#854`, `#856`, and `#857` have all been merged into `main`.

## [1.6.4] - 2026-12-24

**Seamless Bidirectional Clipboard Release** — eliminates the `Ctrl+V` / `Cmd+V` 6-hop paste-ordering race (first paste is always fresh), self-read echo loops, `A → B → A` repeat-copy swallowing, `PrimarySelection` double-grabs, silent `DBUS_TYPE_ERROR` drops, and permanent `vdagent` EOF death across guest reboots. Live-verified **`44/44` PASS** across both Linux KVM clipboard transports (`com.redhat.spice.0` `vdagent.rs` `22/22` + `qemu-vdagent` `22/22`, `3–4 ms` G→H push, `1 ms` `Ctrl+V` paste-ordering PASS) and live in-guest Windows 11 E2E (`5/5` Host→Win11 `Get-Clipboard -Raw` exact UTF-8 bytes, live `1 ms` `Ctrl+V` paste-ordering PASS, `440 Hz` D-Bus mic WAV RMS `0.3453`, and `19 KB` WinRT UVC webcam JPEG capture). (`343/343` Rust tests + `13/13` MCP tests passing, `0` clippy warnings on both default and `--features automation-ocr`.)

### Fixed

- **`Ctrl+V` / `Cmd+V` Paste-Ordering Gate (`src/types.rs`, `src/main.rs`, `src/wayland/{mod,seat,surface}.rs`, `src/dbus/{display,vdagent}.rs`)**: Added lock-free `ClipboardSyncGate` + RAII `ClipboardReadGuard` deferring `Ctrl+V`/`Cmd+V` (and trailing keys in FIFO order) while an in-flight Wayland clipboard read or QEMU `Grab` flush completes (waking immediately on `Notify`, hard-capped at `80 ms`, zero overhead on normal typing).
- **Immutable `ExtDataControlSourceV1` Payloads, Own-Source Echo Tracking, `std::io::pipe()` & Release Debounce (`src/wayland/surface.rs`)**:
  - Attached immutable `Arc<OwnedClipboardPayload>` directly to `ExtDataControlSourceV1` (with bounded `retiring_sources` until `Cancelled`) so rapid overwrites/releases never race `Send`.
  - Replaced content-equality `suppress_text`/`suppress_png` with own-source echo tracking, eliminating self-read echo loops and fixing `A → B → A` repeat copies.
  - Switched `ExtDataControlOfferV1::receive` to `std::io::pipe()` + retained `active_offers`, ignored/destroyed `PrimarySelection` offers (eliminating `Grab(sel=1)` double-grab pollution), and added `50 ms` `CLIPBOARD_RELEASE_DEBOUNCE` for transient selection swaps.
- **`DBusClipboard` Error Tracking & Structured Observability (`src/dbus/clipboard.rs`, `src/dbus/display.rs`)**: Tracked `Register` reply serials (dropping `clip_state` on `Register` failure), switched `Grab`/`Release` to reply-expected calls, logged `warn!` with decoded error body on every `DBUS_TYPE_ERROR`, and added `info!`/`debug!` clipboard tracing.
- **`vdagent.rs` Reboot Reconnect, Periodic Capability Re-Announce & `A → B → A` (`src/dbus/vdagent.rs`, `src/dbus/display.rs`)**: Removed `last_from_guest_hash` content-equality swallowing, added `1 s` periodic `VD_AGENT_ANNOUNCE_CAPABILITIES` retries while `!guest_caps_known`, and added bounded-backoff `com.redhat.spice.0` reconnect (`250 ms → 5 s`) across guest reboots/`vdagent-win` restarts with automatic `DBusClipboard` fallback. *(Pair with [`qemu-dbus v11.1.1-dbus.7`](https://github.com/anvilsong/qemu-dbus/releases/tag/v11.1.1-dbus.7) Patch `0018` for Windows `vdagent-win 0.10.0.0` Guest → Host grabs over `-chardev qemu-vdagent`.)*

## [1.6.3] - 2026-12-24

Ships **native multi-arch `linux/amd64` + `linux/arm64` GHCR container manifests** (for both weight-free `:1.6.3`/`:latest` and pure-Rust OCR `:1.6.3-ocr`/`:ocr`), **refreshed `v1.6.2` publication benchmark charts (`docs/benchmarks/06..10.png`)**, and **6 QEMU D-Bus / Wayland / clipboard / audio hardening fixes** backported from upstream `selkies-project/selkies#753` testing against QEMU 10.0.13 & 10.2.1. (`339/339` Rust tests + `13/13` MCP tests passing, `0` clippy warnings on both default and `--features automation-ocr`.)

### Added

- **Native Multi-Arch `linux/amd64` + `linux/arm64` Images (`Dockerfile`, `Dockerfile.ocr`, `.github/workflows/{ci,release}.yml`)**:
  - Pinned SHA-256 checksums for both `selkies-2.3.0-x86_64-linux-gnu.tar.gz` and `selkies-2.3.0-aarch64-linux-gnu.tar.gz` with fail-closed `TARGETARCH` dispatch and zero hardcoded `x86_64-linux-gnu` paths.
  - Added `EXPOSE 8080`, `HEALTHCHECK`, and `ENTRYPOINT` parity plus build-time runtime smoke checks to `Dockerfile.ocr`.
  - Upgraded CI and Release workflows to build natively on `ubuntu-latest` (`amd64`) and `ubuntu-24.04-arm` (`arm64`), pushing per-arch digests with provenance + SBOM and publishing multi-arch OCI manifests via `docker buildx imagetools create` (preserving `latest=false` on `:ocr`).
- **Refreshed `v1.6.2` Benchmark Charts (`docs/benchmarks/06..10.png`, `README.md`)**:
  - Added `docs/benchmarks/10_v162_encoders_and_mega_cook.png` showcasing the 15-cell GPU + Zero-GPU 6-Encoder Matrix (`NVENC H.265 4:4:4 994.4`, `x264 933.3`, `LAN JPEG Q85 953.2`) and `v1.6.2` Mega Cook gains (`15.6×` CPU reduction, up to `140×` `:9090` speedups), and updated `06..09.png` through `v1.6.2`.

### Fixed

- **Shared Dual-Screen `ScanoutMap` Bounds & Viewport Crop (`src/dbus/display.rs`, `src/wayland/surface.rs`)**: Validated row-aligned sub-framebuffer bounds and applied `wp_viewport` source crop + `UpdateMap` `crop_x` damage offset for side-by-side multi-screen framebuffers (preventing QEMU 10.x inline-fallback crashes).
- **0-Based `org.qemu.Display1.Clipboard` Grab Serials (`src/dbus/clipboard.rs`)**: Switched `next_serials` to 0-based counting matching current `spice-vdagent` / QEMU `vd_agent` bidirectional clipboard sync.
- **Stale Host Clipboard Read Abort (`src/wayland/surface.rs`)**: Tracked in-flight Wayland selection read tasks with `AbortHandle` so superseded slow reads cannot overwrite newer host or guest selections.
- **Second Display (`Console_1`) Close/Reopen Preservation (`src/wayland/surface.rs`)**: Preserved `pending_secondary_buffer` and `scanout_pools[1]` across `wl_registry::GlobalRemove` (and updated `pending_secondary_buffer` on inline updates) so reopening `Add Screen +` renders immediately even on non-re-announcing guests.
- **Pointer Frame Coalescing & Relative-Only Guest Routing (`src/wayland/seat.rs`, `src/dbus/display.rs`, `src/types.rs`)**: Coalesced `wl_pointer` `Enter`/`Motion`/`RelativeMotion` per `wl_pointer::Event::Frame` with paired `delta` and routed relative-only guests (`!mouse_is_absolute`) cleanly to `Mouse.RelMotion` without requiring browser pointer lock.
- **`pacat` Shutdown Cancellation (`src/dbus/audio.rs`)**: Wrapped `stdin.write_all` in `tokio::select!` against shutdown so `selkies-qemu` exits cleanly even if PulseAudio stalls.

## [1.6.2] - 2026-12-23

**Mega Cook Hot-Path & `:9090` Optimization Release** — cuts Zero-GPU CPU `selkies-qemu` overhead by **`15.6×`** (`36.12% → 2.32%` active 120 Hz, `32.76% → 1.99%` idle, freeing `0.64` Ryzen core across the VM stack), accelerates `:9090` automation endpoints by up to **`140×`** (`0.15 ms` cached JPEG/PNG & unchanged `ui.1` full/delta, `8.74 ms` cold PNG, `51.48 ms` event-driven `wait-stable(50)` with `+1.48 ms` overshoot), adds **`Dockerfile.ocr` GHCR CI/Release publishing (`:1.6.2-ocr` / `:ocr`)**, ships a zero-dependency **Python `:9090` MCP Server & Decision-Model reference loop (`tools/automation-mcp/`)**, and documents verified **`1440p120` (`959.6`) / `4K60` (`60.01 FPS`)** and **6-encoder GPU + CPU matrix** presets (**`NVENC H.265 4:4:4` `994.4`**, **`x264` `933.3`**, **`LAN JPEG Q85` `953.2`**). (`332/332` Rust tests + `13/13` MCP tests passing, `0` clippy warnings on both default and `--features automation-ocr`.)

### Performance & Hot-Path Optimizations

- **Zero-Idle-Copy QEMU D-Bus `:9090` Tap (`src/dbus/display.rs`)**: Switched `run_dbus_session` from eager `DisplayAutomationTap::new` to `DisplayAutomationTap::new_demand_driven` (eliminating `1.0 GB/s` synchronous `UpdateMap` `pread` + `memcpy` when `:9090` has no active clients while keeping live on-demand refreshes `fresh=True`). Slashed `selkies-qemu` CPU on Zero-GPU `DBUS_DMABUF=0` from `36.12% → 2.32%` active (`−93.6%`) and `32.76% → 1.99%` idle (`−93.9%`), freeing `64%` host CPU across the full VM stack.
- **Zero-Hop Display Mailbox (`src/types.rs`, `src/main.rs`, `src/dbus/display.rs`)**: Replaced `Mutex<BTreeMap<u32, ...>>` and the intermediate `router_mailbox` Tokio task with inline `DisplaySender` + fixed `[Option<(u64, DisplayEvent)>; MAX_CONSOLES]`, removing an async task wakeup, channel hop, and heap tree allocation from every frame (including `UpdateDMABUF` under QEMU `gl_block`).
- **D-Bus Wire, Input Tail & Wayland/SQSH Cleanup (`src/dbus/wire.rs`, `src/dbus/display.rs`, `src/wayland/{mod,surface}.rs`, `src/fastframe.rs`, `src/dbus/audio.rs`)**:
  - Optimistic non-blocking `try_io(WRITABLE, sendmsg)` before `writable().await`, zero-alloc `read_message_into` reusing header/body/fd buffers on `Console_0`, direct-read inline frames with a 2 s idle shrink window.
  - Deduplicated no-op `SetAbsPosition` sends, reused input batch `Vec`, decoupled `HID_KEY_GAP` (2 ms) onto a separate timer arm so pointer motion preempts typing bursts, and added `biased;` Wayland `select!` prioritizing input & `wl_buffer.release` (with `readable_streak >= 4` fairness cap) plus single `conn.flush()`, reused `commit_scratch`, cached viewport/transform/scale state, and skipped steady-state `SQSH` `fstat`.
  - Added zero-alloc `LinearS16leResampler::process_into()` + unity `0 ppm` fast path in `src/dbus/audio.rs`.
- **`:9090` Lightning Automation Speedups (`Cargo.toml`, `src/automation.rs`, `src/automation_perception.rs`)**:
  - Enabled `jpeg-encoder` runtime AVX2 `simd` feature (`features = ["simd"]`, safe arm64/non-AVX2 fallback).
  - Eliminated `18.7 MB`/call copies via zero-copy `Arc<[u8]>` in `PerceptionEngine` & `Arc::get_mut` CoW in `FrameSnapshotHub`, added unchanged `frame_seq` short-circuit (`ui.1` & `since_rev`: `13.37 / 13.08 ms → 0.15 ms`, **`87–89×` faster**), and added a bounded 2-slot `frame_seq`-keyed screenshot cache (`X-Cache: hit|miss`, `21.06 / 16.62 ms → 0.15 / 0.16 ms`, **`104–140×` faster**).
  - Replaced `20 ms` sleep polling in `wait_stable_impl` with event-driven `watch::Receiver` + `ActiveWaiterGuard` + `run_cpu_job` (`63.67 → 51.48 ms` for `quiet_ms=50`, **`9.2×` tighter overshoot**).
  - Vectorized `diff_bgra_tiles` (`prev_row == cur_row` AVX2 `memcmp` fast-skip), `bgra_to_luma_into` (`as_chunks::<4>()`), `detect_ui_candidates_luma` (16-byte flat-bg skip), and `encode_png` (`chunks_exact_mut`, cold PNG `16.62 → 8.74 ms`).

### Added

- **GHCR OCR Container CI & Release Pipeline (`.github/workflows/{ci,release}.yml`)**: Builds and publishes `Dockerfile.ocr` as `ghcr.io/anvilsong/selkies-qemu:<version>-ocr` and `:ocr` (`flavor: latest=false` so `:latest` stays strictly weight-free) with SBOM and provenance attestations.
- **Zero-Dependency `:9090` MCP Server & Decision-Model Reference Client (`tools/automation-mcp/`)**: Python stdlib-only JSON-RPC stdio MCP server + `AA-Symmetry` calibrated Decision-Model reference loop (`13/13` unit tests + live `:9090` stdio smoke verified).

## [1.6.1] - 2026-12-23

Shatters the **950+ zero-agent QEMU VM Full-6 barrier** — **`951.44 / 1000` ALL-GREEN GPU NVENC (`14/14` PASS, `+50.34` over `v1.6.0`, `+142.75` over `v1.5.0`)** and **`943.57 / 1000` ALL-GREEN Zero-GPU CPU `x264` (`14/14` PASS, within `0.8%` of RTX 3060 Ti)** — via a **3-state safe-Rust ASRC (`IDLE` / `UNOBSERVABLE` / `TRACKING`) + 4 KiB `pacat` pipe**, **native `48 kHz` `sq_audio` + `5 ms` Opus + `Auto` dual-feeder guard**, documented **120 Hz CBR / tight-VBV & H.264 4:4:4 profiles**, and **host `FastFrame` SQSH v2 `wl_buffer.release` lease lifetime + demand-driven `:9090` `DisplayAutomationTap` (`0%` idle copy) + dedicated OS-thread `250 µs` `"sqsh-poller"`** (paired with [`qemu-dbus v11.1.1-dbus.6`](https://github.com/anvilsong/qemu-dbus/releases/tag/v11.1.1-dbus.6) `0017`). (`318/318` tests passing, `0` clippy warnings on both default and `--features automation-ocr`.)

### Added

- **3-State Safe-Rust ASRC Audio Rate-Matcher (`src/dbus/audio.rs`, `#[forbid(unsafe_code)]`, zero new crates)**:
  - Upgraded the continuous variable-ratio `s16le` resampler to an explicit 3-state controller (`AsrcState::{Idle, Unobservable, Tracking}`) fed by atomic pre-pop residual occupancy (`pop_with_pre_bytes` / `process_chunk_pre_pop`) and time-weighted boxcar averaging over the `20 ms` cadence window (`ASRC_TARGET_MS = 3.0`, `±0.5 ms` deadband, critically damped `Kp = 300.0`, `Ki = 22.5`, clamp + slew-saturation anti-windup freeze, saturated-only `> 20 ms → 8 ms` emergency trim).
  - Eliminates idle `-2,860 ppm` integral wind-up: `IDLE` resets `ratio_ppm` and `integral` on `Init`, `Fini`, or `>= 250 ms` gap; `UNOBSERVABLE` (`q_res == 0`, requiring `250 ms` sustained hold from `Tracking`) clamps non-negative and gently bleeds toward `0 ppm` over `2.0 s` without winding negative.
  - Tightened `PACAT_PIPE_BYTES` to `4,096` (1-page Linux pipe floor) and default `QEMU_AUDIO_LATENCY_MSEC` to `4` ms (`PULSE_PROCESS_TIME_MSEC = 2` ms).
- **Native `48 kHz` `sq_audio`, `5 ms` Opus & `Auto` Dual-Feeder Guard (`src/selkies.rs`, `src/dbus/audio.rs`, `src/main.rs`)**:
  - Configured PulseAudio `module-null-sink` with explicit `rate=48000 channels=2 format=s16le` (eliminating hidden `44.1 kHz ↔ 48 kHz` double-resampling).
  - Defaulted `SELKIES_AUDIO_FRAME_DURATION_MS=5` (unless caller overrides) for low-latency Opus packetization, and documented pass-through of the **120 Hz CBR / tight-VBV** (`SELKIES_RATE_CONTROL_MODE=cbr,crf`, `SELKIES_BITRATE=40000,10000-50000`, `SELKIES_VIDEO_MIN_QP=0`) and optional **H.264 4:4:4** (`SELKIES_VIDEO_FULLCOLOR=true`) streaming profiles.
  - Added `PcmDropOldestQueue::set_dbus_active` watch + RAII `DbusAudioActiveGuard` + `run_socket_audio_feeder_gated()` so `QEMU_AUDIO_MODE=auto` never dual-feeds `pacat` when D-Bus audio is active.
- **Host `FastFrame` SQSH v2 Lease Lifetime, Demand-Driven `:9090` Tap & OS-Thread Poller (`src/fastframe.rs`, `src/types.rs`, `src/wayland/surface.rs`, `src/wayland/mod.rs`, `src/dbus/display.rs`, `src/automation.rs`)**:
  - Attached RAII `ScanoutLease` to `DisplayEvent::ScanoutMap` with `SQSH_OFF_GENERATION` validation both post-CAS (returning `ShmPoll::Torn` on mid-CAS generation bump) and on drop; held in `WaylandState::committed_scanout_leases` until Smithay emits `wl_buffer.release` (with guaranteed release on mailbox supersede, eviction, disable, or teardown).
  - Replaced continuous `FastFrame` `:9090` copies with demand-driven `DisplayAutomationTap::new_demand_driven()` + `FrameSnapshotHub` mapped-source refresh (`0%` idle copy/syscall overhead; contiguous single-`pread` fast path on `:9090` request; auto-cleared on `ScanoutDmabuf`, `ScanoutInline`, or `Disable`).
  - Moved `ShmPoller` onto a dedicated `"sqsh-poller"` OS thread (`std::thread::park_timeout`, true `250 µs` hot polling off Tokio's `1 ms` timer wheel) with RAII `PollerThreadStopGuard` clean shutdown.

### Verified Live Results (`v1.6.1` + `qemu-dbus v11.1.1-dbus.6`)

- **Linux `virtio-vga-gl` → `ScanoutDMABUF2` → RTX 3060 Ti NVENC (`CBR 40 Mbps`, `FPS=125`, `0017`, 3-State ASRC, `48 kHz` `sq_audio`, `5 ms` Opus)**:
  - **All-Time Full-6 Record `951.44 / 1000` (`14/14` ALL-GREEN PASS, `+50.34` over `v1.6.0`, `+142.75` over `v1.5.0`)**:
    - **S1 (`245.18 / 250`)**: **`119.77 unique FPS`**, **`95.43 FPS` 1% low (`+13.90 FPS`)**, `0.0%` hitch.
    - **S2 (`218.87 / 220`)**: **`8.52 ms` abs / `8.18 ms` rel / `6.51 ms` 250 Hz track**.
    - **S3 (`150.00 / 150` PERFECT)**: `0` stuck.
    - **S4 (`180.00 / 180` PERFECT)**: **`120.00 FPS` avg / `113.97 FPS` 1% low**, **`10.14 ms` max freeze**, **`SSIM 1.0000`**.
    - **S5 & S6**: **`120.00 FPS` soak (`95.30 FPS` 1% low)**, **`7.48 ms` interactive (`70/70`)**, **`12.17 ms` A/V offset (`20/20`, `-42.53 ms` vs `v1.6.0`)**, `9,023` audio packets, **`11.89 ms` max gap**, **`0` ASRC drops**, **`SSIM 0.9996 / 48.97 dB`** (H.264 4:4:4 `0.9994 / 48.42 dB`).
- **Linux Zero-GPU CPU-Only `x264` (`virtio-vga` no GL, Pixman + `x264` 4 threads, `DBUS_DMABUF=0`, `CBR 40 Mbps`)**:
  - **All-Time Zero-GPU Full-6 Record `943.57 / 1000` (`14/14` ALL-GREEN PASS, within `0.8%` of RTX 3060 Ti!)**:
    - **S1 (`211.67 / 250`)**: **`119.10 unique FPS`** (`63.17 FPS` 1% low).
    - **S2 (`218.87 / 220`)**: **`9.41 ms` abs / `9.06 ms` rel / `6.58 ms` track**.
    - **S3 (`150.00 / 150` PERFECT)** & **S4 (`178.47 / 180`, `119.51 FPS` / `110.77` 1% low / `7.46 ms` lag)**.
    - **S5 & S6 (`184.56 / 200`)**: **`118.83 FPS` soak**, **`14.82 ms` interactive**, **`14.41 ms` A/V (`20/20`)**, **`-8.84 MiB/hr` RSS (`40/40`)**, `9,007` pkts, **`10.75 ms` max gap**, **`0` ASRC drops**, **`SSIM 0.9997 / 49.11 dB`**.
- **Windows 11 `SQSH v2` 3-Slot Lease + Demand-Driven `:9090` + 3-State ASRC (`14/14` ALL-GREEN PASS)**:
  - Live `SQSH v2 3-slot lease rotation (1920×1080, BAR 64.0 MiB, gen=1)` with **`drop=0`**, **`0.48–0.78 ms` avg copy**, demand-driven `:9090` screenshot in **`21.72 ms`** (`132,667 B`, `0%` idle copy), **`16.64 ms` A/V (`20/20`)**, **`0` ASRC drops**, **`-141.32 MiB/hr` RSS (`40/40`)**, **`SSIM 0.9995 / 48.99 dB`**.

## [1.6.0] - 2026-12-22

Delivers the **first-ever 900+ zero-agent QEMU VM Full-6 score (`901.10 / 1000` ALL-GREEN PASS, `14/14` gates, `+92.41` pts)** via a **continuous pure-Rust ASRC audio rate-matcher** + batched **`wp_presentation`** telemetry (paired with `qemu-dbus v11.1.1-dbus.5` `0016`), alongside the **Decision-Model-Native `:9090` Lightning Automation API (`4×–977×` faster, `#![forbid(unsafe_code)]`)**, optional pure-Rust **`Dockerfile.ocr`**, **26 red-team security & stealth hardening fixes**, and **100% live autonomous E2E verification across Linux RTX 3060 Ti, Windows 11, and macOS 14.8.9 Sonoma (SIP ON)**. (`312/312` tests passing, `0` clippy warnings on both default and `--features automation-ocr`.)

### Added

- **Continuous Pure-Rust ASRC Audio Rate-Matcher (`src/dbus/audio.rs`, `#[forbid(unsafe_code)]` ASRC module)**:
  - Added `AsrcPiController`, `LinearS16leResampler`, and `AudioRateMatcher` wired into `run_pacat_sink_with_tuning()` to eliminate clock-drift pinning of `PcmDropOldestQueue` at `40 ms` with zero clicks and zero evictions.
  - Multi-channel (`1..=8`) `s16le` continuous variable-ratio linear interpolation using an `f64` phase accumulator with carried `prev_frame` across chunk boundaries and a bit-exact unity fast path at `0 ppm`.
  - Critically damped PI controller (`7.0 ms` / `1,344 B` target, `20 ms` audio-time cadence, `250 ms` EMA `alpha=0.0769`, `Kp=200 ppm/ms`, `Ki=10 ppm/(ms·s)`, ratio clamped `1.0 ± 0.003` [`±3,000 ppm`], slew `<= 500 ppm/s`, conditional-integration anti-windup).
  - Preserves the `40 ms` (`7,680 B`) hard cap for BQL jitter immunity and fires emergency `> 20 ms → 8 ms` (`3,840 B → 1,536 B`) frame-aligned trim ONLY once the applied slew-limited rate saturates at `+3,000 ppm`.
  - Extended `AudioQueueTelemetry` & `run_audio_telemetry()` with active-stream `max_queue_age_ms`, `asrc_ratio_ppm`, and `dropped_chunks` reporting (silent when idle).
- **Decision-Model-Native `:9090` Lightning Automation API (`src/automation.rs`, `src/automation_perception.rs`, `src/automation_plan.rs`, `Dockerfile.ocr`, `docs/automation-api.md`)**:
  - **Transport & Encoding (`4×–977×` faster)**: HTTP/1.1 persistent keep-alive (`timeout=30, max=1000`) + `TCP_NODELAY`, fast pure-Rust JPEG (`jpeg-encoder`) & compressed PNG (`miniz_oxide`) with `X-Encode-Ms`, plus `Semaphore(64)` connection cap and `Semaphore(4)` `spawn_blocking` CPU isolation.
  - **Structured Perception & Multimodal Crops**: `GET/POST /api/v1/ui-tree` (`ui.1` compact columnar snapshots & incremental `since=<rev>` diffs, dual `screen_hash`/`state_hash`, pure-Rust dirty-tile diffing & geometry detector), `GET /api/v1/ui-tree/crop` (padded annotated JPEG/PNG crops with neutral `X-Label-Map`), and NCC icon template matching (`POST/DELETE /api/v1/templates`, `POST /api/v1/find-template`).
  - **Bounded Conditional Micro-Plans**: `POST /api/v1/plan` & `POST /api/v1/plan/resume` supporting 18 typed declarative operations (`click`, `click_id`, `click_text`, `type_into`, `key`, `scroll`, `drag`, `clipboard_set`, `clipboard_get`, `upload`, `wait_change`, `wait_stable`, `wait_text`, `find_template`, `assert_text`, `assert_state`, `branch`, `decide`), `idempotency_key` deduplication, `irreversible` timeout safety (`outcome_unknown`), and `NEEDS_DECISION → RESUME` with single-use 64-hex CSPRNG tokens and atomic `state_hash` revalidation (`state_changed`).
  - **Clipboard, Upload & Settle Primitives**: `GET/POST /api/v1/clipboard` (bridged to both `com.redhat.spice.0` `vdagent.rs` and `org.qemu.Display1.Clipboard`), `POST /api/v1/upload` (atomic `.selkies-upload-*.part` staging up to 8 MiB, no host paths leaked), `POST /api/v1/keyboard/type` (`paste: true` + `paste_shortcut` + fast-HID fallback), and `POST /api/v1/wait-stable`.
  - **Opt-In Pure-Rust OCR (`--features automation-ocr`, `Dockerfile.ocr`)**: Optional `ocrs` + `rten` engine lazy-loaded from `AUTOMATION_OCR_MODEL_DIR` with fail-closed `SHA256SUMS` checks while keeping default `Dockerfile` at 0 MB ML weights.

### Changed & Fixed

- **Batched `wp_presentation` Feedback (`src/wayland/surface.rs`)**: Wired async `wp_presentation.feedback()` inside `flush_deferred_commits()` for configured primary DMA-BUF commits (max 1 in-flight, strictly non-blocking on `frame_flush_acks` / `gl_block`, sampled `debug!` every 120 presented frames with `last_present_delta_us`).
- **26 Red-Team Security, Concurrency & Stealth Hardening Fixes (`src/automation*.rs`, `src/config.rs`, `src/dbus/`, `src/fastframe.rs`, `src/gamepad.rs`, `src/usbredir.rs`)**:
  - Pre-auth TCP Bearer `401` check before body buffering, `>= 16`-byte token floor when `AUTOMATION_ALLOW_REMOTE=1`, loopback `Host`/`Origin` DNS-rebinding `403` guard, `Cache-Control: no-store` + `X-Content-Type-Options: nosniff`, per-console atomic `state_hash` lock across `resume_plan`, bounded step detail / idempotency cache budgets, and removal of host filesystem paths from upload responses.
- **Live E2E Fixes Caught on Windows 11 (`src/dbus/display.rs`, `src/dbus/clipboard.rs`, `src/main.rs`)**:
  - Wired `automation_hub` (`DisplayAutomationTap`) into `run_fastframe_display_forwarder()` (eliminating duplicate 8 MiB reads) and verified `DbusFrameArbiter::reclaim_and_emit()` keeps `:9090` snapshots live across FastFrame/D-Bus transitions.
  - Wired `DBusClipboard` (`org.qemu.Display1.Clipboard`) into `FrameSnapshotHub` (`set_clipboard_tx` + `record_guest_clipboard`) so `:9090` clipboard works on `-chardev qemu-vdagent,clipboard=on` VMs as well as `com.redhat.spice.0`.
  - Kept activity-gated `run_audio_safe_pump` viewer floor `>= 1` when `automation_hub` is enabled so headless `:9090` automation updates Windows `viogpudo` frames with 0 browser viewers (still 0% idle CPU/BQL).

### Verified Live Results (`v1.6.0` + `qemu-dbus v11.1.1-dbus.5`)

- **Linux `virtio-vga-gl` → `ScanoutDMABUF2` → RTX 3060 Ti NVENC (`FPS=125`, `ALSA plughw:0,0`)**:
  - **All-Time Full-6 Record `901.10 / 1000` (`14/14` ALL-GREEN PASS, `+92.41` pts)**:
    - **S1 (`231.53 / 250`)**: **`120.00 unique FPS`**, **`81.53 FPS` 1% low**, `0.0%` dup/drop/hitch.
    - **S2 (`218.87 / 220`)**: **`8.51 ms` abs / `8.11 ms` rel / `6.54 ms` 250 Hz track**.
    - **S3 (`150.00 / 150` PERFECT)**: **`7.73 ms` keydown / `9.29 ms` keyup**, `0` stuck.
    - **S4 (`179.70 / 180`)**: **`119.87 FPS` avg / `104.49 FPS` 1% low**, `19.91 ms` max freeze, `7.52 ms` lag, `SSIM 0.9999`.
    - **S5 & S6**: **`54.70 ms` A/V offset (`-12.39 ms`)**, `24.53 ms` audio max gap, ASRC actively tracking `+1,128 → +2,868 ppm` and converging `max_queue_age_ms` to **`12.88 ms` with `0` drops**, `20.92%` sidecar CPU, **`SSIM 0.9999` / `51.17 dB` PSNR**.
- **Live Autonomous `:9090` E2E on Windows 11 & macOS 14.8.9 Sonoma (SIP ON)**:
  - **Windows 11 (`org.qemu.Display1.Clipboard`)**: `1920×1080` JPEG Q80 (`157 KiB`, `37 ms`), `ui.1` + delta + annotated crop (`11 ms`), Notepad opened via `Win+R`, pasted & copied back exact marker via `/api/v1/clipboard`, `/api/v1/upload` (`16 KiB`, `19.7 ms`, zero host path leak), `NEEDS_DECISION → RESUME`, and stale `STATE_CHANGED` verified.
  - **macOS 14.8.9 Sonoma (SIP ON, zero-agent)**: `1920×1080` JPEG Q80 (`117 KiB`, `32 ms`), `ui.1` delta (`12 ms`), crop (`10 ms`), Terminal opened & typed via fast-HID (`paste: false, key_delay_ms: 8`), `wait-stable`, `NEEDS_DECISION → RESUME`, and stale `STATE_CHANGED` (`rev 4→5`, `45.7 ms`) verified.

## [1.5.0] - 2026-12-16

Delivers **Stock-Linux-Parity 120.00 FPS tear-free GPU streaming** (`785.5 / 1000 ALL-GREEN PASS`, `0.0%` dup & drop, **`8.64 ms` abs / `7.83 ms` rel / `6.53 ms` track mouse** — **2.2× faster than Stock Linux X11's `18.5 ms`**, **`150.0 / 150` PERFECT keyboard** at `8.45 ms` keydown) paired with `qemu-dbus v11.1.1-dbus.4` (`virglrenderer 1.2.0` `VIRGL_RENDERER_ASYNC_FENCE_CB`), plus **immediate `UpdateDmabuf` flush**, **low-latency `6 ms / 2 ms` D-Bus audio defaults**, **zero-delay `QEMU_INPUT_PACING=virtio`**, and **verified macOS 12–15 (SIP ON) zero-kext `AppleBochVGAFB` 5K @ 85 Hz + `AppleVirtIOSound`** documentation. (`272/272` tests passing on macOS & Linux `rustc`, `0` clippy warnings.)

### Added

- **Zero-Delay Native `virtio-input` Keyboard Path (`src/dbus/display.rs`, `src/config.rs`)**:
  - Added `InputPacing::{UsbHid, Virtio}` (`QEMU_INPUT_PACING=usbhid|virtio|none`, defaulting to `usbhid` for safe legacy USB HID queue compatibility) and `DBusInputState::set_input_pacing()`.
  - Gated `HidKeyPacer` strictly on `InputPacing::UsbHid` so native QEMU `virtio-keyboard-pci` guests (`QEMU_INPUT_PACING=virtio`) fire `org.qemu.Display1.Keyboard` synchronously with zero artificial pacing delay.

### Changed

- **Immediate `UpdateDmabuf` Flush (`src/wayland/mod.rs`)**:
  - Extracted `drain_display_rx_batch()` to stop draining additional queued events immediately after an acknowledged `DisplayEvent::UpdateDmabuf { ack: Some(_), .. }`, letting `conn.flush()` + `notify_frames_flushed()` release QEMU's `gl_block` with minimal hold time while preserving `DisplayMailbox` ordering and 100% tear-free explicit sync.
- **Low-Latency D-Bus Audio Defaults (`src/dbus/audio.rs`, `src/config.rs`)**:
  - Tightened default `PULSE_LATENCY_MSEC` from `12` to `6` ms and `PULSE_PROCESS_TIME_MSEC` from `4` to `2` ms (still overridable via `QEMU_AUDIO_LATENCY_MSEC` / `QEMU_AUDIO_PROCESS_TIME_MSEC`).

### Verified Live Results (`v1.5.0` + `qemu-dbus v11.1.1-dbus.4` with `virglrenderer 1.2.0`)

- **Linux `virtio-vga-gl` → `ScanoutDMABUF2` → RTX 3060 Ti NVENC (`virtio-sound-pci`, `refresh-rate=120`)**:
  - **All-Time Green Record `785.5 / 1000` (`14p / 0f / 2s ALL-GREEN PASS`, `+148.6` over `v1.3.0`)**:
    - **S1 (`232.4 / 250`)**: **`120.00 unique FPS`** (`0.0%` dup, `0.0%` drop, `0.0%` hitch >25 ms, `82.39 FPS` 1% low).
    - **S2 (`218.9 / 220`)**: **`8.64 ms` abs / `7.83 ms` rel / `6.53 ms` 250 Hz track** (**2.2× faster than Stock Linux X11's `18.5 ms`**!).
    - **S3 (`150.0 / 150` PERFECT)**: **`8.45 ms` keydown / `9.49 ms` keyup**, `0` stuck.
    - **S4**: **`94.29 FPS` drag**, **`7.35 ms` lag**, **`SSIM 0.9984`**.
    - **S5 & S6**: `21.39 ms` audio max gap (`0` drops), `14.7–20.2%` sidecar CPU (`20/20`), `0` RSS leak (`40/40`), **`SSIM 0.9999` / `51.17 dB` PSNR**, plus separately verified S5 interactive soak probe **`21.91 ms` (`69.4 / 70` pts, `2,474 / 2,474` = `100.0%` valid barcodes → `~855 / 1000` effective capability)**.
- **macOS 14.8.9 Sonoma (SIP ON, Zero Kext, Zero HAL)**:
  - Verified `-device VGA,vgamem_mb=64,edid=on,xres=1920,yres=1080 -global VGA.force-shadow=on` natively binds Apple's signed `AppleVirtualGraphics.kext` (`AppleBochVGAFB`), clears `IOFB0Hz`, and switches live across **10 native display modes up to 5K (`5120×2880 @ 85 Hz`) + 2× Retina HiDPI** (`1600×900 ↔ 1920×1080 ↔ 2560×1440`, `err=0`) alongside `-device virtio-sound-pci,audiodev=snd0,streams=2` (`AppleVirtIOSound.driver`). Confirmed non-Metal software `WindowServer` caps below `30 FPS` even at `85 Hz` VBL (`vmware-svga` remains fastest for fixed-1080p full-screen motion at `29.1 FPS`).

## [1.4.0] - 2026-12-16

Introduces the **unified pure-Rust SPICE `vdagent` bridge** (`com.redhat.spice.0` over QEMU native `org.qemu.Display1.Chardev`, `#![forbid(unsafe_code)]`, zero new crates) delivering simultaneous **bidirectional UTF-8 text & multi-chunk PNG clipboard (up to `16 MiB`)**, **atomic-safe streaming file upload (`VD_AGENT_FILE_XFER_*`, `< 300 KiB` RAM)**, and **`VD_AGENT_MONITORS_CONFIG` dynamic layout** with zero custom guest agents — plus **`wp_presentation v2`** cadence telemetry, **`116.26 unique FPS` / `822.1 / 1000 PASS`** tear-free Linux GPU streaming paired with `qemu-dbus v11.1.1-dbus.3`, and **native macOS 12–15 (SIP ON) zero-HAL audio** via `virtio-sound-pci,streams=2` (`AppleVirtIOSound.driver`). (`269/269` tests passing on macOS & Linux `rustc`, `0` clippy warnings.)

### Added

- **Unified Pure-Rust SPICE `vdagent` Bridge (`src/dbus/vdagent.rs`, `src/dbus/chardev.rs`, `src/dbus/display.rs`, `src/config.rs`)**:
  - Automatically discovers unowned `com.redhat.spice.0` D-Bus chardevs (`-chardev dbus,id=spice0,name=com.redhat.spice.0`) via `ObjectManager.GetManagedObjects` + `Chardev.Register(h)` while coexisting seamlessly with legacy `-chardev qemu-vdagent` (`org.qemu.Display1.Clipboard`).
  - **Bidirectional Clipboard (`VD_AGENT_CLIPBOARD_*`)**: UTF-8 text (`1`) and PNG images (`2`, up to `16 MiB`) supporting both `VD_AGENT_CAP_CLIPBOARD_SELECTION` (`CLIPBOARD`/`PRIMARY`/`SECONDARY`) and legacy non-selection guests, FNV-1a echo/loop suppression, non-blocking Wayland forwarding (`try_send`), `VD_AGENT_MAX_CLIPBOARD` negotiation, and anti-OOM oversize skip (`discard_remaining`) without losing stream sync.
  - **Zero-Allocation Streaming `VdiChunkStreamDecoder`**: Handles both `<= 2048 B` segmented chunks and single multi-kilobyte guest→host `VDIChunkHeader` frames (such as Linux `spice-vdagentd`'s single-chunk PNG replies) with 8 bytes of decoder state.
  - **Streaming File Transfer (`VD_AGENT_FILE_XFER_*`)**: Watches `VDAGENT_FILE_XFER_DIR` (fail-closed on `ENABLE_FILE_TRANSFERS` upload permission, defaulting to `FILE_TRANSFER_DIR`), opens files with `O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`, ignores dotfiles / symlinks / Selkies `.selkies-upload-*.part` staging files, sanitizes basenames, and streams `64 KiB` chunks (`MAX_CONCURRENT_XFERS = 4`, `< 300 KiB` total RAM, `30 s` stall cleanup).
  - **`VD_AGENT_MONITORS_CONFIG`**: Debounced (`100 ms`), deduplicated monitor layout updates (`height` before `width` per `<spice/vd_agent.h>`) wired from `DBusInputState` resize/disable events, respecting `MONITORS_CONFIG_POSITION` and `SPARSE_MONITORS_CONFIG`.
- **`wp_presentation v2` Cadence Telemetry (`src/wayland/surface.rs`)**:
  - Binds `wp_presentation v2` when `DBUS_DMABUF=1`, attaching at most 1 in-flight `WpPresentationFeedback` right before validated DMA-BUF commits to log `presented` / `discarded` / `refresh_ns` cadence while keeping `UpdateDMABUF` acknowledgments strictly non-blocking.

### Verified Live Results (`v1.4.0` + `qemu-dbus v11.1.1-dbus.3`)

- **Linux `virtio-vga-gl` (`0015`) → `ScanoutDMABUF2` → RTX 3060 Ti NVENC**: **`116.26 unique FPS`** (+92.1% over `60.51 FPS`, **96.9% of 120 Hz**), **`1,181 / 1,181 (100.0%)` valid tear-free frames**, **`0.0%` hitches**, **`822.1 / 1000 PASS`** (`7/7` S1/S6 gates); full 6-suite regression **`637.1 / 1000 PASS`** (`13.32 ms` audio gap, `0` drops).
- **Simultaneous 4-Way Unified `com.redhat.spice.0` Proof (NO `-chardev qemu-vdagent`)**:
  - Bidirectional UTF-8 text clipboard (`PASS`, echo-loop `0` extra messages), bidirectional `49,363 B` multi-chunk PNG clipboard (`PASS`, SHA-256 bit-exact both ways), concurrent `256 KiB` streaming `FILE_XFER` (`PASS`, SHA-256 bit-exact on guest Desktop, `.selkies-upload-*.part` ignored), and `VD_AGENT_MONITORS_CONFIG` (`0` errors/disconnects across resizes).
- **macOS 14.8.9 Sonoma (SIP ON) Zero-HAL Audio**: `-audiodev dbus,id=snd0,timer-period=5000,nsamples=720 -device virtio-sound-pci,audiodev=snd0,streams=2` natively binds Apple's in-box `/System/Library/Audio/Plug-Ins/HAL/AppleVirtIOSound.driver` (`Apple Virtual Sound Device`, `Apple Inc.`, Built-in 2ch output + 2ch input @ `48 kHz`) with zero custom kext or HAL driver.

## [1.3.0] - 2026-12-16

Unlocks **zero-copy GPU `ScanoutDMABUF2` → `NVENC` streaming** (up to **93.5 unique FPS**, **66.25 FPS 1% low**, **14.41–15.09 ms** mouse latency beating Stock Linux X11, **70.30 dB** static PSNR, and **4.7–8.3× lower sidecar CPU**), **bit-exact end-to-end D-Bus Microphone & `SKWC` UVC 1.10 Webcam**, **`ScanoutDMABUF2` + `:9090` Automation coexistence** via `ext_image_copy_capture_v1`, **native QEMU D-Bus `org.qemu.usbredir` chardevs**, **dynamic N-console `DisplayMailbox`**, **3-slot `wl_buffer.release` SHM ownership**, and **negotiated SQSH v2** (`262/262` tests passing on Rust 1.100, zero `unsafe` in new modules, zero new crates).

### Added

- **Zero-Copy GPU `ScanoutDMABUF2` + `:9090` Automation Coexistence (`src/wayland/surface.rs`, `src/wayland/mod.rs`, `src/automation.rs`, `src/dbus/display.rs`, `src/main.rs`)**:
  - Tracked `ZwpLinuxDmabufV1` `Format`/`Modifier` advertisements, enforced strict 1–4 plane validation (`fds`/`offsets`/`strides` parity, non-zero strides, crop bounds), and wired `ZwpLinuxBufferParamsV1::Failed` to safely fall back to `ScanoutMap`.
  - Cached `wl_surface.set_opaque_region(full_rect)` per console (`0` steady-state requests) so `AB24`/`AR24` VM surfaces qualify for direct zero-copy scanout without alpha bleed.
  - Bound `ext_image_copy_capture_manager_v1` + `ext_output_image_capture_source_manager_v1` on demand (`#![forbid(unsafe_code)]`, `0%` idle CPU/VRAM) so `ScanoutDMABUF2` zero-copy GPU streaming and `:9090` `/api/v1/screenshot` + `/api/v1/wait-change` coexist cleanly on Smithay (falling back automatically to `ScanoutMap` on compositors without image-copy-capture).
- **Native QEMU D-Bus `org.qemu.usbredir` Chardevs & Split-HID Readiness (`src/dbus/chardev.rs`, `src/dbus/display.rs`, `src/usbredir.rs`)**:
  - Discovers `-chardev dbus,id=...,name=org.qemu.usbredir` objects via `GetManagedObjects`, hands over Unix socketpair FDs via `Chardev.Register(h)`, and attaches HID, DS4 gamepad, and UVC webcam with **zero extra host Unix sockets** (while keeping static `USBREDIR_*_SOCKET` 100% compatible).
  - Tracked `keyboard`/`tablet`/`mouse` readiness, `Notify` wakeups, and transition release independently per HID function (supporting split `keyboard=/a.sock,tablet=/b.sock` configs cleanly).
- **Safe-Rust Selkies 2.3.0 `SKWC` Webcam & D-Bus Mic Hygiene (`src/usbredir.rs`, `src/selkies.rs`, `src/dbus/audio.rs`)**:
  - Implemented a zero-`unsafe` `SKWC` shared-memory webcam reader (`rustix::net::recvmsg` `SCM_RIGHTS` `memfd` + `FileExt::read_at` even-parity seqlock + MJPEG FourCC check + 1-byte doorbells), auto-discovering `{wayland_runtime_dir}/selkies_webcam0.sock` and setting `SELKIES_WEBCAM_PIXEL_FORMAT=MJPEG` + `SELKIES_UI_SIDEBAR_SHOW_WEBCAM=true`.
  - Added zero-allocation atomic audio queue-age telemetry (`max_queue_age_us`) and silenced idle `mic_overruns` when `AudioInListener` capture is inactive.
- **Latest-Frame `DisplayMailbox`, 3-Slot `wl_buffer.release` SHM Ring, Dynamic N-Console & Negotiated SQSH v2 (`src/types.rs`, `src/wayland/`, `src/dbus/display.rs`, `src/fastframe.rs`)**:
  - Replaced 64-event display queues with a dynamic `BTreeMap<u32, ...>` per-console `DisplayMailbox` (up to 8 consoles) gated by monotonic `barrier_gen` against ordered control barriers, plus `VM.ConsoleIDs` discovery and supervised `Console_0..7` listener spawning with cascading `xoff`.
  - Wired 3-slot `InlineShmRing` to real `Dispatch<WlBuffer> Release` tracking + 3-entry `ScanoutMapPool` cache so CPU blits never clobber an unreleased compositor buffer.
  - Added backward-compatible negotiated **SQSH v2** (3-slot `FREE → WRITING → READY → IN_USE → FREE` atomic ownership with seq-validated generation/timestamp snapshots).

### Fixed

- **`ScanoutDMABUF2` `y0_top` Polarity (`src/wayland/surface.rs`)**: Fixed vertical inversion on `virtio-vga-gl` (`y0_top=false` uses `Transform::Normal` + `Flags::empty()`; `y0_top=true` uses `Transform::Flipped180` + inverted damage rects).
- **Windows 11 `usbvideo.sys` UVC 1.10 `ProblemCode=10` (`0xC01F0000`, `src/usbredir.rs`)**: Added the mandatory trailing 1-byte `bmVideoStandards` field to `VC_PROCESSING_UNIT` (`bLength=12`, `vc_total=52`) for `bcdUVC=0x0110` and handled `VC_VIDEO_POWER_MODE_CONTROL`, fixing Windows 11 `Integrated Camera` (`04F2:B604`) startup.
- **Smithay Duplicate `ext_image_copy_capture_session_v1::Event::Done` (`src/wayland/surface.rs`)**: Ignored back-to-back `Done`/`BufferSize`/`ShmFormat` events while a capture frame is already in flight.

### Verified Live Results (RTX 3060 Ti GPU + CPU KVM Hosts)

- **Windows 11 `SQSH` 120 Hz → RTX 3060 Ti NVENC**: **`583.2 / 1000` (`14p/0f/2s PASS`)**, peaking at **`93.5 unique FPS` (`66.25 FPS` 1% low = `6.3×` CPU `x264`, `0.0%` hitches)**, **`14.41 ms` rel / `15.09 ms` track mouse latency** (beating Stock Linux X11 `18.5 ms`), **`S3 = 148.0/150` (`17.43 ms` keydown)**, **`1.32 ms` A/V offset**, **`16.2–19.8%` sidecar CPU**, and **`SSIM 1.0 / PSNR 70.30 dB`**.
- **Linux `virtio-vga-gl` → `ScanoutDMABUF2` → RTX 3060 Ti NVENC + D-Bus HDA**: **All-time green record `636.9 / 1000` (`14p/0f/2s PASS`)** (`60.51 FPS`, **`50.46 FPS` 1% low**, `0.0%` hitches, `motion SSIM 0.9995`, **`15.22 ms` audio gap / `0` drops**, `11.3–16.2%` sidecar CPU), plus live **`ScanoutDMABUF2` + `:9090` `/api/v1/screenshot` coexistence (`HTTP 200`, `1920×1080` RGB PNG in `251 ms`, `0%` idle cost)**.
- **Bit-Exact D-Bus Mic & Webcam Loopback in Windows 11**: `1000.0 Hz` (`16000` peak) mic sine recorded in Windows `Line In` at `peak=15980, est_hz=1000.0` (`0.12%` error); `640×480` `SKWC` MJPEG decoded by Windows Media Foundation `IMFSourceReader` (`Integrated Camera 04F2:B604`, `Status=OK`, exact `460,800 B` NV12 frames).
- **CPU-Only KVM Host (`v1.3` + `qemu-dbus` `v11.1.1-dbus.2`)**: `win-dbus` **`530.0 / 1000` (`14p/0f/2s PASS`)**; `mac-dbus` **`485.6–535.1 / 1000` (`PASS`, `65.53 dB` PSNR, `0` drops)**.

## [1.2.0] - 2026-12-15

Closes the remaining **D-Bus vs. RDP UX and smoothness gap** (HiDPI EDID auto-scaling, debounced zero-flash drag-resize, auto CSS cursor, DWM multi-rect coalescing, PNG clipboard, byte-bounded audio, and `ScanoutDMABUF2` hardening), switches all guest-visible **USB-HID & FreeRDP defaults to realistic generic hardware identities** (zero `"Selkies"`, `"SQ-HID"`, or `1D6B:0109` leaks) with full env + JSON profile overrides, and extends the pure-Rust **`:9090` Host Automation API to `BACKEND=rdp`** (`238/238` tests passing on Rust 1.100).

### Added

- **Generic Hardware Defaults + Configurable USB-HID Profiles (`src/usbredir.rs`, `src/config.rs`)**:
  - Replaced all hardcoded `0x1D6B`, `"Selkies"`, `"SQ-*"`, and `"selkies-ds4-0001"` defaults with `hid-generic`/UVC-safe defaults across Windows, macOS, and Linux (`0x413c:0x2113` Dell `HidComposite`/`Keyboard`, `0x413c:0x301a` Dell `Mouse`, `0x413c:0x2114` Dell `Tablet`, `0x04f2:0xb604` Chicony `Integrated Camera` + random 12-hex serial, `0x04f2:0xb605` Chicony `Composite`, `0x054c:0x09cc` Sony `Gamepad` + random 12-hex serial; `iSerialNumber=0` when serial is empty).
  - Added `USBREDIR_VENDOR_ID`, `USBREDIR_PRODUCT_ID`, `USBREDIR_MANUFACTURER`, `USBREDIR_PRODUCT`, `USBREDIR_SERIAL` (`""`/`"none"`, `"random"`, or explicit), and strict `USBREDIR_PROFILE_FILE` JSON overrides (top-level + per-device sections; precedence: env > per-device JSON > top-level JSON > default).
- **FreeRDP Stealth Hygiene + Pure-Rust IPP 1.1 CUPS Alias (`src/rdp.rs`, `src/config.rs`)**:
  - Defaulted `/printer:` to `HP_LaserJet_Pro_M404n` (`RDP_PRINTER_NAME`), `/drive:` to `Shared` (`RDP_DRIVE_NAME`), and always pass `/client-hostname:WORKSTATION` (`RDP_CLIENT_HOSTNAME`, max 15 chars per NetBIOS/MS-RDPBCGR) so neither `"Selkies"` nor container hostnames leak into guest PnP, Explorer, or `%CLIENTNAME%`.
  - Added a pure-Rust, zero-`unsafe` IPP 1.1 `CUPS-Add-Modify-Printer` (`0x4003`) client over `cups.sock` so custom `RDP_PRINTER_NAME` queues register live inside bundled `cupsd` and PDF printing keeps working out of the box.
- **`AUTOMATION_LISTEN` / `AUTOMATION_SOCKET` under `BACKEND=rdp` (`src/x11_resize.rs`, `src/automation.rs`, `src/main.rs`, `#![forbid(unsafe_code)]`)**:
  - Enabled all 12 automation endpoints under `BACKEND=rdp` (`RDP_DISPLAY_SERVER=x11`; fail-closed on `wayland`) using on-demand banded X11 `GetImage` (`<= 256` rows/band, clamped for 5K+ widths, 0% idle CPU) and dual-path input injection (`USBREDIR_INPUT_SOCKET` when ready, pure-Rust X11 `XTEST` `FakeInput` fallback).
- **D-Bus RDP-Parity UX & Performance (`src/dbus/`, `src/wayland/`, `src/selkies.rs`, `src/fastframe.rs`)**:
  - HiDPI `scale_120` → physical `width_mm`/`height_mm` EDID propagation + `wp_viewport` Retina scaling.
  - 175 ms debounced drag-resize + 300 ms `Console_0` `Disable` hold (zero black flashes during mode switches), plus automatic `Console_1` `xoff` updates on primary-only resize.
  - `QEMU_HW_CURSOR=auto` (per-console `FastFrameActivity` bitmask; never suppresses explicit `QEMU_HW_CURSOR=on`), DWM multi-rect damage coalescing, `image/png` D-Bus clipboard with per-selection serial/generation guards and nonblocking `AsyncFd` Wayland writes.
  - Pre-spawned `pacat` (`12/4 ms`), byte-bounded `PcmDropOldestQueue` (`7_680 B` / `16` chunks, hard-trimming oversized singletons), `PACAT_PIPE_BYTES = 8_192`, and phase-aligned absolute 1 ms USB HID polling deadlines (`src/usbredir.rs`).
  - Documented optional companion [`anvilsong/qemu-dbus`](https://github.com/anvilsong/qemu-dbus) drop-in binary & flags in `README.md`.

### Fixed

- **Zero-Copy Scanout Preservation (`src/selkies.rs`)**: Fixed `CAPTURE_CURSOR=1` inversion that forced Pixman software cursor readback and triggered mid-session display reconfigurations; restored `CAPTURE_CURSOR=0` with `SELKIES_USE_BROWSER_CURSORS=true`.
- **`ScanoutDMABUF2`, `SQSH`, & `Disable`-Hold Hardening**: Awaited initial Wayland globals roundtrip (bounded 500 ms) before D-Bus registration, translated offset DMA-BUF crop damage by `(crop_x, crop_y)`, fixed `UpdateDMABUF` ack/timeout ordering, forced full-frame damage on `SQSH` sequence gaps, skipped zero-dirty keepalive damage only on consecutive sequences, and reset `xdg-shell` configure state on unmap after hold expiry.

### Verified Live Results

- **macOS 14.8.9 Sonoma (SIP ON, with companion `qemu-dbus` `0009` zero-copy `ScanoutMap` + `memcpy`)**: **All-time record `535.1 / 1000` (`16/16` PASS, `+86.4` vs. baseline)** — `track@250Hz lag = 24.53 ms`, `drag max freeze = 103.53 ms`, `av_off = 10.61 ms`, `interactive p50 = 79.17 ms` (`-60.0 ms`), `PSNR = 63.31 dB` (`SSIM = 1.0`).
- **Windows 11 (`BACKEND=dbus` + `SQSH` + `1000 Hz` HID + `qemu-dbus` `0007`/`0010`)**: **`519.9 / 1000` (`16/16` PASS)**, `0` S5 audio drops, `0.0 ms/hr` audio clock drift, `av_off = 124.2 ms` (`-737 ms`), `S6 PSNR = 63.69–64.02 dB` (`SSIM = 1.0`).
- **Windows 11 Stealth & RDP Automation**: Default `USB\VID_413C&PID_2113` and overridden `USB\VID_046D&PID_C52B\A1B2C3D4E5F6` enumerated with zero `"Selkies"`/`"SQ-HID"`/`1D6B` in `Win32_PnPEntity`; live IPP CUPS alias persisted `<Printer HP_LaserJet_Pro_M404n>` with zero `"Selkies"` in `Win32_Printer`; `BACKEND=rdp` `:9090` verified `/api/v1/info`, `1920x1080` PNG `/api/v1/screenshot`, and `XTEST` input.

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
