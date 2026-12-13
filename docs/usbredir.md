# Virtual USB Devices with SPICE `usbredir`

`selkies-qemu` includes a pure-Rust, host-side SPICE `usbredir` v0.7+
protocol engine in `src/usbredir.rs`. It presents virtual USB Human Interface
Devices (HID) and a USB Video Class (UVC) camera directly to QEMU's xHCI
controller.

The same virtual descriptors work with macOS 14/15, Windows 10/11, and Linux
guests through their native USB drivers. The USB path needs no custom guest
driver, no guest kernel extension, no Apple developer signing flow, and no
change to System Integrity Protection. The engine itself does not open
`/dev/uinput`; keep the legacy raw-pointer bridge disabled when a strictly
uinput-free configuration is required.

## 1. Architecture and Scope

```text
 Selkies browser input and event sockets
                  |
                  v
      Rust usbredir device engine
                  |
        Unix chardev socket
                  |
       QEMU usb-redir -> xHCI
                  |
       Native guest USB/HID/UVC drivers
```

QEMU is the chardev server. The sidecar connects as the `usbredir` **usb-host**
peer, announces the virtual device, and reconnects after socket failures.
Backoff starts at 250 ms and is capped at five seconds.

The input integration described here applies to `BACKEND=dbus`. The protocol
engine can be spawned independently, but browser gamepad and relative-pointer
routing is connected to the D-Bus backend.

### Current integration boundaries

The device engine and the top-level runtime have different feature boundaries:

- The DualShock 4 input path is connected for Selkies gamepad slot 0.
- Guest rumble and lightbar output reports are decoded into a change handle.
  An optional Unix-stream sink emits newline-delimited JSON for an external
  haptics consumer. There is no direct physical-controller or browser haptics
  actuator in this tree.
- Relative pointer motion on `USBREDIR_SOCKET` uses the virtual USB mouse
  whenever the guest polls it. On this legacy integration, only motion uses the
  handle; buttons and wheel events continue through the existing QEMU mouse path.
- `USBREDIR_INPUT_SOCKET` connects the full keyboard, absolute-tablet, and
  relative-pointer composite to D-Bus host input, with pre-boot fallback.
- The UVC device can enumerate, negotiate, and stream MJPEG. Until a producer
  supplies a frame, it emits a neutral grey placeholder at the negotiated size.
- `USBREDIR_WEBCAM_SOURCE` feeds raw MJPEG from a Unix socket, FIFO, or file.
  `ENABLE_WEBCAM=true` also enables Selkies webcam support and selects its
  default `selkies_webcam0.sock` discovery path when no source is explicit.

These distinctions matter during verification. Live video requires a producer
with the expected MJPEG format and resolution. Rumble feedback requires a
consumer of the optional JSON stream.

## 2. Supported Virtual Devices

Use a dedicated device when native device identity matters. Use `all` to put
three functions on one `usb-redir` chardev.

| `USBREDIR_DEVICE` | USB identity | Functions |
|---|---|---|
| `gamepad` | Sony DualShock 4 v2, `054C:09CC`, full speed | One HID interface with interrupt IN `0x84` and interrupt OUT `0x03`. Native DualShock 4 identification is preserved. |
| `mouse` | `1D6B:0106`, full speed | Boot-compatible five-button relative HID mouse with vertical wheel, horizontal AC Pan, and 16-bit motion. Interrupt IN is `0x81`. |
| `webcam` | `1D6B:0107`, high speed | UVC 1.1 MJPEG camera with VideoControl and VideoStreaming interfaces and bulk IN `0x81`. |
| `all` | `1D6B:0108`, high speed | Composite mouse on interface 0, DS4-layout gamepad on interface 1, and UVC camera on interfaces 2 and 3 behind an Interface Association Descriptor. |
| `keyboard` | `1D6B:010A`, full speed | Boot keyboard with interrupt IN `0x81` and a 1 ms poll interval. |
| `tablet` | `1D6B:010B`, full speed | Absolute five-button tablet with vertical wheel and horizontal AC Pan. |
| `hid` / `hid-composite` | `1D6B:0109`, high speed | One 1000 Hz keyboard, absolute tablet, and relative mouse on interfaces 0–2. `USBREDIR_INPUT_SOCKET` selects this personality automatically. |

The composite gamepad uses the DS4 report layout but cannot use Sony's VID/PID
inside the composite device. Guests therefore bind it as a generic HID
controller. Use dedicated per-function sockets when native DualShock 4
identification, `GCController` identity, or `hid-playstation` matching is
important.

All personalities use USB 2.0 descriptors. The real DualShock 4's USB-audio
interfaces are intentionally omitted; only its HID interface is modeled.

## 3. DualShock 4 v2 Gamepad

### 3.1 Input report `0x01`

The dedicated gamepad sends a 64-byte USB HID input report with report ID
`0x01`. Neutral sticks are 128, triggers are zero, and the D-pad hat is 8 for
released.

| Byte range | Meaning |
|---|---|
| 0 | Report ID `0x01`. |
| 1 | Left stick X, unsigned 0 through 255. |
| 2 | Left stick Y, unsigned 0 through 255. |
| 3 | Right stick X, unsigned 0 through 255. |
| 4 | Right stick Y, unsigned 0 through 255. |
| 5 | Low nibble: D-pad hat 0 through 7 clockwise from north, or 8 when released. High nibble: Square, Cross, Circle, and Triangle bits. |
| 6 | L1, R1, L2, R2, Share, Options, L3, and R3 button bits, starting at bit 0. |
| 7 | Bits 0 and 1: PS and touchpad-click buttons. Bits 2 through 7: six-bit report counter. |
| 8 | L2 analog trigger, unsigned 0 through 255. |
| 9 | R2 analog trigger, unsigned 0 through 255. |
| 10–11 | Little-endian sensor timestamp in units of approximately 5.33 microseconds. |
| 12–63 | DS4 vendor area for sensor, status, and touch data. The engine reports a connected controller, full battery, resting sensors, and inactive touch contacts. |

The sidecar translates Selkies' Xbox 360-layout evdev event stream into this
DS4 state. It maps both sticks, both analog triggers, the D-pad, face buttons,
shoulder buttons, Share, Options, L3, R3, and PS. It releases the virtual
inputs when the event feeder disconnects.

The dedicated full-speed endpoint uses a 5 ms poll interval. The high-speed
composite gamepad uses a 4 ms interval. Reports are emitted when input changes
and the guest has enabled interrupt IN receiving.

The HID descriptor also declares the feature reports expected by DS4-aware
drivers. The engine supplies calibration, identity, and firmware data for the
supported feature IDs, including `0x02`, `0x12`, `0x81`, and `0xA3`.

### 3.2 Output report `0x05` and rumble

The guest can send a 32-byte output report with report ID `0x05` through
interrupt OUT or HID `SET_REPORT` on the control endpoint.

| Byte | Meaning |
|---:|---|
| 0 | Report ID `0x05`. |
| 1 | Valid flags: bit 0 motors, bit 1 lightbar, bit 2 blink. |
| 4 | Weak, high-frequency right-motor intensity. |
| 5 | Strong, low-frequency left-motor intensity. |
| 6–8 | Lightbar red, green, and blue intensities. |

The remaining bytes follow the DS4 output-report layout. The sidecar publishes
changes to `UsbRedirRumbleHandle`. Set `USBREDIR_RUMBLE_SOCKET` to a Unix-stream
socket on which an external consumer is listening to receive compact JSON lines:

```json
{"weak":64,"strong":192,"led_r":1,"led_g":2,"led_b":3}
```

Values are decimal bytes. Updates are rate-limited to one every 16 ms and
coalesced around the latest state. Identical motor/LED values are suppressed;
flag-only changes do not produce another JSON line. The sink connects outward
and retries after failure. Selkies' gamepad event socket is unidirectional for
browser input and cannot carry this reverse channel. The JSON consumer must
perform any desired physical or browser haptics action.

### 3.3 Required Selkies gamepad settings

Set:

```sh
export ENABLE_GAMEPAD=true
export GAMEPAD_SLOTS=1
```

`ENABLE_GAMEPAD` allows Selkies to expose the slot-0 event socket consumed by
the USB feeder. The sidecar disables the competing legacy per-session uinput
gamepad bridge when a USB gamepad is configured. USB redirection replaces
slot 0 only; use one gamepad slot for this path.

## 4. HID Relative Mouse

The mouse exposes a boot-compatible HID interface and a seven-byte report in
report protocol. It needs no report ID.

| Byte range | Meaning |
|---|---|
| 0 | Five-button mask: bit 0 left, bit 1 right, bit 2 middle, bits 3 and 4 side buttons. |
| 1–2 | Signed little-endian 16-bit relative X delta. |
| 3–4 | Signed little-endian 16-bit relative Y delta. |
| 5 | Signed 8-bit vertical wheel delta. |
| 6 | Signed 8-bit horizontal AC Pan delta. |

The report-descriptor logical range for X and Y is -32767 through 32767.
Larger accumulated deltas are split across reports rather than discarded.
Wheel and pan overflow are also carried forward. Reports are emitted at the
1 ms endpoint poll interval while the guest is receiving them.

Boot protocol uses three-byte reports with three buttons and signed 8-bit X/Y
motion. Report protocol enables all five buttons, 16-bit motion, vertical
wheel, and horizontal pan.

For pointer-lock and FPS-style input, the D-Bus backend first offers each
unaccelerated relative motion event to the USB mouse. The event is used only
when QEMU is connected and the guest is polling the interrupt IN endpoint.
Otherwise, the existing relative-QEMU, legacy raw-pointer, or absolute-motion
fallback handles it.

To avoid creating the legacy `/dev/uinput` relative-mouse bridge, set:

```sh
export ENABLE_RAW_POINTER=false
```

This does not disable the USB relative mouse. `ENABLE_RAW_POINTER` controls the
older `virtio-input-host-pci` fallback, not the `usbredir` engine.

For the legacy `USBREDIR_SOCKET=mouse|all` integration, the top-level D-Bus
integration calls only the relative-motion method. Pointer buttons and wheel
events therefore remain on the normal QEMU mouse channel even when USB relative
motion is active. Use `USBREDIR_INPUT_SOCKET` (section 8) for complete keyboard,
tablet, relative-button, and wheel routing.

## 5. UVC 1.1 MJPEG Webcam

### 5.1 Descriptors and negotiation

The camera is a high-speed USB device with a Video Interface Collection:

- VideoControl contains a camera input terminal, a processing unit, and a USB
  streaming output terminal.
- VideoStreaming advertises MJPEG format index 1 and a bulk IN endpoint with a
  512-byte maximum packet size.
- An Interface Association Descriptor groups VideoControl and VideoStreaming.
- Color-matching descriptors use BT.709 primaries and transfer with the SMPTE
  170M matrix.

Two frame descriptors are available at a nominal 30 FPS:

| Frame index | Resolution | `dwFrameInterval` |
|---:|---|---:|
| 1 | 640x480 | `333333` in 100 ns units |
| 2 | 1280x720 | `333333` in 100 ns units |

The descriptors offer a 16 KiB `dwMaxPayloadTransferSize`. The probe and commit
controls use the UVC 1.1 26-byte structure. The engine implements `SET_CUR`,
`GET_CUR`, `GET_MIN`, `GET_MAX`, `GET_RES`, `GET_DEF`, `GET_LEN`, and `GET_INFO`
where applicable.

`VS_PROBE` negotiation keeps supported hint fields but constrains the stream to
format 1, a known frame index, and the 30 FPS interval. `VS_COMMIT` applies the
negotiated structure and starts streaming. Changing configuration, stopping
the relevant stream, or clearing endpoint halt stops video as appropriate.

### 5.2 MJPEG payload framing

Each MJPEG image is split into UVC bulk payloads. Every payload starts with a
12-byte header:

| Offset | Size | Field | Meaning |
|---:|---:|---|---|
| 0 | 1 | `HLE` | Header length, always 12. |
| 1 | 1 | `BFH` | Bit 0 FID, bit 1 EOF, bit 2 PTS, bit 3 SCR, bit 7 EOH. |
| 2 | 4 | `PTS` | Little-endian presentation timestamp. |
| 6 | 4 | `SCR.STC` | Little-endian source clock value derived from the 48 MHz device clock. |
| 10 | 2 | `SCR.SOF` | Little-endian start-of-frame counter. |
| 12 | variable | MJPEG data | The next segment of the JPEG image. |

FID toggles between images. EOF is set only on the final payload of an image.
PTS and SCR are present in every payload. Bulk requests are completed as
payload bytes become available.

A producer should publish complete MJPEG frames matching the committed
resolution. The engine repeats the latest image at 30 FPS. Until the first
image arrives, it constructs a valid neutral grey MJPEG placeholder at that
resolution.

### 5.3 Live MJPEG source

Set `USBREDIR_WEBCAM_SOURCE` to a raw MJPEG producer:

```sh
export USBREDIR_WEBCAM_SOURCE=/run/vmshare/webcam.mjpeg
```

The feeder accepts a Unix-stream socket, FIFO, or regular file. A socket or
file is opened by the sidecar; a Unix socket producer must accept that
connection. Sources are retried with backoff from 250 ms to five seconds, and
a regular file is reopened after EOF.

An incremental parser finds JPEG SOI (`FF D8`) and EOI (`FF D9`) markers across
arbitrary read boundaries. It can emit several frames from one read. Garbage
between frames is ignored. Frames are capped at 4 MiB including markers;
oversized frames are discarded through EOI before parsing resumes.

The source must produce complete MJPEG images matching the guest's committed
resolution. The UVC engine repeats the newest image at 30 FPS and uses the grey
placeholder only until the first image arrives.

When `ENABLE_WEBCAM=true` and `USBREDIR_WEBCAM_SOURCE` is empty, the sidecar
derives the source from `SELKIES_WEBCAM_SOCKET_PATH`, or from `XDG_RUNTIME_DIR`
when that override is empty. It appends `selkies_webcam0.sock`. This connects
Selkies' standard webcam producer discovery path to the virtual UVC device when
a webcam personality is configured.

## 6. Guest OS Parity

The device descriptors are the same across guests. Driver names and privacy
controls differ.

| Guest | Dedicated DS4 gamepad | Relative mouse | UVC webcam |
|---|---|---|---|
| macOS 14/15 | Native HID support and `GCController` for the Sony-identified device | Native HID mouse | Native UVC camera support |
| Windows 10/11 | Native HID game controller | Native HID mouse | Native `usbvideo.sys` camera |
| Linux | `hid-playstation` on kernels that provide it, or `hid-sony` on supported older stacks | `usbhid` | `uvcvideo` |

For `USBREDIR_DEVICE=all`, replace the DS4-specific gamepad column with the
guest's generic HID controller support. The mouse and camera retain their
standard class drivers.

The composite HID keyboard and tablet bind through `AppleUSBHID` on macOS,
`hidusb` on Windows 11, and `usbhid` on Linux. They use only standard in-box
class drivers; SIP can remain enabled on macOS.

Native OS privacy rules still apply. For example, a macOS application can
require camera permission even though the virtual camera needs no custom
driver. The DS4 model has no USB-audio function, so the absence of a DS4 audio
device is expected.

## 7. `usbredir` Protocol and xHCI Requirements

### 7.1 Packet framing and capabilities

Every packet starts with a little-endian `usb_redir_header`:

```text
type: u32 | length: u32 | id: u32 or u64
```

The header is 12 bytes with 32-bit IDs. It becomes 16 bytes after both peers
advertise `64bits_ids`. The `hello` packet always uses the 12-byte form. Its
68-byte payload contains a 64-byte version string and one 32-bit capability
word.

The sidecar advertises `HOST_CAPS = 0x7E`, bits 1 through 6:

| Bit | Capability | Effect |
|---:|---|---|
| 1 | `connect_device_version` | Includes `device_version_bcd` in `device_connect`. |
| 2 | `filter` | Supports device-filter messages. |
| 3 | `device_disconnect_ack` | Allows acknowledged graceful detach. |
| 4 | `ep_info_max_packet_size` | Includes per-endpoint maximum packet sizes. Required by QEMU's xHCI attach path. |
| 5 | `64bits_ids` | Enables 64-bit packet IDs and 16-byte headers after negotiation. Required by xHCI. |
| 6 | `32bits_bulk_length` | Enables the high 16 bits of bulk transfer lengths. Required by xHCI. |

After `hello`, the sidecar sends `interface_info`, `ep_info`, and
`device_connect`. QEMU then forwards control transfers, interrupt traffic, and
bulk requests to the virtual device. The initial hello wait has a ten-second
timeout.

The engine does not advertise bulk streams or the newer bulk-receiving
capability. UVC uses ordinary bulk IN requests with 32-bit lengths.

### 7.2 QEMU configuration

xHCI is required. Add the controller if the VM does not already have one, then
attach a `usb-redir` device to its `xhci.0` bus.

For one device on the requested socket:

```text
-device qemu-xhci,id=xhci
-chardev socket,id=usb0,path=/run/vmshare/usbredir.sock,server=on,wait=off
-device usb-redir,chardev=usb0,bus=xhci.0
```

If the VM's primary `xhci.0` controller has no free root-hub ports (for
example, `dockurr/macos` fills all four ports on `xhci.0`, including
`usb-tablet` on port 4), add a dedicated secondary xHCI controller and attach
the redirector(s) to it so existing boot/input devices are untouched:

```text
-device nec-usb-xhci,id=usbredirhci
-chardev socket,id=usb0,path=/run/vmshare/usbredir.sock,server=on,wait=off
-device usb-redir,chardev=usb0,bus=usbredirhci.0
```

QEMU listens on `/run/vmshare/usbredir.sock`; the sidecar connects to it. Do
not reverse the server/client roles. The socket directory must be visible at
the same path in both environments and accessible to both processes.

For dedicated gamepad, mouse, and webcam functions, use separate chardevs and
unique IDs:

```text
-device qemu-xhci,id=xhci
-chardev socket,id=usb0,path=/run/vmshare/usbredir.sock,server=on,wait=off
-device usb-redir,chardev=usb0,bus=xhci.0
-chardev socket,id=usb1,path=/run/vmshare/usbredir-mouse.sock,server=on,wait=off
-device usb-redir,chardev=usb1,bus=xhci.0
-chardev socket,id=usb2,path=/run/vmshare/usbredir-webcam.sock,server=on,wait=off
-device usb-redir,chardev=usb2,bus=xhci.0
```

The matching sidecar setting is:

```sh
export USBREDIR_SOCKET=gamepad=/run/vmshare/usbredir.sock,mouse=/run/vmshare/usbredir-mouse.sock,webcam=/run/vmshare/usbredir-webcam.sock
export ENABLE_GAMEPAD=true
export GAMEPAD_SLOTS=1
export ENABLE_RAW_POINTER=false
export ENABLE_WEBCAM=true
```

Dedicated sockets preserve the Sony VID/PID on the gamepad. The webcam setting
uses Selkies source discovery; the UVC device shows grey until that source
publishes a frame. For explicit live bridges, configure paths such as:

```sh
export USBREDIR_WEBCAM_SOURCE=/run/vmshare/webcam.mjpeg
export USBREDIR_RUMBLE_SOCKET=/run/vmshare/rumble.sock
```

The MJPEG producer and rumble JSON consumer are separate from QEMU's chardev
sockets and must be supplied by the deployment.

### 7.3 Single-socket and composite examples

A single socket path uses `USBREDIR_DEVICE` to choose its personality:

```sh
export USBREDIR_SOCKET=/run/vmshare/usbredir.sock
export USBREDIR_DEVICE=gamepad
export ENABLE_GAMEPAD=true
export GAMEPAD_SLOTS=1
```

For all three functions on that same QEMU chardev, use:

```sh
export USBREDIR_SOCKET=/run/vmshare/usbredir.sock
export USBREDIR_DEVICE=all
export ENABLE_GAMEPAD=true
export GAMEPAD_SLOTS=1
export ENABLE_RAW_POINTER=false
export ENABLE_WEBCAM=true
```

The second example creates the generic-HID composite gamepad, not a
Sony-identified dedicated DS4.

### 7.4 Environment reference

| Variable | Default and parsing | Purpose |
|---|---|---|
| `USBREDIR_SOCKET` | Empty: all USB redirection tasks are disabled. Whitespace around entries, kinds, and paths is trimmed. | One socket path, or comma-separated `path` / `kind=path` entries. Each function and each path may appear once. |
| `USBREDIR_DEVICE` | `gamepad`. Values are trimmed and case-insensitive. | Default personality for entries without `kind=`. Accepts `gamepad`, `mouse`, `webcam`, `all`, `keyboard`, `tablet`, and `hid-composite`. Aliases: `ds4`, `uvc`, `composite`, and `hid`. An empty value also selects `gamepad`. |
| `USBREDIR_INPUT_SOCKET` | Empty: composite input is disabled. Whitespace is trimmed. | One dedicated QEMU chardev path for the 1000 Hz keyboard + tablet + relative-mouse composite. See section 8 for QEMU flags and readiness fallback. |
| `ENABLE_GAMEPAD` | `false`. Accepts `1`, `0`, `true`, `false`, `yes`, and `no`, case-insensitively. | Enables Selkies gamepad events for the USB slot-0 feeder. A configured USB gamepad without this setting logs a warning and receives no Selkies input. |
| `GAMEPAD_SLOTS` | `1`; valid configured range is 1 through 4. | USB redirection replaces slot 0 only. Keep it at `1` for this path. |
| `ENABLE_RAW_POINTER` | `false`; uses the same boolean parser. | Controls the legacy uinput relative-pointer bridge. Keep it `false` for a uinput-free USB configuration. |
| `ENABLE_WEBCAM` | `false`; uses the same boolean parser. | Sets `SELKIES_WEBCAM_ENABLED`. When a UVC personality exists and no explicit source is set, it also selects the standard Selkies `selkies_webcam0.sock` source. |
| `USBREDIR_WEBCAM_SOURCE` | Empty unless derived from `ENABLE_WEBCAM=true`. Whitespace is trimmed. | Raw MJPEG Unix socket, FIFO, or file. Automatic discovery uses `SELKIES_WEBCAM_SOCKET_PATH`, or `XDG_RUNTIME_DIR` when empty, plus `selkies_webcam0.sock`. |
| `USBREDIR_RUMBLE_SOCKET` | Empty: JSON sink disabled. Whitespace is trimmed. | Unix-stream socket used for newline-delimited weak/strong motor and lightbar JSON updates. An external consumer must listen on it. |
| `LOG_LEVEL` | `info`. `debug`, `warn`, and `error` are also accepted; `warning` is an alias for `warn`. | Use `debug` for negotiation and source/sink connection diagnostics. |

Invalid device names, duplicate functions, duplicate paths, empty entries, and
`all` combined with another entry containing the same function are rejected.
A plain path in a multi-entry list uses `USBREDIR_DEVICE` as its personality.

## 8. Single-Chardev 1000 Hz Composite HID Input

`USBREDIR_INPUT_SOCKET` enables a dedicated `1D6B:0109` device named
`Selkies 1000Hz HID Composite` (serial `SQ-HID-0001`). It needs no QEMU patch
and exposes three functions on one `usb-redir` chardev:

| Interface | Function | Interrupt IN | High-speed `bInterval` |
|---|---|---|---|
| 0 | Boot keyboard, 8-byte report, LEDs, idle and protocol controls | `0x81` | 4 = 1 ms |
| 1 | Absolute tablet, five buttons, 0–32767 X/Y, vertical wheel and AC Pan | `0x82` | 4 = 1 ms |
| 2 | Relative five-button mouse for pointer lock and unaccelerated motion | `0x83` | 4 = 1 ms |

The dedicated `keyboard` and `tablet` personalities use full-speed `bInterval=1`,
also 1 ms. Composite motion coalesces to the latest absolute position and
accumulates wheel deltas; discrete key and button transitions remain ordered.
Keyboard tracking supports six-key rollover reporting and recovery.

Set this only on the `selkies-qemu` sidecar:

```sh
export USBREDIR_INPUT_SOCKET=/run/vmshare/usbredir-input.sock
export ENABLE_RAW_POINTER=false
```

The socket directory must be shared at the same path with QEMU. Keep the
existing QEMU `usb-tablet` and D-Bus display devices: they provide the automatic
fallback. `ENABLE_RAW_POINTER=false` only avoids the older uinput bridge; it is
not required to enable USB input.

### 8.1 `dockur/windows`

Append these QEMU arguments through the VM's `ARGUMENTS` setting:

```yaml
environment:
  ARGUMENTS: >-
    -device qemu-xhci,id=usbinputhci
    -chardev socket,id=usbinput,path=/run/vmshare/usbredir-input.sock,server=on,wait=off
    -device usb-redir,chardev=usbinput,bus=usbinputhci.0
```

### 8.2 `dockurr/macos`

A dedicated controller avoids consuming the remaining ports on the primary
macOS xHCI controller:

```yaml
environment:
  ARGUMENTS: >-
    -device nec-usb-xhci,id=usbinputhci
    -chardev socket,id=usbinput,path=/run/vmshare/usbredir-input.sock,server=on,wait=off
    -device usb-redir,chardev=usbinput,bus=usbinputhci.0
```

### 8.3 Proxmox

Add the equivalent single line to the VM configuration, then share the socket
path with the sidecar:

```text
args: -device qemu-xhci,id=usbinputhci -chardev socket,id=usbinput,path=/run/vmshare/usbredir-input.sock,server=on,wait=off -device usb-redir,chardev=usbinput,bus=usbinputhci.0
```

In every example QEMU is the chardev server and `selkies-qemu` connects to it.
Do not reverse those roles. If adding a second controller is unnecessary, an
existing xHCI controller with a free root-hub port can be used instead.

### 8.4 Automatic pre-boot and disconnect fallback

The USB input handle starts not ready. Before the guest OS HID driver binds —
for example in BIOS/OVMF, boot pickers, or FileVault unlock — browser keyboard
and pointer events continue through the existing QEMU D-Bus `Keyboard`/`Mouse`
interfaces. The handle becomes ready only after `SET_CONFIGURATION(1)` and an
interrupt IN polling request on at least one composite HID interface.

On the D-Bus-to-USB transition, held D-Bus keys and buttons are released first.
On USB reset, `SET_CONFIGURATION(0)`, or chardev disconnect, USB-held input is
released and subsequent events return to D-Bus. Focus loss releases both paths.
Multi-touch and `SetUIInfo` resize messages always remain on D-Bus.

`USBREDIR_INPUT_SOCKET` is independent of legacy `USBREDIR_SOCKET`, so existing
`gamepad`, `mouse`, `webcam`, and `all` profiles remain available. Use a unique
path and do not combine the dedicated composite with another keyboard/tablet
personality.

## 9. Troubleshooting and Verification

### 9.1 Check sidecar negotiation first

Normal startup messages include:

```text
usbredir virtual USB device enabled
usbredir connected to QEMU usb-redir chardev
```

Useful diagnostics include:

| Log message | Meaning and action |
|---|---|
| `waiting for QEMU usb-redir chardev socket` | QEMU is not listening yet, the path differs, or the socket is not accessible. Check all three. |
| `usbredir peer lacks capability required by xHCI` | The peer did not advertise `ep_info_max_packet_size`, `64bits_ids`, or `32bits_bulk_length`. Use a compatible QEMU `usb-redir` device on xHCI. |
| `timed out waiting for usbredir hello from QEMU` | The socket connected, but no protocol hello arrived. Verify that the chardev is attached to `usb-redir`, not another consumer. |
| `QEMU usb-redir filter rejected the virtual device` | Review the QEMU USB redirection filter policy. |
| `usbredir session ended — reconnecting` | The previous session closed. The supervisor retries with backoff; check the preceding error and QEMU device state. |
| `usbredir gamepad configured but ENABLE_GAMEPAD=0` | Set `ENABLE_GAMEPAD=true` so Selkies creates the event source. |

Use `LOG_LEVEL=debug` to see hello capabilities, feeder attachment, and live
source/sink connection diagnostics. Device readiness still depends on the guest
selecting the configuration and starting interrupt or bulk transfers.

### 9.2 Windows 10/11 verification

List connected devices:

```bat
pnputil /enum-devices /connected
```

Filter for all supported virtual USB identities in PowerShell:

```powershell
Get-PnpDevice -PresentOnly | Where-Object {
    $_.InstanceId -match 'VID_054C&PID_09CC|VID_1D6B&PID_010[6789AB]'
}
```

Expected results:

- `VID_054C&PID_09CC` for the dedicated DualShock 4.
- `VID_1D6B&PID_0106` for the mouse.
- `VID_1D6B&PID_0107` for the webcam.
- `VID_1D6B&PID_0108` for the gamepad/mouse/camera composite device.
- `VID_1D6B&PID_0109` for the 1000 Hz HID composite.
- `VID_1D6B&PID_010A` and `VID_1D6B&PID_010B` for the dedicated keyboard and tablet.

Confirm that a gamepad appears as a game controller and a webcam appears as a
camera. The camera uses the in-box `usbvideo.sys` driver. If a device has an
error state, inspect the sidecar hello and capability logs before installing
anything; no vendor driver package is required.

### 9.3 macOS 14/15 verification

Run:

```sh
system_profiler SPUSBDataType
ioreg -p IOUSB -l -w 0
```

Look for `Wireless Controller` and `054C:09CC` on the dedicated gamepad, or the
Selkies product names and their respective VID/PID values for other devices.
Check `GCController` for the dedicated DS4, the native pointer for the mouse,
and a UVC camera application for video. Grant camera privacy permission to the
application when requested.

### 9.4 Linux verification

List devices and their driver tree:

```sh
lsusb
lsusb -t
```

Useful focused queries are:

```sh
lsusb -d 054c:09cc
lsusb -d 1d6b:0106
lsusb -d 1d6b:0107
lsusb -d 1d6b:0108
lsusb -d 1d6b:0109
lsusb -d 1d6b:010a
lsusb -d 1d6b:010b
```

The dedicated gamepad should bind to `hid-playstation` or `hid-sony`, depending
on the kernel. Other mouse functions use `usbhid`, and the camera uses
`uvcvideo`. The composite gamepad normally uses the generic HID path.

### 9.5 Functional checks and common limitations

| Check | Expected result and next step |
|---|---|
| Gamepad does not respond | Set `ENABLE_GAMEPAD=true` and `GAMEPAD_SLOTS=1`, then connect browser gamepad slot 0. Look for `usbredir DS4 feeder attached to Selkies gamepad` at debug level and confirm the guest polls interrupt IN. |
| Rumble does not move a physical controller | Direct actuation is not implemented. Configure `USBREDIR_RUMBLE_SOCKET` and a consumer for its JSON weak/strong motor updates. Check the sink connection diagnostics when no JSON arrives. |
| Pointer Lock does not use the USB mouse | Generate unaccelerated relative pointer motion and confirm the guest is polling the mouse. When not ready, the D-Bus input path uses its normal fallback. Keep `ENABLE_RAW_POINTER=false` only when uinput avoidance is required; it is not needed to enable USB motion. |
| Legacy mouse buttons or wheel use another path | With `USBREDIR_SOCKET=mouse|all`, only relative motion uses that USB handle; buttons and wheel remain on QEMU's mouse interface. Use `USBREDIR_INPUT_SOCKET` for full pointer routing. |
| Camera is visible but always grey | No complete MJPEG frame has arrived. Check `USBREDIR_WEBCAM_SOURCE` or Selkies discovery, the source connection logs, SOI/EOI framing, the 4 MiB frame cap, and the committed resolution. Before the first frame, grey is expected and does not indicate a descriptor failure. |
| Camera selects another frame rate or format | The engine supports MJPEG format 1 at 640x480 or 1280x720, nominally 30 FPS. Probe negotiation clamps unsupported choices to those values. |
| DS4 identity becomes generic | `USBREDIR_DEVICE=all` intentionally uses the composite VID/PID and generic HID identity. Move the gamepad to its own `gamepad=...` socket and QEMU `usb-redir` device for native DS4 matching. |
| Device disappears during sidecar shutdown | Graceful shutdown sends `device_disconnect` and waits briefly for the negotiated acknowledgment. Reconnects during normal operation restore the device model and clear readiness until the guest restarts transfers. |
