#![forbid(unsafe_code)]

//! Pure-Rust X11 root-resize watcher, `GetImage` screenshot capture, and
//! `XTEST` input injection for `BACKEND=rdp` (`RDP_DISPLAY_SERVER=x11`).
//!
//! `selkies-qemu` runs XLibre `Xvfb` with no window manager so there is zero
//! desktop chrome or extra package bloat. When Selkies resizes `Xvfb` via
//! RandR (e.g. browser viewport resize or toggling HiDPI / Pixel Perfect from
//! `1920x1080` to `3236x2016`), unmanaged top-level X11 windows such as
//! `xfreerdp3` stay pinned at their initial `/size:` geometry unless a client
//! issues `ConfigureWindow` to match the new root geometry — which in turn
//! triggers FreeRDP's `+dynamic-resolution` (`MS-RDPEDISP`) resize PDU to
//! Windows.
//!
//! This module speaks minimal X11 core + RANDR 1.2 wire protocol directly over
//! `/tmp/.X11-unix/X<display>` with zero external crate dependencies.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};

use crate::automation::FrameSnapshotHub;
use crate::selkies::{display_unix_socket, sleep_or_shutdown, wait_shutdown};
use crate::types::{ClipboardEvent, InputEvent, TouchKind};
use crate::usbredir::UsbRedirInput;

// X11 core request opcodes.
const OP_CHANGE_WINDOW_ATTRIBUTES: u8 = 2;
const OP_GET_WINDOW_ATTRIBUTES: u8 = 3;
const OP_CONFIGURE_WINDOW: u8 = 12;
const OP_GET_GEOMETRY: u8 = 14;
const OP_QUERY_TREE: u8 = 15;
const OP_SET_INPUT_FOCUS: u8 = 42;
const OP_GET_IMAGE: u8 = 73;
const OP_QUERY_EXTENSION: u8 = 98;
const REVERT_TO_POINTER_ROOT: u8 = 1;
const IMAGE_FORMAT_ZPIXMAP: u8 = 2;
const GET_IMAGE_BAND_ROWS: u16 = 256;

// X11 XTEST minor opcode and core event type codes for `FakeInput`.
const XTEST_OP_FAKE_INPUT: u8 = 2;
const X11_KEY_PRESS: u8 = 2;
const X11_KEY_RELEASE: u8 = 3;
const X11_BUTTON_PRESS: u8 = 4;
const X11_BUTTON_RELEASE: u8 = 5;
const X11_MOTION_NOTIFY: u8 = 6;
const EVDEV_TO_X11_KEYCODE_OFFSET: u32 = 8;

// Linux evdev button codes used by `InputEvent::PointerButton`.
const BTN_LEFT: u32 = 272;
const BTN_RIGHT: u32 = 273;
const BTN_MIDDLE: u32 = 274;
const BTN_SIDE: u32 = 275;
const BTN_EXTRA: u32 = 276;

// X11 RANDR minor opcodes & masks.
const RANDR_OP_QUERY_VERSION: u8 = 0;
const RANDR_OP_SELECT_INPUT: u8 = 4;
const RANDR_SCREEN_CHANGE_NOTIFY_MASK: u16 = 0x0001;

// X11 packet response types & event codes.
const PACKET_ERROR: u8 = 0;
const PACKET_REPLY: u8 = 1;
const EVENT_DESTROY_NOTIFY: u8 = 17;
const EVENT_UNMAP_NOTIFY: u8 = 18;
const EVENT_MAP_NOTIFY: u8 = 19;
const EVENT_CONFIGURE_NOTIFY: u8 = 22;
const EVENT_GENERIC: u8 = 35;

// ChangeWindowAttributes / ConfigureWindow bitmasks.
const CW_EVENT_MASK: u32 = 0x0000_0800;
const EVENT_MASK_STRUCTURE_NOTIFY: u32 = 0x0002_0000;
const EVENT_MASK_SUBSTRUCTURE_NOTIFY: u32 = 0x0008_0000;
const CONFIGURE_MASK_XYWH: u16 = 0x0001 | 0x0002 | 0x0004 | 0x0008;

// GetWindowAttributes constants.
const WINDOW_CLASS_INPUT_ONLY: u16 = 2;
const MAP_STATE_UNMAPPED: u8 = 0;

// Upper bound for additional reply/event payload words (4 MiB) to guard against
// malformed frames on the Unix socket.
const MAX_EXTRA_WORDS: u32 = 1_048_576;

/// Parsed root window & initial screen geometry from an X11 setup reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SetupInfo {
    pub(crate) root: u32,
    pub(crate) width: u16,
    pub(crate) height: u16,
}

/// Parsed `QueryExtension` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExtensionInfo {
    pub(crate) present: bool,
    pub(crate) major_opcode: u8,
    pub(crate) first_event: u8,
}

/// Relevant fields from a `GetWindowAttributes` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowAttrs {
    pub(crate) class: u16,
    pub(crate) map_state: u8,
    pub(crate) override_redirect: bool,
}

impl WindowAttrs {
    /// Returns `true` when the window is a normal mapped `InputOutput`
    /// top-level window that should track the Xvfb root geometry.
    pub(crate) fn is_resizable_toplevel(self) -> bool {
        !self.override_redirect
            && self.class != WINDOW_CLASS_INPUT_ONLY
            && self.map_state != MAP_STATE_UNMAPPED
    }
}

/// Decoded X11 events relevant to root/top-level geometry tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum X11Event {
    MapNotify {
        window: u32,
        override_redirect: bool,
    },
    UnmapNotify {
        window: u32,
    },
    DestroyNotify {
        window: u32,
    },
    ConfigureNotify {
        window: u32,
        width: u16,
        height: u16,
    },
    RandrScreenChange {
        root: u32,
        width: u16,
        height: u16,
    },
    Other(u8),
}

enum Packet {
    Error {
        code: u8,
        seq: u16,
        resource: u32,
        minor: u16,
        major: u8,
    },
    Reply {
        seq: u16,
        header: [u8; 32],
        extra: Vec<u8>,
    },
    Event([u8; 32]),
}

enum ReplyOutcome {
    Reply { header: [u8; 32], extra: Vec<u8> },
    Error { code: u8, resource: u32 },
}

fn pad4(n: usize) -> usize {
    (n + 3) & !3
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// Encodes a little-endian X11R11.0 zero-auth connection setup request.
pub(crate) fn encode_setup_request() -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0] = b'l';
    buf[2..4].copy_from_slice(&11u16.to_le_bytes());
    buf[4..6].copy_from_slice(&0u16.to_le_bytes());
    buf
}

/// Parses the X11 connection setup reply header + body to extract screen 0's
/// root window ID and initial pixel dimensions.
pub(crate) fn parse_setup_reply(header: &[u8; 8], body: &[u8]) -> Result<SetupInfo, String> {
    match header[0] {
        1 => {}
        0 => {
            let reason_len = usize::from(header[1]).min(body.len());
            let reason = String::from_utf8_lossy(&body[..reason_len]);
            return Err(format!("X11 connection refused: {reason}"));
        }
        2 => return Err("X11 server requires authentication".to_string()),
        other => return Err(format!("unexpected X11 setup status {other}")),
    }

    if body.len() < 32 {
        return Err(format!("truncated X11 setup body ({} bytes)", body.len()));
    }

    let vendor_len = usize::from(read_u16_le(body, 16));
    let num_screens = usize::from(body[20]);
    let num_formats = usize::from(body[21]);
    if num_screens == 0 {
        return Err("X11 setup reply contained 0 screens".to_string());
    }

    let screen_off = 32usize
        .checked_add(pad4(vendor_len))
        .and_then(|v| v.checked_add(num_formats * 8))
        .ok_or_else(|| "X11 setup offset overflow".to_string())?;
    let min_end = screen_off
        .checked_add(40)
        .ok_or_else(|| "X11 setup screen offset overflow".to_string())?;
    if body.len() < min_end {
        return Err(format!(
            "truncated X11 setup screen block ({} < {min_end})",
            body.len()
        ));
    }

    let root = read_u32_le(body, screen_off);
    let width = read_u16_le(body, screen_off + 20);
    let height = read_u16_le(body, screen_off + 22);
    Ok(SetupInfo {
        root,
        width,
        height,
    })
}

/// Encodes `QueryExtension(name)`.
pub(crate) fn encode_query_extension(name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let padded = pad4(name_bytes.len());
    let total_len = 8 + padded;
    let words = (total_len / 4) as u16;
    let mut buf = vec![0u8; total_len];
    buf[0] = OP_QUERY_EXTENSION;
    buf[2..4].copy_from_slice(&words.to_le_bytes());
    buf[4..6].copy_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    buf[8..8 + name_bytes.len()].copy_from_slice(name_bytes);
    buf
}

/// Parses a `QueryExtension` reply header.
pub(crate) fn parse_query_extension_reply(header: &[u8; 32]) -> ExtensionInfo {
    ExtensionInfo {
        present: header[8] != 0,
        major_opcode: header[9],
        first_event: header[10],
    }
}

/// Encodes `RRQueryVersion(major, minor)`.
pub(crate) fn encode_rr_query_version(randr_opcode: u8, major: u32, minor: u32) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0] = randr_opcode;
    buf[1] = RANDR_OP_QUERY_VERSION;
    buf[2..4].copy_from_slice(&3u16.to_le_bytes());
    buf[4..8].copy_from_slice(&major.to_le_bytes());
    buf[8..12].copy_from_slice(&minor.to_le_bytes());
    buf
}

/// Encodes `RRSelectInput(window, enable_mask)`.
pub(crate) fn encode_rr_select_input(randr_opcode: u8, window: u32, enable_mask: u16) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0] = randr_opcode;
    buf[1] = RANDR_OP_SELECT_INPUT;
    buf[2..4].copy_from_slice(&3u16.to_le_bytes());
    buf[4..8].copy_from_slice(&window.to_le_bytes());
    buf[8..10].copy_from_slice(&enable_mask.to_le_bytes());
    buf
}

/// Encodes `ChangeWindowAttributes(window, CWEventMask, event_mask)`.
pub(crate) fn encode_change_window_attributes_event_mask(window: u32, event_mask: u32) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[0] = OP_CHANGE_WINDOW_ATTRIBUTES;
    buf[2..4].copy_from_slice(&4u16.to_le_bytes());
    buf[4..8].copy_from_slice(&window.to_le_bytes());
    buf[8..12].copy_from_slice(&CW_EVENT_MASK.to_le_bytes());
    buf[12..16].copy_from_slice(&event_mask.to_le_bytes());
    buf
}

/// Encodes `GetWindowAttributes(window)`.
pub(crate) fn encode_get_window_attributes(window: u32) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[0] = OP_GET_WINDOW_ATTRIBUTES;
    buf[2..4].copy_from_slice(&2u16.to_le_bytes());
    buf[4..8].copy_from_slice(&window.to_le_bytes());
    buf
}

/// Parses a `GetWindowAttributes` reply header.
pub(crate) fn parse_get_window_attributes_reply(header: &[u8; 32]) -> WindowAttrs {
    WindowAttrs {
        class: read_u16_le(header, 12),
        map_state: header[26],
        override_redirect: header[27] != 0,
    }
}

/// Encodes `GetGeometry(drawable)`.
pub(crate) fn encode_get_geometry(drawable: u32) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[0] = OP_GET_GEOMETRY;
    buf[2..4].copy_from_slice(&2u16.to_le_bytes());
    buf[4..8].copy_from_slice(&drawable.to_le_bytes());
    buf
}

/// Parses `(width, height)` from a `GetGeometry` reply header.
pub(crate) fn parse_get_geometry_reply(header: &[u8; 32]) -> (u16, u16) {
    (read_u16_le(header, 16), read_u16_le(header, 18))
}

/// Encodes `QueryTree(window)`.
pub(crate) fn encode_query_tree(window: u32) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[0] = OP_QUERY_TREE;
    buf[2..4].copy_from_slice(&2u16.to_le_bytes());
    buf[4..8].copy_from_slice(&window.to_le_bytes());
    buf
}

/// Parses the child window IDs from a `QueryTree` reply header + extra payload.
pub(crate) fn parse_query_tree_reply(header: &[u8; 32], extra: &[u8]) -> Vec<u32> {
    let declared = usize::from(read_u16_le(header, 16));
    let (chunks, _) = extra.as_chunks::<4>();
    chunks
        .iter()
        .take(declared)
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

/// Encodes `ConfigureWindow(window, x, y, width, height)`.
pub(crate) fn encode_configure_window_geometry(
    window: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
) -> [u8; 28] {
    let mut buf = [0u8; 28];
    buf[0] = OP_CONFIGURE_WINDOW;
    buf[2..4].copy_from_slice(&7u16.to_le_bytes());
    buf[4..8].copy_from_slice(&window.to_le_bytes());
    buf[8..10].copy_from_slice(&CONFIGURE_MASK_XYWH.to_le_bytes());
    buf[12..16].copy_from_slice(&(i32::from(x) as u32).to_le_bytes());
    buf[16..20].copy_from_slice(&(i32::from(y) as u32).to_le_bytes());
    buf[20..24].copy_from_slice(&u32::from(width).to_le_bytes());
    buf[24..28].copy_from_slice(&u32::from(height).to_le_bytes());
    buf
}

/// Encodes `SetInputFocus(RevertToPointerRoot, window, CurrentTime)` so
/// unmanaged top-level windows (e.g. `xfreerdp3` on WM-less `Xvfb`) always
/// receive X11 `FocusIn` and hold input focus.
pub(crate) fn encode_set_input_focus(window: u32) -> [u8; 12] {
    let mut buf = [0u8; 12];
    buf[0] = OP_SET_INPUT_FOCUS;
    buf[1] = REVERT_TO_POINTER_ROOT;
    buf[2..4].copy_from_slice(&3u16.to_le_bytes());
    buf[4..8].copy_from_slice(&window.to_le_bytes());
    // bytes 8..12 = 0 (CurrentTime)
    buf
}

/// Decodes a 32-byte X11 event packet into a typed [`X11Event`].
pub(crate) fn parse_event(packet: &[u8; 32], randr_event_base: Option<u8>) -> X11Event {
    let code = packet[0] & 0x7F;
    if let Some(base) = randr_event_base
        && code == base
    {
        return X11Event::RandrScreenChange {
            root: read_u32_le(packet, 12),
            width: read_u16_le(packet, 24),
            height: read_u16_le(packet, 26),
        };
    }
    match code {
        EVENT_MAP_NOTIFY => X11Event::MapNotify {
            window: read_u32_le(packet, 8),
            override_redirect: packet[12] != 0,
        },
        EVENT_UNMAP_NOTIFY => X11Event::UnmapNotify {
            window: read_u32_le(packet, 8),
        },
        EVENT_DESTROY_NOTIFY => X11Event::DestroyNotify {
            window: read_u32_le(packet, 8),
        },
        EVENT_CONFIGURE_NOTIFY => X11Event::ConfigureNotify {
            window: read_u32_le(packet, 8),
            width: read_u16_le(packet, 20),
            height: read_u16_le(packet, 22),
        },
        other => X11Event::Other(other),
    }
}

struct X11Conn<S> {
    stream: S,
    seq: u16,
    pending_events: VecDeque<[u8; 32]>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> X11Conn<S> {
    fn new(stream: S) -> Self {
        Self {
            stream,
            seq: 0,
            pending_events: VecDeque::new(),
        }
    }

    async fn read_exact_or_shutdown(
        &mut self,
        buf: &mut [u8],
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<bool, String> {
        if *shutdown.borrow() {
            return Ok(false);
        }
        tokio::select! {
            res = self.stream.read_exact(buf) => {
                res.map_err(|e| format!("X11 read failed: {e}"))?;
                Ok(true)
            }
            _ = wait_shutdown(shutdown) => Ok(false),
        }
    }

    async fn handshake(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<SetupInfo>, String> {
        let req = encode_setup_request();
        self.stream
            .write_all(&req)
            .await
            .map_err(|e| format!("X11 setup write failed: {e}"))?;
        self.stream
            .flush()
            .await
            .map_err(|e| format!("X11 setup flush failed: {e}"))?;

        let mut header = [0u8; 8];
        if !self.read_exact_or_shutdown(&mut header, shutdown).await? {
            return Ok(None);
        }
        let extra_bytes = usize::from(read_u16_le(&header, 6)) * 4;
        let mut body = vec![0u8; extra_bytes];
        if extra_bytes > 0 && !self.read_exact_or_shutdown(&mut body, shutdown).await? {
            return Ok(None);
        }
        Ok(Some(parse_setup_reply(&header, &body)?))
    }

    async fn send_request(&mut self, bytes: &[u8]) -> Result<u16, String> {
        self.seq = self.seq.wrapping_add(1);
        self.stream
            .write_all(bytes)
            .await
            .map_err(|e| format!("X11 request write failed: {e}"))?;
        self.stream
            .flush()
            .await
            .map_err(|e| format!("X11 request flush failed: {e}"))?;
        Ok(self.seq)
    }

    async fn read_packet(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<Packet>, String> {
        let mut header = [0u8; 32];
        if !self.read_exact_or_shutdown(&mut header, shutdown).await? {
            return Ok(None);
        }
        let raw_type = header[0];
        if raw_type == PACKET_ERROR {
            return Ok(Some(Packet::Error {
                code: header[1],
                seq: read_u16_le(&header, 2),
                resource: read_u32_le(&header, 4),
                minor: read_u16_le(&header, 8),
                major: header[10],
            }));
        }
        if raw_type == PACKET_REPLY {
            let seq = read_u16_le(&header, 2);
            let extra_words = read_u32_le(&header, 4);
            if extra_words > MAX_EXTRA_WORDS {
                return Err(format!("X11 reply too large ({extra_words} words)"));
            }
            let extra_len = (extra_words as usize) * 4;
            let mut extra = vec![0u8; extra_len];
            if extra_len > 0 && !self.read_exact_or_shutdown(&mut extra, shutdown).await? {
                return Ok(None);
            }
            return Ok(Some(Packet::Reply { seq, header, extra }));
        }

        // XGE GenericEvent (opcode 35) carries an additional `extra_words * 4`
        // bytes after the 32-byte header that must be drained to keep framing.
        if (raw_type & 0x7F) == EVENT_GENERIC {
            let extra_words = read_u32_le(&header, 4);
            if extra_words > MAX_EXTRA_WORDS {
                return Err(format!("X11 generic event too large ({extra_words} words)"));
            }
            let extra_len = (extra_words as usize) * 4;
            if extra_len > 0 {
                let mut discard = vec![0u8; extra_len];
                if !self.read_exact_or_shutdown(&mut discard, shutdown).await? {
                    return Ok(None);
                }
            }
        }
        Ok(Some(Packet::Event(header)))
    }

    async fn wait_reply(
        &mut self,
        expected_seq: u16,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<ReplyOutcome>, String> {
        loop {
            let Some(pkt) = self.read_packet(shutdown).await? else {
                return Ok(None);
            };
            match pkt {
                Packet::Event(ev) => self.pending_events.push_back(ev),
                Packet::Error {
                    code,
                    seq,
                    resource,
                    minor,
                    major,
                } => {
                    if seq == expected_seq {
                        return Ok(Some(ReplyOutcome::Error { code, resource }));
                    }
                    debug!(
                        target: "x11-resize",
                        code,
                        seq,
                        major,
                        minor,
                        resource = format_args!("{resource:#x}"),
                        "ignoring async X11 error"
                    );
                }
                Packet::Reply { seq, header, extra } => {
                    if seq == expected_seq {
                        return Ok(Some(ReplyOutcome::Reply { header, extra }));
                    }
                    debug!(
                        target: "x11-resize",
                        got_seq = seq,
                        expected_seq,
                        "ignoring out-of-order X11 reply"
                    );
                }
            }
        }
    }

    async fn next_event(
        &mut self,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<[u8; 32]>, String> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(Some(ev));
        }
        loop {
            let Some(pkt) = self.read_packet(shutdown).await? else {
                return Ok(None);
            };
            match pkt {
                Packet::Event(ev) => return Ok(Some(ev)),
                Packet::Error {
                    code,
                    seq,
                    resource,
                    minor,
                    major,
                } => {
                    debug!(
                        target: "x11-resize",
                        code,
                        seq,
                        major,
                        minor,
                        resource = format_args!("{resource:#x}"),
                        "ignoring X11 error in event loop"
                    );
                }
                Packet::Reply { seq, .. } => {
                    debug!(target: "x11-resize", seq, "ignoring unexpected X11 reply");
                }
            }
        }
    }

    async fn query_extension(
        &mut self,
        name: &str,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<ExtensionInfo>, String> {
        let req = encode_query_extension(name);
        let seq = self.send_request(&req).await?;
        match self.wait_reply(seq, shutdown).await? {
            Some(ReplyOutcome::Reply { header, .. }) => {
                Ok(Some(parse_query_extension_reply(&header)))
            }
            Some(ReplyOutcome::Error { .. }) | None => Ok(None),
        }
    }

    async fn get_geometry(
        &mut self,
        drawable: u32,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<(u16, u16)>, String> {
        let req = encode_get_geometry(drawable);
        let seq = self.send_request(&req).await?;
        match self.wait_reply(seq, shutdown).await? {
            Some(ReplyOutcome::Reply { header, .. }) => Ok(Some(parse_get_geometry_reply(&header))),
            Some(ReplyOutcome::Error { .. }) | None => Ok(None),
        }
    }

    async fn query_tree(
        &mut self,
        window: u32,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<Vec<u32>>, String> {
        let req = encode_query_tree(window);
        let seq = self.send_request(&req).await?;
        match self.wait_reply(seq, shutdown).await? {
            Some(ReplyOutcome::Reply { header, extra }) => {
                Ok(Some(parse_query_tree_reply(&header, &extra)))
            }
            Some(ReplyOutcome::Error { .. }) | None => Ok(None),
        }
    }

    async fn get_window_attributes(
        &mut self,
        window: u32,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<WindowAttrs>, String> {
        let req = encode_get_window_attributes(window);
        let seq = self.send_request(&req).await?;
        match self.wait_reply(seq, shutdown).await? {
            Some(ReplyOutcome::Reply { header, .. }) => {
                Ok(Some(parse_get_window_attributes_reply(&header)))
            }
            Some(ReplyOutcome::Error { code, resource }) => {
                debug!(
                    target: "x11-resize",
                    code,
                    window = format_args!("{resource:#x}"),
                    "GetWindowAttributes error (transient window)"
                );
                Ok(None)
            }
            None => Ok(None),
        }
    }
}

struct WatcherState {
    root: u32,
    root_w: u16,
    root_h: u16,
    last_configured: HashMap<u32, (u16, u16)>,
}

impl WatcherState {
    fn new(setup: SetupInfo) -> Self {
        Self {
            root: setup.root,
            root_w: setup.width,
            root_h: setup.height,
            last_configured: HashMap::new(),
        }
    }

    async fn refresh_root_geometry<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        conn: &mut X11Conn<S>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<bool, String> {
        if *shutdown.borrow() {
            return Ok(false);
        }
        if let Some((w, h)) = conn.get_geometry(self.root, shutdown).await?
            && w > 0
            && h > 0
        {
            self.root_w = w;
            self.root_h = h;
        }
        Ok(!*shutdown.borrow())
    }

    async fn maybe_configure_window<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        conn: &mut X11Conn<S>,
        window: u32,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        if window == self.root || self.root_w == 0 || self.root_h == 0 {
            return Ok(());
        }
        let target = (self.root_w, self.root_h);
        if self.last_configured.get(&window) == Some(&target) {
            return Ok(());
        }
        let Some(attrs) = conn.get_window_attributes(window, shutdown).await? else {
            return Ok(());
        };
        if !attrs.is_resizable_toplevel() {
            debug!(
                target: "x11-resize",
                window = format_args!("{window:#x}"),
                override_redirect = attrs.override_redirect,
                class = attrs.class,
                map_state = attrs.map_state,
                "skipping non-toplevel or override-redirect X11 window"
            );
            return Ok(());
        }

        let req = encode_configure_window_geometry(window, 0, 0, self.root_w, self.root_h);
        let _ = conn.send_request(&req).await?;
        let focus_req = encode_set_input_focus(window);
        let _ = conn.send_request(&focus_req).await?;
        self.last_configured.insert(window, target);
        info!(
            target: "x11-resize",
            window = format_args!("{window:#x}"),
            width = self.root_w,
            height = self.root_h,
            "resized top-level X11 window to match root geometry"
        );
        Ok(())
    }

    async fn sync_all_children<S: AsyncRead + AsyncWrite + Unpin>(
        &mut self,
        conn: &mut X11Conn<S>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        if !self.refresh_root_geometry(conn, shutdown).await? {
            return Ok(());
        }
        let Some(children) = conn.query_tree(self.root, shutdown).await? else {
            return Ok(());
        };
        let live: HashSet<u32> = children.iter().copied().collect();
        self.last_configured.retain(|win, _| live.contains(win));
        for child in children {
            if *shutdown.borrow() {
                return Ok(());
            }
            self.maybe_configure_window(conn, child, shutdown).await?;
        }
        Ok(())
    }
}

/// Runs one connected X11 root-resize watcher session over `stream` until EOF,
/// protocol error, or `shutdown`.
pub(crate) async fn watch_connection<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let mut conn = X11Conn::new(stream);
    let Some(setup) = conn.handshake(shutdown).await? else {
        return Ok(());
    };
    let mut state = WatcherState::new(setup);

    // Subscribe to RANDR RRScreenChangeNotify if the server advertises RANDR.
    let mut randr_event_base = None;
    if let Some(ext) = conn.query_extension("RANDR", shutdown).await?
        && ext.present
    {
        let qv = encode_rr_query_version(ext.major_opcode, 1, 2);
        let seq = conn.send_request(&qv).await?;
        if let Some(ReplyOutcome::Reply { .. }) = conn.wait_reply(seq, shutdown).await? {
            let sel = encode_rr_select_input(
                ext.major_opcode,
                state.root,
                RANDR_SCREEN_CHANGE_NOTIFY_MASK,
            );
            let _ = conn.send_request(&sel).await?;
            randr_event_base = Some(ext.first_event);
        }
    }

    // Subscribe to StructureNotify (root ConfigureNotify) and
    // SubstructureNotify (child MapNotify / UnmapNotify / DestroyNotify).
    let attr_req = encode_change_window_attributes_event_mask(
        state.root,
        EVENT_MASK_STRUCTURE_NOTIFY | EVENT_MASK_SUBSTRUCTURE_NOTIFY,
    );
    let _ = conn.send_request(&attr_req).await?;

    info!(
        target: "x11-resize",
        root = format_args!("{:#x}", state.root),
        width = state.root_w,
        height = state.root_h,
        randr = randr_event_base.is_some(),
        "X11 root-resize watcher attached"
    );

    // Resize any top-level window already mapped before we connected.
    state.sync_all_children(&mut conn, shutdown).await?;

    while !*shutdown.borrow() {
        let Some(raw) = conn.next_event(shutdown).await? else {
            return Ok(());
        };
        match parse_event(&raw, randr_event_base) {
            X11Event::MapNotify {
                window,
                override_redirect,
            } => {
                if override_redirect || window == state.root {
                    continue;
                }
                state.last_configured.remove(&window);
                if !state.refresh_root_geometry(&mut conn, shutdown).await? {
                    return Ok(());
                }
                state
                    .maybe_configure_window(&mut conn, window, shutdown)
                    .await?;
            }
            X11Event::UnmapNotify { window } | X11Event::DestroyNotify { window } => {
                state.last_configured.remove(&window);
            }
            X11Event::ConfigureNotify {
                window,
                width,
                height,
            } if window == state.root => {
                if width > 0 && height > 0 {
                    state.root_w = width;
                    state.root_h = height;
                }
                state.sync_all_children(&mut conn, shutdown).await?;
            }
            X11Event::RandrScreenChange {
                root,
                width,
                height,
            } if root == 0 || root == state.root => {
                if width > 0 && height > 0 {
                    state.root_w = width;
                    state.root_h = height;
                }
                state.sync_all_children(&mut conn, shutdown).await?;
            }
            X11Event::ConfigureNotify { .. }
            | X11Event::RandrScreenChange { .. }
            | X11Event::Other(_) => {}
        }
    }

    Ok(())
}

/// Encodes an X11 `GetImage` (`ZPixmap`, all planes) request for a sub-rectangle
/// of `drawable`.
pub(crate) fn encode_get_image(drawable: u32, x: i16, y: i16, width: u16, height: u16) -> [u8; 20] {
    let mut buf = [0u8; 20];
    buf[0] = OP_GET_IMAGE;
    buf[1] = IMAGE_FORMAT_ZPIXMAP;
    buf[2..4].copy_from_slice(&5u16.to_le_bytes());
    buf[4..8].copy_from_slice(&drawable.to_le_bytes());
    buf[8..10].copy_from_slice(&x.to_le_bytes());
    buf[10..12].copy_from_slice(&y.to_le_bytes());
    buf[12..14].copy_from_slice(&width.to_le_bytes());
    buf[14..16].copy_from_slice(&height.to_le_bytes());
    buf[16..20].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    buf
}

/// Encodes an X11 `XTEST` `FakeInput` (minor opcode 2, 36-byte) request.
pub(crate) fn encode_xtest_fake_input(
    major_opcode: u8,
    event_type: u8,
    detail: u8,
    root: u32,
    root_x: i16,
    root_y: i16,
) -> [u8; 36] {
    let mut buf = [0u8; 36];
    buf[0] = major_opcode;
    buf[1] = XTEST_OP_FAKE_INPUT;
    buf[2..4].copy_from_slice(&9u16.to_le_bytes());
    buf[4] = event_type;
    buf[5] = detail;
    buf[12..16].copy_from_slice(&root.to_le_bytes());
    buf[24..26].copy_from_slice(&root_x.to_le_bytes());
    buf[26..28].copy_from_slice(&root_y.to_le_bytes());
    buf
}

/// Maps a Linux evdev keycode to its standard Xorg/XLibre X11 keycode (`+ 8`).
pub(crate) fn evdev_to_x11_keycode(evdev_code: u32) -> Option<u8> {
    let code = evdev_code.checked_add(EVDEV_TO_X11_KEYCODE_OFFSET)?;
    if (8..=255).contains(&code) {
        Some(code as u8)
    } else {
        None
    }
}

/// Maps a Linux `BTN_*` mouse button code to its X11 button number (`1..=9`).
pub(crate) fn linux_button_to_x11(linux_button: u32) -> Option<u8> {
    match linux_button {
        BTN_LEFT => Some(1),
        BTN_MIDDLE => Some(2),
        BTN_RIGHT => Some(3),
        BTN_SIDE => Some(8),
        BTN_EXTRA => Some(9),
        _ => None,
    }
}

/// Tracks pressed X11 keys and mouse buttons so [`InputEvent::ReleaseAll`]
/// cleanly releases every held input over `XTEST`.
#[derive(Debug, Default)]
pub(crate) struct XTestTracker {
    pressed_keys: HashSet<u8>,
    pressed_buttons: HashSet<u8>,
}

impl XTestTracker {
    pub(crate) fn has_held(&self) -> bool {
        !self.pressed_keys.is_empty() || !self.pressed_buttons.is_empty()
    }

    pub(crate) fn release_all(&mut self, major_opcode: u8, root: u32) -> Vec<[u8; 36]> {
        let mut out = Vec::new();
        let mut btns: Vec<u8> = self.pressed_buttons.drain().collect();
        btns.sort_unstable();
        for btn in btns {
            out.push(encode_xtest_fake_input(
                major_opcode,
                X11_BUTTON_RELEASE,
                btn,
                root,
                0,
                0,
            ));
        }
        let mut keys: Vec<u8> = self.pressed_keys.drain().collect();
        keys.sort_unstable();
        for keycode in keys {
            out.push(encode_xtest_fake_input(
                major_opcode,
                X11_KEY_RELEASE,
                keycode,
                root,
                0,
                0,
            ));
        }
        out
    }

    pub(crate) fn encode_input_event(
        &mut self,
        major_opcode: u8,
        root: u32,
        event: &InputEvent,
    ) -> Vec<[u8; 36]> {
        let mut out = Vec::new();
        match *event {
            InputEvent::PointerMotionAbs { x, y, .. } => {
                let rx = x.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                let ry = y.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                out.push(encode_xtest_fake_input(
                    major_opcode,
                    X11_MOTION_NOTIFY,
                    0,
                    root,
                    rx,
                    ry,
                ));
            }
            InputEvent::PointerMotionRel { dx, dy, .. } => {
                let rx = dx.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                let ry = dy.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                out.push(encode_xtest_fake_input(
                    major_opcode,
                    X11_MOTION_NOTIFY,
                    1,
                    root,
                    rx,
                    ry,
                ));
            }
            InputEvent::PointerButton {
                linux_button,
                pressed,
                ..
            } => {
                if let Some(btn) = linux_button_to_x11(linux_button) {
                    if pressed {
                        self.pressed_buttons.insert(btn);
                    } else {
                        self.pressed_buttons.remove(&btn);
                    }
                    let ev = if pressed {
                        X11_BUTTON_PRESS
                    } else {
                        X11_BUTTON_RELEASE
                    };
                    out.push(encode_xtest_fake_input(major_opcode, ev, btn, root, 0, 0));
                }
            }
            InputEvent::PointerAxis {
                vertical_steps,
                horizontal_steps,
                ..
            } => {
                let v_btn = if vertical_steps < 0 { 4 } else { 5 };
                for _ in 0..vertical_steps.unsigned_abs().min(32) {
                    out.push(encode_xtest_fake_input(
                        major_opcode,
                        X11_BUTTON_PRESS,
                        v_btn,
                        root,
                        0,
                        0,
                    ));
                    out.push(encode_xtest_fake_input(
                        major_opcode,
                        X11_BUTTON_RELEASE,
                        v_btn,
                        root,
                        0,
                        0,
                    ));
                }
                let h_btn = if horizontal_steps < 0 { 6 } else { 7 };
                for _ in 0..horizontal_steps.unsigned_abs().min(32) {
                    out.push(encode_xtest_fake_input(
                        major_opcode,
                        X11_BUTTON_PRESS,
                        h_btn,
                        root,
                        0,
                        0,
                    ));
                    out.push(encode_xtest_fake_input(
                        major_opcode,
                        X11_BUTTON_RELEASE,
                        h_btn,
                        root,
                        0,
                        0,
                    ));
                }
            }
            InputEvent::Key {
                evdev_code,
                pressed,
            } => {
                if let Some(keycode) = evdev_to_x11_keycode(evdev_code) {
                    if pressed {
                        self.pressed_keys.insert(keycode);
                    } else {
                        self.pressed_keys.remove(&keycode);
                    }
                    let ev = if pressed {
                        X11_KEY_PRESS
                    } else {
                        X11_KEY_RELEASE
                    };
                    out.push(encode_xtest_fake_input(
                        major_opcode,
                        ev,
                        keycode,
                        root,
                        0,
                        0,
                    ));
                }
            }
            InputEvent::ReleaseAll => {
                out.extend(self.release_all(major_opcode, root));
            }
            InputEvent::Touch {
                kind, slot, x, y, ..
            } => {
                // Map primary touch slot 0 to XTEST absolute pointer motion + left button
                // so built-in console clicks/drags and `/api/v1/touch` work on X11 displays.
                if slot == 0 {
                    let rx = x.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                    let ry = y.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
                    out.push(encode_xtest_fake_input(
                        major_opcode,
                        X11_MOTION_NOTIFY,
                        0,
                        root,
                        rx,
                        ry,
                    ));
                    match kind {
                        TouchKind::Begin => {
                            self.pressed_buttons.insert(1);
                            out.push(encode_xtest_fake_input(
                                major_opcode,
                                X11_BUTTON_PRESS,
                                1,
                                root,
                                0,
                                0,
                            ));
                        }
                        TouchKind::Update => {}
                        TouchKind::End | TouchKind::Cancel => {
                            self.pressed_buttons.remove(&1);
                            out.push(encode_xtest_fake_input(
                                major_opcode,
                                X11_BUTTON_RELEASE,
                                1,
                                root,
                                0,
                                0,
                            ));
                        }
                    }
                }
            }
            InputEvent::Resize { .. }
            | InputEvent::OutputDisable { .. }
            | InputEvent::Clipboard(_) => {}
        }
        out
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> X11Conn<S> {
    /// Captures the full `width x height` root window in 256-row `GetImage`
    /// `ZPixmap` bands, returning tightly packed 32-bit BGRA/BGRX pixels.
    pub(crate) async fn get_image_bgra(
        &mut self,
        root: u32,
        width: u16,
        height: u16,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<Vec<u8>>, String> {
        if width == 0 || height == 0 {
            return Err("zero-sized X11 GetImage capture".to_string());
        }
        let row_bytes = usize::from(width) * 4;
        let total_bytes = row_bytes
            .checked_mul(usize::from(height))
            .ok_or_else(|| "X11 GetImage buffer size overflow".to_string())?;
        let max_band_rows = (MAX_EXTRA_WORDS as usize / usize::from(width).max(1))
            .clamp(1, usize::from(GET_IMAGE_BAND_ROWS)) as u16;
        let mut pixels = Vec::with_capacity(total_bytes);
        let mut y: u16 = 0;
        while y < height {
            let band_h = (height - y).min(max_band_rows);
            let req = encode_get_image(root, 0, y as i16, width, band_h);
            let seq = self.send_request(&req).await?;
            match self.wait_reply(seq, shutdown).await? {
                Some(ReplyOutcome::Reply { header, extra }) => {
                    let depth = header[1];
                    if depth != 24 && depth != 32 {
                        return Err(format!("unsupported X11 GetImage depth {depth}"));
                    }
                    let band_bytes = row_bytes * usize::from(band_h);
                    if extra.len() < band_bytes {
                        return Err(format!(
                            "truncated X11 GetImage band: got {} bytes, expected {band_bytes}",
                            extra.len()
                        ));
                    }
                    pixels.extend_from_slice(&extra[..band_bytes]);
                }
                Some(ReplyOutcome::Error { code, resource }) => {
                    return Err(format!(
                        "X11 GetImage error code={code} resource={resource:#x}"
                    ));
                }
                None => return Ok(None),
            }
            y = y.saturating_add(band_h);
        }
        Ok(Some(pixels))
    }
}

fn dispatch_usb_input(usb: &UsbRedirInput, event: &InputEvent) {
    match *event {
        InputEvent::PointerMotionAbs {
            x,
            y,
            surface_w,
            surface_h,
            ..
        } => {
            let max_x = f64::from(surface_w.saturating_sub(1).max(1));
            let max_y = f64::from(surface_h.saturating_sub(1).max(1));
            let x_norm = ((x.clamp(0.0, max_x) / max_x) * 32767.0).round() as u16;
            let y_norm = ((y.clamp(0.0, max_y) / max_y) * 32767.0).round() as u16;
            usb.tablet_abs(x_norm, y_norm);
        }
        InputEvent::PointerMotionRel { dx, dy, .. } => {
            usb.rel_motion(dx.round() as i32, dy.round() as i32);
        }
        InputEvent::PointerButton {
            linux_button,
            pressed,
            ..
        } => {
            let btn = match linux_button {
                BTN_LEFT => Some(0u8),
                BTN_RIGHT => Some(1u8),
                BTN_MIDDLE => Some(2u8),
                BTN_SIDE => Some(3u8),
                BTN_EXTRA => Some(4u8),
                _ => None,
            };
            if let Some(b) = btn {
                usb.tablet_button(b, pressed);
            }
        }
        InputEvent::PointerAxis {
            vertical_steps,
            horizontal_steps,
            ..
        } => {
            let v = vertical_steps
                .saturating_neg()
                .clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8;
            let h = horizontal_steps.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8;
            usb.tablet_wheel(v, h);
        }
        InputEvent::Key {
            evdev_code,
            pressed,
        } => {
            usb.key_event(evdev_code, pressed);
        }
        InputEvent::ReleaseAll => {
            usb.release_all();
        }
        InputEvent::Touch { .. }
        | InputEvent::Resize { .. }
        | InputEvent::OutputDisable { .. }
        | InputEvent::Clipboard(_) => {}
    }
}

/// Runs the pure-Rust X11 automation bridge (`GetImage` on-demand + active
/// `wait-change` capture and `USBREDIR` / `XTEST` input injection) against
/// `display_num` (e.g. `":99"`).
pub async fn run_x11_automation_bridge(
    display_num: String,
    hub: Arc<FrameSnapshotHub>,
    refresh_notify: Arc<Notify>,
    input_rx: mpsc::Receiver<InputEvent>,
    usb_input: Option<Arc<UsbRedirInput>>,
    shutdown: watch::Receiver<bool>,
) {
    let sock_path = display_unix_socket(&display_num);
    run_x11_automation_bridge_on_path(
        &sock_path,
        hub,
        refresh_notify,
        input_rx,
        usb_input,
        shutdown,
    )
    .await;
}

/// Supervises the X11 automation bridge against an explicit Unix socket path.
pub async fn run_x11_automation_bridge_on_path(
    sock_path: &Path,
    hub: Arc<FrameSnapshotHub>,
    refresh_notify: Arc<Notify>,
    mut input_rx: mpsc::Receiver<InputEvent>,
    usb_input: Option<Arc<UsbRedirInput>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_millis(200);
    while !*shutdown.borrow() {
        match UnixStream::connect(sock_path).await {
            Ok(stream) => {
                backoff = Duration::from_millis(200);
                if let Err(e) = drive_x11_automation_connection(
                    stream,
                    &hub,
                    &refresh_notify,
                    &mut input_rx,
                    usb_input.as_deref(),
                    &mut shutdown,
                )
                .await
                    && !*shutdown.borrow()
                {
                    warn!(
                        target: "x11-automation",
                        sock = %sock_path.display(),
                        err = %e,
                        "X11 automation bridge disconnected — reconnecting"
                    );
                }
                if !sleep_or_shutdown(Duration::from_millis(300), &mut shutdown).await {
                    return;
                }
            }
            Err(e) => {
                // Still drain USB-HID input events even while X11 is starting.
                while let Ok(ev) = input_rx.try_recv() {
                    if let Some(usb) = usb_input.as_deref()
                        && usb.is_ready()
                    {
                        dispatch_usb_input(usb, &ev);
                    }
                }
                debug!(
                    target: "x11-automation",
                    sock = %sock_path.display(),
                    err = %e,
                    "waiting for X11 socket for automation"
                );
                if !sleep_or_shutdown(backoff, &mut shutdown).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

async fn drive_x11_automation_connection<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    hub: &FrameSnapshotHub,
    refresh_notify: &Notify,
    input_rx: &mut mpsc::Receiver<InputEvent>,
    usb_input: Option<&UsbRedirInput>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let mut conn = X11Conn::new(stream);
    let Some(setup) = conn.handshake(shutdown).await? else {
        return Ok(());
    };
    let xtest_major = conn
        .query_extension("XTEST", shutdown)
        .await?
        .filter(|ext| ext.present)
        .map(|ext| ext.major_opcode);
    let mut tracker = XTestTracker::default();
    let mut root_w = setup.width;
    let mut root_h = setup.height;

    info!(
        target: "x11-automation",
        root = format_args!("{:#x}", setup.root),
        width = root_w,
        height = root_h,
        xtest = xtest_major.is_some(),
        "X11 automation bridge attached"
    );

    // Populate an initial snapshot immediately on attach so `/api/v1/info` and
    // the first `/api/v1/screenshot` observe live screen dimensions right away.
    if root_w > 0 && root_h > 0 {
        if let Some((w, h)) = conn.get_geometry(setup.root, shutdown).await?
            && w > 0
            && h > 0
        {
            root_w = w;
            root_h = h;
        }
        if let Some(pixels) = conn
            .get_image_bgra(setup.root, root_w, root_h, shutdown)
            .await?
        {
            let w = u32::from(root_w);
            let h = u32::from(root_h);
            hub.update_full_bgra(w, h, w * 4, &pixels)?;
        } else {
            return Ok(());
        }
    }

    let mut next_poll: Option<tokio::time::Instant> = None;

    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        let polling = hub.active_waiters() > 0;
        if polling {
            next_poll
                .get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(50));
        } else {
            next_poll = None;
        }
        enum Action {
            Capture,
            Input(InputEvent),
            Shutdown,
        }
        let next = if let Some(deadline) = next_poll {
            tokio::select! {
                () = refresh_notify.notified() => Action::Capture,
                () = tokio::time::sleep_until(deadline) => Action::Capture,
                ev = input_rx.recv() => match ev {
                    Some(e) => Action::Input(e),
                    None => Action::Shutdown,
                },
                () = wait_shutdown(shutdown) => Action::Shutdown,
            }
        } else {
            tokio::select! {
                () = refresh_notify.notified() => Action::Capture,
                ev = input_rx.recv() => match ev {
                    Some(e) => Action::Input(e),
                    None => Action::Shutdown,
                },
                () = wait_shutdown(shutdown) => Action::Shutdown,
            }
        };

        match next {
            Action::Shutdown => return Ok(()),
            Action::Capture => {
                if hub.active_waiters() > 0 {
                    next_poll = Some(tokio::time::Instant::now() + Duration::from_millis(50));
                } else {
                    next_poll = None;
                }
                if let Some((w, h)) = conn.get_geometry(setup.root, shutdown).await?
                    && w > 0
                    && h > 0
                {
                    root_w = w;
                    root_h = h;
                }
                let Some(pixels) = conn
                    .get_image_bgra(setup.root, root_w, root_h, shutdown)
                    .await?
                else {
                    return Ok(());
                };
                let w = u32::from(root_w);
                let h = u32::from(root_h);
                hub.update_full_bgra(w, h, w * 4, &pixels)?;
            }
            Action::Input(ev) => {
                if let Some(usb) = usb_input
                    && usb.is_ready()
                {
                    // Drain any keys/buttons previously pressed via XTEST so
                    // transitioning to USB HID or calling ReleaseAll never
                    // leaves stuck X11 state.
                    if let Some(major) = xtest_major
                        && (tracker.has_held() || matches!(ev, InputEvent::ReleaseAll))
                    {
                        for pkt in tracker.release_all(major, setup.root) {
                            let _ = conn.send_request(&pkt).await?;
                        }
                    }
                    dispatch_usb_input(usb, &ev);
                } else if let Some(major) = xtest_major {
                    let packets = tracker.encode_input_event(major, setup.root, &ev);
                    for pkt in packets {
                        let _ = conn.send_request(&pkt).await?;
                    }
                }
            }
        }
    }
}

/// Drains automation clipboard updates for `BACKEND=x11` so `GET/POST /api/v1/clipboard`
/// and paste-mode typing work cleanly, optionally syncing into the X11 `CLIPBOARD`
/// selection when `xclip` is present on `PATH`.
pub async fn run_x11_clipboard_sink(
    display_num: String,
    mut rx: mpsc::Receiver<ClipboardEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let ev = tokio::select! {
            msg = rx.recv() => match msg {
                Some(ev) => ev,
                None => return,
            },
            () = wait_shutdown(&mut shutdown) => return,
        };
        let (mime, payload): (&str, Vec<u8>) = match ev {
            ClipboardEvent::Grab { text, .. } => ("UTF8_STRING", text.into_bytes()),
            ClipboardEvent::GrabPng { png, .. } => ("image/png", png),
            ClipboardEvent::Release { .. } => ("UTF8_STRING", Vec::new()),
        };
        let mut cmd = tokio::process::Command::new("xclip");
        cmd.env("DISPLAY", &display_num)
            .args(["-selection", "clipboard", "-target", mime, "-in"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match cmd.spawn() {
            Ok(mut child) => {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(2), stdin.write_all(&payload))
                        .await;
                    let _ = stdin.shutdown().await;
                }
                let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
            }
            Err(err) => {
                debug!(
                    target: "x11-automation",
                    display = %display_num,
                    err = %err,
                    "xclip unavailable; keeping X11 clipboard state in automation hub"
                );
            }
        }
    }
}

/// Performs a one-shot X11 handshake + `GetGeometry(root)` query against
/// `display_num` (e.g. `":99"`) to return the live Xvfb root `(width, height)`.
///
/// Used before spawning `xfreerdp3` so reconnects/cold-starts while a HiDPI or
/// resized browser is already connected negotiate the exact live desktop size
/// in `TS_UD_CS_CORE` without waiting for `MS-RDPEDISP` to open.
pub async fn current_root_size(display_num: &str) -> Option<(u32, u32)> {
    let sock_path = display_unix_socket(display_num);
    current_root_size_on_path(&sock_path).await
}

/// One-shot live root `(width, height)` query against an explicit X11 Unix
/// socket path (bounded to 500 ms so FreeRDP startup can never stall).
pub async fn current_root_size_on_path(sock_path: &Path) -> Option<(u32, u32)> {
    tokio::time::timeout(Duration::from_millis(500), async {
        let stream = UnixStream::connect(sock_path).await.ok()?;
        let mut conn = X11Conn::new(stream);
        let (_tx, mut rx) = watch::channel(false);
        let setup = conn.handshake(&mut rx).await.ok()??;
        let (w, h) = conn
            .get_geometry(setup.root, &mut rx)
            .await
            .ok()
            .flatten()
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((setup.width, setup.height));
        if w >= 64 && h >= 64 {
            Some((u32::from(w), u32::from(h)))
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten()
}

/// Supervises the pure-Rust X11 root-resize watcher against `display_num`
/// (e.g. `":99"`), automatically reconnecting if `Xvfb` restarts until
/// `shutdown` fires.
pub async fn run_x11_resize_watcher(display_num: String, shutdown: watch::Receiver<bool>) {
    let sock_path = display_unix_socket(&display_num);
    run_x11_resize_watcher_on_path(&sock_path, shutdown).await;
}

/// Supervises the X11 root-resize watcher against an explicit Unix socket path.
pub async fn run_x11_resize_watcher_on_path(sock_path: &Path, mut shutdown: watch::Receiver<bool>) {
    let mut backoff = Duration::from_millis(200);
    while !*shutdown.borrow() {
        match UnixStream::connect(sock_path).await {
            Ok(stream) => {
                backoff = Duration::from_millis(200);
                if let Err(e) = watch_connection(stream, &mut shutdown).await
                    && !*shutdown.borrow()
                {
                    warn!(
                        target: "x11-resize",
                        sock = %sock_path.display(),
                        err = %e,
                        "X11 root-resize watcher disconnected — reconnecting"
                    );
                }
                if !sleep_or_shutdown(Duration::from_millis(500), &mut shutdown).await {
                    return;
                }
            }
            Err(e) => {
                debug!(
                    target: "x11-resize",
                    sock = %sock_path.display(),
                    err = %e,
                    "waiting for X11 socket"
                );
                if !sleep_or_shutdown(backoff, &mut shutdown).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    fn build_setup_reply(root: u32, width: u16, height: u16, vendor: &[u8]) -> ([u8; 8], Vec<u8>) {
        let vendor_pad = pad4(vendor.len());
        let num_formats = 1usize;
        let screen_off = 32 + vendor_pad + num_formats * 8;
        let mut body = vec![0u8; screen_off + 40];
        body[16..18].copy_from_slice(&(vendor.len() as u16).to_le_bytes());
        body[20] = 1; // 1 screen
        body[21] = num_formats as u8;
        body[32..32 + vendor.len()].copy_from_slice(vendor);
        body[screen_off..screen_off + 4].copy_from_slice(&root.to_le_bytes());
        body[screen_off + 20..screen_off + 22].copy_from_slice(&width.to_le_bytes());
        body[screen_off + 22..screen_off + 24].copy_from_slice(&height.to_le_bytes());

        let mut header = [0u8; 8];
        header[0] = 1; // success
        header[2..4].copy_from_slice(&11u16.to_le_bytes());
        header[6..8].copy_from_slice(&((body.len() / 4) as u16).to_le_bytes());
        (header, body)
    }

    #[test]
    fn handshake_request_and_reply_roundtrip() {
        let req = encode_setup_request();
        assert_eq!(req[0], b'l');
        assert_eq!(read_u16_le(&req, 2), 11);
        assert_eq!(read_u16_le(&req, 4), 0);

        let (hdr, body) = build_setup_reply(0x0000_029a, 1920, 1080, b"XLibre");
        let info = parse_setup_reply(&hdr, &body).expect("valid setup reply");
        assert_eq!(
            info,
            SetupInfo {
                root: 0x0000_029a,
                width: 1920,
                height: 1080,
            }
        );

        let mut err_hdr = [0u8; 8];
        err_hdr[0] = 0;
        err_hdr[1] = 6;
        let err = parse_setup_reply(&err_hdr, b"denied\0\0").unwrap_err();
        assert!(err.contains("denied"));
    }

    #[test]
    fn query_extension_tree_and_configure_window_framing() {
        let qext = encode_query_extension("RANDR");
        assert_eq!(qext.len(), 16);
        assert_eq!(qext[0], OP_QUERY_EXTENSION);
        assert_eq!(read_u16_le(&qext, 2), 4);
        assert_eq!(read_u16_le(&qext, 4), 5);
        assert_eq!(&qext[8..13], b"RANDR");
        assert_eq!(&qext[13..16], &[0, 0, 0]);

        let mut ext_reply = [0u8; 32];
        ext_reply[0] = PACKET_REPLY;
        ext_reply[8] = 1;
        ext_reply[9] = 140;
        ext_reply[10] = 89;
        assert_eq!(
            parse_query_extension_reply(&ext_reply),
            ExtensionInfo {
                present: true,
                major_opcode: 140,
                first_event: 89,
            }
        );

        let mut tree_hdr = [0u8; 32];
        tree_hdr[0] = PACKET_REPLY;
        tree_hdr[4..8].copy_from_slice(&2u32.to_le_bytes());
        tree_hdr[16..18].copy_from_slice(&2u16.to_le_bytes());
        let mut tree_extra = Vec::new();
        tree_extra.extend_from_slice(&0x0080_0002u32.to_le_bytes());
        tree_extra.extend_from_slice(&0x0080_0005u32.to_le_bytes());
        assert_eq!(
            parse_query_tree_reply(&tree_hdr, &tree_extra),
            vec![0x0080_0002, 0x0080_0005]
        );

        let cfg = encode_configure_window_geometry(0x0080_0002, 0, 0, 3236, 2016);
        assert_eq!(cfg.len(), 28);
        assert_eq!(cfg[0], OP_CONFIGURE_WINDOW);
        assert_eq!(read_u16_le(&cfg, 2), 7);
        assert_eq!(read_u32_le(&cfg, 4), 0x0080_0002);
        assert_eq!(read_u16_le(&cfg, 8), CONFIGURE_MASK_XYWH);
        assert_eq!(read_u32_le(&cfg, 12), 0);
        assert_eq!(read_u32_le(&cfg, 16), 0);
        assert_eq!(read_u32_le(&cfg, 20), 3236);
        assert_eq!(read_u32_le(&cfg, 24), 2016);

        let focus = encode_set_input_focus(0x0080_0002);
        assert_eq!(focus.len(), 12);
        assert_eq!(focus[0], OP_SET_INPUT_FOCUS);
        assert_eq!(focus[1], REVERT_TO_POINTER_ROOT);
        assert_eq!(read_u16_le(&focus, 2), 3);
        assert_eq!(read_u32_le(&focus, 4), 0x0080_0002);
        assert_eq!(read_u32_le(&focus, 8), 0);
    }

    #[test]
    fn event_decoding_handles_randr_configure_and_map_notify() {
        let mut rr = [0u8; 32];
        rr[0] = 89; // randr_event_base + 0
        rr[12..16].copy_from_slice(&0x29au32.to_le_bytes());
        rr[24..26].copy_from_slice(&3236u16.to_le_bytes());
        rr[26..28].copy_from_slice(&2016u16.to_le_bytes());
        assert_eq!(
            parse_event(&rr, Some(89)),
            X11Event::RandrScreenChange {
                root: 0x29a,
                width: 3236,
                height: 2016,
            }
        );

        let mut cn = [0u8; 32];
        cn[0] = EVENT_CONFIGURE_NOTIFY | 0x80; // synthetic SendEvent bit masked off
        cn[8..12].copy_from_slice(&0x29au32.to_le_bytes());
        cn[20..22].copy_from_slice(&1618u16.to_le_bytes());
        cn[22..24].copy_from_slice(&1008u16.to_le_bytes());
        assert_eq!(
            parse_event(&cn, Some(89)),
            X11Event::ConfigureNotify {
                window: 0x29a,
                width: 1618,
                height: 1008,
            }
        );

        let mut mn = [0u8; 32];
        mn[0] = EVENT_MAP_NOTIFY;
        mn[8..12].copy_from_slice(&0x0080_0002u32.to_le_bytes());
        mn[12] = 0;
        assert_eq!(
            parse_event(&mn, Some(89)),
            X11Event::MapNotify {
                window: 0x0080_0002,
                override_redirect: false,
            }
        );
    }

    #[tokio::test]
    async fn mock_unix_x11_server_resizes_initial_map_randr_and_skips_override_redirect() {
        let sock_path =
            std::env::temp_dir().join(format!("sq-x11-resize-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock X11 socket");

        const ROOT: u32 = 0x0000_029a;
        const WIN_EXISTING: u32 = 0x0080_0002;
        const WIN_POPUP: u32 = 0x0080_0003;
        const WIN_LATE_MAP: u32 = 0x0080_0004;
        const WIN_VANISHED: u32 = 0x0080_0005;
        const RANDR_OPCODE: u8 = 140;
        const RANDR_EVENT_BASE: u8 = 89;

        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept watcher");

            // 1. Handshake
            let mut setup_req = [0u8; 12];
            sock.read_exact(&mut setup_req).await.expect("read setup");
            assert_eq!(setup_req[0], b'l');
            let (hdr, body) = build_setup_reply(ROOT, 1920, 1080, b"MockXvfb");
            sock.write_all(&hdr).await.unwrap();
            sock.write_all(&body).await.unwrap();
            sock.flush().await.unwrap();

            let mut root_size: (u16, u16) = (1920, 1080);
            let mut children = vec![WIN_EXISTING, WIN_POPUP, WIN_VANISHED];
            let mut seq: u16 = 0;
            let mut configured: Vec<(u32, u16, u16)> = Vec::new();
            let mut focused: Vec<u32> = Vec::new();
            let mut stage = 0u8;
            let mut stage1_trees = 0u8;

            loop {
                let mut req_hdr = [0u8; 4];
                if sock.read_exact(&mut req_hdr).await.is_err() {
                    break;
                }
                seq = seq.wrapping_add(1);
                let op = req_hdr[0];
                let minor = req_hdr[1];
                let words = read_u16_le(&req_hdr, 2) as usize;
                let mut payload = vec![0u8; words * 4 - 4];
                if !payload.is_empty() {
                    sock.read_exact(&mut payload).await.unwrap();
                }

                match op {
                    OP_QUERY_EXTENSION => {
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[8] = 1; // present
                        reply[9] = RANDR_OPCODE;
                        reply[10] = RANDR_EVENT_BASE;
                        sock.write_all(&reply).await.unwrap();
                    }
                    RANDR_OPCODE if minor == RANDR_OP_QUERY_VERSION => {
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[8..12].copy_from_slice(&1u32.to_le_bytes());
                        reply[12..16].copy_from_slice(&5u32.to_le_bytes());
                        sock.write_all(&reply).await.unwrap();
                    }
                    RANDR_OPCODE if minor == RANDR_OP_SELECT_INPUT => {
                        assert_eq!(read_u32_le(&payload, 0), ROOT);
                        assert_eq!(read_u16_le(&payload, 4), RANDR_SCREEN_CHANGE_NOTIFY_MASK);
                    }
                    OP_CHANGE_WINDOW_ATTRIBUTES => {
                        assert_eq!(read_u32_le(&payload, 0), ROOT);
                    }
                    OP_GET_GEOMETRY => {
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[16..18].copy_from_slice(&root_size.0.to_le_bytes());
                        reply[18..20].copy_from_slice(&root_size.1.to_le_bytes());
                        sock.write_all(&reply).await.unwrap();
                    }
                    OP_QUERY_TREE => {
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[4..8].copy_from_slice(&(children.len() as u32).to_le_bytes());
                        reply[16..18].copy_from_slice(&(children.len() as u16).to_le_bytes());
                        sock.write_all(&reply).await.unwrap();
                        for &c in &children {
                            sock.write_all(&c.to_le_bytes()).await.unwrap();
                        }
                        if stage == 1 {
                            stage1_trees += 1;
                            if stage1_trees == 2 {
                                // Both RRScreenChangeNotify and duplicate root ConfigureNotify
                                // have queried the tree (with only 1 ConfigureWindow emitted).
                                // Now emit a GenericEvent (XGE) with extra words + late MapNotify!
                                stage = 2;
                                let mut xge = [0u8; 40];
                                xge[0] = EVENT_GENERIC;
                                xge[4..8].copy_from_slice(&2u32.to_le_bytes()); // 8 extra bytes
                                sock.write_all(&xge).await.unwrap();

                                children.push(WIN_LATE_MAP);
                                let mut mn = [0u8; 32];
                                mn[0] = EVENT_MAP_NOTIFY;
                                mn[8..12].copy_from_slice(&WIN_LATE_MAP.to_le_bytes());
                                mn[12] = 0;
                                sock.write_all(&mn).await.unwrap();
                            }
                        }
                    }
                    OP_GET_WINDOW_ATTRIBUTES => {
                        let win = read_u32_le(&payload, 0);
                        if win == WIN_VANISHED {
                            // Simulate X11 BadWindow error (code 3) for a transient window.
                            let mut err = [0u8; 32];
                            err[0] = PACKET_ERROR;
                            err[1] = 3; // BadWindow
                            err[2..4].copy_from_slice(&seq.to_le_bytes());
                            err[4..8].copy_from_slice(&win.to_le_bytes());
                            err[10] = OP_GET_WINDOW_ATTRIBUTES;
                            sock.write_all(&err).await.unwrap();
                        } else {
                            let mut reply = [0u8; 44];
                            reply[0] = PACKET_REPLY;
                            reply[2..4].copy_from_slice(&seq.to_le_bytes());
                            reply[4..8].copy_from_slice(&3u32.to_le_bytes()); // 12 extra bytes
                            reply[12..14].copy_from_slice(&1u16.to_le_bytes()); // InputOutput
                            reply[26] = 2; // Viewable
                            reply[27] = u8::from(win == WIN_POPUP); // override_redirect for popup
                            sock.write_all(&reply).await.unwrap();
                        }
                    }
                    OP_SET_INPUT_FOCUS => {
                        assert_eq!(minor, REVERT_TO_POINTER_ROOT);
                        let win = read_u32_le(&payload, 0);
                        assert_eq!(read_u32_le(&payload, 4), 0); // CurrentTime
                        focused.push(win);
                        if stage == 3 && configured.len() == 5 && focused.len() == 5 {
                            sock.flush().await.unwrap();
                            break;
                        }
                    }
                    OP_CONFIGURE_WINDOW => {
                        let win = read_u32_le(&payload, 0);
                        let w = read_u32_le(&payload, 16) as u16;
                        let h = read_u32_le(&payload, 20) as u16;
                        configured.push((win, w, h));

                        if stage == 0 && configured.len() == 1 {
                            // Stage 1: HiDPI RRScreenChangeNotify to 3236x2016 + duplicate root ConfigureNotify
                            stage = 1;
                            root_size = (3236, 2016);
                            let mut rr = [0u8; 32];
                            rr[0] = RANDR_EVENT_BASE;
                            rr[12..16].copy_from_slice(&ROOT.to_le_bytes());
                            rr[24..26].copy_from_slice(&3236u16.to_le_bytes());
                            rr[26..28].copy_from_slice(&2016u16.to_le_bytes());
                            sock.write_all(&rr).await.unwrap();

                            // Immediately also emit root ConfigureNotify for same size -> must dedupe!
                            let mut cn = [0u8; 32];
                            cn[0] = EVENT_CONFIGURE_NOTIFY;
                            cn[8..12].copy_from_slice(&ROOT.to_le_bytes());
                            cn[20..22].copy_from_slice(&3236u16.to_le_bytes());
                            cn[22..24].copy_from_slice(&2016u16.to_le_bytes());
                            sock.write_all(&cn).await.unwrap();
                        } else if stage == 2 && configured.len() == 3 {
                            // Stage 3: shrink via root ConfigureNotify to 1618x1008
                            stage = 3;
                            root_size = (1618, 1008);
                            let mut cn = [0u8; 32];
                            cn[0] = EVENT_CONFIGURE_NOTIFY;
                            cn[8..12].copy_from_slice(&ROOT.to_le_bytes());
                            cn[20..22].copy_from_slice(&1618u16.to_le_bytes());
                            cn[22..24].copy_from_slice(&1008u16.to_le_bytes());
                            sock.write_all(&cn).await.unwrap();
                        }
                    }
                    other => panic!("unexpected X11 opcode {other}"),
                }
                sock.flush().await.unwrap();
            }
            (configured, focused)
        });

        let (sd_tx, sd_rx) = watch::channel(false);
        let watcher_path = sock_path.clone();
        let watcher_task = tokio::spawn(async move {
            run_x11_resize_watcher_on_path(&watcher_path, sd_rx).await;
        });

        let (configured, focused) = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("mock X11 server timed out")
            .expect("mock X11 server panicked");

        let _ = sd_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), watcher_task).await;
        let _ = std::fs::remove_file(&sock_path);

        assert_eq!(
            configured,
            vec![
                (WIN_EXISTING, 1920, 1080),
                (WIN_EXISTING, 3236, 2016),
                (WIN_LATE_MAP, 3236, 2016),
                (WIN_EXISTING, 1618, 1008),
                (WIN_LATE_MAP, 1618, 1008),
            ],
            "expected initial sync, deduped HiDPI resize, late MapNotify resize, shrink resize, and zero override-redirect popup resizes"
        );
        assert_eq!(
            focused,
            vec![
                WIN_EXISTING,
                WIN_EXISTING,
                WIN_LATE_MAP,
                WIN_EXISTING,
                WIN_LATE_MAP,
            ],
            "SetInputFocus must track every configured top-level window and skip popups"
        );
    }

    #[tokio::test]
    async fn current_root_size_reads_live_get_geometry_and_falls_back_on_missing_socket() {
        let missing = std::env::temp_dir().join(format!(
            "sq-x11-root-size-missing-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&missing);
        assert_eq!(current_root_size_on_path(&missing).await, None);

        let sock_path =
            std::env::temp_dir().join(format!("sq-x11-root-size-live-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock X11 socket");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept query client");
            let mut setup_req = [0u8; 12];
            sock.read_exact(&mut setup_req).await.unwrap();
            // Setup advertises initial 1920x1080 while live GetGeometry reflects RandR 3240x2016.
            let (hdr, body) = build_setup_reply(0x49, 1920, 1080, b"MockXvfb");
            sock.write_all(&hdr).await.unwrap();
            sock.write_all(&body).await.unwrap();
            sock.flush().await.unwrap();

            let mut req = [0u8; 8];
            sock.read_exact(&mut req).await.unwrap();
            assert_eq!(req[0], OP_GET_GEOMETRY);
            assert_eq!(read_u32_le(&req, 4), 0x49);

            let mut reply = [0u8; 32];
            reply[0] = PACKET_REPLY;
            reply[2..4].copy_from_slice(&1u16.to_le_bytes());
            reply[16..18].copy_from_slice(&3240u16.to_le_bytes());
            reply[18..20].copy_from_slice(&2016u16.to_le_bytes());
            sock.write_all(&reply).await.unwrap();
            sock.flush().await.unwrap();
        });

        let got = current_root_size_on_path(&sock_path).await;
        server.await.unwrap();
        let _ = std::fs::remove_file(&sock_path);
        assert_eq!(got, Some((3240, 2016)));
    }

    #[test]
    fn xtest_fake_input_encoding_and_evdev_button_mapping() {
        assert_eq!(evdev_to_x11_keycode(1), Some(9)); // KEY_ESC
        assert_eq!(evdev_to_x11_keycode(247), Some(255));
        assert_eq!(evdev_to_x11_keycode(248), None);
        assert_eq!(linux_button_to_x11(BTN_LEFT), Some(1));
        assert_eq!(linux_button_to_x11(BTN_MIDDLE), Some(2));
        assert_eq!(linux_button_to_x11(BTN_RIGHT), Some(3));
        assert_eq!(linux_button_to_x11(BTN_SIDE), Some(8));
        assert_eq!(linux_button_to_x11(BTN_EXTRA), Some(9));
        assert_eq!(linux_button_to_x11(999), None);

        let mut tracker = XTestTracker::default();
        let abs = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 640.0,
                y: 360.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: None,
            },
        );
        assert_eq!(abs.len(), 1);
        assert_eq!(abs[0][0], 132);
        assert_eq!(abs[0][1], XTEST_OP_FAKE_INPUT);
        assert_eq!(abs[0][4], X11_MOTION_NOTIFY);
        assert_eq!(abs[0][5], 0); // absolute
        assert_eq!(read_u32_le(&abs[0], 12), 0x49);
        assert_eq!(i16::from_le_bytes([abs[0][24], abs[0][25]]), 640);
        assert_eq!(i16::from_le_bytes([abs[0][26], abs[0][27]]), 360);

        let rel = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::PointerMotionRel {
                console_idx: 0,
                dx: -12.0,
                dy: 25.0,
            },
        );
        assert_eq!(rel[0][4], X11_MOTION_NOTIFY);
        assert_eq!(rel[0][5], 1); // relative
        assert_eq!(i16::from_le_bytes([rel[0][24], rel[0][25]]), -12);
        assert_eq!(i16::from_le_bytes([rel[0][26], rel[0][27]]), 25);

        let down_btn = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::PointerButton {
                console_idx: 0,
                linux_button: BTN_RIGHT,
                pressed: true,
            },
        );
        assert_eq!((down_btn[0][4], down_btn[0][5]), (X11_BUTTON_PRESS, 3));

        let down_key = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            },
        );
        assert_eq!((down_key[0][4], down_key[0][5]), (X11_KEY_PRESS, 38));

        let wheel = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::PointerAxis {
                console_idx: 0,
                vertical_steps: -1,
                horizontal_steps: 1,
            },
        );
        assert_eq!(wheel.len(), 4);
        assert_eq!((wheel[0][4], wheel[0][5]), (X11_BUTTON_PRESS, 4));
        assert_eq!((wheel[1][4], wheel[1][5]), (X11_BUTTON_RELEASE, 4));
        assert_eq!((wheel[2][4], wheel[2][5]), (X11_BUTTON_PRESS, 7));
        assert_eq!((wheel[3][4], wheel[3][5]), (X11_BUTTON_RELEASE, 7));

        // ReleaseAll must release both held button (3) and held key (38).
        let released = tracker.encode_input_event(132, 0x49, &InputEvent::ReleaseAll);
        assert_eq!(released.len(), 2);
        assert_eq!((released[0][4], released[0][5]), (X11_BUTTON_RELEASE, 3));
        assert_eq!((released[1][4], released[1][5]), (X11_KEY_RELEASE, 38));
    }

    #[tokio::test]
    async fn get_image_assembles_multiple_256_row_bands_into_bgra() {
        let (client_stream, mut server_stream) = UnixStream::pair().expect("unix pair");
        let w: u16 = 4;
        let h: u16 = 300; // 256 + 44 -> 2 GetImage bands

        let server = tokio::spawn(async move {
            let mut setup_req = [0u8; 12];
            server_stream.read_exact(&mut setup_req).await.unwrap();
            let (hdr, body) = build_setup_reply(0x49, w, h, b"MockXvfb");
            server_stream.write_all(&hdr).await.unwrap();
            server_stream.write_all(&body).await.unwrap();
            server_stream.flush().await.unwrap();

            for (seq, expected_y, expected_h, fill) in
                [(1u16, 0i16, 256u16, 0x11u8), (2, 256, 44, 0x22)]
            {
                let mut req = [0u8; 20];
                server_stream.read_exact(&mut req).await.unwrap();
                assert_eq!(req[0], OP_GET_IMAGE);
                assert_eq!(req[1], IMAGE_FORMAT_ZPIXMAP);
                assert_eq!(read_u32_le(&req, 4), 0x49);
                assert_eq!(i16::from_le_bytes([req[10], req[11]]), expected_y);
                assert_eq!(read_u16_le(&req, 12), w);
                assert_eq!(read_u16_le(&req, 14), expected_h);

                let band_bytes = usize::from(w) * usize::from(expected_h) * 4;
                let mut reply = [0u8; 32];
                reply[0] = PACKET_REPLY;
                reply[1] = 24; // depth 24
                reply[2..4].copy_from_slice(&seq.to_le_bytes());
                reply[4..8].copy_from_slice(&((band_bytes / 4) as u32).to_le_bytes());
                server_stream.write_all(&reply).await.unwrap();
                server_stream
                    .write_all(&vec![fill; band_bytes])
                    .await
                    .unwrap();
                server_stream.flush().await.unwrap();
            }
        });

        let mut conn = X11Conn::new(client_stream);
        let (_tx, mut rx) = watch::channel(false);
        let setup = conn.handshake(&mut rx).await.unwrap().unwrap();
        let pixels = conn
            .get_image_bgra(setup.root, w, h, &mut rx)
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();

        let band0 = usize::from(w) * 256 * 4;
        let band1 = usize::from(w) * 44 * 4;
        assert_eq!(pixels.len(), band0 + band1);
        assert!(pixels[..band0].iter().all(|&b| b == 0x11));
        assert!(pixels[band0..].iter().all(|&b| b == 0x22));
    }

    #[test]
    fn held_and_repeated_backspace_emits_presses_and_releases_cleanly() {
        let mut tracker = XTestTracker::default();
        // evdev KEY_BACKSPACE (14) -> X11 keycode 22 (14 + 8).
        for _ in 0..3 {
            let down = tracker.encode_input_event(
                132,
                0x49,
                &InputEvent::Key {
                    evdev_code: 14,
                    pressed: true,
                },
            );
            assert_eq!(down.len(), 1);
            assert_eq!((down[0][4], down[0][5]), (X11_KEY_PRESS, 22));
        }

        // Explicit keyup releases Backspace and clears held tracker.
        let up = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Key {
                evdev_code: 14,
                pressed: false,
            },
        );
        assert_eq!(up.len(), 1);
        assert_eq!((up[0][4], up[0][5]), (X11_KEY_RELEASE, 22));
        assert!(!tracker.has_held());

        // Held Backspace released on blur/disconnect via ReleaseAll.
        let _ = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Key {
                evdev_code: 14,
                pressed: true,
            },
        );
        assert!(tracker.has_held());
        let released = tracker.encode_input_event(132, 0x49, &InputEvent::ReleaseAll);
        assert_eq!(released.len(), 1);
        assert_eq!((released[0][4], released[0][5]), (X11_KEY_RELEASE, 22));
        assert!(!tracker.has_held());
    }

    #[test]
    fn xtest_touch_slot0_maps_to_motion_and_left_button() {
        let mut tracker = XTestTracker::default();
        let begin = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Begin,
                slot: 0,
                x: 120.0,
                y: 240.0,
                surface_w: 1280,
                surface_h: 720,
            },
        );
        assert_eq!(begin.len(), 2);
        assert_eq!((begin[0][4], begin[0][5]), (X11_MOTION_NOTIFY, 0));
        assert_eq!(i16::from_le_bytes([begin[0][24], begin[0][25]]), 120);
        assert_eq!(i16::from_le_bytes([begin[0][26], begin[0][27]]), 240);
        assert_eq!((begin[1][4], begin[1][5]), (X11_BUTTON_PRESS, 1));
        assert!(tracker.has_held());

        let update = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Update,
                slot: 0,
                x: 180.0,
                y: 260.0,
                surface_w: 1280,
                surface_h: 720,
            },
        );
        assert_eq!(update.len(), 1);
        assert_eq!((update[0][4], update[0][5]), (X11_MOTION_NOTIFY, 0));

        // Secondary touch slots are ignored without corrupting slot-0 button state.
        let slot1 = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Begin,
                slot: 1,
                x: 300.0,
                y: 300.0,
                surface_w: 1280,
                surface_h: 720,
            },
        );
        assert!(slot1.is_empty());

        let end = tracker.encode_input_event(
            132,
            0x49,
            &InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::End,
                slot: 0,
                x: 180.0,
                y: 260.0,
                surface_w: 1280,
                surface_h: 720,
            },
        );
        assert_eq!(end.len(), 2);
        assert_eq!((end[0][4], end[0][5]), (X11_MOTION_NOTIFY, 0));
        assert_eq!((end[1][4], end[1][5]), (X11_BUTTON_RELEASE, 1));
        assert!(!tracker.has_held());
    }

    #[tokio::test]
    async fn x11_automation_bridge_captures_frames_and_routes_xtest_input_end_to_end() {
        use std::sync::atomic::{AtomicU8, Ordering};

        let sock_path =
            std::env::temp_dir().join(format!("sq-x11-backend-e2e-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind mock X11 socket");

        const ROOT: u32 = 0x0000_0055;
        const XTEST_OPCODE: u8 = 132;
        const W: u16 = 8;
        const H: u16 = 4;

        let fill_byte = Arc::new(AtomicU8::new(0x2A));
        let fill_srv = Arc::clone(&fill_byte);
        let (xtest_tx, mut xtest_rx) = mpsc::channel::<(u8, u8, i16, i16)>(32);

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept x11 bridge");
            let mut setup_req = [0u8; 12];
            sock.read_exact(&mut setup_req).await.unwrap();
            let (hdr, body) = build_setup_reply(ROOT, W, H, b"MockXvfb");
            sock.write_all(&hdr).await.unwrap();
            sock.write_all(&body).await.unwrap();
            sock.flush().await.unwrap();

            let mut seq: u16 = 0;
            loop {
                let mut req_hdr = [0u8; 4];
                if sock.read_exact(&mut req_hdr).await.is_err() {
                    break;
                }
                seq = seq.wrapping_add(1);
                let op = req_hdr[0];
                let minor = req_hdr[1];
                let words = read_u16_le(&req_hdr, 2) as usize;
                let mut payload = vec![0u8; words * 4 - 4];
                if !payload.is_empty() && sock.read_exact(&mut payload).await.is_err() {
                    break;
                }
                match op {
                    OP_QUERY_EXTENSION => {
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[8] = 1;
                        reply[9] = XTEST_OPCODE;
                        sock.write_all(&reply).await.unwrap();
                        sock.flush().await.unwrap();
                    }
                    OP_GET_GEOMETRY => {
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[16..18].copy_from_slice(&W.to_le_bytes());
                        reply[18..20].copy_from_slice(&H.to_le_bytes());
                        sock.write_all(&reply).await.unwrap();
                        sock.flush().await.unwrap();
                    }
                    OP_GET_IMAGE => {
                        let req_w = read_u16_le(&payload, 8);
                        let req_h = read_u16_le(&payload, 10);
                        let band_bytes = usize::from(req_w) * usize::from(req_h) * 4;
                        let mut reply = [0u8; 32];
                        reply[0] = PACKET_REPLY;
                        reply[1] = 24;
                        reply[2..4].copy_from_slice(&seq.to_le_bytes());
                        reply[4..8].copy_from_slice(&((band_bytes / 4) as u32).to_le_bytes());
                        let px = vec![fill_srv.load(Ordering::Relaxed); band_bytes];
                        sock.write_all(&reply).await.unwrap();
                        sock.write_all(&px).await.unwrap();
                        sock.flush().await.unwrap();
                    }
                    XTEST_OPCODE if minor == XTEST_OP_FAKE_INPUT => {
                        let ev_type = payload[0];
                        let detail = payload[1];
                        let rx = i16::from_le_bytes([payload[20], payload[21]]);
                        let ry = i16::from_le_bytes([payload[22], payload[23]]);
                        let _ = xtest_tx.send((ev_type, detail, rx, ry)).await;
                    }
                    other => panic!("unexpected X11 opcode {other}"),
                }
            }
        });

        let refresh = Arc::new(Notify::new());
        let hub = Arc::new(FrameSnapshotHub::with_on_demand_refresh(Arc::clone(
            &refresh,
        )));
        let (input_tx, input_rx) = mpsc::channel(32);
        let (sd_tx, sd_rx) = watch::channel(false);

        let bridge_path = sock_path.clone();
        let bridge_hub = Arc::clone(&hub);
        let bridge_task = tokio::spawn(async move {
            run_x11_automation_bridge_on_path(
                &bridge_path,
                bridge_hub,
                refresh,
                input_rx,
                None,
                sd_rx,
            )
            .await;
        });

        // 1. Initial frame is populated automatically on attach.
        for _ in 0..50 {
            if hub.frame_seq() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let snap1 = hub.snapshot().expect("initial X11 snapshot");
        assert_eq!((snap1.width, snap1.height), (u32::from(W), u32::from(H)));
        assert!(snap1.pixels.iter().all(|&b| b == 0x2A));

        // 2. On-demand refresh captures updated framebuffer pixels.
        fill_byte.store(0x7C, Ordering::Relaxed);
        hub.request_refresh(Duration::from_secs(1)).await;
        let snap2 = hub.snapshot().expect("refreshed X11 snapshot");
        assert!(snap2.frame_seq > snap1.frame_seq);
        assert!(snap2.pixels.iter().all(|&b| b == 0x7C));

        // 3. Input events (move, click, scroll, key, release_all) route through XTEST.
        input_tx
            .send(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 4.0,
                y: 2.0,
                surface_w: 8,
                surface_h: 4,
                delta: None,
            })
            .await
            .unwrap();
        input_tx
            .send(InputEvent::PointerButton {
                console_idx: 0,
                linux_button: BTN_LEFT,
                pressed: true,
            })
            .await
            .unwrap();
        input_tx
            .send(InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            })
            .await
            .unwrap();
        input_tx.send(InputEvent::ReleaseAll).await.unwrap();

        let mut received = Vec::new();
        for _ in 0..5 {
            received.push(
                tokio::time::timeout(Duration::from_secs(1), xtest_rx.recv())
                    .await
                    .expect("xtest packet timeout")
                    .expect("xtest channel open"),
            );
        }
        assert_eq!(received[0], (X11_MOTION_NOTIFY, 0, 4, 2));
        assert_eq!(received[1], (X11_BUTTON_PRESS, 1, 0, 0));
        assert_eq!(received[2], (X11_KEY_PRESS, 38, 0, 0));
        assert_eq!(received[3], (X11_BUTTON_RELEASE, 1, 0, 0));
        assert_eq!(received[4], (X11_KEY_RELEASE, 38, 0, 0));

        // 4. Active waiter (stream/settle/builtin MJPEG) triggers periodic refresh automatically.
        let before_seq = hub.frame_seq();
        fill_byte.store(0xBB, Ordering::Relaxed);
        {
            let _waiter = hub.acquire_waiter();
            for _ in 0..30 {
                if hub.frame_seq() > before_seq {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let snap3 = hub.snapshot().expect("periodic refresh snapshot");
        assert!(snap3.frame_seq > before_seq);
        assert!(snap3.pixels.iter().all(|&b| b == 0xBB));

        let _ = sd_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), bridge_task).await;
        server.abort();
        let _ = std::fs::remove_file(&sock_path);
    }
}
