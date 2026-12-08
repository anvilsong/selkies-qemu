# SelkiesWinCapture

A Windows guest daemon that captures the desktop at up to 240 fps (120 fps by default) using
**DXGI Desktop Duplication**. It sends only the changed (dirty) regions, compressed as LZ4 tiles,
to the `selkies-qemu` fast-frame sidecar over the **SQFF v1** protocol.

- A single C# 5 source file with no dependencies: no NuGet, no SharpDX/Vortice, no Visual Studio, no SDK.
- It builds with the C# compiler that ships with every Windows 10/11 install (.NET Framework 4.x `csc.exe`).
- It only calls the standard Windows libraries `dxgi.dll`, `d3d11.dll`, `user32.dll` and `kernel32.dll`, reaching COM directly through vtables.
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
   texture, and the next frame sent is a keyframe.
6. **Reading from the sidecar.** A background reader thread on the same TCP connection handles:
   - **`ResizeCmd` (7):** switches the captured display to `width x height` using
     `ChangeDisplaySettingsExW(CDS_UPDATEREGISTRY)`. It prefers the `--fps` refresh rate, then 120 Hz,
     then the highest rate available. The mode change raises `ACCESS_LOST`, and capture re-syncs
     automatically with a keyframe.
   - **`Heartbeat` (8):** echoed back. The daemon also sends its own heartbeat after 1 s with no traffic.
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
C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /target:exe /optimize+ /unsafe+ /platform:x64 /out:SelkiesWinCapture.exe SelkiesWinCapture.cs
```

This compiler supports C# 5 only, so the source deliberately avoids all C# 6+ syntax.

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
  --stats-interval <sec>   stats period, 0 disables            (default 5)
  --self-test              run built-in tests and exit 0 on pass
```

`--self-test` checks the following and exits `0` only if every check passes:
- the exact SQFF header bytes;
- the x64 sizes and field offsets of every interop struct;
- LZ4 known vectors (byte-identical to the reference liblz4 output);
- 234 LZ4 encode/decode round trips (RLE and overlapping matches, incompressible data, desktop-like
  BGRA, long literal and match lengths, and matches at the 64 KiB window edge), using a strict
  spec-checking decoder;
- dirty-rect clamping, merging and coverage;
- full SQFF frame messages, parsed back exactly as the sidecar would parse them.

On Windows it also lists the DXGI outputs and tries one live duplication; a failed duplication only
produces a warning and does not fail the test.

The stats line, printed every `--stats-interval` seconds, shows the capture fps, the dirty-area
percentage, Mbps on the wire, the number of keyframes and raw frames, the average ms to compress one
tile, and the encode ms per frame.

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
   service or from session 0. The simplest setup is a logon task:

   ```bat
   schtasks /Create /TN SelkiesWinCapture /SC ONLOGON /RL HIGHEST ^
     /TR "\"C:\SelkiesWinCapture\SelkiesWinCapture.exe\" --host <sidecar-host> --port 19120"
   ```

   Replace `<sidecar-host>` with the address at which the guest reaches the selkies-qemu sidecar. The
   connection is outbound only, so no inbound firewall rule is needed in the guest.
4. Check the log:
   - On startup it should print `duplicating \\.\DISPLAYn (...@120Hz, VDD)`.
   - Every 5 s it prints a stats line.
   - Resizing the browser window on the Selkies side should log `resize: ... ok`, followed by a
     duplication recreate and a keyframe.

## Notes and limitations

- **Sidecar limits:** the daemon follows the limits in `src/fastframe.rs`: frames up to 8192x8192, at
  most 4096 tiles per message, and 64 MiB of payload per message. A frame that would break these
  limits is dropped with a warning instead of being sent, because the sidecar would drop the
  connection. In practice this only matters with `--raw` above about 5K resolution.
- **Mouse cursor:** the cursor is not composited into frames. The pointer shape is left to the Selkies
  client and cursor channel, which keeps dirty regions small.
- **Formats:** the desktop must be BGRA8. `DuplicateOutput` always delivers BGRA8, even when HDR is on.
- **Rotated outputs:** a rotated output is streamed in its unrotated (scan-out) orientation.
- **Protected content:** DRM-protected content shows up black, as with any duplication API.
- **Concurrent duplications:** only a limited number of Desktop Duplication sessions may run per output
  at once (`DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`). Close other capture tools if init keeps failing.
