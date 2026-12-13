<!-- SPDX-License-Identifier: Apache-2.0 -->
# SelkiesAudio.driver

`SelkiesAudio.driver` is an Apache-2.0 CoreAudio `AudioServerPlugIn`, written
from scratch against the public `<CoreAudio/AudioServerPlugIn.h>` API. It has no
KEXT, external dependency, or third-party audio code, and loads into
`coreaudiod` with SIP enabled. Minimum macOS version is 13.0.

| Device | UID | Data path |
|---|---|---|
| Selkies Virtual Microphone | `com.selkies.audio.mic` | Loopback TCP 47102, s16le stereo → lock-free ring → Float32 `ReadInput` |
| Selkies Virtual Speaker | `com.selkies.audio.speaker` | Float32 `WriteMix` → s16le stereo lock-free ring → nonblocking loopback TCP 47101 |

Both devices use 48 kHz, two-channel interleaved Float32 at the CoreAudio
interface. Microphone conversion is `s16 / 32768`; speaker conversion clips to
s16 range and maps NaN to zero. The agent writes sidecar `AudioInPcm48k`
(type 6) to the microphone and forwards speaker PCM as `AudioOutPcm48k`
(type 5), normally in exact 960-byte/5 ms messages. SQFF audio payloads are
capped at 1 MiB by the agent.

Both HAL listeners bind only to `INADDR_LOOPBACK`, with `TCP_NODELAY` on accepted
sockets. Override ports with `SELKIES_AUDIO_MIC_PORT` and
`SELKIES_AUDIO_SPK_PORT`; valid values are 1–65535 and invalid/missing values
use the defaults. These HAL variables are distinct from the agent's
`SELKIES_MIC_PORT` and `SELKIES_SPK_PORT`.

## Framing, clocking, and diagnostics

- `ringbuf.[ch]` is a lock-free SPSC stereo ring with 65536 frames (~1.36 s).
  It performs no allocation or mutex locking on the real-time thread. Underruns
  zero-fill; overruns drop the oldest complete frames. Atomic counters record
  both conditions.
- `pcm_writer.[ch]` bounds every speaker socket operation to four nonblocking
  sends. If a short write ends inside a four-byte stereo frame, the client
  retains only the unsent 1–3 byte tail and completes it before any newer
  frame. While that tail is stalled, only whole new frames are dropped. Thus
  backpressure can lose audio frames but can never swap L/R byte alignment.
  Microphone reads similarly retain 0–3 bytes across TCP reads.
- A newly accepted speaker client replaces prior speaker clients and trims
  backlog to 480 frames (10 ms). Residual state is reset on accept and close.
- Speaker `EAGAIN` events, short writes, and dropped whole-frame counts are
  aggregated atomically. Once per second the bridge logs non-zero counter
  deltas, plus speaker/mic ring overruns and underruns. Set
  `SELKIES_AUDIO_DEBUG=1` in the `coreaudiod` environment to log the snapshot
  every second even when all deltas are zero.
- Zero timestamps use a `mach_absolute_time()` timeline with a 16384-frame
  period. `StartIO` publishes a new anchor and seed through an atomic seqlock;
  `GetZeroTimeStamp` derives the period count from one consistent snapshot.
  There is no mutex on the real-time read path, and restart seeds let CoreAudio
  discard stale clock state.
- Read-only custom property `'srbf'` returns the current ring fill as a
  `CFNumber`.

`Info.plist` registers factory `6E1B5C2A-8F43-4D0B-9C7E-3A1F2D5B8C64` for
`kAudioServerPlugInTypeUUID` and sets `AudioServerPlugIn_Network=true` so the
`coreaudiod` sandbox permits loopback IPC.

## Build, test, install, uninstall

```sh
make clean all
make test
sudo make install
sudo make uninstall
```

The Makefile detects uid 0, so `sudo make install` does not prepend a second
`sudo`; a non-root invocation uses `sudo` for system commands. Installation
copies the bundle to `/Library/Audio/Plug-Ins/HAL/SelkiesAudio.driver`, applies
`root:wheel`, executable directories/binary (0755), readable plist (0644), and
restarts `coreaudiod`. Uninstall removes the bundle and restarts `coreaudiod`.
Use `../install.sh` to install both this HAL and the configured agent
LaunchAgent.

Build output is a universal x86_64/arm64 bundle, ad-hoc signed and checked with
`codesign --verify --strict`. Compilation uses `-Wall -Wextra -Werror` and
`-mmacosx-version-min=13.0`. On Apple Silicon, `make test` executes the same
universal test binary natively and under `arch -x86_64` Rosetta.

`test_hal` loads the real built bundle through `CFPlugIn`, exercising the
registered factory and complete driver interface. Its 95 assertions per
architecture cover:

1. Ring round trips, wraparound, drop-oldest overruns, zero-filled underruns,
   counter increments, trimming, and a 3M-frame concurrent stress test with no
   torn/out-of-order frames.
2. Deterministic scripted partial sends: misaligned tails across `EAGAIN`,
   aligned short writes, recovery, exact stereo byte alignment, and drop/
   backpressure/short-write counters.
3. Full lifecycle and properties, loopback mic/speaker PCM with misaligned TCP
   reads, exact PCM conversion, zero-timestamp advancement, 200 concurrent
   StartIO/StopIO restart cycles with seqlock consistency checks, counter
   behavior, and listener shutdown.
