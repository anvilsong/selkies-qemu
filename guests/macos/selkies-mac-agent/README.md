<!-- SPDX-License-Identifier: Apache-2.0 -->
# selkies-mac-agent

`selkies-mac-agent` is an Apache-2.0 user-space macOS 13+ guest agent. It runs
inside the logged-in desktop session and exchanges video, audio, clipboard,
resize, and heartbeat messages with the sidecar over one SQFF v1 TCP connection.
Console 0 can alternatively publish video into an SQSH ivshmem-plain region.
Runtime dependencies are Apple system frameworks only.

## Build, test, and install

```sh
make clean all
make test
sudo make install       # /usr/local/bin/selkies-mac-agent only
sudo make uninstall     # remove that binary only
```

For the HAL plus per-user LaunchAgent installation, use `../install.sh` and
`../uninstall.sh` instead. The build creates separate x86_64/arm64 objects and
executables, combines them into `build/selkies-mac-agent`, ad-hoc signs it, and
runs `codesign --verify --strict`. Flags include `-Wall -Wextra -Werror` and
`-mmacosx-version-min=13.0`.

`make test` runs `--self-test`, `--probe`, `--version`, and `--check --no-video`
natively; on Apple Silicon it repeats all four through `arch -x86_64` Rosetta.

## Command line

```text
selkies-mac-agent --host <sidecar-host> [options]
```

`--host` is required only for normal operation, not for `--version`, `--probe`,
`--check`, or `--self-test`.

| Option | Meaning |
|---|---|
| `--host <name>` | Sidecar DNS name or address. |
| `--port <n>` | Sidecar TCP port, 1–65535; default 47100. |
| `--fps <n>` | Capture rate, 1–120; default 60. |
| `--width <n>` | Virtual display width in points, 320–8192; default 1920. |
| `--height <n>` | Virtual display height in points, 200–8192; default 1080. |
| `--hidpi` | Use 2x backing pixels. Backing width and height may not exceed 8192, so logical dimensions are limited to 4096 in this mode. |
| `--second-display` | Create console 1 with a distinct virtual display identity. |
| `--no-virtual-display` | Capture the existing main display instead of creating one; console 1 is disabled. |
| `--no-video` | Audio + bidirectional clipboard only (no Screen Recording TCC required); disables virtual displays, ScreenCaptureKit capture, and SQSH. |
| `--strict-video` | Do not automatically fall back to `--no-video` when Screen Recording permission is absent or SCStream returns `-3801`. |
| `--no-audio` | Disable speaker and microphone bridging and ScreenCaptureKit audio capture. |
| `--shm <path>` | Publish console 0 to an existing SQSH device/file. Production never creates a missing path; an undersized existing regular file is grown. |
| `--spk-port <n>` | Read HAL speaker PCM from loopback TCP port `n`; default 47101. Setting the option also selects HAL speaker bridging in video mode. |
| `--mic-port <n>` | Write HAL microphone PCM to loopback TCP port `n`; default 47102. |
| `--spk-sock <path>` | Legacy HAL speaker Unix socket; also selects HAL speaker bridging. |
| `--mic-sock <path>` | Legacy HAL microphone Unix socket. A corresponding `--*-port` option selects TCP again. |
| `--log-file <path>` | Append diagnostics to this file. Rotate before exceeding 5 MiB and retain one `.1` backup (5 MiB × 2); no `.2` file is created. |
| `--probe` | Print runtime class/selector availability and exit. No display, shareable-content enumeration, general pasteboard, TCC prompt, or audio stream is touched. |
| `--check` | Print preflight diagnostics and exit; details below. |
| `--version` | Print `selkies-mac-agent 1.1.0` and exit. |
| `--self-test` | Run deterministic unit and loopback tests and exit. |
| `--help` | Print command help and exit. |

The default video configuration captures system audio through ScreenCaptureKit.
Selecting `--spk-port`/`SELKIES_SPK_PORT` or `--spk-sock` instead reads the HAL
virtual speaker. `--no-video` always enables the HAL speaker bridge unless
`--no-audio` is present. The microphone bridge is active by default whenever
audio is enabled. HAL speaker messages are exact 960-byte/5 ms chunks; one
silent chunk primes a newly connected bridge.

### Environment defaults

Explicit CLI values take precedence:

| Variable | Equivalent/default |
|---|---|
| `SELKIES_HOST` | `--host`; unset by default. |
| `SELKIES_PORT` | `--port`; 47100. |
| `SELKIES_FPS` | `--fps`; 60. |
| `SELKIES_WIDTH` | `--width`; 1920. |
| `SELKIES_HEIGHT` | `--height`; 1080. |
| `SELKIES_NO_VIDEO` | `1/true/yes/on` enables no-video, `0/false/no/off` disables it (case-insensitive). |
| `SELKIES_SPK_PORT` | `--spk-port`; 47101. Setting it also selects HAL speaker bridging in video mode. |
| `SELKIES_MIC_PORT` | `--mic-port`; 47102. |
| `SELKIES_LOG_FILE` | `--log-file`; unset by default. |

Invalid nonempty numeric/boolean environment values are rejected instead of
silently selecting a different configuration.

## Screen Recording and runtime recovery

Video requires **System Settings → Privacy & Security → Screen Recording**.
Startup preflight and `SCStreamErrorDomain` error `-3801` print those setup
instructions. Unless `--strict-video` is present, the agent stops capture,
releases virtual displays and SQSH state, and continues in `--no-video` (audio + clipboard)
mode without dropping the sidecar connection. After granting permission,
restart the agent to re-enable video. A video-enabled, non-strict startup calls
`CGRequestScreenCaptureAccess()` when preflight is denied so macOS can present
the permission onboarding; `--no-video`, `--probe`, and `--check --no-video` do
not request it.

Transient `SCStream` stops receive at most three automatic recovery attempts,
with 1, 2, and 4 second delays. Permission errors do not consume these retries.
Resizing beyond the current virtual-display maximum recreates the display and
restarts capture with a fresh `SCContentFilter` for the new display ID.

Clipboard polling, image conversion, hashing, and SQFF sends run on a dedicated
serial queue, not the main RunLoop. Video pixel buffers are unlocked after
dirty-tile encoding and previous-frame copying, before any SQSH-return handling
or socket send. Keyframe requests are atomic.

## Preflight and logs

`--check` reports:

- agent and macOS versions and `/usr/bin/csrutil status` (SIP);
- `/Library/Audio/Plug-Ins/HAL/SelkiesAudio.driver` presence;
- Screen Recording preflight, skipped with `--no-video`;
- `CGVirtualDisplay`, ScreenCaptureKit/CoreAudio, and NSPasteboard runtime API
  probes without creating displays or streams;
- optional sidecar reachability when `--host`/`SELKIES_HOST` is set. This opens
  a TCP connection and closes it without sending data.

`--check` never connects to speaker or microphone ports. Missing HAL or TCC is
reported as a warning because audio-only fallback is valid; unavailable required
video APIs fail a video check, and an explicitly configured unreachable sidecar
fails the check. `--strict-video` also requires granted TCC.

`--log-file` diagnostics are mutex-serialized and rotated at 5 MiB with one
backup. The supplied LaunchAgent adds `--log-file`; its separate early-output
file is `/tmp/selkies-mac-agent.launchd.log`.

## Protocol and backpressure limits

SQFF v1 uses a 32-byte little-endian header followed by `payload_len` bytes:

```text
0 "SQFF" | 4 version=1 | 5 msg_type | 6 console_idx | 7 flags
8 width | 12 height | 16 stride | 20 seq | 24 payload_len | 28 rect_count
```

| Type | Name | Direction | Payload and limit |
|---|---|---|---|
| 1 | FrameRawBGRA | guest→sidecar | `height*stride` BGRA bytes. |
| 2 | FrameLz4Tiles | guest→sidecar | `[x,y,w,h,compressed_len]` + raw LZ4 block per dirty tile. |
| 3 | ClipboardText | both | UTF-8, at most 16 MiB. |
| 4 | ClipboardPng | both | PNG bytes, at most 16 MiB. |
| 5 | AudioOutPcm48k | guest→sidecar | 48 kHz stereo s16le, at most 1 MiB; HAL path emits 960 bytes. |
| 6 | AudioInPcm48k | sidecar→guest | 48 kHz stereo s16le, at most 1 MiB. |
| 7 | ResizeCmd | sidecar→guest | Empty; dimensions and console are in the header. |
| 8 | Heartbeat | both | Empty; agent sends one per second. |

Every video frame is limited to 8192 pixels in either dimension and a 64 MiB
payload. The encoder rejects excess dimensions/raw sizes before allocation, and
the outbound sink validates the completed header before sending. Oversized
frames are logged and dropped without disconnecting the sidecar. Generic inbound
payloads are capped at 64 MiB, with the tighter type-specific limits above.
Tiles are at most 64×64; incompressible input falls back to a raw keyframe.

Non-audio sends have a 2000 ms total wall-clock budget shared by header and
payload. Audio sends have a 200 ms budget. `ETIMEDOUT`/`EAGAIN` before any header
byte drops only that audio chunk and increments a counter. Hard socket errors
or any mid-message timeout shut down the socket so the reader can reconnect
without TCP framing desynchronization.

### SQSH

The 64-byte SQSH header contains magic/version, atomic sequence and active slot,
console/dimensions/stride, pixel format, page-aligned slot offsets/size, and the
dirty rectangle. The writer copies into the inactive slot, publishes metadata,
then flips the slot and sequence with release ordering. Video dimensions and
the 64 MiB payload limit apply to SQSH as well as TCP. `sqsh_open()` requires an
existing path; only the self-test uses `sqsh_open_create()` for its fixture.

## LaunchAgent template

`com.selkies.mac-agent.plist` targets `/usr/local/bin/selkies-mac-agent`, uses
`--spk-port 47101 --mic-port 47102`, and supports `--log-file`. It contains no
legacy Unix-socket argument. Replace `__SIDECAR_HOST__`, `__SIDECAR_PORT__`,
`__LOG_FILE__`, and optionally the `__NO_VIDEO_OPTION__` comment marker, then
bootstrap in the logged-in user's `gui/<uid>` domain. `../install.sh` performs
these substitutions and validates the resulting plist.

## Self-test coverage

The eleven test groups cover: LZ4 spec/interoperability and 40k mutation cases;
exact SQFF headers; 16 MiB clipboard, 8192 px/64 MiB video, and 1 MiB audio caps;
bit-exact dirty tiles; SQSH publishing and no-create behavior; bidirectional
loopback TCP; exact 960-byte audio framing and pre-header timeout recovery;
pasteboard echo suppression and oversized PNG rejection; CLI/environment/
`--version` parsing; 5 MiB × 2 log rotation; and runtime API availability.
