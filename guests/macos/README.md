<!-- SPDX-License-Identifier: Apache-2.0 -->
# Selkies macOS guest helper

This directory contains the optional Apache-2.0 user-space `selkies-mac-agent`
helper for macOS 13.0+ (bidirectional UTF-8/PNG clipboard sync and optional
`CGVirtualDisplay` management).

## Zero-Agent Replacements (Preferred on macOS 12–15, SIP ON)

Video capture and bidirectional audio no longer require any custom macOS kext,
CoreAudio HAL plug-in, or ScreenCaptureKit agent — both `SelkiesAudio.driver`
and `SQFF` capture have been retired in favor of native Apple in-box drivers
and QEMU D-Bus zero-copy `ScanoutMap`:

- **Audio (`AppleVirtIOSound.driver`, zero HAL)**:
  ```bash
  -audiodev dbus,id=snd0,timer-period=5000,nsamples=720 \
  -device virtio-sound-pci,audiodev=snd0,streams=2
  ```
  macOS natively binds `/System/Library/Audio/Plug-Ins/HAL/AppleVirtIOSound.driver`
  (`Apple Virtual Sound Device`, 2ch output + 2ch input @ `48 kHz`) with SIP ON.
- **Display — Native 10-Mode Dynamic Resize up to 5K @ 85 Hz (`AppleBochVGAFB`, zero kext)**:
  ```bash
  -device VGA,vgamem_mb=64,edid=on,xres=1920,yres=1080 \
  -global VGA.force-shadow=on
  ```
  macOS natively loads Apple's signed `AppleVirtualGraphics.kext`
  (`AppleBochVGAFB`), clears `IOFB0Hz`, and exposes 10 live display modes up to
  5K (`5120×2880 @ 85 Hz`) + 2× Retina HiDPI.
- **Display — Peak Fixed-1080p Software FPS (`vmware-svga`)**:
  ```bash
  -vga vmware -global vmware-svga.force-shadow=on
  ```
  Delivers peak non-Metal software `WindowServer` full-screen motion (`29.1 FPS`)
  over `qemu-dbus` zero-copy `ScanoutMap`.

## Install (`selkies-mac-agent` Clipboard Helper)

Run from the logged-in macOS desktop user. The script builds and verifies the
universal `x86_64 + arm64` binary, installs `/usr/local/bin/selkies-mac-agent`,
and bootstraps the user's LaunchAgent (no Screen Recording TCC permission
required):

```sh
./install.sh --host sidecar.example --port 47100
```

`--port` defaults to `47100`. `--prebuilt` skips rebuilding and verifies the
existing `build/` artifact. Application diagnostics rotate at 5 MiB with one
backup in `~/Library/Logs/selkies-mac-agent.log{,.1}`.

Remove the LaunchAgent and binary:

```sh
./uninstall.sh
```

## Build and verify

Apple Clang and the macOS SDK are required. On Apple Silicon, install Rosetta
to run the `x86_64` test pass.

```sh
make -C selkies-mac-agent clean all test
codesign --verify --strict selkies-mac-agent/build/selkies-mac-agent
bash -n install.sh uninstall.sh
shellcheck install.sh uninstall.sh  # when installed
```
