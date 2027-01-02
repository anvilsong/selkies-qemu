#![forbid(unsafe_code)]

//! Pure-Rust host-side SPICE `usbredir` engine exposing virtual USB devices to
//! QEMU's `usb-redir` device (`hw/usb/redirect.c`) over a Unix chardev socket.
//!
//! QEMU side (QEMU is the chardev *server*, `selkies-qemu` connects as the
//! `usbredir` **usb-host** peer, reconnecting with backoff):
//!
//! ```text
//! -device qemu-xhci,id=xhci
//! -chardev socket,id=usbredir0,path=/run/sq/usbredir0.sock,server=on,wait=off
//! -device usb-redir,chardev=usbredir0,bus=xhci.0
//! ```
//!
//! # Wire protocol (`usbredirproto.h`, protocol version 0.7+)
//!
//! Every packet starts with a little-endian `usb_redir_header`:
//! `type: u32, length: u32, id: u32|u64`. The `id` is 32-bit (12-byte header)
//! until **both** peers advertised `usb_redir_cap_64bits_ids` in their `hello`,
//! after which every packet uses the 16-byte header. `hello` itself is therefore
//! always sent and parsed with the 12-byte header; its payload is
//! `version: [u8; 64]` followed by `caps: [u32; USB_REDIR_CAPS_SIZE = 1]` (68
//! bytes).
//!
//! Capability bit positions (verified against `usbredirproto.h`, whose enum
//! starts with `usb_redir_cap_bulk_streams = 0`): `connect_device_version` = 1,
//! `filter` = 2, `device_disconnect_ack` = 3, `ep_info_max_packet_size` = 4,
//! `64bits_ids` = 5, `32bits_bulk_length` = 6. QEMU's xHCI attach path
//! (`usbredir_do_attach`) rejects a host lacking bits 4, 5 and 6, so all three
//! are advertised.
//!
//! After `hello`, the host announces the device with `interface_info`,
//! `ep_info` (with per-endpoint `max_packet_size`) and `device_connect` (with
//! `device_version_bcd`), mirroring `usbredirhost`. QEMU then forwards guest
//! control transfers as `control_packet`s, interrupt IN polling as
//! `start_interrupt_receiving`, interrupt OUT as `interrupt_packet`s and bulk
//! IN reads as data-less `bulk_packet` requests that the host completes later.
//!
//! # Devices ([`UsbRedirDevice`])
//!
//! * `gamepad` — Sony DualShock 4 v2 (`054C:09CC`, full speed, single HID
//!   interface, EP `0x84` IN / `0x03` OUT, 64-byte input report `0x01`,
//!   32-byte output report `0x05`, feature reports `0x02`/`0x12`/`0x81`/`0xA3`).
//!   The real pad also exposes USB-audio interfaces; they are omitted (Linux
//!   `hid-playstation`, SDL/Steam and macOS `GCController` only use the HID
//!   interface).
//! * `mouse` — boot-compatible 5-button relative mouse (`1D6B:0106`) with
//!   16-bit signed `X`/`Y`, vertical wheel and horizontal AC Pan.
//! * `keyboard` / `tablet` — dedicated 1000 Hz boot keyboard and absolute tablet.
//! * `hid` / `hid-composite` — high-speed 1000 Hz keyboard, absolute tablet, and
//!   relative mouse (`1D6B:0109`) on one chardev, selected independently by
//!   `USBREDIR_INPUT_SOCKET` with pre-boot D-Bus fallback.
//! * `webcam` — UVC 1.1 MJPEG camera (`1D6B:0107`, high speed, bulk streaming
//!   EP `0x81`, `640x480` and `1280x720` @ 30 fps).
//! * `all` — high-speed composite (`1D6B:0108`): mouse (interface 0), a
//!   DS4-layout HID gamepad (interface 1) and the UVC camera (interfaces 2-3
//!   behind an IAD). Because the composite cannot carry Sony's VID/PID, the
//!   guest binds the gamepad with its generic HID driver; use dedicated
//!   per-socket devices (`USBREDIR_SOCKET=gamepad=/a.sock,mouse=/b.sock`) when
//!   native DS4 identification matters.

use std::collections::VecDeque;
use std::io::IoSliceMut;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{debug, info, warn};

use crate::config::{Backend, Config, UsbIdentityOverride, UsbProfileOverrides, UsbRedirDevice};
use crate::gamepad::{
    ABS_HAT0X, ABS_HAT0Y, ABS_RX, ABS_RY, ABS_RZ, ABS_X, ABS_Y, ABS_Z, BTN_A, BTN_B, BTN_MODE,
    BTN_SELECT, BTN_START, BTN_THUMBL, BTN_THUMBR, BTN_TL, BTN_TR, BTN_X, BTN_Y, EV_ABS, EV_KEY,
    EV_SYN, INPUT_EVENT_64_SIZE, INTERPOSER_CONFIG_SIZE, SYN_REPORT, evdev_socket_path,
    parse_evdev_event_64,
};

// ---------------------------------------------------------------------------
// Protocol constants (`usbredirproto.h`)
// ---------------------------------------------------------------------------

/// Version string advertised in our `hello` packet.
pub const USBREDIR_VERSION_STRING: &str =
    concat!("selkies-qemu usbredir-host ", env!("CARGO_PKG_VERSION"));

pub const PKT_HELLO: u32 = 0;
pub const PKT_DEVICE_CONNECT: u32 = 1;
pub const PKT_DEVICE_DISCONNECT: u32 = 2;
pub const PKT_RESET: u32 = 3;
pub const PKT_INTERFACE_INFO: u32 = 4;
pub const PKT_EP_INFO: u32 = 5;
pub const PKT_SET_CONFIGURATION: u32 = 6;
pub const PKT_GET_CONFIGURATION: u32 = 7;
pub const PKT_CONFIGURATION_STATUS: u32 = 8;
pub const PKT_SET_ALT_SETTING: u32 = 9;
pub const PKT_GET_ALT_SETTING: u32 = 10;
pub const PKT_ALT_SETTING_STATUS: u32 = 11;
pub const PKT_START_ISO_STREAM: u32 = 12;
pub const PKT_STOP_ISO_STREAM: u32 = 13;
pub const PKT_ISO_STREAM_STATUS: u32 = 14;
pub const PKT_START_INTERRUPT_RECEIVING: u32 = 15;
pub const PKT_STOP_INTERRUPT_RECEIVING: u32 = 16;
pub const PKT_INTERRUPT_RECEIVING_STATUS: u32 = 17;
pub const PKT_ALLOC_BULK_STREAMS: u32 = 18;
pub const PKT_FREE_BULK_STREAMS: u32 = 19;
pub const PKT_BULK_STREAMS_STATUS: u32 = 20;
pub const PKT_CANCEL_DATA_PACKET: u32 = 21;
pub const PKT_FILTER_REJECT: u32 = 22;
pub const PKT_FILTER_FILTER: u32 = 23;
pub const PKT_DEVICE_DISCONNECT_ACK: u32 = 24;
pub const PKT_START_BULK_RECEIVING: u32 = 25;
pub const PKT_STOP_BULK_RECEIVING: u32 = 26;
pub const PKT_BULK_RECEIVING_STATUS: u32 = 27;
pub const PKT_CONTROL_PACKET: u32 = 100;
pub const PKT_BULK_PACKET: u32 = 101;
pub const PKT_ISO_PACKET: u32 = 102;
pub const PKT_INTERRUPT_PACKET: u32 = 103;
pub const PKT_BUFFERED_BULK_PACKET: u32 = 104;

pub const CAP_BULK_STREAMS: u32 = 0;
pub const CAP_CONNECT_DEVICE_VERSION: u32 = 1;
pub const CAP_FILTER: u32 = 2;
pub const CAP_DEVICE_DISCONNECT_ACK: u32 = 3;
pub const CAP_EP_INFO_MAX_PACKET_SIZE: u32 = 4;
pub const CAP_64BITS_IDS: u32 = 5;
pub const CAP_32BITS_BULK_LENGTH: u32 = 6;
pub const CAP_BULK_RECEIVING: u32 = 7;

/// Capabilities advertised by our usb-host `hello` (bits 1..=6 = `0x7E`).
pub const HOST_CAPS: u32 = (1 << CAP_CONNECT_DEVICE_VERSION)
    | (1 << CAP_FILTER)
    | (1 << CAP_DEVICE_DISCONNECT_ACK)
    | (1 << CAP_EP_INFO_MAX_PACKET_SIZE)
    | (1 << CAP_64BITS_IDS)
    | (1 << CAP_32BITS_BULK_LENGTH);

pub const STATUS_SUCCESS: u8 = 0;
pub const STATUS_CANCELLED: u8 = 1;
pub const STATUS_INVAL: u8 = 2;
pub const STATUS_IOERROR: u8 = 3;
pub const STATUS_STALL: u8 = 4;
pub const STATUS_TIMEOUT: u8 = 5;
pub const STATUS_BABBLE: u8 = 6;

pub const EP_TYPE_CONTROL: u8 = 0;
pub const EP_TYPE_ISO: u8 = 1;
pub const EP_TYPE_BULK: u8 = 2;
pub const EP_TYPE_INTERRUPT: u8 = 3;
pub const EP_TYPE_INVALID: u8 = 255;

pub const SPEED_LOW: u8 = 0;
pub const SPEED_FULL: u8 = 1;
pub const SPEED_HIGH: u8 = 2;
pub const SPEED_SUPER: u8 = 3;

/// `usb_redir_header` length before `64bits_ids` is negotiated (and for `hello`).
pub const HEADER_LEN_32BIT_IDS: usize = 12;
/// `usb_redir_header` length once both peers advertise `64bits_ids`.
pub const HEADER_LEN_64BIT_IDS: usize = 16;
/// `usb_redir_hello_header.version` length.
pub const HELLO_VERSION_LEN: usize = 64;
/// `hello` payload: `version[64]` + `caps[1]`.
pub const HELLO_PAYLOAD_LEN: usize = HELLO_VERSION_LEN + 4;
/// `usb_redir_interface_info_header` length.
pub const INTERFACE_INFO_LEN: usize = 4 + 4 * 32;
/// `usb_redir_ep_info_header` length with `max_packet_size` (no bulk streams).
pub const EP_INFO_LEN: usize = 3 * 32 + 2 * 32;
/// `usb_redir_ep_info_header` length without `max_packet_size`.
pub const EP_INFO_LEN_NO_MAX_PKTSZ: usize = 3 * 32;
/// `usb_redir_control_packet_header` length.
pub const CONTROL_HEADER_LEN: usize = 10;

const MAX_PACKET_PAYLOAD: usize = 16 << 20;
/// Maximum number of bulk IN requests awaiting UVC data.
pub const MAX_PENDING_BULK: usize = 64;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const DISCONNECT_ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// Maps a USB endpoint address to `usbredir`'s 32-entry endpoint index
/// (`EP2I`: OUT `0x00..0x0F` -> `0..15`, IN `0x80..0x8F` -> `16..31`).
pub fn ep_to_index(ep: u8) -> usize {
    usize::from(((ep & 0x80) >> 3) | (ep & 0x0f))
}

// ---------------------------------------------------------------------------
// Packet framing
// ---------------------------------------------------------------------------

/// Capabilities negotiated with the peer's `hello`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Negotiated {
    /// Peer capability word (`0` until the peer's `hello` arrives).
    pub peer_caps: u32,
}

impl Negotiated {
    /// Returns `true` when both we and the peer advertise `cap`.
    pub fn both(self, cap: u32) -> bool {
        HOST_CAPS & (1 << cap) != 0 && self.peer_caps & (1 << cap) != 0
    }

    /// Returns `true` once 16-byte headers with 64-bit ids are in effect.
    pub fn ids64(self) -> bool {
        self.both(CAP_64BITS_IDS)
    }

    /// Returns the active `usb_redir_header` length.
    pub fn header_len(self) -> usize {
        if self.ids64() {
            HEADER_LEN_64BIT_IDS
        } else {
            HEADER_LEN_32BIT_IDS
        }
    }

    /// `usb_redir_device_connect_header` length (`device_version_bcd` optional).
    pub fn device_connect_len(self) -> usize {
        if self.both(CAP_CONNECT_DEVICE_VERSION) {
            10
        } else {
            8
        }
    }

    /// `usb_redir_ep_info_header` length.
    pub fn ep_info_len(self) -> usize {
        if self.both(CAP_EP_INFO_MAX_PACKET_SIZE) {
            EP_INFO_LEN
        } else {
            EP_INFO_LEN_NO_MAX_PKTSZ
        }
    }

    /// `usb_redir_bulk_packet_header` length (`length_high` optional).
    pub fn bulk_header_len(self) -> usize {
        if self.both(CAP_32BITS_BULK_LENGTH) {
            10
        } else {
            8
        }
    }
}

/// Appends a little-endian `usb_redir_header` (12 or 16 bytes) to `out`.
pub fn encode_header(out: &mut Vec<u8>, ptype: u32, length: u32, id: u64, ids64: bool) {
    out.extend_from_slice(&ptype.to_le_bytes());
    out.extend_from_slice(&length.to_le_bytes());
    if ids64 {
        out.extend_from_slice(&id.to_le_bytes());
    } else {
        out.extend_from_slice(&(id as u32).to_le_bytes());
    }
}

/// Encodes a complete packet (`header` + `payload`).
pub fn encode_packet(ptype: u32, id: u64, payload: &[u8], ids64: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN_64BIT_IDS + payload.len());
    encode_header(&mut out, ptype, payload.len() as u32, id, ids64);
    out.extend_from_slice(payload);
    out
}

/// Decodes `(type, length, id)` from the start of `buf`, or `None` if short.
pub fn decode_header(buf: &[u8], ids64: bool) -> Option<(u32, u32, u64)> {
    let need = if ids64 {
        HEADER_LEN_64BIT_IDS
    } else {
        HEADER_LEN_32BIT_IDS
    };
    if buf.len() < need {
        return None;
    }
    let ptype = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let length = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let id = if ids64 {
        u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
        ])
    } else {
        u64::from(u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]))
    };
    Some((ptype, length, id))
}

/// Encodes our `hello` packet (always with the 12-byte 32-bit-id header).
pub fn encode_hello(version: &str, caps: u32) -> Vec<u8> {
    let mut payload = [0u8; HELLO_PAYLOAD_LEN];
    let v = version.as_bytes();
    let n = v.len().min(HELLO_VERSION_LEN - 1);
    payload[..n].copy_from_slice(&v[..n]);
    payload[HELLO_VERSION_LEN..].copy_from_slice(&caps.to_le_bytes());
    encode_packet(PKT_HELLO, 0, &payload, false)
}

/// Parses a `hello` payload into `(version, caps[0])`.
pub fn parse_hello(payload: &[u8]) -> Option<(String, u32)> {
    if payload.len() < HELLO_VERSION_LEN {
        return None;
    }
    let raw = &payload[..HELLO_VERSION_LEN];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let version = String::from_utf8_lossy(&raw[..end]).into_owned();
    let caps = payload
        .get(HELLO_VERSION_LEN..HELLO_VERSION_LEN + 4)
        .map_or(0, |c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    Some((version, caps))
}

fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Outgoing packet accumulator bound to the negotiated header format.
#[derive(Debug, Default)]
struct Wire {
    buf: Vec<u8>,
    neg: Negotiated,
}

impl Wire {
    fn packet(&mut self, ptype: u32, id: u64, hdr: &[u8], data: &[u8]) {
        encode_header(
            &mut self.buf,
            ptype,
            (hdr.len() + data.len()) as u32,
            id,
            self.neg.ids64(),
        );
        self.buf.extend_from_slice(hdr);
        self.buf.extend_from_slice(data);
    }

    fn interrupt(&mut self, id: u64, ep: u8, status: u8, length: u16, data: &[u8]) {
        let l = length.to_le_bytes();
        self.packet(PKT_INTERRUPT_PACKET, id, &[ep, status, l[0], l[1]], data);
    }

    fn bulk(&mut self, id: u64, ep: u8, status: u8, length: u32, data: &[u8]) {
        let lo = (length as u16).to_le_bytes();
        let hi = ((length >> 16) as u16).to_le_bytes();
        let hdr = [ep, status, lo[0], lo[1], 0, 0, 0, 0, hi[0], hi[1]];
        let n = self.neg.bulk_header_len();
        self.packet(PKT_BULK_PACKET, id, &hdr[..n], data);
    }
}

// ---------------------------------------------------------------------------
// Device descriptors
// ---------------------------------------------------------------------------

pub const DS4_VENDOR_ID: u16 = 0x054C;
pub const DS4_PRODUCT_ID: u16 = 0x09CC;
pub const DEFAULT_HID_VENDOR_ID: u16 = 0x413C;
pub const DEFAULT_MOUSE_PRODUCT_ID: u16 = 0x301A;
pub const DEFAULT_KEYBOARD_PRODUCT_ID: u16 = 0x2113;
pub const DEFAULT_TABLET_PRODUCT_ID: u16 = 0x2114;
pub const DEFAULT_HID_COMPOSITE_PRODUCT_ID: u16 = 0x2113;
pub const DEFAULT_WEBCAM_VENDOR_ID: u16 = 0x04F2;
pub const DEFAULT_WEBCAM_PRODUCT_ID: u16 = 0xB604;
pub const DEFAULT_COMPOSITE_PRODUCT_ID: u16 = 0xB605;

fn random_usb_serial() -> String {
    let mut bytes = [0u8; 6];
    if getrandom::fill(&mut bytes).is_err() {
        // Fallback using process-unique monotonic entropy if OS CSPRNG fails.
        let pid = std::process::id().to_le_bytes();
        bytes[..4].copy_from_slice(&pid);
        bytes[4] = 0xA5;
        bytes[5] = 0x5A;
    }
    let mut out = String::with_capacity(12);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02X}");
    }
    out
}

const DT_DEVICE: u8 = 0x01;
const DT_CONFIG: u8 = 0x02;
const DT_STRING: u8 = 0x03;
const DT_INTERFACE: u8 = 0x04;
const DT_ENDPOINT: u8 = 0x05;
const DT_IAD: u8 = 0x0B;
const DT_HID: u8 = 0x21;
const DT_HID_REPORT: u8 = 0x22;
const CS_INTERFACE: u8 = 0x24;

/// DualShock 4 v2 HID report descriptor: input `0x01` (63 B payload), output
/// `0x05` (31 B), and the DS4 feature reports queried by guest drivers.
pub const DS4_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x05, // Usage (Game Pad)
    0xA1, 0x01, // Collection (Application)
    0x85, 0x01, //   Report ID (1)
    0x09, 0x30, 0x09, 0x31, 0x09, 0x32, 0x09, 0x35, // X, Y, Z, Rz
    0x15, 0x00, 0x26, 0xFF, 0x00, // Logical 0..255
    0x75, 0x08, 0x95, 0x04, 0x81, 0x02, // 4 x 8-bit Input (Data,Var,Abs)
    0x09, 0x39, // Usage (Hat switch)
    0x15, 0x00, 0x25, 0x07, 0x35, 0x00, 0x46, 0x3B, 0x01, 0x65, 0x14, // 0..7, 0..315 deg
    0x75, 0x04, 0x95, 0x01, 0x81, 0x42, // 4-bit Input (Null state)
    0x65, 0x00, // Unit (None)
    0x05, 0x09, 0x19, 0x01, 0x29, 0x0E, // Buttons 1..14
    0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x0E, 0x81, 0x02, //
    0x06, 0x00, 0xFF, 0x09, 0x20, // Vendor counter
    0x75, 0x06, 0x95, 0x01, 0x15, 0x00, 0x25, 0x7F, 0x81, 0x02, //
    0x05, 0x01, 0x09, 0x33, 0x09, 0x34, // Rx, Ry (L2/R2)
    0x15, 0x00, 0x26, 0xFF, 0x00, 0x75, 0x08, 0x95, 0x02, 0x81, 0x02, //
    0x06, 0x00, 0xFF, 0x09, 0x21, 0x95, 0x36, 0x81, 0x02, // 54 B vendor (IMU/touch)
    0x85, 0x05, 0x09, 0x22, 0x95, 0x1F, 0x91, 0x02, // Output 0x05 (31 B)
    0x85, 0x04, 0x09, 0x23, 0x95, 0x24, 0xB1, 0x02, // Feature 0x04 (36 B)
    0x85, 0x02, 0x09, 0x24, 0x95, 0x24, 0xB1, 0x02, // Feature 0x02 (36 B)
    0x85, 0x08, 0x09, 0x25, 0x95, 0x03, 0xB1, 0x02, // Feature 0x08
    0x85, 0x10, 0x09, 0x26, 0x95, 0x04, 0xB1, 0x02, // Feature 0x10
    0x85, 0x11, 0x09, 0x27, 0x95, 0x02, 0xB1, 0x02, // Feature 0x11
    0x85, 0x12, 0x06, 0x02, 0xFF, 0x09, 0x21, 0x95, 0x0F, 0xB1, 0x02, // Feature 0x12 (15 B)
    0x85, 0x13, 0x09, 0x22, 0x95, 0x16, 0xB1, 0x02, // Feature 0x13
    0x85, 0x14, 0x06, 0x05, 0xFF, 0x09, 0x20, 0x95, 0x10, 0xB1, 0x02, // Feature 0x14
    0x85, 0x15, 0x09, 0x21, 0x95, 0x2C, 0xB1, 0x02, // Feature 0x15
    0x06, 0x80, 0xFF, // Usage Page (Vendor 0xFF80)
    0x85, 0x80, 0x09, 0x20, 0x95, 0x06, 0xB1, 0x02, // Feature 0x80
    0x85, 0x81, 0x09, 0x21, 0x95, 0x06, 0xB1, 0x02, // Feature 0x81 (MAC)
    0x85, 0xA3, 0x09, 0x25, 0x95, 0x30, 0xB1, 0x02, // Feature 0xA3 (48 B)
    0xC0, // End Collection
];

/// `(report_id, total_len_including_id)` for every declared DS4 feature report.
const DS4_FEATURE_REPORTS: &[(u8, usize)] = &[
    (0x02, 37),
    (0x04, 37),
    (0x08, 4),
    (0x10, 5),
    (0x11, 3),
    (0x12, 16),
    (0x13, 23),
    (0x14, 17),
    (0x15, 45),
    (0x80, 7),
    (0x81, 7),
    (0xA3, 49),
];

/// Neutral locally administered unicast MAC reported by the virtual DS4
/// (free of any project/brand ASCII signature).
const DS4_MAC: [u8; 6] = [0x02, 0x9C, 0x4E, 0x7A, 0x2B, 0x15];

/// 5-button, 16-bit relative mouse with wheel + AC Pan (7-byte report, no ID).
pub const MOUSE_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, // Buttons 1..5
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, //
    0x95, 0x01, 0x75, 0x03, 0x81, 0x03, // 3-bit padding
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X, Y
    0x16, 0x01, 0x80, 0x26, 0xFF, 0x7F, // Logical -32767..32767
    0x75, 0x10, 0x95, 0x02, 0x81, 0x06, // 2 x 16-bit Input (Data,Var,Rel)
    0x09, 0x38, // Usage (Wheel)
    0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x01, 0x81, 0x06, //
    0x05, 0x0C, 0x0A, 0x38, 0x02, // Usage Page (Consumer), Usage (AC Pan)
    0x95, 0x01, 0x81, 0x06, //
    0xC0, //   End Collection
    0xC0, // End Collection
];

/// Length of a report-protocol mouse input report.
pub const MOUSE_REPORT_LEN: usize = 7;

/// QEMU's 63-byte boot-keyboard report descriptor (no report ID).
pub const KEYBOARD_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x06, // Usage (Keyboard)
    0xA1, 0x01, // Collection (Application)
    0x75, 0x01, 0x95, 0x08, // 8 x 1-bit modifiers
    0x05, 0x07, 0x19, 0xE0, 0x29, 0xE7, // Keyboard LeftCtrl..RightGUI
    0x15, 0x00, 0x25, 0x01, 0x81, 0x02, // Input (Data,Var,Abs)
    0x95, 0x01, 0x75, 0x08, 0x81, 0x01, // Reserved byte
    0x95, 0x05, 0x75, 0x01, // 5 LED bits
    0x05, 0x08, 0x19, 0x01, 0x29, 0x05, // Num Lock..Kana
    0x91, 0x02, // Output (Data,Var,Abs)
    0x95, 0x01, 0x75, 0x03, 0x91, 0x01, // 3-bit output padding
    0x95, 0x06, 0x75, 0x08, // Six keycode array bytes
    0x15, 0x00, 0x25, 0xFF, // Logical 0..255
    0x05, 0x07, 0x19, 0x00, 0x29, 0xFF, // Usage Page 0x07, usages 0..255
    0x81, 0x00, // Input (Data,Array,Abs)
    0xC0, // End Collection
];

/// Length of a boot/report-protocol keyboard input report.
pub const KEYBOARD_REPORT_LEN: usize = 8;

/// Absolute five-button tablet with vertical wheel and horizontal AC Pan.
/// The layout extends QEMU's proven absolute-tablet descriptor with AC Pan.
pub const TABLET_REPORT_DESCRIPTOR: &[u8] = &[
    0x05, 0x01, // Usage Page (Generic Desktop)
    0x09, 0x02, // Usage (Mouse)
    0xA1, 0x01, // Collection (Application)
    0x09, 0x01, //   Usage (Pointer)
    0xA1, 0x00, //   Collection (Physical)
    0x05, 0x09, 0x19, 0x01, 0x29, 0x05, // Buttons 1..5
    0x15, 0x00, 0x25, 0x01, 0x95, 0x05, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x03, 0x81,
    0x01, // 3-bit padding
    0x05, 0x01, 0x09, 0x30, 0x09, 0x31, // X, Y
    0x15, 0x00, 0x26, 0xFF, 0x7F, // Logical 0..32767
    0x35, 0x00, 0x46, 0xFF, 0x7F, // Physical 0..32767
    0x75, 0x10, 0x95, 0x02, 0x81, 0x02, // 2 x 16-bit Input (Data,Var,Abs)
    0x05, 0x01, 0x09, 0x38, // Wheel
    0x15, 0x81, 0x25, 0x7F, // Logical -127..127
    0x35, 0x00, 0x45, 0x00, // Reset physical range
    0x75, 0x08, 0x95, 0x01, 0x81, 0x06, // 8-bit relative wheel
    0x05, 0x0C, 0x0A, 0x38, 0x02, // Consumer AC Pan
    0x95, 0x01, 0x81, 0x06, // 8-bit relative horizontal wheel
    0xC0, //   End Collection
    0xC0, // End Collection
];

/// Length of an absolute-tablet input report.
pub const TABLET_REPORT_LEN: usize = 7;

/// UVC frame sizes exposed by the webcam (`bFrameIndex` = position + 1).
pub const UVC_FRAME_SIZES: [(u16, u16); 2] = [(640, 480), (1280, 720)];
/// 30 fps in 100 ns units.
pub const UVC_FRAME_INTERVAL: u32 = 333_333;
/// `dwMaxPayloadTransferSize` offered for bulk streaming.
pub const UVC_MAX_PAYLOAD_TRANSFER: u32 = 16 * 1024;
const UVC_CLOCK_HZ: u32 = 48_000_000;
const UVC_BULK_MAX_PACKET: u16 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Func {
    Ds4 {
        iface: u8,
        ep_in: u8,
        ep_out: u8,
    },
    Mouse {
        iface: u8,
        ep_in: u8,
    },
    Keyboard {
        iface: u8,
        ep_in: u8,
    },
    Tablet {
        iface: u8,
        ep_in: u8,
    },
    Uvc {
        vc_iface: u8,
        vs_iface: u8,
        ep_in: u8,
    },
}

/// One `interface_info` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceInfo {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

/// One non-control `ep_info` entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointInfo {
    pub address: u8,
    pub ep_type: u8,
    pub interval: u8,
    pub max_packet_size: u16,
    pub interface: u8,
}

/// Complete static description of one virtual USB device.
#[derive(Debug, Clone)]
pub struct DeviceModel {
    pub kind: UsbRedirDevice,
    pub speed: u8,
    pub device_descriptor: Vec<u8>,
    pub config_descriptor: Vec<u8>,
    /// String descriptors `1..=strings.len()` (index 0 is the LANGID table).
    pub strings: Vec<String>,
    pub interfaces: Vec<InterfaceInfo>,
    pub endpoints: Vec<EndpointInfo>,
    funcs: Vec<Func>,
}

fn hid_class_descriptor(report_len: usize) -> [u8; 9] {
    let l = (report_len as u16).to_le_bytes();
    [9, DT_HID, 0x11, 0x01, 0x00, 0x01, DT_HID_REPORT, l[0], l[1]]
}

impl DeviceModel {
    /// Builds the model for `kind` using generic `hid-generic`-safe defaults.
    pub fn for_device(kind: UsbRedirDevice) -> Self {
        Self::for_device_with_identity(kind, &UsbIdentityOverride::default())
    }

    /// Builds the model for `kind` with optional VID/PID and string descriptor
    /// overrides (empty serial omits `iSerialNumber`, `"random"` generates a
    /// per-boot 12-hex serial via `getrandom`).
    pub fn for_device_with_identity(kind: UsbRedirDevice, identity: &UsbIdentityOverride) -> Self {
        let (speed, default_vid, default_pid, default_mfr, default_prod, default_serial, funcs) =
            match kind {
                UsbRedirDevice::Gamepad => (
                    SPEED_FULL,
                    DS4_VENDOR_ID,
                    DS4_PRODUCT_ID,
                    "Sony Interactive Entertainment",
                    "Wireless Controller",
                    Some(random_usb_serial()),
                    vec![Func::Ds4 {
                        iface: 0,
                        ep_in: 0x84,
                        ep_out: 0x03,
                    }],
                ),
                UsbRedirDevice::Mouse => (
                    SPEED_FULL,
                    DEFAULT_HID_VENDOR_ID,
                    DEFAULT_MOUSE_PRODUCT_ID,
                    "Dell",
                    "Dell MS116 Optical Mouse",
                    None,
                    vec![Func::Mouse {
                        iface: 0,
                        ep_in: 0x81,
                    }],
                ),
                UsbRedirDevice::Webcam => (
                    SPEED_HIGH,
                    DEFAULT_WEBCAM_VENDOR_ID,
                    DEFAULT_WEBCAM_PRODUCT_ID,
                    "Chicony Electronics Co., Ltd.",
                    "Integrated Camera",
                    Some(random_usb_serial()),
                    vec![Func::Uvc {
                        vc_iface: 0,
                        vs_iface: 1,
                        ep_in: 0x81,
                    }],
                ),
                UsbRedirDevice::All => (
                    SPEED_HIGH,
                    DEFAULT_WEBCAM_VENDOR_ID,
                    DEFAULT_COMPOSITE_PRODUCT_ID,
                    "Chicony Electronics Co., Ltd.",
                    "USB Composite Device",
                    None,
                    vec![
                        Func::Mouse {
                            iface: 0,
                            ep_in: 0x81,
                        },
                        Func::Ds4 {
                            iface: 1,
                            ep_in: 0x82,
                            ep_out: 0x02,
                        },
                        Func::Uvc {
                            vc_iface: 2,
                            vs_iface: 3,
                            ep_in: 0x83,
                        },
                    ],
                ),
                UsbRedirDevice::Keyboard => (
                    SPEED_FULL,
                    DEFAULT_HID_VENDOR_ID,
                    DEFAULT_KEYBOARD_PRODUCT_ID,
                    "Dell",
                    "Dell KB216 Wired Keyboard",
                    None,
                    vec![Func::Keyboard {
                        iface: 0,
                        ep_in: 0x81,
                    }],
                ),
                UsbRedirDevice::Tablet => (
                    SPEED_FULL,
                    DEFAULT_HID_VENDOR_ID,
                    DEFAULT_TABLET_PRODUCT_ID,
                    "Dell",
                    "USB Touch Controller",
                    None,
                    vec![Func::Tablet {
                        iface: 0,
                        ep_in: 0x81,
                    }],
                ),
                UsbRedirDevice::HidComposite => (
                    SPEED_HIGH,
                    DEFAULT_HID_VENDOR_ID,
                    DEFAULT_HID_COMPOSITE_PRODUCT_ID,
                    "Dell",
                    "Dell USB Input Device",
                    None,
                    vec![
                        Func::Keyboard {
                            iface: 0,
                            ep_in: 0x81,
                        },
                        Func::Tablet {
                            iface: 1,
                            ep_in: 0x82,
                        },
                        Func::Mouse {
                            iface: 2,
                            ep_in: 0x83,
                        },
                    ],
                ),
            };

        let vid = identity.vendor_id.unwrap_or(default_vid);
        let pid = identity.product_id.unwrap_or(default_pid);
        let manufacturer = identity
            .manufacturer
            .clone()
            .unwrap_or_else(|| default_mfr.to_string());
        let product = identity
            .product
            .clone()
            .unwrap_or_else(|| default_prod.to_string());
        let serial = match identity.serial.as_deref() {
            Some(s) if s.is_empty() || s.eq_ignore_ascii_case("none") => String::new(),
            Some(s) if s.eq_ignore_ascii_case("random") => random_usb_serial(),
            Some(s) => s.to_string(),
            None => default_serial.unwrap_or_default(),
        };
        let strings = if serial.is_empty() {
            vec![manufacturer, product]
        } else {
            vec![manufacturer, product, serial]
        };
        Self::build(kind, speed, vid, pid, strings, funcs)
    }

    fn build(
        kind: UsbRedirDevice,
        speed: u8,
        vid: u16,
        pid: u16,
        strings: Vec<String>,
        funcs: Vec<Func>,
    ) -> Self {
        let high = speed == SPEED_HIGH;
        let has_iad = funcs.iter().any(|f| matches!(f, Func::Uvc { .. }));
        let mut cfg = vec![9, DT_CONFIG, 0, 0, 0, 1, 0, 0x80, 0xFA];
        let mut interfaces = Vec::new();
        let mut endpoints = Vec::new();

        let mut ep = |cfg: &mut Vec<u8>, iface: u8, addr: u8, ep_type: u8, mps: u16, ival: u8| {
            let m = mps.to_le_bytes();
            cfg.extend_from_slice(&[7, DT_ENDPOINT, addr, ep_type, m[0], m[1], ival]);
            endpoints.push(EndpointInfo {
                address: addr,
                ep_type,
                interval: ival,
                max_packet_size: mps,
                interface: iface,
            });
        };

        for f in &funcs {
            match *f {
                Func::Ds4 {
                    iface,
                    ep_in,
                    ep_out,
                } => {
                    // Full speed: 5 ms (genuine DS4). High speed: 2^(6-1) uframes = 4 ms.
                    let ival = if high { 6 } else { 5 };
                    cfg.extend_from_slice(&[9, DT_INTERFACE, iface, 0, 2, 0x03, 0x00, 0x00, 0]);
                    cfg.extend_from_slice(&hid_class_descriptor(DS4_REPORT_DESCRIPTOR.len()));
                    ep(&mut cfg, iface, ep_in, EP_TYPE_INTERRUPT, 64, ival);
                    ep(&mut cfg, iface, ep_out, EP_TYPE_INTERRUPT, 64, ival);
                    interfaces.push(InterfaceInfo {
                        number: iface,
                        class: 0x03,
                        subclass: 0,
                        protocol: 0,
                    });
                }
                Func::Mouse { iface, ep_in } => {
                    // 1 ms polling at either speed (HS: 2^(4-1) uframes).
                    let ival = if high { 4 } else { 1 };
                    cfg.extend_from_slice(&[9, DT_INTERFACE, iface, 0, 1, 0x03, 0x01, 0x02, 0]);
                    cfg.extend_from_slice(&hid_class_descriptor(MOUSE_REPORT_DESCRIPTOR.len()));
                    ep(&mut cfg, iface, ep_in, EP_TYPE_INTERRUPT, 8, ival);
                    interfaces.push(InterfaceInfo {
                        number: iface,
                        class: 0x03,
                        subclass: 0x01,
                        protocol: 0x02,
                    });
                }
                Func::Keyboard { iface, ep_in } => {
                    let ival = if high { 4 } else { 1 };
                    cfg.extend_from_slice(&[9, DT_INTERFACE, iface, 0, 1, 0x03, 0x01, 0x01, 0]);
                    cfg.extend_from_slice(&hid_class_descriptor(KEYBOARD_REPORT_DESCRIPTOR.len()));
                    ep(&mut cfg, iface, ep_in, EP_TYPE_INTERRUPT, 8, ival);
                    interfaces.push(InterfaceInfo {
                        number: iface,
                        class: 0x03,
                        subclass: 0x01,
                        protocol: 0x01,
                    });
                }
                Func::Tablet { iface, ep_in } => {
                    let ival = if high { 4 } else { 1 };
                    cfg.extend_from_slice(&[9, DT_INTERFACE, iface, 0, 1, 0x03, 0x00, 0x00, 0]);
                    cfg.extend_from_slice(&hid_class_descriptor(TABLET_REPORT_DESCRIPTOR.len()));
                    ep(&mut cfg, iface, ep_in, EP_TYPE_INTERRUPT, 8, ival);
                    interfaces.push(InterfaceInfo {
                        number: iface,
                        class: 0x03,
                        subclass: 0,
                        protocol: 0,
                    });
                }
                Func::Uvc {
                    vc_iface,
                    vs_iface,
                    ep_in,
                } => {
                    push_uvc_descriptors(&mut cfg, vc_iface, vs_iface, ep_in);
                    ep(
                        &mut cfg,
                        vs_iface,
                        ep_in,
                        EP_TYPE_BULK,
                        UVC_BULK_MAX_PACKET,
                        0,
                    );
                    interfaces.push(InterfaceInfo {
                        number: vc_iface,
                        class: 0x0E,
                        subclass: 0x01,
                        protocol: 0,
                    });
                    interfaces.push(InterfaceInfo {
                        number: vs_iface,
                        class: 0x0E,
                        subclass: 0x02,
                        protocol: 0,
                    });
                }
            }
        }
        let total = (cfg.len() as u16).to_le_bytes();
        cfg[2] = total[0];
        cfg[3] = total[1];
        cfg[4] = interfaces.len() as u8;

        let (class, subclass, protocol) = if has_iad {
            (0xEF, 0x02, 0x01)
        } else {
            (0, 0, 0)
        };
        let v = vid.to_le_bytes();
        let p = pid.to_le_bytes();
        let i_serial = if strings.len() >= 3 && !strings[2].is_empty() {
            3
        } else {
            0
        };
        let device_descriptor = vec![
            18, DT_DEVICE, 0x00, 0x02, // bcdUSB 2.00
            class, subclass, protocol, 64, // bMaxPacketSize0
            v[0], v[1], p[0], p[1], 0x00, 0x01, // bcdDevice 1.00
            1, 2, i_serial, 1,
        ];
        Self {
            kind,
            speed,
            device_descriptor,
            config_descriptor: cfg,
            strings,
            interfaces,
            endpoints,
            funcs,
        }
    }

    pub fn vendor_id(&self) -> u16 {
        le16(&self.device_descriptor, 8)
    }

    pub fn product_id(&self) -> u16 {
        le16(&self.device_descriptor, 10)
    }

    /// Returns string descriptor `index` (0 = LANGID `0x0409`).
    pub fn string_descriptor(&self, index: u8) -> Option<Vec<u8>> {
        if index == 0 {
            return Some(vec![4, DT_STRING, 0x09, 0x04]);
        }
        let s = self.strings.get(usize::from(index) - 1)?;
        let mut out = vec![0, DT_STRING];
        for u in s.encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out[0] = out.len() as u8;
        Some(out)
    }

    fn func_for_iface(&self, iface: u8) -> Option<Func> {
        self.funcs.iter().copied().find(|f| match *f {
            Func::Ds4 { iface: i, .. }
            | Func::Mouse { iface: i, .. }
            | Func::Keyboard { iface: i, .. }
            | Func::Tablet { iface: i, .. } => i == iface,
            Func::Uvc {
                vc_iface, vs_iface, ..
            } => vc_iface == iface || vs_iface == iface,
        })
    }

    fn hid_report_descriptor(&self, iface: u8) -> Option<&'static [u8]> {
        match self.func_for_iface(iface)? {
            Func::Ds4 { .. } => Some(DS4_REPORT_DESCRIPTOR),
            Func::Mouse { .. } => Some(MOUSE_REPORT_DESCRIPTOR),
            Func::Keyboard { .. } => Some(KEYBOARD_REPORT_DESCRIPTOR),
            Func::Tablet { .. } => Some(TABLET_REPORT_DESCRIPTOR),
            Func::Uvc { .. } => None,
        }
    }

    fn has_interface(&self, iface: u8) -> bool {
        self.interfaces.iter().any(|i| i.number == iface)
    }

    fn endpoint(&self, addr: u8) -> Option<EndpointInfo> {
        self.endpoints.iter().copied().find(|e| e.address == addr)
    }

    /// Minimum spacing between interrupt reports matching the endpoint's
    /// polling interval (full speed: ms; high speed: `2^(b-1)` x 125 us).
    fn poll_interval(&self, ep: u8) -> Duration {
        let ival = self.endpoint(ep).map_or(1, |e| e.interval.max(1));
        if self.speed == SPEED_HIGH {
            Duration::from_micros(125u64 << (ival.min(16) - 1))
        } else {
            Duration::from_millis(u64::from(ival))
        }
    }

    /// Encodes the `interface_info` packet payload.
    pub fn interface_info_payload(&self) -> Vec<u8> {
        let mut out = vec![0u8; INTERFACE_INFO_LEN];
        out[..4].copy_from_slice(&(self.interfaces.len() as u32).to_le_bytes());
        for (i, intf) in self.interfaces.iter().enumerate().take(32) {
            out[4 + i] = intf.number;
            out[36 + i] = intf.class;
            out[68 + i] = intf.subclass;
            out[100 + i] = intf.protocol;
        }
        out
    }

    /// Encodes the `ep_info` packet payload (`len` = 96 or 160 bytes).
    pub fn ep_info_payload(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; EP_INFO_LEN];
        out[..32].fill(EP_TYPE_INVALID);
        for idx in [0usize, 16] {
            out[idx] = EP_TYPE_CONTROL;
            out[96 + idx * 2..98 + idx * 2].copy_from_slice(&64u16.to_le_bytes());
        }
        for e in &self.endpoints {
            let i = ep_to_index(e.address);
            out[i] = e.ep_type;
            out[32 + i] = e.interval;
            out[64 + i] = e.interface;
            out[96 + i * 2..98 + i * 2].copy_from_slice(&e.max_packet_size.to_le_bytes());
        }
        out.truncate(len);
        out
    }

    /// Encodes the `device_connect` payload (`len` = 8 or 10 bytes).
    pub fn device_connect_payload(&self, len: usize) -> Vec<u8> {
        let d = &self.device_descriptor;
        let mut out = vec![
            self.speed, d[4], d[5], d[6], d[8], d[9], d[10], d[11], d[12], d[13],
        ];
        out.truncate(len);
        out
    }
}

fn push_uvc_descriptors(cfg: &mut Vec<u8>, vc: u8, vs: u8, ep: u8) {
    // Interface Association: Video Interface Collection.
    cfg.extend_from_slice(&[8, DT_IAD, vc, 2, 0x0E, 0x03, 0x00, 2]);
    // Standard VideoControl interface.
    cfg.extend_from_slice(&[9, DT_INTERFACE, vc, 0, 0, 0x0E, 0x01, 0x00, 2]);
    // Class-specific VC header (UVC 1.10) covering CT (18) + PU (12) + OT (9).
    let vc_total = (13u16 + 18 + 12 + 9).to_le_bytes();
    cfg.extend_from_slice(&[13, CS_INTERFACE, 0x01, 0x10, 0x01, vc_total[0], vc_total[1]]);
    cfg.extend_from_slice(&UVC_CLOCK_HZ.to_le_bytes());
    cfg.extend_from_slice(&[1, vs]);
    // Input Terminal: camera (ITT_CAMERA 0x0201), no controls.
    cfg.extend_from_slice(&[
        18,
        CS_INTERFACE,
        0x02,
        1,
        0x01,
        0x02,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        3,
        0,
        0,
        0,
    ]);
    // Processing Unit 2 (source 1), no controls; UVC 1.10 requires trailing
    // `bmVideoStandards` byte (12 bytes total for `bControlSize = 2`), which
    // Windows `usbvideo.sys` strictly validates (`0xC01F0000` if omitted).
    cfg.extend_from_slice(&[12, CS_INTERFACE, 0x05, 2, 1, 0, 0, 2, 0, 0, 0, 0]);
    // Output Terminal 3: USB streaming (TT_STREAMING 0x0101), source 2.
    cfg.extend_from_slice(&[9, CS_INTERFACE, 0x03, 3, 0x01, 0x01, 0, 2, 0]);
    // Standard VideoStreaming interface (alt 0, one bulk endpoint).
    cfg.extend_from_slice(&[9, DT_INTERFACE, vs, 0, 1, 0x0E, 0x02, 0x00, 0]);
    // VS input header: 1 format, terminal link 3.
    let n_frames = UVC_FRAME_SIZES.len() as u16;
    let vs_total = (14u16 + 11 + 30 * n_frames + 6).to_le_bytes();
    cfg.extend_from_slice(&[
        14,
        CS_INTERFACE,
        0x01,
        1,
        vs_total[0],
        vs_total[1],
        ep,
        0,
        3,
        0,
        0,
        0,
        1,
        0,
    ]);
    // MJPEG format: index 1, N frames, variable-size samples, default frame 1.
    cfg.extend_from_slice(&[11, CS_INTERFACE, 0x06, 1, n_frames as u8, 0, 1, 0, 0, 0, 0]);
    for (i, &(w, h)) in UVC_FRAME_SIZES.iter().enumerate() {
        let max_frame = u32::from(w) * u32::from(h) * 2;
        let bitrate = max_frame * 8 * 30;
        cfg.extend_from_slice(&[30, CS_INTERFACE, 0x07, i as u8 + 1, 0]);
        cfg.extend_from_slice(&w.to_le_bytes());
        cfg.extend_from_slice(&h.to_le_bytes());
        cfg.extend_from_slice(&bitrate.to_le_bytes());
        cfg.extend_from_slice(&bitrate.to_le_bytes());
        cfg.extend_from_slice(&max_frame.to_le_bytes());
        cfg.extend_from_slice(&UVC_FRAME_INTERVAL.to_le_bytes());
        cfg.push(1);
        cfg.extend_from_slice(&UVC_FRAME_INTERVAL.to_le_bytes());
    }
    // Color matching: BT.709 primaries/transfer, SMPTE 170M matrix.
    cfg.extend_from_slice(&[6, CS_INTERFACE, 0x0D, 1, 1, 4]);
}

// ---------------------------------------------------------------------------
// DualShock 4
// ---------------------------------------------------------------------------

/// Logical DualShock 4 controller state encoded into input report `0x01`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ds4State {
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub l2: u8,
    pub r2: u8,
    /// D-pad hat: `0` = N, clockwise to `7` = NW, `8` = released.
    pub hat: u8,
    /// Button bitmask (see the `Ds4State::*` button constants).
    pub buttons: u32,
    /// 6-bit report counter (set by the engine).
    pub counter: u8,
    /// Sensor timestamp in 5.33 us units (set by the engine).
    pub timestamp: u16,
}

impl Default for Ds4State {
    fn default() -> Self {
        Self {
            lx: 128,
            ly: 128,
            rx: 128,
            ry: 128,
            l2: 0,
            r2: 0,
            hat: 8,
            buttons: 0,
            counter: 0,
            timestamp: 0,
        }
    }
}

impl Ds4State {
    pub const SQUARE: u32 = 1 << 4;
    pub const CROSS: u32 = 1 << 5;
    pub const CIRCLE: u32 = 1 << 6;
    pub const TRIANGLE: u32 = 1 << 7;
    pub const L1: u32 = 1 << 8;
    pub const R1: u32 = 1 << 9;
    pub const L2: u32 = 1 << 10;
    pub const R2: u32 = 1 << 11;
    pub const SHARE: u32 = 1 << 12;
    pub const OPTIONS: u32 = 1 << 13;
    pub const L3: u32 = 1 << 14;
    pub const R3: u32 = 1 << 15;
    pub const PS: u32 = 1 << 16;
    pub const TOUCHPAD: u32 = 1 << 17;

    /// Returns `true` if the input-relevant fields differ (ignores counters).
    fn same_input(&self, other: &Self) -> bool {
        Self {
            counter: 0,
            timestamp: 0,
            ..*self
        } == Self {
            counter: 0,
            timestamp: 0,
            ..*other
        }
    }
}

/// Encodes the 64-byte DS4 USB input report `0x01` (`hid-playstation`
/// `struct dualshock4_input_report_usb` layout).
pub fn encode_ds4_input_report(st: &Ds4State) -> [u8; 64] {
    let mut r = [0u8; 64];
    r[0] = 0x01;
    r[1] = st.lx;
    r[2] = st.ly;
    r[3] = st.rx;
    r[4] = st.ry;
    r[5] = (st.hat.min(8) & 0x0F) | (st.buttons & 0xF0) as u8;
    r[6] = (st.buttons >> 8) as u8;
    r[7] = ((st.buttons >> 16) & 0x03) as u8 | (st.counter << 2);
    r[8] = st.l2;
    r[9] = st.r2;
    r[10..12].copy_from_slice(&st.timestamp.to_le_bytes());
    // Gyro (13..19) at rest; accelerometer (19..25) reports +1 g on Y.
    r[21..23].copy_from_slice(&8192i16.to_le_bytes());
    // Status: cable connected (0x10) + battery full (0x0B).
    r[30] = 0x1B;
    // One touch report with both contacts inactive (bit 7 set).
    r[33] = 1;
    for contact in [35, 39, 44, 48, 53, 57] {
        r[contact] = 0x80;
    }
    r
}

/// Rumble + lightbar state decoded from DS4 output report `0x05`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RumbleState {
    /// Weak / high-frequency (right) motor, `report[4]`.
    pub weak: u8,
    /// Strong / low-frequency (left) motor, `report[5]`.
    pub strong: u8,
    /// Lightbar RGB, `report[6..9]`.
    pub led: [u8; 3],
    /// `valid_flag0` (`0x01` motors, `0x02` lightbar, `0x04` blink).
    pub flags: u8,
}

/// Decodes a DS4 USB output report `0x05` (32 bytes on the wire).
pub fn decode_ds4_rumble(report: &[u8]) -> Option<RumbleState> {
    decode_ds4_rumble_with_previous(report, RumbleState::default())
}

/// Applies only fields selected by `valid_flag0`, preserving all other prior state.
pub fn decode_ds4_rumble_with_previous(
    report: &[u8],
    previous: RumbleState,
) -> Option<RumbleState> {
    if report.len() < 32 || report[0] != 0x05 {
        return None;
    }
    let flags = report[1];
    Some(RumbleState {
        weak: if flags & 0x01 != 0 {
            report[4]
        } else {
            previous.weak
        },
        strong: if flags & 0x01 != 0 {
            report[5]
        } else {
            previous.strong
        },
        led: if flags & 0x02 != 0 {
            [report[6], report[7], report[8]]
        } else {
            previous.led
        },
        flags,
    })
}

/// Builds the DS4 feature report `id` (including the leading ID byte).
pub fn ds4_feature_report(id: u8) -> Option<Vec<u8>> {
    let len = DS4_FEATURE_REPORTS
        .iter()
        .find(|(rid, _)| *rid == id)
        .map(|(_, l)| *l)?;
    let mut r = vec![0u8; len];
    r[0] = id;
    let mut put = |off: usize, v: i16| r[off..off + 2].copy_from_slice(&v.to_le_bytes());
    match id {
        0x02 => {
            // IMU calibration: zero bias, symmetric +/- ranges (USB layout).
            for off in [7, 11, 15] {
                put(off, 8800);
                put(off + 2, -8800);
            }
            put(19, 540);
            put(21, 540);
            for off in [23, 27, 31] {
                put(off, 8192);
                put(off + 2, -8192);
            }
        }
        0xA3 => {
            r[1..12].copy_from_slice(b"Sep 21 2018");
            r[17..25].copy_from_slice(b"04:50:51");
            r[35..37].copy_from_slice(&0xB400u16.to_le_bytes());
            r[41..43].copy_from_slice(&0x0702u16.to_le_bytes());
        }
        0x12 => {
            for (i, b) in DS4_MAC.iter().rev().enumerate() {
                r[1 + i] = *b;
            }
            r[7..10].copy_from_slice(&[0x08, 0x25, 0x00]);
        }
        0x81 => {
            for (i, b) in DS4_MAC.iter().rev().enumerate() {
                r[1 + i] = *b;
            }
        }
        _ => {}
    }
    Some(r)
}

const BTN_TL2: u16 = 0x138;
const BTN_TR2: u16 = 0x139;

/// Translates Selkies' Xbox 360 evdev stream (`EV_KEY`/`EV_ABS`, axes
/// `-32767..=32767`, triggers released at `-32767`) into [`Ds4State`].
#[derive(Debug, Clone, Default)]
pub struct EvdevDs4Translator {
    state: Ds4State,
    hat_x: i32,
    hat_y: i32,
}

fn abs_to_u8(v: i32) -> u8 {
    let x = i64::from(v.clamp(-32767, 32767)) + 32767;
    ((x * 255 + 32767) / 65534) as u8
}

fn hat_from_axes(x: i32, y: i32) -> u8 {
    match (x.signum(), y.signum()) {
        (0, -1) => 0,
        (1, -1) => 1,
        (1, 0) => 2,
        (1, 1) => 3,
        (0, 1) => 4,
        (-1, 1) => 5,
        (-1, 0) => 6,
        (-1, -1) => 7,
        _ => 8,
    }
}

impl EvdevDs4Translator {
    /// Applies one evdev event; returns the new state on `SYN_REPORT`.
    pub fn apply(&mut self, ev_type: u16, code: u16, value: i32) -> Option<Ds4State> {
        match ev_type {
            EV_SYN if code == SYN_REPORT => return Some(self.state),
            EV_KEY => {
                let bit = match code {
                    BTN_A => Ds4State::CROSS,
                    BTN_B => Ds4State::CIRCLE,
                    BTN_X => Ds4State::SQUARE,
                    BTN_Y => Ds4State::TRIANGLE,
                    BTN_TL => Ds4State::L1,
                    BTN_TR => Ds4State::R1,
                    BTN_TL2 => Ds4State::L2,
                    BTN_TR2 => Ds4State::R2,
                    BTN_SELECT => Ds4State::SHARE,
                    BTN_START => Ds4State::OPTIONS,
                    BTN_MODE => Ds4State::PS,
                    BTN_THUMBL => Ds4State::L3,
                    BTN_THUMBR => Ds4State::R3,
                    _ => return None,
                };
                if value != 0 {
                    self.state.buttons |= bit;
                } else {
                    self.state.buttons &= !bit;
                }
            }
            EV_ABS => match code {
                ABS_X => self.state.lx = abs_to_u8(value),
                ABS_Y => self.state.ly = abs_to_u8(value),
                ABS_RX => self.state.rx = abs_to_u8(value),
                ABS_RY => self.state.ry = abs_to_u8(value),
                ABS_Z | ABS_RZ => {
                    let v = abs_to_u8(value);
                    let (analog, bit) = if code == ABS_Z {
                        (&mut self.state.l2, Ds4State::L2)
                    } else {
                        (&mut self.state.r2, Ds4State::R2)
                    };
                    *analog = v;
                    if v > 0 {
                        self.state.buttons |= bit;
                    } else {
                        self.state.buttons &= !bit;
                    }
                }
                ABS_HAT0X | ABS_HAT0Y => {
                    if code == ABS_HAT0X {
                        self.hat_x = value;
                    } else {
                        self.hat_y = value;
                    }
                    self.state.hat = hat_from_axes(self.hat_x, self.hat_y);
                }
                _ => {}
            },
            _ => {}
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Relative mouse
// ---------------------------------------------------------------------------

/// Encodes a report-protocol mouse input report.
pub fn encode_mouse_report(buttons: u8, dx: i16, dy: i16, wheel: i8, pan: i8) -> [u8; 7] {
    let x = dx.to_le_bytes();
    let y = dy.to_le_bytes();
    [
        buttons & 0x1F,
        x[0],
        x[1],
        y[0],
        y[1],
        wheel as u8,
        pan as u8,
    ]
}

#[derive(Debug, Default)]
struct MouseAccum {
    dx: i64,
    dy: i64,
    wheel: i64,
    pan: i64,
    buttons: u8,
    buttons_dirty: bool,
}

impl MouseAccum {
    fn pending(&self) -> bool {
        self.dx != 0 || self.dy != 0 || self.wheel != 0 || self.pan != 0 || self.buttons_dirty
    }

    /// Pops one coalesced report, carrying any overflow beyond the 16-bit /
    /// 8-bit report ranges into the next report.
    fn take_report(&mut self, boot: bool) -> Option<Vec<u8>> {
        if !self.pending() {
            return None;
        }
        let lim = if boot { 127 } else { 32767 };
        let x = self.dx.clamp(-lim, lim);
        let y = self.dy.clamp(-lim, lim);
        self.dx -= x;
        self.dy -= y;
        self.buttons_dirty = false;
        if boot {
            self.wheel = 0;
            self.pan = 0;
            return Some(vec![self.buttons & 0x07, x as i8 as u8, y as i8 as u8]);
        }
        let w = self.wheel.clamp(-127, 127);
        let p = self.pan.clamp(-127, 127);
        self.wheel -= w;
        self.pan -= p;
        Some(encode_mouse_report(self.buttons, x as i16, y as i16, w as i8, p as i8).to_vec())
    }
}

#[derive(Debug, Default)]
struct MouseShared {
    accum: Mutex<MouseAccum>,
    notify: Notify,
    ready: AtomicBool,
}

impl MouseShared {
    fn with<R>(&self, f: impl FnOnce(&mut MouseAccum) -> R) -> R {
        let mut g = self.accum.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }
}

/// Non-blocking handle feeding the virtual USB relative mouse. Deltas are
/// coalesced and flushed as interrupt IN reports at the endpoint poll rate.
#[derive(Clone, Debug)]
pub struct UsbRedirMouseHandle {
    shared: Arc<MouseShared>,
}

impl UsbRedirMouseHandle {
    /// Returns `true` while QEMU is connected and the guest polls the mouse.
    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    /// Queues a relative motion delta. Returns `false` (dropping the delta)
    /// when the guest is not polling, so callers can fall back.
    pub fn send_delta(&self, dx: i32, dy: i32) -> bool {
        if !self.is_ready() {
            return false;
        }
        if dx != 0 || dy != 0 {
            self.shared.with(|a| {
                a.dx = a.dx.saturating_add(i64::from(dx));
                a.dy = a.dy.saturating_add(i64::from(dy));
            });
            self.shared.notify.notify_one();
        }
        true
    }

    /// Sets the 5-button mask (bit 0 = left, 1 = right, 2 = middle, 3/4 = side).
    pub fn send_button(&self, mask: u8) -> bool {
        if !self.is_ready() {
            return false;
        }
        let changed = self.shared.with(|a| {
            let m = mask & 0x1F;
            let changed = a.buttons != m;
            a.buttons = m;
            a.buttons_dirty |= changed;
            changed
        });
        if changed {
            self.shared.notify.notify_one();
        }
        true
    }

    /// Queues vertical / horizontal wheel detents.
    pub fn send_wheel(&self, vertical: i32, horizontal: i32) -> bool {
        if !self.is_ready() {
            return false;
        }
        if vertical != 0 || horizontal != 0 {
            self.shared.with(|a| {
                a.wheel = a.wheel.saturating_add(i64::from(vertical));
                a.pan = a.pan.saturating_add(i64::from(horizontal));
            });
            self.shared.notify.notify_one();
        }
        true
    }
}

// ---------------------------------------------------------------------------
// Composite keyboard / tablet input
// ---------------------------------------------------------------------------

/// Maps a Linux evdev keycode to its USB HID Usage Tables 1.4 page-0x07 usage.
pub fn evdev_to_hid_usage(evdev_code: u32) -> Option<u8> {
    let usage = match evdev_code {
        1 => 0x29,                            // ESC
        2..=10 => (evdev_code + 0x1C) as u8,  // 1..9
        11 => 0x27,                           // 0
        12 => 0x2D,                           // MINUS
        13 => 0x2E,                           // EQUAL
        14 => 0x2A,                           // BACKSPACE
        15 => 0x2B,                           // TAB
        16 => 0x14,                           // Q
        17 => 0x1A,                           // W
        18 => 0x08,                           // E
        19 => 0x15,                           // R
        20 => 0x17,                           // T
        21 => 0x1C,                           // Y
        22 => 0x18,                           // U
        23 => 0x0C,                           // I
        24 => 0x12,                           // O
        25 => 0x13,                           // P
        26 => 0x2F,                           // LEFTBRACE
        27 => 0x30,                           // RIGHTBRACE
        28 => 0x28,                           // ENTER
        29 => 0xE0,                           // LEFTCTRL
        30 => 0x04,                           // A
        31 => 0x16,                           // S
        32 => 0x07,                           // D
        33 => 0x09,                           // F
        34 => 0x0A,                           // G
        35 => 0x0B,                           // H
        36 => 0x0D,                           // J
        37 => 0x0E,                           // K
        38 => 0x0F,                           // L
        39 => 0x33,                           // SEMICOLON
        40 => 0x34,                           // APOSTROPHE
        41 => 0x35,                           // GRAVE
        42 => 0xE1,                           // LEFTSHIFT
        43 => 0x31,                           // BACKSLASH
        44 => 0x1D,                           // Z
        45 => 0x1B,                           // X
        46 => 0x06,                           // C
        47 => 0x19,                           // V
        48 => 0x05,                           // B
        49 => 0x11,                           // N
        50 => 0x10,                           // M
        51 => 0x36,                           // COMMA
        52 => 0x37,                           // DOT
        53 => 0x38,                           // SLASH
        54 => 0xE5,                           // RIGHTSHIFT
        55 => 0x55,                           // KPASTERISK
        56 => 0xE2,                           // LEFTALT
        57 => 0x2C,                           // SPACE
        58 => 0x39,                           // CAPSLOCK
        59..=68 => (evdev_code - 1) as u8,    // F1..F10 = 0x3A..0x43
        69 => 0x53,                           // NUMLOCK
        70 => 0x47,                           // SCROLLLOCK
        71 => 0x5F,                           // KP7
        72 => 0x60,                           // KP8
        73 => 0x61,                           // KP9
        74 => 0x56,                           // KPMINUS
        75 => 0x5C,                           // KP4
        76 => 0x5D,                           // KP5
        77 => 0x5E,                           // KP6
        78 => 0x57,                           // KPPLUS
        79 => 0x59,                           // KP1
        80 => 0x5A,                           // KP2
        81 => 0x5B,                           // KP3
        82 => 0x62,                           // KP0
        83 => 0x63,                           // KPDOT
        86 => 0x64,                           // 102ND / Keyboard Non-US Backslash
        87 => 0x44,                           // F11
        88 => 0x45,                           // F12
        89 => 0x87,                           // RO / Keyboard International1
        96 => 0x58,                           // KPENTER
        97 => 0xE4,                           // RIGHTCTRL
        98 => 0x54,                           // KPSLASH
        99 | 210 => 0x46,                     // SYSRQ / PRINT -> PrintScreen
        100 => 0xE6,                          // RIGHTALT
        102 => 0x4A,                          // HOME
        103 => 0x52,                          // UP
        104 => 0x4B,                          // PAGEUP
        105 => 0x50,                          // LEFT
        106 => 0x4F,                          // RIGHT
        107 => 0x4D,                          // END
        108 => 0x51,                          // DOWN
        109 => 0x4E,                          // PAGEDOWN
        110 => 0x49,                          // INSERT
        111 => 0x4C,                          // DELETE
        117 => 0x67,                          // KPEQUAL
        119 => 0x48,                          // PAUSE
        121 => 0x85,                          // KPCOMMA / Keypad Comma
        124 => 0x89,                          // YEN / Keyboard International3
        125 => 0xE3,                          // LEFTMETA / Left GUI (Super / Command)
        126 => 0xE7,                          // RIGHTMETA / Right GUI
        127 | 139 => 0x65,                    // COMPOSE / MENU -> Application
        183..=194 => (evdev_code - 79) as u8, // F13..F24 = 0x68..0x73
        _ => return None,
    };
    Some(usage)
}

pub const KEYBOARD_QUEUE_CAPACITY: usize = 256;
pub const TABLET_QUEUE_CAPACITY: usize = 256;
const MAX_TRACKED_KEYS: usize = 16;

#[derive(Debug, Default)]
struct KeyboardState {
    modifiers: u8,
    held: Vec<u8>,
    queue: VecDeque<[u8; KEYBOARD_REPORT_LEN]>,
    leds: u8,
}

impl KeyboardState {
    fn report(&self) -> [u8; KEYBOARD_REPORT_LEN] {
        let mut report = [0u8; KEYBOARD_REPORT_LEN];
        report[0] = self.modifiers;
        if self.held.len() > 6 {
            report[2..].fill(0x01);
        } else {
            report[2..2 + self.held.len()].copy_from_slice(&self.held);
        }
        report
    }

    fn enqueue_current(&mut self) {
        if self.queue.len() == KEYBOARD_QUEUE_CAPACITY {
            self.queue.pop_front();
        }
        self.queue.push_back(self.report());
    }

    fn key_usage(&mut self, usage: u8, down: bool) -> bool {
        if (0xE0..=0xE7).contains(&usage) {
            let bit = 1 << (usage - 0xE0);
            let held = self.modifiers & bit != 0;
            if down == held {
                return false;
            }
            if down {
                self.modifiers |= bit;
            } else {
                self.modifiers &= !bit;
            }
        } else {
            let position = self.held.iter().position(|&key| key == usage);
            match (down, position) {
                (true, Some(_)) | (false, None) => return false,
                (true, None) => {
                    if self.held.len() == MAX_TRACKED_KEYS {
                        return false;
                    }
                    self.held.push(usage);
                }
                (false, Some(index)) => {
                    self.held.remove(index);
                }
            }
        }
        self.enqueue_current();
        true
    }

    fn release_all(&mut self) -> bool {
        if self.modifiers == 0 && self.held.is_empty() {
            return false;
        }
        self.modifiers = 0;
        self.held.clear();
        self.enqueue_current();
        true
    }
}

/// Encodes `[buttons, x_lo, x_hi, y_lo, y_hi, wheel, hwheel]`.
pub fn encode_tablet_report(
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i8,
    hwheel: i8,
) -> [u8; TABLET_REPORT_LEN] {
    let x = x.min(32767).to_le_bytes();
    let y = y.min(32767).to_le_bytes();
    [
        buttons & 0x1F,
        x[0],
        x[1],
        y[0],
        y[1],
        wheel as u8,
        hwheel as u8,
    ]
}

#[derive(Debug, Default)]
struct TabletState {
    x: u16,
    y: u16,
    pending_xy: bool,
    wheel: i64,
    hwheel: i64,
    buttons: u8,
    discrete: VecDeque<[u8; TABLET_REPORT_LEN]>,
}

impl TabletState {
    fn pending(&self) -> bool {
        !self.discrete.is_empty() || self.pending_xy || self.wheel != 0 || self.hwheel != 0
    }

    fn enqueue_button_report(&mut self) {
        let wheel = self.wheel.clamp(-127, 127);
        let hwheel = self.hwheel.clamp(-127, 127);
        self.wheel -= wheel;
        self.hwheel -= hwheel;
        self.pending_xy = false;
        if self.discrete.len() == TABLET_QUEUE_CAPACITY {
            self.discrete.pop_front();
        }
        self.discrete.push_back(encode_tablet_report(
            self.buttons,
            self.x,
            self.y,
            wheel as i8,
            hwheel as i8,
        ));
    }

    fn abs(&mut self, x: u16, y: u16) {
        self.x = x.min(32767);
        self.y = y.min(32767);
        self.pending_xy = true;
    }

    fn button(&mut self, btn: u8, down: bool) -> bool {
        if btn >= 5 {
            return false;
        }
        let bit = 1 << btn;
        let held = self.buttons & bit != 0;
        if down == held {
            return false;
        }
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        self.enqueue_button_report();
        true
    }

    fn wheel(&mut self, vertical: i8, horizontal: i8) {
        self.wheel = self.wheel.saturating_add(i64::from(vertical));
        self.hwheel = self.hwheel.saturating_add(i64::from(horizontal));
    }

    fn take_report(&mut self) -> Option<[u8; TABLET_REPORT_LEN]> {
        if let Some(report) = self.discrete.pop_front() {
            return Some(report);
        }
        if !self.pending() {
            return None;
        }
        let wheel = self.wheel.clamp(-127, 127);
        let hwheel = self.hwheel.clamp(-127, 127);
        self.wheel -= wheel;
        self.hwheel -= hwheel;
        self.pending_xy = false;
        Some(encode_tablet_report(
            self.buttons,
            self.x,
            self.y,
            wheel as i8,
            hwheel as i8,
        ))
    }

    fn release_all(&mut self) -> bool {
        let changed = self.buttons != 0;
        self.buttons = 0;
        self.pending_xy = false;
        self.wheel = 0;
        self.hwheel = 0;
        if changed {
            self.enqueue_button_report();
        }
        changed
    }
}

#[derive(Debug, Default)]
struct RelativeInputState {
    accum: MouseAccum,
    discrete_buttons: VecDeque<u8>,
}

impl RelativeInputState {
    fn pending(&self) -> bool {
        !self.discrete_buttons.is_empty() || self.accum.pending()
    }

    fn button(&mut self, btn: u8, down: bool) -> bool {
        if btn >= 5 {
            return false;
        }
        let bit = 1 << btn;
        let held = self.accum.buttons & bit != 0;
        if down == held {
            return false;
        }
        if down {
            self.accum.buttons |= bit;
        } else {
            self.accum.buttons &= !bit;
        }
        if self.discrete_buttons.len() == TABLET_QUEUE_CAPACITY {
            self.discrete_buttons.pop_front();
        }
        self.discrete_buttons.push_back(self.accum.buttons);
        true
    }

    fn take_report(&mut self, boot: bool) -> Option<Vec<u8>> {
        if let Some(buttons) = self.discrete_buttons.pop_front() {
            self.accum.buttons = buttons;
            self.accum.buttons_dirty = false;
            return Some(if boot {
                vec![buttons & 0x07, 0, 0]
            } else {
                encode_mouse_report(buttons, 0, 0, 0, 0).to_vec()
            });
        }
        self.accum.take_report(boot)
    }

    fn release_all(&mut self) -> bool {
        let changed = self.accum.buttons != 0 || !self.discrete_buttons.is_empty();
        self.accum.dx = 0;
        self.accum.dy = 0;
        self.accum.wheel = 0;
        self.accum.pan = 0;
        self.accum.buttons = 0;
        self.accum.buttons_dirty = false;
        if changed {
            if self.discrete_buttons.len() == TABLET_QUEUE_CAPACITY {
                self.discrete_buttons.pop_front();
            }
            self.discrete_buttons.push_back(0);
        }
        changed
    }
}

#[derive(Debug, Default)]
struct InputShared {
    keyboard: Mutex<KeyboardState>,
    tablet: Mutex<TabletState>,
    relative: Mutex<RelativeInputState>,
    keyboard_notify: Notify,
    tablet_notify: Notify,
    relative_notify: Notify,
    keyboard_ready: AtomicBool,
    tablet_ready: AtomicBool,
    mouse_ready: AtomicBool,
}

impl InputShared {
    fn clear_for(&self, kind: UsbRedirDevice) {
        if kind.has_keyboard() {
            self.keyboard_ready.store(false, Ordering::Release);
            *self.keyboard.lock().unwrap_or_else(|e| e.into_inner()) = KeyboardState::default();
        }
        if kind.has_tablet() {
            self.tablet_ready.store(false, Ordering::Release);
            *self.tablet.lock().unwrap_or_else(|e| e.into_inner()) = TabletState::default();
        }
        if kind.has_hid_input() && kind.has_mouse() {
            self.mouse_ready.store(false, Ordering::Release);
            *self.relative.lock().unwrap_or_else(|e| e.into_inner()) =
                RelativeInputState::default();
        }
    }
}

/// Thread-safe host-input handle for keyboard, absolute tablet, and relative HID.
#[derive(Debug)]
pub struct UsbRedirInput {
    shared: Arc<InputShared>,
}

impl UsbRedirInput {
    /// True when the USB HID keyboard interface is configured and polled by the guest.
    pub fn is_keyboard_ready(&self) -> bool {
        self.shared.keyboard_ready.load(Ordering::Acquire)
    }

    /// True when the USB HID absolute tablet interface is configured and polled by the guest.
    pub fn is_tablet_ready(&self) -> bool {
        self.shared.tablet_ready.load(Ordering::Acquire)
    }

    /// True when the USB HID relative mouse interface is configured and polled by the guest.
    pub fn is_mouse_ready(&self) -> bool {
        self.shared.mouse_ready.load(Ordering::Acquire)
    }

    /// True when at least one HID function (keyboard, tablet, or mouse) is ready.
    pub fn is_ready(&self) -> bool {
        self.is_keyboard_ready() || self.is_tablet_ready() || self.is_mouse_ready()
    }

    pub fn key_event(&self, evdev_code: u32, down: bool) {
        if !self.is_keyboard_ready() {
            return;
        }
        let Some(usage) = evdev_to_hid_usage(evdev_code) else {
            return;
        };
        let changed = self
            .shared
            .keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .key_usage(usage, down);
        if changed {
            self.shared.keyboard_notify.notify_one();
        }
    }

    pub fn tablet_abs(&self, x_norm: u16, y_norm: u16) {
        if !self.is_tablet_ready() {
            return;
        }
        self.shared
            .tablet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .abs(x_norm, y_norm);
        self.shared.tablet_notify.notify_one();
    }

    pub fn tablet_button(&self, btn: u8, down: bool) {
        if !self.is_tablet_ready() {
            return;
        }
        let changed = self
            .shared
            .tablet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .button(btn, down);
        if changed {
            self.shared.tablet_notify.notify_one();
        }
    }

    pub fn tablet_wheel(&self, v: i8, h: i8) {
        if !self.is_tablet_ready() || (v == 0 && h == 0) {
            return;
        }
        self.shared
            .tablet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .wheel(v, h);
        self.shared.tablet_notify.notify_one();
    }

    pub fn rel_motion(&self, dx: i32, dy: i32) {
        if !self.is_mouse_ready() || (dx == 0 && dy == 0) {
            return;
        }
        let mut state = self
            .shared
            .relative
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.accum.dx = state.accum.dx.saturating_add(i64::from(dx));
        state.accum.dy = state.accum.dy.saturating_add(i64::from(dy));
        drop(state);
        self.shared.relative_notify.notify_one();
    }

    pub fn rel_button(&self, btn: u8, down: bool) {
        if !self.is_mouse_ready() {
            return;
        }
        let changed = self
            .shared
            .relative
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .button(btn, down);
        if changed {
            self.shared.relative_notify.notify_one();
        }
    }

    pub fn rel_wheel(&self, v: i8, h: i8) {
        if !self.is_mouse_ready() || (v == 0 && h == 0) {
            return;
        }
        let mut state = self
            .shared
            .relative
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.accum.wheel = state.accum.wheel.saturating_add(i64::from(v));
        state.accum.pan = state.accum.pan.saturating_add(i64::from(h));
        drop(state);
        self.shared.relative_notify.notify_one();
    }

    /// Releases all held keys on the USB keyboard interface.
    pub fn release_keyboard(&self) {
        let changed = self
            .shared
            .keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release_all();
        if changed {
            self.shared.keyboard_notify.notify_one();
        }
    }

    /// Releases all held buttons on the USB absolute tablet interface.
    pub fn release_tablet(&self) {
        let changed = self
            .shared
            .tablet
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release_all();
        if changed {
            self.shared.tablet_notify.notify_one();
        }
    }

    /// Releases all held buttons and pending motion on the USB relative mouse interface.
    pub fn release_relative(&self) {
        let changed = self
            .shared
            .relative
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .release_all();
        if changed {
            self.shared.relative_notify.notify_one();
        }
    }

    /// Releases all held input on every interface and discards pending motion.
    pub fn release_all(&self) {
        self.release_keyboard();
        self.release_tablet();
        self.release_relative();
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(ready: bool) -> Arc<Self> {
        Self::new_with_readiness_for_test(ready, ready, ready)
    }

    #[cfg(test)]
    pub(crate) fn new_with_readiness_for_test(
        keyboard: bool,
        tablet: bool,
        mouse: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            shared: Arc::new(InputShared {
                keyboard_ready: AtomicBool::new(keyboard),
                tablet_ready: AtomicBool::new(tablet),
                mouse_ready: AtomicBool::new(mouse),
                ..InputShared::default()
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_ready_for_test(&self, ready: bool) {
        self.shared.keyboard_ready.store(ready, Ordering::Release);
        self.shared.tablet_ready.store(ready, Ordering::Release);
        self.shared.mouse_ready.store(ready, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn take_keyboard_reports_for_test(&self) -> Vec<[u8; KEYBOARD_REPORT_LEN]> {
        self.shared
            .keyboard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queue
            .drain(..)
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn take_tablet_reports_for_test(&self) -> Vec<[u8; TABLET_REPORT_LEN]> {
        let mut state = self.shared.tablet.lock().unwrap_or_else(|e| e.into_inner());
        let mut reports = Vec::new();
        while let Some(report) = state.take_report() {
            reports.push(report);
        }
        reports
    }

    #[cfg(test)]
    pub(crate) fn take_relative_reports_for_test(&self) -> Vec<Vec<u8>> {
        let mut state = self
            .shared
            .relative
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut reports = Vec::new();
        while state.pending() {
            if let Some(report) = state.take_report(false) {
                reports.push(report);
            }
        }
        reports
    }
}

// ---------------------------------------------------------------------------
// Gamepad / webcam handles
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct RumbleShared {
    tx: watch::Sender<RumbleState>,
}

impl RumbleShared {
    fn publish(&self, state: RumbleState) {
        self.tx.send_if_modified(|current| {
            let changed = (current.weak, current.strong, current.led)
                != (state.weak, state.strong, state.led);
            if *current != state {
                *current = state;
            }
            changed
        });
    }
}

/// Reusable, non-blocking receive handle for guest DS4 motor/lightbar updates.
#[derive(Clone, Debug)]
pub struct UsbRedirRumbleHandle {
    shared: Arc<RumbleShared>,
}

impl UsbRedirRumbleHandle {
    /// Subscribes to coalesced changes. The initial value is already seen;
    /// call `changed()` to await the first guest output report.
    pub fn subscribe(&self) -> watch::Receiver<RumbleState> {
        self.shared.tx.subscribe()
    }

    /// Returns the most recently decoded output report.
    pub fn state(&self) -> RumbleState {
        *self.shared.tx.borrow()
    }
}

#[derive(Debug)]
struct GamepadShared {
    tx: watch::Sender<Ds4State>,
    ready: AtomicBool,
}

/// Handle publishing the latest [`Ds4State`] to the virtual DS4.
#[derive(Clone, Debug)]
pub struct UsbRedirGamepadHandle {
    shared: Arc<GamepadShared>,
}

impl UsbRedirGamepadHandle {
    /// Publishes `state` (no-op if unchanged).
    pub fn set_state(&self, state: Ds4State) {
        self.shared.tx.send_if_modified(|cur| {
            if cur.same_input(&state) {
                false
            } else {
                *cur = state;
                true
            }
        });
    }

    /// Returns the last published state.
    pub fn state(&self) -> Ds4State {
        *self.shared.tx.borrow()
    }

    /// Returns `true` while the guest polls the DS4 interrupt IN endpoint.
    pub fn is_ready(&self) -> bool {
        self.shared.ready.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        let (tx, _) = watch::channel(Ds4State::default());
        Self {
            shared: Arc::new(GamepadShared {
                tx,
                ready: AtomicBool::new(true),
            }),
        }
    }
}

type FrameSlot = Option<Arc<Vec<u8>>>;

/// Maximum accepted size of one MJPEG frame, including SOI and EOI markers.
pub const MAX_MJPEG_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
struct WebcamShared {
    tx: watch::Sender<FrameSlot>,
    streaming: AtomicBool,
    streaming_tx: watch::Sender<bool>,
    resolution: AtomicU32,
}

/// Handle feeding MJPEG frames to the virtual UVC webcam.
#[derive(Clone, Debug)]
pub struct UsbRedirWebcamHandle {
    shared: Arc<WebcamShared>,
}

impl UsbRedirWebcamHandle {
    /// Publishes the latest MJPEG frame; it should match
    /// [`Self::negotiated_resolution`]. The engine repeats the last frame at
    /// 30 fps and shows a neutral grey placeholder until the first push.
    pub fn push_mjpeg_frame(&self, frame: Vec<u8>) {
        if frame.len() > MAX_MJPEG_FRAME_BYTES {
            warn!(len = frame.len(), "dropping oversized MJPEG frame");
            return;
        }
        let committed = self.shared.resolution.load(Ordering::Acquire);
        if committed != 0
            && let Some((width, height)) = parse_jpeg_dimensions(&frame)
        {
            let expected = ((committed >> 16) as u16, committed as u16);
            if (width, height) != expected {
                warn!(
                    width,
                    height,
                    expected_width = expected.0,
                    expected_height = expected.1,
                    "dropping MJPEG frame with dimensions outside the UVC commit"
                );
                return;
            }
        }
        self.shared.tx.send_replace(Some(Arc::new(frame)));
    }

    /// Returns `true` while the guest has a committed, running stream.
    pub fn is_streaming(&self) -> bool {
        self.shared.streaming.load(Ordering::Acquire)
    }

    /// Subscribes to guest streaming on/off transitions so an `SKWC` webcam
    /// feeder can send the 1-byte reader handshake on demand and close the
    /// reader socket when the guest stops streaming.
    pub fn subscribe_streaming(&self) -> watch::Receiver<bool> {
        self.shared.streaming_tx.subscribe()
    }

    /// Returns the `(width, height)` committed by the guest, if streaming.
    pub fn negotiated_resolution(&self) -> Option<(u16, u16)> {
        let v = self.shared.resolution.load(Ordering::Acquire);
        (self.is_streaming() && v != 0).then_some(((v >> 16) as u16, v as u16))
    }

    #[cfg(test)]
    pub(crate) fn new_for_test() -> Self {
        let (tx, _) = watch::channel(None);
        let (streaming_tx, _) = watch::channel(false);
        Self {
            shared: Arc::new(WebcamShared {
                tx,
                streaming: AtomicBool::new(false),
                streaming_tx,
                resolution: AtomicU32::new(0),
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn latest_mjpeg_frame(&self) -> Option<Arc<Vec<u8>>> {
        self.shared.tx.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn set_test_streaming(&self, width: u16, height: u16) {
        self.shared.resolution.store(
            (u32::from(width) << 16) | u32::from(height),
            Ordering::Release,
        );
        self.shared.streaming.store(true, Ordering::Release);
        let _ = self.shared.streaming_tx.send(true);
    }
}

/// Reads JPEG dimensions from the first valid SOF0, SOF1, or SOF2 marker.
/// Returns `None` for malformed input and for synthetic frames without a SOF marker.
pub fn parse_jpeg_dimensions(jpeg: &[u8]) -> Option<(u16, u16)> {
    if jpeg.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    let mut offset = 2usize;
    while offset < jpeg.len() {
        if jpeg[offset] != 0xFF {
            return None;
        }
        while jpeg.get(offset) == Some(&0xFF) {
            offset += 1;
        }
        let marker = *jpeg.get(offset)?;
        offset += 1;
        if marker == 0xD9 || marker == 0xDA || marker == 0x00 {
            return None;
        }
        if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }
        let length = usize::from(u16::from_be_bytes([
            *jpeg.get(offset)?,
            *jpeg.get(offset + 1)?,
        ]));
        if length < 2 || offset.checked_add(length)? > jpeg.len() {
            return None;
        }
        if (0xC0..=0xC2).contains(&marker) {
            if length < 11 {
                return None;
            }
            let components = usize::from(jpeg[offset + 7]);
            if components == 0 || length != 8 + 3 * components {
                return None;
            }
            let height = u16::from_be_bytes([jpeg[offset + 3], jpeg[offset + 4]]);
            let width = u16::from_be_bytes([jpeg[offset + 5], jpeg[offset + 6]]);
            return (width > 0 && height > 0).then_some((width, height));
        }
        offset += length;
    }
    None
}

fn jpeg_matches_resolution(jpeg: &[u8], expected: (u16, u16)) -> bool {
    parse_jpeg_dimensions(jpeg).is_none_or(|dimensions| dimensions == expected)
}

/// Incremental SOI..EOI splitter for raw MJPEG streams. Garbage between frames
/// and oversized frames are discarded without allowing the input buffer to
/// exceed [`MAX_MJPEG_FRAME_BYTES`].
#[derive(Debug, Default)]
pub struct MjpegStreamParser {
    buf: Vec<u8>,
    previous: u8,
    in_frame: bool,
    discarding: bool,
}

impl MjpegStreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes an arbitrary byte chunk and returns every complete JPEG frame.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for &byte in chunk {
            if self.discarding {
                if self.previous == 0xFF && byte == 0xD9 {
                    self.discarding = false;
                    self.previous = 0;
                } else {
                    self.previous = byte;
                }
                continue;
            }
            if !self.in_frame {
                if self.previous == 0xFF && byte == 0xD8 {
                    self.buf.clear();
                    self.buf.extend_from_slice(&[0xFF, 0xD8]);
                    self.in_frame = true;
                }
                self.previous = byte;
                continue;
            }

            if self.previous == 0xFF && byte == 0xD9 {
                if self.buf.len() < MAX_MJPEG_FRAME_BYTES {
                    self.buf.push(byte);
                    frames.push(std::mem::take(&mut self.buf));
                } else {
                    self.buf.clear();
                }
                self.in_frame = false;
                self.previous = 0;
                continue;
            }
            if self.buf.len() == MAX_MJPEG_FRAME_BYTES {
                self.buf.clear();
                self.in_frame = false;
                self.discarding = true;
                self.previous = byte;
                continue;
            }
            self.buf.push(byte);
            self.previous = byte;
        }
        frames
    }
}

// ---------------------------------------------------------------------------
// UVC
// ---------------------------------------------------------------------------

/// UVC 1.1 video probe & commit control (26 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UvcProbe {
    pub hint: u16,
    pub format_index: u8,
    pub frame_index: u8,
    pub frame_interval: u32,
    pub key_frame_rate: u16,
    pub p_frame_rate: u16,
    pub comp_quality: u16,
    pub comp_window_size: u16,
    pub delay: u16,
    pub max_video_frame_size: u32,
    pub max_payload_transfer_size: u32,
}

/// UVC 1.0 probe/commit control length (minimum valid payload).
pub const UVC_PROBE_LEN: usize = 26;
/// UVC 1.1 probe/commit control length (advertised by `bcdUVC = 0x0110`).
pub const UVC_PROBE_LEN_1_1: usize = 34;
/// UVC 1.5 probe/commit control length (accepted and zero-padded on `GET_*`).
pub const UVC_PROBE_LEN_1_5: usize = 48;
pub const UVC_REQUEST_ERROR_NONE: u8 = 0x00;
pub const UVC_REQUEST_ERROR_OUT_OF_RANGE: u8 = 0x04;
pub const UVC_REQUEST_ERROR_INVALID_REQUEST: u8 = 0x06;

impl UvcProbe {
    /// Returns the device's preferred settings for `frame_index` (1-based).
    pub fn for_frame(frame_index: u8) -> Self {
        let idx = if (1..=UVC_FRAME_SIZES.len() as u8).contains(&frame_index) {
            frame_index
        } else {
            1
        };
        let (w, h) = UVC_FRAME_SIZES[usize::from(idx) - 1];
        Self {
            hint: 0x0001,
            format_index: 1,
            frame_index: idx,
            frame_interval: UVC_FRAME_INTERVAL,
            max_video_frame_size: u32::from(w) * u32::from(h) * 2,
            max_payload_transfer_size: UVC_MAX_PAYLOAD_TRANSFER,
            ..Self::default()
        }
    }

    /// Clamps a host proposal onto supported values (format 1, known frame,
    /// 30 fps) keeping host-chosen hints.
    pub fn negotiate(proposed: &Self) -> Self {
        Self {
            hint: proposed.hint,
            key_frame_rate: proposed.key_frame_rate,
            p_frame_rate: proposed.p_frame_rate,
            comp_quality: proposed.comp_quality,
            comp_window_size: proposed.comp_window_size,
            ..Self::for_frame(proposed.frame_index)
        }
    }

    pub fn resolution(&self) -> (u16, u16) {
        UVC_FRAME_SIZES[usize::from(self.frame_index.clamp(1, UVC_FRAME_SIZES.len() as u8)) - 1]
    }

    pub fn encode(&self) -> [u8; UVC_PROBE_LEN] {
        let mut o = [0u8; UVC_PROBE_LEN];
        o[0..2].copy_from_slice(&self.hint.to_le_bytes());
        o[2] = self.format_index;
        o[3] = self.frame_index;
        o[4..8].copy_from_slice(&self.frame_interval.to_le_bytes());
        o[8..10].copy_from_slice(&self.key_frame_rate.to_le_bytes());
        o[10..12].copy_from_slice(&self.p_frame_rate.to_le_bytes());
        o[12..14].copy_from_slice(&self.comp_quality.to_le_bytes());
        o[14..16].copy_from_slice(&self.comp_window_size.to_le_bytes());
        o[16..18].copy_from_slice(&self.delay.to_le_bytes());
        o[18..22].copy_from_slice(&self.max_video_frame_size.to_le_bytes());
        o[22..26].copy_from_slice(&self.max_payload_transfer_size.to_le_bytes());
        o
    }

    /// Encodes the probe/commit control for a host `GET_*` request of `wLength`
    /// bytes: 26-byte UVC 1.0 base, 34-byte UVC 1.1 extension (48 MHz clock +
    /// FID/EOF framing info), and zero-padded up to 48 bytes for UVC 1.5 hosts.
    pub fn encode_for_len(&self, requested_len: usize) -> Vec<u8> {
        let len = if requested_len == 0 {
            UVC_PROBE_LEN_1_1
        } else {
            requested_len.clamp(UVC_PROBE_LEN, UVC_PROBE_LEN_1_5)
        };
        let mut out = vec![0u8; len];
        out[..UVC_PROBE_LEN].copy_from_slice(&self.encode());
        if len >= UVC_PROBE_LEN_1_1 {
            out[26..30].copy_from_slice(&48_000_000u32.to_le_bytes()); // dwClockFrequency
            out[30] = 0x03; // bmFramingInfo: FID + EOF supported
            out[31] = 1; // bPreferedVersion
            out[32] = 1; // bMinVersion
            out[33] = 1; // bMaxVersion
        }
        out
    }

    /// Decodes up to 26 bytes (missing trailing fields read as zero).
    pub fn decode(data: &[u8]) -> Self {
        let mut b = [0u8; UVC_PROBE_LEN];
        let n = data.len().min(UVC_PROBE_LEN);
        b[..n].copy_from_slice(&data[..n]);
        Self {
            hint: le16(&b, 0),
            format_index: b[2],
            frame_index: b[3],
            frame_interval: le32(&b, 4),
            key_frame_rate: le16(&b, 8),
            p_frame_rate: le16(&b, 10),
            comp_quality: le16(&b, 12),
            comp_window_size: le16(&b, 14),
            delay: le16(&b, 16),
            max_video_frame_size: le32(&b, 18),
            max_payload_transfer_size: le32(&b, 22),
        }
    }
}

fn decode_uvc_set_cur(data: &[u8]) -> Result<UvcProbe, u8> {
    if !matches!(
        data.len(),
        UVC_PROBE_LEN | UVC_PROBE_LEN_1_1 | UVC_PROBE_LEN_1_5
    ) {
        return Err(UVC_REQUEST_ERROR_INVALID_REQUEST);
    }
    let probe = UvcProbe::decode(data);
    if probe.format_index != 1 || !(1..=UVC_FRAME_SIZES.len() as u8).contains(&probe.frame_index) {
        return Err(UVC_REQUEST_ERROR_OUT_OF_RANGE);
    }
    Ok(probe)
}

/// UVC payload header length used by this device (PTS + SCR present).
pub const UVC_PAYLOAD_HEADER_LEN: usize = 12;
pub const UVC_BFH_FID: u8 = 0x01;
pub const UVC_BFH_EOF: u8 = 0x02;
pub const UVC_BFH_PTS: u8 = 0x04;
pub const UVC_BFH_SCR: u8 = 0x08;
pub const UVC_BFH_EOH: u8 = 0x80;

/// Splits one MJPEG frame into UVC payloads of at most `max_payload` bytes,
/// each prefixed by a 12-byte header carrying `fid` and, on the last
/// payload, the EOF bit.
pub fn frame_uvc_mjpeg_packets(mjpeg: &[u8], fid: bool, max_payload: usize) -> Vec<Vec<u8>> {
    frame_uvc_mjpeg_packets_at(mjpeg, fid, max_payload, 0, 0, 0)
}

/// Pads a complete JPEG (`0xFF 0xD8` .. `0xFF 0xD9`) with one or more valid
/// ITU-T T.81 COM segments (`0xFF 0xFE`) right before EOI so its byte length is
/// a non-zero multiple of `body` (`dwMaxPayloadTransferSize - 12`). This ensures
/// every UVC Bulk IN transfer fills `dwMaxPayloadTransferSize` (required by
/// macOS Sonoma `UVCAssistant` / `AppleUSBVideo`, which drops short bulk
/// transfers). Non-JPEG slices are returned unchanged.
fn pad_jpeg_for_uvc_bulk<'a>(mjpeg: &'a [u8], body: usize) -> std::borrow::Cow<'a, [u8]> {
    if body < 4
        || mjpeg.len() < 4
        || !mjpeg.starts_with(&[0xFF, 0xD8])
        || !mjpeg.ends_with(&[0xFF, 0xD9])
    {
        return std::borrow::Cow::Borrowed(mjpeg);
    }
    let rem = mjpeg.len() % body;
    if rem == 0 {
        return std::borrow::Cow::Borrowed(mjpeg);
    }
    let mut pad = body - rem;
    if pad < 4 {
        pad += body;
    }
    let mut out = Vec::with_capacity(mjpeg.len() + pad);
    out.extend_from_slice(&mjpeg[..mjpeg.len() - 2]);
    let mut remaining = pad;
    while remaining > 0 {
        // Max single COM segment: 2-byte marker + 65535-byte length field = 65537 bytes.
        // Leave >= 4 bytes if another segment will follow.
        let seg_total = if remaining <= 65_537 {
            remaining
        } else {
            65_537.min(remaining - 4)
        };
        let seg_len = (seg_total - 2) as u16;
        out.extend_from_slice(&[0xFF, 0xFE]);
        out.extend_from_slice(&seg_len.to_be_bytes());
        out.resize(out.len() + (seg_total - 4), 0);
        remaining -= seg_total;
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    std::borrow::Cow::Owned(out)
}

fn frame_uvc_mjpeg_packets_at(
    mjpeg: &[u8],
    fid: bool,
    max_payload: usize,
    pts: u32,
    stc: u32,
    sof: u16,
) -> Vec<Vec<u8>> {
    let body = max_payload.max(UVC_PAYLOAD_HEADER_LEN + 1) - UVC_PAYLOAD_HEADER_LEN;
    let base = UVC_BFH_EOH | UVC_BFH_PTS | UVC_BFH_SCR | if fid { UVC_BFH_FID } else { 0 };
    let mut chunks: Vec<&[u8]> = mjpeg.chunks(body).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    let last = chunks.len() - 1;
    chunks
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let mut p = Vec::with_capacity(UVC_PAYLOAD_HEADER_LEN + c.len());
            let flags = if i == last { base | UVC_BFH_EOF } else { base };
            p.extend_from_slice(&[UVC_PAYLOAD_HEADER_LEN as u8, flags]);
            p.extend_from_slice(&pts.to_le_bytes());
            p.extend_from_slice(&stc.to_le_bytes());
            p.extend_from_slice(&sof.to_le_bytes());
            p.extend_from_slice(c);
            p
        })
        .collect()
}

/// Builds a valid baseline 4:2:0 YCbCr JPEG of a uniform mid-grey frame
/// (single-code Huffman tables: every 8x8 block is DC-diff 0 + EOB).
pub fn placeholder_mjpeg(width: u16, height: u16) -> Vec<u8> {
    let mut j = vec![0xFF, 0xD8];
    // DQT: table 0, all ones.
    j.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
    j.extend_from_slice(&[1u8; 64]);
    // SOF0: 8-bit, 3 components, Y 2x2, Cb/Cr 1x1, all quant table 0.
    let h = height.to_be_bytes();
    let w = width.to_be_bytes();
    j.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x11, 0x08, h[0], h[1], w[0], w[1], 0x03, 0x01, 0x22, 0x00, 0x02, 0x11,
        0x00, 0x03, 0x11, 0x00,
    ]);
    // DHT: DC table 0 and AC table 0, each a single 1-bit code for symbol 0.
    j.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x26]);
    for class in [0x00u8, 0x10] {
        j.push(class);
        let mut counts = [0u8; 16];
        counts[0] = 1;
        j.extend_from_slice(&counts);
        j.push(0x00);
    }
    // SOS: 3 components, all using table pair 0, full spectral range.
    j.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x0C, 0x03, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x00, 0x3F, 0x00,
    ]);
    let mcus = usize::from(width).div_ceil(16) * usize::from(height).div_ceil(16);
    let bits = mcus * 6 * 2;
    let mut data = vec![0u8; bits.div_ceil(8)];
    let rem = bits % 8;
    if rem != 0
        && let Some(last) = data.last_mut()
    {
        *last = 0xFF >> rem;
    }
    j.extend_from_slice(&data);
    j.extend_from_slice(&[0xFF, 0xD9]);
    j
}

// ---------------------------------------------------------------------------
// Session state machine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Setup {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ctrl {
    In(Vec<u8>),
    Out,
    Stall,
}

#[derive(Debug, Clone, Copy)]
struct BulkRequest {
    id: u64,
    ep: u8,
    len: u32,
}

#[derive(Debug)]
struct Ds4Session {
    ep_in: u8,
    ep_out: u8,
    interval: Duration,
    next_at: Instant,
    dirty: bool,
    state: Ds4State,
    counter: u8,
    epoch: Instant,
}

#[derive(Debug)]
struct HidSession {
    iface: u8,
    ep_in: u8,
    interval: Duration,
    next_at: Instant,
}

#[derive(Debug)]
struct UvcSession {
    vs_iface: u8,
    ep_in: u8,
    probe: UvcProbe,
    commit: UvcProbe,
    vc_error: u8,
    committed: bool,
    streaming: bool,
    fid: bool,
    chunks: VecDeque<Vec<u8>>,
    offset: usize,
    next_frame_at: Instant,
    epoch: Instant,
    frame_rx: watch::Receiver<FrameSlot>,
    last_frame: FrameSlot,
    placeholder: Option<(u8, Arc<Vec<u8>>)>,
}

impl UvcSession {
    fn stop(&mut self) {
        self.streaming = false;
        self.chunks.clear();
        self.offset = 0;
    }

    fn reset_transfer(&mut self, now: Instant) {
        self.chunks.clear();
        self.offset = 0;
        self.fid = false;
        self.next_frame_at = now;
    }

    fn load_next_frame(&mut self, now: Instant) {
        let expected = self.commit.resolution();
        if let Some(f) = self.frame_rx.borrow_and_update().clone() {
            if jpeg_matches_resolution(&f, expected) {
                self.last_frame = Some(f);
            } else {
                warn!(
                    expected_width = expected.0,
                    expected_height = expected.1,
                    "ignoring MJPEG frame with dimensions outside the UVC commit"
                );
            }
        }
        let frame = match &self.last_frame {
            Some(f) if jpeg_matches_resolution(f, expected) => Arc::clone(f),
            _ => {
                let idx = self.commit.frame_index;
                match &self.placeholder {
                    Some((i, f)) if *i == idx => Arc::clone(f),
                    _ => {
                        let f = Arc::new(placeholder_mjpeg(expected.0, expected.1));
                        self.placeholder = Some((idx, Arc::clone(&f)));
                        f
                    }
                }
            }
        };
        let elapsed = now.saturating_duration_since(self.epoch);
        let pts = (elapsed.as_nanos() / 100) as u32;
        let stc = (elapsed.as_nanos() * u128::from(UVC_CLOCK_HZ) / 1_000_000_000) as u32;
        let sof = ((elapsed.as_micros() / 125) & 0x7FF) as u16;
        let max_payload = self.commit.max_payload_transfer_size.max(512) as usize;
        let body = max_payload.max(UVC_PAYLOAD_HEADER_LEN + 1) - UVC_PAYLOAD_HEADER_LEN;
        let padded = pad_jpeg_for_uvc_bulk(&frame, body);
        self.chunks.extend(frame_uvc_mjpeg_packets_at(
            &padded,
            self.fid,
            max_payload,
            pts,
            stc,
            sof,
        ));
        self.fid = !self.fid;
        let interval = Duration::from_nanos(u64::from(self.commit.frame_interval.max(1)) * 100);
        self.next_frame_at = (self.next_frame_at + interval).max(now);
    }
}

/// Per-device state shared across reconnects.
#[derive(Debug)]
pub(crate) struct DeviceRuntime {
    pub(crate) model: DeviceModel,
    gamepad: Option<Arc<GamepadShared>>,
    mouse: Option<Arc<MouseShared>>,
    input: Option<Arc<UsbRedirInput>>,
    webcam: Option<Arc<WebcamShared>>,
    rumble: Option<Arc<RumbleShared>>,
    rumble_tx: Option<mpsc::Sender<RumbleState>>,
}

impl DeviceRuntime {
    pub(crate) fn clear_ready(&self) {
        if let Some(g) = &self.gamepad {
            g.ready.store(false, Ordering::Release);
        }
        if let Some(m) = &self.mouse {
            m.ready.store(false, Ordering::Release);
        }
        if let Some(input) = &self.input {
            input.shared.clear_for(self.model.kind);
        }
        if let Some(w) = &self.webcam {
            w.streaming.store(false, Ordering::Release);
            w.resolution.store(0, Ordering::Release);
            let _ = w.streaming_tx.send_if_modified(|cur| {
                if *cur {
                    *cur = false;
                    true
                } else {
                    false
                }
            });
        }
    }
}

/// One connected `usbredir` session (protocol state machine, no I/O).
struct Session<'a> {
    rt: &'a DeviceRuntime,
    wire: Wire,
    hello_done: bool,
    hello_deadline: Instant,
    peer_version: String,
    configuration: u8,
    alt: [u8; 8],
    hid_idle: [u8; 8],
    hid_protocol: [u8; 8],
    irq_active: u16,
    next_irq_id: u64,
    pending_bulk: VecDeque<BulkRequest>,
    disconnect_acked: bool,
    rumble_state: RumbleState,
    ds4: Option<Ds4Session>,
    mouse: Option<HidSession>,
    keyboard: Option<HidSession>,
    tablet: Option<HidSession>,
    uvc: Option<UvcSession>,
}

impl<'a> Session<'a> {
    fn new(rt: &'a DeviceRuntime, now: Instant) -> Self {
        let mut ds4 = None;
        let mut mouse = None;
        let mut keyboard = None;
        let mut tablet = None;
        let mut uvc = None;
        for f in &rt.model.funcs {
            match *f {
                Func::Ds4 {
                    iface: _,
                    ep_in,
                    ep_out,
                } => {
                    let state = rt
                        .gamepad
                        .as_ref()
                        .map_or_else(Ds4State::default, |g| *g.tx.borrow());
                    ds4 = Some(Ds4Session {
                        ep_in,
                        ep_out,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                        dirty: false,
                        state,
                        counter: 0,
                        epoch: now,
                    });
                }
                Func::Mouse { iface, ep_in } => {
                    mouse = Some(HidSession {
                        iface,
                        ep_in,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                    });
                }
                Func::Keyboard { iface, ep_in } => {
                    keyboard = Some(HidSession {
                        iface,
                        ep_in,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                    });
                }
                Func::Tablet { iface, ep_in } => {
                    tablet = Some(HidSession {
                        iface,
                        ep_in,
                        interval: rt.model.poll_interval(ep_in),
                        next_at: now,
                    });
                }
                Func::Uvc {
                    vc_iface: _,
                    vs_iface,
                    ep_in,
                } => {
                    let frame_rx = rt.webcam.as_ref().map_or_else(
                        || watch::channel(None).1,
                        |w| {
                            let mut rx = w.tx.subscribe();
                            rx.mark_changed();
                            rx
                        },
                    );
                    uvc = Some(UvcSession {
                        vs_iface,
                        ep_in,
                        probe: UvcProbe::for_frame(1),
                        commit: UvcProbe::for_frame(1),
                        vc_error: UVC_REQUEST_ERROR_NONE,
                        committed: false,
                        streaming: false,
                        fid: false,
                        chunks: VecDeque::new(),
                        offset: 0,
                        next_frame_at: now,
                        epoch: now,
                        frame_rx,
                        last_frame: None,
                        placeholder: None,
                    });
                }
            }
        }
        let mut wire = Wire::default();
        wire.buf
            .extend_from_slice(&encode_hello(USBREDIR_VERSION_STRING, HOST_CAPS));
        Self {
            rt,
            wire,
            hello_done: false,
            hello_deadline: now + HELLO_TIMEOUT,
            peer_version: String::new(),
            configuration: 0,
            alt: [0; 8],
            hid_idle: [0; 8],
            hid_protocol: [1; 8],
            irq_active: 0,
            next_irq_id: 1,
            pending_bulk: VecDeque::new(),
            disconnect_acked: false,
            rumble_state: rt
                .rumble
                .as_ref()
                .map_or_else(RumbleState::default, |r| *r.tx.borrow()),
            ds4,
            mouse,
            keyboard,
            tablet,
            uvc,
        }
    }

    fn model(&self) -> &DeviceModel {
        &self.rt.model
    }

    fn irq_is_active(&self, ep: u8) -> bool {
        self.irq_active & (1 << (ep & 0x0F)) != 0
    }

    fn set_irq_active(&mut self, ep: u8, on: bool) {
        let bit = 1u16 << (ep & 0x0F);
        if on {
            self.irq_active |= bit;
        } else {
            self.irq_active &= !bit;
        }
        if let (Some(d), Some(g)) = (&mut self.ds4, &self.rt.gamepad)
            && d.ep_in == ep
        {
            g.ready.store(on, Ordering::Release);
            if on {
                d.dirty = true;
            }
        }
        if let (Some(m), Some(shared)) = (&self.mouse, &self.rt.mouse)
            && m.ep_in == ep
        {
            shared.ready.store(on, Ordering::Release);
            if !on {
                shared.with(|a| *a = MouseAccum::default());
            }
        }
        self.sync_input_ready();
    }

    fn sync_input_ready(&self) {
        let Some(input) = &self.rt.input else {
            return;
        };
        let configured = self.configuration == 1;
        let kind = self.model().kind;
        let mut changed = false;

        if kind.has_keyboard() {
            let kb_polled =
                self.model().funcs.iter().any(
                    |f| matches!(*f, Func::Keyboard { ep_in, .. } if self.irq_is_active(ep_in)),
                );
            let kb_ready = configured && kb_polled;
            changed |= input.shared.keyboard_ready.swap(kb_ready, Ordering::AcqRel) != kb_ready;
        }
        if kind.has_tablet() {
            let tab_polled = self
                .model()
                .funcs
                .iter()
                .any(|f| matches!(*f, Func::Tablet { ep_in, .. } if self.irq_is_active(ep_in)));
            let tab_ready = configured && tab_polled;
            changed |= input.shared.tablet_ready.swap(tab_ready, Ordering::AcqRel) != tab_ready;
        }
        if kind.has_hid_input() && kind.has_mouse() {
            let mouse_polled = self
                .model()
                .funcs
                .iter()
                .any(|f| matches!(*f, Func::Mouse { ep_in, .. } if self.irq_is_active(ep_in)));
            let mouse_ready = configured && mouse_polled;
            changed |= input.shared.mouse_ready.swap(mouse_ready, Ordering::AcqRel) != mouse_ready;
        }

        if changed {
            info!(
                device = %kind,
                keyboard = input.is_keyboard_ready(),
                tablet = input.is_tablet_ready(),
                mouse = input.is_mouse_ready(),
                "usbredir HID input readiness changed"
            );
        }
    }

    fn set_uvc_streaming(&mut self, on: bool, now: Instant) {
        let Some(u) = &mut self.uvc else { return };
        if on {
            u.stop();
            u.streaming = true;
            u.next_frame_at = now;
        } else {
            u.stop();
            u.last_frame = None;
        }
        if !on {
            self.cancel_pending_bulk();
        }
        if let Some(w) = &self.rt.webcam {
            let (width, height) = self
                .uvc
                .as_ref()
                .map_or((0, 0), |uvc| uvc.commit.resolution());
            w.resolution.store(
                if on {
                    (u32::from(width) << 16) | u32::from(height)
                } else {
                    0
                },
                Ordering::Release,
            );
            w.streaming.store(on, Ordering::Release);
            let _ = w.streaming_tx.send_if_modified(|cur| {
                if *cur != on {
                    *cur = on;
                    true
                } else {
                    false
                }
            });
        }
    }

    fn stop_all_streams(&mut self, now: Instant) {
        let eps: Vec<u8> = (0..16u8)
            .filter(|i| self.irq_active & (1 << i) != 0)
            .map(|i| 0x80 | i)
            .collect();
        for ep in eps {
            self.set_irq_active(ep, false);
        }
        self.set_uvc_streaming(false, now);
    }

    fn cancel_pending_bulk(&mut self) {
        while let Some(req) = self.pending_bulk.pop_front() {
            self.wire.bulk(req.id, req.ep, STATUS_CANCELLED, 0, &[]);
        }
    }

    fn set_alt_setting(&mut self, iface: u8, alt: u8, now: Instant) -> bool {
        if !self.model().has_interface(iface) || alt != 0 {
            return false;
        }
        self.alt[usize::from(iface & 7)] = alt;
        if self.uvc.as_ref().is_some_and(|u| u.vs_iface == iface) {
            self.set_uvc_streaming(false, now);
        }
        true
    }

    fn set_ds4_state(&mut self, st: Ds4State) {
        if let Some(d) = &mut self.ds4 {
            d.state = st;
            d.dirty = true;
        }
    }

    fn announce_device(&mut self) {
        let neg = self.wire.neg;
        let intf = self.model().interface_info_payload();
        let ep = self.model().ep_info_payload(neg.ep_info_len());
        let conn = self
            .model()
            .device_connect_payload(neg.device_connect_len());
        self.wire.packet(PKT_INTERFACE_INFO, 0, &intf, &[]);
        self.wire.packet(PKT_EP_INFO, 0, &ep, &[]);
        self.wire.packet(PKT_DEVICE_CONNECT, 0, &conn, &[]);
    }

    fn handle_packet(&mut self, ptype: u32, id: u64, p: &[u8], now: Instant) -> Result<(), String> {
        if !self.hello_done {
            if ptype != PKT_HELLO {
                return Err(format!("expected usbredir hello, got packet type {ptype}"));
            }
            let (version, caps) = parse_hello(p).ok_or("malformed usbredir hello")?;
            self.wire.neg = Negotiated { peer_caps: caps };
            self.hello_done = true;
            let neg = self.wire.neg;
            for (cap, name) in [
                (CAP_EP_INFO_MAX_PACKET_SIZE, "ep_info_max_packet_size"),
                (CAP_64BITS_IDS, "64bits_ids"),
                (CAP_32BITS_BULK_LENGTH, "32bits_bulk_length"),
            ] {
                if !neg.both(cap) {
                    warn!(peer = %version, cap = name, "usbredir peer lacks capability required by xHCI");
                }
            }
            debug!(peer = %version, peer_caps = format_args!("{caps:#x}"), "usbredir hello received");
            self.peer_version = version;
            self.announce_device();
            return Ok(());
        }

        let short = |what: &str| {
            warn!(
                packet = what,
                len = p.len(),
                "short usbredir packet ignored"
            )
        };
        match ptype {
            PKT_HELLO => warn!("duplicate usbredir hello ignored"),
            PKT_RESET => {
                self.stop_all_streams(now);
                self.cancel_pending_bulk();
                self.configuration = 0;
                if let Some(input) = &self.rt.input {
                    input.shared.clear_for(self.model().kind);
                }
                self.alt = [0; 8];
                self.hid_protocol = [1; 8];
                self.hid_idle = [0; 8];
                self.rumble_state = RumbleState::default();
                if let Some(u) = &mut self.uvc {
                    u.probe = UvcProbe::for_frame(1);
                    u.commit = UvcProbe::for_frame(1);
                    u.vc_error = UVC_REQUEST_ERROR_NONE;
                    u.committed = false;
                    u.reset_transfer(now);
                }
                self.set_uvc_streaming(false, now);
            }
            PKT_SET_CONFIGURATION => {
                let Some(&cfg) = p.first() else {
                    short("set_configuration");
                    return Ok(());
                };
                let status = if cfg <= 1 {
                    self.stop_all_streams(now);
                    self.configuration = cfg;
                    if let Some(input) = &self.rt.input {
                        input.shared.clear_for(self.model().kind);
                    }
                    self.alt = [0; 8];
                    STATUS_SUCCESS
                } else {
                    STATUS_STALL
                };
                self.wire.packet(
                    PKT_CONFIGURATION_STATUS,
                    id,
                    &[status, self.configuration],
                    &[],
                );
            }
            PKT_GET_CONFIGURATION => {
                self.wire.packet(
                    PKT_CONFIGURATION_STATUS,
                    id,
                    &[STATUS_SUCCESS, self.configuration],
                    &[],
                );
            }
            PKT_SET_ALT_SETTING => {
                if p.len() < 2 {
                    short("set_alt_setting");
                    return Ok(());
                }
                let (iface, alt) = (p[0], p[1]);
                let ok = self.set_alt_setting(iface, alt, now);
                let status = if ok { STATUS_SUCCESS } else { STATUS_STALL };
                let cur = if ok { alt } else { 0xFF };
                self.wire
                    .packet(PKT_ALT_SETTING_STATUS, id, &[status, iface, cur], &[]);
            }
            PKT_GET_ALT_SETTING => {
                let Some(&iface) = p.first() else {
                    short("get_alt_setting");
                    return Ok(());
                };
                let (status, alt) = if self.model().has_interface(iface) {
                    (STATUS_SUCCESS, self.alt[usize::from(iface & 7)])
                } else {
                    (STATUS_INVAL, 0xFF)
                };
                self.wire
                    .packet(PKT_ALT_SETTING_STATUS, id, &[status, iface, alt], &[]);
            }
            PKT_START_ISO_STREAM | PKT_STOP_ISO_STREAM => {
                let ep = p.first().copied().unwrap_or(0);
                let status = if ptype == PKT_START_ISO_STREAM {
                    STATUS_STALL
                } else {
                    STATUS_SUCCESS
                };
                self.wire
                    .packet(PKT_ISO_STREAM_STATUS, id, &[status, ep], &[]);
            }
            PKT_START_INTERRUPT_RECEIVING => {
                let Some(&ep) = p.first() else {
                    short("start_interrupt_receiving");
                    return Ok(());
                };
                let valid = ep & 0x80 != 0
                    && self
                        .model()
                        .endpoint(ep)
                        .is_some_and(|e| e.ep_type == EP_TYPE_INTERRUPT);
                if valid {
                    self.set_irq_active(ep, true);
                }
                let status = if valid { STATUS_SUCCESS } else { STATUS_INVAL };
                self.wire
                    .packet(PKT_INTERRUPT_RECEIVING_STATUS, id, &[status, ep], &[]);
            }
            PKT_STOP_INTERRUPT_RECEIVING => {
                let Some(&ep) = p.first() else {
                    short("stop_interrupt_receiving");
                    return Ok(());
                };
                self.set_irq_active(ep, false);
                self.wire.packet(
                    PKT_INTERRUPT_RECEIVING_STATUS,
                    id,
                    &[STATUS_SUCCESS, ep],
                    &[],
                );
            }
            PKT_ALLOC_BULK_STREAMS | PKT_FREE_BULK_STREAMS => {
                // Not advertised (no `bulk_streams` cap): `bulk_streams_status`
                // = {endpoints: u32, no_streams: u32, status: u8} with a failure.
                let mut hdr = [0u8; 9];
                if let Some(eps) = p.get(..4) {
                    hdr[..4].copy_from_slice(eps);
                }
                hdr[8] = STATUS_STALL;
                self.wire.packet(PKT_BULK_STREAMS_STATUS, id, &hdr, &[]);
            }
            PKT_CANCEL_DATA_PACKET => {
                if let Some(pos) = self.pending_bulk.iter().position(|r| r.id == id) {
                    let req = self.pending_bulk.remove(pos).expect("index in range");
                    self.wire.bulk(req.id, req.ep, STATUS_CANCELLED, 0, &[]);
                }
            }
            PKT_FILTER_REJECT => warn!("QEMU usb-redir filter rejected the virtual device"),
            PKT_FILTER_FILTER => debug!("usbredir peer filter rules received"),
            PKT_DEVICE_DISCONNECT_ACK => self.disconnect_acked = true,
            PKT_START_BULK_RECEIVING | PKT_STOP_BULK_RECEIVING => {
                debug!(
                    ptype,
                    "bulk receiving not supported (capability not advertised)"
                );
            }
            PKT_CONTROL_PACKET => self.on_control(id, p, now),
            PKT_BULK_PACKET => self.on_bulk(id, p, now),
            PKT_ISO_PACKET => debug!("iso packet ignored (no iso endpoints)"),
            PKT_INTERRUPT_PACKET => self.on_interrupt(id, p),
            other => debug!(ptype = other, "unhandled usbredir packet ignored"),
        }
        Ok(())
    }

    fn on_control(&mut self, id: u64, p: &[u8], now: Instant) {
        if p.len() < CONTROL_HEADER_LEN {
            warn!(len = p.len(), "short usbredir control packet ignored");
            return;
        }
        let setup = Setup {
            request_type: p[2],
            request: p[1],
            value: le16(p, 4),
            index: le16(p, 6),
            length: le16(p, 8),
        };
        let data = &p[CONTROL_HEADER_LEN..];
        let result = self.handle_control(&setup, data, now);
        let v = setup.value.to_le_bytes();
        let i = setup.index.to_le_bytes();
        let mut hdr = [
            0,
            setup.request,
            setup.request_type,
            STATUS_SUCCESS,
            v[0],
            v[1],
            i[0],
            i[1],
            0,
            0,
        ];
        match result {
            Ctrl::In(mut d) => {
                d.truncate(usize::from(setup.length));
                hdr[0] = 0x80;
                hdr[8..10].copy_from_slice(&(d.len() as u16).to_le_bytes());
                self.wire.packet(PKT_CONTROL_PACKET, id, &hdr, &d);
            }
            Ctrl::Out => {
                hdr[8..10].copy_from_slice(&(data.len() as u16).to_le_bytes());
                self.wire.packet(PKT_CONTROL_PACKET, id, &hdr, &[]);
            }
            Ctrl::Stall => {
                hdr[0] = setup.request_type & 0x80;
                hdr[3] = STATUS_STALL;
                self.wire.packet(PKT_CONTROL_PACKET, id, &hdr, &[]);
            }
        }
    }

    fn handle_control(&mut self, s: &Setup, data: &[u8], now: Instant) -> Ctrl {
        let dir_in = s.request_type & 0x80 != 0;
        let kind = (s.request_type >> 5) & 0x03;
        let recipient = s.request_type & 0x1F;
        match (kind, s.request) {
            (0, 0x06) if dir_in => self.get_descriptor(recipient, s.value, s.index),
            (0, 0x00) if dir_in => Ctrl::In(vec![0, 0]),
            (0, 0x01) => {
                // Bulk UVC cameras have no alternate setting to switch to on
                // stop, so Linux (uvcvideo) and Windows (usbvideo.sys) send
                // CLEAR_FEATURE(ENDPOINT_HALT) on BULK IN when closing the stream.
                let is_uvc_ep = recipient == 2
                    && s.value == 0
                    && self.uvc.as_ref().is_some_and(|u| u.ep_in == s.index as u8);
                if is_uvc_ep {
                    self.set_uvc_streaming(false, now);
                }
                Ctrl::Out
            }
            (0, 0x03) | (0, 0x05) => Ctrl::Out,
            (0, 0x08) if dir_in => Ctrl::In(vec![self.configuration]),
            (0, 0x09) if s.value <= 1 => {
                self.stop_all_streams(now);
                self.configuration = s.value as u8;
                if let Some(input) = &self.rt.input {
                    input.shared.clear_for(self.model().kind);
                }
                Ctrl::Out
            }
            (0, 0x0A) if dir_in && self.model().has_interface(s.index as u8) => {
                Ctrl::In(vec![self.alt[usize::from(s.index & 7)]])
            }
            (0, 0x0B) => {
                if self.set_alt_setting(s.index as u8, s.value as u8, now) {
                    Ctrl::Out
                } else {
                    Ctrl::Stall
                }
            }
            (1, _) if recipient == 1 => self.class_interface_request(s, data, now),
            _ => Ctrl::Stall,
        }
    }

    fn get_descriptor(&self, recipient: u8, value: u16, index: u16) -> Ctrl {
        let dtype = (value >> 8) as u8;
        let didx = value as u8;
        let m = self.model();
        let out = match (recipient, dtype) {
            (0, DT_DEVICE) => Some(m.device_descriptor.clone()),
            (0, DT_CONFIG) if didx == 0 => Some(m.config_descriptor.clone()),
            (0, DT_STRING) => m.string_descriptor(didx),
            (1, DT_HID_REPORT) => m.hid_report_descriptor(index as u8).map(<[u8]>::to_vec),
            (1, DT_HID) => m
                .hid_report_descriptor(index as u8)
                .map(|d| hid_class_descriptor(d.len()).to_vec()),
            _ => None,
        };
        out.map_or(Ctrl::Stall, Ctrl::In)
    }

    fn class_interface_request(&mut self, s: &Setup, data: &[u8], now: Instant) -> Ctrl {
        let iface = s.index as u8;
        match self.model().func_for_iface(iface) {
            Some(Func::Ds4 { .. })
            | Some(Func::Mouse { .. })
            | Some(Func::Keyboard { .. })
            | Some(Func::Tablet { .. }) => self.hid_request(s, data),
            Some(Func::Uvc { vc_iface, .. }) if vc_iface == iface => self.uvc_vc_request(s),
            Some(Func::Uvc { vs_iface, .. }) if vs_iface == iface => self.uvc_request(s, data, now),
            _ => Ctrl::Stall,
        }
    }

    fn hid_request(&mut self, s: &Setup, data: &[u8]) -> Ctrl {
        let iface = s.index as u8;
        let slot = usize::from(iface & 7);
        let func = self.model().func_for_iface(iface);
        let report_type = (s.value >> 8) as u8;
        let report_id = s.value as u8;
        match s.request {
            0x01 => match (func, report_type) {
                (Some(Func::Ds4 { .. }), 1) => {
                    let st = self.ds4.as_ref().map(|d| d.state).unwrap_or_default();
                    Ctrl::In(encode_ds4_input_report(&st).to_vec())
                }
                (Some(Func::Ds4 { .. }), 3) => {
                    ds4_feature_report(report_id).map_or(Ctrl::Stall, Ctrl::In)
                }
                (Some(Func::Mouse { .. }), 1) => {
                    let buttons = self.rt.mouse.as_ref().map_or_else(
                        || {
                            self.rt.input.as_ref().map_or(0, |input| {
                                input
                                    .shared
                                    .relative
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .accum
                                    .buttons
                            })
                        },
                        |m| m.with(|a| a.buttons),
                    );
                    if self.hid_protocol[slot] == 0 {
                        Ctrl::In(vec![buttons & 0x07, 0, 0])
                    } else {
                        Ctrl::In(encode_mouse_report(buttons, 0, 0, 0, 0).to_vec())
                    }
                }
                (Some(Func::Keyboard { .. }), 1) => {
                    let state = self.rt.input.as_ref().map(|input| {
                        input
                            .shared
                            .keyboard
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .report()
                    });
                    state.map_or(Ctrl::Stall, |report| Ctrl::In(report.to_vec()))
                }
                (Some(Func::Keyboard { .. }), 2) => {
                    let leds = self.rt.input.as_ref().map(|input| {
                        input
                            .shared
                            .keyboard
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .leds
                    });
                    leds.map_or(Ctrl::Stall, |leds| Ctrl::In(vec![leds]))
                }
                (Some(Func::Tablet { .. }), 1) => {
                    let report = self.rt.input.as_ref().map(|input| {
                        let state = input
                            .shared
                            .tablet
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        encode_tablet_report(state.buttons, state.x, state.y, 0, 0)
                    });
                    report.map_or(Ctrl::Stall, |report| Ctrl::In(report.to_vec()))
                }
                _ => Ctrl::Stall,
            },
            0x02 => Ctrl::In(vec![self.hid_idle[slot]]),
            0x03 if !matches!(func, Some(Func::Tablet { .. })) => {
                Ctrl::In(vec![self.hid_protocol[slot]])
            }
            0x09 => match func {
                Some(Func::Ds4 { .. }) => {
                    if report_type == 2 && report_id == 0x05 && !self.forward_rumble(data) {
                        Ctrl::Stall
                    } else {
                        Ctrl::Out
                    }
                }
                Some(Func::Keyboard { .. }) if report_type == 2 => {
                    let Some(&leds) = data.first() else {
                        return Ctrl::Stall;
                    };
                    let Some(input) = &self.rt.input else {
                        return Ctrl::Stall;
                    };
                    input
                        .shared
                        .keyboard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .leds = leds & 0x1F;
                    Ctrl::Out
                }
                Some(Func::Mouse { .. }) => Ctrl::Out,
                _ => Ctrl::Stall,
            },
            0x0A => {
                self.hid_idle[slot] = (s.value >> 8) as u8;
                Ctrl::Out
            }
            0x0B if !matches!(func, Some(Func::Tablet { .. })) => {
                self.hid_protocol[slot] = (s.value & 1) as u8;
                Ctrl::Out
            }
            _ => Ctrl::Stall,
        }
    }

    fn uvc_vc_request(&mut self, s: &Setup) -> Ctrl {
        const SET_CUR: u8 = 0x01;
        const GET_CUR: u8 = 0x81;
        const GET_INFO: u8 = 0x86;
        const VC_VIDEO_POWER_MODE_CONTROL: u8 = 0x01;
        const VC_REQUEST_ERROR_CODE_CONTROL: u8 = 0x02;

        let selector = (s.value >> 8) as u8;
        let Some(u) = &mut self.uvc else {
            return Ctrl::Stall;
        };
        match (selector, s.request) {
            (VC_VIDEO_POWER_MODE_CONTROL, GET_CUR) => Ctrl::In(vec![0x00]),
            (VC_VIDEO_POWER_MODE_CONTROL, GET_INFO) => Ctrl::In(vec![0x03]),
            (VC_VIDEO_POWER_MODE_CONTROL, SET_CUR) => {
                u.vc_error = UVC_REQUEST_ERROR_NONE;
                Ctrl::Out
            }
            (VC_REQUEST_ERROR_CODE_CONTROL, GET_CUR) => Ctrl::In(vec![u.vc_error]),
            (VC_REQUEST_ERROR_CODE_CONTROL, GET_INFO) => Ctrl::In(vec![0x01]),
            _ => {
                u.vc_error = UVC_REQUEST_ERROR_INVALID_REQUEST;
                Ctrl::Stall
            }
        }
    }

    fn uvc_request(&mut self, s: &Setup, data: &[u8], now: Instant) -> Ctrl {
        const SET_CUR: u8 = 0x01;
        const GET_CUR: u8 = 0x81;
        const GET_MIN: u8 = 0x82;
        const GET_MAX: u8 = 0x83;
        const GET_RES: u8 = 0x84;
        const GET_LEN: u8 = 0x85;
        const GET_INFO: u8 = 0x86;
        const GET_DEF: u8 = 0x87;
        const VS_PROBE_CONTROL: u8 = 0x01;
        const VS_COMMIT_CONTROL: u8 = 0x02;

        let selector = (s.value >> 8) as u8;
        let Some(u) = &mut self.uvc else {
            return Ctrl::Stall;
        };
        let req_len = usize::from(s.length);
        match (selector, s.request) {
            (VS_PROBE_CONTROL | VS_COMMIT_CONTROL, GET_LEN) => {
                Ctrl::In((UVC_PROBE_LEN_1_1 as u16).to_le_bytes().to_vec())
            }
            (VS_PROBE_CONTROL | VS_COMMIT_CONTROL, GET_INFO) => Ctrl::In(vec![0x03]),
            (VS_PROBE_CONTROL, SET_CUR) => match decode_uvc_set_cur(data) {
                Ok(proposed) => {
                    u.probe = UvcProbe::negotiate(&proposed);
                    u.vc_error = UVC_REQUEST_ERROR_NONE;
                    Ctrl::Out
                }
                Err(code) => {
                    u.vc_error = code;
                    Ctrl::Stall
                }
            },
            (VS_PROBE_CONTROL, GET_CUR) => Ctrl::In(u.probe.encode_for_len(req_len)),
            (VS_PROBE_CONTROL, GET_MIN | GET_DEF) => {
                Ctrl::In(UvcProbe::for_frame(1).encode_for_len(req_len))
            }
            (VS_PROBE_CONTROL, GET_MAX) => {
                Ctrl::In(UvcProbe::for_frame(UVC_FRAME_SIZES.len() as u8).encode_for_len(req_len))
            }
            (VS_PROBE_CONTROL, GET_RES) => {
                Ctrl::In(vec![0; req_len.clamp(UVC_PROBE_LEN, UVC_PROBE_LEN_1_5)])
            }
            (VS_COMMIT_CONTROL, SET_CUR) => match decode_uvc_set_cur(data) {
                Ok(proposed) => {
                    u.commit = UvcProbe::negotiate(&proposed);
                    u.probe = u.commit;
                    u.vc_error = UVC_REQUEST_ERROR_NONE;
                    u.committed = true;
                    self.set_uvc_streaming(true, now);
                    Ctrl::Out
                }
                Err(code) => {
                    u.vc_error = code;
                    Ctrl::Stall
                }
            },
            (VS_COMMIT_CONTROL, GET_CUR) => Ctrl::In(u.commit.encode_for_len(req_len)),
            _ => {
                u.vc_error = UVC_REQUEST_ERROR_INVALID_REQUEST;
                Ctrl::Stall
            }
        }
    }

    fn forward_rumble(&mut self, report: &[u8]) -> bool {
        let Some(state) = decode_ds4_rumble_with_previous(report, self.rumble_state) else {
            return false;
        };
        self.rumble_state = state;
        if let Some(shared) = &self.rt.rumble {
            shared.publish(state);
        }
        if let Some(tx) = &self.rt.rumble_tx {
            let _ = tx.try_send(state);
        }
        true
    }

    fn on_interrupt(&mut self, id: u64, p: &[u8]) {
        if p.len() < 4 {
            warn!(len = p.len(), "short usbredir interrupt packet ignored");
            return;
        }
        let ep = p[0];
        let len = le16(p, 2);
        let data = &p[4..];
        if ep & 0x80 != 0 {
            debug!(ep, "unexpected interrupt IN packet from usb-guest ignored");
            return;
        }
        let is_ds4_out = self.ds4.as_ref().is_some_and(|d| d.ep_out == ep);
        let status = if is_ds4_out && self.forward_rumble(data) {
            STATUS_SUCCESS
        } else {
            STATUS_STALL
        };
        self.wire.interrupt(id, ep, status, len, &[]);
    }

    fn on_bulk(&mut self, id: u64, p: &[u8], now: Instant) {
        if p.len() < 8 {
            warn!(len = p.len(), "short usbredir bulk packet ignored");
            return;
        }
        let ep = p[0];
        let mut len = u32::from(le16(p, 2));
        if self.wire.neg.both(CAP_32BITS_BULK_LENGTH) && p.len() >= 10 {
            len |= u32::from(le16(p, 8)) << 16;
        }
        let is_uvc = self.uvc.as_ref().is_some_and(|u| u.ep_in == ep);
        if is_uvc && self.pending_bulk.len() < MAX_PENDING_BULK {
            if self
                .uvc
                .as_ref()
                .is_some_and(|u| !u.streaming && u.committed)
            {
                self.set_uvc_streaming(true, now);
            }
            self.pending_bulk.push_back(BulkRequest { id, ep, len });
        } else {
            self.wire.bulk(id, ep, STATUS_STALL, 0, &[]);
        }
    }

    /// Emits due interrupt/bulk data; returns the next wake-up deadline.
    fn service(&mut self, now: Instant) -> Option<Instant> {
        let mut deadline: Option<Instant> = None;
        let mut want = |t: Instant| {
            deadline = Some(deadline.map_or(t, |d| d.min(t)));
        };
        if !self.hello_done {
            want(self.hello_deadline);
            return deadline;
        }

        // DualShock 4 input report.
        let ds4_active = self
            .ds4
            .as_ref()
            .is_some_and(|d| self.irq_is_active(d.ep_in));
        if ds4_active
            && let Some(d) = &mut self.ds4
            && d.dirty
        {
            if now >= d.next_at {
                let elapsed = now.saturating_duration_since(d.epoch);
                let st = Ds4State {
                    counter: d.counter,
                    timestamp: (elapsed.as_micros() * 3 / 16) as u16,
                    ..d.state
                };
                d.counter = (d.counter + 1) & 0x3F;
                d.dirty = false;
                d.next_at = advance_phase_deadline(d.next_at, now, d.interval);
                let report = encode_ds4_input_report(&st);
                let rid = self.next_irq_id;
                self.next_irq_id += 1;
                self.wire
                    .interrupt(rid, d.ep_in, STATUS_SUCCESS, 64, &report);
            } else {
                want(d.next_at);
            }
        }

        // Boot keyboard reports preserve every queued key transition.
        let keyboard_active = self
            .keyboard
            .as_ref()
            .is_some_and(|k| self.irq_is_active(k.ep_in));
        if keyboard_active && let (Some(k), Some(input)) = (&mut self.keyboard, &self.rt.input) {
            let pending = !input
                .shared
                .keyboard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .queue
                .is_empty();
            if pending {
                if now >= k.next_at {
                    let report = input
                        .shared
                        .keyboard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .pop_front();
                    if let Some(report) = report {
                        let rid = self.next_irq_id;
                        self.next_irq_id += 1;
                        self.wire.interrupt(
                            rid,
                            k.ep_in,
                            STATUS_SUCCESS,
                            report.len() as u16,
                            &report,
                        );
                    }
                    k.next_at = advance_phase_deadline(k.next_at, now, k.interval);
                    let more = !input
                        .shared
                        .keyboard
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .queue
                        .is_empty();
                    if more {
                        want(k.next_at);
                    }
                } else {
                    want(k.next_at);
                }
            }
        }

        // Absolute tablet motion coalesces independently of discrete clicks.
        let tablet_active = self
            .tablet
            .as_ref()
            .is_some_and(|t| self.irq_is_active(t.ep_in));
        if tablet_active && let (Some(t), Some(input)) = (&mut self.tablet, &self.rt.input) {
            let pending = input
                .shared
                .tablet
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pending();
            if pending {
                if now >= t.next_at {
                    let report = input
                        .shared
                        .tablet
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take_report();
                    if let Some(report) = report {
                        let rid = self.next_irq_id;
                        self.next_irq_id += 1;
                        self.wire.interrupt(
                            rid,
                            t.ep_in,
                            STATUS_SUCCESS,
                            report.len() as u16,
                            &report,
                        );
                    }
                    t.next_at = advance_phase_deadline(t.next_at, now, t.interval);
                    let more = input
                        .shared
                        .tablet
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .pending();
                    if more {
                        want(t.next_at);
                    }
                } else {
                    want(t.next_at);
                }
            }
        }

        // Relative mouse report (coalesced, with discrete clicks for composite input).
        let mouse_active = self
            .mouse
            .as_ref()
            .is_some_and(|m| self.irq_is_active(m.ep_in));
        if mouse_active && let Some(m) = &mut self.mouse {
            let pending = if let Some(input) = &self.rt.input {
                input
                    .shared
                    .relative
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending()
            } else {
                self.rt
                    .mouse
                    .as_ref()
                    .is_some_and(|m| m.with(|a| a.pending()))
            };
            if pending {
                if now >= m.next_at {
                    let boot = self.hid_protocol[usize::from(m.iface & 7)] == 0;
                    let report = if let Some(input) = &self.rt.input {
                        input
                            .shared
                            .relative
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .take_report(boot)
                    } else {
                        self.rt
                            .mouse
                            .as_ref()
                            .and_then(|m| m.with(|a| a.take_report(boot)))
                    };
                    if let Some(report) = report {
                        let rid = self.next_irq_id;
                        self.next_irq_id += 1;
                        self.wire.interrupt(
                            rid,
                            m.ep_in,
                            STATUS_SUCCESS,
                            report.len() as u16,
                            &report,
                        );
                    }
                    m.next_at = advance_phase_deadline(m.next_at, now, m.interval);
                    let more = if let Some(input) = &self.rt.input {
                        input
                            .shared
                            .relative
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .pending()
                    } else {
                        self.rt
                            .mouse
                            .as_ref()
                            .is_some_and(|m| m.with(|a| a.pending()))
                    };
                    if more {
                        want(m.next_at);
                    }
                } else {
                    want(m.next_at);
                }
            }
        }

        // UVC bulk video payloads.
        if let Some(u) = &mut self.uvc
            && u.streaming
        {
            while !self.pending_bulk.is_empty() {
                if u.chunks.is_empty() {
                    if now < u.next_frame_at {
                        want(u.next_frame_at);
                        break;
                    }
                    u.load_next_frame(now);
                }
                let Some(req) = self.pending_bulk.pop_front() else {
                    break;
                };
                let Some(chunk) = u.chunks.front() else {
                    break;
                };
                let rest = &chunk[u.offset..];
                let n = rest.len().min(req.len as usize);
                self.wire
                    .bulk(req.id, req.ep, STATUS_SUCCESS, n as u32, &rest[..n]);
                u.offset += n;
                if u.offset >= chunk.len() {
                    u.chunks.pop_front();
                    u.offset = 0;
                }
            }
        }
        deadline
    }
}

/// Advances a periodic HID polling deadline along its phase-aligned grid,
/// skipping any missed periods without accumulating scheduling drift.
fn advance_phase_deadline(next_at: Instant, now: Instant, interval: Duration) -> Instant {
    if interval.is_zero() {
        return now;
    }
    let candidate = next_at + interval;
    if candidate > now {
        return candidate;
    }
    let behind_ns = now.saturating_duration_since(next_at).as_nanos();
    let period_ns = interval.as_nanos();
    let periods = (behind_ns / period_ns).saturating_add(1);
    if let Ok(add_ns) = u64::try_from(periods.saturating_mul(period_ns)) {
        next_at + Duration::from_nanos(add_ns)
    } else {
        now + interval
    }
}

/// Parses all complete packets in `rbuf`, honouring the header-size switch
/// that happens right after `hello`.
fn drain_packets(sess: &mut Session<'_>, rbuf: &mut Vec<u8>, now: Instant) -> Result<(), String> {
    let mut pos = 0;
    loop {
        let neg = sess.wire.neg;
        let hl = neg.header_len();
        let Some((ptype, len, id)) = decode_header(&rbuf[pos..], neg.ids64()) else {
            break;
        };
        let len = len as usize;
        if len > MAX_PACKET_PAYLOAD {
            return Err(format!(
                "usbredir packet type {ptype} too large ({len} bytes)"
            ));
        }
        if rbuf.len() - pos < hl + len {
            break;
        }
        let start = pos + hl;
        sess.handle_packet(ptype, id, &rbuf[start..start + len], now)?;
        pos = start + len;
    }
    rbuf.drain(..pos);
    if rbuf.is_empty() && rbuf.capacity() > 1024 * 1024 {
        rbuf.shrink_to(64 * 1024);
    }
    Ok(())
}

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => sleep_until(d).await,
        None => std::future::pending().await,
    }
}

async fn watch_changed<T>(rx: &mut Option<watch::Receiver<T>>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

async fn notified_opt(shared: &Option<Arc<MouseShared>>) {
    match shared {
        Some(s) => s.notify.notified().await,
        None => std::future::pending().await,
    }
}

async fn input_notified(input: &Option<Arc<UsbRedirInput>>, kind: UsbRedirDevice) {
    let Some(input) = input else {
        return std::future::pending().await;
    };
    let wait_kb = async {
        if kind.has_keyboard() {
            input.shared.keyboard_notify.notified().await
        } else {
            std::future::pending().await
        }
    };
    let wait_tab = async {
        if kind.has_tablet() {
            input.shared.tablet_notify.notified().await
        } else {
            std::future::pending().await
        }
    };
    let wait_rel = async {
        if kind.has_hid_input() && kind.has_mouse() {
            input.shared.relative_notify.notified().await
        } else {
            std::future::pending().await
        }
    };
    tokio::select! {
        () = wait_kb => {}
        () = wait_tab => {}
        () = wait_rel => {}
    }
}

/// Drives one `usbredir` connection until shutdown (`Ok`) or I/O error.
pub(crate) async fn run_session<S>(
    stream: S,
    rt: &DeviceRuntime,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let mut sess = Session::new(rt, Instant::now());
    let mut ds4_rx = rt.gamepad.as_ref().map(|g| g.tx.subscribe());
    let mouse = rt.mouse.clone();
    let input = rt.input.clone();
    let mut rbuf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut chunk = vec![0u8; 64 * 1024];
    let mut deadline: Option<Instant> = None;

    const USBREDIR_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
    loop {
        if !sess.wire.buf.is_empty() {
            let write_done = tokio::select! {
                biased;
                r = shutdown.changed() => {
                    if r.is_err() || *shutdown.borrow() {
                        break;
                    }
                    false
                }
                res = timeout(USBREDIR_WRITE_TIMEOUT, wr.write_all(&sess.wire.buf)) => {
                    match res {
                        Ok(Ok(())) => true,
                        Ok(Err(e)) => return Err(format!("usbredir write: {e}")),
                        Err(_) => return Err("usbredir write timed out".to_string()),
                    }
                }
            };
            if write_done {
                sess.wire.buf.clear();
                if sess.wire.buf.capacity() > 1024 * 1024 {
                    sess.wire.buf.shrink_to(64 * 1024);
                }
            }
        }
        tokio::select! {
            r = rd.read(&mut chunk) => {
                let n = r.map_err(|e| format!("usbredir read: {e}"))?;
                if n == 0 {
                    return Err("QEMU closed the usbredir socket".to_string());
                }
                rbuf.extend_from_slice(&chunk[..n]);
                drain_packets(&mut sess, &mut rbuf, Instant::now())?;
            }
            changed = watch_changed(&mut ds4_rx) => {
                match ds4_rx.as_mut() {
                    Some(rx) if changed => {
                        let st = *rx.borrow_and_update();
                        sess.set_ds4_state(st);
                    }
                    _ => ds4_rx = None,
                }
            }
            () = notified_opt(&mouse) => {}
            () = input_notified(&input, rt.model.kind) => {}
            () = sleep_until_opt(deadline) => {}
            r = shutdown.changed() => {
                if r.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
        let now = Instant::now();
        if !sess.hello_done && now >= sess.hello_deadline {
            return Err("timed out waiting for usbredir hello from QEMU".to_string());
        }
        deadline = sess.service(now);
    }

    // Graceful shutdown: detach the device and await QEMU's ack.
    if !sess.hello_done {
        return Ok(());
    }
    sess.wire.packet(PKT_DEVICE_DISCONNECT, 0, &[], &[]);
    match timeout(USBREDIR_WRITE_TIMEOUT, wr.write_all(&sess.wire.buf)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(format!("usbredir write: {e}")),
        Err(_) => return Err("usbredir disconnect write timed out".to_string()),
    }
    sess.wire.buf.clear();
    if sess.wire.neg.both(CAP_DEVICE_DISCONNECT_ACK) {
        let wait_ack = async {
            while !sess.disconnect_acked {
                let n = rd.read(&mut chunk).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                rbuf.extend_from_slice(&chunk[..n]);
                drain_packets(&mut sess, &mut rbuf, Instant::now())?;
            }
            Ok::<(), String>(())
        };
        match timeout(DISCONNECT_ACK_TIMEOUT, wait_ack).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => debug!(err = %e, "usbredir disconnect ack read failed"),
            Err(_) => debug!("usbredir device_disconnect_ack timed out"),
        }
    }
    let _ = wr.shutdown().await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Socket specs, supervision and spawning
// ---------------------------------------------------------------------------

/// One `USBREDIR_SOCKET` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbRedirSpec {
    pub device: UsbRedirDevice,
    pub path: PathBuf,
}

/// Parses `USBREDIR_SOCKET`: either a single path (device `default_device`)
/// or comma-separated `path` / `kind=path` entries. Each function (gamepad,
/// mouse, webcam) and each path may appear at most once.
pub fn parse_socket_specs(
    raw: &str,
    default_device: UsbRedirDevice,
) -> Result<Vec<UsbRedirSpec>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut specs: Vec<UsbRedirSpec> = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            return Err(format!("empty entry in {raw:?}"));
        }
        let (device, path) = match entry.split_once('=') {
            Some((kind, path)) => {
                let kind = kind.trim();
                if kind.is_empty() {
                    return Err(format!("missing device kind in {entry:?}"));
                }
                (UsbRedirDevice::parse(kind)?, path.trim())
            }
            None => (default_device, entry),
        };
        if path.is_empty() {
            return Err(format!("missing socket path in {entry:?}"));
        }
        let path = PathBuf::from(path);
        if specs.iter().any(|s| s.path == path) {
            return Err(format!("socket path {} listed twice", path.display()));
        }
        for (has, name) in [
            (
                UsbRedirDevice::has_gamepad as fn(UsbRedirDevice) -> bool,
                "gamepad",
            ),
            (UsbRedirDevice::has_mouse, "mouse"),
            (UsbRedirDevice::has_webcam, "webcam"),
            (UsbRedirDevice::has_keyboard, "keyboard"),
            (UsbRedirDevice::has_tablet, "tablet"),
        ] {
            if has(device) && specs.iter().any(|s| has(s.device)) {
                return Err(format!(
                    "{name} function configured on more than one socket"
                ));
            }
        }
        specs.push(UsbRedirSpec { device, path });
    }
    Ok(specs)
}

/// Handles and tasks for all spawned `usbredir` devices.
#[derive(Debug, Default)]
pub struct UsbRedirRuntime {
    pub gamepad: Option<UsbRedirGamepadHandle>,
    pub mouse: Option<UsbRedirMouseHandle>,
    pub input: Option<Arc<UsbRedirInput>>,
    pub webcam: Option<UsbRedirWebcamHandle>,
    pub rumble: Option<UsbRedirRumbleHandle>,
    pub(crate) hid_keyboard: bool,
    pub(crate) hid_tablet: bool,
    pub(crate) hid_mouse: bool,
    pub tasks: Vec<JoinHandle<()>>,
}

impl UsbRedirRuntime {
    /// Returns `true` if any USB function provided by `device` is already
    /// registered in this runtime (e.g. via an explicit `USBREDIR_SOCKET`).
    pub fn has_function_conflict(&self, device: UsbRedirDevice) -> bool {
        let hid_any_tracked = self.hid_keyboard || self.hid_tablet || self.hid_mouse;
        let hid_conflict = if hid_any_tracked {
            (device.has_keyboard() && self.hid_keyboard)
                || (device.has_tablet() && self.hid_tablet)
                || (device.has_hid_input() && device.has_mouse() && self.hid_mouse)
        } else {
            device.has_hid_input() && self.input.is_some()
        };
        (device.has_gamepad() && self.gamepad.is_some())
            || (device.has_legacy_mouse() && self.mouse.is_some())
            || hid_conflict
            || (device.has_webcam() && self.webcam.is_some())
    }

    /// Waits up to `grace` for tasks to finish after shutdown, then aborts.
    pub async fn shutdown(self, grace: Duration) {
        let deadline = Instant::now() + grace;
        for mut t in self.tasks {
            if timeout(deadline.saturating_duration_since(Instant::now()), &mut t)
                .await
                .is_err()
            {
                t.abort();
            }
        }
    }
}

/// Spawns one supervised `usbredir` client per spec. `rumble_tx` receives
/// DS4 output reports (`0x05`) written by the guest.
pub fn spawn_usbredir(
    specs: &[UsbRedirSpec],
    rumble_tx: Option<mpsc::Sender<RumbleState>>,
    shutdown: watch::Receiver<bool>,
) -> UsbRedirRuntime {
    spawn_usbredir_with_profile(specs, rumble_tx, &UsbProfileOverrides::default(), shutdown)
}

/// Builds a [`DeviceRuntime`] for `device`, attaching its control handles
/// (gamepad, mouse, HID input, webcam, rumble) into `out`.
pub(crate) fn build_device_runtime(
    device: UsbRedirDevice,
    profile: &UsbProfileOverrides,
    rumble_tx: Option<mpsc::Sender<RumbleState>>,
    out: &mut UsbRedirRuntime,
) -> Arc<DeviceRuntime> {
    let gamepad = device.has_gamepad().then(|| {
        Arc::new(GamepadShared {
            tx: watch::channel(Ds4State::default()).0,
            ready: AtomicBool::new(false),
        })
    });
    let rumble = device.has_gamepad().then(|| {
        Arc::new(RumbleShared {
            tx: watch::channel(RumbleState::default()).0,
        })
    });
    let mouse = device
        .has_legacy_mouse()
        .then(|| Arc::new(MouseShared::default()));
    let input = device.has_hid_input().then(|| {
        out.input.clone().unwrap_or_else(|| {
            Arc::new(UsbRedirInput {
                shared: Arc::new(InputShared::default()),
            })
        })
    });
    let webcam = device.has_webcam().then(|| {
        Arc::new(WebcamShared {
            tx: watch::channel(None).0,
            streaming: AtomicBool::new(false),
            streaming_tx: watch::channel(false).0,
            resolution: AtomicU32::new(0),
        })
    });
    if let Some(g) = &gamepad {
        out.gamepad = Some(UsbRedirGamepadHandle {
            shared: Arc::clone(g),
        });
    }
    if let Some(m) = &mouse {
        out.mouse = Some(UsbRedirMouseHandle {
            shared: Arc::clone(m),
        });
    }
    if let Some(r) = &rumble {
        out.rumble = Some(UsbRedirRumbleHandle {
            shared: Arc::clone(r),
        });
    }
    if let Some(input) = &input {
        out.input = Some(Arc::clone(input));
        out.hid_keyboard |= device.has_keyboard();
        out.hid_tablet |= device.has_tablet();
        out.hid_mouse |= device.has_mouse();
    }
    if let Some(w) = &webcam {
        out.webcam = Some(UsbRedirWebcamHandle {
            shared: Arc::clone(w),
        });
    }
    let identity = profile.resolve(device);
    Arc::new(DeviceRuntime {
        model: DeviceModel::for_device_with_identity(device, &identity),
        gamepad,
        mouse,
        input,
        webcam,
        rumble,
        rumble_tx,
    })
}

/// Runs a single pre-connected `usbredir` stream (e.g. a socketpair handed over
/// via `org.qemu.Display1.Chardev.Register(h)`), clearing readiness on exit.
pub(crate) async fn run_stream_session<S>(
    stream: S,
    rt: Arc<DeviceRuntime>,
    label: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let kind = rt.model.kind;
    info!(
        source = %label,
        device = %kind,
        vid = format_args!("{:04x}", rt.model.vendor_id()),
        pid = format_args!("{:04x}", rt.model.product_id()),
        "usbredir attached via D-Bus chardev"
    );
    let res = run_session(stream, &rt, shutdown).await;
    rt.clear_ready();
    match &res {
        Ok(()) => info!(source = %label, device = %kind, "usbredir D-Bus chardev detached"),
        Err(err) => {
            warn!(source = %label, device = %kind, err = %err, "usbredir D-Bus chardev session ended")
        }
    }
    res
}

/// Spawns one supervised `usbredir` client per spec using resolved USB identity
/// overrides from [`UsbProfileOverrides`].
pub fn spawn_usbredir_with_profile(
    specs: &[UsbRedirSpec],
    rumble_tx: Option<mpsc::Sender<RumbleState>>,
    profile: &UsbProfileOverrides,
    shutdown: watch::Receiver<bool>,
) -> UsbRedirRuntime {
    let mut out = UsbRedirRuntime::default();
    for spec in specs {
        let rt = build_device_runtime(spec.device, profile, rumble_tx.clone(), &mut out);
        let path = spec.path.clone();
        let sd = shutdown.clone();
        out.tasks
            .push(tokio::spawn(async move { run_device(path, rt, sd).await }));
    }
    out
}

async fn run_device(path: PathBuf, rt: Arc<DeviceRuntime>, mut shutdown: watch::Receiver<bool>) {
    let kind = rt.model.kind;
    let mut backoff = Duration::from_millis(250);
    let mut waiting_logged = false;
    while !*shutdown.borrow() {
        match UnixStream::connect(&path).await {
            Ok(stream) => {
                waiting_logged = false;
                info!(
                    socket = %path.display(),
                    device = %kind,
                    vid = format_args!("{:04x}", rt.model.vendor_id()),
                    pid = format_args!("{:04x}", rt.model.product_id()),
                    "usbredir connected to QEMU usb-redir chardev"
                );
                let started = Instant::now();
                let res = run_session(stream, &rt, &mut shutdown).await;
                rt.clear_ready();
                match res {
                    Ok(()) => {
                        info!(socket = %path.display(), device = %kind, "usbredir device detached");
                        return;
                    }
                    Err(err) => warn!(
                        socket = %path.display(),
                        device = %kind,
                        err = %err,
                        "usbredir session ended — reconnecting"
                    ),
                }
                if started.elapsed() > Duration::from_secs(10) {
                    backoff = Duration::from_millis(250);
                }
            }
            Err(err) => {
                if !waiting_logged {
                    info!(
                        socket = %path.display(),
                        device = %kind,
                        err = %err,
                        "waiting for QEMU usb-redir chardev socket"
                    );
                    waiting_logged = true;
                }
            }
        }
        tokio::select! {
            () = sleep(backoff) => {}
            r = shutdown.changed() => {
                if r.is_err() || *shutdown.borrow() {
                    return;
                }
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// Feeds the virtual DS4 from Selkies' `selkies_event1000.sock` evdev
/// interposer (Xbox 360 layout), releasing all inputs on disconnect.
///
/// Selkies' socket is unidirectional after its word-size handshake: the server
/// emits browser-originated `input_event`s and defines no reverse rumble event.
/// Reverse DS4 output therefore uses [`UsbRedirRumbleHandle`] and the opt-in
/// `USBREDIR_RUMBLE_SOCKET` JSON sink instead of writing into this socket.
pub async fn run_selkies_gamepad_feeder(
    sock_path: PathBuf,
    handle: UsbRedirGamepadHandle,
    mut shutdown: watch::Receiver<bool>,
) {
    while !*shutdown.borrow() {
        if !sock_path.exists() {
            tokio::select! {
                () = sleep(Duration::from_millis(250)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }
        let session = async {
            let mut stream = UnixStream::connect(&sock_path).await?;
            let mut hdr = vec![0u8; INTERPOSER_CONFIG_SIZE];
            stream.read_exact(&mut hdr).await?;
            stream.write_all(&[8u8]).await?;
            debug!(socket = %sock_path.display(), "usbredir DS4 feeder attached to Selkies gamepad");
            let mut tr = EvdevDs4Translator::default();
            let mut raw = [0u8; INPUT_EVENT_64_SIZE];
            loop {
                stream.read_exact(&mut raw).await?;
                let (t, c, v) = parse_evdev_event_64(&raw);
                if let Some(st) = tr.apply(t, c, v) {
                    handle.set_state(st);
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), std::io::Error>(())
        };
        tokio::select! {
            r = session => {
                if let Err(err) = r {
                    debug!(socket = %sock_path.display(), err = %err, "usbredir DS4 feeder disconnected — retrying");
                }
            }
            _ = shutdown.changed() => return,
        }
        handle.set_state(Ds4State::default());
        tokio::select! {
            () = sleep(Duration::from_secs(1)) => {}
            _ = shutdown.changed() => return,
        }
    }
}

const RUMBLE_SINK_INTERVAL: Duration = Duration::from_millis(16);
const MJPEG_SOURCE_RETRY_INITIAL: Duration = Duration::from_millis(250);
const MJPEG_SOURCE_RETRY_MAX: Duration = Duration::from_secs(5);

fn rumble_json_line(state: RumbleState) -> String {
    format!(
        "{{\"weak\":{},\"strong\":{},\"led_r\":{},\"led_g\":{},\"led_b\":{}}}\n",
        state.weak, state.strong, state.led[0], state.led[1], state.led[2]
    )
}

async fn run_rumble_sink_session<S>(
    mut stream: S,
    handle: UsbRedirRumbleHandle,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    S: AsyncWrite + Unpin,
{
    let mut rx = handle.subscribe();
    let mut next_emit = Instant::now();
    loop {
        let changed = tokio::select! {
            result = rx.changed() => result,
            _ = shutdown.changed() => return Ok(()),
        };
        if changed.is_err() {
            return Ok(());
        }
        let wait = next_emit.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            tokio::select! {
                () = sleep(wait) => {}
                _ = shutdown.changed() => return Ok(()),
            }
        }
        let line = rumble_json_line(*rx.borrow_and_update());
        tokio::select! {
            result = stream.write_all(line.as_bytes()) => {
                result.map_err(|err| format!("rumble socket write: {err}"))?;
            }
            _ = shutdown.changed() => return Ok(()),
        }
        next_emit = Instant::now() + RUMBLE_SINK_INTERVAL;
    }
}

async fn run_rumble_json_sink(
    path: PathBuf,
    handle: UsbRedirRumbleHandle,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = MJPEG_SOURCE_RETRY_INITIAL;
    while !*shutdown.borrow() {
        match UnixStream::connect(&path).await {
            Ok(stream) => {
                debug!(socket = %path.display(), "usbredir rumble JSON sink connected");
                if let Err(err) =
                    run_rumble_sink_session(stream, handle.clone(), &mut shutdown).await
                {
                    debug!(socket = %path.display(), err = %err, "usbredir rumble sink disconnected");
                }
                if *shutdown.borrow() {
                    return;
                }
            }
            Err(err) => {
                debug!(socket = %path.display(), err = %err, "usbredir rumble sink connect failed");
            }
        }
        tokio::select! {
            () = sleep(backoff) => {}
            _ = shutdown.changed() => return,
        }
        backoff = (backoff * 2).min(MJPEG_SOURCE_RETRY_MAX);
    }
}

/// Selkies 2.3.0 `v4l2-interposer` shared-memory webcam protocol magic (`'SKWC'` LE).
const SKWC_MAGIC: u32 = 0x434B_5753;
const SKWC_CONFIG_SIZE: usize = 64;
const SKWC_HEADER_SIZE: usize = 64;
const SKWC_CTRL_MIN_SIZE: usize = 24;
const SKWC_MAX_SLOTS: u32 = 64;
const SKWC_SEQLOCK_RETRIES: usize = 4;

/// Parsed 64-byte `webcam_config_t` header sent by Selkies 2.3.0 on
/// `selkies_webcam0.sock` alongside an `SCM_RIGHTS` staging `memfd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SkwcWebcamConfig {
    width: u32,
    height: u32,
    fourcc: u32,
    n_slots: u32,
    slot_size: u32,
    data_offset: u32,
    ctrl_offset: u32,
    ctrl_stride: u32,
}

impl SkwcWebcamConfig {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < SKWC_CONFIG_SIZE {
            return Err(format!("short SKWC config: {} bytes", bytes.len()));
        }
        let u32_at = |off: usize| -> u32 {
            u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
        };
        let magic = u32_at(0);
        if magic != SKWC_MAGIC {
            return Err(format!("unexpected SKWC magic {magic:#x}"));
        }
        let version = u32_at(4);
        if version != 1 {
            return Err(format!("unsupported SKWC version {version}"));
        }
        let width = u32_at(8);
        let height = u32_at(12);
        let fourcc = u32_at(16);
        const FOURCC_MJPG: u32 = u32::from_le_bytes(*b"MJPG");
        const FOURCC_JPEG: u32 = u32::from_le_bytes(*b"JPEG");
        if fourcc != FOURCC_MJPG && fourcc != FOURCC_JPEG {
            let tag = fourcc.to_le_bytes();
            return Err(format!(
                "unsupported SKWC pixel format {:?} ({fourcc:#x}); set SELKIES_WEBCAM_PIXEL_FORMAT=MJPEG",
                String::from_utf8_lossy(&tag)
            ));
        }
        let n_slots = u32_at(28);
        let slot_size = u32_at(32);
        let data_offset = u32_at(36);
        let ctrl_offset = u32_at(40);
        let ctrl_stride = u32_at(44);

        if n_slots == 0 || n_slots > SKWC_MAX_SLOTS {
            return Err(format!("invalid SKWC n_slots={n_slots}"));
        }
        if slot_size == 0 || (slot_size as usize) > MAX_MJPEG_FRAME_BYTES {
            return Err(format!("invalid SKWC slot_size={slot_size}"));
        }
        if (ctrl_stride as usize) < SKWC_CTRL_MIN_SIZE {
            return Err(format!("invalid SKWC ctrl_stride={ctrl_stride}"));
        }
        let _ = u64::from(ctrl_offset)
            .checked_add(u64::from(n_slots).saturating_mul(u64::from(ctrl_stride)))
            .ok_or_else(|| "SKWC ctrl table offset overflow".to_string())?;
        let _ = u64::from(data_offset)
            .checked_add(u64::from(n_slots).saturating_mul(u64::from(slot_size)))
            .ok_or_else(|| "SKWC data region offset overflow".to_string())?;

        Ok(Self {
            width,
            height,
            fourcc,
            n_slots,
            slot_size,
            data_offset,
            ctrl_offset,
            ctrl_stride,
        })
    }
}

fn read_skwc_latest_frame(
    file: &std::fs::File,
    cfg: &SkwcWebcamConfig,
    last_frame_seq: &mut u64,
    scratch: &mut Vec<u8>,
) -> Result<Option<Vec<u8>>, String> {
    let mut hdr = [0u8; SKWC_HEADER_SIZE];
    let mut ctrl1 = [0u8; SKWC_CTRL_MIN_SIZE];
    let mut ctrl2 = [0u8; 4];

    for _ in 0..SKWC_SEQLOCK_RETRIES {
        file.read_exact_at(&mut hdr, 0)
            .map_err(|err| format!("SKWC header read_at: {err}"))?;
        let latest_slot = u32::from_le_bytes([hdr[48], hdr[49], hdr[50], hdr[51]]);
        let latest_frame_seq = u64::from_le_bytes([
            hdr[56], hdr[57], hdr[58], hdr[59], hdr[60], hdr[61], hdr[62], hdr[63],
        ]);
        if latest_slot >= cfg.n_slots
            || (latest_frame_seq != 0 && latest_frame_seq == *last_frame_seq)
        {
            return Ok(None);
        }

        let ctrl_pos =
            u64::from(cfg.ctrl_offset) + u64::from(latest_slot) * u64::from(cfg.ctrl_stride);
        let data_pos =
            u64::from(cfg.data_offset) + u64::from(latest_slot) * u64::from(cfg.slot_size);
        file.read_exact_at(&mut ctrl1, ctrl_pos)
            .map_err(|err| format!("SKWC ctrl read_at: {err}"))?;
        let seq1 = u32::from_le_bytes([ctrl1[0], ctrl1[1], ctrl1[2], ctrl1[3]]);
        if seq1 & 1 != 0 {
            std::thread::yield_now();
            continue;
        }
        let bytesused = u32::from_le_bytes([ctrl1[4], ctrl1[5], ctrl1[6], ctrl1[7]]);
        let frame_seq = u64::from_le_bytes([
            ctrl1[8], ctrl1[9], ctrl1[10], ctrl1[11], ctrl1[12], ctrl1[13], ctrl1[14], ctrl1[15],
        ]);
        if latest_frame_seq != 0 && frame_seq != 0 && frame_seq != latest_frame_seq {
            std::thread::yield_now();
            continue;
        }
        if bytesused == 0
            || bytesused > cfg.slot_size
            || (bytesused as usize) > MAX_MJPEG_FRAME_BYTES
        {
            return Ok(None);
        }
        if frame_seq != 0 && frame_seq == *last_frame_seq {
            return Ok(None);
        }
        scratch.resize(bytesused as usize, 0);
        file.read_exact_at(scratch, data_pos)
            .map_err(|err| format!("SKWC frame read_at: {err}"))?;
        file.read_exact_at(&mut ctrl2, ctrl_pos)
            .map_err(|err| format!("SKWC ctrl verify read_at: {err}"))?;
        let seq2 = u32::from_le_bytes(ctrl2);
        if seq1 == seq2 {
            *last_frame_seq = if frame_seq != 0 {
                frame_seq
            } else {
                latest_frame_seq
            };
            return Ok(Some(scratch.clone()));
        }
        std::thread::yield_now();
    }
    Ok(None)
}

async fn recv_unix_with_fds(
    stream: &UnixStream,
    buf: &mut [u8],
) -> std::io::Result<(usize, Vec<OwnedFd>)> {
    let mut cmsg_space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
    loop {
        stream.readable().await?;
        let res = stream.try_io(Interest::READABLE, || {
            let mut iov = [IoSliceMut::new(buf)];
            let mut anc = RecvAncillaryBuffer::new(&mut cmsg_space);
            #[cfg(target_os = "linux")]
            let flags = RecvFlags::CMSG_CLOEXEC;
            #[cfg(not(target_os = "linux"))]
            let flags = RecvFlags::empty();
            let msg =
                recvmsg(stream.as_fd(), &mut iov, &mut anc, flags).map_err(std::io::Error::from)?;
            let mut fds = Vec::new();
            for c in anc.drain() {
                if let RecvAncillaryMessage::ScmRights(iter) = c {
                    fds.extend(iter);
                }
            }
            Ok((msg.bytes, fds))
        });
        match res {
            Ok(v) => return Ok(v),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
}

enum OpenedWebcamSource {
    Unix(UnixStream),
    File(tokio::fs::File),
}

async fn open_webcam_source(path: &Path) -> std::io::Result<OpenedWebcamSource> {
    use std::os::unix::fs::FileTypeExt;

    let metadata = tokio::fs::metadata(path).await?;
    if metadata.file_type().is_socket() {
        Ok(OpenedWebcamSource::Unix(UnixStream::connect(path).await?))
    } else {
        Ok(OpenedWebcamSource::File(tokio::fs::File::open(path).await?))
    }
}

async fn feed_mjpeg_reader_with_parser<R>(
    mut reader: R,
    mut parser: MjpegStreamParser,
    handle: &UsbRedirWebcamHandle,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
{
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let n = tokio::select! {
            result = reader.read(&mut chunk) => {
                result.map_err(|err| format!("MJPEG source read: {err}"))?
            }
            _ = shutdown.changed() => return Ok(()),
        };
        if n == 0 {
            return Ok(());
        }
        for frame in parser.push(&chunk[..n]) {
            handle.push_mjpeg_frame(frame);
        }
    }
}

async fn feed_mjpeg_reader<R>(
    reader: R,
    handle: &UsbRedirWebcamHandle,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
{
    feed_mjpeg_reader_with_parser(reader, MjpegStreamParser::new(), handle, shutdown).await
}

fn read_skwc_latest_seq(file: &std::fs::File) -> u64 {
    let mut seq = [0u8; 8];
    if file.read_exact_at(&mut seq, 56).is_ok() {
        u64::from_le_bytes(seq)
    } else {
        0
    }
}

enum WebcamSocketExit {
    Disconnected,
    GuestStopped,
}

async fn feed_unix_webcam_socket(
    mut stream: UnixStream,
    handle: &UsbRedirWebcamHandle,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<WebcamSocketExit, String> {
    let mut initial = vec![0u8; 64 * 1024];
    let mut n = 0usize;
    let mut shm_fd: Option<OwnedFd> = None;
    loop {
        let (got, fds) = tokio::select! {
            res = recv_unix_with_fds(&stream, &mut initial[n..]) => {
                res.map_err(|err| format!("webcam socket initial read: {err}"))?
            }
            _ = shutdown.changed() => return Ok(WebcamSocketExit::Disconnected),
        };
        if shm_fd.is_none() {
            shm_fd = fds.into_iter().next();
        }
        if got == 0 {
            if n == 0 {
                return Ok(WebcamSocketExit::Disconnected);
            }
            break;
        }
        n += got;
        let maybe_skwc = n < 4
            || u32::from_le_bytes([initial[0], initial[1], initial[2], initial[3]]) == SKWC_MAGIC;
        if !maybe_skwc || n >= SKWC_CONFIG_SIZE {
            break;
        }
    }

    if n >= SKWC_CONFIG_SIZE
        && let Some(fd) = shm_fd
        && u32::from_le_bytes([initial[0], initial[1], initial[2], initial[3]]) == SKWC_MAGIC
    {
        let cfg = SkwcWebcamConfig::parse(&initial[..SKWC_CONFIG_SIZE])?;
        let shm_file = std::fs::File::from(fd);
        info!(
            width = cfg.width,
            height = cfg.height,
            fourcc = format_args!("{:#x}", cfg.fourcc),
            n_slots = cfg.n_slots,
            slot_size = cfg.slot_size,
            "usbredir Selkies SKWC webcam shared memory attached"
        );
        // Pass over any stale picture left in the ring from a prior session,
        // and send the 1-byte reader handshake only while the guest streams so
        // Selkies `demand` mode activates/releases the browser camera on demand.
        let mut last_frame_seq = read_skwc_latest_seq(&shm_file);
        let mut scratch = Vec::new();
        let mut streaming_rx = handle.subscribe_streaming();
        let mut reading = false;
        let mut doorbell = [0u8; 64];
        loop {
            let want_read = *streaming_rx.borrow_and_update();
            if want_read && !reading {
                last_frame_seq = read_skwc_latest_seq(&shm_file);
                stream
                    .write_all(&[1u8])
                    .await
                    .map_err(|err| format!("SKWC reader handshake write: {err}"))?;
                reading = true;
                debug!("usbredir SKWC reader handshake sent (guest streaming started)");
            } else if !want_read && reading {
                debug!("usbredir SKWC reader closed (guest streaming stopped)");
                return Ok(WebcamSocketExit::GuestStopped);
            }

            tokio::select! {
                res = stream.read(&mut doorbell) => {
                    let k = res.map_err(|err| format!("SKWC doorbell read: {err}"))?;
                    if k == 0 {
                        return Ok(WebcamSocketExit::Disconnected);
                    }
                    if reading
                        && let Some(frame) =
                            read_skwc_latest_frame(&shm_file, &cfg, &mut last_frame_seq, &mut scratch)?
                    {
                        handle.push_mjpeg_frame(frame);
                    }
                }
                changed = streaming_rx.changed() => {
                    if changed.is_err() {
                        return Ok(WebcamSocketExit::Disconnected);
                    }
                }
                _ = shutdown.changed() => return Ok(WebcamSocketExit::Disconnected),
            }
        }
    }

    // Fallback: raw MJPEG byte stream over Unix socket.
    let mut parser = MjpegStreamParser::new();
    for frame in parser.push(&initial[..n]) {
        handle.push_mjpeg_frame(frame);
    }
    feed_mjpeg_reader_with_parser(stream, parser, handle, shutdown)
        .await
        .map(|()| WebcamSocketExit::Disconnected)
}

/// Reads live webcam frames from a Selkies `SKWC` (`SCM_RIGHTS` `memfd` +
/// 1-byte on-demand reader handshake + doorbell) Unix socket or raw MJPEG
/// socket/FIFO/file until shutdown, reconnecting with bounded backoff on EOF
/// and source failures.
pub async fn run_webcam_mjpeg_feeder(
    path: PathBuf,
    handle: UsbRedirWebcamHandle,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = MJPEG_SOURCE_RETRY_INITIAL;
    let mut waiting_logged = false;
    while !*shutdown.borrow() {
        let opened = tokio::select! {
            result = open_webcam_source(&path) => result,
            _ = shutdown.changed() => return,
        };
        match opened {
            Ok(source) => {
                waiting_logged = false;
                info!(source = %path.display(), "usbredir MJPEG webcam source connected");
                let started = Instant::now();
                let res = match source {
                    OpenedWebcamSource::Unix(stream) => {
                        feed_unix_webcam_socket(stream, &handle, &mut shutdown).await
                    }
                    OpenedWebcamSource::File(file) => {
                        feed_mjpeg_reader(file, &handle, &mut shutdown)
                            .await
                            .map(|()| WebcamSocketExit::Disconnected)
                    }
                };
                match res {
                    Ok(WebcamSocketExit::GuestStopped) => {
                        backoff = MJPEG_SOURCE_RETRY_INITIAL;
                        continue;
                    }
                    Ok(WebcamSocketExit::Disconnected) => {}
                    Err(err) => {
                        debug!(source = %path.display(), err = %err, "usbredir MJPEG source disconnected");
                    }
                }
                if *shutdown.borrow() {
                    return;
                }
                if started.elapsed() > Duration::from_secs(10) {
                    backoff = MJPEG_SOURCE_RETRY_INITIAL;
                }
            }
            Err(err) => {
                if !waiting_logged {
                    info!(source = %path.display(), err = %err, "waiting for usbredir MJPEG webcam source");
                    waiting_logged = true;
                }
            }
        }
        tokio::select! {
            () = sleep(backoff) => {}
            _ = shutdown.changed() => return,
        }
        backoff = (backoff * 2).min(MJPEG_SOURCE_RETRY_MAX);
    }
}

/// Wires the configured live webcam source into the virtual UVC webcam.
/// When `ENABLE_WEBCAM=1` on `BACKEND=dbus` and `USBREDIR_WEBCAM_SOURCE` is
/// empty, defaults to `{wayland_runtime_dir}/selkies_webcam0.sock`.
pub fn spawn_webcam_feeder_from_config(
    cfg: &Config,
    runtime: &mut UsbRedirRuntime,
    shutdown: watch::Receiver<bool>,
) {
    let Some(handle) = runtime.webcam.clone() else {
        return;
    };
    let path = if !cfg.usbredir_webcam_source.is_empty() {
        PathBuf::from(&cfg.usbredir_webcam_source)
    } else if cfg.enable_webcam && cfg.backend == Backend::DBus {
        Path::new(&cfg.wayland_runtime_dir).join("selkies_webcam0.sock")
    } else {
        return;
    };
    runtime.tasks.push(tokio::spawn(run_webcam_mjpeg_feeder(
        path, handle, shutdown,
    )));
}

/// Wires the Selkies gamepad feeder (`selkies_event1000.sock`, slot 0) and
/// optional rumble JSON sink (`USBREDIR_RUMBLE_SOCKET`) into `runtime` when a
/// virtual DS4 gamepad is attached.
pub fn spawn_gamepad_and_rumble_feeders_from_config(
    cfg: &Config,
    runtime: &mut UsbRedirRuntime,
    shutdown: watch::Receiver<bool>,
) {
    if !cfg.usbredir_rumble_socket.is_empty()
        && let Some(handle) = runtime.rumble.clone()
    {
        runtime.tasks.push(tokio::spawn(run_rumble_json_sink(
            PathBuf::from(&cfg.usbredir_rumble_socket),
            handle,
            shutdown.clone(),
        )));
    }
    if let Some(g) = runtime.gamepad.clone() {
        if !cfg.enable_gamepad {
            warn!(
                "usbredir gamepad configured but ENABLE_GAMEPAD=0: Selkies will not expose selkies_event1000.sock"
            );
        }
        if cfg.gamepad_slots > 1 {
            warn!(
                slots = cfg.gamepad_slots,
                "usbredir DS4 replaces gamepad slot 0 only; uinput bridges for other slots are disabled"
            );
        }
        let sock = evdev_socket_path(&cfg.wayland_runtime_dir, 0);
        runtime
            .tasks
            .push(tokio::spawn(run_selkies_gamepad_feeder(sock, g, shutdown)));
    }
}

/// Spawns the configured `usbredir` devices plus the Selkies gamepad feeder
/// (slot 0) and optional rumble JSON sink. Returns `Ok(None)` when
/// `USBREDIR_SOCKET` is empty (zero overhead).
pub fn spawn_from_config(
    cfg: &Config,
    shutdown: watch::Receiver<bool>,
) -> Result<Option<UsbRedirRuntime>, String> {
    let mut specs = parse_socket_specs(&cfg.usbredir_socket, cfg.usbredir_device)?;
    if let Some(path) = &cfg.usbredir_input_socket {
        if specs.iter().any(|spec| spec.path == *path) {
            return Err("USBREDIR_INPUT_SOCKET duplicates a USBREDIR_SOCKET path".to_string());
        }
        if specs.iter().any(|spec| spec.device.has_hid_input()) {
            return Err(
                "USBREDIR_INPUT_SOCKET cannot be combined with another keyboard/tablet personality"
                    .to_string(),
            );
        }
        specs.push(UsbRedirSpec {
            device: UsbRedirDevice::HidComposite,
            path: path.clone(),
        });
    }
    if specs.is_empty() {
        return Ok(None);
    }
    let mut rt = spawn_usbredir_with_profile(&specs, None, &cfg.usbredir_profile, shutdown.clone());
    spawn_gamepad_and_rumble_feeders_from_config(cfg, &mut rt, shutdown);
    for s in &specs {
        info!(socket = %s.path.display(), device = %s.device, "usbredir virtual USB device enabled");
    }
    Ok(Some(rt))
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- helpers -----------------------------------------------------------

    /// Minimal HID report-descriptor walker: returns `(main_tag, report_id, bits)`.
    fn hid_report_bits(desc: &[u8]) -> Vec<(u8, u8, u32)> {
        let mut out: Vec<(u8, u8, u32)> = Vec::new();
        let (mut size, mut count, mut id) = (0u32, 0u32, 0u8);
        let mut i = 0;
        while i < desc.len() {
            let prefix = desc[i];
            let n = match prefix & 0x03 {
                3 => 4,
                s => usize::from(s),
            };
            let mut val = 0u32;
            for k in 0..n {
                val |= u32::from(desc[i + 1 + k]) << (8 * k);
            }
            match prefix & 0xFC {
                0x74 => size = val,
                0x94 => count = val,
                0x84 => id = val as u8,
                tag @ (0x80 | 0x90 | 0xB0) => {
                    match out.iter_mut().find(|(t, r, _)| *t == tag && *r == id) {
                        Some(e) => e.2 += size * count,
                        None => out.push((tag, id, size * count)),
                    }
                }
                _ => {}
            }
            i += 1 + n;
        }
        out
    }

    fn rt_for(kind: UsbRedirDevice) -> (DeviceRuntime, mpsc::Receiver<RumbleState>) {
        let (tx, rx) = mpsc::channel(8);
        let rt = DeviceRuntime {
            model: DeviceModel::for_device(kind),
            gamepad: kind.has_gamepad().then(|| {
                Arc::new(GamepadShared {
                    tx: watch::channel(Ds4State::default()).0,
                    ready: AtomicBool::new(false),
                })
            }),
            mouse: kind
                .has_legacy_mouse()
                .then(|| Arc::new(MouseShared::default())),
            input: kind
                .has_hid_input()
                .then(|| UsbRedirInput::new_for_test(false)),
            webcam: kind.has_webcam().then(|| {
                Arc::new(WebcamShared {
                    tx: watch::channel(None).0,
                    streaming: AtomicBool::new(false),
                    streaming_tx: watch::channel(false).0,
                    resolution: AtomicU32::new(0),
                })
            }),
            rumble: kind.has_gamepad().then(|| {
                Arc::new(RumbleShared {
                    tx: watch::channel(RumbleState::default()).0,
                })
            }),
            rumble_tx: Some(tx),
        };
        (rt, rx)
    }

    const PEER_CAPS: u32 = 0xFE; // QEMU usb-guest: bits 1..=7

    /// Parses every packet in `buf` with the given header format.
    fn parse_all(buf: &[u8], ids64: bool) -> Vec<(u32, u64, Vec<u8>)> {
        let hl = if ids64 { 16 } else { 12 };
        let mut out = Vec::new();
        let mut pos = 0;
        while let Some((t, l, id)) = decode_header(&buf[pos..], ids64) {
            let l = l as usize;
            out.push((t, id, buf[pos + hl..pos + hl + l].to_vec()));
            pos += hl + l;
        }
        assert_eq!(pos, buf.len(), "trailing bytes");
        out
    }

    fn handshake(sess: &mut Session<'_>, now: Instant) {
        sess.wire.buf.clear();
        let mut hello = [0u8; HELLO_PAYLOAD_LEN];
        hello[..9].copy_from_slice(b"qemu 10.1");
        hello[64..].copy_from_slice(&PEER_CAPS.to_le_bytes());
        sess.handle_packet(PKT_HELLO, 0, &hello, now).unwrap();
        sess.wire.buf.clear();
    }

    #[allow(clippy::too_many_arguments)]
    fn control(
        sess: &mut Session<'_>,
        id: u64,
        rt: u8,
        req: u8,
        value: u16,
        index: u16,
        length: u16,
        data: &[u8],
        now: Instant,
    ) -> (u8, Vec<u8>) {
        let mut p = vec![rt & 0x80, req, rt, 0];
        p.extend_from_slice(&value.to_le_bytes());
        p.extend_from_slice(&index.to_le_bytes());
        p.extend_from_slice(&length.to_le_bytes());
        p.extend_from_slice(data);
        sess.handle_packet(PKT_CONTROL_PACKET, id, &p, now).unwrap();
        let pkts = parse_all(&std::mem::take(&mut sess.wire.buf), true);
        assert_eq!(pkts.len(), 1);
        let (t, rid, payload) = &pkts[0];
        assert_eq!((*t, *rid), (PKT_CONTROL_PACKET, id));
        let len = le16(payload, 8) as usize;
        let body = payload[CONTROL_HEADER_LEN..].to_vec();
        if rt & 0x80 != 0 {
            assert_eq!(body.len(), len, "IN data length must equal header length");
        } else {
            assert!(body.is_empty(), "OUT replies carry no data");
        }
        (payload[3], body)
    }

    // -- protocol ----------------------------------------------------------

    #[test]
    fn hello_uses_32bit_header_then_switches_to_64bit_ids_with_xhci_caps() {
        assert_eq!(HOST_CAPS, 0x7E);
        for cap in [
            CAP_EP_INFO_MAX_PACKET_SIZE,
            CAP_64BITS_IDS,
            CAP_32BITS_BULK_LENGTH,
        ] {
            assert_ne!(HOST_CAPS & (1 << cap), 0);
        }
        assert_eq!(HOST_CAPS & (1 << CAP_BULK_STREAMS), 0);

        let hello = encode_hello(USBREDIR_VERSION_STRING, HOST_CAPS);
        assert_eq!(hello.len(), HEADER_LEN_32BIT_IDS + HELLO_PAYLOAD_LEN);
        assert_eq!(
            decode_header(&hello, false),
            Some((PKT_HELLO, HELLO_PAYLOAD_LEN as u32, 0))
        );
        let (ver, caps) = parse_hello(&hello[12..]).unwrap();
        assert!(ver.starts_with("selkies-qemu usbredir-host"));
        assert_eq!(caps, HOST_CAPS);

        // Negotiation: 32-bit until the peer also advertises 64bits_ids.
        assert!(!Negotiated::default().ids64());
        assert!(
            !Negotiated {
                peer_caps: 1 << CAP_FILTER
            }
            .ids64()
        );
        let neg = Negotiated {
            peer_caps: PEER_CAPS,
        };
        assert!(neg.ids64());
        assert_eq!(neg.header_len(), 16);
        assert_eq!(neg.ep_info_len(), 160);
        assert_eq!(neg.device_connect_len(), 10);
        assert_eq!(neg.bulk_header_len(), 10);

        let big_id = 0x1_0000_0002u64;
        let pkt = encode_packet(PKT_RESET, big_id, &[], true);
        assert_eq!(pkt.len(), 16);
        assert_eq!(decode_header(&pkt, true), Some((PKT_RESET, 0, big_id)));
        let pkt32 = encode_packet(PKT_RESET, 7, &[], false);
        assert_eq!(pkt32.len(), 12);
        assert_eq!(decode_header(&pkt32, false), Some((PKT_RESET, 0, 7)));

        // Session: our hello first, then 16-byte-header announcements.
        let (rt, _rx) = rt_for(UsbRedirDevice::Gamepad);
        let now = Instant::now();
        let mut sess = Session::new(&rt, now);
        assert_eq!(sess.wire.buf, hello);
        let mut qhello = [0u8; HELLO_PAYLOAD_LEN];
        qhello[64..].copy_from_slice(&PEER_CAPS.to_le_bytes());
        let mut rbuf = encode_packet(PKT_HELLO, 0, &qhello, false);
        // A 64-bit-id packet coalesced in the same read must parse correctly.
        rbuf.extend(encode_packet(PKT_GET_CONFIGURATION, big_id, &[], true));
        sess.wire.buf.clear();
        drain_packets(&mut sess, &mut rbuf, now).unwrap();
        assert!(rbuf.is_empty());
        let pkts = parse_all(&sess.wire.buf, true);
        let types: Vec<u32> = pkts.iter().map(|p| p.0).collect();
        assert_eq!(
            types,
            vec![
                PKT_INTERFACE_INFO,
                PKT_EP_INFO,
                PKT_DEVICE_CONNECT,
                PKT_CONFIGURATION_STATUS
            ]
        );
        assert_eq!(pkts[0].2.len(), INTERFACE_INFO_LEN);
        assert_eq!(pkts[1].2.len(), EP_INFO_LEN);
        assert_eq!(pkts[2].2.len(), 10);
        assert_eq!(pkts[3].1, big_id);
    }

    #[test]
    fn reset_stops_every_stream_and_restores_usb_state() {
        let (rt, _rx) = rt_for(UsbRedirDevice::All);
        let cam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        session
            .handle_packet(PKT_SET_CONFIGURATION, 1, &[1], now)
            .unwrap();
        session
            .handle_packet(PKT_START_INTERRUPT_RECEIVING, 2, &[0x82], now)
            .unwrap();
        session.wire.buf.clear();
        assert_eq!(
            control(
                &mut session,
                3,
                0x21,
                0x01,
                0x0200,
                3,
                26,
                &UvcProbe::for_frame(2).encode(),
                now,
            )
            .0,
            STATUS_SUCCESS
        );
        assert!(cam.is_streaming());
        session.alt[3] = 1;
        session.hid_idle[1] = 7;
        session.hid_protocol[1] = 0;
        session.rumble_state = RumbleState {
            weak: 1,
            strong: 2,
            led: [3, 4, 5],
            flags: 3,
        };
        let len = 512u32.to_le_bytes();
        let bulk = [0x83, 0, len[0], len[1], 0, 0, 0, 0, len[2], len[3]];
        session
            .handle_packet(PKT_BULK_PACKET, 44, &bulk, now)
            .unwrap();
        assert_eq!(session.pending_bulk.len(), 1);

        session.handle_packet(PKT_RESET, 45, &[], now).unwrap();
        assert_eq!(session.configuration, 0);
        assert_eq!(session.alt, [0; 8]);
        assert_eq!(session.hid_idle, [0; 8]);
        assert_eq!(session.hid_protocol, [1; 8]);
        assert_eq!(session.irq_active, 0);
        assert!(session.pending_bulk.is_empty());
        assert_eq!(session.rumble_state, RumbleState::default());
        assert!(!cam.is_streaming());
        let uvc = session.uvc.as_ref().unwrap();
        assert_eq!(uvc.commit, UvcProbe::for_frame(1));
        assert_eq!(uvc.vc_error, UVC_REQUEST_ERROR_NONE);
        let packets = parse_all(&std::mem::take(&mut session.wire.buf), true);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].0, PKT_BULK_PACKET);
        assert_eq!(packets[0].1, 44);
        assert_eq!(packets[0].2[1], STATUS_CANCELLED);
    }

    #[test]
    fn ep_info_interface_info_and_device_connect_layouts() {
        let m = DeviceModel::for_device(UsbRedirDevice::Gamepad);
        let ep = m.ep_info_payload(EP_INFO_LEN);
        let i_in = ep_to_index(0x84);
        let i_out = ep_to_index(0x03);
        assert_eq!((i_in, i_out), (20, 3));
        assert_eq!(ep[0], EP_TYPE_CONTROL);
        assert_eq!(ep[16], EP_TYPE_CONTROL);
        assert_eq!(ep[i_in], EP_TYPE_INTERRUPT);
        assert_eq!(ep[i_out], EP_TYPE_INTERRUPT);
        assert_eq!(ep[1], EP_TYPE_INVALID);
        assert_eq!(ep[32 + i_in], 5);
        assert_eq!(le16(&ep, 96 + 2 * i_in), 64);
        assert_eq!(le16(&ep, 96), 64);
        assert_eq!(m.ep_info_payload(EP_INFO_LEN_NO_MAX_PKTSZ).len(), 96);

        let intf = m.interface_info_payload();
        assert_eq!(le32(&intf, 0), 1);
        assert_eq!((intf[4], intf[36]), (0, 0x03));

        let conn = m.device_connect_payload(10);
        assert_eq!(conn[0], SPEED_FULL);
        assert_eq!(le16(&conn, 4), DS4_VENDOR_ID);
        assert_eq!(le16(&conn, 6), DS4_PRODUCT_ID);
        assert_eq!(le16(&conn, 8), 0x0100);

        let combo = DeviceModel::for_device(UsbRedirDevice::All);
        assert_eq!(combo.speed, SPEED_HIGH);
        assert_eq!(&combo.device_descriptor[4..7], &[0xEF, 0x02, 0x01]);
        assert_eq!(le32(&combo.interface_info_payload(), 0), 4);
        let cep = combo.ep_info_payload(EP_INFO_LEN);
        assert_eq!(cep[ep_to_index(0x83)], EP_TYPE_BULK);
        assert_eq!(le16(&cep, 96 + 2 * ep_to_index(0x83)), 512);
        assert_eq!(combo.poll_interval(0x81), Duration::from_millis(1));
        assert_eq!(combo.poll_interval(0x82), Duration::from_millis(4));
    }

    #[test]
    fn config_descriptors_are_well_formed_for_every_device() {
        for kind in [
            UsbRedirDevice::Gamepad,
            UsbRedirDevice::Mouse,
            UsbRedirDevice::Webcam,
            UsbRedirDevice::All,
            UsbRedirDevice::Keyboard,
            UsbRedirDevice::Tablet,
            UsbRedirDevice::HidComposite,
        ] {
            let m = DeviceModel::for_device(kind);
            let c = &m.config_descriptor;
            assert_eq!(le16(c, 2) as usize, c.len(), "{kind}");
            assert_eq!(usize::from(c[4]), m.interfaces.len(), "{kind}");
            let mut pos = 0;
            let mut n_ifaces = 0;
            let mut n_eps = 0;
            while pos < c.len() {
                let l = usize::from(c[pos]);
                assert!(l >= 2 && pos + l <= c.len(), "{kind} desc at {pos}");
                match c[pos + 1] {
                    DT_INTERFACE => n_ifaces += 1,
                    DT_ENDPOINT => n_eps += 1,
                    _ => {}
                }
                pos += l;
            }
            assert_eq!(n_ifaces, m.interfaces.len(), "{kind}");
            assert_eq!(n_eps, m.endpoints.len(), "{kind}");
            assert_eq!(m.device_descriptor.len(), 18);
        }
    }

    // -- DS4 ---------------------------------------------------------------

    #[test]
    fn ds4_enumeration_descriptors_and_feature_reports() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Gamepad);
        let now = Instant::now();
        let mut s = Session::new(&rt, now);
        handshake(&mut s, now);

        let (st, dev) = control(&mut s, 1, 0x80, 0x06, 0x0100, 0, 64, &[], now);
        assert_eq!(st, STATUS_SUCCESS);
        assert_eq!(dev.len(), 18);
        assert_eq!(le16(&dev, 8), 0x054C);
        assert_eq!(le16(&dev, 10), 0x09CC);

        let (_, cfg9) = control(&mut s, 2, 0x80, 0x06, 0x0200, 0, 9, &[], now);
        assert_eq!(cfg9.len(), 9);
        let total = le16(&cfg9, 2);
        let (_, cfg) = control(&mut s, 3, 0x80, 0x06, 0x0200, 0, total, &[], now);
        assert_eq!(cfg.len(), usize::from(total));
        // Interface (HID) -> HID descriptor -> EP 0x84 IN / 0x03 OUT.
        assert_eq!(&cfg[9..18], &[9, 4, 0, 0, 2, 3, 0, 0, 0]);
        assert_eq!(&cfg[18..20], &[9, DT_HID]);
        assert_eq!(le16(&cfg, 25) as usize, DS4_REPORT_DESCRIPTOR.len());
        assert_eq!(&cfg[27..34], &[7, 5, 0x84, 3, 64, 0, 5]);
        assert_eq!(&cfg[34..41], &[7, 5, 0x03, 3, 64, 0, 5]);

        let (_, lang) = control(&mut s, 4, 0x80, 0x06, 0x0300, 0, 255, &[], now);
        assert_eq!(lang, vec![4, 3, 0x09, 0x04]);
        let (_, prod) = control(&mut s, 5, 0x80, 0x06, 0x0302, 0x0409, 255, &[], now);
        let text: Vec<u16> = prod[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(String::from_utf16(&text).unwrap(), "Wireless Controller");
        for idx in [1u16, 3] {
            let (st, d) = control(&mut s, 6, 0x80, 0x06, 0x0300 | idx, 0x0409, 255, &[], now);
            assert_eq!(st, STATUS_SUCCESS);
            assert_eq!(usize::from(d[0]), d.len());
        }
        let (st, _) = control(&mut s, 7, 0x80, 0x06, 0x0304, 0x0409, 255, &[], now);
        assert_eq!(st, STATUS_STALL);

        let (_, hid) = control(&mut s, 8, 0x81, 0x06, 0x2200, 0, 1024, &[], now);
        assert_eq!(hid, DS4_REPORT_DESCRIPTOR);
        let (_, hdesc) = control(&mut s, 9, 0x81, 0x06, 0x2100, 0, 9, &[], now);
        assert_eq!(hdesc[1], DT_HID);

        // SET_ADDRESS / SET_IDLE are acknowledged.
        assert_eq!(control(&mut s, 10, 0x00, 0x05, 3, 0, 0, &[], now).0, 0);
        assert_eq!(control(&mut s, 11, 0x21, 0x0A, 0, 0, 0, &[], now).0, 0);

        for (id, len) in [(0x02u8, 37usize), (0xA3, 49), (0x12, 16), (0x81, 7)] {
            let (st, r) = control(
                &mut s,
                12,
                0xA1,
                0x01,
                0x0300 | u16::from(id),
                0,
                64,
                &[],
                now,
            );
            assert_eq!(st, STATUS_SUCCESS);
            assert_eq!((r.len(), r[0]), (len, id), "feature {id:#x}");
        }
        let (_, calib) = control(&mut s, 13, 0xA1, 0x01, 0x0302, 0, 37, &[], now);
        assert_eq!(le16(&calib, 7) as i16, 8800);
        assert_eq!(le16(&calib, 9) as i16, -8800);
        assert_eq!(le16(&calib, 23) as i16, 8192);
        let (_, mac) = control(&mut s, 14, 0xA1, 0x01, 0x0312, 0, 16, &[], now);
        assert_eq!(&mac[1..7], &[0x15, 0x2B, 0x7A, 0x4E, 0x9C, 0x02]);
        let (_, fw) = control(&mut s, 15, 0xA1, 0x01, 0x03A3, 0, 49, &[], now);
        assert_eq!(&fw[1..12], b"Sep 21 2018");
        let (st, _) = control(&mut s, 16, 0xA1, 0x01, 0x0377, 0, 64, &[], now);
        assert_eq!(st, STATUS_STALL);

        // HID report descriptor sizes match the wire reports exactly.
        let bits = hid_report_bits(DS4_REPORT_DESCRIPTOR);
        assert!(bits.contains(&(0x80, 0x01, 63 * 8)));
        assert!(bits.contains(&(0x90, 0x05, 31 * 8)));
        for (id, len) in DS4_FEATURE_REPORTS {
            assert!(
                bits.contains(&(0xB0, *id, (*len as u32 - 1) * 8)),
                "feature {id:#x}"
            );
        }
    }

    #[test]
    fn ds4_input_report_encoding_and_rumble_decoding() {
        let neutral = encode_ds4_input_report(&Ds4State::default());
        assert_eq!(neutral.len(), 64);
        assert_eq!(
            &neutral[..10],
            &[0x01, 128, 128, 128, 128, 0x08, 0, 0, 0, 0]
        );
        assert_eq!(neutral[30], 0x1B);
        assert_eq!(neutral[35], 0x80);

        let st = Ds4State {
            lx: 0,
            ly: 255,
            rx: 10,
            ry: 20,
            l2: 200,
            r2: 7,
            hat: 2,
            buttons: Ds4State::CROSS
                | Ds4State::TRIANGLE
                | Ds4State::L1
                | Ds4State::OPTIONS
                | Ds4State::R3
                | Ds4State::PS
                | Ds4State::TOUCHPAD,
            counter: 0x2A,
            timestamp: 0xBEEF,
        };
        let r = encode_ds4_input_report(&st);
        assert_eq!(&r[1..5], &[0, 255, 10, 20]);
        assert_eq!(r[5], 0x02 | 0x20 | 0x80);
        assert_eq!(r[6], 0x01 | 0x20 | 0x80);
        assert_eq!(r[7], 0x03 | (0x2A << 2));
        assert_eq!((r[8], r[9]), (200, 7));
        assert_eq!(le16(&r, 10), 0xBEEF);

        let mut out = [0u8; 32];
        out[0] = 0x05;
        out[1] = 0x07;
        out[4] = 0x40;
        out[5] = 0xC0;
        out[6..9].copy_from_slice(&[1, 2, 3]);
        assert_eq!(
            decode_ds4_rumble(&out),
            Some(RumbleState {
                weak: 0x40,
                strong: 0xC0,
                led: [1, 2, 3],
                flags: 0x07
            })
        );
        let previous = decode_ds4_rumble(&out).unwrap();
        let mut motors_only = out;
        motors_only[1] = 0x01;
        motors_only[4] = 0x22;
        motors_only[5] = 0x11;
        motors_only[6..9].copy_from_slice(&[9, 9, 9]);
        assert_eq!(
            decode_ds4_rumble_with_previous(&motors_only, previous),
            Some(RumbleState {
                weak: 0x22,
                strong: 0x11,
                led: [1, 2, 3],
                flags: 0x01,
            })
        );
        let mut led_only = out;
        led_only[1] = 0x02;
        led_only[4] = 0x22;
        led_only[5] = 0x11;
        led_only[6..9].copy_from_slice(&[7, 8, 9]);
        assert_eq!(
            decode_ds4_rumble_with_previous(&led_only, previous),
            Some(RumbleState {
                weak: 0x40,
                strong: 0xC0,
                led: [7, 8, 9],
                flags: 0x02,
            })
        );
        let mut none_valid = out;
        none_valid[1] = 0;
        none_valid[4..9].fill(0xFF);
        assert_eq!(
            decode_ds4_rumble_with_previous(&none_valid, previous),
            Some(RumbleState {
                flags: 0,
                ..previous
            })
        );
        assert_eq!(decode_ds4_rumble(&out[..8]), None);
        out[0] = 0x11;
        assert_eq!(decode_ds4_rumble(&out), None);
    }

    #[tokio::test]
    async fn ds4_rumble_watch_flows_from_mock_qemu_with_change_only_deduplication() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Gamepad);
        let handle = UsbRedirRumbleHandle {
            shared: Arc::clone(rt.rumble.as_ref().unwrap()),
        };
        let mut changes = handle.subscribe();
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);

        let mut report = [0u8; 32];
        report[0] = 0x05;
        report[1] = 0x03;
        report[4] = 0x40;
        report[5] = 0xC0;
        report[6..9].copy_from_slice(&[1, 2, 3]);
        let expected = RumbleState {
            weak: 0x40,
            strong: 0xC0,
            led: [1, 2, 3],
            flags: 0x03,
        };
        let mut interrupt = vec![0x03, 0, 32, 0];
        interrupt.extend_from_slice(&report);
        session
            .handle_packet(PKT_INTERRUPT_PACKET, 1, &interrupt, now)
            .unwrap();
        timeout(Duration::from_secs(1), changes.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*changes.borrow_and_update(), expected);

        session
            .handle_packet(PKT_INTERRUPT_PACKET, 2, &interrupt, now)
            .unwrap();
        assert!(
            timeout(Duration::from_millis(20), changes.changed())
                .await
                .is_err(),
            "identical motor/LED values must not notify"
        );

        report[1] = 0x07;
        interrupt[5] = report[1];
        session
            .handle_packet(PKT_INTERRUPT_PACKET, 3, &interrupt, now)
            .unwrap();
        assert!(
            timeout(Duration::from_millis(20), changes.changed())
                .await
                .is_err(),
            "flag-only changes must not duplicate JSON updates"
        );

        report[4] = 0x22;
        report[5] = 0x11;
        report[6..9].copy_from_slice(&[9, 8, 7]);
        session.wire.buf.clear();
        let (status, _) = control(&mut session, 4, 0x21, 0x09, 0x0205, 0, 32, &report, now);
        assert_eq!(status, STATUS_SUCCESS);
        timeout(Duration::from_secs(1), changes.changed())
            .await
            .unwrap()
            .unwrap();
        let expected = RumbleState {
            weak: 0x22,
            strong: 0x11,
            led: [9, 8, 7],
            flags: 0x07,
        };
        assert_eq!(*changes.borrow_and_update(), expected);
        assert_eq!(handle.state(), expected);
    }

    #[test]
    fn ds4_set_report_preserves_masked_fields_and_stalls_malformed_payloads() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Gamepad);
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        let shared = rt.rumble.as_ref().unwrap();
        let mut report = [0u8; 32];
        report[0] = 0x05;
        report[1] = 0x03;
        report[4] = 0x40;
        report[5] = 0xC0;
        report[6..9].copy_from_slice(&[1, 2, 3]);
        assert_eq!(
            control(&mut session, 1, 0x21, 0x09, 0x0205, 0, 32, &report, now).0,
            STATUS_SUCCESS
        );

        report[1] = 0x01;
        report[4] = 0x22;
        report[5] = 0x11;
        report[6..9].copy_from_slice(&[9, 9, 9]);
        assert_eq!(
            control(&mut session, 2, 0x21, 0x09, 0x0205, 0, 32, &report, now).0,
            STATUS_SUCCESS
        );
        assert_eq!(
            *shared.tx.borrow(),
            RumbleState {
                weak: 0x22,
                strong: 0x11,
                led: [1, 2, 3],
                flags: 0x01,
            }
        );

        report[1] = 0x02;
        report[4] = 0xFF;
        report[5] = 0xFF;
        report[6..9].copy_from_slice(&[7, 8, 9]);
        assert_eq!(
            control(&mut session, 3, 0x21, 0x09, 0x0205, 0, 32, &report, now).0,
            STATUS_SUCCESS
        );
        assert_eq!(
            *shared.tx.borrow(),
            RumbleState {
                weak: 0x22,
                strong: 0x11,
                led: [7, 8, 9],
                flags: 0x02,
            }
        );

        assert_eq!(
            control(&mut session, 4, 0x21, 0x09, 0x0205, 0, 8, &report[..8], now,).0,
            STATUS_STALL
        );
        report[0] = 0x11;
        assert_eq!(
            control(&mut session, 5, 0x21, 0x09, 0x0205, 0, 32, &report, now).0,
            STATUS_STALL
        );
        assert_eq!(
            control(&mut session, 6, 0x21, 0x09, 0x0204, 0, 0, &[], now).0,
            STATUS_SUCCESS,
            "legacy non-rumble DS4 SET_REPORT behavior must remain unchanged"
        );
        assert_eq!(shared.tx.borrow().led, [7, 8, 9]);
    }

    #[tokio::test]
    async fn rumble_json_sink_emits_compact_updates_over_unix_socket() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Gamepad);
        let handle = UsbRedirRumbleHandle {
            shared: Arc::clone(rt.rumble.as_ref().unwrap()),
        };
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let (_sd_tx, mut sd_rx) = watch::channel(false);
        let sink_handle = handle.clone();
        let task =
            tokio::spawn(
                async move { run_rumble_sink_session(stream, sink_handle, &mut sd_rx).await },
            );
        let state = RumbleState {
            weak: 3,
            strong: 200,
            led: [10, 20, 30],
            flags: 3,
        };
        tokio::task::yield_now().await;
        handle.shared.publish(state);
        let expected = b"{\"weak\":3,\"strong\":200,\"led_r\":10,\"led_g\":20,\"led_b\":30}\n";
        let mut received = vec![0u8; expected.len()];
        timeout(Duration::from_secs(1), peer.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, expected);
        drop(peer);
        handle.shared.publish(RumbleState { weak: 4, ..state });
        assert!(timeout(Duration::from_secs(1), task).await.is_ok());
    }

    #[test]
    fn evdev_xbox_layout_translates_to_ds4_state() {
        let mut tr = EvdevDs4Translator::default();
        assert_eq!(tr.apply(EV_SYN, SYN_REPORT, 0), Some(Ds4State::default()));
        tr.apply(EV_KEY, BTN_A, 1);
        tr.apply(EV_KEY, BTN_Y, 1);
        tr.apply(EV_KEY, BTN_START, 1);
        tr.apply(EV_ABS, ABS_X, -32767);
        tr.apply(EV_ABS, ABS_Y, 32767);
        tr.apply(EV_ABS, ABS_RX, 0);
        tr.apply(EV_ABS, ABS_Z, 32767);
        tr.apply(EV_ABS, ABS_RZ, -32767);
        tr.apply(EV_ABS, ABS_HAT0X, 1);
        tr.apply(EV_ABS, ABS_HAT0Y, -1);
        let st = tr.apply(EV_SYN, SYN_REPORT, 0).unwrap();
        assert_eq!((st.lx, st.ly, st.rx, st.ry), (0, 255, 128, 128));
        assert_eq!((st.l2, st.r2), (255, 0));
        assert_eq!(st.hat, 1);
        assert_eq!(
            st.buttons,
            Ds4State::CROSS | Ds4State::TRIANGLE | Ds4State::OPTIONS | Ds4State::L2
        );
        tr.apply(EV_KEY, BTN_A, 0);
        tr.apply(EV_ABS, ABS_HAT0X, 0);
        tr.apply(EV_ABS, ABS_HAT0Y, 0);
        let st = tr.apply(EV_SYN, SYN_REPORT, 0).unwrap();
        assert_eq!(st.hat, 8);
        assert_eq!(st.buttons & Ds4State::CROSS, 0);
    }

    // -- Mouse -------------------------------------------------------------

    #[test]
    fn mouse_descriptor_and_coalesced_16bit_reports() {
        let bits = hid_report_bits(MOUSE_REPORT_DESCRIPTOR);
        assert_eq!(bits, vec![(0x80, 0, (MOUSE_REPORT_LEN * 8) as u32)]);
        let m = DeviceModel::for_device(UsbRedirDevice::Mouse);
        assert_eq!(
            (m.vendor_id(), m.product_id()),
            (DEFAULT_HID_VENDOR_ID, DEFAULT_MOUSE_PRODUCT_ID)
        );
        assert_eq!(m.endpoints[0].max_packet_size, 8);

        assert_eq!(
            encode_mouse_report(0x1F, -2, 300, -1, 1),
            [0x1F, 0xFE, 0xFF, 0x2C, 0x01, 0xFF, 0x01]
        );

        let (rt, _rx) = rt_for(UsbRedirDevice::Mouse);
        let h = UsbRedirMouseHandle {
            shared: Arc::clone(rt.mouse.as_ref().unwrap()),
        };
        assert!(!h.send_delta(1, 1), "not ready before interrupt receiving");

        let t0 = Instant::now();
        let mut s = Session::new(&rt, t0);
        handshake(&mut s, t0);
        let (st, desc) = control(&mut s, 1, 0x81, 0x06, 0x2200, 0, 512, &[], t0);
        assert_eq!(
            (st, desc.as_slice()),
            (STATUS_SUCCESS, MOUSE_REPORT_DESCRIPTOR)
        );
        s.handle_packet(PKT_START_INTERRUPT_RECEIVING, 0, &[0x81], t0)
            .unwrap();
        let p = parse_all(&std::mem::take(&mut s.wire.buf), true);
        assert_eq!(p[0].0, PKT_INTERRUPT_RECEIVING_STATUS);
        assert_eq!(p[0].2, vec![STATUS_SUCCESS, 0x81]);
        assert!(h.is_ready());

        assert!(h.send_delta(100, -50));
        assert!(h.send_delta(40_000, 0));
        assert!(h.send_button(0x01));
        assert!(h.send_wheel(2, -1));
        assert_eq!(s.service(t0), Some(t0 + Duration::from_millis(1)));
        let p = parse_all(&std::mem::take(&mut s.wire.buf), true);
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].0, PKT_INTERRUPT_PACKET);
        assert_eq!(&p[0].2[..4], &[0x81, STATUS_SUCCESS, 7, 0]);
        assert_eq!(&p[0].2[4..], &encode_mouse_report(0x01, 32767, -50, 2, -1));

        // Rate-limited to the 1 ms poll interval, then the overflow follows.
        assert_eq!(
            s.service(t0 + Duration::from_micros(500)),
            Some(t0 + Duration::from_millis(1))
        );
        assert!(s.wire.buf.is_empty());
        assert_eq!(s.service(t0 + Duration::from_millis(1)), None);
        let p = parse_all(&std::mem::take(&mut s.wire.buf), true);
        assert_eq!(&p[0].2[4..], &encode_mouse_report(0x01, 7333, 0, 0, 0));

        // Boot protocol produces 3-byte reports.
        assert_eq!(control(&mut s, 2, 0x21, 0x0B, 0, 0, 0, &[], t0).0, 0);
        assert!(h.send_delta(-300, 5));
        s.service(t0 + Duration::from_millis(3));
        let p = parse_all(&std::mem::take(&mut s.wire.buf), true);
        assert_eq!(&p[0].2[4..], &[0x01, (-127i8) as u8, 5]);

        s.handle_packet(PKT_STOP_INTERRUPT_RECEIVING, 0, &[0x81], t0)
            .unwrap();
        assert!(!h.is_ready());
        assert!(!h.send_delta(1, 1));
    }

    // -- Composite keyboard / tablet ---------------------------------------

    #[test]
    fn keyboard_and_tablet_descriptors_are_byte_aligned() {
        assert_eq!(KEYBOARD_REPORT_DESCRIPTOR.len(), 63);
        assert_eq!(
            hid_report_bits(KEYBOARD_REPORT_DESCRIPTOR),
            vec![(0x80, 0, 64), (0x90, 0, 8)]
        );
        assert_eq!(
            hid_report_bits(TABLET_REPORT_DESCRIPTOR),
            vec![(0x80, 0, (TABLET_REPORT_LEN * 8) as u32)]
        );

        for (kind, protocol) in [
            (UsbRedirDevice::Keyboard, 0x01),
            (UsbRedirDevice::Tablet, 0x00),
        ] {
            let model = DeviceModel::for_device(kind);
            assert_eq!(model.interfaces[0].class, 0x03);
            assert_eq!(model.interfaces[0].protocol, protocol);
            assert_eq!(model.endpoints[0].max_packet_size, 8);
            assert_eq!(model.endpoints[0].interval, 1);
        }

        let model = DeviceModel::for_device(UsbRedirDevice::HidComposite);
        assert_eq!(model.speed, SPEED_HIGH);
        assert_eq!(model.vendor_id(), DEFAULT_HID_VENDOR_ID);
        assert_eq!(model.product_id(), DEFAULT_HID_COMPOSITE_PRODUCT_ID);
        assert_eq!(model.strings[0], "Dell");
        assert_eq!(model.strings[1], "Dell USB Input Device");
        assert_eq!(model.device_descriptor[16], 0);
        assert_eq!(
            model
                .interfaces
                .iter()
                .map(|i| (i.number, i.class, i.subclass, i.protocol))
                .collect::<Vec<_>>(),
            vec![(0, 3, 1, 1), (1, 3, 0, 0), (2, 3, 1, 2)]
        );
        assert_eq!(
            model
                .endpoints
                .iter()
                .map(|e| (e.address, e.interface, e.interval, e.max_packet_size))
                .collect::<Vec<_>>(),
            vec![(0x81, 0, 4, 8), (0x82, 1, 4, 8), (0x83, 2, 4, 8)]
        );
        for ep in [0x81, 0x82, 0x83] {
            assert_eq!(model.poll_interval(ep), Duration::from_millis(1));
        }
    }

    #[test]
    fn evdev_hid_usage_table_covers_all_requested_key_families() {
        let letters = [
            (30, 0x04),
            (48, 0x05),
            (46, 0x06),
            (32, 0x07),
            (18, 0x08),
            (33, 0x09),
            (34, 0x0A),
            (35, 0x0B),
            (23, 0x0C),
            (36, 0x0D),
            (37, 0x0E),
            (38, 0x0F),
            (50, 0x10),
            (49, 0x11),
            (24, 0x12),
            (25, 0x13),
            (16, 0x14),
            (19, 0x15),
            (31, 0x16),
            (20, 0x17),
            (22, 0x18),
            (47, 0x19),
            (17, 0x1A),
            (45, 0x1B),
            (21, 0x1C),
            (44, 0x1D),
        ];
        let digits = [
            (2, 0x1E),
            (3, 0x1F),
            (4, 0x20),
            (5, 0x21),
            (6, 0x22),
            (7, 0x23),
            (8, 0x24),
            (9, 0x25),
            (10, 0x26),
            (11, 0x27),
        ];
        let punctuation_and_controls = [
            (12, 0x2D),
            (13, 0x2E),
            (26, 0x2F),
            (27, 0x30),
            (43, 0x31),
            (39, 0x33),
            (40, 0x34),
            (41, 0x35),
            (51, 0x36),
            (52, 0x37),
            (53, 0x38),
            (28, 0x28),
            (1, 0x29),
            (14, 0x2A),
            (15, 0x2B),
            (57, 0x2C),
            (58, 0x39),
            (69, 0x53),
            (70, 0x47),
            (99, 0x46),
            (210, 0x46),
            (119, 0x48),
            (110, 0x49),
            (102, 0x4A),
            (104, 0x4B),
            (111, 0x4C),
            (107, 0x4D),
            (109, 0x4E),
            (106, 0x4F),
            (105, 0x50),
            (108, 0x51),
            (103, 0x52),
            (86, 0x64),
            (89, 0x87),
            (124, 0x89),
            (127, 0x65),
            (139, 0x65),
        ];
        let modifiers = [
            (29, 0xE0),
            (42, 0xE1),
            (56, 0xE2),
            (125, 0xE3),
            (97, 0xE4),
            (54, 0xE5),
            (100, 0xE6),
            (126, 0xE7),
        ];
        let numpad = [
            (82, 0x62),
            (79, 0x59),
            (80, 0x5A),
            (81, 0x5B),
            (75, 0x5C),
            (76, 0x5D),
            (77, 0x5E),
            (71, 0x5F),
            (72, 0x60),
            (73, 0x61),
            (83, 0x63),
            (96, 0x58),
            (78, 0x57),
            (74, 0x56),
            (55, 0x55),
            (98, 0x54),
            (117, 0x67),
            (121, 0x85),
        ];
        for (code, usage) in letters
            .into_iter()
            .chain(digits)
            .chain(punctuation_and_controls)
            .chain(modifiers)
            .chain(numpad)
        {
            assert_eq!(evdev_to_hid_usage(code), Some(usage), "evdev {code}");
        }
        for (code, usage) in (59..=68)
            .zip(0x3A..=0x43)
            .chain([(87, 0x44), (88, 0x45)])
            .chain((183..=194).zip(0x68..=0x73))
        {
            assert_eq!(evdev_to_hid_usage(code), Some(usage), "evdev {code}");
        }
        assert_eq!(evdev_to_hid_usage(0), None);
        assert_eq!(evdev_to_hid_usage(999), None);
    }

    #[test]
    fn keyboard_cmd_c_rollover_recovery_release_all_and_queue_bounds() {
        let mut state = KeyboardState::default();
        for (evdev, down) in [(125, true), (46, true), (46, false), (125, false)] {
            let usage = evdev_to_hid_usage(evdev).unwrap();
            assert!(state.key_usage(usage, down));
        }
        assert_eq!(
            state.queue.drain(..).collect::<Vec<_>>(),
            vec![
                [0x08, 0, 0, 0, 0, 0, 0, 0],
                [0x08, 0, 0x06, 0, 0, 0, 0, 0],
                [0x08, 0, 0, 0, 0, 0, 0, 0],
                [0, 0, 0, 0, 0, 0, 0, 0],
            ]
        );

        for code in [30, 31, 32, 33, 36, 37] {
            state.key_usage(evdev_to_hid_usage(code).unwrap(), true);
        }
        state.queue.clear();
        state.key_usage(evdev_to_hid_usage(38).unwrap(), true);
        assert_eq!(state.queue.back().unwrap(), &[0, 0, 1, 1, 1, 1, 1, 1]);
        state.key_usage(evdev_to_hid_usage(38).unwrap(), false);
        assert_eq!(
            state.queue.back().unwrap(),
            &[0, 0, 0x04, 0x16, 0x07, 0x09, 0x0D, 0x0E]
        );
        assert!(!state.key_usage(0x04, true), "duplicate press is ignored");
        assert!(!state.key_usage(0x1D, false), "non-held release is ignored");
        assert!(state.release_all());
        assert_eq!(state.queue.back().unwrap(), &[0; 8]);
        assert!(!state.release_all());

        state.queue.clear();
        for _ in 0..KEYBOARD_QUEUE_CAPACITY + 20 {
            state.key_usage(0x04, true);
            state.key_usage(0x04, false);
        }
        assert_eq!(state.queue.len(), KEYBOARD_QUEUE_CAPACITY);
    }

    #[test]
    fn keyboard_hid_class_requests_cover_leds_idle_and_protocol() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Keyboard);
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        assert_eq!(
            control(&mut session, 1, 0xA1, 0x03, 0, 0, 1, &[], now),
            (STATUS_SUCCESS, vec![1])
        );
        assert_eq!(
            control(&mut session, 2, 0x21, 0x0B, 0, 0, 0, &[], now).0,
            STATUS_SUCCESS
        );
        assert_eq!(
            control(&mut session, 3, 0xA1, 0x03, 0, 0, 1, &[], now),
            (STATUS_SUCCESS, vec![0])
        );
        assert_eq!(
            control(&mut session, 4, 0x21, 0x0A, 0x0700, 0, 0, &[], now).0,
            STATUS_SUCCESS
        );
        assert_eq!(
            control(&mut session, 5, 0xA1, 0x02, 0, 0, 1, &[], now),
            (STATUS_SUCCESS, vec![7])
        );
        assert_eq!(
            control(&mut session, 6, 0x21, 0x09, 0x0200, 0, 1, &[0x3F], now).0,
            STATUS_SUCCESS
        );
        assert_eq!(
            rt.input
                .as_ref()
                .unwrap()
                .shared
                .keyboard
                .lock()
                .unwrap()
                .leds,
            0x1F
        );
        assert_eq!(
            control(&mut session, 7, 0xA1, 0x01, 0x0200, 0, 1, &[], now),
            (STATUS_SUCCESS, vec![0x1F])
        );
        assert_eq!(
            control(&mut session, 8, 0xA1, 0x01, 0x0100, 0, 8, &[], now).1,
            vec![0; 8]
        );
    }

    #[test]
    fn tablet_coalesces_motion_accumulates_wheel_and_preserves_click_pairs() {
        let mut state = TabletState::default();
        state.abs(u16::MAX, u16::MAX);
        state.abs(123, 456);
        assert_eq!(
            state.take_report().unwrap(),
            encode_tablet_report(0, 123, 456, 0, 0)
        );
        assert_eq!(
            encode_tablet_report(0, u16::MAX, u16::MAX, 0, 0)[1..5],
            [0xFF, 0x7F, 0xFF, 0x7F]
        );

        state.wheel(120, -120);
        state.wheel(30, -30);
        let first = state.take_report().unwrap();
        assert_eq!((first[5] as i8, first[6] as i8), (127, -127));
        let second = state.take_report().unwrap();
        assert_eq!((second[5] as i8, second[6] as i8), (23, -23));
        assert!(state.take_report().is_none());

        for _ in 0..100 {
            state.abs(1000, 2000);
            assert!(state.button(0, true));
            assert!(state.button(0, false));
        }
        let reports: Vec<_> = std::iter::from_fn(|| state.take_report()).collect();
        assert_eq!(reports.len(), 200);
        for (index, report) in reports.iter().enumerate() {
            assert_eq!(report[0], u8::from(index % 2 == 0));
            assert_eq!(&report[1..5], &[0xE8, 0x03, 0xD0, 0x07]);
        }
        assert!(state.button(0, true));
        assert!(state.release_all());
        assert_eq!(state.take_report().unwrap()[0], 1);
        assert_eq!(state.take_report().unwrap()[0], 0);
        assert!(!state.release_all());
    }

    #[test]
    fn hid_composite_session_ready_and_concurrent_interrupt_delivery() {
        let (rt, _rx) = rt_for(UsbRedirDevice::HidComposite);
        let input = rt.input.as_ref().unwrap();
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        session
            .handle_packet(PKT_SET_CONFIGURATION, 1, &[1], now)
            .unwrap();
        assert!(!input.is_ready());
        session.wire.buf.clear();

        session
            .handle_packet(PKT_START_INTERRUPT_RECEIVING, 2, &[0x81], now)
            .unwrap();
        assert!(input.is_ready());
        session
            .handle_packet(PKT_START_INTERRUPT_RECEIVING, 3, &[0x82], now)
            .unwrap();
        session
            .handle_packet(PKT_START_INTERRUPT_RECEIVING, 4, &[0x83], now)
            .unwrap();
        session.wire.buf.clear();

        input.key_event(46, true);
        input.tablet_abs(32767, 16384);
        input.tablet_button(0, true);
        input.rel_motion(25, -10);
        input.rel_button(0, true);
        session.service(now);
        let packets = parse_all(&std::mem::take(&mut session.wire.buf), true);
        assert_eq!(packets.len(), 3);
        assert_eq!(
            packets.iter().map(|p| p.2[0]).collect::<Vec<_>>(),
            vec![0x81, 0x82, 0x83]
        );
        assert_eq!(&packets[0].2[4..], &[0, 0, 6, 0, 0, 0, 0, 0]);
        assert_eq!(
            &packets[1].2[4..],
            &encode_tablet_report(1, 32767, 16384, 0, 0)
        );
        assert_eq!(&packets[2].2[4..], &encode_mouse_report(1, 0, 0, 0, 0));

        session.handle_packet(PKT_RESET, 5, &[], now).unwrap();
        assert!(!input.is_ready());
        session
            .handle_packet(PKT_SET_CONFIGURATION, 6, &[1], now)
            .unwrap();
        session
            .handle_packet(PKT_START_INTERRUPT_RECEIVING, 7, &[0x82], now)
            .unwrap();
        assert!(input.is_ready());
        session
            .handle_packet(PKT_SET_CONFIGURATION, 8, &[0], now)
            .unwrap();
        assert!(!input.is_ready());

        session
            .handle_packet(PKT_SET_CONFIGURATION, 9, &[1], now)
            .unwrap();
        session
            .handle_packet(PKT_START_INTERRUPT_RECEIVING, 10, &[0x83], now)
            .unwrap();
        assert!(input.is_ready());
        rt.clear_ready();
        assert!(!input.is_ready());
    }

    // -- UVC ---------------------------------------------------------------

    fn mjpeg_test_frame(len: usize, fill: u8) -> Vec<u8> {
        assert!(len >= 4);
        let mut frame = vec![fill; len];
        frame[..2].copy_from_slice(&[0xFF, 0xD8]);
        frame[len - 2..].copy_from_slice(&[0xFF, 0xD9]);
        frame
    }

    #[test]
    fn mjpeg_parser_handles_chunk_boundaries_and_leading_garbage() {
        let first = mjpeg_test_frame(257, 0x11);
        let second = mjpeg_test_frame(1031, 0x22);
        let mut stream = vec![0x00, 0xFF, 0x00, 0x42, 0xFF];
        stream.extend_from_slice(&first);
        stream.extend_from_slice(&[0x55, 0xAA, 0xFF, 0x00]);
        stream.extend_from_slice(&second);

        for step in [1, 2, 3, 5, 7, 31, stream.len()] {
            let mut parser = MjpegStreamParser::new();
            let mut actual = Vec::new();
            for chunk in stream.chunks(step) {
                actual.extend(parser.push(chunk));
            }
            assert_eq!(actual, vec![first.clone(), second.clone()], "step {step}");
        }
    }

    #[test]
    fn mjpeg_parser_rejects_oversized_frames_with_bounded_storage() {
        let valid = mjpeg_test_frame(512, 0x33);
        let mut parser = MjpegStreamParser::new();
        let mut oversized = vec![0xFF, 0xD8];
        oversized.extend(std::iter::repeat_n(0x44, MAX_MJPEG_FRAME_BYTES));
        assert!(parser.push(&oversized).is_empty());
        assert!(parser.buf.capacity() <= MAX_MJPEG_FRAME_BYTES);
        assert!(parser.discarding);

        let mut remainder = vec![0xFF, 0xD9];
        remainder.extend_from_slice(&valid);
        assert_eq!(parser.push(&remainder), vec![valid]);

        let max = mjpeg_test_frame(MAX_MJPEG_FRAME_BYTES, 0x55);
        let mut parser = MjpegStreamParser::new();
        assert_eq!(parser.push(&max), vec![max]);
    }

    #[test]
    fn uvc_probe_commit_negotiation_and_bulk_streaming() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let cam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let t0 = Instant::now();
        let mut s = Session::new(&rt, t0);
        handshake(&mut s, t0);

        // Descriptor sanity: IAD + VC header + MJPEG format and frames.
        let m = &rt.model;
        assert_eq!(m.speed, SPEED_HIGH);
        let c = &m.config_descriptor;
        assert_eq!(&c[9..13], &[8, DT_IAD, 0, 2]);
        let find = |sub: u8| {
            let mut pos = 0;
            let mut hits = Vec::new();
            while pos < c.len() {
                if c[pos + 1] == CS_INTERFACE && c[pos + 2] == sub {
                    hits.push(pos);
                }
                pos += usize::from(c[pos]);
            }
            hits
        };
        // VS_FORMAT_MJPEG (0x06; no VC extension unit shares the subtype).
        let formats = find(0x06);
        assert_eq!(formats.len(), 1);
        assert_eq!(c[formats[0] + 5], 0, "MJPEG frames are variable sized");
        let frames = find(0x07);
        assert_eq!(frames.len(), 2);
        assert_eq!(le16(c, frames[0] + 5), 640);
        assert_eq!(le16(c, frames[1] + 7), 720);

        // GET_DEF / GET_MAX / GET_LEN / GET_INFO on VS_PROBE_CONTROL.
        let (_, def) = control(&mut s, 1, 0xA1, 0x87, 0x0100, 1, 26, &[], t0);
        assert_eq!(UvcProbe::decode(&def).frame_index, 1);
        let (_, max) = control(&mut s, 2, 0xA1, 0x83, 0x0100, 1, 26, &[], t0);
        assert_eq!(UvcProbe::decode(&max).frame_index, 2);
        let (_, len) = control(&mut s, 3, 0xA1, 0x85, 0x0100, 1, 2, &[], t0);
        assert_eq!(len, vec![UVC_PROBE_LEN_1_1 as u8, 0]);
        let (_, info) = control(&mut s, 4, 0xA1, 0x86, 0x0200, 1, 1, &[], t0);
        assert_eq!(info, vec![3]);

        // SET_CUR probe with 1280x720 + bogus interval -> clamped.
        let proposal = UvcProbe {
            hint: 1,
            format_index: 1,
            frame_index: 2,
            frame_interval: 1,
            ..UvcProbe::default()
        };
        let (st, _) = control(&mut s, 5, 0x21, 0x01, 0x0100, 1, 26, &proposal.encode(), t0);
        assert_eq!(st, STATUS_SUCCESS);
        let (_, cur) = control(&mut s, 6, 0xA1, 0x81, 0x0100, 1, 26, &[], t0);
        let cur = UvcProbe::decode(&cur);
        assert_eq!(cur.frame_index, 2);
        assert_eq!(cur.frame_interval, UVC_FRAME_INTERVAL);
        assert_eq!(cur.max_video_frame_size, 1280 * 720 * 2);
        assert_eq!(cur.max_payload_transfer_size, UVC_MAX_PAYLOAD_TRANSFER);

        // Bulk IN before commit stays pending (device NAKs).
        let bulk_req = |id: u64, len: u32| {
            let l = len.to_le_bytes();
            (id, vec![0x81, 0, l[0], l[1], 0, 0, 0, 0, l[2], l[3]])
        };
        let (id, p) = bulk_req(100, 16384);
        s.handle_packet(PKT_BULK_PACKET, id, &p, t0).unwrap();
        s.service(t0);
        assert!(s.wire.buf.is_empty());

        // Commit -> streaming. Pushed frame is framed with FID/EOF headers.
        let (st, _) = control(&mut s, 7, 0x21, 0x01, 0x0200, 1, 26, &cur.encode(), t0);
        assert_eq!(st, STATUS_SUCCESS);
        assert!(cam.is_streaming());
        assert_eq!(cam.negotiated_resolution(), Some((1280, 720)));
        let (_, committed) = control(&mut s, 8, 0xA1, 0x81, 0x0200, 1, 26, &[], t0);
        assert_eq!(UvcProbe::decode(&committed).frame_index, 2);

        let frame: Vec<u8> = (0..20_000u32).map(|i| i as u8).collect();
        cam.push_mjpeg_frame(frame.clone());
        for (k, len) in [(101u64, 16384u32), (102, 100)] {
            let (id, p) = bulk_req(k, len);
            s.handle_packet(PKT_BULK_PACKET, id, &p, t0).unwrap();
        }
        let next_due = s.service(t0);
        assert_eq!(
            next_due,
            Some(t0 + Duration::from_nanos(u64::from(UVC_FRAME_INTERVAL) * 100))
        );
        let mut pkts = parse_all(&std::mem::take(&mut s.wire.buf), true);
        assert_eq!(pkts.len(), 2, "request 102 waits for the next 30 fps tick");
        s.service(t0 + Duration::from_millis(34));
        pkts.extend(parse_all(&std::mem::take(&mut s.wire.buf), true));
        assert_eq!(pkts.len(), 3);
        let hdr_len = 10;
        let p0 = &pkts[0].2;
        assert_eq!((pkts[0].0, pkts[0].1), (PKT_BULK_PACKET, 100));
        let len0 = u32::from(le16(p0, 2)) | (u32::from(le16(p0, 8)) << 16);
        assert_eq!(len0 as usize, 16384);
        let pl0 = &p0[hdr_len..];
        assert_eq!(pl0[0], 12);
        assert_eq!(pl0[1] & (UVC_BFH_FID | UVC_BFH_EOF), 0);
        assert_eq!(&pl0[12..], &frame[..16384 - 12]);
        // Second request (16 KiB) gets the final payload with EOF.
        let pl1 = &pkts[1].2[hdr_len..];
        assert_eq!(pkts[1].1, 101);
        assert_eq!(pl1[1] & UVC_BFH_EOF, UVC_BFH_EOF);
        assert_eq!(pl1.len(), 12 + (20_000 - (16384 - 12)));
        assert_eq!(&pl1[12..], &frame[16384 - 12..]);
        // Request 102 (served at the next tick) starts the repeated frame
        // with the FID bit toggled.
        assert_eq!(pkts[2].1, 102);
        assert_eq!(pkts[2].2[hdr_len + 1] & UVC_BFH_FID, UVC_BFH_FID);
        assert_eq!(pkts[2].2.len(), hdr_len + 100);

        // Cancel returns the request with status cancelled.
        let (id, p) = bulk_req(103, 512);
        s.handle_packet(PKT_BULK_PACKET, id, &p, t0).unwrap();
        s.handle_packet(PKT_CANCEL_DATA_PACKET, 103, &[], t0)
            .unwrap();
        let pkts = parse_all(&std::mem::take(&mut s.wire.buf), true);
        assert_eq!(pkts.len(), 1);
        assert_eq!((pkts[0].1, pkts[0].2[1]), (103, STATUS_CANCELLED));

        // CLEAR_FEATURE(ENDPOINT_HALT) stops bulk streaming (releasing on-demand
        // SKWC camera) while keeping `committed == true` so the next bulk read
        // can resume cleanly without a fresh VS_COMMIT.
        assert_eq!(control(&mut s, 9, 0x02, 0x01, 0, 0x81, 0, &[], t0).0, 0);
        assert!(!cam.is_streaming());
        let uvc = s.uvc.as_ref().unwrap();
        assert!(uvc.committed);
        assert!(!uvc.streaming);
        assert!(uvc.chunks.is_empty());
        assert_eq!(uvc.offset, 0);
    }

    #[test]
    fn uvc_error_control_and_strict_set_cur_report_failures() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let cam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);

        let (_, error) = control(&mut session, 1, 0xA1, 0x81, 0x0200, 0, 1, &[], now);
        assert_eq!(error, [UVC_REQUEST_ERROR_NONE]);
        let (_, info) = control(&mut session, 2, 0xA1, 0x86, 0x0200, 0, 1, &[], now);
        assert_eq!(info, [0x01]);

        let probe = UvcProbe::for_frame(1).encode();
        assert_eq!(
            control(
                &mut session,
                3,
                0x21,
                0x01,
                0x0100,
                1,
                25,
                &probe[..25],
                now,
            )
            .0,
            STATUS_STALL
        );
        let (_, error) = control(&mut session, 4, 0xA1, 0x81, 0x0200, 0, 1, &[], now);
        assert_eq!(error, [UVC_REQUEST_ERROR_INVALID_REQUEST]);

        let mut oversized = probe.to_vec();
        oversized.push(0);
        assert_eq!(
            control(&mut session, 5, 0x21, 0x01, 0x0100, 1, 27, &oversized, now).0,
            STATUS_STALL
        );
        for (id, format_index, frame_index) in [(6, 0, 1), (7, 1, 0), (8, 1, 3)] {
            let mut invalid = UvcProbe::for_frame(1);
            invalid.format_index = format_index;
            invalid.frame_index = frame_index;
            assert_eq!(
                control(
                    &mut session,
                    id,
                    0x21,
                    0x01,
                    0x0200,
                    1,
                    26,
                    &invalid.encode(),
                    now,
                )
                .0,
                STATUS_STALL
            );
            let (_, error) = control(&mut session, 20 + id, 0xA1, 0x81, 0x0200, 0, 1, &[], now);
            assert_eq!(error, [UVC_REQUEST_ERROR_OUT_OF_RANGE]);
            assert!(!cam.is_streaming());
        }

        assert_eq!(
            control(&mut session, 30, 0x21, 0x01, 0x0200, 1, 26, &probe, now).0,
            STATUS_SUCCESS
        );
        assert!(cam.is_streaming());
        let (_, error) = control(&mut session, 31, 0xA1, 0x81, 0x0200, 0, 1, &[], now);
        assert_eq!(error, [UVC_REQUEST_ERROR_NONE]);
    }

    fn strip_trailing_com_pad(jpeg: &[u8], expected_original: &[u8]) {
        assert!(jpeg.ends_with(&[0xFF, 0xD9]));
        assert!(jpeg.len() >= expected_original.len());
        let prefix_len = expected_original.len() - 2;
        assert_eq!(&jpeg[..prefix_len], &expected_original[..prefix_len]);
        let mut cursor = prefix_len;
        let eoi = jpeg.len() - 2;
        while cursor < eoi {
            assert_eq!(&jpeg[cursor..cursor + 2], &[0xFF, 0xFE]);
            let seg_len = usize::from(u16::from_be_bytes([jpeg[cursor + 2], jpeg[cursor + 3]]));
            assert!(seg_len >= 2);
            cursor += 2 + seg_len;
        }
        assert_eq!(cursor, eoi);
    }

    #[test]
    fn pad_jpeg_for_uvc_bulk_pads_to_exact_multiple_with_valid_com() {
        let body = UVC_MAX_PAYLOAD_TRANSFER as usize - UVC_PAYLOAD_HEADER_LEN;
        for len in [
            100usize,
            body - 3,
            body - 2,
            body - 1,
            body,
            body + 1,
            20_000,
        ] {
            let orig = mjpeg_test_frame(len, 0x2A);
            let padded = pad_jpeg_for_uvc_bulk(&orig, body);
            assert_eq!(padded.len() % body, 0, "len={len}");
            strip_trailing_com_pad(&padded, &orig);
        }
        // Non-JPEG slices pass through untouched.
        let raw = vec![0x11u8; 500];
        assert_eq!(pad_jpeg_for_uvc_bulk(&raw, body).as_ref(), raw.as_slice());
    }

    #[test]
    fn uvc_1_1_34_byte_and_1_5_48_byte_probe_commit_and_bulk_streaming() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let cam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);

        // GET_LEN reports UVC 1.1 34-byte probe/commit struct.
        let (status, len_bytes) = control(&mut session, 1, 0xA1, 0x85, 0x0100, 1, 2, &[], now);
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(len_bytes, (UVC_PROBE_LEN_1_1 as u16).to_le_bytes());

        // UVC 1.1 34-byte VS_PROBE SET_CUR / GET_CUR (matches macOS Sonoma AppleUSBVideo).
        let probe34 = UvcProbe::for_frame(1).encode_for_len(UVC_PROBE_LEN_1_1);
        assert_eq!(probe34.len(), UVC_PROBE_LEN_1_1);
        assert_eq!(
            control(
                &mut session,
                2,
                0x21,
                0x01,
                0x0100,
                1,
                UVC_PROBE_LEN_1_1 as u16,
                &probe34,
                now,
            )
            .0,
            STATUS_SUCCESS
        );
        let (status, got34) = control(
            &mut session,
            3,
            0xA1,
            0x81,
            0x0100,
            1,
            UVC_PROBE_LEN_1_1 as u16,
            &[],
            now,
        );
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(got34.len(), UVC_PROBE_LEN_1_1);
        assert_eq!(le32(&got34, 26), 48_000_000);
        assert_eq!(got34[30], 0x03);
        assert_eq!(&got34[31..34], &[1, 1, 1]);

        // UVC 1.5 48-byte VS_PROBE SET_CUR / GET_CUR also succeeds and zero-pads trailing bytes.
        let probe48 = UvcProbe::for_frame(2).encode_for_len(UVC_PROBE_LEN_1_5);
        assert_eq!(probe48.len(), UVC_PROBE_LEN_1_5);
        assert_eq!(
            control(
                &mut session,
                4,
                0x21,
                0x01,
                0x0100,
                1,
                UVC_PROBE_LEN_1_5 as u16,
                &probe48,
                now,
            )
            .0,
            STATUS_SUCCESS
        );
        let (status, got48) = control(
            &mut session,
            5,
            0xA1,
            0x81,
            0x0100,
            1,
            UVC_PROBE_LEN_1_5 as u16,
            &[],
            now,
        );
        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(got48.len(), UVC_PROBE_LEN_1_5);
        assert_eq!(UvcProbe::decode(&got48).frame_index, 2);
        assert!(got48[34..].iter().all(|&b| b == 0));

        // 34-byte VS_COMMIT SET_CUR starts streaming and delivers Bulk IN MJPEG.
        let commit34 = UvcProbe::for_frame(1).encode_for_len(UVC_PROBE_LEN_1_1);
        assert_eq!(
            control(
                &mut session,
                6,
                0x21,
                0x01,
                0x0200,
                1,
                UVC_PROBE_LEN_1_1 as u16,
                &commit34,
                now,
            )
            .0,
            STATUS_SUCCESS
        );
        assert!(cam.is_streaming());
        assert_eq!(cam.negotiated_resolution(), Some((640, 480)));
        let frame = mjpeg_test_frame(1024, 0x5A);
        cam.push_mjpeg_frame(frame.clone());

        let len = UVC_MAX_PAYLOAD_TRANSFER.to_le_bytes();
        let bulk = [0x81, 0, len[0], len[1], 0, 0, 0, 0, len[2], len[3]];
        session
            .handle_packet(PKT_BULK_PACKET, 50, &bulk, now)
            .unwrap();
        session.service(now);
        let pkts = parse_all(&std::mem::take(&mut session.wire.buf), true);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].0, PKT_BULK_PACKET);
        let uvc = &pkts[0].2[10..];
        assert_eq!(uvc.len(), UVC_MAX_PAYLOAD_TRANSFER as usize);
        assert_eq!(uvc[0], UVC_PAYLOAD_HEADER_LEN as u8);
        assert_ne!(uvc[1] & UVC_BFH_EOF, 0);
        strip_trailing_com_pad(&uvc[UVC_PAYLOAD_HEADER_LEN..], &frame);
    }

    #[tokio::test]
    async fn mock_qemu_uvc_34_byte_probe_commit_streams_mjpeg() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let qemu_path =
            std::env::temp_dir().join(format!("sq-uvc34-qemu-{}-{nanos}.sock", std::process::id()));
        let qemu_listener = tokio::net::UnixListener::bind(&qemu_path).unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let spec = UsbRedirSpec {
            device: UsbRedirDevice::Webcam,
            path: qemu_path.clone(),
        };
        let rt = spawn_usbredir(&[spec], None, sd_rx);
        let cam = rt.webcam.clone().unwrap();

        let (mut qemu, _) = qemu_listener.accept().await.unwrap();
        let (packet_type, _, _) = read_pkt(&mut qemu, false).await;
        assert_eq!(packet_type, PKT_HELLO);
        let mut hello = [0u8; HELLO_PAYLOAD_LEN];
        hello[..9].copy_from_slice(b"qemu 10.1");
        hello[64..].copy_from_slice(&PEER_CAPS.to_le_bytes());
        qemu.write_all(&encode_packet(PKT_HELLO, 0, &hello, false))
            .await
            .unwrap();
        for expected in [PKT_INTERFACE_INFO, PKT_EP_INFO, PKT_DEVICE_CONNECT] {
            let (packet_type, _, _) = read_pkt(&mut qemu, true).await;
            assert_eq!(packet_type, expected);
        }

        // 34-byte VS_PROBE SET_CUR + GET_CUR + 34-byte VS_COMMIT SET_CUR.
        let probe34 = UvcProbe::for_frame(1).encode_for_len(UVC_PROBE_LEN_1_1);
        let mut set_probe = vec![0x00, 0x01, 0x21, 0, 0x00, 0x01, 1, 0, 34, 0];
        set_probe.extend_from_slice(&probe34);
        qemu.write_all(&encode_packet(PKT_CONTROL_PACKET, 1, &set_probe, true))
            .await
            .unwrap();
        let (t, id, reply) = read_pkt(&mut qemu, true).await;
        assert_eq!((t, id, reply[3]), (PKT_CONTROL_PACKET, 1, STATUS_SUCCESS));

        let get_probe = [0x80, 0x81, 0xA1, 0, 0x00, 0x01, 1, 0, 34, 0];
        qemu.write_all(&encode_packet(PKT_CONTROL_PACKET, 2, &get_probe, true))
            .await
            .unwrap();
        let (t, id, reply) = read_pkt(&mut qemu, true).await;
        assert_eq!((t, id, reply[3]), (PKT_CONTROL_PACKET, 2, STATUS_SUCCESS));
        assert_eq!(reply[10..].len(), UVC_PROBE_LEN_1_1);

        let mut set_commit = vec![0x00, 0x01, 0x21, 0, 0x00, 0x02, 1, 0, 34, 0];
        set_commit.extend_from_slice(&reply[10..]);
        qemu.write_all(&encode_packet(PKT_CONTROL_PACKET, 3, &set_commit, true))
            .await
            .unwrap();
        let (t, id, reply) = read_pkt(&mut qemu, true).await;
        assert_eq!((t, id, reply[3]), (PKT_CONTROL_PACKET, 3, STATUS_SUCCESS));

        let jpeg = mjpeg_test_frame(2048, 0x33);
        cam.push_mjpeg_frame(jpeg.clone());
        let len = UVC_MAX_PAYLOAD_TRANSFER.to_le_bytes();
        let bulk = [0x81, 0, len[0], len[1], 0, 0, 0, 0, len[2], len[3]];
        qemu.write_all(&encode_packet(PKT_BULK_PACKET, 10, &bulk, true))
            .await
            .unwrap();
        let (t, id, payload) = read_pkt(&mut qemu, true).await;
        assert_eq!((t, id), (PKT_BULK_PACKET, 10));
        let uvc = &payload[10..];
        assert_eq!(uvc.len(), UVC_MAX_PAYLOAD_TRANSFER as usize);
        assert_eq!(uvc[0], UVC_PAYLOAD_HEADER_LEN as u8);
        assert_ne!(uvc[1] & UVC_BFH_EOF, 0);
        strip_trailing_com_pad(&uvc[UVC_PAYLOAD_HEADER_LEN..], &jpeg);

        sd_tx.send(true).unwrap();
        let (t, _, _) = read_pkt(&mut qemu, true).await;
        assert_eq!(t, PKT_DEVICE_DISCONNECT);
        qemu.write_all(&encode_packet(PKT_DEVICE_DISCONNECT_ACK, 0, &[], true))
            .await
            .unwrap();
        rt.shutdown(Duration::from_secs(2)).await;
        let _ = std::fs::remove_file(&qemu_path);
    }

    #[test]
    fn pending_bulk_queue_is_bounded_and_overflow_stalls() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        let len = 512u32.to_le_bytes();
        let request = [0x81, 0, len[0], len[1], 0, 0, 0, 0, len[2], len[3]];
        for id in 0..MAX_PENDING_BULK as u64 {
            session
                .handle_packet(PKT_BULK_PACKET, id, &request, now)
                .unwrap();
        }
        assert_eq!(session.pending_bulk.len(), MAX_PENDING_BULK);
        assert!(session.wire.buf.is_empty());
        session
            .handle_packet(PKT_BULK_PACKET, MAX_PENDING_BULK as u64, &request, now)
            .unwrap();
        assert_eq!(session.pending_bulk.len(), MAX_PENDING_BULK);
        let packets = parse_all(&std::mem::take(&mut session.wire.buf), true);
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].1, MAX_PENDING_BULK as u64);
        assert_eq!(packets[0].2[1], STATUS_STALL);
    }

    #[test]
    fn control_and_packet_alt_settings_share_stream_state() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let cam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        let commit = UvcProbe::for_frame(1).encode();
        assert_eq!(
            control(&mut session, 1, 0x21, 0x01, 0x0200, 1, 26, &commit, now).0,
            STATUS_SUCCESS
        );
        assert!(cam.is_streaming());
        assert_eq!(
            control(&mut session, 2, 0x01, 0x0B, 0, 1, 0, &[], now).0,
            STATUS_SUCCESS
        );
        assert!(!cam.is_streaming());
        assert_eq!(session.alt[1], 0);

        assert_eq!(
            control(&mut session, 3, 0x21, 0x01, 0x0200, 1, 26, &commit, now).0,
            STATUS_SUCCESS
        );
        assert!(cam.is_streaming());
        session
            .handle_packet(PKT_SET_ALT_SETTING, 4, &[1, 0], now)
            .unwrap();
        let packets = parse_all(&std::mem::take(&mut session.wire.buf), true);
        assert_eq!(packets[0].2, [STATUS_SUCCESS, 1, 0]);
        assert!(!cam.is_streaming());
        let (_, alt) = control(&mut session, 5, 0x81, 0x0A, 0, 1, 1, &[], now);
        assert_eq!(alt, [0]);

        assert_eq!(
            control(&mut session, 6, 0x01, 0x0B, 1, 1, 0, &[], now).0,
            STATUS_STALL
        );
        session
            .handle_packet(PKT_SET_ALT_SETTING, 7, &[1, 1], now)
            .unwrap();
        let packets = parse_all(&std::mem::take(&mut session.wire.buf), true);
        assert_eq!(packets[0].2, [STATUS_STALL, 1, 0xFF]);
    }

    #[test]
    fn uvc_timestamps_use_100ns_pts_and_125us_sof_units() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let t0 = Instant::now();
        let mut session = Session::new(&rt, t0);
        let uvc = session.uvc.as_mut().unwrap();
        uvc.last_frame = Some(Arc::new(vec![0x42; 128]));
        uvc.load_next_frame(t0 + Duration::from_micros(1_250_000));
        let packet = uvc.chunks.front().unwrap();
        assert_eq!(le32(packet, 2), 12_500_000);
        assert_eq!(le32(packet, 6), 60_000_000);
        assert_eq!(le16(packet, 10), 1_808);
    }

    #[test]
    fn jpeg_dimensions_parse_and_commit_mismatches_are_rejected() {
        for marker in [0xC0, 0xC1, 0xC2] {
            let mut jpeg = placeholder_mjpeg(640, 480);
            let sof = jpeg.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
            jpeg[sof + 1] = marker;
            assert_eq!(parse_jpeg_dimensions(&jpeg), Some((640, 480)));
        }
        assert_eq!(parse_jpeg_dimensions(&mjpeg_test_frame(64, 0x42)), None);
        let mut truncated = placeholder_mjpeg(640, 480);
        let sof = truncated
            .windows(2)
            .position(|w| w == [0xFF, 0xC0])
            .unwrap();
        truncated.truncate(sof + 4);
        assert_eq!(parse_jpeg_dimensions(&truncated), None);

        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let cam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let now = Instant::now();
        let mut session = Session::new(&rt, now);
        handshake(&mut session, now);
        let commit = UvcProbe::for_frame(1).encode();
        assert_eq!(
            control(&mut session, 1, 0x21, 0x01, 0x0200, 1, 26, &commit, now).0,
            STATUS_SUCCESS
        );
        cam.push_mjpeg_frame(placeholder_mjpeg(1280, 720));
        assert!(cam.shared.tx.borrow().is_none());
        cam.push_mjpeg_frame(placeholder_mjpeg(640, 480));
        assert_eq!(
            parse_jpeg_dimensions(cam.shared.tx.borrow().as_ref().unwrap()),
            Some((640, 480))
        );
        let synthetic = mjpeg_test_frame(64, 0x42);
        cam.push_mjpeg_frame(synthetic.clone());
        assert_eq!(cam.shared.tx.borrow().as_deref(), Some(&synthetic));
    }

    #[test]
    fn uvc_payload_framing_toggles_fid_and_sets_eof_on_last_packet() {
        let frame = vec![0xAB; 2500];
        let a = frame_uvc_mjpeg_packets(&frame, false, 1024);
        assert_eq!(a.len(), 3);
        for (i, p) in a.iter().enumerate() {
            assert_eq!(p[0], 12);
            assert_eq!(p[1] & UVC_BFH_EOH, UVC_BFH_EOH);
            assert_eq!(p[1] & UVC_BFH_FID, 0);
            assert_eq!(p[1] & UVC_BFH_EOF != 0, i == 2);
            assert!(p.len() <= 1024);
        }
        let body: Vec<u8> = a.iter().flat_map(|p| p[12..].to_vec()).collect();
        assert_eq!(body, frame);
        let b = frame_uvc_mjpeg_packets(&frame, true, 1024);
        assert!(b.iter().all(|p| p[1] & UVC_BFH_FID != 0));
        let empty = frame_uvc_mjpeg_packets(&[], true, 1024);
        assert_eq!(empty.len(), 1);
        assert_eq!(
            empty[0][1],
            UVC_BFH_EOH | UVC_BFH_PTS | UVC_BFH_SCR | UVC_BFH_FID | UVC_BFH_EOF
        );
    }

    #[test]
    fn placeholder_mjpeg_is_structurally_valid() {
        let j = placeholder_mjpeg(640, 480);
        assert_eq!(&j[..2], &[0xFF, 0xD8]);
        assert_eq!(&j[j.len() - 2..], &[0xFF, 0xD9]);
        let sof = j.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        assert_eq!(u16::from_be_bytes([j[sof + 5], j[sof + 6]]), 480);
        assert_eq!(u16::from_be_bytes([j[sof + 7], j[sof + 8]]), 640);
        let sos = j.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        // 1200 MCUs x 6 blocks x 2 bits = 1800 bytes of entropy data.
        assert_eq!(j.len() - (sos + 14) - 2, 1800);
        assert!(j[sos + 14..j.len() - 2].iter().all(|&b| b != 0xFF));
    }

    #[test]
    fn socket_specs_parse_single_multi_and_reject_duplicates() {
        let one = parse_socket_specs("/run/a.sock", UsbRedirDevice::Mouse).unwrap();
        assert_eq!(
            one,
            vec![UsbRedirSpec {
                device: UsbRedirDevice::Mouse,
                path: PathBuf::from("/run/a.sock")
            }]
        );
        let multi = parse_socket_specs(
            " gamepad=/run/a.sock , mouse=/run/b.sock,webcam=/run/c.sock",
            UsbRedirDevice::Gamepad,
        )
        .unwrap();
        assert_eq!(multi.len(), 3);
        assert_eq!(multi[2].device, UsbRedirDevice::Webcam);
        assert!(
            parse_socket_specs("", UsbRedirDevice::Gamepad)
                .unwrap()
                .is_empty()
        );
        assert!(parse_socket_specs("all=/a,gamepad=/b", UsbRedirDevice::Gamepad).is_err());
        assert!(parse_socket_specs("/a,/a", UsbRedirDevice::Gamepad).is_err());
        assert!(parse_socket_specs("=/a", UsbRedirDevice::Gamepad).is_err());
    }

    // -- async mock-QEMU integration ---------------------------------------

    async fn read_pkt(s: &mut UnixStream, ids64: bool) -> (u32, u64, Vec<u8>) {
        let fut = async {
            let hl = if ids64 { 16 } else { 12 };
            let mut h = vec![0u8; hl];
            s.read_exact(&mut h).await.unwrap();
            let (t, l, id) = decode_header(&h, ids64).unwrap();
            let mut p = vec![0u8; l as usize];
            s.read_exact(&mut p).await.unwrap();
            (t, id, p)
        };
        timeout(Duration::from_secs(5), fut)
            .await
            .expect("timed out waiting for usbredir packet")
    }

    #[tokio::test]
    async fn mock_qemu_full_ds4_handshake_input_rumble_and_shutdown() {
        let dir = std::env::temp_dir();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = dir.join(format!("sq-usbredir-{}-{nanos}.sock", std::process::id()));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let (rumble_tx, mut rumble_rx) = mpsc::channel(8);
        let spec = UsbRedirSpec {
            device: UsbRedirDevice::Gamepad,
            path: path.clone(),
        };
        let rt = spawn_usbredir(&[spec], Some(rumble_tx), sd_rx);
        let pad = rt.gamepad.clone().unwrap();

        let (mut q, _) = timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();

        // 1. hello exchange (12-byte headers).
        let (t, id, p) = read_pkt(&mut q, false).await;
        assert_eq!((t, id, p.len()), (PKT_HELLO, 0, HELLO_PAYLOAD_LEN));
        assert_eq!(parse_hello(&p).unwrap().1, HOST_CAPS);
        let mut qh = [0u8; HELLO_PAYLOAD_LEN];
        qh[..9].copy_from_slice(b"qemu 10.1");
        qh[64..].copy_from_slice(&PEER_CAPS.to_le_bytes());
        q.write_all(&encode_packet(PKT_HELLO, 0, &qh, false))
            .await
            .unwrap();

        // 2. interface_info -> ep_info -> device_connect (16-byte headers).
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, p.len()), (PKT_INTERFACE_INFO, INTERFACE_INFO_LEN));
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, p.len()), (PKT_EP_INFO, EP_INFO_LEN));
        assert_eq!(le16(&p, 96 + 2 * ep_to_index(0x84)), 64);
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!(t, PKT_DEVICE_CONNECT);
        assert_eq!(p[0], SPEED_FULL);
        assert_eq!((le16(&p, 4), le16(&p, 6)), (DS4_VENDOR_ID, DS4_PRODUCT_ID));

        // 3. GET_DESCRIPTOR(Device) with a >32-bit id.
        let big = 0x2_0000_0001u64;
        let mut ctl = vec![0x80, 0x06, 0x80, 0, 0x00, 0x01, 0, 0, 18, 0];
        q.write_all(&encode_packet(PKT_CONTROL_PACKET, big, &ctl, true))
            .await
            .unwrap();
        let (t, id, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, id), (PKT_CONTROL_PACKET, big));
        assert_eq!((p[0], p[3], le16(&p, 8)), (0x80, STATUS_SUCCESS, 18));
        assert_eq!(le16(&p[10..], 8), DS4_VENDOR_ID);

        // 4. set_configuration(1).
        q.write_all(&encode_packet(PKT_SET_CONFIGURATION, 9, &[1], true))
            .await
            .unwrap();
        let (t, id, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, id, p), (PKT_CONFIGURATION_STATUS, 9, vec![0, 1]));

        // 5. start_interrupt_receiving -> status + immediate neutral report.
        q.write_all(&encode_packet(
            PKT_START_INTERRUPT_RECEIVING,
            0,
            &[0x84],
            true,
        ))
        .await
        .unwrap();
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, p), (PKT_INTERRUPT_RECEIVING_STATUS, vec![0, 0x84]));
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!(t, PKT_INTERRUPT_PACKET);
        assert_eq!(&p[..4], &[0x84, STATUS_SUCCESS, 64, 0]);
        assert_eq!(&p[4..10], &[0x01, 128, 128, 128, 128, 0x08]);
        assert!(pad.is_ready());

        // 6. Live input: Cross + L2 analog.
        pad.set_state(Ds4State {
            buttons: Ds4State::CROSS,
            l2: 99,
            ..Ds4State::default()
        });
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!(t, PKT_INTERRUPT_PACKET);
        let report = &p[4..];
        assert_eq!(report[5], 0x08 | 0x20);
        assert_eq!(report[8], 99);
        assert_eq!(report[7] >> 2, 1, "report counter advances");

        // 7. Rumble via interrupt OUT (32-byte report 0x05).
        let mut out = [0u8; 32];
        out[0] = 0x05;
        out[1] = 0x03;
        out[4] = 0x11;
        out[5] = 0xEE;
        out[6..9].copy_from_slice(&[0, 0, 255]);
        let mut ip = vec![0x03, 0, 32, 0];
        ip.extend_from_slice(&out);
        q.write_all(&encode_packet(PKT_INTERRUPT_PACKET, 42, &ip, true))
            .await
            .unwrap();
        let (t, id, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, id, p), (PKT_INTERRUPT_PACKET, 42, vec![0x03, 0, 32, 0]));
        let r = timeout(Duration::from_secs(2), rumble_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((r.weak, r.strong, r.led), (0x11, 0xEE, [0, 0, 255]));

        // Rumble also via HID SET_REPORT(Output 0x05) on EP0.
        ctl = vec![0x00, 0x09, 0x21, 0, 0x05, 0x02, 0, 0, 32, 0];
        out[4] = 0x22;
        ctl.extend_from_slice(&out);
        q.write_all(&encode_packet(PKT_CONTROL_PACKET, 43, &ctl, true))
            .await
            .unwrap();
        let (t, id, p) = read_pkt(&mut q, true).await;
        assert_eq!(
            (t, id, p.len(), le16(&p, 8)),
            (PKT_CONTROL_PACKET, 43, 10, 32)
        );
        let r = timeout(Duration::from_secs(2), rumble_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(r.weak, 0x22);

        // 8. Clean shutdown: device_disconnect -> ack -> task exits.
        sd_tx.send(true).unwrap();
        let (t, _, p) = read_pkt(&mut q, true).await;
        assert_eq!((t, p.len()), (PKT_DEVICE_DISCONNECT, 0));
        q.write_all(&encode_packet(PKT_DEVICE_DISCONNECT_ACK, 0, &[], true))
            .await
            .unwrap();
        let tasks = rt.tasks;
        for t in tasks {
            timeout(Duration::from_secs(5), t).await.unwrap().unwrap();
        }
        assert!(!pad.is_ready());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn live_unix_mjpeg_feed_reaches_mock_qemu_uvc_bulk_in() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir();
        let qemu_path = base.join(format!("sq-uvc-qemu-{}-{nanos}.sock", std::process::id()));
        let source_path = base.join(format!("sq-uvc-source-{}-{nanos}.sock", std::process::id()));
        let qemu_listener = tokio::net::UnixListener::bind(&qemu_path).unwrap();
        let source_listener = tokio::net::UnixListener::bind(&source_path).unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let spec = UsbRedirSpec {
            device: UsbRedirDevice::Webcam,
            path: qemu_path.clone(),
        };
        let mut rt = spawn_usbredir(&[spec], None, sd_rx.clone());
        let cam = rt.webcam.clone().unwrap();
        let mut frame_rx = cam.shared.tx.subscribe();
        rt.tasks.push(tokio::spawn(run_webcam_mjpeg_feeder(
            source_path.clone(),
            cam,
            sd_rx,
        )));

        let ((mut qemu, _), (mut source, _)) =
            tokio::try_join!(qemu_listener.accept(), source_listener.accept()).unwrap();
        let (packet_type, _, _) = read_pkt(&mut qemu, false).await;
        assert_eq!(packet_type, PKT_HELLO);
        let mut hello = [0u8; HELLO_PAYLOAD_LEN];
        hello[..9].copy_from_slice(b"qemu 10.1");
        hello[64..].copy_from_slice(&PEER_CAPS.to_le_bytes());
        qemu.write_all(&encode_packet(PKT_HELLO, 0, &hello, false))
            .await
            .unwrap();
        for expected in [PKT_INTERFACE_INFO, PKT_EP_INFO, PKT_DEVICE_CONNECT] {
            let (packet_type, _, _) = read_pkt(&mut qemu, true).await;
            assert_eq!(packet_type, expected);
        }

        let probe = UvcProbe::for_frame(1);
        let mut commit = vec![0x00, 0x01, 0x21, 0, 0x00, 0x02, 1, 0, 26, 0];
        commit.extend_from_slice(&probe.encode());
        qemu.write_all(&encode_packet(PKT_CONTROL_PACKET, 1, &commit, true))
            .await
            .unwrap();
        let (packet_type, id, reply) = read_pkt(&mut qemu, true).await;
        assert_eq!((packet_type, id, reply[3]), (PKT_CONTROL_PACKET, 1, 0));

        let first = mjpeg_test_frame(20_000, 0x42);
        source.write_all(&[0x00, 0xFF, 0x00, 0x99]).await.unwrap();
        for chunk in first.chunks(997) {
            source.write_all(chunk).await.unwrap();
        }
        timeout(
            Duration::from_secs(5),
            frame_rx.wait_for(|slot| slot.as_deref().map(Vec::as_slice) == Some(first.as_slice())),
        )
        .await
        .expect("timed out waiting for first MJPEG frame")
        .unwrap();
        let bulk_request = |id: u64| {
            let len = 16_384u32.to_le_bytes();
            let payload = [0x81, 0, len[0], len[1], 0, 0, 0, 0, len[2], len[3]];
            encode_packet(PKT_BULK_PACKET, id, &payload, true)
        };
        qemu.write_all(&bulk_request(100)).await.unwrap();
        qemu.write_all(&bulk_request(101)).await.unwrap();
        let (type0, id0, payload0) = read_pkt(&mut qemu, true).await;
        let (type1, id1, payload1) = read_pkt(&mut qemu, true).await;
        assert_eq!((type0, id0), (PKT_BULK_PACKET, 100));
        assert_eq!((type1, id1), (PKT_BULK_PACKET, 101));
        let uvc0 = &payload0[10..];
        let uvc1 = &payload1[10..];
        assert_eq!(uvc0.len(), UVC_MAX_PAYLOAD_TRANSFER as usize);
        assert_eq!(uvc1.len(), UVC_MAX_PAYLOAD_TRANSFER as usize);
        assert_eq!(uvc0[0], UVC_PAYLOAD_HEADER_LEN as u8);
        assert_eq!(uvc0[1] & (UVC_BFH_FID | UVC_BFH_EOF), 0);
        assert_eq!(uvc1[1] & (UVC_BFH_FID | UVC_BFH_EOF), UVC_BFH_EOF);
        let mut assembled = Vec::new();
        assembled.extend_from_slice(&uvc0[UVC_PAYLOAD_HEADER_LEN..]);
        assembled.extend_from_slice(&uvc1[UVC_PAYLOAD_HEADER_LEN..]);
        strip_trailing_com_pad(&assembled, &first);

        let second = mjpeg_test_frame(4096, 0x77);
        for chunk in second.chunks(113) {
            source.write_all(chunk).await.unwrap();
        }
        timeout(
            Duration::from_secs(5),
            frame_rx.wait_for(|slot| slot.as_deref().map(Vec::as_slice) == Some(second.as_slice())),
        )
        .await
        .expect("timed out waiting for second MJPEG frame")
        .unwrap();
        qemu.write_all(&bulk_request(102)).await.unwrap();
        let (packet_type, id, payload) = read_pkt(&mut qemu, true).await;
        assert_eq!((packet_type, id), (PKT_BULK_PACKET, 102));
        let uvc = &payload[10..];
        assert_eq!(uvc.len(), UVC_MAX_PAYLOAD_TRANSFER as usize);
        assert_eq!(
            uvc[1] & (UVC_BFH_FID | UVC_BFH_EOF),
            UVC_BFH_FID | UVC_BFH_EOF
        );
        strip_trailing_com_pad(&uvc[UVC_PAYLOAD_HEADER_LEN..], &second);

        sd_tx.send(true).unwrap();
        let (packet_type, _, _) = read_pkt(&mut qemu, true).await;
        assert_eq!(packet_type, PKT_DEVICE_DISCONNECT);
        qemu.write_all(&encode_packet(PKT_DEVICE_DISCONNECT_ACK, 0, &[], true))
            .await
            .unwrap();
        rt.shutdown(Duration::from_secs(2)).await;
        drop(source);
        let _ = std::fs::remove_file(&qemu_path);
        let _ = std::fs::remove_file(&source_path);
    }

    #[tokio::test]
    async fn mock_qemu_hid_composite_enumerates_and_resets_readiness_on_disconnect() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "sq-hid-composite-{}-{nanos}.sock",
            std::process::id()
        ));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let spec = UsbRedirSpec {
            device: UsbRedirDevice::HidComposite,
            path: path.clone(),
        };
        let rt = spawn_usbredir(&[spec], None, sd_rx);
        let input = rt.input.clone().unwrap();
        let (mut qemu, _) = timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();

        let (packet_type, _, _) = read_pkt(&mut qemu, false).await;
        assert_eq!(packet_type, PKT_HELLO);
        let mut hello = [0u8; HELLO_PAYLOAD_LEN];
        hello[..9].copy_from_slice(b"qemu 10.1");
        hello[64..].copy_from_slice(&PEER_CAPS.to_le_bytes());
        qemu.write_all(&encode_packet(PKT_HELLO, 0, &hello, false))
            .await
            .unwrap();
        let (packet_type, _, payload) = read_pkt(&mut qemu, true).await;
        assert_eq!(packet_type, PKT_INTERFACE_INFO);
        assert_eq!(le32(&payload, 0), 3);
        let (packet_type, _, payload) = read_pkt(&mut qemu, true).await;
        assert_eq!(packet_type, PKT_EP_INFO);
        for (index, ep) in [0x81, 0x82, 0x83].into_iter().enumerate() {
            let slot = ep_to_index(ep);
            assert_eq!(payload[slot], EP_TYPE_INTERRUPT);
            assert_eq!(payload[32 + slot], 4);
            assert_eq!(payload[64 + slot], index as u8);
            assert_eq!(le16(&payload, 96 + 2 * slot), 8);
        }
        let (packet_type, _, payload) = read_pkt(&mut qemu, true).await;
        assert_eq!(packet_type, PKT_DEVICE_CONNECT);
        assert_eq!(payload[0], SPEED_HIGH);
        assert_eq!(le16(&payload, 6), DEFAULT_HID_COMPOSITE_PRODUCT_ID);

        qemu.write_all(&encode_packet(PKT_SET_CONFIGURATION, 1, &[1], true))
            .await
            .unwrap();
        let (packet_type, id, payload) = read_pkt(&mut qemu, true).await;
        assert_eq!(
            (packet_type, id, payload),
            (PKT_CONFIGURATION_STATUS, 1, vec![0, 1])
        );
        assert!(!input.is_ready());
        for (id, ep) in [(2, 0x81), (3, 0x82), (4, 0x83)] {
            qemu.write_all(&encode_packet(
                PKT_START_INTERRUPT_RECEIVING,
                id,
                &[ep],
                true,
            ))
            .await
            .unwrap();
            let (packet_type, rid, payload) = read_pkt(&mut qemu, true).await;
            assert_eq!(packet_type, PKT_INTERRUPT_RECEIVING_STATUS);
            assert_eq!((rid, payload), (id, vec![STATUS_SUCCESS, ep]));
        }
        assert!(input.is_ready());

        input.key_event(46, true);
        input.tablet_abs(32767, 16384);
        input.tablet_button(0, true);
        input.rel_motion(25, -10);
        input.rel_button(0, true);
        let mut reports = Vec::new();
        for _ in 0..3 {
            let (packet_type, _, payload) = read_pkt(&mut qemu, true).await;
            assert_eq!(packet_type, PKT_INTERRUPT_PACKET);
            reports.push(payload);
        }
        assert_eq!(reports[0][0], 0x81);
        assert_eq!(&reports[0][4..], &[0, 0, 6, 0, 0, 0, 0, 0]);
        assert_eq!(reports[1][0], 0x82);
        assert_eq!(
            &reports[1][4..],
            &encode_tablet_report(1, 32767, 16384, 0, 0)
        );
        assert_eq!(reports[2][0], 0x83);
        assert_eq!(&reports[2][4..], &encode_mouse_report(1, 0, 0, 0, 0));

        let mut reset_and_get = encode_packet(PKT_RESET, 10, &[], true);
        reset_and_get.extend(encode_packet(PKT_GET_CONFIGURATION, 11, &[], true));
        qemu.write_all(&reset_and_get).await.unwrap();
        loop {
            let (packet_type, id, payload) = read_pkt(&mut qemu, true).await;
            if packet_type == PKT_CONFIGURATION_STATUS && id == 11 {
                assert_eq!(payload, vec![STATUS_SUCCESS, 0]);
                break;
            }
        }
        assert!(!input.is_ready());

        qemu.write_all(&encode_packet(PKT_SET_CONFIGURATION, 12, &[1], true))
            .await
            .unwrap();
        let (_, _, _) = read_pkt(&mut qemu, true).await;
        qemu.write_all(&encode_packet(
            PKT_START_INTERRUPT_RECEIVING,
            13,
            &[0x82],
            true,
        ))
        .await
        .unwrap();
        let (_, _, _) = read_pkt(&mut qemu, true).await;
        assert!(input.is_ready());
        drop(qemu);
        timeout(Duration::from_secs(5), async {
            while input.is_ready() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("disconnect did not clear composite readiness");

        sd_tx.send(true).unwrap();
        rt.shutdown(Duration::from_secs(2)).await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn reconnects_after_qemu_drops_the_socket() {
        let (mut a, b) = UnixStream::pair().unwrap();
        let (rt, _rx) = rt_for(UsbRedirDevice::Mouse);
        let (_sd_tx, mut sd_rx) = watch::channel(false);
        let task = tokio::spawn(async move { run_session(b, &rt, &mut sd_rx).await });
        let (t, _, _) = read_pkt(&mut a, false).await;
        assert_eq!(t, PKT_HELLO);
        drop(a);
        let res = timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            res.is_err(),
            "peer close must surface as an error to trigger reconnect"
        );
    }

    #[test]
    fn advance_phase_deadline_preserves_grid_and_skips_missed_periods() {
        let t0 = Instant::now();
        let period = Duration::from_millis(1);
        // Late wakeup by 200 us recovers phase instead of drifting.
        assert_eq!(
            advance_phase_deadline(t0, t0 + Duration::from_micros(200), period),
            t0 + period
        );
        // Missed 3 full periods -> snaps to next aligned grid tick (t0 + 4 ms).
        assert_eq!(
            advance_phase_deadline(t0, t0 + Duration::from_micros(3_400), period),
            t0 + Duration::from_millis(4)
        );
    }

    #[test]
    fn default_usb_models_have_zero_selkies_sq_or_1d6b_fingerprints() {
        let all_kinds = [
            UsbRedirDevice::Gamepad,
            UsbRedirDevice::Mouse,
            UsbRedirDevice::Webcam,
            UsbRedirDevice::All,
            UsbRedirDevice::Keyboard,
            UsbRedirDevice::Tablet,
            UsbRedirDevice::HidComposite,
        ];
        for kind in all_kinds {
            let model = DeviceModel::for_device(kind);
            assert_ne!(
                model.vendor_id(),
                0x1D6B,
                "{kind} must not use Linux Foundation 0x1D6B"
            );
            let connect_payload = model.device_connect_payload(10);
            assert_eq!(le16(&connect_payload, 4), model.vendor_id());
            assert_eq!(le16(&connect_payload, 6), model.product_id());
            assert_ne!(le16(&connect_payload, 4), 0x1D6B);

            for (idx, s) in model.strings.iter().enumerate() {
                let lower = s.to_ascii_lowercase();
                assert!(
                    !lower.contains("selkies")
                        && !lower.contains("sq-hid")
                        && !lower.contains("sq-"),
                    "{kind} string[{idx}] leaked branding: {s:?}"
                );
                let desc = model.string_descriptor((idx + 1) as u8).unwrap();
                assert_eq!(desc[1], DT_STRING);
            }
            if model.strings.len() < 3 {
                assert_eq!(model.device_descriptor[16], 0, "{kind} iSerialNumber");
            } else {
                assert_eq!(model.device_descriptor[16], 3, "{kind} iSerialNumber");
                assert_eq!(model.strings[2].len(), 12);
                assert!(model.strings[2].bytes().all(|b| b.is_ascii_hexdigit()));
            }
        }
    }

    #[test]
    fn usb_identity_overrides_and_serial_modes_update_connect_and_descriptors() {
        let mut profile = crate::config::parse_usb_profile_json(
            r#"{
                "vendor_id": "0x046d",
                "product_id": "0xc52b",
                "manufacturer": "Logitech",
                "product": "USB Receiver",
                "serial": ""
            }"#,
        )
        .unwrap();
        let resolved = profile.resolve(UsbRedirDevice::HidComposite);
        let model = DeviceModel::for_device_with_identity(UsbRedirDevice::HidComposite, &resolved);
        assert_eq!(model.vendor_id(), 0x046d);
        assert_eq!(model.product_id(), 0xc52b);
        assert_eq!(model.strings, vec!["Logitech", "USB Receiver"]);
        assert_eq!(model.device_descriptor[16], 0);
        assert!(model.string_descriptor(3).is_none());

        let payload = model.device_connect_payload(10);
        assert_eq!(le16(&payload, 4), 0x046d);
        assert_eq!(le16(&payload, 6), 0xc52b);

        // `USBREDIR_SERIAL=random` generates a 12-hex serial and sets iSerialNumber=3.
        profile.env_override.serial = Some("random".to_string());
        let resolved_rand = profile.resolve(UsbRedirDevice::HidComposite);
        let model_rand =
            DeviceModel::for_device_with_identity(UsbRedirDevice::HidComposite, &resolved_rand);
        assert_eq!(model_rand.device_descriptor[16], 3);
        assert_eq!(model_rand.strings.len(), 3);
        assert_eq!(model_rand.strings[2].len(), 12);
        assert!(model_rand.strings[2].bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(model_rand.string_descriptor(3).is_some());
    }

    #[tokio::test]
    async fn skwc_webcam_feeder_reads_scm_rights_shm_and_doorbell_frames() {
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
        use std::io::IoSlice;
        use std::os::unix::fs::FileExt;

        let dir = std::env::temp_dir().join(format!(
            "selkies-skwc-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let shm_path = dir.join("webcam.shm");
        let shm_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&shm_path)
            .unwrap();
        let slot_size: u32 = 4096;
        let data_offset: u32 = 4096;
        let ctrl_offset: u32 = 128;
        let ctrl_stride: u32 = 64;
        let n_slots: u32 = 2;
        shm_file
            .set_len(u64::from(data_offset + n_slots * slot_size))
            .unwrap();

        let (server_sock, client_sock) = UnixStream::pair().unwrap();

        let mut cfg_bytes = [0u8; SKWC_CONFIG_SIZE];
        cfg_bytes[0..4].copy_from_slice(&SKWC_MAGIC.to_le_bytes());
        cfg_bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        cfg_bytes[8..12].copy_from_slice(&1280u32.to_le_bytes());
        cfg_bytes[12..16].copy_from_slice(&720u32.to_le_bytes());
        cfg_bytes[16..20].copy_from_slice(&0x4750_4A4Du32.to_le_bytes()); // MJPG
        cfg_bytes[20..24].copy_from_slice(&30u32.to_le_bytes());
        cfg_bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
        cfg_bytes[28..32].copy_from_slice(&n_slots.to_le_bytes());
        cfg_bytes[32..36].copy_from_slice(&slot_size.to_le_bytes());
        cfg_bytes[36..40].copy_from_slice(&data_offset.to_le_bytes());
        cfg_bytes[40..44].copy_from_slice(&ctrl_offset.to_le_bytes());
        cfg_bytes[44..48].copy_from_slice(&ctrl_stride.to_le_bytes());

        // Send 64-byte SKWC config + SCM_RIGHTS shm fd.
        {
            let iov = [IoSlice::new(&cfg_bytes)];
            let mut cmsg_space =
                [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
            let mut anc = SendAncillaryBuffer::new(&mut cmsg_space);
            let fds = [shm_file.as_fd()];
            assert!(anc.push(SendAncillaryMessage::ScmRights(&fds)));
            sendmsg(server_sock.as_fd(), &iov, &mut anc, SendFlags::empty()).unwrap();
        }

        let shared = Arc::new(WebcamShared {
            tx: watch::channel(None).0,
            streaming: AtomicBool::new(false),
            streaming_tx: watch::channel(false).0,
            resolution: AtomicU32::new(0),
        });
        let handle = UsbRedirWebcamHandle {
            shared: Arc::clone(&shared),
        };
        let mut rx = shared.tx.subscribe();
        let (sd_tx, mut sd_rx) = watch::channel(false);

        let feeder = tokio::spawn(async move {
            feed_unix_webcam_socket(client_sock, &handle, &mut sd_rx)
                .await
                .unwrap()
        });

        let mut server_sock = server_sock;
        // Connecting alone must NOT send the 1-byte reader handshake while guest is idle.
        let mut handshake = [0u8; 1];
        assert!(
            timeout(
                Duration::from_millis(40),
                server_sock.read_exact(&mut handshake)
            )
            .await
            .is_err(),
            "feeder must not become a reader while guest is not streaming"
        );

        // Guest starts streaming -> feeder sends 1-byte handshake to activate SKWC reader.
        shared.streaming.store(true, Ordering::Release);
        let _ = shared.streaming_tx.send(true);
        timeout(
            Duration::from_secs(2),
            server_sock.read_exact(&mut handshake),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(handshake, [1u8]);

        // Write a valid JPEG frame into slot 1 with even seqlock + header, then ring doorbell.
        let jpeg = placeholder_mjpeg(640, 480);
        let slot: u32 = 1;
        let data_pos = u64::from(data_offset + slot * slot_size);
        let ctrl_pos = u64::from(ctrl_offset + slot * ctrl_stride);
        shm_file.write_all_at(&jpeg, data_pos).unwrap();
        let mut ctrl = [0u8; SKWC_CTRL_MIN_SIZE];
        ctrl[0..4].copy_from_slice(&2u32.to_le_bytes()); // even seq
        ctrl[4..8].copy_from_slice(&(jpeg.len() as u32).to_le_bytes());
        ctrl[8..16].copy_from_slice(&7u64.to_le_bytes()); // frame_seq = 7
        shm_file.write_all_at(&ctrl, ctrl_pos).unwrap();
        shm_file.write_all_at(&slot.to_le_bytes(), 48).unwrap();
        shm_file.write_all_at(&7u64.to_le_bytes(), 56).unwrap();

        server_sock.write_all(&[1u8]).await.unwrap();

        timeout(Duration::from_secs(2), rx.changed())
            .await
            .unwrap()
            .unwrap();
        let got = rx.borrow().clone().expect("expected SKWC JPEG frame");
        assert_eq!(got.as_ref(), jpeg.as_slice());

        // Guest stops streaming -> feeder closes reader socket cleanly with GuestStopped.
        shared.streaming.store(false, Ordering::Release);
        let _ = shared.streaming_tx.send(false);
        let exit = timeout(Duration::from_secs(2), feeder)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(exit, WebcamSocketExit::GuestStopped));
        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uvc_clear_feature_endpoint_halt_stops_streaming_and_bulk_wakes_it() {
        let (rt, _rx) = rt_for(UsbRedirDevice::Webcam);
        let webcam = UsbRedirWebcamHandle {
            shared: Arc::clone(rt.webcam.as_ref().unwrap()),
        };
        let mut streaming_rx = webcam.subscribe_streaming();
        let now = Instant::now();
        let mut sess = Session::new(&rt, now);
        sess.wire.neg = Negotiated {
            peer_caps: HOST_CAPS,
        };
        sess.hello_done = true;
        sess.wire.buf.clear();

        // Commit once, then CLEAR_FEATURE(ENDPOINT_HALT) on EP 0x81 stops
        // streaming and cancels pending bulk; a subsequent BULK_PACKET wakes it.
        let commit_payload = UvcProbe::for_frame(1).encode();
        let (st, _) = control(
            &mut sess,
            40,
            0x21,
            0x01,
            0x0200,
            1,
            commit_payload.len() as u16,
            &commit_payload,
            now,
        );
        assert_eq!(st, STATUS_SUCCESS);
        assert!(webcam.is_streaming());
        assert!(*streaming_rx.borrow_and_update());

        let bulk_hdr = [0x81, 0, 0, 0x40, 0, 0, 0, 0, 0, 0];
        sess.handle_packet(PKT_BULK_PACKET, 41, &bulk_hdr, now)
            .unwrap();
        assert_eq!(sess.pending_bulk.len(), 1);

        // CLEAR_FEATURE(ENDPOINT_HALT) on EP 0x81 stops streaming and cancels pending bulk.
        let clear_halt = [0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x81, 0x00, 0x00, 0x00];
        sess.handle_packet(PKT_CONTROL_PACKET, 42, &clear_halt, now)
            .unwrap();
        assert!(!webcam.is_streaming());
        assert!(!*streaming_rx.borrow_and_update());
        assert!(sess.pending_bulk.is_empty());

        // Subsequent bulk IN transfer after commit wakes on-demand streaming again.
        sess.handle_packet(PKT_BULK_PACKET, 43, &bulk_hdr, now)
            .unwrap();
        assert!(webcam.is_streaming());
        assert!(*streaming_rx.borrow_and_update());
        assert_eq!(sess.pending_bulk.len(), 1);
    }

    #[test]
    fn uvc_1_1_processing_unit_includes_bm_video_standards() {
        let model = DeviceModel::for_device(UsbRedirDevice::Webcam);
        let cfg = &model.config_descriptor;
        // Walk descriptors and verify VC header wTotalLength + 12-byte UVC 1.10 PU.
        let mut off = 0usize;
        let mut vc_header_total = None;
        let mut pu_desc: Option<&[u8]> = None;
        while off < cfg.len() {
            let len = usize::from(cfg[off]);
            assert!(len >= 2 && off + len <= cfg.len());
            let d = &cfg[off..off + len];
            if d[1] == CS_INTERFACE && d[2] == 0x01 && len == 13 {
                assert_eq!([d[3], d[4]], [0x10, 0x01], "expected bcdUVC 1.10");
                vc_header_total = Some(u16::from_le_bytes([d[5], d[6]]));
            } else if d[1] == CS_INTERFACE && d[2] == 0x05 {
                pu_desc = Some(d);
            }
            off += len;
        }
        assert_eq!(vc_header_total, Some(52));
        let pu = pu_desc.expect("missing VC_PROCESSING_UNIT descriptor");
        assert_eq!(
            pu.len(),
            12,
            "UVC 1.10 PU with bControlSize=2 must be 12 bytes"
        );
        assert_eq!(pu[7], 2, "bControlSize");
        assert_eq!(pu[11], 0, "bmVideoStandards");
    }

    #[tokio::test]
    async fn split_hid_per_function_notify_wakes_only_target_function() {
        let input = UsbRedirInput::new_with_readiness_for_test(true, true, false);
        let opt = Some(Arc::clone(&input));

        // Register a tablet waiter BEFORE triggering a keyboard event: the
        // keyboard event must wake ONLY the keyboard waiter, never the tablet.
        let tab_fut = input_notified(&opt, UsbRedirDevice::Tablet);
        tokio::pin!(tab_fut);
        assert!(
            timeout(Duration::from_millis(10), &mut tab_fut)
                .await
                .is_err(),
            "tablet waiter should be pending before any tablet event"
        );

        input.key_event(30, true);
        assert!(
            timeout(Duration::from_millis(10), &mut tab_fut)
                .await
                .is_err(),
            "keyboard event must not wake split tablet waiter"
        );
        assert!(
            timeout(
                Duration::from_millis(50),
                input_notified(&opt, UsbRedirDevice::Keyboard)
            )
            .await
            .is_ok(),
            "keyboard event must wake keyboard waiter"
        );
    }

    #[test]
    fn ds4_mac_is_neutral_locally_administered_unicast() {
        // Bit 0 = 0 (unicast), bit 1 = 1 (locally administered).
        assert_eq!(DS4_MAC[0] & 0x03, 0x02);
        // Must not embed ASCII "SK" or "SQ" brand markers.
        assert!(!DS4_MAC.windows(2).any(|w| w == b"SK" || w == b"SQ"));
    }
}
