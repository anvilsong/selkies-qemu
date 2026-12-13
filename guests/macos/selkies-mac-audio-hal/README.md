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
| Selkies Virtual Microphone | `com.selkies.audio.mic` | input | Loopback TCP port `47102` (s16le stereo) → lock-free ring → `ReadInput` converts s16 to Float32 (`s/32768`) |
| Selkies Virtual Speaker | `com.selkies.audio.speaker` | output | `WriteMix` converts Float32 to s16 (clipped, NaN→0) → lock-free ring → nonblocking loopback TCP port `47101` |

Both listeners bind only to `INADDR_LOOPBACK`. `selkies-mac-agent` writes the
sidecar's `AudioInPcm48k` (`msg_type=6`) PCM to the microphone port and reads
speaker PCM from the speaker port, sending it as `AudioOutPcm48k`
(`msg_type=5`). Guest audio therefore does not need QEMU `usb-audio`.

The ports can be overridden with `SELKIES_AUDIO_MIC_PORT` and
`SELKIES_AUDIO_SPK_PORT`. Values must be in `1..65535`; invalid or missing
values use the defaults. Tests reserve two separate ephemeral ports, so they
do not collide with an installed live driver or with parallel test runs.

## Design

- **`ringbuf.[ch]`**: a lock-free single-producer/single-consumer ring of
  `int16_t` stereo frames. Capacity is 65536 frames, about 1.36 s at 48 kHz.
  It uses `<stdatomic.h>` acquire/release with 64-bit monotonic indices, and
  takes no mutexes and makes no allocations on the real-time I/O thread. On
  underrun it fills the missing part with silence. On overrun it drops the
  oldest frames: the producer moves the read index forward with a CAS, and
  the consumer checks its copy with a CAS. The consumer makes at most eight
  attempts, then returns an underrun rather than spinning during sustained
  overruns.
- **`selkies_hal.c`**:
  - The full `AudioServerPlugInDriverInterface` vtable and the
    `SelkiesAudioCreate` CFPlugIn factory.
  - A bridge thread using nonblocking `poll()` with a 5 ms speaker-drain
    cadence and user-interactive QoS. It re-binds on failure, accepts
    reconnects, and preserves microphone frame alignment across partial reads.
    While speaker I/O and a client are active, it emits ring write/read indices
    once per second for underrun and stall diagnosis.
  - Loopback TCP listeners use `SO_REUSEADDR`; accepted sockets use
    `TCP_NODELAY`. A newly accepted speaker client replaces the previous one.
    Speaker writes use `MSG_DONTWAIT`: a full socket drops the current chunk
    (including an unsent partial-write remainder) instead of blocking the
    drain loop. New speaker connections trim backlog to 480 frames (10 ms).
  - A zero-timestamp clock derived only from `mach_absolute_time()` and
    `mach_timebase_info()`, with a period of 16384 frames. Its atomic seed
    starts at 1 and advances whenever the first `StartIO` client establishes
    a new anchor, allowing CoreAudio to discard stale timestamp state.
  - Read-only custom property `'srbf'` (CFNumber): the number of frames
    currently buffered in the ring.
- **`Info.plist`**:
  - `CFPlugInTypes` = `443ABAB8-E7B3-491A-B985-BEB9187030DB`
    (`kAudioServerPlugInTypeUUID`).
  - Factory `6E1B5C2A-8F43-4D0B-9C7E-3A1F2D5B8C64` → `SelkiesAudioCreate`.
  - `AudioServerPlugIn_Network = true`, so the `coreaudiod` sandbox allows
    loopback network IPC.

## Build, test, install

```sh
make all      # universal (x86_64 + arm64) build/SelkiesAudio.driver, ad-hoc signed + verified
make test     # test_hal natively (arm64) and under `arch -x86_64`
sudo make install
make clean
```

Installation removes any older bundle, copies the new one, applies
`root:wheel` ownership and `u=rwX,go=rX` permissions, then restarts
`coreaudiod`. This yields executable directories and binary (`0755`) and a
readable `Info.plist` (`0644`).

`test_hal` loads the **built bundle** through `CFPlugIn`, so it also checks
the `Info.plist` factory registration. It checks:

1. **The ring buffer.** Empty-read silence, round trips, wraparound, overrun
   drop-oldest (including writes larger than capacity), underrun zero
   padding, trim, and a 3M-frame concurrent stress test with no torn or
   out-of-order frames.
2. **The driver lifecycle.** Factory and interface creation, device and
   stream enumeration, formats, properties, loopback listener startup, and
   clean listener shutdown.
3. **Clocking and PCM.** `StartIO` and zero-timestamp advancement, a new clock
   seed after restart, bit-exact microphone sine input over TCP with
   misaligned writes, and bit-exact speaker PCM including clipping and NaN.
