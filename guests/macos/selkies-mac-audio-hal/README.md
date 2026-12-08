<!-- SPDX-License-Identifier: Apache-2.0 -->
# SelkiesAudio.driver

A CoreAudio `AudioServerPlugIn` written in pure C under Apache-2.0. It is
written from scratch against the public `<CoreAudio/AudioServerPlugIn.h>` API
and has no third-party code, no external dependencies and no KEXT. It loads
into `coreaudiod` with SIP enabled.

It exposes two virtual devices. Both run at 48 kHz with 2-channel
interleaved Float32 (the canonical HAL format):

| Device | UID | Direction | Data path |
|---|---|---|---|
| Selkies Virtual Microphone | `com.selkies.audio.mic` | input | Unix socket `/tmp/selkies-audio-mic.sock` (s16le stereo) → lock-free ring → `ReadInput` converts s16 to Float32 (`s/32768`) |
| Selkies Virtual Speaker | `com.selkies.audio.speaker` | output | `WriteMix` converts Float32 to s16 (clipped, NaN→0) → lock-free ring → streamed to every client of `/tmp/selkies-audio-spk.sock` |

`selkies-mac-agent` writes the sidecar's `AudioInPcm48k` (`msg_type=6`) PCM
into the microphone socket. With `--spk-sock` it can also read the speaker
socket and send that audio as `AudioOutPcm48k`, so the guest's audio output
does not need QEMU `usb-audio`.

## Design

- **`ringbuf.[ch]`**: a lock-free single-producer/single-consumer ring of
  `int16_t` stereo frames. Capacity is 65536 frames, about 1.36 s at 48 kHz.
  It uses `<stdatomic.h>` acquire/release with 64-bit monotonic indices, and
  takes no mutexes and makes no allocations on the real-time I/O thread. On
  underrun it fills the missing part with silence. On overrun it drops the
  oldest frames: the producer moves the read index forward with a CAS, and
  the consumer checks its copy with a CAS and retries if it lost the race.
- **`selkies_hal.c`**:
  - The full `AudioServerPlugInDriverInterface` vtable.
  - The `SelkiesAudioCreate` CFPlugIn factory.
  - A socket bridge thread that uses non-blocking `poll()`. It re-binds on
    failure, accepts clients again at any time, keeps frames aligned across
    partial reads, and trims a new speaker client's backlog to 100 ms.
  - A zero-timestamp clock derived only from `mach_absolute_time()` and
    `mach_timebase_info()`, with a period of 16384 frames, so it does not
    drift.
  - Read-only custom property `'srbf'` (CFNumber): the number of frames
    currently buffered in the ring.
- **`Info.plist`**:
  - `CFPlugInTypes` = `443ABAB8-E7B3-491A-B985-BEB9187030DB`
    (`kAudioServerPlugInTypeUUID`).
  - Factory `6E1B5C2A-8F43-4D0B-9C7E-3A1F2D5B8C64` → `SelkiesAudioCreate`.
  - `AudioServerPlugIn_Network = true`, so the `coreaudiod` sandbox allows
    socket IPC.

The socket paths can be overridden with the `SELKIES_AUDIO_MIC_SOCK` and
`SELKIES_AUDIO_SPK_SOCK` environment variables. The tests use this. Both
sockets are stream sockets created with mode `0666`, because `coreaudiod`
runs as `_coreaudiod` while the agent runs as the logged-in user.

## Build, test, install

```sh
make all      # universal (x86_64 + arm64) build/SelkiesAudio.driver, ad-hoc signed + verified
make test     # test_hal natively (arm64) and under `arch -x86_64`
sudo make install   # copies to /Library/Audio/Plug-Ins/HAL and restarts coreaudiod
make clean
```

`test_hal` loads the **built bundle** through `CFPlugIn`, so it also checks
the `Info.plist` factory registration. It checks:

1. **The ring buffer.** An empty read returns silence. It also covers a round
   trip, wraparound, overrun drop-oldest (including writes larger than the
   capacity), underrun partial fill plus zero padding, and trim. A concurrent
   SPSC stress test of 3M frames, with the producer deliberately overrunning,
   must produce no torn or out-of-order frames.
2. **The driver lifecycle**, in this order:
   - `SelkiesAudioCreate` → `QueryInterface` (including `E_NOINTERFACE` for
     an unknown UUID) → `Initialize` with a stub host.
   - Enumerate both devices by name and UID, and check
     `TranslateUIDToDevice`, per-scope streams, 48000 Hz, the 2-ch Float32
     format, and that 44.1 kHz is rejected.
   - `StartIO`, then check the zero timestamp advances by exactly one period.
   - Send a 1 kHz s16le sine over the mic socket in misaligned pieces. Every
     sample from `ReadInput` must be bit-exact Float32, followed by silence.
   - Send `WriteMix` audio including clipping and NaN cases. The s16le read
     back from the speaker socket must be bit-exact.
   - Deactivate a stream and check the host is notified, then `StopIO`.
   - The final `Release` must stop the thread and remove the sockets.
