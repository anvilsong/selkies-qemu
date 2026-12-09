# FastFrame: 120 Hz Guest Capture with QEMU D-Bus Fallback

FastFrame lets a guest agent capture its desktop directly and send frames to
`selkies-qemu`. It avoids the QEMU display scanout path for the active desktop,
while retaining QEMU `-display dbus` for boot screens and failure recovery.

This document describes the host-side receiver in `src/fastframe.rs` and
`src/dbus/display.rs`, plus the optional WIP guest agents on the
[`wip/guest-agents`](https://github.com/anvilsong/selkies-qemu/tree/wip/guest-agents/guests)
branch under `guests/`. A 120 Hz setting is
a capture and encoder cadence, not a guarantee of 120 delivered frames per
second. Guest rendering, capture, compression, encoding, and the client must
all sustain that cadence.

## 1. Architecture and Display Arbitration

### Why the normal QEMU path does not reach 120 FPS

QEMU's stock D-Bus display listener uses a 30 ms refresh interval when its
listener interval is zero. That limits passive scanout to about 33.3 FPS. The
refresh-rate patch in `qemu-dbus-refresh-rate.md` can lower this timer floor,
but it cannot make the guest produce frames faster than its display stack.

Two guest paths also have their own constraints:

- In the target Windows configuration, `viogpudo` offers a 64 Hz display-mode
  ceiling. FastFrame instead captures a separate 120 Hz virtual display through
  DXGI Desktop Duplication.
- macOS with `vmware_vga` uses inline scanout rather than a zero-copy guest
  agent. It still depends on QEMU display updates and the polling fallback.
  FastFrame instead captures a `CGVirtualDisplay` through ScreenCaptureKit.

FastFrame does not accelerate `viogpudo` or `vmware_vga`. Those devices remain
the fallback display path.

### Frame flow

```text
 BIOS, boot, login, lock, or agent failure
                  |
             QEMU -display dbus
                  |
                  v
        +----------------------+
        |   DbusFrameArbiter   |---- caches the latest D-Bus scanout
        +----------------------+
                  ^
                  | per-console ownership
                  |
 Windows DXGI ----+---- SQFF over TCP ----------+
 macOS SCK -------+                             |
                                                 v
                                      Wayland surface -> Selkies
 Compatible SQSH publisher -> ivshmem-plain ----^
```

`SCK` means ScreenCaptureKit. The arbiter handles consoles 0 and 1
independently.

- D-Bus frames pass through before the first FastFrame frame. This preserves
  firmware, boot, and login output.
- A FastFrame display event marks its console fresh for 1500 ms. D-Bus frames
  for that console are cached rather than forwarded while it is fresh.
- If D-Bus attaches a scanout between FastFrame updates, the FastFrame
  forwarder replays its own scanout before applying the next update.
- After FastFrame becomes stale, the next D-Bus scanout or update can restore
  the fallback. An idle D-Bus session also checks for reclamation every 250 ms
  and replays its cached scanout.
- Resuming D-Bus notifies the refresh pump so QEMU can provide fresh fallback
  pixels.

Keep `-display dbus` configured. Removing it removes the automatic fallback
and the normal QEMU display-control path.

### Current integration boundaries

The protocol surface and the running sidecar are not identical in every area.
These limits are important when planning a deployment:

| Capability | Current implementation |
|---|---|
| SQFF video over TCP | Supported by the Windows and macOS agents. Frames enter the inline Wayland path, which copies pixels into `wl_shm` buffers. |
| SQSH video | The sidecar supports zero-copy `ScanoutMap` into `wl_shm`. Windows publishes through `--ivshmem`; the macOS `--shm` writer uses the same header layout. The guest path must map the same live region as the sidecar. |
| UTF-8 text clipboard | Connected bidirectionally between the macOS agent and sidecar when `FASTFRAME_LISTEN` is enabled. |
| PNG clipboard | Message type 4 and its codec exist, but the supervisor does not connect the PNG channels. Selkies binary clipboard is also locked off. It is not an end-to-end feature in this tree. |
| Audio | Connected between the macOS agent and sidecar over SQFF TCP only: guest output at 48 kHz, plus browser microphone input when `ENABLE_MICROPHONE=true`. |
| Dynamic resize | Connected over SQFF TCP only. Set `QEMU_DBUS_RESIZE=true` to enable Selkies resize events. |

SQSH carries video only. Clipboard, audio, heartbeats, and `ResizeCmd` require
an SQFF TCP connection, even when a compatible SQSH video publisher is present.

## 2. SQFF v1 over TCP

An SQFF message consists of a 32-byte header followed immediately by
`payload_len` bytes. There is no additional outer length field. Every multibyte
integer is little-endian.

The sidecar accepts one active guest on a listener. A newer connection replaces
the current connection. TCP_NODELAY and TCP keepalive are enabled.

### 2.1 Fixed 32-byte header

| Offset | Size | Field | Encoding and meaning |
|---:|---:|---|---|
| 0 | 4 | `magic` | ASCII `SQFF` (`53 51 46 46` in hexadecimal). |
| 4 | 1 | `version` | `1`. Any other version is rejected. |
| 5 | 1 | `msg_type` | Message number 1 through 8; see the next table. |
| 6 | 1 | `console_idx` | Console number. The display arbiter tracks consoles 0 and 1. |
| 7 | 1 | `flags` | Bit flags defined below. Undefined bits must be zero. |
| 8 | 4 | `width` | `u32` frame width, or resize width. |
| 12 | 4 | `height` | `u32` frame height, or resize height. |
| 16 | 4 | `stride` | `u32` bytes per frame row. Raw frames require at least `width * 4`. |
| 20 | 4 | `seq` | `u32` sender sequence number. |
| 24 | 4 | `payload_len` | `u32` number of payload bytes after this header. |
| 28 | 4 | `rect_count` | `u32` number of tiles in a `FrameLz4Tiles` payload; otherwise zero. |

### 2.2 Message types

| Value | Name | Direction | Payload |
|---:|---|---|---|
| 1 | `FrameRawBgra` | Guest to sidecar | Exactly `height * stride` bytes of BGRA pixels. This always installs a full inline scanout. |
| 2 | `FrameLz4Tiles` | Guest to sidecar | `rect_count` tile headers and tile bodies, with no trailing bytes. |
| 3 | `ClipboardText` | Both | UTF-8 text without a terminator. Empty guest text releases the sidecar clipboard selection. |
| 4 | `ClipboardPng` | Both | PNG file bytes. Protocol support exists; current supervisor wiring does not. |
| 5 | `AudioOutPcm48k` | Guest to sidecar | Interleaved stereo signed 16-bit little-endian PCM at 48 kHz. |
| 6 | `AudioInPcm48k` | Sidecar to guest | The same PCM format as type 5. |
| 7 | `ResizeCmd` | Sidecar to guest | No payload. `console_idx`, `width`, and `height` come from the header. |
| 8 | `Heartbeat` | Both | Normally empty. The sidecar emits one every two seconds; both guest agents also send heartbeats. |

The sidecar skips unknown message types when their payload is within the
configured limit. Guest-to-sidecar messages of types 6 and 7 are tolerated and
ignored because they are host-bound messages.

### 2.3 Flags

| Constant | Value | Meaning |
|---|---:|---|
| `SQFF_FLAG_KEYFRAME` | `0x01` | Establish a complete frame. For tiled messages, the sidecar composes a new full framebuffer before applying the tiles. The first frame and every geometry change also force this behavior. |
| `SQFF_FLAG_UNCOMPRESSED_TILES` | `0x02` | For message type 2, tile bodies are raw BGRA rather than LZ4 blocks. Each `comp_len` must equal `w * h * 4`. |

The Windows agent uses type 1 for raw keyframes and type 2 with flag `0x02`
for raw deltas. The macOS tile differencer uses type 1 when compressed tiles
would exceed a raw frame.

### 2.4 Tile header and raw LZ4 blocks

A type 2 payload repeats the following record `rect_count` times:

| Relative offset | Size | Field | Meaning |
|---:|---:|---|---|
| 0 | 4 | `x` | `u32` left coordinate in the full frame. |
| 4 | 4 | `y` | `u32` top coordinate in the full frame. |
| 8 | 4 | `w` | `u32` tile width in pixels. |
| 12 | 4 | `h` | `u32` tile height in pixels. |
| 16 | 4 | `comp_len` | `u32` number of tile-body bytes that follow. |
| 20 | `comp_len` | body | Raw LZ4 block, or raw BGRA when flag `0x02` is set. |

Every tile must fit inside the declared frame. Compressed and uncompressed
bodies both represent exactly `w * h * 4` tightly packed BGRA bytes, with a
tile-row stride of `w * 4`. The sidecar accepts at most 4096 tiles and rejects
trailing payload bytes.

The compressed body is a standard **LZ4 raw block**, not an LZ4 frame:

- There is no LZ4 frame magic, frame descriptor, content-size field, checksum,
  or additional block-size prefix. `comp_len` is the only outer byte count.
- A sequence starts with a token. Its high nibble encodes literal length; its
  low nibble encodes match length minus four.
- A nibble value of 15 introduces extension bytes. Add each byte to the length
  until a byte is below 255.
- Match offsets are nonzero little-endian `u16` values in the range 1 through
  65535. The minimum match length is four bytes.
- The final sequence contains literals only. Conforming encoders leave the last
  five bytes as literals and start the last match at least 12 bytes before the
  end of the uncompressed block.
- The decoded byte count must equal `w * h * 4` exactly.

The first valid tiled frame, a keyframe, or a geometry change produces
`ScanoutInline`. Subsequent tiles become `UpdateInline` damage on the same
console and geometry.

### 2.5 Sidecar limits

| Limit | Value |
|---|---:|
| Maximum width or height | 8192 pixels |
| Default maximum frame message payload | 64 MiB |
| Configurable frame payload range | 1 through 64 MiB |
| Maximum tiles per message | 4096 |
| Maximum clipboard payload | 16 MiB |
| Maximum audio payload | 1 MiB |

A protocol error or an oversized declared payload closes the affected SQFF
connection. A malformed individual frame can instead be dropped with a warning,
depending on where validation fails.

## 3. SQSH v1 over `ivshmem-plain`

SQSH shares BGRA frames through a memory-backed file. The sidecar polls a small
header, validates the publication, and passes the backing file descriptor to
Wayland `wl_shm`. It does not copy frame pixels into an intermediate Vec.

The used header is 64 bytes at offset zero. A complete 4096-byte header page is
reserved before the first pixel slot. Every field after the magic is a
little-endian `u32`.

### 3.1 Sidecar-compatible 64-byte header

| Offset | Size | Field | Meaning |
|---:|---:|---|---|
| 0 | 4 | `magic` | ASCII `SQSH`. |
| 4 | 4 | `version` | Layout version `1`. |
| 8 | 4 | `seq` | Monotonically increasing wrapping publication sequence. |
| 12 | 4 | `active_slot` | Slot containing the published frame: 0 or 1. |
| 16 | 4 | `console_idx` | Console associated with this frame. |
| 20 | 4 | `width` | Frame width in pixels; nonzero and at most 8192. |
| 24 | 4 | `height` | Frame height in pixels; nonzero and at most 8192. |
| 28 | 4 | `stride` | Bytes per row; at least `width * 4` and representable as `i32`. |
| 32 | 4 | `pixman_format` | Zero selects `PIXMAN_X8R8G8B8`, which has BGRA byte order on a little-endian host. Other native XRGB formats are validated by the sidecar. |
| 36 | 4 | `slot0_offset` | Byte offset of slot 0; conventionally 4096. |
| 40 | 4 | `slot1_offset` | Byte offset of slot 1; normally `slot0_offset + slot_size`. |
| 44 | 4 | `slot_size` | Capacity of each slot. Zero disables the capacity check, but a fixed nonzero capacity is recommended. |
| 48 | 4 | `dirty_x` | Left coordinate of changed pixels. |
| 52 | 4 | `dirty_y` | Top coordinate of changed pixels. |
| 56 | 4 | `dirty_w` | Damage width. Zero selects full-frame damage. |
| 60 | 4 | `dirty_h` | Damage height. Zero selects full-frame damage. |

A valid slot starts at or after 4096, and `offset + height * stride` must fit
inside the backing file. With nonzero `slot_size`, `height * stride` must also
fit in that slot. The frame end must fit in an `i32` for Wayland mapping.

Use this layout for any new publisher. It is the layout implemented by
`SqshHeader` in `src/fastframe.rs`.

### 3.2 Slot sizing

For tightly packed BGRA at a fixed maximum geometry:

```text
slot_size   = maximum_height * maximum_stride
slot0_offset = 4096
slot1_offset = 4096 + slot_size
region_size  = 4096 + 2 * slot_size
```

Page-aligning `slot_size` and both slot offsets is recommended. The region must
be sized for the largest geometry the publisher can emit, not only its initial
mode.

### 3.3 Release/acquire publication protocol

The guest is the writer. The sidecar is the reader.

1. Select the pixel slot. A double-buffered full-frame writer uses
   `1 - active_slot`. The Windows writer keeps the active slot steady for
   same-geometry deltas and flips it on a geometry change; the macOS writer
   alternates slots on publication.
2. Copy the complete BGRA frame or the published dirty rows into the selected
   slot.
3. Write geometry, format, slot metadata, and the dirty rectangle.
4. Store the selected `active_slot` before publishing the sequence change.
5. Increment `seq` with release semantics. On Windows, this is a memory barrier
   followed by an atomic exchange.

The sidecar then:

1. Loads `seq` with acquire semantics and returns to idle if it is unchanged.
2. Reads the remaining header fields and issues an acquire fence.
3. Reads `seq` again. A changed value means a torn snapshot, so the poll is
   retried without emitting a frame.
4. Validates the header and chooses the active slot.
5. Emits `ScanoutMap` followed immediately by `UpdateMap` when console, slot
   offset, geometry, stride, or format changes. Otherwise, it emits only
   `UpdateMap` with the clamped dirty rectangle. The paired delivery ensures
   that damage is applied to the newly attached slot.

A zero dirty width or height selects full-frame damage. An out-of-frame dirty
origin also selects full-frame damage; other rectangles are clamped to the
frame.

The default active poll cadence is 1 ms. After 250 ms without a new sequence,
the idle cadence becomes four times the active interval. An invalid or
uninitialized header is checked every 50 ms.

### 3.4 QEMU shared-memory setup

Create the backing file with the same size passed to QEMU, and make it
accessible to both QEMU and the sidecar. For example:

```sh
mkdir -p /run/vmshare
truncate -s 64M /run/vmshare/fastframe.shm
```

Add these exact QEMU arguments:

```text
-object memory-backend-file,size=64M,share=on,mem-path=/run/vmshare/fastframe.shm,id=ffshm
-device ivshmem-plain,memdev=ffshm
```

Set the sidecar path to the same backing file:

```sh
export FASTFRAME_SHM_PATH=/run/vmshare/fastframe.shm
```

A Windows SQSH publisher also needs the Red Hat `virtio-win` `ivshmem` driver
so it can map the PCI shared-memory device. The driver alone does not implement
the SQSH writer.

The included publishers use this same header:

- Windows `--ivshmem` maps the Red Hat `virtio-win` `ivshmem` device. Its
  `--shm-file` alternative maps a pre-sized file for testing or another shared
  file setup. Add `--host` explicitly if a TCP resize/heartbeat control channel
  is also required.
- macOS `--shm` maps a regular file or device and writes the sidecar-compatible
  header. For VM-to-sidecar zero copy, that path must refer to the same live
  region as `FASTFRAME_SHM_PATH`. An ordinary guest-local file is not shared
  with the host. This tree does not include a macOS `ivshmem` device driver, so
  SQFF TCP remains the ready-to-use macOS path.

## 4. Sidecar Configuration

### 4.1 Recommended TCP baseline

The following example uses placeholders rather than a fixed listen interface.
Replace `<host>` with the sidecar interface name that the guest can reach.

```sh
export FASTFRAME_LISTEN='<host>:9000'
export FPS=120
export DBUS_DISPLAY_SERVER=wayland
export QEMU_REFRESH_PUMP=auto
export QEMU_REFRESH_BREATHING_GAP_MS=8
export QEMU_DBUS_RESIZE=true
export ENABLE_MICROPHONE=true
```

Use `FASTFRAME_SHM_PATH` only with a publisher that implements the sidecar
layout in section 3. Either FastFrame transport variable enables the feature;
both may be configured together.

SQFF has no built-in encryption or peer authentication. Bind and route the
listener only on a trusted network path, and restrict access with the
surrounding network configuration.

### 4.2 Environment reference

| Variable | Default and parsing | Purpose |
|---|---|---|
| `FASTFRAME_LISTEN` | Empty: TCP disabled. Whitespace is trimmed. Requires `host:port` with a nonempty host and a nonzero valid port. | SQFF TCP listen address. The example uses `<host>:9000`. |
| `FASTFRAME_SHM_PATH` | Empty: SQSH disabled. Whitespace is trimmed. | Path to the `ivshmem-plain` backing file. |
| `FASTFRAME_SHM_POLL_MS` | `1`. Integers are clamped to `1..=100`; non-integers are rejected. | Active SQSH poll interval in milliseconds. |
| `FASTFRAME_MAX_FRAME_BYTES` | `67108864`. Must be an integer from `1048576` through `67108864`. | Maximum SQFF frame payload in bytes. |
| `FPS` | `60`. Must be an integer from 1 through 240. | Selkies cadence and refresh-pump target. Set `120` for the configurations here. |
| `DBUS_DISPLAY_SERVER` | `wayland`; `x11` is also accepted. Values are trimmed and case-insensitive. | Keep `wayland` for direct `ScanoutMap` to `wl_shm`. |
| `QEMU_REFRESH_PUMP` | `auto`. Accepts `on` and `off`, plus the boolean spellings supported by the configuration parser. | `auto` suppresses redundant QMP screendumps after fast native QEMU pushes. `off` disables the pump; `on` forces it while a viewer is connected. |
| `QEMU_REFRESH_BREATHING_GAP_MS` | `60`. Must be an integer from 4 through 250. | Minimum delay after a fallback QMP screendump. `8` is a lower-gap example, not an 8 ms end-to-end latency promise. |
| `QEMU_DBUS_RESIZE` | `false`. Boolean values accept `1`, `0`, `true`, `false`, `yes`, and `no`, case-insensitively. | Enables Selkies dynamic resize. Validated events still go to QEMU and are mirrored as `ResizeCmd` over SQFF TCP. |
| `ENABLE_MICROPHONE` | `false`; uses the same boolean parser. | Enables the browser-to-guest `AudioInPcm48k` feeder when SQFF TCP is configured. |
| `ENABLE_SECOND_SCREEN` | `false`; uses the same boolean parser. | Enables the second sidecar console when QEMU also exports it. Pair it with the macOS `--second-display` option when needed. |

`QEMU_REFRESH_PUMP` and `QEMU_REFRESH_BREATHING_GAP_MS` control only the QEMU
D-Bus fallback pump. They do not pace DXGI or ScreenCaptureKit. The `auto`
setting remains useful for polling-only `vmware_vga` fallback and suppresses
the pump when native QEMU updates arrive faster than its detection threshold.

### 4.3 Wayland, clipboard, audio, and resize behavior

| Path | Behavior |
|---|---|
| SQFF video | Raw frames and composed keyframes become `ScanoutInline`; deltas become `UpdateInline`. Wayland copies them into shared-memory buffers. |
| SQSH video | `ScanoutMap` creates a `wl_shm` pool directly from the backing file descriptor. This is the zero-copy path. |
| Text clipboard | Guest type 3 messages update the Wayland clipboard. Wayland clipboard grabs and releases return to the guest over the same TCP connection. `QEMU_DBUS_CLIPBOARD=true` additionally tees text to the D-Bus clipboard. |
| PNG clipboard | Type 4 is defined at the transport layer, but its optional channels remain disconnected in `src/main.rs`. Do not use PNG transfer as a verification criterion for this build. |
| Guest audio output | Type 5 PCM is aligned into stereo frames and sent through a dedicated `pacat` stream to `sq_audio`. PulseAudio can mix it with QEMU audio. |
| Browser microphone | With `ENABLE_MICROPHONE=true`, a dedicated `parec` ring sends 20 ms, 3840-byte chunks as type 6 messages. |
| Dynamic resize | With `QEMU_DBUS_RESIZE=true`, a validated resize is sent as type 7 with no payload. QEMU `SetUIInfo` and `UIInfo.Apply` still run for the fallback display. |

## 5. Windows 10/11: 120 Hz Setup

The Windows agent is in `guests/windows/selkies-win-capture/`. It captures an
existing DXGI output; it does not replace the display driver.

### 5.1 Install and select the virtual display

1. Install the MikeTheTech Virtual Display Driver, an indirect display driver
   (IDD), in the Windows guest.
2. Add every desired mode to its settings XML. Include 120 Hz variants, such as
   `1920x1080@120` and `2560x1440@120`.
3. Make the virtual display primary, or make it the only attached display, so
   the desktop and taskbar use the captured output.
4. Keep the QEMU display device available for boot and secure-desktop fallback.

`--output auto` prefers an attached Virtual Display Driver output, then the
attached output with the highest refresh rate. A later run keeps the previously
selected output when it remains attached.

### 5.2 Build with the in-box compiler

From a normal command prompt in the agent directory:

```bat
build.bat
build.bat --test
```

The build script invokes the .NET Framework compiler included with Windows:

```bat
C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /target:exe /optimize+ /unsafe+ /platform:x64 /out:SelkiesWinCapture.exe SelkiesWinCapture.cs
```

The source is C# 5 and needs no Visual Studio installation, SDK, NuGet package,
or external capture library. It calls DXGI, D3D11, and Win32 directly.

### 5.3 Run over SQFF TCP

Set `FASTFRAME_LISTEN='<host>:9000'` on the sidecar, then run this command in the
interactive Windows user session:

```bat
SelkiesWinCapture.exe --host "<sidecar-host>" --port 9000 --fps 120 --output auto --lz4
```

The agent makes an outbound connection, retries every 500 ms after a failure,
and does not require an inbound guest firewall rule. Desktop Duplication does
not work from a service or session 0. A logon task is the usual way to start it
in the correct session.

```bat
schtasks /Create /TN SelkiesWinCapture /SC ONLOGON /RL HIGHEST ^
  /TR "\"C:\SelkiesWinCapture\SelkiesWinCapture.exe\" --host <sidecar-host> --port 9000 --fps 120"
```

Replace `<sidecar-host>` in that task command before creating the task. A
successful startup prints a line similar to
`duplicating \\.\DISPLAYn (...@120Hz, VDD)`. The periodic statistics report
capture FPS, dirty area, wire bitrate, keyframes, raw frames, compression time,
and encode time. Static content produces fewer frame messages than the capture
cap.

### 5.4 Windows command-line reference

| Option | Default and behavior |
|---|---|
| `--host <host>` | Sidecar host. The built-in default is loopback; normally override it with `<sidecar-host>`. |
| `--port <port>` | `19120`. Use the port configured in `FASTFRAME_LISTEN`. |
| `--fps <1..240>` | `120`. Capture-rate cap. |
| `--output <auto\|N\|name>` | `auto`. Selects VDD or the highest-rate output. `N` is the flat index printed by `--self-test`; a name can be `DISPLAY2` or an adapter/monitor substring. |
| `--console <0..255>` | `0`. SQFF `console_idx`. |
| `--lz4` | Default. Sends compressed dirty tiles when smaller, with raw fallback. |
| `--raw` | Sends a raw keyframe or uncompressed dirty tiles. It can exceed the 64 MiB limit at high resolutions. |
| `--ivshmem` | Publishes SQSH frames instead of SQFF pixel messages. Uses the Red Hat `virtio-win` `ivshmem` device unless `--shm-file` is present. |
| `--shm-file <path>` | Uses a pre-sized memory-mapped file with `--ivshmem`. This option is invalid without `--ivshmem`. |
| `--stats-interval <sec>` | `5`. Set `0` to disable periodic statistics. |
| `--self-test` | Runs deterministic tests, lists DXGI outputs, and attempts one live duplication. |
| `--help` | Prints usage. |

There is no Windows `--probe` option. Use `--self-test` for output enumeration
and the live capture check.

### 5.5 Publish through `ivshmem-plain` (SQSH)

1. Add the QEMU `memory-backend-file` and `ivshmem-plain` arguments from
   section 3.4. Size the region for two slots at the largest required mode.
2. Set `FASTFRAME_SHM_PATH=/run/vmshare/fastframe.shm` on the sidecar.
3. Install the Red Hat `virtio-win` `ivshmem` driver in the Windows guest and
   confirm that its device interface is present.
4. Run the capture agent with `--ivshmem`:

```bat
SelkiesWinCapture.exe --ivshmem --fps 120 --output auto
```

The default mode opens the Red Hat device, queries its size, and maps it. It
requests a write-combined mapping, with non-cached and legacy-mapping fallbacks
for older drivers. It writes the 64-byte sidecar-compatible header and
page-aligned BGRA slots. Full frames copy the complete image. Deltas copy their
changed regions and publish a bounding dirty rectangle; no LZ4 compression is
used on this path. `--lz4` and `--raw` affect only SQFF TCP pixels.

To enable resize and heartbeat control without sending pixels over TCP, specify
`--host` explicitly:

```bat
SelkiesWinCapture.exe --ivshmem --host "<sidecar-host>" --port 9000 --fps 120 --output auto
```

Without an explicit `--host`, this mode opens no TCP socket. With it, the agent
logs `connected SQSH control channel (no pixel traffic)` and retries the control
connection independently while capture continues over shared memory.

`--shm-file <path>` selects a pre-sized memory-mapped file instead of the PCI
device. It is a test hook and must still name live storage visible to both the
publisher and sidecar if they are expected to exchange frames. The file must
already exist and be large enough; the agent does not resize it.

The `ivshmem stats` line reports publication FPS, dirty area, copied MB/s,
average copy time, keyframes, output, and geometry. A capacity error reports the
required region size; enlarge the backing file rather than reducing the slot
metadata.

### 5.6 Capture and resize behavior

- DXGI move and dirty rectangles are clamped and merged. More than 75% dirty
  coverage becomes one full keyframe.
- Only changed regions are copied into a persistent BGRA staging texture.
  `ReleaseFrame` occurs before compression so compression does not hold DXGI.
- Large rectangles are split into bands of at most 1 MiB. Large keyframes can
  be compressed in parallel.
- A `ResizeCmd` calls `ChangeDisplaySettingsExW`. It prefers the `--fps` rate,
  then 120 Hz, then the highest available rate.
- The requested size must exist in the VDD mode list. Otherwise, the agent
  chooses and logs the nearest available mode.
- A mode change recreates duplication and sends a keyframe.
- UAC, the lock screen, and other secure-desktop transitions can make
  duplication fail. The agent recreates its resources; D-Bus remains the
  fallback for those screens.
- The cursor is not composited by this agent. Rotated outputs are streamed in
  scanout orientation, and protected content can appear black.

## 6. macOS 14/15: 120 Hz Setup

The macOS agent supports macOS 14 and 15 as the target guest versions described
here. Its build minimum is macOS 13. It uses user-space frameworks, requires no
kernel extension, and works with System Integrity Protection enabled.
`CGVirtualDisplay` is a private API, so run `--probe` after an OS update.

### 6.1 Build and test universal binaries

From `guests/macos/selkies-mac-agent/` on the guest build machine:

```sh
make all test
```

`make all` creates `build/selkies-mac-agent-x86_64`,
`build/selkies-mac-agent-arm64`, and the universal `build/selkies-mac-agent`.
It verifies both architectures. On Apple Silicon, `make test` runs the
self-test and probe natively and runs the x86_64 slice under Rosetta.

`--self-test` is deterministic and headless. It checks LZ4, exact SQFF bytes,
tile reconstruction, its local SQSH writer/reader pair, all eight SQFF message
types, audio conversion, microphone forwarding, clipboard echo suppression,
and the runtime API probe.

`--probe` checks classes and selectors only. It creates no display or stream,
reads no general pasteboard, and does not trigger a Screen Recording prompt.
It does not prove rendering throughput or privacy permission.

### 6.2 Grant permission and run over TCP

1. Start the agent once in the logged-in graphical session.
2. Grant **Screen Recording** under System Settings, Privacy & Security when
   macOS requests it.
3. Confirm that the sidecar has `FASTFRAME_LISTEN='<host>:9000'`.
4. Run the universal binary without `--shm`:

```sh
./build/selkies-mac-agent \
  --host '<sidecar-host>' --port 9000 \
  --fps 120 --width 1920 --height 1080 --hidpi
```

The first real capture enumerates shareable content and requires Screen
Recording permission. The `--probe` command does not replace this step.

### 6.3 Display, capture, clipboard, and resize features

- `CGVirtualDisplay` uses the requested rate from 1 through 120 Hz and adds a
  60 Hz fallback mode. Use `--fps 120` for the 120 Hz target.
- `--hidpi` gives the display a 2x backing scale. Width and height arguments
  are in points; captured dimensions are in pixels.
- The agent reserves headroom for common resizes. `applySettings:` handles live
  resize within that allocation and recreates the display beyond it.
- `--second-display` creates console 1 with distinct display identity values.
  Pair it with `ENABLE_SECOND_SCREEN=true` and a QEMU configuration that exports
  the second fallback console.
- ScreenCaptureKit uses `SCStream`, BGRA pixels, a queue depth of three, and
  the selected frame interval. It sends 64x64 changed tiles, including smaller
  edge tiles, with raw-frame fallback.
- `NSPasteboard` polls local changes and suppresses sidecar echoes with a
  change counter and content hash. The agent implements text and PNG, but the
  current sidecar connects text only.
- A `ResizeCmd` changes the selected virtual console and updates its capture
  configuration. With `--no-virtual-display`, it only requests a new keyframe;
  it does not change the physical main display mode.

The agent does not require Metal for its own LZ4 or TCP code. A guest without
Metal must still render its WindowServer desktop through a software or virtual
graphics stack, with no GPU capture or encode offload. Expect higher CPU use,
and verify real ScreenCaptureKit output rather than treating `--probe` as a
performance test.

### 6.4 macOS command-line reference

| Option | Default and behavior |
|---|---|
| `--host <sidecar-host>` | Required for normal capture. |
| `--port <n>` | `47100`. Use the `FASTFRAME_LISTEN` port. |
| `--fps <1..120>` | `60`. Display and capture rate. |
| `--width <n>` | `1920` points; accepted range 320 through 8192. |
| `--height <n>` | `1080` points; accepted range 200 through 8192. |
| `--hidpi` | Enables a 2x backing scale. |
| `--second-display` | Creates console 1 in addition to console 0. |
| `--no-virtual-display` | Captures the existing main display instead of creating one. |
| `--no-audio` | Disables ScreenCaptureKit system-audio capture. |
| `--shm <path>` | Publishes console 0 with the sidecar-compatible SQSH layout. The regular file or device must map the same live region as the sidecar for cross-VM zero copy. TCP is the standard macOS setup because no macOS `ivshmem` driver is included. |
| `--mic-sock <path>` | `/tmp/selkies-audio-mic.sock`. Receives sidecar microphone PCM for the virtual microphone. |
| `--spk-sock <path>` | Reads virtual-speaker PCM instead of ScreenCaptureKit audio, normally `/tmp/selkies-audio-spk.sock`. |
| `--probe` | Checks runtime APIs and exits without privacy prompts. |
| `--self-test` | Runs the built-in tests and exits. |
| `--help` | Prints usage. |

### 6.5 LaunchAgent installation

`com.selkies.mac-agent.plist` is a user LaunchAgent template, not a system
daemon configuration. It uses the Aqua session required by virtual displays,
ScreenCaptureKit, and `NSPasteboard`.

1. Install the universal executable at the `ProgramArguments` path, normally
   `/usr/local/bin/selkies-mac-agent`.
2. Replace `__SIDECAR_HOST__` in a copy of the plist.
3. Change the template port to `9000` and its FPS value to `120` to match this
   example. Add `--spk-sock` if using the virtual speaker.
4. Copy it into the logged-in user's LaunchAgents directory and bootstrap it:

```sh
cp com.selkies.mac-agent.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.selkies.mac-agent.plist
```

The template sets `RunAtLoad`, `KeepAlive`, and an interactive process type.
Its standard output and error both go to `/tmp/selkies-mac-agent.log`.

### 6.6 Install the 48 kHz virtual microphone and speaker

`guests/macos/selkies-mac-audio-hal/` builds the Apache-2.0
`SelkiesAudio.driver`. This CoreAudio `AudioServerPlugIn` uses the public HAL
API, needs no kernel extension, and loads into `coreaudiod` with SIP enabled.

Build and test the universal driver from its directory:

```sh
make all test
./build/test_hal ./build/SelkiesAudio.driver
```

`test_hal` loads the built bundle through `CFPlugIn`. It checks the `Info.plist`
factory, both devices, 48 kHz stereo Float32 formats, ring-buffer behavior,
socket PCM conversion, I/O timestamps, and lifecycle cleanup.

Install the bundle and restart CoreAudio:

```sh
sudo cp -R build/SelkiesAudio.driver /Library/Audio/Plug-Ins/HAL/
sudo killall coreaudiod
```

`sudo make install` is the repository's alternative. It copies the bundle,
sets system ownership, and restarts `coreaudiod`. Replace an older installed
bundle before upgrading rather than copying one bundle inside another.

`Info.plist` registers the AudioServerPlugIn factory and sets:

```xml
<key>AudioServerPlugIn_Network</key>
<true/>
```

That entry permits socket IPC from the sandboxed audio server. The two devices
are:

| Device | UID | Socket and data path |
|---|---|---|
| Selkies Virtual Microphone | `com.selkies.audio.mic` | `/tmp/selkies-audio-mic.sock`: interleaved stereo s16le at 48 kHz becomes CoreAudio Float32 input. |
| Selkies Virtual Speaker | `com.selkies.audio.speaker` | `/tmp/selkies-audio-spk.sock`: CoreAudio Float32 output becomes interleaved stereo s16le at 48 kHz. |

The agent forwards sidecar type 6 PCM to the microphone socket. To capture the
virtual speaker instead of ScreenCaptureKit audio, add:

```text
--spk-sock /tmp/selkies-audio-spk.sock
```

Select the virtual speaker for guest output and the virtual microphone for
guest input where those devices are needed. Browser microphone forwarding also
requires `ENABLE_MICROPHONE=true` on the sidecar.

## 7. Troubleshooting and Verification

### 7.1 Run the built-in checks first

| Component | Command | What success proves |
|---|---|---|
| Windows capture | `SelkiesWinCapture.exe --self-test` | Exact SQFF and SQSH headers, interop and `ivshmem` layouts, IOCTL values, slot math, synthetic keyframe/delta/geometry publishes, LZ4 vectors and round trips, dirty rectangles, complete messages, and output enumeration. The live duplication probe is a warning-only check and needs an interactive desktop. |
| macOS agent | `./build/selkies-mac-agent --self-test` | The agent's deterministic codec, framing, local shared-memory, TCP, audio, and clipboard tests pass. |
| macOS APIs | `./build/selkies-mac-agent --probe` | Required classes and selectors exist. It does not grant Screen Recording or measure capture. |
| macOS audio HAL | `./build/test_hal ./build/SelkiesAudio.driver` | The built driver bundle loads and its format, socket, ring, and lifecycle tests pass. |

Run `make all test` to execute the macOS checks on both available architecture
paths. The macOS SQSH self-test checks the sidecar-compatible field offsets,
dirty metadata, sequence, and double buffering through an independent reader
mapping. A separate deployment check is still required to prove that the guest
and sidecar map the same live device or file.

### 7.2 Check sidecar handoff logs

Look for these lifecycle messages:

```text
SQFF server listening
SQFF guest connected
FastFrame guest frames active; suppressing QEMU D-Bus frames
FastFrame idle; resuming QEMU D-Bus frames
```

The first suppression message confirms that FastFrame claimed a console. The
resume message confirms fallback after roughly 1.5 seconds without a FastFrame
display event. `LOG_LEVEL=debug` provides additional protocol diagnostics.

For a compatible SQSH publisher, also look for:

```text
SQSH ivshmem poller started
wayland scanout_map zero-copy attached
```

Repeated `SQSH header not ready` diagnostics indicate bad magic or version,
invalid dimensions or stride, an invalid active slot, unsupported pixel format,
a slot overlapping the header page, or a frame outside the slot or file.

### 7.3 Common failures

| Symptom | Checks and corrective action |
|---|---|
| No SQFF connection | Confirm the listen host and port match the agent arguments. Check the guest route to the sidecar and listener access rules. Remember that a second connection replaces the first. |
| Connection works but video stays on D-Bus | Confirm that frames, not only heartbeats, arrive. Windows should print capture statistics; macOS should start an `SCStream`. Heartbeats do not claim the display arbiter. |
| Windows capture does not start | Run in the interactive user session, close competing duplication clients, and confirm the selected output is attached at 120 Hz. UAC and the lock screen use the fallback path. |
| Windows raw frames are dropped | Use `--lz4`. Raw full frames can exceed the 64 MiB sidecar cap at high resolutions. Dimensions above 8192 are always rejected. |
| macOS asks for permission or captures nothing | Grant Screen Recording to the agent in the logged-in session, then restart the agent. Use `--probe` only for API availability, not privacy or capture validation. |
| macOS resize does nothing | Set `QEMU_DBUS_RESIZE=true`, use a virtual display, and keep an SQFF TCP connection. `--no-virtual-display` intentionally cannot change the main display mode. |
| Windows resize chooses another size | Add the exact requested mode at the desired refresh rate to the VDD settings XML. The agent otherwise chooses the nearest advertised mode. |
| Second display is missing | Use `--second-display`, set `ENABLE_SECOND_SCREEN=true`, and configure QEMU to export fallback console 1. |
| Audio is silent | Check the selected guest input/output devices and socket paths. For the virtual HAL devices, rerun `test_hal` and restart `coreaudiod` after installation. Set `ENABLE_MICROPHONE=true` for browser-to-guest audio. |
| PNG clipboard does not transfer | This is a current sidecar integration limit, not a guest configuration error. Text clipboard is the connected path. |
| SQSH never becomes ready | Verify the exact field order, slot offsets, region size, and release/acquire publication. On Windows, check `--ivshmem`, the Red Hat device interface, and mapping capacity. On macOS, confirm that `--shm` and `FASTFRAME_SHM_PATH` name the same live region rather than unrelated guest-local and host-local files. |
| The image freezes after an agent stops | Check for the D-Bus resume message. The arbiter reclaims after its freshness window; the QEMU display device and D-Bus listener must still be running. |
| Actual delivery is below 120 FPS | Check the Windows capture statistics or macOS stream rate, then the Selkies encoder and client decode rate. Static screens emit fewer frames, and no-Metal guests can have higher software-rendering cost. |
