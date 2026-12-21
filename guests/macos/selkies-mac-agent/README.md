<!-- SPDX-License-Identifier: Apache-2.0 -->
# selkies-mac-agent

`selkies-mac-agent` is a lightweight Apache-2.0 user-space macOS 13+ guest
helper for bidirectional UTF-8 text and PNG image clipboard synchronization
(`NSPasteboard`, up to 16 MiB with FNV-1a echo suppression) and optional
`CGVirtualDisplay` management. Runtime dependencies are Apple system frameworks
only (`Foundation`, `AppKit`, `CoreGraphics`) — no Screen Recording TCC
permission and no CoreAudio HAL are required.

Video capture (`SQFF`/`ScreenCaptureKit`) and virtual audio (`SelkiesAudio.driver`)
have been retired because QEMU D-Bus zero-copy `ScanoutMap` (`-global VGA.force-shadow=on`
for `AppleBochVGAFB` 10-mode 5K@85Hz, or `-global vmware-svga.force-shadow=on`
for peak fixed-1080p software FPS) and `-device virtio-sound-pci,audiodev=snd0,streams=2`
(`AppleVirtIOSound.driver`) handle both natively with SIP ON and zero guest agents.

## Build, test, and install

```sh
make clean all
make test
sudo make install       # /usr/local/bin/selkies-mac-agent only
sudo make uninstall     # remove that binary only
```

For per-user LaunchAgent installation, use `../install.sh` and `../uninstall.sh`.
The build creates separate `x86_64` and `arm64` slices, combines them into
`build/selkies-mac-agent`, ad-hoc signs the universal binary, and verifies it
with `codesign --verify --strict` and `plutil -lint`.

## Command line

```text
selkies-mac-agent --host <sidecar-host> [options]
```

`--host` is required only for normal operation, not for `--version`, `--probe`,
`--check`, or `--self-test`.

| Option | Meaning |
|---|---|
| `--host <name>` | Sidecar DNS name or address (`SELKIES_HOST`). |
| `--port <n>` | Sidecar TCP port, 1–65535; default `47100` (`SELKIES_PORT`). |
| `--virtual-display` | Opt-in `CGVirtualDisplay` creation (default off; prefer QEMU `VGA=std` / `vmware-svga`). |
| `--width <n>` | Virtual display width in points, 320–8192; default `1920` (`SELKIES_WIDTH`). |
| `--height <n>` | Virtual display height in points, 200–8192; default `1080` (`SELKIES_HEIGHT`). |
| `--fps <n>` | Virtual display refresh rate, 1–120; default `60` (`SELKIES_FPS`). |
| `--hidpi` | Use 2× backing pixels for `--virtual-display`. |
| `--second-display` | Create console 1 alongside console 0 when `--virtual-display` is enabled. |
| `--log-file <path>` | Append diagnostics with 5 MiB × 2 rotation (`SELKIES_LOG_FILE`). |
| `--probe` | Print `NSPasteboard` and `CGVirtualDisplay` runtime availability and exit. |
| `--check` | Print macOS/SIP versions, runtime API probe, and optional sidecar reachability. |
| `--version` | Print `selkies-mac-agent 1.2.0` and exit. |
| `--self-test` | Run deterministic unit tests (wire framing, clipboard echo suppression, log rotation). |
| `--help` | Print command help and exit. |
