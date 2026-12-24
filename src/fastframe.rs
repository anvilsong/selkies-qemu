// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `FastFrame`: guest-agent fast path for frames, clipboard, audio and resize.
//!
//! Two transports feed [`DisplayEvent`]s into `src/wayland/surface.rs`:
//!
//! * **`SQFF` v1 over TCP** ([`run_tcp_server`] / [`run_tcp_listener`]): a
//!   guest agent streams 32-byte little-endian [`SqffHeader`]s followed by
//!   `payload_len` payload bytes. Full raw frames become
//!   [`DisplayEvent::ScanoutInline`]; LZ4 tiles become
//!   [`DisplayEvent::UpdateInline`] (or one composed `ScanoutInline` on the
//!   first frame / geometry change / [`SQFF_FLAG_KEYFRAME`]), exactly matching
//!   the inline-buffer semantics of `surface.rs` (an `UpdateInline` is only
//!   applied once an inline buffer of the same console exists).
//! * **`SQSH` v1 over `ivshmem-plain`** ([`run_ivshmem_poller`]): the guest
//!   writes pixels into one of two page-aligned slots of the shared-memory
//!   backing file and bumps `seq`; the poller hands the file itself to
//!   `wl_shm` via [`DisplayEvent::ScanoutMap`] (zero-copy, with exact dirty-rect
//!   damage on slot flips) and signals same-slot damage with [`DisplayEvent::UpdateMap`].
//!
//! Typical wiring:
//!
//! ```ignore
//! let cfg = fastframe::FastFrameConfig::from_env();
//! if cfg.is_enabled() {
//!     let mut ch = fastframe::FastFrameChannels::new(display_tx.clone());
//!     ch.clipboard_text_tx = Some(clip_from_guest_tx);
//!     ch.clipboard_text_rx = Some(clip_to_guest_rx);
//!     ch.resize_rx = Some(resize_rx);
//!     tokio::spawn(fastframe::run_fastframe(cfg, ch, shutdown_rx.clone()));
//! }
//! ```

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering, fence};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::automation::{DisplayAutomationTap, FrameSnapshotHub};
use crate::types::{
    CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, DisplayEvent, PIXMAN_X8R8G8B8, ScanoutLease,
    is_native_xrgb_pixman,
};

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

/// Maximum accepted frame width / height in pixels.
pub const MAX_DIM: u32 = 8192;
/// Maximum accepted frame payload (`FrameRawBGRA` / `FrameLz4Tiles`) in bytes.
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Maximum accepted clipboard payload (`ClipboardText` / `ClipboardPng`).
pub const MAX_CLIPBOARD_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of tiles in one `FrameLz4Tiles` message.
pub const MAX_TILES: u32 = 4096;
/// Maximum accepted audio chunk (`AudioOutPcm48k` / `AudioInPcm48k`).
pub const MAX_AUDIO_BYTES: usize = 1024 * 1024;
/// Maximum payload tolerated (and skipped) on control messages.
const MAX_CONTROL_PAYLOAD: usize = 4096;

/// Default base `SQSH` poll cadence.
pub const DEFAULT_SHM_POLL_INTERVAL: Duration = Duration::from_millis(1);
const SHM_HOT_POLL_INTERVAL: Duration = Duration::from_micros(250);
const SHM_WARM_AFTER: Duration = Duration::from_millis(250);
const SHM_IDLE_AFTER: Duration = Duration::from_millis(1000);
const SHM_DEFAULT_IDLE_MULTIPLIER: u32 = 6;
const SHM_EXPLICIT_IDLE_MULTIPLIER: u32 = 4;
const SHM_DEFAULT_IDLE_MIN: Duration = Duration::from_millis(4);
const SHM_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(250);
/// Maximum time a valid shared-memory sequence may remain frozen before D-Bus reclaims capture.
pub const SHM_STALE_SEQ_DEADLINE: Duration = Duration::from_millis(6000);
/// Cadence while the shared-memory header is not (yet) valid.
const SHM_NOT_READY_INTERVAL: Duration = Duration::from_millis(50);
/// Interval between outgoing `Heartbeat` messages.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
/// Back-off after a failed `accept()`.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors produced by the `FastFrame` codecs and transports.
#[derive(Debug)]
pub enum FastFrameError {
    /// Underlying socket / file I/O failure.
    Io(io::Error),
    /// Malformed or out-of-bounds `SQFF` message.
    Protocol(String),
    /// Malformed LZ4 block.
    Lz4(&'static str),
    /// Invalid or unusable `SQSH` shared-memory file.
    Shm(String),
    /// A required channel consumer has gone away.
    ChannelClosed(&'static str),
}

impl fmt::Display for FastFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "fastframe I/O error: {e}"),
            Self::Protocol(m) => write!(f, "fastframe protocol error: {m}"),
            Self::Lz4(m) => write!(f, "fastframe LZ4 error: {m}"),
            Self::Shm(m) => write!(f, "fastframe shared-memory error: {m}"),
            Self::ChannelClosed(c) => write!(f, "fastframe channel closed: {c}"),
        }
    }
}

impl std::error::Error for FastFrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for FastFrameError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

fn protocol(msg: impl Into<String>) -> FastFrameError {
    FastFrameError::Protocol(msg.into())
}

// ---------------------------------------------------------------------------
// LZ4 raw block codec
// ---------------------------------------------------------------------------

const LZ4_MIN_MATCH: usize = 4;
const LZ4_LAST_LITERALS: usize = 5;
const LZ4_MFLIMIT: usize = 12;
const LZ4_MAX_OFFSET: usize = 65_535;
const LZ4_HASH_LOG: u32 = 12;

const LZ4_TRUNCATED: &str = "truncated input";
const LZ4_OVERFLOW: &str = "output buffer overflow";

/// Reads an LZ4 extended length (bytes added until one is `< 255`).
fn lz4_read_ext_len(src: &[u8], ip: &mut usize, base: usize) -> Result<usize, FastFrameError> {
    let mut len = base;
    loop {
        let b = *src.get(*ip).ok_or(FastFrameError::Lz4(LZ4_TRUNCATED))?;
        *ip += 1;
        len = len
            .checked_add(usize::from(b))
            .ok_or(FastFrameError::Lz4("length overflow"))?;
        if b != 255 {
            return Ok(len);
        }
    }
}

/// Decompresses one standard LZ4 raw block (no frame header / checksum) from
/// `src` into `dst`, returning the number of bytes written.
///
/// Every read and write is bounds-checked; malformed or malicious input
/// yields [`FastFrameError::Lz4`] and never panics.
pub fn lz4_decompress_block(src: &[u8], dst: &mut [u8]) -> Result<usize, FastFrameError> {
    if src.is_empty() {
        return Err(FastFrameError::Lz4(LZ4_TRUNCATED));
    }
    let mut ip = 0usize;
    let mut op = 0usize;
    loop {
        let token = *src.get(ip).ok_or(FastFrameError::Lz4(LZ4_TRUNCATED))?;
        ip += 1;

        // Literals.
        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            lit_len = lz4_read_ext_len(src, &mut ip, lit_len)?;
        }
        let lit_src_end = ip
            .checked_add(lit_len)
            .ok_or(FastFrameError::Lz4(LZ4_TRUNCATED))?;
        let lit_dst_end = op
            .checked_add(lit_len)
            .ok_or(FastFrameError::Lz4(LZ4_OVERFLOW))?;
        let lits = src
            .get(ip..lit_src_end)
            .ok_or(FastFrameError::Lz4(LZ4_TRUNCATED))?;
        dst.get_mut(op..lit_dst_end)
            .ok_or(FastFrameError::Lz4(LZ4_OVERFLOW))?
            .copy_from_slice(lits);
        ip = lit_src_end;
        op = lit_dst_end;

        // The last sequence carries literals only.
        if ip == src.len() {
            return Ok(op);
        }

        // Match.
        let off_bytes = src
            .get(ip..)
            .and_then(<[u8]>::first_chunk::<2>)
            .ok_or(FastFrameError::Lz4(LZ4_TRUNCATED))?;
        let offset = usize::from(u16::from_le_bytes(*off_bytes));
        ip += 2;
        if offset == 0 || offset > op {
            return Err(FastFrameError::Lz4("invalid match offset"));
        }
        let mut match_len = usize::from(token & 0x0F);
        if match_len == 15 {
            match_len = lz4_read_ext_len(src, &mut ip, match_len)?;
        }
        match_len += LZ4_MIN_MATCH;
        let match_end = op
            .checked_add(match_len)
            .ok_or(FastFrameError::Lz4(LZ4_OVERFLOW))?;
        if match_end > dst.len() {
            return Err(FastFrameError::Lz4(LZ4_OVERFLOW));
        }

        let start = op - offset;
        if offset >= match_len {
            dst.copy_within(start..start + match_len, op);
        } else if offset == 1 {
            let b = dst[start];
            dst[op..match_end].fill(b);
        } else {
            // Overlapping copy: the region `start..op + copied` is periodic
            // with period `offset`, so as long as `copied` is a multiple of
            // `offset` we can replicate a doubling prefix in bulk.
            let mut copied = 0usize;
            while copied < match_len {
                let n = (match_len - copied).min(offset + copied);
                dst.copy_within(start..start + n, op + copied);
                copied += n;
            }
        }
        op = match_end;
    }
}

fn lz4_hash(seq: u32) -> usize {
    (seq.wrapping_mul(2_654_435_761) >> (32 - LZ4_HASH_LOG)) as usize
}

fn read_u32_le(src: &[u8], at: usize) -> Option<u32> {
    src.get(at..)
        .and_then(<[u8]>::first_chunk::<4>)
        .map(|b| u32::from_le_bytes(*b))
}

fn lz4_write_len(out: &mut Vec<u8>, mut n: usize) {
    while n >= 255 {
        out.push(255);
        n -= 255;
    }
    // `n < 255` here.
    out.push(n as u8);
}

fn lz4_emit_sequence(out: &mut Vec<u8>, literals: &[u8], offset: usize, match_len: usize) {
    debug_assert!(offset > 0 && offset <= LZ4_MAX_OFFSET && match_len >= LZ4_MIN_MATCH);
    let lit = literals.len();
    let ml = match_len - LZ4_MIN_MATCH;
    let token = ((lit.min(15) as u8) << 4) | (ml.min(15) as u8);
    out.push(token);
    if lit >= 15 {
        lz4_write_len(out, lit - 15);
    }
    out.extend_from_slice(literals);
    // `offset <= LZ4_MAX_OFFSET` fits in `u16`.
    out.extend_from_slice(&(offset as u16).to_le_bytes());
    if ml >= 15 {
        lz4_write_len(out, ml - 15);
    }
}

fn lz4_emit_last_literals(out: &mut Vec<u8>, literals: &[u8]) {
    let lit = literals.len();
    out.push((lit.min(15) as u8) << 4);
    if lit >= 15 {
        lz4_write_len(out, lit - 15);
    }
    out.extend_from_slice(literals);
}

/// Compresses `src` into a standard LZ4 raw block (greedy 4-byte hash-table
/// encoder). The output honours the LZ4 end-of-block rules (last 5 bytes are
/// literals, last match starts >= 12 bytes before the end) so it decodes with
/// any conforming decoder, including [`lz4_decompress_block`].
pub fn lz4_compress_block(src: &[u8]) -> Vec<u8> {
    let len = src.len();
    let mut out = Vec::with_capacity(len + len / 255 + 16);
    // Hash table stores `pos + 1` (0 = empty) as `u32`.
    if len <= LZ4_MFLIMIT || u32::try_from(len).is_err() {
        lz4_emit_last_literals(&mut out, src);
        return out;
    }
    let mut table = vec![0u32; 1 << LZ4_HASH_LOG];
    let match_start_limit = len - LZ4_MFLIMIT;
    let match_end_limit = len - LZ4_LAST_LITERALS;
    let mut anchor = 0usize;
    let mut ip = 0usize;

    while ip < match_start_limit {
        let Some(seq) = read_u32_le(src, ip) else {
            break;
        };
        let h = lz4_hash(seq);
        let cand_plus_one = table[h] as usize;
        table[h] = (ip + 1) as u32;
        if cand_plus_one != 0 {
            let cand = cand_plus_one - 1;
            if ip - cand <= LZ4_MAX_OFFSET && read_u32_le(src, cand) == Some(seq) {
                let mut m_start = ip;
                let mut c_start = cand;
                while m_start > anchor && c_start > 0 && src[m_start - 1] == src[c_start - 1] {
                    m_start -= 1;
                    c_start -= 1;
                }
                let mut m_end = ip + LZ4_MIN_MATCH;
                let mut c_end = cand + LZ4_MIN_MATCH;
                while m_end < match_end_limit && src[m_end] == src[c_end] {
                    m_end += 1;
                    c_end += 1;
                }
                lz4_emit_sequence(
                    &mut out,
                    &src[anchor..m_start],
                    m_start - c_start,
                    m_end - m_start,
                );
                ip = m_end;
                anchor = ip;
                if let Some(v) = read_u32_le(src, ip - 2) {
                    table[lz4_hash(v)] = (ip - 1) as u32;
                }
                continue;
            }
        }
        ip += 1 + ((ip - anchor) >> 6);
    }
    lz4_emit_last_literals(&mut out, &src[anchor..]);
    out
}

// ---------------------------------------------------------------------------
// SQFF v1 wire format
// ---------------------------------------------------------------------------

/// `SQFF` magic bytes.
pub const SQFF_MAGIC: [u8; 4] = *b"SQFF";
/// `SQFF` protocol version.
pub const SQFF_VERSION: u8 = 1;
/// Size of the fixed little-endian `SQFF` header.
pub const SQFF_HEADER_LEN: usize = 32;
/// Size of a `FrameLz4Tiles` tile header (`x, y, w, h, comp_len` as LE `u32`).
pub const SQFF_TILE_HEADER_LEN: usize = 20;
/// Frame is a full keyframe: reset the console's framebuffer before applying tiles.
pub const SQFF_FLAG_KEYFRAME: u8 = 0x01;
/// `FrameLz4Tiles` tiles carry raw (uncompressed) BGRA instead of LZ4 blocks.
pub const SQFF_FLAG_UNCOMPRESSED_TILES: u8 = 0x02;
/// Heartbeat releases active capture immediately (for example on a secure desktop).
pub const SQFF_FLAG_RELEASE: u8 = 0x80;

/// `SQFF` message type (`msg_type` header byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SqffMsgType {
    FrameRawBgra = 1,
    FrameLz4Tiles = 2,
    ClipboardText = 3,
    ClipboardPng = 4,
    AudioOutPcm48k = 5,
    AudioInPcm48k = 6,
    ResizeCmd = 7,
    Heartbeat = 8,
}

impl SqffMsgType {
    /// Maps a raw `msg_type` byte to a known message type.
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::FrameRawBgra,
            2 => Self::FrameLz4Tiles,
            3 => Self::ClipboardText,
            4 => Self::ClipboardPng,
            5 => Self::AudioOutPcm48k,
            6 => Self::AudioInPcm48k,
            7 => Self::ResizeCmd,
            8 => Self::Heartbeat,
            _ => return None,
        })
    }

    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Decoded 32-byte `SQFF` v1 header. `msg_type` is kept raw so unknown
/// (future) message types can be skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SqffHeader {
    pub msg_type: u8,
    pub console_idx: u8,
    pub flags: u8,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub seq: u32,
    pub payload_len: u32,
    pub rect_count: u32,
}

fn le_u32_at(b: &[u8; SQFF_HEADER_LEN], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

impl SqffHeader {
    /// Header with the given type and all other fields zero.
    pub fn new(msg_type: SqffMsgType) -> Self {
        Self {
            msg_type: msg_type.as_u8(),
            ..Self::default()
        }
    }

    /// Known message type, if any.
    pub fn kind(&self) -> Option<SqffMsgType> {
        SqffMsgType::from_u8(self.msg_type)
    }

    /// Serializes to the exact 32-byte little-endian wire layout.
    pub fn encode(&self) -> [u8; SQFF_HEADER_LEN] {
        let mut b = [0u8; SQFF_HEADER_LEN];
        b[0..4].copy_from_slice(&SQFF_MAGIC);
        b[4] = SQFF_VERSION;
        b[5] = self.msg_type;
        b[6] = self.console_idx;
        b[7] = self.flags;
        b[8..12].copy_from_slice(&self.width.to_le_bytes());
        b[12..16].copy_from_slice(&self.height.to_le_bytes());
        b[16..20].copy_from_slice(&self.stride.to_le_bytes());
        b[20..24].copy_from_slice(&self.seq.to_le_bytes());
        b[24..28].copy_from_slice(&self.payload_len.to_le_bytes());
        b[28..32].copy_from_slice(&self.rect_count.to_le_bytes());
        b
    }

    /// Parses a 32-byte header, validating magic and version.
    pub fn decode(b: &[u8; SQFF_HEADER_LEN]) -> Result<Self, FastFrameError> {
        if b[0..4] != SQFF_MAGIC {
            return Err(protocol("bad SQFF magic"));
        }
        if b[4] != SQFF_VERSION {
            return Err(protocol(format!("unsupported SQFF version {}", b[4])));
        }
        Ok(Self {
            msg_type: b[5],
            console_idx: b[6],
            flags: b[7],
            width: le_u32_at(b, 8),
            height: le_u32_at(b, 12),
            stride: le_u32_at(b, 16),
            seq: le_u32_at(b, 20),
            payload_len: le_u32_at(b, 24),
            rect_count: le_u32_at(b, 28),
        })
    }
}

/// One decoded `FrameLz4Tiles` tile (tightly packed BGRA, stride `w * 4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedTile {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

fn validate_dims(width: u32, height: u32) -> Result<(), FastFrameError> {
    if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
        return Err(protocol(format!(
            "invalid frame dimensions {width}x{height}"
        )));
    }
    Ok(())
}

struct TileRef<'a> {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    data: &'a [u8],
    decoded_len: usize,
    uncompressed: bool,
}

fn for_each_tile(
    payload: &[u8],
    rect_count: u32,
    width: u32,
    height: u32,
    uncompressed: bool,
    mut visit: impl FnMut(TileRef<'_>) -> Result<(), FastFrameError>,
) -> Result<(), FastFrameError> {
    validate_dims(width, height)?;
    if rect_count > MAX_TILES {
        return Err(protocol(format!(
            "rect_count {rect_count} exceeds {MAX_TILES}"
        )));
    }
    let min_len = (rect_count as usize)
        .checked_mul(SQFF_TILE_HEADER_LEN)
        .ok_or_else(|| protocol("rect_count overflow"))?;
    if payload.len() < min_len {
        return Err(protocol("payload shorter than tile headers"));
    }

    let mut rest = payload;
    for _ in 0..rect_count {
        let Some((hdr, tail)) = rest.split_first_chunk::<SQFF_TILE_HEADER_LEN>() else {
            return Err(protocol("truncated tile header"));
        };
        let (fields, []) = hdr.as_chunks::<4>() else {
            return Err(protocol("tile header layout"));
        };
        let [x, y, w, h, comp_len] = [0, 1, 2, 3, 4].map(|i| u32::from_le_bytes(fields[i]));
        let x_end = x
            .checked_add(w)
            .ok_or_else(|| protocol("tile x overflow"))?;
        let y_end = y
            .checked_add(h)
            .ok_or_else(|| protocol("tile y overflow"))?;
        if x_end > width || y_end > height {
            return Err(protocol(format!(
                "tile {x},{y} {w}x{h} outside {width}x{height} frame"
            )));
        }
        let comp_len = comp_len as usize;
        let comp = tail
            .get(..comp_len)
            .ok_or_else(|| protocol("truncated tile data"))?;
        rest = &tail[comp_len..];
        if w == 0 || h == 0 {
            continue;
        }
        let decoded_len = (w as usize)
            .checked_mul(h as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or_else(|| protocol("tile size overflow"))?;
        if uncompressed && comp.len() != decoded_len {
            return Err(protocol("uncompressed tile length mismatch"));
        }
        visit(TileRef {
            x,
            y,
            w,
            h,
            data: comp,
            decoded_len,
            uncompressed,
        })?;
    }
    if !rest.is_empty() {
        return Err(protocol("trailing bytes after last tile"));
    }
    Ok(())
}

fn decode_tile(tile: &TileRef<'_>, out: &mut [u8]) -> Result<(), FastFrameError> {
    debug_assert_eq!(out.len(), tile.decoded_len);
    if tile.uncompressed {
        out.copy_from_slice(tile.data);
        return Ok(());
    }
    let n = lz4_decompress_block(tile.data, out)?;
    if n != tile.decoded_len {
        return Err(FastFrameError::Lz4("tile decompressed to wrong size"));
    }
    Ok(())
}

fn blit_tile(frame: &mut [u8], frame_stride: usize, tile: &TileRef<'_>, data: &[u8]) {
    let tile_stride = tile.w as usize * 4;
    let x_off = tile.x as usize * 4;
    for row in 0..tile.h as usize {
        let src = row * tile_stride;
        let dst = (tile.y as usize + row) * frame_stride + x_off;
        frame[dst..dst + tile_stride].copy_from_slice(&data[src..src + tile_stride]);
    }
}

/// Decodes all tiles of a `FrameLz4Tiles` payload for a `width x height`
/// frame. Tiles must lie fully inside the frame and the payload must be
/// consumed exactly.
pub fn decode_lz4_tiles(
    payload: &[u8],
    rect_count: u32,
    width: u32,
    height: u32,
    uncompressed: bool,
) -> Result<Vec<DecodedTile>, FastFrameError> {
    let mut tiles = Vec::with_capacity(rect_count as usize);
    for_each_tile(payload, rect_count, width, height, uncompressed, |tile| {
        let mut data = vec![0u8; tile.decoded_len];
        decode_tile(&tile, &mut data)?;
        tiles.push(DecodedTile {
            x: tile.x,
            y: tile.y,
            w: tile.w,
            h: tile.h,
            data,
        });
        Ok(())
    })?;
    Ok(tiles)
}

/// Converts `SQFF` frame messages into `surface.rs`-compatible
/// [`DisplayEvent`]s, tracking per-console geometry so the first frame, a
/// geometry change, or a keyframe always installs a fresh inline buffer
/// (`ScanoutInline`) before any `UpdateInline` damage is sent.
#[derive(Debug, Clone)]
pub struct FrameAssembler {
    geometry: [Option<(u32, u32)>; 256],
    tile_scratch: Vec<u8>,
}

impl Default for FrameAssembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAssembler {
    pub fn new() -> Self {
        Self {
            geometry: [None; 256],
            tile_scratch: Vec::new(),
        }
    }

    /// Forgets all per-console geometry and releases the tile scratch buffer.
    pub fn reset(&mut self) {
        self.geometry = [None; 256];
        self.tile_scratch = Vec::new();
    }

    /// Handles a `FrameRawBGRA` message whose payload is `data`.
    pub fn handle_raw(
        &mut self,
        hdr: &SqffHeader,
        data: Vec<u8>,
    ) -> Result<DisplayEvent, FastFrameError> {
        let (width, height, stride) = (hdr.width, hdr.height, hdr.stride);
        validate_dims(width, height)?;
        let min_stride = width * 4; // width <= MAX_DIM, cannot overflow
        if stride < min_stride {
            return Err(protocol(format!("stride {stride} < width*4 {min_stride}")));
        }
        let expected = (stride as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| protocol("frame size overflow"))?;
        if data.len() != expected {
            return Err(protocol(format!(
                "raw frame payload {} != height*stride {expected}",
                data.len()
            )));
        }
        self.geometry[usize::from(hdr.console_idx)] = Some((width, height));
        Ok(DisplayEvent::ScanoutInline {
            console_idx: u32::from(hdr.console_idx),
            width,
            height,
            stride,
            pixman_format: PIXMAN_X8R8G8B8,
            data,
        })
    }

    /// Handles a `FrameLz4Tiles` message whose payload is `payload`.
    pub fn handle_lz4_tiles(
        &mut self,
        hdr: &SqffHeader,
        payload: &[u8],
    ) -> Result<Vec<DisplayEvent>, FastFrameError> {
        let mut events = Vec::new();
        self.handle_lz4_tiles_into(hdr, payload, &mut events)?;
        Ok(events)
    }

    /// Handles tiles into caller-reused event storage. Keyframe tiles decode
    /// through one persistent scratch allocation directly into the scanout;
    /// incremental tiles decode directly into their final event buffers.
    pub fn handle_lz4_tiles_into(
        &mut self,
        hdr: &SqffHeader,
        payload: &[u8],
        events: &mut Vec<DisplayEvent>,
    ) -> Result<(), FastFrameError> {
        events.clear();
        let (width, height) = (hdr.width, hdr.height);
        let uncompressed = hdr.flags & SQFF_FLAG_UNCOMPRESSED_TILES != 0;
        let console_idx = u32::from(hdr.console_idx);
        let slot = &mut self.geometry[usize::from(hdr.console_idx)];
        let full = hdr.flags & SQFF_FLAG_KEYFRAME != 0 || *slot != Some((width, height));

        if full {
            let frame_stride = width as usize * 4;
            let mut frame = vec![0u8; frame_stride * height as usize];
            let scratch = &mut self.tile_scratch;
            for_each_tile(
                payload,
                hdr.rect_count,
                width,
                height,
                uncompressed,
                |tile| {
                    if tile.uncompressed {
                        blit_tile(&mut frame, frame_stride, &tile, tile.data);
                    } else {
                        scratch.clear();
                        scratch.resize(tile.decoded_len, 0);
                        decode_tile(&tile, scratch)?;
                        blit_tile(&mut frame, frame_stride, &tile, scratch);
                    }
                    Ok(())
                },
            )?;
            *slot = Some((width, height));
            events.push(DisplayEvent::ScanoutInline {
                console_idx,
                width,
                height,
                stride: width * 4,
                pixman_format: PIXMAN_X8R8G8B8,
                data: frame,
            });
            return Ok(());
        }

        for_each_tile(
            payload,
            hdr.rect_count,
            width,
            height,
            uncompressed,
            |tile| {
                let mut data = vec![0u8; tile.decoded_len];
                decode_tile(&tile, &mut data)?;
                events.push(DisplayEvent::UpdateInline {
                    console_idx,
                    x: tile.x as i32,
                    y: tile.y as i32,
                    width: tile.w as i32,
                    height: tile.h as i32,
                    stride: tile.w * 4,
                    pixman_format: PIXMAN_X8R8G8B8,
                    data,
                });
                Ok(())
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Configuration & channels
// ---------------------------------------------------------------------------

/// `FastFrame` transport configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastFrameConfig {
    /// TCP listen address for the `SQFF` server (`None` = disabled).
    pub listen_addr: Option<String>,
    /// `ivshmem-plain` backing file for the `SQSH` poller (`None` = disabled).
    pub shm_path: Option<PathBuf>,
    /// Per-message frame payload cap (clamped to [`MAX_FRAME_BYTES`]).
    pub max_frame_bytes: usize,
    /// Base `SQSH` poll cadence; the default enables adaptive hot/warm/idle tiers.
    pub shm_poll_interval: Duration,
}

impl Default for FastFrameConfig {
    fn default() -> Self {
        Self {
            listen_addr: None,
            shm_path: None,
            max_frame_bytes: MAX_FRAME_BYTES,
            shm_poll_interval: DEFAULT_SHM_POLL_INTERVAL,
        }
    }
}

impl FastFrameConfig {
    /// Reads `FASTFRAME_LISTEN`, `FASTFRAME_SHM_PATH`,
    /// `FASTFRAME_MAX_FRAME_BYTES` and `FASTFRAME_SHM_POLL_MS`. Empty or
    /// unparsable values fall back to defaults.
    pub fn from_env() -> Self {
        fn var(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        let mut cfg = Self {
            listen_addr: var("FASTFRAME_LISTEN"),
            shm_path: var("FASTFRAME_SHM_PATH").map(PathBuf::from),
            ..Self::default()
        };
        if let Some(n) = var("FASTFRAME_MAX_FRAME_BYTES").and_then(|v| v.parse().ok()) {
            cfg.max_frame_bytes = n;
        }
        if let Some(ms) = var("FASTFRAME_SHM_POLL_MS").and_then(|v| v.parse::<u64>().ok()) {
            cfg.shm_poll_interval = Duration::from_millis(ms.max(1));
        }
        cfg
    }

    /// True when at least one transport is configured.
    pub fn is_enabled(&self) -> bool {
        self.listen_addr.is_some() || self.shm_path.is_some()
    }
}

/// Lightweight console callback used to keep transport activity independent
/// from the D-Bus display module.
pub type FastFrameConsoleHook = Arc<dyn Fn(u32) + Send + Sync>;

/// Transport liveness callbacks wired to the D-Bus frame arbiter by the supervisor.
#[derive(Clone, Default)]
pub struct FastFrameHooks {
    pub on_keepalive: Option<FastFrameConsoleHook>,
    pub on_release: Option<FastFrameConsoleHook>,
}

impl FastFrameHooks {
    fn keepalive(&self, console_idx: u32) {
        if let Some(ref hook) = self.on_keepalive {
            hook(console_idx);
        }
    }

    fn release(&self, console_idx: u32) {
        if let Some(ref hook) = self.on_release {
            hook(console_idx);
        }
    }
}

impl fmt::Debug for FastFrameHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FastFrameHooks")
            .field("on_keepalive", &self.on_keepalive.is_some())
            .field("on_release", &self.on_release.is_some())
            .finish()
    }
}

/// Channel endpoints connecting the `SQFF` server to the rest of the bridge.
/// `None` endpoints are disabled (incoming payloads are read and dropped).
#[derive(Debug)]
pub struct FastFrameChannels {
    /// Frames -> `src/wayland/surface.rs`.
    pub display_tx: mpsc::Sender<DisplayEvent>,
    /// Guest `ClipboardText` -> Wayland (`Grab`; empty text = `Release`).
    pub clipboard_text_tx: Option<mpsc::Sender<ClipboardEvent>>,
    /// Wayland clipboard -> guest `ClipboardText` (CLIPBOARD selection only).
    pub clipboard_text_rx: Option<mpsc::Receiver<ClipboardEvent>>,
    /// Guest `ClipboardPng` -> sidecar.
    pub clipboard_png_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// Sidecar PNG -> guest `ClipboardPng`.
    pub clipboard_png_rx: Option<mpsc::Receiver<Vec<u8>>>,
    /// Guest `AudioOutPcm48k` -> PulseAudio (dropped when full).
    pub audio_out_tx: Option<mpsc::Sender<Vec<u8>>>,
    /// Virtual microphone -> guest `AudioInPcm48k`.
    pub audio_in_rx: Option<mpsc::Receiver<Vec<u8>>>,
    /// `(console_idx, width, height)` -> guest `ResizeCmd`.
    pub resize_rx: Option<mpsc::Receiver<(u32, u32, u32)>>,
    /// Shared arbiter liveness hooks (disabled by default).
    pub hooks: FastFrameHooks,
    /// Optional host-side automation snapshot tap (`None` = zero copy).
    pub automation_hub: Option<Arc<FrameSnapshotHub>>,
}

impl FastFrameChannels {
    /// Channels with only the display sink connected.
    pub fn new(display_tx: mpsc::Sender<DisplayEvent>) -> Self {
        Self {
            display_tx,
            clipboard_text_tx: None,
            clipboard_text_rx: None,
            clipboard_png_tx: None,
            clipboard_png_rx: None,
            audio_out_tx: None,
            audio_in_rx: None,
            resize_rx: None,
            hooks: FastFrameHooks::default(),
            automation_hub: None,
        }
    }
}

/// Resolves once shutdown is requested (or the shutdown sender is dropped).
async fn shutdown_signal(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

/// Runs every configured transport until shutdown or the first fatal error.
pub async fn run_fastframe(
    config: FastFrameConfig,
    channels: FastFrameChannels,
    shutdown: watch::Receiver<bool>,
) -> Result<(), FastFrameError> {
    let shm_display_tx = channels.display_tx.clone();
    let shm_hooks = channels.hooks.clone();
    let shm_automation = channels.automation_hub.clone();
    let shm_shutdown = shutdown.clone();
    let FastFrameConfig {
        listen_addr,
        shm_path,
        max_frame_bytes,
        shm_poll_interval,
    } = config;
    let tcp = async move {
        match listen_addr {
            Some(addr) => {
                let listener = TcpListener::bind(&addr).await?;
                info!(target: "fastframe", addr = %addr, "SQFF server listening");
                run_tcp_listener(listener, channels, max_frame_bytes, shutdown).await
            }
            None => Ok(()),
        }
    };
    let shm = async move {
        match shm_path {
            Some(path) => {
                run_ivshmem_poller_with_hooks_and_automation(
                    path,
                    shm_display_tx,
                    shm_poll_interval,
                    shm_hooks,
                    shm_automation,
                    shm_shutdown,
                )
                .await
            }
            None => Ok(()),
        }
    };
    tokio::try_join!(tcp, shm).map(|_| ())
}

// ---------------------------------------------------------------------------
// SQFF TCP server
// ---------------------------------------------------------------------------

/// Binds `listen_addr` and serves `SQFF` guests until shutdown.
pub async fn run_tcp_server(
    listen_addr: &str,
    channels: FastFrameChannels,
    shutdown: watch::Receiver<bool>,
) -> Result<(), FastFrameError> {
    let listener = TcpListener::bind(listen_addr).await?;
    info!(target: "fastframe", addr = %listen_addr, "SQFF server listening");
    run_tcp_listener(listener, channels, MAX_FRAME_BYTES, shutdown).await
}

enum ConnOutcome {
    Ended(Result<(), FastFrameError>),
    Replaced(io::Result<(TcpStream, std::net::SocketAddr)>),
    Shutdown,
}

/// Serves `SQFF` guests on an already-bound listener. One guest is active at
/// a time; a new connection cleanly replaces the current one. Returns `Ok`
/// on shutdown and `Err` only if the display consumer has gone away.
pub async fn run_tcp_listener(
    listener: TcpListener,
    mut channels: FastFrameChannels,
    max_frame_bytes: usize,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), FastFrameError> {
    let max_frame_bytes = max_frame_bytes.clamp(1, MAX_FRAME_BYTES);
    let mut pending = None;
    loop {
        let (stream, peer) = match pending.take() {
            Some(p) => p,
            None => {
                tokio::select! {
                    () = shutdown_signal(&mut shutdown) => return Ok(()),
                    r = listener.accept() => match r {
                        Ok(p) => p,
                        Err(e) => {
                            warn!(target: "fastframe", err = %e, "accept failed");
                            tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                            continue;
                        }
                    },
                }
            }
        };
        configure_stream(&stream);
        info!(target: "fastframe", %peer, "SQFF guest connected");

        let mut active_consoles = [false; 2];
        let outcome = tokio::select! {
            r = serve_connection(stream, &mut channels, max_frame_bytes, &mut active_consoles) => ConnOutcome::Ended(r),
            r = listener.accept() => ConnOutcome::Replaced(r),
            () = shutdown_signal(&mut shutdown) => ConnOutcome::Shutdown,
        };
        for (console_idx, active) in active_consoles.into_iter().enumerate() {
            if active {
                channels.hooks.release(console_idx as u32);
            }
        }
        match outcome {
            ConnOutcome::Ended(Ok(())) => {
                info!(target: "fastframe", %peer, "SQFF guest disconnected");
            }
            ConnOutcome::Ended(Err(e @ FastFrameError::ChannelClosed(_))) => return Err(e),
            ConnOutcome::Ended(Err(e)) => {
                warn!(target: "fastframe", %peer, err = %e, "SQFF connection closed");
            }
            ConnOutcome::Replaced(Ok(next)) => {
                info!(target: "fastframe", old = %peer, new = %next.1, "SQFF guest replaced by new connection");
                pending = Some(next);
            }
            ConnOutcome::Replaced(Err(e)) => {
                warn!(target: "fastframe", %peer, err = %e, "accept failed; dropped current guest");
                tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
            }
            ConnOutcome::Shutdown => return Ok(()),
        }
    }
}

fn configure_stream(stream: &TcpStream) {
    if let Err(e) = stream.set_nodelay(true) {
        warn!(target: "fastframe", err = %e, "failed to set TCP_NODELAY");
    }
    if let Err(e) = rustix::net::sockopt::set_socket_keepalive(stream, true) {
        debug!(target: "fastframe", err = %e, "failed to set SO_KEEPALIVE");
    }
}

struct ReaderSinks<'a> {
    display_tx: &'a mpsc::Sender<DisplayEvent>,
    clipboard_text_tx: &'a mut Option<mpsc::Sender<ClipboardEvent>>,
    clipboard_png_tx: &'a mut Option<mpsc::Sender<Vec<u8>>>,
    audio_out_tx: &'a mut Option<mpsc::Sender<Vec<u8>>>,
    hooks: &'a FastFrameHooks,
    active_consoles: &'a mut [bool; 2],
    automation_hub: &'a Option<Arc<FrameSnapshotHub>>,
}

struct WriterSources<'a> {
    clipboard_text_rx: &'a mut Option<mpsc::Receiver<ClipboardEvent>>,
    clipboard_png_rx: &'a mut Option<mpsc::Receiver<Vec<u8>>>,
    audio_in_rx: &'a mut Option<mpsc::Receiver<Vec<u8>>>,
    resize_rx: &'a mut Option<mpsc::Receiver<(u32, u32, u32)>>,
}

async fn serve_connection(
    mut stream: TcpStream,
    channels: &mut FastFrameChannels,
    max_frame_bytes: usize,
    active_consoles: &mut [bool; 2],
) -> Result<(), FastFrameError> {
    let (rd, wr) = stream.split();
    let FastFrameChannels {
        display_tx,
        clipboard_text_tx,
        clipboard_text_rx,
        clipboard_png_tx,
        clipboard_png_rx,
        audio_out_tx,
        audio_in_rx,
        resize_rx,
        hooks,
        automation_hub,
    } = channels;
    let sinks = ReaderSinks {
        display_tx,
        clipboard_text_tx,
        clipboard_png_tx,
        audio_out_tx,
        hooks,
        active_consoles,
        automation_hub,
    };
    let sources = WriterSources {
        clipboard_text_rx,
        clipboard_png_rx,
        audio_in_rx,
        resize_rx,
    };
    tokio::select! {
        r = read_loop(BufReader::with_capacity(64 * 1024, rd), sinks, max_frame_bytes) => r,
        r = write_loop(BufWriter::with_capacity(64 * 1024, wr), sources) => r,
    }
}

/// Reads one header; `Ok(None)` on clean EOF at a message boundary.
async fn read_header<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<[u8; SQFF_HEADER_LEN]>> {
    let mut buf = [0u8; SQFF_HEADER_LEN];
    let mut filled = 0;
    while filled < SQFF_HEADER_LEN {
        let n = r.read(&mut buf[filled..]).await?;
        if n == 0 {
            return if filled == 0 {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        filled += n;
    }
    Ok(Some(buf))
}

async fn read_payload_into<R: AsyncRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    len: usize,
) -> io::Result<()> {
    buf.clear();
    buf.resize(len, 0);
    r.read_exact(buf).await.map(|_| ())
}

async fn read_payload<R: AsyncRead + Unpin>(r: &mut R, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    read_payload_into(r, &mut buf, len).await?;
    Ok(buf)
}

async fn skip_payload<R: AsyncRead + Unpin>(r: &mut R, len: usize) -> io::Result<()> {
    let copied = tokio::io::copy(&mut r.take(len as u64), &mut tokio::io::sink()).await?;
    if copied != len as u64 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn check_cap(kind: &str, len: usize, cap: usize) -> Result<(), FastFrameError> {
    if len > cap {
        return Err(protocol(format!("{kind} payload {len} exceeds cap {cap}")));
    }
    Ok(())
}

async fn send_display(
    tx: &mpsc::Sender<DisplayEvent>,
    ev: DisplayEvent,
) -> Result<(), FastFrameError> {
    tx.send(ev)
        .await
        .map_err(|_| FastFrameError::ChannelClosed("display_tx"))
}

/// Sends on an optional channel; disables it permanently once closed.
async fn send_opt<T>(slot: &mut Option<mpsc::Sender<T>>, value: T, name: &str) {
    if let Some(tx) = slot.as_ref()
        && tx.send(value).await.is_err()
    {
        debug!(target: "fastframe", channel = name, "consumer closed; disabling");
        *slot = None;
    }
}

fn mark_tcp_console_active(active_consoles: &mut [bool; 2], console_idx: u8) {
    if let Some(active) = active_consoles.get_mut(usize::from(console_idx)) {
        *active = true;
    }
}

fn handle_tcp_heartbeat(hdr: &SqffHeader, hooks: &FastFrameHooks, active_consoles: &mut [bool; 2]) {
    let console_idx = u32::from(hdr.console_idx);
    if hdr.flags & SQFF_FLAG_RELEASE != 0 {
        hooks.release(console_idx);
        if let Some(active) = active_consoles.get_mut(usize::from(hdr.console_idx)) {
            *active = false;
        }
    } else if hdr.flags & SQFF_FLAG_KEYFRAME != 0
        && active_consoles
            .get(usize::from(hdr.console_idx))
            .is_some_and(|active| *active)
    {
        hooks.keepalive(console_idx);
    }
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut r: R,
    sinks: ReaderSinks<'_>,
    max_frame_bytes: usize,
) -> Result<(), FastFrameError> {
    let ReaderSinks {
        display_tx,
        clipboard_text_tx,
        clipboard_png_tx,
        audio_out_tx,
        hooks,
        active_consoles,
        automation_hub,
    } = sinks;
    let mut automation = automation_hub
        .as_ref()
        .map(|hub| DisplayAutomationTap::new(Arc::clone(hub), 0));
    let mut assembler = FrameAssembler::new();
    let mut frame_payload = Vec::new();
    let mut frame_events = Vec::new();
    loop {
        let Some(raw) = read_header(&mut r).await? else {
            return Ok(());
        };
        let hdr = SqffHeader::decode(&raw)?;
        let len = hdr.payload_len as usize;
        match hdr.kind() {
            Some(SqffMsgType::FrameRawBgra) => {
                check_cap("frame", len, max_frame_bytes)?;
                let data = read_payload(&mut r, len).await?;
                match assembler.handle_raw(&hdr, data) {
                    Ok(ev) => {
                        mark_tcp_console_active(active_consoles, hdr.console_idx);
                        if let Some(tap) = automation.as_mut() {
                            tap.observe(&ev);
                        }
                        send_display(display_tx, ev).await?;
                    }
                    Err(e) => warn!(target: "fastframe", err = %e, "dropping raw frame"),
                }
            }
            Some(SqffMsgType::FrameLz4Tiles) => {
                check_cap("frame", len, max_frame_bytes)?;
                read_payload_into(&mut r, &mut frame_payload, len).await?;
                match assembler.handle_lz4_tiles_into(&hdr, &frame_payload, &mut frame_events) {
                    Ok(()) => {
                        mark_tcp_console_active(active_consoles, hdr.console_idx);
                        for ev in frame_events.drain(..) {
                            if let Some(tap) = automation.as_mut() {
                                tap.observe(&ev);
                            }
                            send_display(display_tx, ev).await?;
                        }
                    }
                    Err(e) => warn!(target: "fastframe", err = %e, "dropping tile frame"),
                }
            }
            Some(SqffMsgType::ClipboardText) => {
                check_cap("clipboard", len, MAX_CLIPBOARD_BYTES)?;
                let payload = read_payload(&mut r, len).await?;
                match String::from_utf8(payload) {
                    Ok(text) => {
                        let selection = CLIPBOARD_SELECTION_CLIPBOARD;
                        let ev = if text.is_empty() {
                            ClipboardEvent::Release { selection }
                        } else {
                            ClipboardEvent::Grab { selection, text }
                        };
                        send_opt(clipboard_text_tx, ev, "clipboard_text_tx").await;
                    }
                    Err(_) => warn!(target: "fastframe", "dropping non-UTF-8 clipboard text"),
                }
            }
            Some(SqffMsgType::ClipboardPng) => {
                check_cap("clipboard", len, MAX_CLIPBOARD_BYTES)?;
                let payload = read_payload(&mut r, len).await?;
                send_opt(clipboard_png_tx, payload, "clipboard_png_tx").await;
            }
            Some(SqffMsgType::AudioOutPcm48k) => {
                check_cap("audio", len, MAX_AUDIO_BYTES)?;
                let payload = read_payload(&mut r, len).await?;
                if let Some(tx) = audio_out_tx.as_ref() {
                    match tx.try_send(payload) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            debug!(target: "fastframe", "audio_out_tx full; dropping chunk");
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => *audio_out_tx = None,
                    }
                }
            }
            Some(SqffMsgType::Heartbeat) => {
                check_cap("heartbeat", len, MAX_CONTROL_PAYLOAD)?;
                skip_payload(&mut r, len).await?;
                handle_tcp_heartbeat(&hdr, hooks, active_consoles);
            }
            Some(SqffMsgType::AudioInPcm48k | SqffMsgType::ResizeCmd) => {
                // Sidecar -> guest only; tolerate and ignore.
                check_cap("unexpected", len, MAX_AUDIO_BYTES)?;
                skip_payload(&mut r, len).await?;
                debug!(target: "fastframe", msg_type = hdr.msg_type, "ignoring host-bound message from guest");
            }
            None => {
                check_cap("unknown", len, max_frame_bytes)?;
                skip_payload(&mut r, len).await?;
                debug!(target: "fastframe", msg_type = hdr.msg_type, "skipping unknown SQFF message");
            }
        }
    }
}

async fn recv_opt<T>(slot: &mut Option<mpsc::Receiver<T>>) -> Option<T> {
    match slot.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

enum Outgoing {
    Message(SqffHeader, Vec<u8>),
    Skip,
    TextClosed,
    PngClosed,
    AudioClosed,
    ResizeClosed,
}

fn payload_message(msg_type: SqffMsgType, payload: Vec<u8>, cap: usize) -> Outgoing {
    if payload.len() > cap {
        warn!(target: "fastframe", ?msg_type, len = payload.len(), "outgoing payload exceeds cap; dropping");
        return Outgoing::Skip;
    }
    let mut hdr = SqffHeader::new(msg_type);
    // `payload.len() <= cap <= u32::MAX`.
    hdr.payload_len = payload.len() as u32;
    Outgoing::Message(hdr, payload)
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut w: W,
    sources: WriterSources<'_>,
) -> Result<(), FastFrameError> {
    let WriterSources {
        clipboard_text_rx,
        clipboard_png_rx,
        audio_in_rx,
        resize_rx,
    } = sources;
    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut seq = 0u32;
    loop {
        let out = tokio::select! {
            ev = recv_opt(clipboard_text_rx) => match ev {
                Some(ClipboardEvent::Grab { selection, text })
                    if selection == CLIPBOARD_SELECTION_CLIPBOARD =>
                {
                    payload_message(SqffMsgType::ClipboardText, text.into_bytes(), MAX_CLIPBOARD_BYTES)
                }
                Some(ClipboardEvent::GrabPng { selection, png })
                    if selection == CLIPBOARD_SELECTION_CLIPBOARD =>
                {
                    payload_message(SqffMsgType::ClipboardPng, png, MAX_CLIPBOARD_BYTES)
                }
                Some(ClipboardEvent::Release { selection })
                    if selection == CLIPBOARD_SELECTION_CLIPBOARD =>
                {
                    payload_message(SqffMsgType::ClipboardText, Vec::new(), MAX_CLIPBOARD_BYTES)
                }
                Some(_) => Outgoing::Skip,
                None => Outgoing::TextClosed,
            },
            png = recv_opt(clipboard_png_rx) => match png {
                Some(p) => payload_message(SqffMsgType::ClipboardPng, p, MAX_CLIPBOARD_BYTES),
                None => Outgoing::PngClosed,
            },
            pcm = recv_opt(audio_in_rx) => match pcm {
                Some(p) => payload_message(SqffMsgType::AudioInPcm48k, p, MAX_AUDIO_BYTES),
                None => Outgoing::AudioClosed,
            },
            rs = recv_opt(resize_rx) => match rs {
                Some((console_idx, width, height)) => match u8::try_from(console_idx) {
                    Ok(idx) => {
                        let mut hdr = SqffHeader::new(SqffMsgType::ResizeCmd);
                        hdr.console_idx = idx;
                        hdr.width = width;
                        hdr.height = height;
                        Outgoing::Message(hdr, Vec::new())
                    }
                    Err(_) => Outgoing::Skip,
                },
                None => Outgoing::ResizeClosed,
            },
            _ = heartbeat.tick() => Outgoing::Message(SqffHeader::new(SqffMsgType::Heartbeat), Vec::new()),
        };
        match out {
            Outgoing::Message(mut hdr, payload) => {
                hdr.seq = seq;
                seq = seq.wrapping_add(1);
                w.write_all(&hdr.encode()).await?;
                if !payload.is_empty() {
                    w.write_all(&payload).await?;
                }
                w.flush().await?;
            }
            Outgoing::Skip => {}
            Outgoing::TextClosed => *clipboard_text_rx = None,
            Outgoing::PngClosed => *clipboard_png_rx = None,
            Outgoing::AudioClosed => *audio_in_rx = None,
            Outgoing::ResizeClosed => *resize_rx = None,
        }
    }
}

// ---------------------------------------------------------------------------
// SQSH v1 ivshmem-plain zero-copy poller
// ---------------------------------------------------------------------------

/// `SQSH` magic bytes.
pub const SQSH_MAGIC: [u8; 4] = *b"SQSH";
/// `SQSH` layout version 1 (2-slot lock-free seqlock).
pub const SQSH_VERSION: u32 = 1;
/// `SQSH` layout version 2 (3-slot atomic ownership + timestamp + generation).
pub const SQSH_VERSION_V2: u32 = 2;
/// Header page size; slot 0 conventionally starts at this offset.
pub const SQSH_HEADER_LEN: usize = 4096;
/// Size of the v1 portion of the `SQSH` header ([`SqshHeader`]).
pub const SQSH_HEADER_FIELDS_LEN: usize = 64;
/// Size of the v2 extended header inside the 4096-byte header page.
pub const SQSH_V2_HEADER_FIELDS_LEN: usize = 128;

/// SQSH v2 slot ownership states (`FREE -> WRITING -> READY -> IN_USE -> FREE`).
pub const SQSH_SLOT_FREE: u32 = 0;
pub const SQSH_SLOT_WRITING: u32 = 1;
pub const SQSH_SLOT_READY: u32 = 2;
pub const SQSH_SLOT_IN_USE: u32 = 3;
/// Host capability bit advertising SQSH v2 slot-release support.
pub const SQSH_HOST_CAP_V2: u32 = 1;

const SQSH_OFF_MAGIC: usize = 0;
const SQSH_OFF_VERSION: usize = 4;
const SQSH_OFF_SEQ: usize = 8;
const SQSH_OFF_ACTIVE_SLOT: usize = 12;
const SQSH_OFF_CONSOLE_IDX: usize = 16;
const SQSH_OFF_WIDTH: usize = 20;
const SQSH_OFF_HEIGHT: usize = 24;
const SQSH_OFF_STRIDE: usize = 28;
const SQSH_OFF_PIXMAN_FORMAT: usize = 32;
const SQSH_OFF_SLOT0: usize = 36;
const SQSH_OFF_SLOT1: usize = 40;
const SQSH_OFF_SLOT_SIZE: usize = 44;
const SQSH_OFF_DIRTY_X: usize = 48;
const SQSH_OFF_DIRTY_Y: usize = 52;
const SQSH_OFF_DIRTY_W: usize = 56;
const SQSH_OFF_DIRTY_H: usize = 60;
// SQSH v2 extension words (offset 64..128 within the 4096-byte header page).
const SQSH_OFF_SLOT2: usize = 64;
const SQSH_OFF_GENERATION: usize = 68;
const SQSH_OFF_PUB_TS_LO: usize = 72;
const SQSH_OFF_PUB_TS_HI: usize = 76;
const SQSH_OFF_SLOT_STATE_0: usize = 80;
const SQSH_OFF_SLOT_STATE_1: usize = 84;
const SQSH_OFF_SLOT_STATE_2: usize = 88;
const SQSH_OFF_RELEASE_COUNT: usize = 92;
const SQSH_OFF_HOST_CAPS: usize = 96;

const fn sqsh_slot_state_off(slot: u32) -> Option<usize> {
    match slot {
        0 => Some(SQSH_OFF_SLOT_STATE_0),
        1 => Some(SQSH_OFF_SLOT_STATE_1),
        2 => Some(SQSH_OFF_SLOT_STATE_2),
        _ => None,
    }
}

/// `SQSH` v1 header at offset 0 of the `ivshmem-plain` file (all fields LE).
///
/// Writer protocol: fill the inactive slot, update `active_slot`, geometry
/// and dirty rect, then increment `seq` (monotonic, wrapping) with release
/// semantics. The reader treats a header as consistent when `seq` is
/// unchanged across the field reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct SqshHeader {
    pub magic: [u8; 4],
    pub version: u32,
    pub seq: u32,
    pub active_slot: u32,
    pub console_idx: u32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixman_format: u32,
    pub slot0_offset: u32,
    pub slot1_offset: u32,
    pub slot_size: u32,
    pub dirty_x: u32,
    pub dirty_y: u32,
    pub dirty_w: u32,
    pub dirty_h: u32,
}

impl SqshHeader {
    /// Serializes to the exact little-endian layout (for guest agents / tests).
    pub fn encode(&self) -> [u8; SQSH_HEADER_FIELDS_LEN] {
        let mut b = [0u8; SQSH_HEADER_FIELDS_LEN];
        b[0..4].copy_from_slice(&self.magic);
        let words = [
            (SQSH_OFF_VERSION, self.version),
            (SQSH_OFF_SEQ, self.seq),
            (SQSH_OFF_ACTIVE_SLOT, self.active_slot),
            (SQSH_OFF_CONSOLE_IDX, self.console_idx),
            (SQSH_OFF_WIDTH, self.width),
            (SQSH_OFF_HEIGHT, self.height),
            (SQSH_OFF_STRIDE, self.stride),
            (SQSH_OFF_PIXMAN_FORMAT, self.pixman_format),
            (SQSH_OFF_SLOT0, self.slot0_offset),
            (SQSH_OFF_SLOT1, self.slot1_offset),
            (SQSH_OFF_SLOT_SIZE, self.slot_size),
            (SQSH_OFF_DIRTY_X, self.dirty_x),
            (SQSH_OFF_DIRTY_Y, self.dirty_y),
            (SQSH_OFF_DIRTY_W, self.dirty_w),
            (SQSH_OFF_DIRTY_H, self.dirty_h),
        ];
        for (off, v) in words {
            b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

/// Shared mapping of the `SQSH` header page (read-write when available for
/// SQSH v2 slot-state transitions, falling back to read-only for SQSH v1).
struct ShmHeaderMap {
    ptr: NonNull<u8>,
    writable: bool,
}

// SAFETY: the mapping is a plain shared-memory page whose lifetime is tied to
// `Arc<ShmHeaderMap>`; all accesses go through 4-byte-aligned `AtomicU32`
// loads/stores/CAS/fetch_add, so sending and sharing across threads is sound.
unsafe impl Send for ShmHeaderMap {}
unsafe impl Sync for ShmHeaderMap {}

#[derive(Debug, Clone, Copy, Default)]
struct SqshV2Meta {
    slot2_offset: u32,
    generation: u32,
    pub_ts: u64,
}

impl ShmHeaderMap {
    fn map(file: &File, writable: bool) -> Result<Self, FastFrameError> {
        let prot = if writable {
            rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE
        } else {
            rustix::mm::ProtFlags::READ
        };
        // SAFETY: `file` is an open regular/shared-memory file at least
        // `SQSH_HEADER_LEN` bytes long (checked by the caller); we request a
        // fresh shared mapping that is unmapped in `Drop`.
        let raw = unsafe {
            rustix::mm::mmap(
                std::ptr::null_mut(),
                SQSH_HEADER_LEN,
                prot,
                rustix::mm::MapFlags::SHARED,
                file.as_fd(),
                0,
            )
        }
        .map_err(|e| FastFrameError::Shm(format!("mmap header page: {e}")))?;
        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| FastFrameError::Shm("mmap returned null".into()))?;
        let map = Self { ptr, writable };
        if map.writable {
            map.store(SQSH_OFF_HOST_CAPS, SQSH_HOST_CAP_V2, Ordering::Release);
        }
        Ok(map)
    }

    fn load(&self, off: usize, order: Ordering) -> u32 {
        debug_assert!(off.is_multiple_of(4) && off + 4 <= SQSH_V2_HEADER_FIELDS_LEN);
        // SAFETY: `off` is a 4-byte aligned constant inside the page-aligned
        // `SQSH_HEADER_LEN` mapping, which stays valid for `&self`. The page
        // is concurrently written by the guest, so only atomic access is used.
        let atomic = unsafe { AtomicU32::from_ptr(self.ptr.as_ptr().add(off).cast::<u32>()) };
        atomic.load(order)
    }

    fn store(&self, off: usize, val: u32, order: Ordering) {
        if !self.writable {
            return;
        }
        debug_assert!(off.is_multiple_of(4) && off + 4 <= SQSH_V2_HEADER_FIELDS_LEN);
        // SAFETY: same alignment & lifetime invariants as `load`, guarded by `self.writable`.
        let atomic = unsafe { AtomicU32::from_ptr(self.ptr.as_ptr().add(off).cast::<u32>()) };
        atomic.store(val, order);
    }

    fn compare_exchange(
        &self,
        off: usize,
        current: u32,
        new: u32,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u32, u32> {
        if !self.writable {
            return Err(self.load(off, failure));
        }
        debug_assert!(off.is_multiple_of(4) && off + 4 <= SQSH_V2_HEADER_FIELDS_LEN);
        // SAFETY: same alignment & lifetime invariants as `load`, guarded by `self.writable`.
        let atomic = unsafe { AtomicU32::from_ptr(self.ptr.as_ptr().add(off).cast::<u32>()) };
        atomic.compare_exchange(current, new, success, failure)
    }

    fn fetch_add(&self, off: usize, delta: u32, order: Ordering) -> u32 {
        if !self.writable {
            return self.load(off, Ordering::Relaxed);
        }
        debug_assert!(off.is_multiple_of(4) && off + 4 <= SQSH_V2_HEADER_FIELDS_LEN);
        // SAFETY: same alignment & lifetime invariants as `load`, guarded by `self.writable`.
        let atomic = unsafe { AtomicU32::from_ptr(self.ptr.as_ptr().add(off).cast::<u32>()) };
        atomic.fetch_add(delta, order)
    }

    fn release_v2_slot(&self, slot: u32) {
        if let Some(off) = sqsh_slot_state_off(slot)
            && self
                .compare_exchange(
                    off,
                    SQSH_SLOT_IN_USE,
                    SQSH_SLOT_FREE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
        {
            self.fetch_add(SQSH_OFF_RELEASE_COUNT, 1, Ordering::Release);
        }
    }

    fn release_v2_slot_for_generation(&self, slot: u32, generation: u32) {
        if self.load(SQSH_OFF_GENERATION, Ordering::Acquire) != generation {
            return;
        }
        self.release_v2_slot(slot);
    }

    fn snapshot_with_v2(&self) -> (SqshHeader, SqshV2Meta) {
        let ld = |off| self.load(off, Ordering::Relaxed);
        let hdr = SqshHeader {
            magic: ld(SQSH_OFF_MAGIC).to_le_bytes(),
            version: ld(SQSH_OFF_VERSION),
            seq: ld(SQSH_OFF_SEQ),
            active_slot: ld(SQSH_OFF_ACTIVE_SLOT),
            console_idx: ld(SQSH_OFF_CONSOLE_IDX),
            width: ld(SQSH_OFF_WIDTH),
            height: ld(SQSH_OFF_HEIGHT),
            stride: ld(SQSH_OFF_STRIDE),
            pixman_format: ld(SQSH_OFF_PIXMAN_FORMAT),
            slot0_offset: ld(SQSH_OFF_SLOT0),
            slot1_offset: ld(SQSH_OFF_SLOT1),
            slot_size: ld(SQSH_OFF_SLOT_SIZE),
            dirty_x: ld(SQSH_OFF_DIRTY_X),
            dirty_y: ld(SQSH_OFF_DIRTY_Y),
            dirty_w: ld(SQSH_OFF_DIRTY_W),
            dirty_h: ld(SQSH_OFF_DIRTY_H),
        };
        let meta = if hdr.version == SQSH_VERSION_V2 {
            let ts_lo = u64::from(ld(SQSH_OFF_PUB_TS_LO));
            let ts_hi = u64::from(ld(SQSH_OFF_PUB_TS_HI));
            SqshV2Meta {
                slot2_offset: ld(SQSH_OFF_SLOT2),
                generation: ld(SQSH_OFF_GENERATION),
                pub_ts: (ts_hi << 32) | ts_lo,
            }
        } else {
            SqshV2Meta::default()
        };
        (hdr, meta)
    }
}

impl Drop for ShmHeaderMap {
    fn drop(&mut self) {
        // SAFETY: `ptr` / `SQSH_HEADER_LEN` came directly from `mmap`.
        let _ = unsafe { rustix::mm::munmap(self.ptr.as_ptr().cast(), SQSH_HEADER_LEN) };
    }
}

/// Validated scanout geometry for one `SQSH` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScanKey {
    console_idx: u32,
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
    pixman_format: u32,
}

impl ScanKey {
    fn geometry(self) -> (u32, u32, u32, u32, u32) {
        (
            self.console_idx,
            self.width,
            self.height,
            self.stride,
            self.pixman_format,
        )
    }
}

/// Result of a single [`ShmPoller::poll`].
#[derive(Debug)]
pub enum ShmPoll {
    /// A new frame produced this display event.
    Event(DisplayEvent),
    /// `seq` unchanged since the last poll.
    Idle,
    /// `seq` changed while reading; retry promptly.
    Torn,
    /// Header not initialized or invalid; poll slowly.
    NotReady,
}

/// Synchronous `SQSH` header poller (supports negotiated v1 and 3-slot v2).
pub struct ShmPoller {
    file: File,
    file_len: u64,
    backing_id: (u64, u64),
    map: Arc<ShmHeaderMap>,
    last_seq: Option<u32>,
    last_seq_advance: Option<Instant>,
    last_key: Option<ScanKey>,
    last_generation: u32,
    last_pub_ts: Option<u64>,
}

impl fmt::Debug for ShmPoller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShmPoller")
            .field("file_len", &self.file_len)
            .field("last_seq", &self.last_seq)
            .field("last_seq_advance", &self.last_seq_advance)
            .field("last_key", &self.last_key)
            .finish_non_exhaustive()
    }
}

impl ShmPoller {
    /// Opens the `ivshmem` backing file (read-write so the duplicated fd is
    /// mappable by the compositor's `wl_shm`; falls back to read-only) and
    /// maps its header page read-only.
    pub fn open(path: &Path) -> Result<Self, FastFrameError> {
        let (file, writable) = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => (f, true),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                warn!(target: "fastframe", path = %path.display(), "ivshmem file not writable; compositor wl_shm mapping may fail");
                (File::open(path)?, false)
            }
            Err(e) => return Err(e.into()),
        };
        let metadata = file.metadata()?;
        let file_len = metadata.len();
        let backing_id = (metadata.dev(), metadata.ino());
        if file_len < SQSH_HEADER_LEN as u64 {
            return Err(FastFrameError::Shm(format!(
                "file is {file_len} bytes, smaller than the {SQSH_HEADER_LEN}-byte header page"
            )));
        }
        let map = Arc::new(ShmHeaderMap::map(&file, writable)?);
        Ok(Self {
            file,
            file_len,
            backing_id,
            map,
            last_seq: None,
            last_seq_advance: None,
            last_key: None,
            last_generation: 0,
            last_pub_ts: None,
        })
    }

    /// Forces the next valid frame to emit `ScanoutMap`.
    pub fn reset(&mut self) {
        self.last_seq = None;
        self.last_seq_advance = None;
        self.last_key = None;
        self.last_generation = 0;
        self.last_pub_ts = None;
    }

    /// Last SQSH v2 publication timestamp (when negotiated).
    pub fn last_pub_timestamp(&self) -> Option<u64> {
        self.last_pub_ts
    }

    /// Last SQSH v2 generation counter (0 for SQSH v1).
    pub fn last_generation(&self) -> u32 {
        self.last_generation
    }

    /// Current SQSH v2 host slot release counter.
    pub fn release_count(&self) -> u32 {
        self.map.load(SQSH_OFF_RELEASE_COUNT, Ordering::Acquire)
    }

    /// Returns the live console only after a valid frame while the pinned header stays valid.
    pub fn is_header_alive(&self) -> Option<u32> {
        if self.last_seq.is_none() || self.last_key.is_none() {
            return None;
        }
        let seq = self.map.load(SQSH_OFF_SEQ, Ordering::Acquire);
        if seq == 0 {
            return None;
        }
        let (hdr, meta) = self.map.snapshot_with_v2();
        fence(Ordering::Acquire);
        if hdr.seq != seq || self.map.load(SQSH_OFF_SEQ, Ordering::Relaxed) != seq {
            return None;
        }
        self.validate(&hdr, meta.slot2_offset)
            .ok()
            .map(|key| key.console_idx)
    }

    fn is_seq_fresh_at(&self, now: Instant, deadline: Duration) -> bool {
        self.last_seq_advance
            .is_some_and(|advanced| now.saturating_duration_since(advanced) < deadline)
    }

    /// Checks the header once and converts a new frame into a display event.
    pub fn poll(&mut self) -> Result<ShmPoll, FastFrameError> {
        self.poll_at(Instant::now())
    }

    fn poll_at(&mut self, now: Instant) -> Result<ShmPoll, FastFrameError> {
        let seq = self.map.load(SQSH_OFF_SEQ, Ordering::Acquire);
        if self.last_seq == Some(seq) {
            return Ok(ShmPoll::Idle);
        }
        let (hdr, meta) = self.map.snapshot_with_v2();
        fence(Ordering::Acquire);
        if self.map.load(SQSH_OFF_SEQ, Ordering::Relaxed) != seq {
            return Ok(ShmPoll::Torn);
        }
        let prev_seq = self.last_seq;
        self.last_seq = Some(seq);

        let key = match self.validate(&hdr, meta.slot2_offset) {
            Ok(k) => k,
            Err(reason) => {
                debug!(target: "fastframe", seq, reason, "SQSH header not ready");
                return Ok(ShmPoll::NotReady);
            }
        };
        let seq_gap = prev_seq.is_some_and(|prev| seq != prev.wrapping_add(1));

        // Check idle keepalive BEFORE SQSH v2 slot CAS: a consecutive same-slot
        // `0x0` keepalive refreshes liveness without touching slot ownership or
        // resetting Selkies's lossless static paint-over / `follows_source` EMA.
        if self.last_key == Some(key) && !seq_gap && hdr.dirty_w == 0 && hdr.dirty_h == 0 {
            self.last_seq_advance = Some(now);
            return Ok(ShmPoll::Idle);
        }

        let prev_generation = self.last_generation;
        let lease = if hdr.version == SQSH_VERSION_V2 {
            // Negotiated SQSH v2: require strict READY -> IN_USE CAS on the
            // published slot and bind a generation-guarded RAII lease released
            // ONLY on Smithay `wl_buffer.release` (or mailbox supersede / teardown).
            let Some(off) = sqsh_slot_state_off(hdr.active_slot) else {
                return Ok(ShmPoll::NotReady);
            };
            if self
                .map
                .compare_exchange(
                    off,
                    SQSH_SLOT_READY,
                    SQSH_SLOT_IN_USE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
            {
                self.last_seq = prev_seq;
                return Ok(ShmPoll::Torn);
            }
            if self.map.load(SQSH_OFF_GENERATION, Ordering::Acquire) != meta.generation {
                // Guest bumped generation mid-CAS; release the slot back to FREE
                // immediately so the new generation is never stranded in IN_USE.
                self.map.release_v2_slot(hdr.active_slot);
                self.last_seq = prev_seq;
                return Ok(ShmPoll::Torn);
            }
            self.last_generation = meta.generation;
            self.last_pub_ts = Some(meta.pub_ts);
            let map = Arc::clone(&self.map);
            let slot = hdr.active_slot;
            let generation = meta.generation;
            Some(ScanoutLease::new(move || {
                map.release_v2_slot_for_generation(slot, generation);
            }))
        } else {
            None
        };
        self.last_seq_advance = Some(now);

        if self.last_key != Some(key) || lease.is_some() {
            // Re-check file length via `fstat` only on initial open, geometry
            // change, or SQSH v2 generation change (steady-state slot 0/1/2
            // flips in the same generation already passed `self.validate()`).
            let steady_v2_flip = lease.is_some()
                && meta.generation == prev_generation
                && self
                    .last_key
                    .is_some_and(|previous| previous.geometry() == key.geometry());
            if !steady_v2_flip {
                self.file_len = self.file.metadata()?.len();
                if self.validate(&hdr, meta.slot2_offset).is_err() {
                    // Dropping `lease` here returns the claimed v2 slot to FREE.
                    return Ok(ShmPoll::NotReady);
                }
            }
            let fd = OwnedFd::from(self.file.try_clone()?);
            let damage = self.last_key.and_then(|previous| {
                (!seq_gap && previous.geometry() == key.geometry())
                    .then(|| dirty_rect(&hdr, key.width, key.height))
            });
            self.last_key = Some(key);
            // `WaylandState::handle_scanout_map` commits this damage directly;
            // a follow-up `UpdateMap` would cause a redundant second commit.
            return Ok(ShmPoll::Event(DisplayEvent::ScanoutMap {
                console_idx: key.console_idx,
                fd,
                backing_id: self.backing_id,
                offset: key.offset,
                width: key.width,
                height: key.height,
                stride: key.stride,
                pixman_format: key.pixman_format,
                damage,
                lease,
            }));
        }

        let (x, y, w, h) = if seq_gap {
            (0, 0, key.width as i32, key.height as i32)
        } else {
            dirty_rect(&hdr, key.width, key.height)
        };
        Ok(ShmPoll::Event(DisplayEvent::UpdateMap {
            console_idx: key.console_idx,
            x,
            y,
            width: w,
            height: h,
        }))
    }

    fn validate(&self, h: &SqshHeader, slot2_offset: u32) -> Result<ScanKey, &'static str> {
        if h.magic != SQSH_MAGIC {
            return Err("bad magic");
        }
        if h.version != SQSH_VERSION && h.version != SQSH_VERSION_V2 {
            return Err("unsupported version");
        }
        if h.version == SQSH_VERSION_V2 && !self.map.writable {
            return Err("SQSH v2 requires writable ivshmem mapping");
        }
        if h.seq == 0 {
            return Err("zero sequence");
        }
        if h.width == 0 || h.height == 0 || h.width > MAX_DIM || h.height > MAX_DIM {
            return Err("invalid dimensions");
        }
        let pixman_format = if h.pixman_format == 0 {
            PIXMAN_X8R8G8B8
        } else {
            h.pixman_format
        };
        if !is_native_xrgb_pixman(pixman_format) {
            return Err("unsupported pixman format");
        }
        if h.stride < h.width * 4 || i32::try_from(h.stride).is_err() {
            return Err("invalid stride");
        }
        let offset = match h.active_slot {
            0 => h.slot0_offset,
            1 => h.slot1_offset,
            2 if h.version == SQSH_VERSION_V2 => slot2_offset,
            _ => return Err("invalid active_slot"),
        };
        if (offset as usize) < SQSH_HEADER_LEN {
            return Err("slot overlaps header page");
        }
        let frame_bytes = u64::from(h.height) * u64::from(h.stride);
        if h.slot_size != 0 && frame_bytes > u64::from(h.slot_size) {
            return Err("frame exceeds slot_size");
        }
        let end = u64::from(offset) + frame_bytes;
        if end > self.file_len {
            return Err("frame exceeds file length");
        }
        if i32::try_from(end).is_err() {
            return Err("frame end exceeds i32::MAX");
        }
        Ok(ScanKey {
            console_idx: h.console_idx,
            offset,
            width: h.width,
            height: h.height,
            stride: h.stride,
            pixman_format,
        })
    }
}

/// Dirty rectangle clamped to the frame; zero width/height = full frame.
fn dirty_rect(h: &SqshHeader, width: u32, height: u32) -> (i32, i32, i32, i32) {
    let full = (0, 0, width as i32, height as i32);
    if h.dirty_w == 0 || h.dirty_h == 0 || h.dirty_x >= width || h.dirty_y >= height {
        return full;
    }
    let w = h.dirty_w.min(width - h.dirty_x);
    let h2 = h.dirty_h.min(height - h.dirty_y);
    // All values are bounded by MAX_DIM.
    (h.dirty_x as i32, h.dirty_y as i32, w as i32, h2 as i32)
}

fn shm_poll_delay(poll_interval: Duration, since_activity: Duration) -> Duration {
    if poll_interval <= DEFAULT_SHM_POLL_INTERVAL {
        if since_activity <= SHM_WARM_AFTER {
            SHM_HOT_POLL_INTERVAL
        } else if since_activity <= SHM_IDLE_AFTER {
            poll_interval.max(Duration::from_micros(100))
        } else {
            (poll_interval * SHM_DEFAULT_IDLE_MULTIPLIER).max(SHM_DEFAULT_IDLE_MIN)
        }
    } else if since_activity > SHM_IDLE_AFTER {
        poll_interval * SHM_EXPLICIT_IDLE_MULTIPLIER
    } else {
        poll_interval
    }
}

fn pin_shm_console(hooks: &FastFrameHooks, active: &mut Option<u32>, console_idx: u32) {
    if *active == Some(console_idx) {
        return;
    }
    if let Some(previous) = active.replace(console_idx) {
        hooks.release(previous);
    }
}

fn release_shm_console(hooks: &FastFrameHooks, active: &mut Option<u32>) -> bool {
    if let Some(previous) = active.take() {
        hooks.release(previous);
        true
    } else {
        false
    }
}

fn handle_shm_idle(
    poller: &mut ShmPoller,
    hooks: &FastFrameHooks,
    active_console: &mut Option<u32>,
    last_keepalive: &mut Option<Instant>,
    now: Instant,
    stale_deadline: Duration,
) {
    if let Some(console_idx) = poller.is_header_alive() {
        if poller.is_seq_fresh_at(now, stale_deadline) {
            pin_shm_console(hooks, active_console, console_idx);
            if last_keepalive.is_none_or(|last: Instant| {
                now.saturating_duration_since(last) >= SHM_KEEPALIVE_INTERVAL
            }) {
                hooks.keepalive(console_idx);
                *last_keepalive = Some(now);
            }
        } else {
            release_shm_console(hooks, active_console);
        }
    } else if release_shm_console(hooks, active_console) {
        poller.reset();
    }
}

fn handle_shm_not_ready(
    poller: &mut ShmPoller,
    hooks: &FastFrameHooks,
    active_console: &mut Option<u32>,
) {
    release_shm_console(hooks, active_console);
    poller.reset();
}

/// Polls the `SQSH` header of `shm_path` and emits zero-copy
/// `ScanoutMap` / `UpdateMap` events until shutdown. Returns `Err` if the
/// file cannot be opened/mapped or the display consumer goes away.
pub async fn run_ivshmem_poller(
    shm_path: PathBuf,
    display_tx: mpsc::Sender<DisplayEvent>,
    poll_interval: Duration,
    shutdown: watch::Receiver<bool>,
) -> Result<(), FastFrameError> {
    run_ivshmem_poller_with_hooks(
        shm_path,
        display_tx,
        poll_interval,
        FastFrameHooks::default(),
        shutdown,
    )
    .await
}

/// [`run_ivshmem_poller`] with arbiter keepalive and immediate-release hooks.
pub async fn run_ivshmem_poller_with_hooks(
    shm_path: PathBuf,
    display_tx: mpsc::Sender<DisplayEvent>,
    poll_interval: Duration,
    hooks: FastFrameHooks,
    shutdown: watch::Receiver<bool>,
) -> Result<(), FastFrameError> {
    run_ivshmem_poller_with_hooks_and_automation(
        shm_path,
        display_tx,
        poll_interval,
        hooks,
        None,
        shutdown,
    )
    .await
}

fn send_display_from_os_thread(
    tx: &mpsc::Sender<DisplayEvent>,
    mut ev: DisplayEvent,
    stop: &AtomicBool,
) -> Result<(), FastFrameError> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        match tx.try_send(ev) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(FastFrameError::ChannelClosed("display"));
            }
            Err(mpsc::error::TrySendError::Full(returned)) => {
                ev = returned;
                std::thread::park_timeout(SHM_HOT_POLL_INTERVAL);
            }
        }
    }
}

/// SQSH poller with an optional demand-driven host-side framebuffer snapshot tap,
/// executed on a dedicated `"sqsh-poller"` OS thread (`park_timeout(250 µs)` off
/// Tokio's 1 ms timer wheel) with atomic stop + clean join on shutdown.
pub async fn run_ivshmem_poller_with_hooks_and_automation(
    shm_path: PathBuf,
    display_tx: mpsc::Sender<DisplayEvent>,
    poll_interval: Duration,
    hooks: FastFrameHooks,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), FastFrameError> {
    let mut poller = ShmPoller::open(&shm_path)?;
    info!(
        target: "fastframe",
        path = %shm_path.display(),
        file_len = poller.file_len,
        "SQSH ivshmem poller started (dedicated OS thread)"
    );
    if *shutdown.borrow() {
        return Ok(());
    }

    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let (done_tx, mut done_rx) = oneshot::channel::<Result<(), FastFrameError>>();
    let join_handle = std::thread::Builder::new()
        .name("sqsh-poller".to_string())
        .spawn(move || {
            let mut automation =
                automation_hub.map(|hub| DisplayAutomationTap::new_demand_driven(hub, 0));
            let mut last_activity = Instant::now();
            let mut last_keepalive = None;
            let mut active_console = None;
            let result = loop {
                if thread_stop.load(Ordering::Acquire) {
                    break Ok(());
                }
                let now = Instant::now();
                let delay = match poller.poll() {
                    Ok(ShmPoll::Event(ev)) => {
                        last_activity = now;
                        last_keepalive = Some(now);
                        let console_idx = match &ev {
                            DisplayEvent::ScanoutMap { console_idx, .. }
                            | DisplayEvent::UpdateMap { console_idx, .. } => Some(*console_idx),
                            _ => None,
                        };
                        if let Some(console_idx) = console_idx {
                            pin_shm_console(&hooks, &mut active_console, console_idx);
                        }
                        if let Some(tap) = automation.as_mut() {
                            tap.observe(&ev);
                        }
                        if let Err(err) = send_display_from_os_thread(&display_tx, ev, &thread_stop)
                        {
                            break Err(err);
                        }
                        shm_poll_delay(poll_interval, Duration::ZERO)
                    }
                    Ok(ShmPoll::Torn) => {
                        last_activity = now;
                        shm_poll_delay(poll_interval, Duration::ZERO)
                    }
                    Ok(ShmPoll::Idle) => {
                        handle_shm_idle(
                            &mut poller,
                            &hooks,
                            &mut active_console,
                            &mut last_keepalive,
                            now,
                            SHM_STALE_SEQ_DEADLINE,
                        );
                        shm_poll_delay(poll_interval, now.saturating_duration_since(last_activity))
                    }
                    Ok(ShmPoll::NotReady) => {
                        handle_shm_not_ready(&mut poller, &hooks, &mut active_console);
                        SHM_NOT_READY_INTERVAL
                    }
                    Err(e) => {
                        handle_shm_not_ready(&mut poller, &hooks, &mut active_console);
                        warn!(target: "fastframe", err = %e, "SQSH poll failed");
                        SHM_NOT_READY_INTERVAL
                    }
                };
                if thread_stop.load(Ordering::Acquire) {
                    break Ok(());
                }
                std::thread::park_timeout(delay);
            };
            release_shm_console(&hooks, &mut active_console);
            let _ = done_tx.send(result);
        })
        .map_err(|e| FastFrameError::Shm(format!("spawn sqsh-poller thread: {e}")))?;

    struct PollerThreadStopGuard {
        stop: Arc<AtomicBool>,
        thread: std::thread::Thread,
    }

    impl Drop for PollerThreadStopGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.thread.unpark();
        }
    }

    let _stop_guard = PollerThreadStopGuard {
        stop: Arc::clone(&stop),
        thread: join_handle.thread().clone(),
    };
    let result = tokio::select! {
        res = &mut done_rx => res.unwrap_or(Ok(())),
        () = shutdown_signal(&mut shutdown) => Ok(()),
    };
    drop(_stop_guard);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = join_handle.join();
    })
    .await;
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;
    use std::sync::atomic::AtomicUsize;

    struct XorShift(u64);
    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    fn roundtrip(src: &[u8]) {
        let comp = lz4_compress_block(src);
        let mut out = vec![0u8; src.len()];
        let n = lz4_decompress_block(&comp, &mut out).expect("decompress");
        assert_eq!(n, src.len());
        assert_eq!(out, src);
    }

    // ---- SQFF header ----

    #[test]
    fn sqff_header_exact_layout() {
        let hdr = SqffHeader {
            msg_type: 2,
            console_idx: 1,
            flags: SQFF_FLAG_KEYFRAME | SQFF_FLAG_UNCOMPRESSED_TILES,
            width: 0x0102_0304,
            height: 0x0506_0708,
            stride: 0x090A_0B0C,
            seq: 0x0D0E_0F10,
            payload_len: 0x1112_1314,
            rect_count: 0x1516_1718,
        };
        let b = hdr.encode();
        assert_eq!(
            b,
            [
                b'S', b'Q', b'F', b'F', 1, 2, 1, 3, 0x04, 0x03, 0x02, 0x01, 0x08, 0x07, 0x06, 0x05,
                0x0C, 0x0B, 0x0A, 0x09, 0x10, 0x0F, 0x0E, 0x0D, 0x14, 0x13, 0x12, 0x11, 0x18, 0x17,
                0x16, 0x15,
            ]
        );
        assert_eq!(SqffHeader::decode(&b).expect("decode"), hdr);
        assert_eq!(hdr.kind(), Some(SqffMsgType::FrameLz4Tiles));
    }

    #[test]
    fn sqff_header_rejects_bad_magic_and_version() {
        let mut b = SqffHeader::new(SqffMsgType::Heartbeat).encode();
        b[4] = 2;
        assert!(SqffHeader::decode(&b).is_err());
        b[4] = 1;
        b[0] = b'X';
        assert!(SqffHeader::decode(&b).is_err());
    }

    #[test]
    fn msg_type_mapping() {
        for v in 1..=8u8 {
            assert_eq!(SqffMsgType::from_u8(v).map(SqffMsgType::as_u8), Some(v));
        }
        assert_eq!(SqffMsgType::from_u8(0), None);
        assert_eq!(SqffMsgType::from_u8(9), None);
    }

    // ---- LZ4 ----

    #[test]
    fn lz4_known_vectors() {
        // 1 literal 'a', match offset 1 len 6, then last literals "bcdef".
        let block = [0x12, b'a', 0x01, 0x00, 0x50, b'b', b'c', b'd', b'e', b'f'];
        let mut out = [0u8; 12];
        assert_eq!(lz4_decompress_block(&block, &mut out).expect("ok"), 12);
        assert_eq!(&out, b"aaaaaaabcdef");

        // "abc" then overlapping match offset 3 len 10.
        let block = [0x36, b'a', b'b', b'c', 0x03, 0x00, 0x00];
        let mut out = [0u8; 13];
        assert_eq!(lz4_decompress_block(&block, &mut out).expect("ok"), 13);
        assert_eq!(&out, b"abcabcabcabca");

        // Empty block.
        let mut out = [0u8; 0];
        assert_eq!(lz4_decompress_block(&[0x00], &mut out).expect("ok"), 0);
    }

    #[test]
    fn lz4_overlap_matches_naive() {
        for offset in 1..=9usize {
            for ml in 4..=40usize {
                let lits: Vec<u8> = (0..offset as u8).map(|i| i.wrapping_mul(37) + 1).collect();
                let mut block = Vec::new();
                lz4_emit_sequence(&mut block, &lits, offset, ml);
                lz4_emit_last_literals(&mut block, &[]);
                let mut expected = lits.clone();
                for _ in 0..ml {
                    let b = expected[expected.len() - offset];
                    expected.push(b);
                }
                let mut out = vec![0u8; expected.len()];
                let n = lz4_decompress_block(&block, &mut out).expect("ok");
                assert_eq!(n, expected.len());
                assert_eq!(out, expected, "offset {offset} ml {ml}");
            }
        }
    }

    #[test]
    fn lz4_roundtrips() {
        let mut rng = XorShift(0x9E37_79B9_7F4A_7C15);
        for n in 0..64 {
            roundtrip(&rng.bytes(n));
            roundtrip(&vec![0xAB; n]);
        }
        roundtrip(&rng.bytes(300_000));
        roundtrip(&vec![0u8; 1 << 20]);
        let pattern: Vec<u8> = (0..500_000u32)
            .map(|i| (i % 251) as u8 ^ (i / 4096) as u8)
            .collect();
        roundtrip(&pattern);
        // BGRA-like gradient with long runs.
        let frame: Vec<u8> = (0..256 * 256)
            .flat_map(|i: u32| [(i % 256) as u8, (i / 256) as u8, 0x40, 0xFF])
            .collect();
        roundtrip(&frame);
        let comp = lz4_compress_block(&vec![7u8; 100_000]);
        assert!(
            comp.len() < 1_000,
            "RLE should compress well: {}",
            comp.len()
        );
    }

    #[test]
    fn lz4_compressed_output_respects_end_rules() {
        let src = vec![1u8; 1000];
        let comp = lz4_compress_block(&src);
        // Final sequence is literal-only with >= 5 literals.
        let mut out = vec![0u8; 1000];
        assert_eq!(lz4_decompress_block(&comp, &mut out).expect("ok"), 1000);
        assert_eq!(&comp[comp.len() - 5..], &[1, 1, 1, 1, 1]);
    }

    #[test]
    fn lz4_rejects_malformed() {
        let mut out = [0u8; 64];
        assert!(lz4_decompress_block(&[], &mut out).is_err());
        // offset 0
        assert!(lz4_decompress_block(&[0x10, b'a', 0x00, 0x00, 0x00], &mut out).is_err());
        // offset beyond output
        assert!(lz4_decompress_block(&[0x10, b'a', 0x02, 0x00, 0x00], &mut out).is_err());
        // truncated literals
        assert!(lz4_decompress_block(&[0x50, b'a', b'b'], &mut out).is_err());
        // truncated offset
        assert!(lz4_decompress_block(&[0x10, b'a', 0x01], &mut out).is_err());
        // truncated extended literal length
        assert!(lz4_decompress_block(&[0xF0, 0xFF, 0xFF], &mut out).is_err());
        // output too small for literals
        let mut tiny = [0u8; 2];
        assert!(lz4_decompress_block(&[0x50, 1, 2, 3, 4, 5], &mut tiny).is_err());
        // output too small for match
        let mut small = [0u8; 4];
        assert!(lz4_decompress_block(&[0x1F, b'a', 0x01, 0x00, 0x00, 0x00], &mut small).is_err());
        // huge extended match length
        let mut evil = vec![0x1F, b'a', 0x01, 0x00];
        evil.extend(std::iter::repeat_n(0xFF, 10_000));
        evil.push(0);
        assert!(lz4_decompress_block(&evil, &mut out).is_err());
    }

    #[test]
    fn lz4_random_input_never_panics() {
        let mut rng = XorShift(0x1234_5678_9ABC_DEF1);
        let mut out = vec![0u8; 4096];
        for i in 0..20_000 {
            let src = rng.bytes(1 + i % 97);
            let _ = lz4_decompress_block(&src, &mut out);
        }
        // Corrupted valid streams.
        let base = lz4_compress_block(&rng.bytes(2048).repeat(2));
        for _ in 0..5_000 {
            let mut s = base.clone();
            let idx = (rng.next() as usize) % s.len();
            s[idx] = rng.next() as u8;
            let _ = lz4_decompress_block(&s, &mut out);
        }
    }

    // ---- Tiles / assembler ----

    fn tile_bytes(x: u32, y: u32, w: u32, h: u32, pixels: &[u8], compress: bool) -> Vec<u8> {
        let body = if compress {
            lz4_compress_block(pixels)
        } else {
            pixels.to_vec()
        };
        let mut v = Vec::new();
        for f in [x, y, w, h, body.len() as u32] {
            v.extend_from_slice(&f.to_le_bytes());
        }
        v.extend_from_slice(&body);
        v
    }

    fn tiles_hdr(console: u8, w: u32, h: u32, flags: u8, rects: u32, len: usize) -> SqffHeader {
        SqffHeader {
            msg_type: SqffMsgType::FrameLz4Tiles.as_u8(),
            console_idx: console,
            flags,
            width: w,
            height: h,
            stride: w * 4,
            seq: 0,
            payload_len: len as u32,
            rect_count: rects,
        }
    }

    #[test]
    fn assembler_first_frame_then_updates() {
        let mut asm = FrameAssembler::new();
        let px: Vec<u8> = (0..2 * 2 * 4).map(|i| i as u8 + 1).collect();
        let payload = tile_bytes(1, 1, 2, 2, &px, true);
        let hdr = tiles_hdr(0, 4, 3, 0, 1, payload.len());

        let evs = asm.handle_lz4_tiles(&hdr, &payload).expect("first");
        assert_eq!(evs.len(), 1);
        match &evs[0] {
            DisplayEvent::ScanoutInline {
                console_idx,
                width,
                height,
                stride,
                pixman_format,
                data,
            } => {
                assert_eq!((*console_idx, *width, *height, *stride), (0, 4, 3, 16));
                assert_eq!(*pixman_format, PIXMAN_X8R8G8B8);
                assert_eq!(data.len(), 48);
                assert_eq!(&data[16 + 4..16 + 12], &px[0..8]);
                assert_eq!(&data[32 + 4..32 + 12], &px[8..16]);
                assert!(data[0..16].iter().all(|&b| b == 0));
            }
            other => panic!("unexpected {other:?}"),
        }

        let evs = asm.handle_lz4_tiles(&hdr, &payload).expect("second");
        match &evs[0] {
            DisplayEvent::UpdateInline {
                console_idx,
                x,
                y,
                width,
                height,
                stride,
                data,
                ..
            } => {
                assert_eq!(
                    (*console_idx, *x, *y, *width, *height, *stride),
                    (0, 1, 1, 2, 2, 8)
                );
                assert_eq!(data, &px);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Keyframe flag forces a full scanout.
        let key = tiles_hdr(0, 4, 3, SQFF_FLAG_KEYFRAME, 1, payload.len());
        let evs = asm.handle_lz4_tiles(&key, &payload).expect("key");
        assert!(matches!(evs[0], DisplayEvent::ScanoutInline { .. }));

        // Other console is independent.
        let other = tiles_hdr(1, 4, 3, 0, 1, payload.len());
        let evs = asm.handle_lz4_tiles(&other, &payload).expect("console1");
        assert!(matches!(
            evs[0],
            DisplayEvent::ScanoutInline { console_idx: 1, .. }
        ));

        // Geometry change forces a full scanout.
        let bigger = tiles_hdr(0, 8, 8, 0, 1, payload.len());
        let evs = asm.handle_lz4_tiles(&bigger, &payload).expect("resize");
        assert!(matches!(
            evs[0],
            DisplayEvent::ScanoutInline {
                width: 8,
                height: 8,
                ..
            }
        ));
    }

    #[test]
    fn assembler_uncompressed_tiles_and_multi_tile() {
        let mut asm = FrameAssembler::new();
        let a = vec![0x11u8; 4 * 4];
        let b = vec![0x22u8; 2 * 4];
        let mut payload = tile_bytes(0, 0, 4, 1, &a, false);
        payload.extend(tile_bytes(2, 1, 1, 2, &b, false));
        let hdr = tiles_hdr(0, 4, 3, SQFF_FLAG_UNCOMPRESSED_TILES, 2, payload.len());
        let evs = asm.handle_lz4_tiles(&hdr, &payload).expect("ok");
        let DisplayEvent::ScanoutInline { data, .. } = &evs[0] else {
            panic!("expected scanout");
        };
        assert!(data[0..16].iter().all(|&v| v == 0x11));
        assert_eq!(&data[16 + 8..16 + 12], &[0x22; 4]);
        assert_eq!(&data[32 + 8..32 + 12], &[0x22; 4]);
        assert!(data[16..16 + 8].iter().all(|&v| v == 0));
        let evs = asm.handle_lz4_tiles(&hdr, &payload).expect("ok");
        assert_eq!(evs.len(), 2);
    }

    #[test]
    fn assembler_rejects_bad_tiles() {
        let mut asm = FrameAssembler::new();
        let px = vec![1u8; 16];
        // Out of bounds.
        let p = tile_bytes(3, 0, 2, 2, &px, true);
        assert!(
            asm.handle_lz4_tiles(&tiles_hdr(0, 4, 4, 0, 1, p.len()), &p)
                .is_err()
        );
        // Too many rects.
        assert!(
            asm.handle_lz4_tiles(&tiles_hdr(0, 4, 4, 0, MAX_TILES + 1, 0), &[])
                .is_err()
        );
        // Truncated.
        let p = tile_bytes(0, 0, 2, 2, &px, true);
        assert!(
            asm.handle_lz4_tiles(&tiles_hdr(0, 4, 4, 0, 1, p.len()), &p[..p.len() - 1])
                .is_err()
        );
        // Trailing junk.
        let mut j = p.clone();
        j.push(0);
        assert!(
            asm.handle_lz4_tiles(&tiles_hdr(0, 4, 4, 0, 1, j.len()), &j)
                .is_err()
        );
        // Wrong decompressed size.
        let short = tile_bytes(0, 0, 2, 2, &px[..8], true);
        let mut fixed = short.clone();
        fixed[8..12].copy_from_slice(&2u32.to_le_bytes());
        assert!(
            asm.handle_lz4_tiles(&tiles_hdr(0, 4, 4, 0, 1, fixed.len()), &fixed)
                .is_err()
        );
        // Uncompressed length mismatch.
        let p = tile_bytes(0, 0, 2, 2, &px[..12], false);
        let h = tiles_hdr(0, 4, 4, SQFF_FLAG_UNCOMPRESSED_TILES, 1, p.len());
        assert!(asm.handle_lz4_tiles(&h, &p).is_err());
        // Oversized dims.
        assert!(
            asm.handle_lz4_tiles(&tiles_hdr(0, MAX_DIM + 1, 4, 0, 0, 0), &[])
                .is_err()
        );
        // Failed frames don't establish geometry.
        let ok = tile_bytes(0, 0, 2, 2, &px, true);
        let evs = asm
            .handle_lz4_tiles(&tiles_hdr(0, 4, 4, 0, 1, ok.len()), &ok)
            .expect("ok");
        assert!(matches!(evs[0], DisplayEvent::ScanoutInline { .. }));
    }

    #[test]
    fn assembler_500_lz4_frames_keep_exact_pixels_and_bounded_capacity() {
        const TILE: u32 = 64;
        const WIDTH: u32 = 128;
        const FRAME_BYTES: usize = (WIDTH * TILE * 4) as usize;
        const TILE_BYTES: usize = (TILE * TILE * 4) as usize;

        let mut asm = FrameAssembler::new();
        let mut events = Vec::new();
        let mut shadow = vec![0u8; FRAME_BYTES];
        let mut reference = vec![0u8; FRAME_BYTES];
        let mut scratch_ptr = None;
        let mut scratch_capacity = 0;
        let mut event_capacity = 0;

        for frame in 0..500u32 {
            let x = (frame & 1) * TILE;
            let pixels: Vec<u8> = (0..TILE_BYTES)
                .map(|i| (i as u32).wrapping_mul(31).wrapping_add(frame * 17) as u8)
                .collect();
            let payload = tile_bytes(x, 0, TILE, TILE, &pixels, true);
            let flags = if frame == 0 { SQFF_FLAG_KEYFRAME } else { 0 };
            let mut hdr = tiles_hdr(0, WIDTH, TILE, flags, 1, payload.len());
            hdr.seq = frame;
            asm.handle_lz4_tiles_into(&hdr, &payload, &mut events)
                .expect("tile frame");

            if frame == 0 {
                reference.fill(0);
            }
            for row in 0..TILE as usize {
                let src = row * TILE as usize * 4;
                let dst = row * WIDTH as usize * 4 + x as usize * 4;
                reference[dst..dst + TILE as usize * 4]
                    .copy_from_slice(&pixels[src..src + TILE as usize * 4]);
            }

            assert_eq!(events.len(), 1);
            match events.remove(0) {
                DisplayEvent::ScanoutInline {
                    width,
                    height,
                    stride,
                    data,
                    ..
                } => {
                    assert_eq!(frame, 0);
                    assert_eq!((width, height, stride), (WIDTH, TILE, WIDTH * 4));
                    shadow.copy_from_slice(&data);
                }
                DisplayEvent::UpdateInline {
                    console_idx,
                    x: actual_x,
                    y,
                    width,
                    height,
                    stride,
                    data,
                    ..
                } => {
                    assert!(frame > 0);
                    assert_eq!(
                        (console_idx, actual_x, y, width, height, stride),
                        (0, x as i32, 0, TILE as i32, TILE as i32, TILE * 4)
                    );
                    assert_eq!(data, pixels);
                    for row in 0..TILE as usize {
                        let src = row * TILE as usize * 4;
                        let dst = row * WIDTH as usize * 4 + x as usize * 4;
                        shadow[dst..dst + TILE as usize * 4]
                            .copy_from_slice(&data[src..src + TILE as usize * 4]);
                    }
                }
                other => panic!("unexpected {other:?}"),
            }
            assert_eq!(shadow, reference, "assembled pixels at frame {frame}");

            scratch_capacity = scratch_capacity.max(asm.tile_scratch.capacity());
            event_capacity = event_capacity.max(events.capacity());
            let ptr = asm.tile_scratch.as_ptr();
            if let Some(first) = scratch_ptr {
                assert_eq!(ptr, first, "tile scratch reallocated at frame {frame}");
            } else {
                scratch_ptr = Some(ptr);
            }
        }
        assert_eq!(scratch_capacity, TILE_BYTES);
        assert!(event_capacity <= 4, "event list grew to {event_capacity}");
    }

    #[test]
    fn assembler_raw_frames() {
        let mut asm = FrameAssembler::new();
        let mut hdr = SqffHeader::new(SqffMsgType::FrameRawBgra);
        hdr.width = 2;
        hdr.height = 2;
        hdr.stride = 12;
        let ev = asm.handle_raw(&hdr, vec![5; 24]).expect("ok");
        assert!(matches!(
            ev,
            DisplayEvent::ScanoutInline {
                width: 2,
                height: 2,
                stride: 12,
                ..
            }
        ));
        assert!(asm.handle_raw(&hdr, vec![5; 23]).is_err());
        hdr.stride = 4;
        assert!(asm.handle_raw(&hdr, vec![5; 8]).is_err());
        hdr.stride = 8;
        hdr.width = 0;
        assert!(asm.handle_raw(&hdr, vec![]).is_err());

        // After a raw frame, same-geometry tiles are incremental.
        let px = vec![9u8; 4];
        let p = tile_bytes(1, 1, 1, 1, &px, true);
        let evs = asm
            .handle_lz4_tiles(&tiles_hdr(0, 2, 2, 0, 1, p.len()), &p)
            .expect("ok");
        assert!(matches!(
            evs[0],
            DisplayEvent::UpdateInline { x: 1, y: 1, .. }
        ));
    }

    // ---- TCP ----

    async fn send_msg(s: &mut TcpStream, mut hdr: SqffHeader, payload: &[u8]) {
        hdr.payload_len = payload.len() as u32;
        s.write_all(&hdr.encode()).await.expect("write hdr");
        s.write_all(payload).await.expect("write payload");
    }

    async fn read_msg(s: &mut TcpStream) -> Option<(SqffHeader, Vec<u8>)> {
        loop {
            let raw = read_header(s).await.ok()??;
            let hdr = SqffHeader::decode(&raw).expect("decode");
            let payload = read_payload(s, hdr.payload_len as usize).await.ok()?;
            if hdr.kind() != Some(SqffMsgType::Heartbeat) {
                return Some((hdr, payload));
            }
        }
    }

    async fn timeout<F: std::future::Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(5), f)
            .await
            .expect("timed out")
    }

    #[tokio::test]
    async fn tcp_end_to_end_and_replacement() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (display_tx, mut display_rx) = mpsc::channel(16);
        let (clip_from_guest_tx, mut clip_from_guest_rx) = mpsc::channel(4);
        let (clip_to_guest_tx, clip_to_guest_rx) = mpsc::channel(4);
        let (png_from_guest_tx, mut png_from_guest_rx) = mpsc::channel(4);
        let (png_to_guest_tx, png_to_guest_rx) = mpsc::channel(4);
        let (audio_out_tx, mut audio_out_rx) = mpsc::channel(4);
        let (audio_in_tx, audio_in_rx) = mpsc::channel(4);
        let (resize_tx, resize_rx) = mpsc::channel(4);
        let mut ch = FastFrameChannels::new(display_tx);
        let automation = Arc::new(FrameSnapshotHub::new());
        ch.automation_hub = Some(Arc::clone(&automation));
        ch.clipboard_text_tx = Some(clip_from_guest_tx);
        ch.clipboard_text_rx = Some(clip_to_guest_rx);
        ch.clipboard_png_tx = Some(png_from_guest_tx);
        ch.clipboard_png_rx = Some(png_to_guest_rx);
        ch.audio_out_tx = Some(audio_out_tx);
        ch.audio_in_rx = Some(audio_in_rx);
        ch.resize_rx = Some(resize_rx);
        let (sd_tx, sd_rx) = watch::channel(false);
        let server = tokio::spawn(run_tcp_listener(listener, ch, MAX_FRAME_BYTES, sd_rx));

        let mut c1 = TcpStream::connect(addr).await.expect("connect");

        // Raw frame.
        let mut hdr = SqffHeader::new(SqffMsgType::FrameRawBgra);
        hdr.width = 2;
        hdr.height = 1;
        hdr.stride = 8;
        send_msg(&mut c1, hdr, &[1, 2, 3, 4, 5, 6, 7, 8]).await;
        match timeout(display_rx.recv()).await.expect("event") {
            DisplayEvent::ScanoutInline {
                width,
                height,
                data,
                ..
            } => {
                assert_eq!((width, height), (2, 1));
                assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8]);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(automation.dimensions(), Some((2, 1)));
        assert_eq!(
            &*automation.snapshot().unwrap().pixels,
            &[1, 2, 3, 4, 5, 6, 7, 8]
        );

        // Incremental tile on same geometry.
        let px = [9u8; 4];
        let tile = tile_bytes(1, 0, 1, 1, &px, true);
        let th = tiles_hdr(0, 2, 1, 0, 1, tile.len());
        send_msg(&mut c1, th, &tile).await;
        assert!(matches!(
            timeout(display_rx.recv()).await.expect("event"),
            DisplayEvent::UpdateInline {
                x: 1,
                y: 0,
                width: 1,
                height: 1,
                ..
            }
        ));
        assert_eq!(automation.snapshot().unwrap().pixels[4..], [9, 9, 9, 9]);

        // Guest -> host channels.
        send_msg(
            &mut c1,
            SqffHeader::new(SqffMsgType::ClipboardText),
            "héllo".as_bytes(),
        )
        .await;
        assert_eq!(
            timeout(clip_from_guest_rx.recv()).await,
            Some(ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "héllo".into()
            })
        );
        send_msg(
            &mut c1,
            SqffHeader::new(SqffMsgType::ClipboardPng),
            b"\x89PNG",
        )
        .await;
        assert_eq!(
            timeout(png_from_guest_rx.recv()).await,
            Some(b"\x89PNG".to_vec())
        );
        send_msg(
            &mut c1,
            SqffHeader::new(SqffMsgType::AudioOutPcm48k),
            &[0, 1, 2, 3],
        )
        .await;
        assert_eq!(timeout(audio_out_rx.recv()).await, Some(vec![0, 1, 2, 3]));
        // Unknown type and heartbeat are skipped.
        let mut unk = SqffHeader::new(SqffMsgType::Heartbeat);
        unk.msg_type = 200;
        send_msg(&mut c1, unk, &[1, 2, 3]).await;
        send_msg(&mut c1, SqffHeader::new(SqffMsgType::Heartbeat), &[]).await;

        // Host -> guest channels.
        resize_tx.send((1, 1920, 1080)).await.expect("resize");
        let (h, p) = timeout(read_msg(&mut c1)).await.expect("resize msg");
        assert_eq!(h.kind(), Some(SqffMsgType::ResizeCmd));
        assert_eq!(
            (h.console_idx, h.width, h.height, h.payload_len),
            (1, 1920, 1080, 0)
        );
        assert!(p.is_empty());

        clip_to_guest_tx
            .send(ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "to guest".into(),
            })
            .await
            .expect("clip");
        let (h, p) = timeout(read_msg(&mut c1)).await.expect("clip msg");
        assert_eq!(h.kind(), Some(SqffMsgType::ClipboardText));
        assert_eq!(p, b"to guest");

        png_to_guest_tx.send(vec![7; 10]).await.expect("png");
        let (h, p) = timeout(read_msg(&mut c1)).await.expect("png msg");
        assert_eq!(h.kind(), Some(SqffMsgType::ClipboardPng));
        assert_eq!(p, vec![7; 10]);

        audio_in_tx.send(vec![1; 16]).await.expect("audio");
        let (h, p) = timeout(read_msg(&mut c1)).await.expect("audio msg");
        assert_eq!(h.kind(), Some(SqffMsgType::AudioInPcm48k));
        assert_eq!(p, vec![1; 16]);

        // A second guest replaces the first; geometry state resets.
        let mut c2 = TcpStream::connect(addr).await.expect("connect 2");
        assert!(
            timeout(read_msg(&mut c1)).await.is_none(),
            "old guest closed"
        );
        send_msg(&mut c2, th, &tile).await;
        assert!(matches!(
            timeout(display_rx.recv()).await.expect("event"),
            DisplayEvent::ScanoutInline {
                width: 2,
                height: 1,
                ..
            }
        ));
        resize_tx.send((0, 800, 600)).await.expect("resize");
        let (h, _) = timeout(read_msg(&mut c2)).await.expect("resize msg");
        assert_eq!((h.width, h.height), (800, 600));

        // Protocol violation closes the connection but not the server.
        let mut bad = SqffHeader::new(SqffMsgType::ClipboardText).encode();
        bad[0] = b'Z';
        c2.write_all(&bad).await.expect("write");
        assert!(timeout(read_msg(&mut c2)).await.is_none());

        let mut c3 = TcpStream::connect(addr).await.expect("connect 3");
        let mut big = SqffHeader::new(SqffMsgType::ClipboardText);
        big.payload_len = (MAX_CLIPBOARD_BYTES + 1) as u32;
        c3.write_all(&big.encode()).await.expect("write");
        assert!(
            timeout(read_msg(&mut c3)).await.is_none(),
            "oversized payload rejected"
        );

        sd_tx.send(true).expect("shutdown");
        timeout(server).await.expect("join").expect("server ok");
    }

    #[tokio::test]
    async fn tcp_heartbeat_and_display_closed_is_fatal() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (display_tx, display_rx) = mpsc::channel(1);
        let (_sd_tx, sd_rx) = watch::channel(false);
        let server = tokio::spawn(run_tcp_listener(
            listener,
            FastFrameChannels::new(display_tx),
            1024,
            sd_rx,
        ));
        let mut c = TcpStream::connect(addr).await.expect("connect");
        let raw = timeout(read_header(&mut c))
            .await
            .expect("io")
            .expect("hdr");
        let hb = SqffHeader::decode(&raw).expect("decode");
        assert_eq!(hb.kind(), Some(SqffMsgType::Heartbeat));

        // Frame over the configured cap closes the connection.
        let mut hdr = SqffHeader::new(SqffMsgType::FrameRawBgra);
        hdr.width = 32;
        hdr.height = 32;
        hdr.stride = 128;
        send_msg(&mut c, hdr, &vec![0; 4096]).await;
        assert!(timeout(read_msg(&mut c)).await.is_none());

        drop(display_rx);
        let mut c = TcpStream::connect(addr).await.expect("connect");
        hdr.width = 4;
        hdr.height = 1;
        hdr.stride = 16;
        send_msg(&mut c, hdr, &[0; 16]).await;
        let res = timeout(server).await.expect("join");
        assert!(matches!(res, Err(FastFrameError::ChannelClosed(_))));
    }

    #[tokio::test]
    async fn tcp_heartbeat_flags_control_capture_ownership() {
        use crate::dbus::display::FastFrameActivity;
        use std::sync::atomic::AtomicU64;

        let activity = FastFrameActivity::with_window(Duration::from_millis(1500));
        let t0 = Instant::now();
        let clock = Arc::new(AtomicU64::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (display_tx, mut display_rx) = mpsc::channel(8);
        let (keepalive_tx, mut keepalive_rx) = mpsc::channel(32);
        let (release_tx, mut release_rx) = mpsc::channel(4);
        let mut channels = FastFrameChannels::new(display_tx);
        let keepalive_activity = Arc::clone(&activity);
        let keepalive_clock = Arc::clone(&clock);
        let release_activity = Arc::clone(&activity);
        channels.hooks = FastFrameHooks {
            on_keepalive: Some(Arc::new(move |console_idx| {
                let elapsed = keepalive_clock.load(Ordering::Relaxed);
                keepalive_activity.touch_alive_at(console_idx, t0 + Duration::from_millis(elapsed));
                let _ = keepalive_tx.try_send(console_idx);
            })),
            on_release: Some(Arc::new(move |console_idx| {
                release_activity.release(console_idx);
                let _ = release_tx.try_send(console_idx);
            })),
        };
        let (sd_tx, sd_rx) = watch::channel(false);
        let server = tokio::spawn(run_tcp_listener(listener, channels, MAX_FRAME_BYTES, sd_rx));
        let mut client = TcpStream::connect(addr).await.expect("connect");

        // Transport-only and inactive keyframe heartbeats never claim capture.
        send_msg(&mut client, SqffHeader::new(SqffMsgType::Heartbeat), &[]).await;
        let mut inactive = SqffHeader::new(SqffMsgType::Heartbeat);
        inactive.flags = SQFF_FLAG_KEYFRAME;
        send_msg(&mut client, inactive, &[]).await;
        let mut raw = SqffHeader::new(SqffMsgType::FrameRawBgra);
        raw.width = 2;
        raw.height = 1;
        raw.stride = 8;
        send_msg(&mut client, raw, &[0; 8]).await;
        assert!(matches!(
            timeout(display_rx.recv()).await,
            Some(DisplayEvent::ScanoutInline { .. })
        ));
        assert!(keepalive_rx.try_recv().is_err());

        activity.mark_frame_at(0, t0);
        for elapsed_ms in [250, 500, 750, 1000, 1250, 1500, 1750, 2000, 2250] {
            clock.store(elapsed_ms, Ordering::Relaxed);
            send_msg(&mut client, SqffHeader::new(SqffMsgType::Heartbeat), &[]).await;
            let mut active = SqffHeader::new(SqffMsgType::Heartbeat);
            active.flags = SQFF_FLAG_KEYFRAME;
            send_msg(&mut client, active, &[]).await;
            assert_eq!(timeout(keepalive_rx.recv()).await, Some(0));
            assert!(
                keepalive_rx.try_recv().is_err(),
                "transport heartbeat kept capture alive"
            );
            let now = t0 + Duration::from_millis(elapsed_ms);
            assert!(activity.is_fresh_at(0, now), "stale at {elapsed_ms} ms");
        }
        assert_eq!(activity.frame_count(0), 1);
        assert!(display_rx.try_recv().is_err());

        let mut release = SqffHeader::new(SqffMsgType::Heartbeat);
        release.flags = SQFF_FLAG_RELEASE;
        send_msg(&mut client, release, &[]).await;
        assert_eq!(timeout(release_rx.recv()).await, Some(0));
        assert!(!activity.is_fresh_at(0, t0 + Duration::from_millis(2250)));

        // Once released, keyframe heartbeats and EOF cannot re-acquire or double-release.
        send_msg(&mut client, inactive, &[]).await;
        drop(client);
        sd_tx.send(true).expect("shutdown");
        timeout(server).await.expect("join").expect("server ok");
        assert!(keepalive_rx.try_recv().is_err());
        assert!(release_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn run_fastframe_disabled_returns_immediately() {
        let (tx, _rx) = mpsc::channel(1);
        let (_sd_tx, sd_rx) = watch::channel(false);
        let cfg = FastFrameConfig::default();
        assert!(!cfg.is_enabled());
        timeout(run_fastframe(cfg, FastFrameChannels::new(tx), sd_rx))
            .await
            .expect("ok");
    }

    // ---- SQSH ----

    static SHM_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TempShm {
        path: PathBuf,
        file: File,
    }

    impl TempShm {
        fn new(len: u64) -> Self {
            let n = SHM_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("fastframe-sqsh-{}-{n}.bin", std::process::id()));
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .expect("create");
            file.set_len(len).expect("set_len");
            Self { path, file }
        }

        fn write_header(&self, h: &SqshHeader) {
            self.file.write_all_at(&h.encode(), 0).expect("write");
        }
    }

    impl Drop for TempShm {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn sqsh(seq: u32, slot: u32, w: u32, h: u32) -> SqshHeader {
        let slot_size = w * h * 4;
        SqshHeader {
            magic: SQSH_MAGIC,
            version: SQSH_VERSION,
            seq,
            active_slot: slot,
            console_idx: 0,
            width: w,
            height: h,
            stride: w * 4,
            pixman_format: 0,
            slot0_offset: SQSH_HEADER_LEN as u32,
            slot1_offset: SQSH_HEADER_LEN as u32 + slot_size,
            slot_size,
            ..SqshHeader::default()
        }
    }

    #[test]
    fn sqsh_header_layout() {
        assert_eq!(std::mem::size_of::<SqshHeader>(), SQSH_HEADER_FIELDS_LEN);
        let mut h = sqsh(0x0A0B_0C0D, 1, 16, 8);
        h.dirty_h = 0x1122_3344;
        let b = h.encode();
        assert_eq!(&b[0..4], b"SQSH");
        assert_eq!(&b[4..8], &[1, 0, 0, 0]);
        assert_eq!(&b[8..12], &[0x0D, 0x0C, 0x0B, 0x0A]);
        assert_eq!(&b[12..16], &[1, 0, 0, 0]);
        assert_eq!(&b[36..40], &4096u32.to_le_bytes());
        assert_eq!(&b[60..64], &[0x44, 0x33, 0x22, 0x11]);
    }

    #[test]
    fn sqsh_poller_events() {
        let (w, h) = (16u32, 8u32);
        let slot = u64::from(w * h * 4);
        let shm = TempShm::new(SQSH_HEADER_LEN as u64 + 2 * slot);
        let mut poller = ShmPoller::open(&shm.path).expect("open");

        // Uninitialized header.
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::Idle));

        shm.write_header(&sqsh(1, 0, w, h));
        match poller.poll().expect("poll") {
            ShmPoll::Event(DisplayEvent::ScanoutMap {
                console_idx,
                offset,
                width,
                height,
                stride,
                pixman_format,
                damage,
                ..
            }) => {
                assert_eq!(
                    (console_idx, offset, width, height, stride),
                    (0, 4096, w, h, w * 4)
                );
                assert_eq!(pixman_format, PIXMAN_X8R8G8B8);
                assert_eq!(damage, None);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::Idle));

        // Same slot, new seq with dirty rect -> UpdateMap (clamped).
        let mut hd = sqsh(2, 0, w, h);
        hd.dirty_x = 10;
        hd.dirty_y = 2;
        hd.dirty_w = 100;
        hd.dirty_h = 3;
        shm.write_header(&hd);
        assert!(matches!(
            poller.poll().expect("poll"),
            ShmPoll::Event(DisplayEvent::UpdateMap {
                x: 10,
                y: 2,
                width: 6,
                height: 3,
                ..
            })
        ));

        // Same-slot zero-sized dirty rect is an idle keepalive -> ShmPoll::Idle
        // (no spurious UpdateMap that would reset static paint-over).
        shm.write_header(&sqsh(3, 0, w, h));
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::Idle));

        // Slot flip -> ScanoutMap at slot 1 offset.
        shm.write_header(&sqsh(4, 1, w, h));
        assert!(matches!(
            poller.poll().expect("poll"),
            ShmPoll::Event(DisplayEvent::ScanoutMap {
                offset,
                damage: Some((0, 0, 16, 8)),
                ..
            }) if u64::from(offset) == 4096 + slot
        ));

        // Geometry exceeding the file is rejected.
        let mut big = sqsh(5, 1, w, h * 2);
        big.slot_size = 0;
        shm.write_header(&big);
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));

        // Bad active slot / format are rejected.
        let mut bad = sqsh(6, 2, w, h);
        shm.write_header(&bad);
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));
        bad = sqsh(7, 0, w, h);
        bad.pixman_format = 0x1234;
        shm.write_header(&bad);
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));
        bad = sqsh(8, 0, w, h);
        bad.slot0_offset = 0;
        shm.write_header(&bad);
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));

        // Back to slot 0: new ScanoutMap since key changed.
        shm.write_header(&sqsh(9, 0, w, h));
        assert!(matches!(
            poller.poll().expect("poll"),
            ShmPoll::Event(DisplayEvent::ScanoutMap { offset: 4096, .. })
        ));
        poller.reset();
        shm.write_header(&sqsh(10, 0, w, h));
        assert!(matches!(
            poller.poll().expect("poll"),
            ShmPoll::Event(DisplayEvent::ScanoutMap { damage: None, .. })
        ));

        shm.write_header(&sqsh(11, 0, w / 2, h));
        assert!(matches!(
            poller.poll().expect("poll"),
            ShmPoll::Event(DisplayEvent::ScanoutMap {
                width: 8,
                damage: None,
                ..
            })
        ));
    }

    #[test]
    fn sqsh_header_liveness_requires_a_valid_pinned_frame() {
        let (w, h) = (16u32, 8u32);
        let shm = TempShm::new(SQSH_HEADER_LEN as u64 + 2 * u64::from(w * h * 4));
        let mut poller = ShmPoller::open(&shm.path).expect("open");

        shm.write_header(&sqsh(0, 0, w, h));
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));
        assert_eq!(poller.is_header_alive(), None);

        shm.write_header(&sqsh(1, 0, w, h));
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::Event(_)));
        assert_eq!(poller.is_header_alive(), Some(0));

        let mut stopped = sqsh(1, 0, w, h);
        stopped.magic = [0; 4];
        shm.write_header(&stopped);
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::Idle));
        assert_eq!(poller.is_header_alive(), None);

        let mut resumed = sqsh(2, 0, w, h);
        resumed.dirty_w = w;
        resumed.dirty_h = h;
        shm.write_header(&resumed);
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::Event(_)));
        assert_eq!(poller.is_header_alive(), Some(0));
        shm.write_header(&sqsh(0, 0, w, h));
        assert!(matches!(poller.poll().expect("poll"), ShmPoll::NotReady));
        assert_eq!(poller.is_header_alive(), None);
    }

    #[test]
    fn sqsh_seq_deadline_releases_once_and_advancing_seq_resumes_keepalive() {
        let (w, h) = (8u32, 4u32);
        let shm = TempShm::new(SQSH_HEADER_LEN as u64 + 2 * u64::from(w * h * 4));
        let t0 = Instant::now();
        let (keepalive_tx, keepalive_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let hooks = FastFrameHooks {
            on_keepalive: Some(Arc::new(move |console_idx| {
                let _ = keepalive_tx.send(console_idx);
            })),
            on_release: Some(Arc::new(move |console_idx| {
                let _ = release_tx.send(console_idx);
            })),
        };
        let mut poller = ShmPoller::open(&shm.path).expect("open");
        shm.write_header(&sqsh(1, 0, w, h));
        assert!(matches!(poller.poll_at(t0), Ok(ShmPoll::Event(_))));
        let mut active = Some(0);
        let mut last_keepalive = Some(t0);

        handle_shm_idle(
            &mut poller,
            &hooks,
            &mut active,
            &mut last_keepalive,
            t0 + SHM_KEEPALIVE_INTERVAL,
            SHM_STALE_SEQ_DEADLINE,
        );
        assert_eq!(keepalive_rx.try_recv(), Ok(0));

        let frozen_at = t0 + SHM_STALE_SEQ_DEADLINE;
        handle_shm_idle(
            &mut poller,
            &hooks,
            &mut active,
            &mut last_keepalive,
            frozen_at,
            SHM_STALE_SEQ_DEADLINE,
        );
        assert_eq!(release_rx.try_recv(), Ok(0));
        assert_eq!(active, None);
        handle_shm_idle(
            &mut poller,
            &hooks,
            &mut active,
            &mut last_keepalive,
            frozen_at + Duration::from_secs(1),
            SHM_STALE_SEQ_DEADLINE,
        );
        assert!(keepalive_rx.try_recv().is_err());
        assert!(release_rx.try_recv().is_err());

        let advanced_at = frozen_at + Duration::from_secs(2);
        let mut resumed = sqsh(2, 0, w, h);
        resumed.dirty_w = w;
        resumed.dirty_h = h;
        shm.write_header(&resumed);
        assert!(matches!(poller.poll_at(advanced_at), Ok(ShmPoll::Event(_))));
        pin_shm_console(&hooks, &mut active, 0);
        last_keepalive = Some(advanced_at);
        handle_shm_idle(
            &mut poller,
            &hooks,
            &mut active,
            &mut last_keepalive,
            advanced_at + SHM_KEEPALIVE_INTERVAL,
            SHM_STALE_SEQ_DEADLINE,
        );
        assert_eq!(keepalive_rx.try_recv(), Ok(0));

        shm.write_header(&sqsh(0, 0, w, h));
        assert!(matches!(
            poller.poll_at(advanced_at + Duration::from_secs(1)),
            Ok(ShmPoll::NotReady)
        ));
        handle_shm_not_ready(&mut poller, &hooks, &mut active);
        assert_eq!(release_rx.try_recv(), Ok(0));
        assert_eq!(active, None);
        assert!(poller.last_seq_advance.is_none());
        assert!(release_rx.try_recv().is_err());
    }

    #[test]
    fn sqsh_same_slot_zero_dirty_keepalive_refreshes_seq_without_update_map() {
        assert_eq!(SHM_STALE_SEQ_DEADLINE, Duration::from_millis(6000));
        let (w, h) = (16u32, 8u32);
        let shm = TempShm::new(4096 + u64::from(w * h * 4) * 2);
        let t0 = Instant::now();
        let mut poller = ShmPoller::open(&shm.path).expect("open");

        shm.write_header(&sqsh(1, 0, w, h));
        assert!(matches!(
            poller.poll_at(t0),
            Ok(ShmPoll::Event(DisplayEvent::ScanoutMap { .. }))
        ));
        assert_eq!(poller.last_seq_advance, Some(t0));

        // Same-slot keepalive (dirty_w == 0 && dirty_h == 0) advances seq timestamp
        // without emitting DisplayEvent::UpdateMap.
        let t1 = t0 + Duration::from_secs(1);
        shm.write_header(&sqsh(2, 0, w, h));
        assert!(matches!(poller.poll_at(t1), Ok(ShmPoll::Idle)));
        assert_eq!(poller.last_seq_advance, Some(t1));
        assert!(poller.is_seq_fresh_at(t1 + Duration::from_millis(4500), SHM_STALE_SEQ_DEADLINE));
        assert!(!poller.is_seq_fresh_at(t1 + SHM_STALE_SEQ_DEADLINE, SHM_STALE_SEQ_DEADLINE));
    }

    #[test]
    fn sqsh_500_double_buffered_frames_expose_active_pixels_and_damage() {
        let (w, h) = (2u32, 2u32);
        let slot_size = w * h * 4;
        let shm = TempShm::new(SQSH_HEADER_LEN as u64 + 2 * u64::from(slot_size));
        let mut poller = ShmPoller::open(&shm.path).expect("open");

        let mut seq = 0u32;
        for frame in 0..500u32 {
            // 1. Alternating double-buffered slot flip -> single ScanoutMap pointing
            //    zero-copy at the newly published active slot.
            let active_slot = frame & 1;
            let offset = SQSH_HEADER_LEN as u32 + active_slot * slot_size;
            let pixels: Vec<u8> = (0..slot_size as usize)
                .map(|i| (i as u32).wrapping_mul(29).wrapping_add(frame * 13) as u8)
                .collect();
            shm.file
                .write_all_at(&pixels, u64::from(offset))
                .expect("write slot");
            seq += 1;
            let mut hdr = sqsh(seq, active_slot, w, h);
            hdr.dirty_x = frame % w;
            hdr.dirty_y = (frame / 2) % h;
            hdr.dirty_w = 1;
            hdr.dirty_h = 1;
            shm.write_header(&hdr);

            let ShmPoll::Event(DisplayEvent::ScanoutMap {
                fd,
                backing_id,
                offset: actual_offset,
                width,
                height,
                stride,
                damage,
                ..
            }) = poller.poll().expect("poll")
            else {
                panic!("expected ScanoutMap on slot flip at frame {frame}");
            };
            assert_eq!(actual_offset, offset);
            assert_eq!(backing_id, poller.backing_id);
            assert_eq!((width, height, stride), (w, h, w * 4));
            let expected_damage =
                (frame > 0).then_some((hdr.dirty_x as i32, hdr.dirty_y as i32, 1, 1));
            assert_eq!(damage, expected_damage, "damage at frame {frame}");
            let mut visible = vec![0u8; slot_size as usize];
            File::from(fd)
                .read_exact_at(&mut visible, u64::from(actual_offset))
                .expect("read active slot through event fd");
            assert_eq!(visible, pixels, "stale slot at frame {frame}");

            // 2. Same-slot partial update -> exact dirty-rect UpdateMap.
            seq += 1;
            let mut hdr = sqsh(seq, active_slot, w, h);
            hdr.dirty_x = frame % w;
            hdr.dirty_y = (frame / 2) % h;
            hdr.dirty_w = 1;
            hdr.dirty_h = 1;
            shm.write_header(&hdr);
            let ShmPoll::Event(DisplayEvent::UpdateMap {
                x,
                y,
                width: dirty_w,
                height: dirty_h,
                ..
            }) = poller.poll().expect("poll")
            else {
                panic!("expected UpdateMap on same-slot dirty update at frame {frame}");
            };
            assert_eq!(
                (x, y, dirty_w, dirty_h),
                (hdr.dirty_x as i32, hdr.dirty_y as i32, 1, 1)
            );
            assert!(matches!(poller.poll().expect("idle"), ShmPoll::Idle));
        }
    }

    #[test]
    fn sqsh_open_rejects_small_file() {
        let shm = TempShm::new(100);
        assert!(matches!(
            ShmPoller::open(&shm.path),
            Err(FastFrameError::Shm(_))
        ));
        assert!(ShmPoller::open(Path::new("/nonexistent/fastframe.bin")).is_err());
    }

    #[tokio::test]
    async fn sqsh_async_poller() {
        let (w, h) = (8u32, 4u32);
        let shm = TempShm::new(SQSH_HEADER_LEN as u64 + 2 * u64::from(w * h * 4));
        let (tx, mut rx) = mpsc::channel(8);
        let (sd_tx, sd_rx) = watch::channel(false);
        let automation = Arc::new(FrameSnapshotHub::new());
        let task = tokio::spawn(run_ivshmem_poller_with_hooks_and_automation(
            shm.path.clone(),
            tx,
            Duration::from_millis(1),
            FastFrameHooks::default(),
            Some(Arc::clone(&automation)),
            sd_rx,
        ));
        shm.write_header(&sqsh(1, 0, w, h));
        assert!(matches!(
            timeout(rx.recv()).await.expect("ev"),
            DisplayEvent::ScanoutMap {
                width: 8,
                height: 4,
                ..
            }
        ));
        // Demand-driven tap performs 0 copies while `:9090` is idle, then
        // materializes cleanly on `request_refresh`.
        assert_eq!(automation.frame_seq(), 0);
        automation.request_refresh(Duration::from_millis(200)).await;
        assert_eq!(automation.dimensions(), Some((8, 4)));
        assert_eq!(automation.frame_seq(), 1);
        let mut next = sqsh(2, 0, w, h);
        next.dirty_w = w;
        next.dirty_h = h;
        shm.write_header(&next);
        assert!(matches!(
            timeout(rx.recv()).await.expect("ev"),
            DisplayEvent::UpdateMap {
                width: 8,
                height: 4,
                ..
            }
        ));
        assert_eq!(automation.frame_seq(), 1);
        automation.request_refresh(Duration::from_millis(200)).await;
        assert_eq!(automation.frame_seq(), 2);
        sd_tx.send(true).expect("shutdown");
        timeout(task).await.expect("join").expect("ok");
    }

    #[tokio::test]
    async fn sqsh_idle_keepalive_stops_and_releases_on_not_ready() {
        let (w, h) = (8u32, 4u32);
        let shm = TempShm::new(SQSH_HEADER_LEN as u64 + 2 * u64::from(w * h * 4));
        shm.write_header(&sqsh(1, 0, w, h));
        let (display_tx, mut display_rx) = mpsc::channel(8);
        let (keepalive_tx, mut keepalive_rx) = mpsc::channel(4);
        let (release_tx, mut release_rx) = mpsc::channel(4);
        let hooks = FastFrameHooks {
            on_keepalive: Some(Arc::new(move |console_idx| {
                let _ = keepalive_tx.try_send(console_idx);
            })),
            on_release: Some(Arc::new(move |console_idx| {
                let _ = release_tx.try_send(console_idx);
            })),
        };
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(run_ivshmem_poller_with_hooks(
            shm.path.clone(),
            display_tx,
            Duration::from_millis(1),
            hooks,
            sd_rx,
        ));

        assert!(matches!(
            timeout(display_rx.recv()).await,
            Some(DisplayEvent::ScanoutMap { damage: None, .. })
        ));
        assert_eq!(timeout(keepalive_rx.recv()).await, Some(0));
        assert!(display_rx.try_recv().is_err());

        let mut stopped = sqsh(1, 0, w, h);
        stopped.magic = [0; 4];
        shm.write_header(&stopped);
        assert_eq!(timeout(release_rx.recv()).await, Some(0));
        tokio::time::sleep(SHM_KEEPALIVE_INTERVAL + Duration::from_millis(50)).await;
        assert!(keepalive_rx.try_recv().is_err());
        assert!(display_rx.try_recv().is_err());

        sd_tx.send(true).expect("shutdown");
        timeout(task).await.expect("join").expect("ok");
    }

    #[test]
    fn adaptive_shm_polling_uses_hot_warm_and_idle_tiers() {
        for elapsed in [Duration::ZERO, SHM_WARM_AFTER] {
            assert_eq!(
                shm_poll_delay(DEFAULT_SHM_POLL_INTERVAL, elapsed),
                Duration::from_micros(250)
            );
        }
        for elapsed in [SHM_WARM_AFTER + Duration::from_micros(1), SHM_IDLE_AFTER] {
            assert_eq!(
                shm_poll_delay(DEFAULT_SHM_POLL_INTERVAL, elapsed),
                Duration::from_millis(1)
            );
        }
        assert_eq!(
            shm_poll_delay(
                DEFAULT_SHM_POLL_INTERVAL,
                SHM_IDLE_AFTER + Duration::from_micros(1)
            ),
            Duration::from_millis(6)
        );

        let explicit = Duration::from_millis(4);
        assert_eq!(shm_poll_delay(explicit, Duration::ZERO), explicit);
        assert_eq!(shm_poll_delay(explicit, SHM_IDLE_AFTER), explicit);
        assert_eq!(
            shm_poll_delay(explicit, SHM_IDLE_AFTER + Duration::from_micros(1)),
            Duration::from_millis(16)
        );
    }

    #[test]
    fn config_defaults() {
        let c = FastFrameConfig::default();
        assert_eq!(c.max_frame_bytes, MAX_FRAME_BYTES);
        assert_eq!(c.shm_poll_interval, DEFAULT_SHM_POLL_INTERVAL);
    }

    #[test]
    fn shm_poller_forces_full_damage_on_sequence_gap() {
        let w = 64u32;
        let h = 32u32;
        let shm = TempShm::new((SQSH_HEADER_LEN + 2 * (w * h * 4) as usize) as u64);
        let mut poller = ShmPoller::open(&shm.path).unwrap();

        // seq 1: initial scanout
        let h1 = sqsh(1, 0, w, h);
        shm.write_header(&h1);
        assert!(matches!(
            poller.poll().unwrap(),
            ShmPoll::Event(DisplayEvent::ScanoutMap { damage: None, .. })
        ));

        // seq 2 (consecutive) with 0x0 dirty rect -> idle keepalive
        let mut h2 = sqsh(2, 0, w, h);
        h2.dirty_w = 0;
        h2.dirty_h = 0;
        shm.write_header(&h2);
        assert!(matches!(poller.poll().unwrap(), ShmPoll::Idle));

        // seq 4 (skipped seq 3) with small dirty rect -> forced full-frame UpdateMap
        let mut h4 = sqsh(4, 0, w, h);
        h4.dirty_x = 10;
        h4.dirty_y = 5;
        h4.dirty_w = 8;
        h4.dirty_h = 8;
        shm.write_header(&h4);
        assert!(matches!(
            poller.poll().unwrap(),
            ShmPoll::Event(DisplayEvent::UpdateMap {
                x: 0,
                y: 0,
                width: 64,
                height: 32,
                ..
            })
        ));

        // seq 6 (skipped seq 5) with 0x0 dirty rect -> NOT idle; forced full-frame UpdateMap
        let mut h6 = sqsh(6, 0, w, h);
        h6.dirty_w = 0;
        h6.dirty_h = 0;
        shm.write_header(&h6);
        assert!(matches!(
            poller.poll().unwrap(),
            ShmPoll::Event(DisplayEvent::UpdateMap {
                x: 0,
                y: 0,
                width: 64,
                height: 32,
                ..
            })
        ));
    }

    #[test]
    fn sqsh_v2_negotiation_acquires_3_slots_and_releases_prior_in_use_slot() {
        use std::io::{Seek, SeekFrom, Write};

        let w = 64u32;
        let h = 32u32;
        let slot_size = w * h * 4;
        let slot0 = SQSH_HEADER_LEN as u32;
        let slot1 = slot0 + slot_size;
        let slot2 = slot1 + slot_size;
        let shm = TempShm::new((slot2 + slot_size) as u64);

        let mut poller = ShmPoller::open(&shm.path).unwrap();
        // Host advertises SQSH v2 capability on writable mapping.
        assert_eq!(
            poller.map.load(SQSH_OFF_HOST_CAPS, Ordering::Acquire),
            SQSH_HOST_CAP_V2
        );

        let write_u32 = |path: &Path, off: usize, val: u32| {
            let mut f = OpenOptions::new().write(true).open(path).unwrap();
            f.seek(SeekFrom::Start(off as u64)).unwrap();
            f.write_all(&val.to_le_bytes()).unwrap();
        };

        // Write SQSH v2 frame on slot 2 with READY state, generation=7, pub_ts=0x1234_5678_9ABC.
        let mut hdr = sqsh(1, 2, w, h);
        hdr.version = SQSH_VERSION_V2;
        hdr.slot0_offset = slot0;
        hdr.slot1_offset = slot1;
        hdr.slot_size = slot_size;
        shm.write_header(&hdr);
        write_u32(&shm.path, SQSH_OFF_SLOT2, slot2);
        write_u32(&shm.path, SQSH_OFF_GENERATION, 7);
        let pub_ts: u64 = 0x0000_1234_5678_9ABC;
        write_u32(&shm.path, SQSH_OFF_PUB_TS_LO, pub_ts as u32);
        write_u32(&shm.path, SQSH_OFF_PUB_TS_HI, (pub_ts >> 32) as u32);
        write_u32(&shm.path, SQSH_OFF_SLOT_STATE_2, SQSH_SLOT_WRITING);

        // Slot in WRITING state returns Torn (never reads half-written slot).
        assert!(matches!(poller.poll().unwrap(), ShmPoll::Torn));

        // Transition slot 2 -> READY: poller acquires READY -> IN_USE and attaches lease.
        write_u32(&shm.path, SQSH_OFF_SLOT_STATE_2, SQSH_SLOT_READY);
        let ev1 = poller.poll().unwrap();
        let lease_slot2 = match ev1 {
            ShmPoll::Event(DisplayEvent::ScanoutMap { offset, lease, .. }) if offset == slot2 => {
                lease.expect("SQSH v2 ScanoutMap must carry ownership lease")
            }
            other => panic!("expected ScanoutMap for slot 2, got {other:?}"),
        };
        assert_eq!(
            poller.map.load(SQSH_OFF_SLOT_STATE_2, Ordering::Acquire),
            SQSH_SLOT_IN_USE
        );
        assert_eq!(poller.last_generation(), 7);
        assert_eq!(poller.last_pub_timestamp(), Some(pub_ts));
        assert_eq!(poller.release_count(), 0);

        // Consecutive 0x0 idle keepalive on slot 2 MUST return Idle without
        // disturbing slot 2's IN_USE ownership state.
        hdr.seq = 2;
        hdr.dirty_w = 0;
        hdr.dirty_h = 0;
        shm.write_header(&hdr);
        assert!(matches!(poller.poll().unwrap(), ShmPoll::Idle));
        assert_eq!(
            poller.map.load(SQSH_OFF_SLOT_STATE_2, Ordering::Acquire),
            SQSH_SLOT_IN_USE
        );
        assert_eq!(poller.release_count(), 0);

        // Publish next frame on slot 0 -> slot 0 becomes IN_USE, and slot 2 MUST
        // STAY IN_USE (NOT released prematurely!) until Smithay releases `lease_slot2`.
        hdr.seq = 3;
        hdr.active_slot = 0;
        hdr.dirty_w = w;
        hdr.dirty_h = h;
        write_u32(&shm.path, SQSH_OFF_SLOT_STATE_0, SQSH_SLOT_READY);
        shm.write_header(&hdr);
        let ev2 = poller.poll().unwrap();
        let lease_slot0 = match ev2 {
            ShmPoll::Event(DisplayEvent::ScanoutMap { offset, lease, .. }) if offset == slot0 => {
                lease.expect("SQSH v2 ScanoutMap must carry ownership lease")
            }
            other => panic!("expected ScanoutMap for slot 0, got {other:?}"),
        };
        assert_eq!(
            poller.map.load(SQSH_OFF_SLOT_STATE_0, Ordering::Acquire),
            SQSH_SLOT_IN_USE
        );
        assert_eq!(
            poller.map.load(SQSH_OFF_SLOT_STATE_2, Ordering::Acquire),
            SQSH_SLOT_IN_USE,
            "slot 2 must stay IN_USE until wl_buffer.release drops its lease"
        );
        assert_eq!(poller.release_count(), 0);

        // Dropping lease_slot2 (simulating Smithay wl_buffer.release) transitions
        // slot 2 IN_USE -> FREE and increments release_count.
        drop(lease_slot2);
        assert_eq!(
            poller.map.load(SQSH_OFF_SLOT_STATE_2, Ordering::Acquire),
            SQSH_SLOT_FREE
        );
        assert_eq!(poller.release_count(), 1);

        // If guest bumps generation on resize, a stale lease drop MUST NOT clobber
        // the new generation's IN_USE state!
        write_u32(&shm.path, SQSH_OFF_GENERATION, 8);
        drop(lease_slot0);
        assert_eq!(
            poller.map.load(SQSH_OFF_SLOT_STATE_0, Ordering::Acquire),
            SQSH_SLOT_IN_USE,
            "stale generation lease must no-op without releasing new generation slot"
        );
        assert_eq!(poller.release_count(), 1);
    }
}
