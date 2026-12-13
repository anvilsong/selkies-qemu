<!-- SPDX-License-Identifier: Apache-2.0 -->
# selkies-mac-agent

User-space macOS guest agent for selkies-qemu. It runs inside the macOS guest's
logged-in session and talks to the selkies-qemu sidecar over a single TCP
connection using the **SQFF v1** framing. It can also publish video through an
**SQSH** shared-memory region (ivshmem-plain).

| Feature | Implementation |
|---|---|
| Virtual displays | Private `CGVirtualDisplay` API, 60–120 Hz, HiDPI (2x backing), live resize via `applySettings:`, optional second screen (`console_idx=1`, distinct `serialNum`, non-zero `vendorID`) |
| Video | `ScreenCaptureKit` at up to 120 FPS, BGRA, `queueDepth=3`, 64×64 dirty tiles, pure-C LZ4 raw blocks (`msg_type=2`), raw fallback (`msg_type=1`), or SQSH shared memory |
| Audio out | `ScreenCaptureKit` system audio at 48 kHz stereo by default, or `SelkiesAudio.driver` speaker PCM over loopback TCP (`--spk-port`, default `47101`). Sent as exact 960-byte / 5 ms `msg_type=5` messages |
| Audio in | `msg_type=6` PCM is forwarded to the `SelkiesAudio.driver` virtual microphone over loopback TCP (`--mic-port`, default `47102`) |
| Clipboard | `NSPasteboard` UTF-8 text (`msg_type=3`) and PNG (`msg_type=4`) in both directions. A `changeCount` check plus an FNV-1a payload hash stops content the sidecar sent from being echoed back |

Runtime dependencies are system frameworks only. Minimum macOS version is 13.0.
The HAL listeners and default agent audio connections use `INADDR_LOOPBACK`
with `TCP_NODELAY`. Legacy `--mic-sock` and `--spk-sock` Unix-socket options
remain available for older driver bundles; specifying a port option selects
TCP instead.

## Build & test

```sh
make all     # build/selkies-mac-agent-{x86_64,arm64} + universal build/selkies-mac-agent
make test    # --self-test and --probe, native arm64 AND `arch -x86_64` (Rosetta)
make clean
```

Flags: `-O2 -fobjc-arc -Wall -Wextra -Werror -mmacosx-version-min=13.0`.
The universal binary is ad-hoc signed and verified.

`--self-test` is deterministic and runs headless. It covers:

1. The LZ4 codec: round trips on empty, 1/12/13-byte, all-zeros, repeating-pattern, UI-tile, incompressible and max-offset (65535) inputs. It enforces the MFLIMIT and LASTLITERALS rules, decodes a spec vector, rejects corrupt streams, and runs a 40k-iteration mutation fuzz that checks no bytes are written past the end of the output buffer.
2. The exact SQFF 32-byte little-endian header bytes.
3. The tile differencer: keyframe, identical frame (0 tiles), a single 64×64 tile, a partial edge tile and the raw fallback. Every case is decoded and must match bit for bit.
4. SQSH double buffering through a separate reader mapping: slot 0→1→0, monotonic `seq`, pixel-exact data.
5. A loopback TCP (`INADDR_LOOPBACK`) exchange of all eight message types, both directions, with a non-blocking receiver.
6. Float-to-s16 conversion, virtual-mic forwarding through a loopback TCP listener, and exact 960-byte speaker chunking with a retained sub-chunk remainder.
7. Clipboard echo suppression, using a private `pasteboardWithUniqueName` pasteboard.
8. `--no-video` parsing, default speaker/microphone ports, custom port parsing, and invalid-port rejection.
9. The runtime API probe.

`--probe` only checks classes and selectors. It never creates a display, never
starts a stream, never enumerates shareable content and never reads the general
pasteboard, so it cannot trigger a Screen Recording or pasteboard privacy prompt.

## Run

Normal display, capture, clipboard, and audio mode:

```sh
selkies-mac-agent --host <sidecar-host> --port 47100 --fps 120 --width 1920 --height 1080 --hidpi \
                  [--second-display] [--shm /path/to/region] [--spk-port 47101] [--mic-port 47102]
```

The first capture-enabled run asks for **Screen Recording** permission
(System Settings → Privacy & Security).

Audio-only mode without any Screen Recording TCC requirement:

```sh
selkies-mac-agent --no-video --host <sidecar-host> --port 47100 \
                  --spk-port 47101 --mic-port 47102
```

`--no-video` skips virtual-display creation, SQSH setup, `SelkiesCapture` /
`SCStream`, and general-pasteboard startup. It keeps the sidecar link,
speaker and microphone TCP bridges, and once-per-second heartbeat running.
Speaker bridging is enabled by default in this mode; `--no-audio` disables
both audio directions. Every speaker message contains exactly 960 bytes (240
stereo frames, 5 ms). One silent 5 ms message primes the sidecar's lazy audio
sink when the speaker bridge connects. Audio sends have a 200 ms bounded
timeout; a stall closes the sidecar link so the normal reconnect logic can recover.

`com.selkies.mac-agent.plist` is a LaunchAgent template: replace
`__SIDECAR_HOST__`, copy it to `~/Library/LaunchAgents/`, then run
`launchctl bootstrap gui/$(id -u) <plist>`.

## Wire contract

### SQFF v1 (32-byte LE header, then `payload_len` bytes)

```
0 magic "SQFF" | 4 version=1 | 5 msg_type | 6 console_idx | 7 flags(bit0=keyframe)
8 width | 12 height | 16 stride(=width*4) | 20 seq | 24 payload_len | 28 rect_count
```

| msg_type | name | direction | payload |
|---|---|---|---|
| 1 | FrameRawBGRA | guest→sidecar | `height*stride` BGRA bytes |
| 2 | FrameLz4Tiles | guest→sidecar | `rect_count` × `[x,y,w,h,comp_len:u32 LE][LZ4 raw block]`. Each block decodes to exactly `w*h*4` bytes. There is no frame header and no size prefix |
| 3 | ClipboardText | both | UTF-8 |
| 4 | ClipboardPng | both | PNG file bytes |
| 5 | AudioOutPcm48k | guest→sidecar | 48 kHz stereo s16le interleaved; HAL bridge emits exactly 960 bytes per message |
| 6 | AudioInPcm48k | sidecar→guest | 48 kHz stereo s16le, forwarded to `SelkiesAudio.driver` |
| 7 | ResizeCmd | sidecar→guest | none (`width`, `height`, `console_idx` in header) |
| 8 | Heartbeat | both | none (the agent sends one per second) |

Tiles are 64×64; tiles on the right and bottom edges are smaller. If the
compressed tiles would be larger than a raw frame, the agent sends
`FrameRawBGRA` instead, with the keyframe flag set. Payloads larger than
256 MiB are rejected.

### SQSH (64-byte LE header at offset 0 of the shared region)

```
0 "SQSH" | 4 version=1 | 8 seq (atomic) | 12 active_slot (atomic) | 16 console_idx
20 width | 24 height | 28 stride | 32 pixman_format (0 = PIXMAN_X8R8G8B8)
36 slot0_offset (>= 4096) | 40 slot1_offset | 44 slot_size (page aligned)
48 dirty_x | 52 dirty_y | 56 dirty_w | 60 dirty_h
```

The writer copies the frame into slot `1 - active_slot` and issues a release
fence. It then updates `width`, `height`, `stride`, `pixman_format`, and the
dirty rectangle, stores `active_slot` with release ordering, and finally
increments `seq` with release ordering (matching `src/fastframe.rs`
`SqshHeader`). A reader loads `seq` and `active_slot` with acquire ordering
and reads the active slot.

## Files

`sqff.[ch]` (wire format, LZ4, tiles, SQSH, TCP), `display.[hm]`, `capture.[hm]`,
`clipboard.[hm]`, `main.m` (CLI, runtime, self-test), `Makefile`,
`com.selkies.mac-agent.plist`.
