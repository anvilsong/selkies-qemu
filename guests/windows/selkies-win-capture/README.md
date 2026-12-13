# SelkiesWinCapture

A Windows guest daemon that captures the desktop at up to 240 fps (120 fps by default) using
**DXGI Desktop Duplication**. It sends only the changed (dirty) regions, compressed as LZ4 tiles,
to the `selkies-qemu` fast-frame sidecar over the **SQFF v1** protocol. With `--ivshmem`, it instead
publishes BGRA pixels directly into an **SQSH v1** VirtIO shared-memory mapping without a pixel-bearing
TCP stream.

- A single C# 5 source file with no dependencies: no NuGet, no SharpDX/Vortice, no Visual Studio, no SDK.
- It builds with the C# compiler that ships with every Windows 10/11 install (.NET Framework 4.x `csc.exe`).
- It only calls the standard Windows libraries `dxgi.dll`, `d3d11.dll`, `user32.dll`, `setupapi.dll` and `kernel32.dll`, reaching COM directly through vtables.
- License: Apache-2.0.

## How it works

1. **Picking an output.** It enumerates every DXGI adapter and output (`CreateDXGIFactory1`) and reads
   each output's current refresh rate with `EnumDisplaySettingsW`. With `--output auto` it picks the
   MikeTheTech **Virtual Display Driver** if one is attached; otherwise it picks the attached output with
   the highest refresh rate, and falls back to output `#0`.
2. **Capturing a frame.** `IDXGIOutput1::DuplicateOutput` → `AcquireNextFrame`. It collects
   `GetFrameMoveRects` (destination rects) and `GetFrameDirtyRects`, clamps them to the screen and
   merges overlapping, adjacent and nearby fragments. The result is capped at 64 rects; if more than 75%
   of the screen is dirty, it becomes a single full-frame keyframe.
3. **Copying the pixels.** Only the dirty rects are copied (`CopySubresourceRegion`; `CopyResource` for
   keyframes) into a reused `D3D11_USAGE_STAGING` BGRA texture. It calls `Map` once, packs the tiles,
   calls `Unmap`, and then calls **`ReleaseFrame` before any compression starts**, so DWM is never
   stalled. Because every dirty region lands in the staging texture, that texture always mirrors the
   desktop, so a reconnect gets an immediate keyframe even when the screen is static.
4. **Encoding.** Each tile is compressed with the built-in standard **raw LZ4 block** encoder. Large rects
   are split into horizontal bands of 1 MiB or less, which keyframes compress in parallel. Each frame
   becomes one SQFF message:

   | Situation                                    | msg_type             | flags                    |
   |----------------------------------------------|----------------------|--------------------------|
   | `--lz4`, LZ4 output smaller than raw          | `2` FrameLz4Tiles    | `0x01` on keyframes      |
   | keyframe where LZ4 is not smaller, or `--raw` | `1` FrameRawBGRA     | `0x01`                   |
   | delta where LZ4 is not smaller, or `--raw`    | `2` FrameLz4Tiles    | `0x02` (raw tiles)       |

5. **Recovering from errors.** `DXGI_ERROR_WAIT_TIMEOUT` blocks for up to 100 ms per call and never
   busy-spins. `DXGI_ERROR_ACCESS_LOST`, `INVALID_CALL`, a removed device, a mode change, or the secure
   desktop (UAC or the lock screen) all release and recreate the device, duplication and staging
   texture, and the next frame sent is a keyframe. On `ACCESS_LOST`, SQSH magic is cleared and its
   sequence is advanced immediately, so the sidecar stops consuming the frozen frame. The control
   channel sends a heartbeat with explicit-release flag `0x80` and suppresses normal capture
   heartbeats until the recovery keyframe re-arms SQSH or is sent over TCP.
6. **Reading from the sidecar.** A background reader thread on the same TCP connection handles:
   - **`ResizeCmd` (7):** switches the captured display to `width x height` using
     `ChangeDisplaySettingsExW(CDS_UPDATEREGISTRY)`. Requests must be between 64 and 8192 pixels in
     each dimension; oversized or undersized requests are rejected before any display-mode call. It
     prefers the `--fps` refresh rate, then 120 Hz, then the highest rate available. The mode change
     raises `ACCESS_LOST`, and capture re-syncs automatically with a keyframe.
   - **`Heartbeat` (8):** echoed back while capture is active. The daemon also sends its own heartbeat
     after 1 s with no traffic. During `ACCESS_LOST` recovery only the explicit `0x80` release is sent.
7. **Reconnecting.** If the sidecar goes away, the daemon reconnects every 500 ms. The TCP connection
   uses `NoDelay`, a 4 MiB send buffer and a reused, pinned send buffer, so there are no large
   allocations per frame.

### SQFF v1 header (32 bytes, little-endian)

| bytes | field                                  |
|-------|----------------------------------------|
| 0..4  | magic `"SQFF"`                         |
| 4     | version = 1                            |
| 5     | msg_type                               |
| 6     | console_idx                            |
| 7     | flags (`0x01` keyframe, `0x02` raw tiles) |
| 8..12 | width                                  |
| 12..16| height                                 |
| 16..20| stride (`width * 4`)                   |
| 20..24| seq (increments by one per frame)      |
| 24..28| payload_len                            |
| 28..32| rect_count                             |

A FrameLz4Tiles payload contains `rect_count` tiles back to back. Each tile is a 20-byte header
`[x, y, w, h, comp_len]` (u32 LE) followed by `comp_len` bytes of raw LZ4 block data, which decompresses
to `w * h * 4` tightly packed BGRA bytes.

## Build

From a normal command prompt on the Windows guest:

```bat
build.bat            :: builds SelkiesWinCapture.exe
build.bat --test     :: builds, then runs SelkiesWinCapture.exe --self-test
```

`build.bat` runs exactly:

```bat
C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /langversion:5 /target:exe /optimize+ /unsafe+ /platform:x64 /warnaserror+ /out:SelkiesWinCapture.exe SelkiesWinCapture.cs
```

This compiler supports C# 5 only, so the source deliberately avoids all C# 6+ syntax. Warnings are
promoted to errors in both `build.bat` and the installer.

## Automated installation and removal

Run PowerShell as Administrator. The installer uses a prebuilt `SelkiesWinCapture.exe` beside the
script when available; otherwise it compiles `SelkiesWinCapture.cs` with the in-box compiler. It runs
`--check`, creates or replaces an interactive logon task for the installing user, and starts it unless
`-SkipStart` is supplied. The task runs hidden at highest privilege and restarts after failures.

Install standalone SQSH capture through ivshmem (no pixel-bearing TCP connection):

```powershell
.\install.ps1 -Mode ivshmem
```

Install TCP capture with an explicit sidecar address:

```powershell
.\install.ps1 -Mode tcp -SidecarHost sidecar.example.invalid -Port 19120 -Fps 120
```

The defaults are `-InstallDir "$env:ProgramFiles\SelkiesWinCapture"`, `-Output auto`, `-TaskName
SelkiesWinCapture`, and `-LogFile "$env:ProgramData\SelkiesWinCapture\capture.log"`. `-SidecarHost`
is required in TCP mode and optional in ivshmem mode, where it enables only the control connection.
Use `-SkipStart` to register without starting.

The uninstaller is also idempotent. It stops the capture process, removes the task and installation
directory, and succeeds if they are already absent:

```powershell
.\uninstall.ps1
.\uninstall.ps1 -PurgeLogs
```

`-PurgeLogs` additionally removes `$env:ProgramData\SelkiesWinCapture`. Custom installations can pass
the same `-InstallDir` and `-TaskName` values to the uninstaller.

## Usage

```text
SelkiesWinCapture.exe [options]
  --host <host>            sidecar host to connect to          (default 127.0.0.1)
  --port <port>            sidecar TCP port                    (default 19120)
  --fps <1..240>           capture rate cap                    (default 120)
  --output <auto|N|name>   auto (VDD / highest Hz), flat index N from --self-test,
                           or a name such as DISPLAY2          (default auto)
  --console <0..255>       SQFF console_idx                    (default 0)
  --lz4 | --raw            dirty-rect LZ4 tiles or raw BGRA    (default --lz4)
  --ivshmem                publish zero-copy SQSH frames through ivshmem
  --shm-file <path>        use a pre-sized memory-mapped file with --ivshmem
  --log-file <path>        also log to a file, rotated at 5 MiB with 2 backups
  --stats-interval <sec>   stats period, 0 disables            (default 5)
  --check                  run non-destructive preflight diagnostics and exit
  --self-test              run built-in tests and exit 0 on pass
  --version                print version information and exit
  --help                   show option help
```

With `--ivshmem`, omit `--host` for pure standalone operation: no TCP socket is created. If `--host`
is explicitly supplied, the daemon maintains a control-only SQFF connection for `ResizeCmd` and
`Heartbeat`; pixels still go only through shared memory. `--lz4` and `--raw` select the TCP pixel
encoding and do not change SQSH pixels. `--shm-file` replaces the device mapping with an existing,
pre-sized local file for testing; it does not create or resize the file.

`--version` prints the capture version and supported protocol versions, then exits successfully.

`--check` performs non-destructive preflight diagnostics and exits `0` when all critical checks pass,
or `1` otherwise. It reports the Windows version and architecture, the interactive session ID, all
DXGI adapters and outputs with resolution/refresh/VDD status, and the output selected by `--output
auto`. Session 0 produces a warning because Desktop Duplication requires an interactive session. The
ivshmem check queries the Red Hat device interface and reports its BAR size in MiB; this is
informational normally and critical when `--ivshmem` is supplied. TCP mode, or an explicit `--host`,
also enables a 1500 ms reachability probe that connects and closes without sending data:

```bat
SelkiesWinCapture.exe --check --ivshmem
SelkiesWinCapture.exe --check --host sidecar.example.invalid --port 19120
```

`--log-file <path>` adds thread-safe file logging while retaining console output. Parent directories
are created automatically. Lines have full `[YYYY-MM-DD HH:MM:SS.fff]` timestamps. At 5 MiB the active
file is rotated to `<path>.1`, an older `.1` becomes `<path>.2`, and the previous `.2` is deleted.
The active file plus two backups are retained. `--help` lists all options.

`--self-test` checks the following and exits `0` only if every check passes:
- the exact SQFF header bytes and the heartbeat explicit-release flag `0x80`;
- the x64 sizes and field offsets of every interop struct;
- LZ4 known vectors (byte-identical to the reference liblz4 output);
- 234 LZ4 encode/decode round trips (RLE and overlapping matches, incompressible data, desktop-like
  BGRA, long literal and match lengths, and matches at the 64 KiB window edge), using a strict
  spec-checking decoder;
- dirty-rect clamping, merging and coverage;
- full SQFF frame messages, parsed back exactly as the sidecar would parse them;
- the exact 64-byte SQSH header, x64 `IVSHMEM_MMAP` layout and IOCTL values, page-aligned slot math for
  1920x1080 and 1280x720, synthetic keyframe/dirty-rect/geometry-flip publishes with pixel checks,
  and `ACCESS_LOST` invalidation/re-arm with monotonic sequence checks;
- `ResizeCmd` bounds, including acceptance of 1920x1080 and 8192x8192 and rejection of oversized or
  zero-sized requests;
- parsing for `--version`, `--check`, `--log-file`, `--ivshmem`, `--shm-file`, `--host`, and `--port`;
- deterministic log rotation with a 256-byte test limit and two backups, including size bounds and
  temporary-file cleanup.

On Windows it also lists the DXGI outputs and tries one live duplication; a failed duplication only
produces a warning and does not fail the test.

The stats line, printed every `--stats-interval` seconds, shows the capture fps, the dirty-area
percentage, Mbps on the wire, the number of keyframes and raw frames, the average ms to compress one
tile, and the encode ms per frame. In `--ivshmem` mode it instead shows ivshmem fps, dirty-area
percentage, MB/s copied into shared memory, and average copy ms per frame.

## Zero-copy SQSH publishing over ivshmem

1. **Create the shared backing object on the QEMU command line.** Add these arguments, adjusting the
   size for the largest resolution the guest can use:

   ```sh
   -object memory-backend-file,size=64M,share=on,mem-path=/run/vmshare/fastframe.shm,id=ffshm \
   -device ivshmem-plain,memdev=ffshm
   ```

   Point the fast-frame shared-memory poller at the same backing file:

   ```sh
   FASTFRAME_SHM_PATH=/run/vmshare/fastframe.shm
   ```

2. **Install the Red Hat VirtIO `ivshmem` Windows driver** from the virtio-win guest driver package.
   Install its `ivshmem.inf` on the ivshmem PCI device, then confirm that Device Manager reports the
   device as working. The daemon discovers the device through `GUID_DEVINTERFACE_IVSHMEM`; it does not
   need a device path or TCP address on the command line.

3. **Run in the interactive guest session:**

   ```bat
   SelkiesWinCapture.exe --ivshmem
   ```

   This is standalone and opens no TCP socket. Add an explicit `--host` only if remote resize and
   heartbeat control are also wanted. As with TCP mode, Desktop Duplication cannot run in session 0.

The daemon requests a write-combined user-mode BAR2 mapping and falls back to non-cached or legacy
zero-length mapping input when required by an older driver. It releases the mapping with
`IOCTL_IVSHMEM_RELEASE_MMAP` during shutdown. `--shm-file <path>` is a local test hook that uses
`CreateFileMappingW` and `MapViewOfFile` instead of the device; the file must already be large enough.

### SQSH v1 layout and publication

The first page is reserved for the header. Its used portion is 16 little-endian `u32` fields (64 bytes):

| Offset | Field | Value / meaning |
|--------|-------|-----------------|
| 0 | magic | `SQSH` (`0x48535153` as a little-endian `u32`) |
| 4 | version | `1` |
| 8 | seq | monotonically increasing, wrapping `u32`; published last |
| 12 | active_slot | `0` or `1` |
| 16 | console_idx | selected console |
| 20, 24 | width, height | current frame geometry |
| 28 | stride | `width * 4` |
| 32 | pixman_format | `0x20020888` (`PIXMAN_X8R8G8B8`) |
| 36 | slot0_offset | `4096` |
| 40 | slot1_offset | `4096 + slot_size` |
| 44 | slot_size | frame bytes rounded up to a 4096-byte page |
| 48, 52, 56, 60 | dirty_x, dirty_y, dirty_w, dirty_h | bounding box of this frame's dirty rects |

For a frame of `width * height`, define `raw_bytes = height * width * 4` and
`slot_size = ceil(raw_bytes / 4096) * 4096`. The mapping must contain at least
`4096 + 2 * slot_size` bytes. Both slots are always reserved and their offsets are validated before any
pixels are written.

The first frame is a full keyframe in slot 0. A geometry change flips to the other slot and publishes a
full keyframe, so the previous mapping remains intact. Updates with unchanged geometry copy only dirty
rows directly from the mapped DXGI staging texture into the current active slot, without an intermediate
pixel buffer. Keeping that slot steady lets the reader issue `UpdateMap`
without duplicating a descriptor or recreating a shared-memory pool. After all pixels and header fields
are written, a memory barrier and an atomic exchange publish the incremented `seq` last.

## Pairing with the 120 Hz Virtual Display Driver and selkies-qemu

1. **Install the MikeTheTech Virtual Display Driver** in the Windows guest (from the
   `VirtualDrivers/Virtual-Display-Driver` project on GitHub). In its settings XML, add the
   resolutions you want to stream at a 120 Hz refresh rate, for example `1920x1080@120` and
   `2560x1440@120`.
   - A `ResizeCmd` can only switch to modes the driver offers. If the exact size isn't listed, the
     daemon picks the nearest one and logs it.
   - It is usually best to make the virtual display the only display or the primary one, so that the
     desktop and taskbar live on the captured output.
2. **Enable the fast-frame listener on the selkies-qemu side.** Set `FASTFRAME_LISTEN` to a
   `host:port` the guest can reach (port `19120` by default), and make sure the guest network path to
   that port is open: a forwarded port, a bridge, or a QEMU `guestfwd` rule.
3. **Run the daemon in the interactive user session.** Desktop Duplication does not work from a
   service or from session 0. Use `install.ps1` from an elevated PowerShell prompt to create the
   interactive logon task; pass `-Mode tcp -SidecarHost <sidecar-host>` for TCP capture. The connection
   is outbound only, so no inbound firewall rule is needed in the guest.
4. Check the log:
   - On startup it should print `duplicating \\.\DISPLAYn (...@120Hz, VDD)`.
   - Every 5 s it prints a stats line.
   - Resizing the browser window on the Selkies side should log `resize: ... ok`, followed by a
     duplication recreate and a keyframe.

## Notes and limitations

- **Sidecar limits:** the TCP daemon follows the limits in `src/fastframe.rs`: frames up to 8192x8192,
  at most 4096 tiles per message, and 64 MiB of payload per message. A frame that would break these
  limits is dropped with a warning instead of being sent, because the sidecar would drop the
  connection. In practice this only matters with `--raw` above about 5K resolution. SQSH additionally
  requires a mapping large enough for the header page and two page-aligned frame slots.
- **Mouse cursor:** the cursor is not composited into frames. The pointer shape is left to the Selkies
  client and cursor channel, which keeps dirty regions small.
- **Formats:** the desktop must be BGRA8. `DuplicateOutput` always delivers BGRA8, even when HDR is on.
- **Rotated outputs:** a rotated output is streamed in its unrotated (scan-out) orientation.
- **Protected content:** DRM-protected content shows up black, as with any duplication API.
- **Concurrent duplications:** only a limited number of Desktop Duplication sessions may run per output
  at once (`DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`). Close other capture tools if init keeps failing.
