// SPDX-License-Identifier: MPL-2.0
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![forbid(unsafe_code)]

//! Clean-room MPL-2.0 IPC adapter for `BACKEND=panel` (`PANEL_PROTOCOL=idfb`).
//!
//! Speaks little-endian binary display/input frames exclusively over a local
//! Unix domain socket (`PANEL_SOCKET`, mode `0600` for bound sockets; zero TCP
//! wildcard listeners):
//! - Ingress (16-byte LE headers):
//!   - `IDFB` (`0x42464449`): `[magic, width, height, seq]` + `width * height * 4` RGBA bytes (swizzled to BGRA on ingest).
//!   - `IDPW` (`0x57504449`): `[magic, on, refresh_hz, slider_plus_one]` panel power state.
//! - Egress:
//!   - `IDTC` (`0x43544449`, 20 B): normalized touch event (`[magic, finger, phase, x_f32, y_f32]`).
//!   - `IDTM` (`0x4D544449`, 20 B): optional touch timestamp (`[magic, time_ns_lo, time_ns_hi, 0, 0]`).
//!   - `IDKY` (`0x594B4449`, 20 B): HID key event (`[magic, page, usage, down, 0]`).
//!   - `IDNP` (`0x504E4449`, 20 B): skip GPU-host-shown frames toggle (`[magic, skip_gpu_frames, 0, 0, 0]`; copied software frames are still sent per `hostlink.h`).
//!   - `IDPW` (`0x57504449`, 16 B): power state control (`[magic, on, refresh_hz, slider_plus_one]`).

use std::fmt;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::automation::{AutomationServerConfig, FrameSnapshotHub};
use crate::config::Config;
use crate::mobile_console::{MobileConsoleConfig, run_mobile_console};
use crate::types::{InputEvent, TouchKind};

/// 4-byte ASCII little-endian magic constants for the `idfb` panel wire protocol.
pub const MAGIC_IDFB: u32 = 0x4246_4449; // "IDFB"
pub const MAGIC_IDPW: u32 = 0x5750_4449; // "IDPW"
pub const MAGIC_IDTC: u32 = 0x4354_4449; // "IDTC"
pub const MAGIC_IDTM: u32 = 0x4D54_4449; // "IDTM"
pub const MAGIC_IDKY: u32 = 0x594B_4449; // "IDKY"
pub const MAGIC_IDNP: u32 = 0x504E_4449; // "IDNP"

/// Size of server-to-client headers (`IDFB`, `IDPW`, and unknown control records).
pub const HEADER_SIZE: usize = 16;
/// Size of client-to-server input/control records (`IDTC`, `IDTM`, `IDKY`, `IDNP`).
pub const PACKET_SIZE: usize = 20;

/// Safety bounds for incoming `IDFB` frames (max 4096×4096 BGRA = 64 MiB).
pub const MAX_FRAME_WIDTH: u32 = 4096;
pub const MAX_FRAME_HEIGHT: u32 = 4096;
pub const MAX_FRAME_BYTES: usize = (MAX_FRAME_WIDTH as usize) * (MAX_FRAME_HEIGHT as usize) * 4;

/// `IDTC` touch phase values.
pub const TOUCH_DOWN: u32 = 0;
pub const TOUCH_MOVE: u32 = 1;
pub const TOUCH_UP: u32 = 2;
pub const TOUCH_CANCEL: u32 = 3;

/// HID usage pages and usages emitted over `IDKY`.
pub const HID_PAGE_KEYBOARD: u32 = 0x07;
pub const HID_PAGE_TELEPHONY: u32 = 0x0B;
pub const HID_PAGE_CONSUMER: u32 = 0x0C;

pub const HID_USAGE_POWER: u32 = 0x30;
pub const HID_USAGE_HOME: u32 = 0x40;
pub const HID_USAGE_MUTE: u32 = 0xE2;
pub const HID_USAGE_VOL_UP: u32 = 0xE9;
pub const HID_USAGE_VOL_DOWN: u32 = 0xEA;
pub const HID_USAGE_PLAY_PAUSE: u32 = 0xCD;
pub const HID_USAGE_AC_BACK: u32 = 0x0224;
pub const HID_USAGE_MENU: u32 = 0x0040;
pub const HID_USAGE_RINGER: u32 = 0x2E;

/// Idle demand poll cadence for `IDNP` pause/resume transitions.
const IDNP_CHECK_INTERVAL: Duration = Duration::from_millis(200);
const RECONNECT_INITIAL: Duration = Duration::from_millis(250);
const RECONNECT_MAX: Duration = Duration::from_secs(2);

/// Panel wire protocol selector (`PANEL_PROTOCOL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelProtocol {
    #[default]
    Idfb,
}

impl PanelProtocol {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "idfb" => Ok(Self::Idfb),
            other => Err(format!("PANEL_PROTOCOL {other:?} must be \"idfb\"")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idfb => "idfb",
        }
    }
}

impl fmt::Display for PanelProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Decoded 16-byte little-endian header from the panel server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerHeader {
    pub magic: u32,
    pub a: u32,
    pub b: u32,
    pub c: u32,
}

/// Typed representation of recognized server-to-client messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerMessage {
    /// `IDFB` framebuffer push (`width`, `height`, `seq`).
    Frame { width: u32, height: u32, seq: u32 },
    /// `IDPW` power status notification.
    Power {
        on: bool,
        refresh_hz: u32,
        slider_plus_one: u32,
    },
    /// Unrecognized 16-byte control record (safely skipped).
    Unknown(ServerHeader),
}

/// Encoded egress packet destined for the panel Unix socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelPacket {
    /// 20-byte `IDTC`, `IDTM`, `IDKY`, or `IDNP` packet.
    Record20([u8; PACKET_SIZE]),
    /// 16-byte `IDPW` power control packet.
    Header16([u8; HEADER_SIZE]),
}

impl PanelPacket {
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Record20(b) => b.as_slice(),
            Self::Header16(b) => b.as_slice(),
        }
    }
}

/// Decodes a 16-byte little-endian server header.
pub fn decode_server_header(buf: &[u8; HEADER_SIZE]) -> ServerHeader {
    ServerHeader {
        magic: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
        a: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
        b: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        c: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
    }
}

/// Interprets a decoded [`ServerHeader`] into a validated [`ServerMessage`].
pub fn parse_server_message(hdr: ServerHeader) -> Result<ServerMessage, String> {
    match hdr.magic {
        MAGIC_IDFB => {
            validate_frame_dims(hdr.a, hdr.b)?;
            Ok(ServerMessage::Frame {
                width: hdr.a,
                height: hdr.b,
                seq: hdr.c,
            })
        }
        MAGIC_IDPW => Ok(ServerMessage::Power {
            on: hdr.a != 0,
            refresh_hz: hdr.b,
            slider_plus_one: hdr.c,
        }),
        _ => Ok(ServerMessage::Unknown(hdr)),
    }
}

/// Validates `IDFB` frame dimensions and returns exact BGRA byte length.
pub fn validate_frame_dims(width: u32, height: u32) -> Result<usize, String> {
    if width == 0 || height == 0 || width > MAX_FRAME_WIDTH || height > MAX_FRAME_HEIGHT {
        return Err(format!(
            "IDFB dimensions {width}x{height} out of bounds (1..={MAX_FRAME_WIDTH} x 1..={MAX_FRAME_HEIGHT})"
        ));
    }
    let bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "IDFB frame byte count overflow".to_string())?;
    if bytes > MAX_FRAME_BYTES {
        return Err(format!(
            "IDFB frame payload {bytes} bytes exceeds limit {MAX_FRAME_BYTES}"
        ));
    }
    Ok(bytes)
}

/// Encodes a 16-byte LE `IDFB` header.
pub fn encode_idfb_header(width: u32, height: u32, seq: u32) -> [u8; HEADER_SIZE] {
    let mut b = [0u8; HEADER_SIZE];
    b[0..4].copy_from_slice(&MAGIC_IDFB.to_le_bytes());
    b[4..8].copy_from_slice(&width.to_le_bytes());
    b[8..12].copy_from_slice(&height.to_le_bytes());
    b[12..16].copy_from_slice(&seq.to_le_bytes());
    b
}

/// Encodes a 16-byte LE `IDPW` power state packet.
pub fn encode_idpw(on: bool, refresh_hz: u32, slider_plus_one: u32) -> [u8; HEADER_SIZE] {
    let mut b = [0u8; HEADER_SIZE];
    b[0..4].copy_from_slice(&MAGIC_IDPW.to_le_bytes());
    b[4..8].copy_from_slice(&(u32::from(on)).to_le_bytes());
    b[8..12].copy_from_slice(&refresh_hz.to_le_bytes());
    b[12..16].copy_from_slice(&slider_plus_one.to_le_bytes());
    b
}

/// Encodes a 20-byte LE `IDNP` GPU-frame-skip packet.
///
/// Per `kernel/hostlink.h`, `skip_gpu_frames = true` writes word 1 = `1`
/// (omit frames already shown by the GPU host display link; copied software
/// frames are still delivered) and `false` writes word 1 = `0` (all frames).
pub fn encode_idnp(paused: bool) -> [u8; PACKET_SIZE] {
    let mut b = [0u8; PACKET_SIZE];
    b[0..4].copy_from_slice(&MAGIC_IDNP.to_le_bytes());
    b[4..8].copy_from_slice(&(u32::from(paused)).to_le_bytes());
    b
}

fn clamp_unit(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Encodes a 20-byte LE `IDTC` touch packet with normalized coordinates `[0.0, 1.0]`.
pub fn encode_idtc(finger: u32, phase: u32, x: f32, y: f32) -> [u8; PACKET_SIZE] {
    let mut b = [0u8; PACKET_SIZE];
    b[0..4].copy_from_slice(&MAGIC_IDTC.to_le_bytes());
    b[4..8].copy_from_slice(&finger.to_le_bytes());
    b[8..12].copy_from_slice(&phase.to_le_bytes());
    b[12..16].copy_from_slice(&clamp_unit(x).to_bits().to_le_bytes());
    b[16..20].copy_from_slice(&clamp_unit(y).to_bits().to_le_bytes());
    b
}

/// Encodes a 20-byte LE `IDTM` touch timestamp packet.
pub fn encode_idtm(time_ns: u64) -> [u8; PACKET_SIZE] {
    let mut b = [0u8; PACKET_SIZE];
    b[0..4].copy_from_slice(&MAGIC_IDTM.to_le_bytes());
    b[4..12].copy_from_slice(&time_ns.to_le_bytes());
    b
}

/// Encodes a 20-byte LE `IDKY` HID key packet.
pub fn encode_idky(page: u32, usage: u32, down: bool) -> [u8; PACKET_SIZE] {
    let mut b = [0u8; PACKET_SIZE];
    b[0..4].copy_from_slice(&MAGIC_IDKY.to_le_bytes());
    b[4..8].copy_from_slice(&page.to_le_bytes());
    b[8..12].copy_from_slice(&usage.to_le_bytes());
    b[12..16].copy_from_slice(&(u32::from(down)).to_le_bytes());
    b
}

/// Converts a [`TouchKind`] into the `IDTC` phase integer.
pub fn touch_kind_to_phase(kind: TouchKind) -> u32 {
    match kind {
        TouchKind::Begin => TOUCH_DOWN,
        TouchKind::Update => TOUCH_MOVE,
        TouchKind::End => TOUCH_UP,
        TouchKind::Cancel => TOUCH_CANCEL,
    }
}

/// Maps a Linux `evdev` keycode to a `(hid_page, hid_usage)` pair for `IDKY`.
pub fn evdev_to_hid(evdev_code: u32) -> Option<(u32, u32)> {
    // Consumer / mobile hardware buttons.
    match evdev_code {
        116 | 142 | 143 => return Some((HID_PAGE_CONSUMER, HID_USAGE_POWER)), // POWER / SLEEP / WAKEUP
        172 => return Some((HID_PAGE_CONSUMER, HID_USAGE_HOME)),              // HOMEPAGE
        158 => return Some((HID_PAGE_CONSUMER, HID_USAGE_AC_BACK)),           // BACK
        139 => return Some((HID_PAGE_CONSUMER, HID_USAGE_MENU)),              // MENU
        580 => return Some((HID_PAGE_CONSUMER, HID_USAGE_MENU)),              // APPSELECT / RECENTS
        115 => return Some((HID_PAGE_CONSUMER, HID_USAGE_VOL_UP)),            // VOLUMEUP
        114 => return Some((HID_PAGE_CONSUMER, HID_USAGE_VOL_DOWN)),          // VOLUMEDOWN
        113 => return Some((HID_PAGE_CONSUMER, HID_USAGE_MUTE)),              // MUTE
        164 => return Some((HID_PAGE_CONSUMER, HID_USAGE_PLAY_PAUSE)),        // PLAYPAUSE
        _ => {}
    }
    // Common USB HID Keyboard/Keypad page (0x07) usages for text & navigation.
    let kbd_usage = match evdev_code {
        30 => 0x04,  // A
        48 => 0x05,  // B
        46 => 0x06,  // C
        32 => 0x07,  // D
        18 => 0x08,  // E
        33 => 0x09,  // F
        34 => 0x0A,  // G
        35 => 0x0B,  // H
        23 => 0x0C,  // I
        36 => 0x0D,  // J
        37 => 0x0E,  // K
        38 => 0x0F,  // L
        50 => 0x10,  // M
        49 => 0x11,  // N
        24 => 0x12,  // O
        25 => 0x13,  // P
        16 => 0x14,  // Q
        19 => 0x15,  // R
        31 => 0x16,  // S
        20 => 0x17,  // T
        22 => 0x18,  // U
        47 => 0x19,  // V
        17 => 0x1A,  // W
        45 => 0x1B,  // X
        21 => 0x1C,  // Y
        44 => 0x1D,  // Z
        2 => 0x1E,   // 1
        3 => 0x1F,   // 2
        4 => 0x20,   // 3
        5 => 0x21,   // 4
        6 => 0x22,   // 5
        7 => 0x23,   // 6
        8 => 0x24,   // 7
        9 => 0x25,   // 8
        10 => 0x26,  // 9
        11 => 0x27,  // 0
        28 => 0x28,  // ENTER
        1 => 0x29,   // ESC
        14 => 0x2A,  // BACKSPACE
        15 => 0x2B,  // TAB
        57 => 0x2C,  // SPACE
        12 => 0x2D,  // MINUS
        13 => 0x2E,  // EQUAL
        26 => 0x2F,  // LEFTBRACE
        27 => 0x30,  // RIGHTBRACE
        43 => 0x31,  // BACKSLASH
        39 => 0x33,  // SEMICOLON
        40 => 0x34,  // APOSTROPHE
        41 => 0x35,  // GRAVE
        51 => 0x36,  // COMMA
        52 => 0x37,  // DOT
        53 => 0x38,  // SLASH
        111 => 0x4C, // DELETE
        106 => 0x4F, // RIGHT
        105 => 0x50, // LEFT
        108 => 0x51, // DOWN
        103 => 0x52, // UP
        29 => 0xE0,  // LEFTCTRL
        42 => 0xE1,  // LEFTSHIFT
        56 => 0xE2,  // LEFTALT
        125 => 0xE3, // LEFTMETA
        97 => 0xE4,  // RIGHTCTRL
        54 => 0xE5,  // RIGHTSHIFT
        100 => 0xE6, // RIGHTALT
        126 => 0xE7, // RIGHTMETA
        _ => return None,
    };
    Some((HID_PAGE_KEYBOARD, kbd_usage))
}

/// Converts an [`InputEvent`] into zero or more panel wire packets.
pub fn input_event_to_packets(ev: &InputEvent) -> Vec<PanelPacket> {
    match ev {
        InputEvent::Touch {
            kind,
            slot,
            x,
            y,
            surface_w,
            surface_h,
            ..
        } => {
            let nx = if *surface_w > 0 {
                (*x / (*surface_w as f64)) as f32
            } else {
                *x as f32
            };
            let ny = if *surface_h > 0 {
                (*y / (*surface_h as f64)) as f32
            } else {
                *y as f32
            };
            let finger = (*slot).min(u32::MAX as u64) as u32;
            vec![PanelPacket::Record20(encode_idtc(
                finger,
                touch_kind_to_phase(*kind),
                nx,
                ny,
            ))]
        }
        InputEvent::Key {
            evdev_code,
            pressed,
        } => {
            if let Some((page, usage)) = evdev_to_hid(*evdev_code) {
                vec![PanelPacket::Record20(encode_idky(page, usage, *pressed))]
            } else {
                Vec::new()
            }
        }
        InputEvent::ReleaseAll => {
            // Emit a cancel on slot 0 to clear any latched touch state.
            vec![PanelPacket::Record20(encode_idtc(
                0,
                TOUCH_CANCEL,
                0.0,
                0.0,
            ))]
        }
        _ => Vec::new(),
    }
}

/// Tracks `IDNP` transitions (`hostlink.h`: skip GPU-host-shown frames when
/// `subscriber_count == 0 && active_waiters == 0`, request all frames when
/// observed), emitting packets only when state changes.
#[derive(Debug, Clone, Copy)]
pub struct IdnpController {
    paused: Option<bool>,
}

impl Default for IdnpController {
    fn default() -> Self {
        Self::new()
    }
}

impl IdnpController {
    pub const fn new() -> Self {
        Self { paused: None }
    }

    /// Computes whether frame delivery should be paused given current demand.
    pub const fn desired_paused(subscribers: usize, active_waiters: usize) -> bool {
        subscribers == 0 && active_waiters == 0
    }

    /// Returns `Some(idnp_packet)` when the desired pause state changed (or on
    /// initial sync after connect).
    pub fn poll(&mut self, subscribers: usize, active_waiters: usize) -> Option<[u8; PACKET_SIZE]> {
        let want = Self::desired_paused(subscribers, active_waiters);
        if self.paused == Some(want) {
            return None;
        }
        self.paused = Some(want);
        Some(encode_idnp(want))
    }

    /// Resets cached state after a reconnect so the next `poll` sends an
    /// explicit initial `IDNP` frame.
    pub fn reset(&mut self) {
        self.paused = None;
    }

    pub const fn is_paused(&self) -> bool {
        matches!(self.paused, Some(true))
    }
}

/// Validates that `PANEL_SOCKET` is a local Unix socket path (no TCP wildcards,
/// no NUL bytes, non-empty).
pub fn validate_panel_socket_path(path: &Path) -> Result<(), String> {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty() {
        return Err("PANEL_SOCKET must not be empty".to_string());
    }
    if raw.contains(&0) {
        return Err("PANEL_SOCKET must not contain NUL bytes".to_string());
    }
    if let Some(s) = path.to_str()
        && (s.contains("://") || s.starts_with("0.0.0.0:") || s.starts_with("[::]:"))
    {
        return Err(format!(
            "PANEL_SOCKET {s:?} must be a local Unix socket path, not a TCP address"
        ));
    }
    Ok(())
}

/// Binds a `0600` Unix domain socket listener for panel IPC, refusing symlinks
/// or non-socket files at `path` (never listens on TCP wildcards).
pub fn bind_panel_unix_listener(path: &Path) -> Result<UnixListener, String> {
    validate_panel_socket_path(path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("create PANEL_SOCKET parent {parent:?}: {e}"))?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || meta.file_type().is_dir() {
                return Err(format!(
                    "PANEL_SOCKET {path:?} refuses symlink or directory"
                ));
            }
            fs::remove_file(path)
                .map_err(|e| format!("remove stale PANEL_SOCKET {path:?}: {e}"))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("stat PANEL_SOCKET {path:?}: {e}")),
    }
    let listener =
        UnixListener::bind(path).map_err(|e| format!("bind PANEL_SOCKET {path:?}: {e}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 PANEL_SOCKET {path:?}: {e}"))?;
    Ok(listener)
}

/// Shared runtime power telemetry updated by `IDPW` messages.
#[derive(Debug, Default)]
pub struct PanelPowerState {
    pub on: AtomicBool,
    pub refresh_hz: AtomicU32,
}

impl PanelPowerState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            on: AtomicBool::new(true),
            refresh_hz: AtomicU32::new(60),
        })
    }

    pub fn update(&self, on: bool, refresh_hz: u32) {
        self.on.store(on, Ordering::Release);
        self.refresh_hz.store(refresh_hz, Ordering::Release);
    }

    pub fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }
}

/// Connects to `PANEL_SOCKET` with reconnect backoff, pushing `IDFB` frames into
/// `hub`, toggling `IDNP` idle pause based on `subscriber_count` and
/// `hub.active_waiters()`, and forwarding `input_rx` as `IDTC`/`IDKY`/`IDPW`.
pub async fn run_panel_client(
    socket_path: PathBuf,
    hub: Arc<FrameSnapshotHub>,
    mut input_rx: mpsc::Receiver<InputEvent>,
    subscriber_count: Arc<AtomicUsize>,
    power_state: Arc<PanelPowerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = RECONNECT_INITIAL;
    let mut idnp = IdnpController::new();

    while !*shutdown.borrow() {
        let stream = match UnixStream::connect(&socket_path).await {
            Ok(s) => {
                backoff = RECONNECT_INITIAL;
                info!(
                    target: "panel_idfb",
                    socket = %socket_path.display(),
                    "connected to IDFB panel socket"
                );
                s
            }
            Err(err) => {
                debug!(
                    target: "panel_idfb",
                    socket = %socket_path.display(),
                    err = %err,
                    "panel socket unavailable; retrying"
                );
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown.changed() => break,
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
                continue;
            }
        };

        idnp.reset();
        let (mut reader, mut writer) = stream.into_split();

        // Sync initial IDNP pause state immediately on connect.
        if let Some(pkt) = idnp.poll(
            subscriber_count.load(Ordering::Acquire),
            hub.active_waiters(),
        ) && writer.write_all(&pkt).await.is_err()
        {
            continue;
        }

        let mut hdr_buf = [0u8; HEADER_SIZE];
        let mut idnp_tick = tokio::time::interval(IDNP_CHECK_INTERVAL);
        idnp_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                read_res = reader.read_exact(&mut hdr_buf) => {
                    match read_res {
                        Ok(_) => {
                            let hdr = decode_server_header(&hdr_buf);
                            match parse_server_message(hdr) {
                                Ok(ServerMessage::Frame { width, height, .. }) => {
                                    let len = match validate_frame_dims(width, height) {
                                        Ok(n) => n,
                                        Err(e) => {
                                            warn!(target: "panel_idfb", err = %e, "invalid IDFB header");
                                            break;
                                        }
                                    };
                                    let mut payload = vec![0u8; len];
                                    if let Err(e) = reader.read_exact(&mut payload).await {
                                        debug!(target: "panel_idfb", err = %e, "IDFB payload read ended");
                                        break;
                                    }
                                    // `IDFB` wire pixels are RGBA; `FrameSnapshotHub` stores BGRA.
                                    for px in payload.as_chunks_mut::<4>().0 {
                                        px.swap(0, 2);
                                    }
                                    if let Err(e) = hub.update_full_bgra_owned(width, height, payload) {
                                        warn!(target: "panel_idfb", err = %e, "hub frame update failed");
                                    }
                                }
                                Ok(ServerMessage::Power { on, refresh_hz, .. }) => {
                                    power_state.update(on, refresh_hz);
                                    debug!(target: "panel_idfb", on, refresh_hz, "panel power state updated");
                                }
                                Ok(ServerMessage::Unknown(_)) => {}
                                Err(e) => {
                                    warn!(target: "panel_idfb", err = %e, "invalid panel message");
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            debug!(target: "panel_idfb", err = %e, "panel socket read closed");
                            break;
                        }
                    }
                }
                ev = input_rx.recv() => {
                    let Some(ev) = ev else {
                        return;
                    };
                    let packets = input_event_to_packets(&ev);
                    let mut write_failed = false;
                    for pkt in packets {
                        if writer.write_all(pkt.as_bytes()).await.is_err() {
                            write_failed = true;
                            break;
                        }
                    }
                    if write_failed {
                        break;
                    }
                }
                _ = idnp_tick.tick() => {
                    if let Some(pkt) = idnp.poll(
                        subscriber_count.load(Ordering::Acquire),
                        hub.active_waiters(),
                    ) {
                        debug!(target: "panel_idfb", paused = idnp.is_paused(), "IDNP state transition");
                        if writer.write_all(&pkt).await.is_err() {
                            break;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    }
}

/// Top-level supervisor for `BACKEND=panel` (`PANEL_PROTOCOL=idfb`).
///
/// Runs the `IDFB`/`IDNP` Unix-socket client, the built-in zero-CDN HTTP
/// mobile console on `SELKIES_PORT`, and the optional automation API without
/// spawning `selkies`, `pulseaudio`, or `Xvfb`.
pub async fn run_panel_backend(
    cfg: Config,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let socket_path = cfg
        .panel_socket
        .clone()
        .ok_or_else(|| "PANEL_SOCKET is required when BACKEND=panel".to_string())?;
    validate_panel_socket_path(&socket_path)?;

    let hub = Arc::new(FrameSnapshotHub::new());
    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
    let subscriber_count = Arc::new(AtomicUsize::new(0));
    let power_state = PanelPowerState::new();

    let mut handles = Vec::new();

    if cfg.automation_enabled() {
        let server_cfg = AutomationServerConfig::from_config(&cfg);
        let server_hub = Arc::clone(&hub);
        let server_input = input_tx.clone();
        let server_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            if let Err(err) = crate::automation::run_server_full(
                server_cfg,
                server_hub,
                server_input,
                None,
                None,
                None,
                None,
                server_sd,
            )
            .await
            {
                error!(err = %err, "automation server stopped");
            }
        }));
    }

    let panel_hub = Arc::clone(&hub);
    let panel_subs = Arc::clone(&subscriber_count);
    let panel_sd = shutdown_rx.clone();
    let panel_task = tokio::spawn(async move {
        run_panel_client(
            socket_path,
            panel_hub,
            input_rx,
            panel_subs,
            power_state,
            panel_sd,
        )
        .await;
    });

    let console_cfg = MobileConsoleConfig::from_config(&cfg);
    let console_sd = shutdown_rx.clone();
    let console_task = tokio::spawn(async move {
        run_mobile_console(console_cfg, hub, input_tx, subscriber_count, console_sd).await
    });

    let mut sd_wait = shutdown_rx.clone();
    let outcome = tokio::select! {
        res = console_task => match res {
            Ok(inner) => inner,
            Err(e) => Err(format!("mobile console panicked: {e}")),
        },
        _ = panel_task => Ok(()),
        _ = sd_wait.changed() => Ok(()),
    };

    let _ = shutdown_tx.send(true);
    for h in handles {
        h.abort();
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idfb_and_idpw_headers_roundtrip_le() {
        let fb = encode_idfb_header(1080, 2400, 42);
        let hdr = decode_server_header(&fb);
        assert_eq!(hdr.magic, MAGIC_IDFB);
        assert_eq!(&fb[0..4], b"IDFB");
        assert_eq!(
            parse_server_message(hdr).unwrap(),
            ServerMessage::Frame {
                width: 1080,
                height: 2400,
                seq: 42
            }
        );

        let pw = encode_idpw(true, 120, 1);
        let phdr = decode_server_header(&pw);
        assert_eq!(phdr.magic, MAGIC_IDPW);
        assert_eq!(&pw[0..4], b"IDPW");
        assert_eq!(
            parse_server_message(phdr).unwrap(),
            ServerMessage::Power {
                on: true,
                refresh_hz: 120,
                slider_plus_one: 1
            }
        );

        let pw_off = encode_idpw(false, 60, 0);
        assert_eq!(
            parse_server_message(decode_server_header(&pw_off)).unwrap(),
            ServerMessage::Power {
                on: false,
                refresh_hz: 60,
                slider_plus_one: 0
            }
        );

        // Unknown header is ignored safely.
        let mut unk = [0u8; HEADER_SIZE];
        unk[0..4].copy_from_slice(b"IDCB");
        assert!(matches!(
            parse_server_message(decode_server_header(&unk)).unwrap(),
            ServerMessage::Unknown(_)
        ));
    }

    #[test]
    fn idfb_dimension_validation_rejects_zero_and_oversized() {
        assert_eq!(validate_frame_dims(1, 1).unwrap(), 4);
        assert_eq!(validate_frame_dims(1080, 2400).unwrap(), 1080 * 2400 * 4);
        assert!(validate_frame_dims(0, 100).is_err());
        assert!(validate_frame_dims(100, 0).is_err());
        assert!(validate_frame_dims(MAX_FRAME_WIDTH + 1, 100).is_err());
        assert!(validate_frame_dims(100, MAX_FRAME_HEIGHT + 1).is_err());
    }

    #[test]
    fn idtc_idtm_idky_idnp_packets_encode_le() {
        let tc = encode_idtc(2, TOUCH_MOVE, 0.25, 0.75);
        assert_eq!(&tc[0..4], b"IDTC");
        assert_eq!(u32::from_le_bytes(tc[4..8].try_into().unwrap()), 2);
        assert_eq!(
            u32::from_le_bytes(tc[8..12].try_into().unwrap()),
            TOUCH_MOVE
        );
        assert_eq!(f32::from_le_bytes(tc[12..16].try_into().unwrap()), 0.25);
        assert_eq!(f32::from_le_bytes(tc[16..20].try_into().unwrap()), 0.75);

        // NaN and out-of-range coordinates clamp safely into [0, 1].
        let clamped = encode_idtc(0, TOUCH_DOWN, f32::NAN, 2.5);
        assert_eq!(f32::from_le_bytes(clamped[12..16].try_into().unwrap()), 0.0);
        assert_eq!(f32::from_le_bytes(clamped[16..20].try_into().unwrap()), 1.0);

        let tm = encode_idtm(123_456_789_012);
        assert_eq!(&tm[0..4], b"IDTM");
        assert_eq!(
            u64::from_le_bytes(tm[4..12].try_into().unwrap()),
            123_456_789_012
        );

        let ky = encode_idky(HID_PAGE_CONSUMER, HID_USAGE_VOL_UP, true);
        assert_eq!(&ky[0..4], b"IDKY");
        assert_eq!(
            u32::from_le_bytes(ky[4..8].try_into().unwrap()),
            HID_PAGE_CONSUMER
        );
        assert_eq!(
            u32::from_le_bytes(ky[8..12].try_into().unwrap()),
            HID_USAGE_VOL_UP
        );
        assert_eq!(u32::from_le_bytes(ky[12..16].try_into().unwrap()), 1);

        let np_pause = encode_idnp(true);
        assert_eq!(&np_pause[0..4], b"IDNP");
        assert_eq!(u32::from_le_bytes(np_pause[4..8].try_into().unwrap()), 1);

        let np_resume = encode_idnp(false);
        assert_eq!(&np_resume[0..4], b"IDNP");
        assert_eq!(u32::from_le_bytes(np_resume[4..8].try_into().unwrap()), 0);
    }

    #[test]
    fn idnp_controller_emits_only_on_transitions() {
        let mut ctrl = IdnpController::new();
        assert_eq!(ctrl.poll(0, 0), Some(encode_idnp(true)));
        assert!(ctrl.is_paused());
        assert_eq!(ctrl.poll(0, 0), None);
        assert_eq!(ctrl.poll(1, 0), Some(encode_idnp(false)));
        assert!(!ctrl.is_paused());
        assert_eq!(ctrl.poll(1, 1), None);
        assert_eq!(ctrl.poll(0, 1), None);
        assert_eq!(ctrl.poll(0, 0), Some(encode_idnp(true)));
        ctrl.reset();
        assert_eq!(ctrl.poll(0, 0), Some(encode_idnp(true)));
    }

    #[test]
    fn input_event_translation_covers_touch_keys_and_release_all() {
        let touch_pkts = input_event_to_packets(&InputEvent::Touch {
            console_idx: 0,
            kind: TouchKind::Begin,
            slot: 1,
            x: 540.0,
            y: 1200.0,
            surface_w: 1080,
            surface_h: 2400,
        });
        assert_eq!(touch_pkts.len(), 1);
        assert_eq!(
            touch_pkts[0].as_bytes(),
            &encode_idtc(1, TOUCH_DOWN, 0.5, 0.5)
        );

        let key_pkts = input_event_to_packets(&InputEvent::Key {
            evdev_code: 172,
            pressed: true,
        });
        assert_eq!(key_pkts.len(), 1);
        assert_eq!(
            key_pkts[0].as_bytes(),
            &encode_idky(HID_PAGE_CONSUMER, HID_USAGE_HOME, true)
        );

        let pwr_pkts = input_event_to_packets(&InputEvent::Key {
            evdev_code: 116,
            pressed: false,
        });
        assert_eq!(
            pwr_pkts[0].as_bytes(),
            &encode_idky(HID_PAGE_CONSUMER, HID_USAGE_POWER, false)
        );

        let rel_pkts = input_event_to_packets(&InputEvent::ReleaseAll);
        assert_eq!(rel_pkts.len(), 1);
        assert_eq!(
            rel_pkts[0].as_bytes(),
            &encode_idtc(0, TOUCH_CANCEL, 0.0, 0.0)
        );
    }

    #[tokio::test]
    async fn validates_unix_socket_and_enforces_0600() {
        assert!(validate_panel_socket_path(Path::new("/tmp/panel.sock")).is_ok());
        assert!(validate_panel_socket_path(Path::new("")).is_err());
        assert!(validate_panel_socket_path(Path::new("0.0.0.0:9999")).is_err());
        assert!(validate_panel_socket_path(Path::new("[::]:9999")).is_err());
        assert!(validate_panel_socket_path(Path::new("tcp://127.0.0.1:9999")).is_err());

        let sock =
            std::env::temp_dir().join(format!("sq-panel-bind-test-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let listener = bind_panel_unix_listener(&sock).expect("bind 0600 unix socket");
        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(listener);
        let _ = fs::remove_file(&sock);
    }

    #[tokio::test]
    async fn panel_client_receives_idfb_toggles_idnp_and_sends_idtc_idky() {
        let sock =
            std::env::temp_dir().join(format!("sq-panel-e2e-test-{}.sock", std::process::id()));
        let _ = fs::remove_file(&sock);
        let listener = bind_panel_unix_listener(&sock).expect("bind test panel socket");

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, input_rx) = mpsc::channel::<InputEvent>(16);
        let subs = Arc::new(AtomicUsize::new(0));
        let power = PanelPowerState::new();
        let (sd_tx, sd_rx) = watch::channel(false);

        let client_hub = Arc::clone(&hub);
        let client_subs = Arc::clone(&subs);
        let client_power = Arc::clone(&power);
        let client_sock = sock.clone();
        let client_task = tokio::spawn(async move {
            run_panel_client(
                client_sock,
                client_hub,
                input_rx,
                client_subs,
                client_power,
                sd_rx,
            )
            .await;
        });

        let (mut server, _) = listener.accept().await.expect("accept panel client");

        // 1. Expect initial IDNP pause=true (0 subscribers, 0 waiters).
        let mut pkt = [0u8; PACKET_SIZE];
        server.read_exact(&mut pkt).await.unwrap();
        assert_eq!(pkt, encode_idnp(true));

        // 2. Send a 2x2 BGRA IDFB frame and verify it lands in FrameSnapshotHub.
        let hdr = encode_idfb_header(2, 2, 1);
        let pixels = vec![0xAAu8; 2 * 2 * 4];
        server.write_all(&hdr).await.unwrap();
        server.write_all(&pixels).await.unwrap();

        tokio::time::sleep(Duration::from_millis(50)).await;
        let snap = hub.snapshot().expect("hub should contain IDFB frame");
        assert_eq!((snap.width, snap.height), (2, 2));
        assert_eq!(snap.pixels[0], 0xAA);

        // 3. Send IDPW(on=false, 30Hz).
        server.write_all(&encode_idpw(false, 30, 0)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!power.is_on());

        // 4. Add a subscriber -> expect IDNP pause=false.
        subs.store(1, Ordering::Release);
        let pkt = tokio::time::timeout(Duration::from_secs(2), async {
            let mut b = [0u8; PACKET_SIZE];
            server.read_exact(&mut b).await.unwrap();
            b
        })
        .await
        .expect("expected IDNP resume packet");
        assert_eq!(pkt, encode_idnp(false));

        // 5. Send touch & key events -> expect IDTC then IDKY.
        input_tx
            .send(InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Begin,
                slot: 0,
                x: 1.0,
                y: 1.0,
                surface_w: 2,
                surface_h: 2,
            })
            .await
            .unwrap();
        input_tx
            .send(InputEvent::Key {
                evdev_code: 172,
                pressed: true,
            })
            .await
            .unwrap();

        let mut got_tc = [0u8; PACKET_SIZE];
        let mut got_ky = [0u8; PACKET_SIZE];
        server.read_exact(&mut got_tc).await.unwrap();
        server.read_exact(&mut got_ky).await.unwrap();
        assert_eq!(got_tc, encode_idtc(0, TOUCH_DOWN, 0.5, 0.5));
        assert_eq!(got_ky, encode_idky(HID_PAGE_CONSUMER, HID_USAGE_HOME, true));

        let _ = sd_tx.send(true);
        let _ = client_task.await;
        let _ = fs::remove_file(&sock);
    }
}
