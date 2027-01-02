// SPDX-License-Identifier: MPL-2.0
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! High-speed out-of-band automation primitives over QEMU D-Bus:
//! - Deterministic SHA-256 frame hashing, ETag / `since_hash` short-circuiting,
//!   proportional `max_width` downscaling, and pure-Rust VP8L WebP encoding.
//! - `POST /api/v1/wait/settle`: in-process D-Bus frame-rate visual settle wait.
//! - `POST /api/v1/actions/batch`: single-RTT humanized multi-action execution
//!   with per-step results and change-conditional final frame capture.
//! - `POST /api/v1/2fa/totp`: pure-Rust RFC 6238 TOTP generator with optional
//!   humanized HID typing and Enter submission.
//! - `GET /api/v1/stream`: authenticated full-duplex RFC 6455 WebSocket for
//!   hash-gated frame/metadata push and correlated inline command execution.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinSet;
use tracing::debug;

use super::{
    Action, ActiveWaiterGuard, ApiError, FrameSnapshot, HttpResponse, KeyboardKeyRequest,
    KeyboardTypeRequest, MAX_AUTOMATION_FRAME_DIM, MAX_BATCH_ACTIONS, MAX_BODY_BYTES,
    MAX_INPUT_REQUEST_TIMEOUT, MouseClickRequest, MouseDragRequest, MouseMoveRequest,
    MouseRelRequest, MouseScrollRequest, Request, SerialExecRequest, ServerState, StreamingRequest,
    TouchRequest, base64_decode, base64_encode, default_drag_duration, default_drag_steps,
    default_key_action, default_move_steps, default_true_bool, default_type_delay, encode_jpeg,
    encode_png, encode_rgb_jpeg, encode_rgb_png, execute_serial_exec, execute_vm_pause,
    execute_vm_resume, frame_guard, json_error, json_response, parse_key_code, parse_modifier,
    payload_too_large, validate_clipboard_event, write_response,
};
use crate::automation_perception::sha256_frame_hex;
use crate::totp::{DEFAULT_TOTP_DIGITS, DEFAULT_TOTP_PERIOD, TotpAlgorithm, generate_totp_now};
use crate::types::{CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_CONTROL_FRAME_BYTES: usize = 125;
const MAX_WS_CMD_BYTES: usize = MAX_BODY_BYTES;
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BATCH_SLEEP_MS: u64 = 10_000;
const MAX_SETTLE_QUIET_MS: u64 = 30_000;
const MAX_SETTLE_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_STREAM_MAX_FPS: f64 = 8.0;
const MAX_STREAM_FPS: f64 = 60.0;
const MAX_VP8L_DIM: u32 = 16_384;

// ---------------------------------------------------------------------------
// Frame hashing, ETag matching, proportional scaling & pure-Rust VP8L WebP
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameFormat {
    Jpeg,
    Png,
    Webp,
}

impl FrameFormat {
    pub(super) fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" => Ok(Self::Jpeg),
            "png" => Ok(Self::Png),
            "webp" => Ok(Self::Webp),
            other => Err(ApiError::bad_request(format!(
                "invalid format {other:?} (expected jpeg, png, or webp)"
            ))),
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }
}

/// Strips optional `W/` weak ETag prefix and surrounding double quotes.
fn normalize_hash_token(raw: &str) -> &str {
    let s = raw.trim();
    let s = s
        .strip_prefix("W/")
        .or_else(|| s.strip_prefix("w/"))
        .unwrap_or(s)
        .trim();
    s.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(s)
        .trim()
}

/// RFC 7232 `If-None-Match` matcher supporting `*`, quoted/weak ETags, bare
/// hex hashes, and comma-separated lists.
pub(super) fn etag_matches(header_value: &str, hash: &str) -> bool {
    if hash.is_empty() {
        return false;
    }
    for part in header_value.split(',') {
        let token = part.trim();
        if token == "*" {
            return true;
        }
        let norm = normalize_hash_token(token);
        if !norm.is_empty() && norm.eq_ignore_ascii_case(hash) {
            return true;
        }
    }
    false
}

/// Matches a `since_hash` query or JSON parameter against a SHA-256 hex digest.
pub(super) fn since_hash_matches(raw: &str, hash: &str) -> bool {
    let norm = normalize_hash_token(raw);
    !norm.is_empty() && !hash.is_empty() && norm.eq_ignore_ascii_case(hash)
}

/// Computes or retrieves the cached SHA-256 frame hash for the current
/// framebuffer without blocking the Tokio worker thread on cache misses.
pub(super) async fn frame_hash_async(
    state: &ServerState,
) -> Result<Option<(u64, String)>, ApiError> {
    if let Some(hit) = state.hub.cached_frame_hash() {
        return Ok(Some(hit));
    }
    let Some(snap) = state.hub.snapshot() else {
        return Ok(None);
    };
    let seq = snap.frame_seq;
    state.hub.record_hash_computation();
    let hash = state
        .run_cpu_job(move || sha256_frame_hex(snap.width, snap.height, &snap.pixels))
        .await?;
    state.hub.store_frame_hash(seq, hash.clone());
    Ok(Some((seq, hash)))
}

/// Computes output dimensions after applying an optional proportional
/// `max_width` cap.
pub(super) fn scaled_dims_for_max_width(
    width: u32,
    height: u32,
    max_width: Option<u32>,
) -> (u32, u32) {
    let Some(mw) = max_width else {
        return (width, height);
    };
    if mw == 0 || mw >= width || width == 0 || height == 0 {
        return (width, height);
    }
    let out_h = ((u64::from(height) * u64::from(mw) + u64::from(width) / 2) / u64::from(width))
        .max(1) as u32;
    (mw, out_h)
}

/// Converts packed BGRA8888 to packed RGB24, applying bilinear downscaling when
/// `max_width` is smaller than `width`.
pub(super) fn resize_bgra_to_rgb_max_width(
    width: u32,
    height: u32,
    bgra: &[u8],
    max_width: Option<u32>,
) -> Result<(u32, u32, Vec<u8>), String> {
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_string());
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| "BGRA buffer size overflow".to_string())?;
    if bgra.len() != expected {
        return Err(format!(
            "BGRA buffer has {} bytes, expected {expected}",
            bgra.len()
        ));
    }
    let (out_w, out_h) = scaled_dims_for_max_width(width, height, max_width);
    let out_len = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|v| v.checked_mul(3))
        .ok_or_else(|| "RGB buffer size overflow".to_string())?;
    let mut rgb = vec![0u8; out_len];

    if out_w == width && out_h == height {
        let src_px = bgra.as_chunks::<4>().0;
        let dst_px = rgb.as_chunks_mut::<3>().0;
        for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
        }
        return Ok((out_w, out_h, rgb));
    }

    let src_w = width as usize;
    let src_h = height as usize;
    let dst_w = out_w as usize;
    let dst_h = out_h as usize;
    let stride = src_w * 4;
    let x_scale = (src_w as f64) / (dst_w as f64);
    let y_scale = (src_h as f64) / (dst_h as f64);

    // Precompute horizontal sample indices & fixed-point weights (0..=256).
    let mut x_lut: Vec<(usize, usize, u32, u32)> = Vec::with_capacity(dst_w);
    for dx in 0..dst_w {
        let sx = ((dx as f64 + 0.5) * x_scale - 0.5).clamp(0.0, (src_w - 1) as f64);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(src_w - 1);
        let fx = ((sx - x0 as f64) * 256.0).round() as u32;
        x_lut.push((x0 * 4, x1 * 4, 256 - fx, fx));
    }

    for dy in 0..dst_h {
        let sy = ((dy as f64 + 0.5) * y_scale - 0.5).clamp(0.0, (src_h - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = ((sy - y0 as f64) * 256.0).round() as u32;
        let iy = 256 - fy;
        let row0 = y0 * stride;
        let row1 = y1 * stride;
        let dst_row = &mut rgb[dy * dst_w * 3..(dy + 1) * dst_w * 3];
        let dst_px = dst_row.as_chunks_mut::<3>().0;

        for (dst, &(x0_off, x1_off, ix, fx)) in dst_px.iter_mut().zip(x_lut.iter()) {
            let p00 = row0 + x0_off;
            let p10 = row0 + x1_off;
            let p01 = row1 + x0_off;
            let p11 = row1 + x1_off;

            let w00 = ix * iy;
            let w10 = fx * iy;
            let w01 = ix * fy;
            let w11 = fx * fy;

            let b = (u32::from(bgra[p00]) * w00
                + u32::from(bgra[p10]) * w10
                + u32::from(bgra[p01]) * w01
                + u32::from(bgra[p11]) * w11
                + 32_768)
                >> 16;
            let g = (u32::from(bgra[p00 + 1]) * w00
                + u32::from(bgra[p10 + 1]) * w10
                + u32::from(bgra[p01 + 1]) * w01
                + u32::from(bgra[p11 + 1]) * w11
                + 32_768)
                >> 16;
            let r = (u32::from(bgra[p00 + 2]) * w00
                + u32::from(bgra[p10 + 2]) * w10
                + u32::from(bgra[p01 + 2]) * w01
                + u32::from(bgra[p11 + 2]) * w11
                + 32_768)
                >> 16;

            dst[0] = r as u8;
            dst[1] = g as u8;
            dst[2] = b as u8;
        }
    }
    Ok((out_w, out_h, rgb))
}

/// LSB-first bitstream writer for pure-Rust VP8L lossless WebP encoding.
struct LsbBitWriter {
    bytes: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl LsbBitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, value: u64, count: u32) {
        debug_assert!(count <= 32);
        let mask = if count == 64 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        self.acc |= (value & mask) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            self.bytes.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.bits > 0 {
            self.bytes.push((self.acc & 0xFF) as u8);
        }
        self.bytes
    }
}

#[derive(Debug, Clone, Copy)]
enum ChannelCode {
    Single(u8),
    Dual(u8, u8),
    Uniform8,
}

fn analyze_channel(rgb: &[u8], offset: usize) -> ChannelCode {
    let mut first: Option<u8> = None;
    let mut second: Option<u8> = None;
    for px in rgb.as_chunks::<3>().0 {
        let v = px[offset];
        match (first, second) {
            (None, _) => first = Some(v),
            (Some(a), None) if v != a => second = Some(v),
            (Some(a), Some(b)) if v != a && v != b => return ChannelCode::Uniform8,
            _ => {}
        }
    }
    match (first, second) {
        (Some(a), None) => ChannelCode::Single(a),
        (Some(a), Some(b)) => ChannelCode::Dual(a.min(b), a.max(b)),
        _ => ChannelCode::Single(0),
    }
}

fn write_vp8l_prefix_code(bw: &mut LsbBitWriter, code: ChannelCode, alphabet_size: usize) {
    match code {
        ChannelCode::Single(sym) => {
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(0, 1); // num_symbols - 1 = 0
            if sym > 1 {
                bw.write_bits(1, 1); // is_first_8bits = 1
                bw.write_bits(u64::from(sym), 8);
            } else {
                bw.write_bits(0, 1); // is_first_8bits = 0
                bw.write_bits(u64::from(sym), 1);
            }
        }
        ChannelCode::Dual(s0, s1) => {
            bw.write_bits(1, 1); // is_simple = 1
            bw.write_bits(1, 1); // num_symbols - 1 = 1
            if s0 > 1 {
                bw.write_bits(1, 1); // is_first_8bits = 1
                bw.write_bits(u64::from(s0), 8);
            } else {
                bw.write_bits(0, 1);
                bw.write_bits(u64::from(s0), 1);
            }
            bw.write_bits(u64::from(s1), 8);
        }
        ChannelCode::Uniform8 => {
            // Normal prefix code: kCodeLengthCodeOrder = [17,18,0,1,2,3,4,5,16,6,7,8,...]
            // Emit 12 code-length-code lengths where symbol 0 (index 2) and symbol 8
            // (index 11) each have length 1 -> code(0)=0, code(8)=1.
            bw.write_bits(0, 1); // is_simple = 0
            bw.write_bits(8, 4); // num_code_lengths = 12 => 12 - 4 = 8
            for idx in 0..12 {
                let len = if idx == 2 || idx == 11 { 1u64 } else { 0u64 };
                bw.write_bits(len, 3);
            }
            bw.write_bits(0, 1); // use_max_symbol = 0
            for sym in 0..alphabet_size {
                // Symbols 0..256 have code length 8 (bit 1); 256..alphabet_size have length 0 (bit 0).
                bw.write_bits(u64::from(sym < 256), 1);
            }
        }
    }
}

#[inline]
fn write_channel_sample(bw: &mut LsbBitWriter, code: ChannelCode, val: u8) {
    match code {
        ChannelCode::Single(_) => {}
        ChannelCode::Dual(s0, _) => {
            bw.write_bits(u64::from(val != s0), 1);
        }
        ChannelCode::Uniform8 => {
            // Canonical 8-bit Huffman code for symbol `val` is `val` MSB-first,
            // which is `val.reverse_bits()` in VP8L's LSB-first bitstream.
            bw.write_bits(u64::from(val.reverse_bits()), 8);
        }
    }
}

/// Encodes a packed 24-bit RGB buffer into a spec-compliant lossless WebP
/// (`RIFF` / `WEBP` / `VP8L`) with zero external crates or unsafe code.
pub(super) fn encode_rgb_webp(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || width > MAX_VP8L_DIM || height > MAX_VP8L_DIM {
        return Err(format!("WebP dimensions must be in 1..={MAX_VP8L_DIM}"));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(3))
        .ok_or_else(|| "RGB buffer size overflow".to_string())?;
    if rgb.len() != expected {
        return Err(format!(
            "RGB buffer has {} bytes, expected {expected}",
            rgb.len()
        ));
    }

    let r_code = analyze_channel(rgb, 0);
    let g_code = analyze_channel(rgb, 1);
    let b_code = analyze_channel(rgb, 2);

    let mut bw = LsbBitWriter::with_capacity(expected / 2 + 128);
    // VP8L signature + image size header (5 bytes)
    bw.write_bits(0x2F, 8);
    bw.write_bits(u64::from(width - 1), 14);
    bw.write_bits(u64::from(height - 1), 14);
    bw.write_bits(0, 1); // alpha_is_used = 0
    bw.write_bits(0, 3); // version = 0
    bw.write_bits(0, 1); // transform_present = 0
    bw.write_bits(0, 1); // use_color_cache = 0
    bw.write_bits(0, 1); // use_meta_prefix = 0

    // 5 prefix code groups: Green(280), Red(256), Blue(256), Alpha(256), Distance(40)
    write_vp8l_prefix_code(&mut bw, g_code, 280);
    write_vp8l_prefix_code(&mut bw, r_code, 256);
    write_vp8l_prefix_code(&mut bw, b_code, 256);
    write_vp8l_prefix_code(&mut bw, ChannelCode::Single(255), 256);
    write_vp8l_prefix_code(&mut bw, ChannelCode::Single(0), 40);

    // Pixel stream in VP8L order: Green, Red, Blue, Alpha (0 bits)
    for px in rgb.as_chunks::<3>().0 {
        write_channel_sample(&mut bw, g_code, px[1]);
        write_channel_sample(&mut bw, r_code, px[0]);
        write_channel_sample(&mut bw, b_code, px[2]);
    }
    let vp8l = bw.finish();
    let vp8l_len = u32::try_from(vp8l.len()).map_err(|_| "VP8L payload exceeds u32::MAX")?;
    let pad = vp8l.len() & 1;
    let riff_size = 4u32
        .checked_add(8)
        .and_then(|v| v.checked_add(vp8l_len))
        .and_then(|v| v.checked_add(pad as u32))
        .ok_or_else(|| "WebP RIFF size overflow".to_string())?;

    let mut out = Vec::with_capacity(12 + 8 + vp8l.len() + pad);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(b"VP8L");
    out.extend_from_slice(&vp8l_len.to_le_bytes());
    out.extend_from_slice(&vp8l);
    if pad == 1 {
        out.push(0);
    }
    Ok(out)
}

/// Encodes a [`FrameSnapshot`] into JPEG, PNG, or lossless WebP, applying
/// optional proportional `max_width` downscaling.
pub(super) fn encode_snapshot_frame(
    snap: &FrameSnapshot,
    format: FrameFormat,
    max_width: Option<u32>,
    quality: u8,
) -> Result<(u32, u32, Vec<u8>), String> {
    let needs_resize = max_width.is_some_and(|mw| mw > 0 && mw < snap.width);
    match (format, needs_resize) {
        (FrameFormat::Jpeg, false) => {
            let bytes = encode_jpeg(snap.width, snap.height, &snap.pixels, None, 1, quality)?;
            Ok((snap.width, snap.height, bytes))
        }
        (FrameFormat::Png, false) => {
            let bytes = encode_png(snap.width, snap.height, &snap.pixels, None, 1)?;
            Ok((snap.width, snap.height, bytes))
        }
        (FrameFormat::Jpeg, true) => {
            let (w, h, rgb) =
                resize_bgra_to_rgb_max_width(snap.width, snap.height, &snap.pixels, max_width)?;
            let bytes = encode_rgb_jpeg(w, h, &rgb, quality)?;
            Ok((w, h, bytes))
        }
        (FrameFormat::Png, true) => {
            let (w, h, rgb) =
                resize_bgra_to_rgb_max_width(snap.width, snap.height, &snap.pixels, max_width)?;
            let bytes = encode_rgb_png(w, h, &rgb)?;
            Ok((w, h, bytes))
        }
        (FrameFormat::Webp, _) => {
            let (w, h, rgb) =
                resize_bgra_to_rgb_max_width(snap.width, snap.height, &snap.pixels, max_width)?;
            let bytes = encode_rgb_webp(w, h, &rgb)?;
            Ok((w, h, bytes))
        }
    }
}

fn validate_max_width(max_width: Option<u32>) -> Result<Option<u32>, ApiError> {
    match max_width {
        None => Ok(None),
        Some(w) if (1..=MAX_AUTOMATION_FRAME_DIM).contains(&w) => Ok(Some(w)),
        Some(_) => Err(ApiError::bad_request(format!(
            "max_width must be between 1 and {MAX_AUTOMATION_FRAME_DIM}"
        ))),
    }
}

fn validate_quality(quality: Option<u8>) -> Result<u8, ApiError> {
    let q = quality.unwrap_or(80);
    if !(1..=100).contains(&q) {
        return Err(ApiError::bad_request("quality must be between 1 and 100"));
    }
    Ok(q)
}

fn round_pct(pct: f64) -> f64 {
    if !pct.is_finite() {
        return 0.0;
    }
    (pct.clamp(0.0, 100.0) * 1000.0).round() / 1000.0
}

// ---------------------------------------------------------------------------
// POST /api/v1/wait/settle
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitSettleRequest {
    #[serde(default)]
    pub(super) console_idx: u32,
    #[serde(default)]
    pub(super) quiet_ms: Option<u64>,
    #[serde(default)]
    pub(super) timeout_ms: Option<u64>,
    #[serde(default)]
    pub(super) min_change_pct: Option<f64>,
    #[serde(default)]
    pub(super) require_initial_change: Option<bool>,
    #[serde(default)]
    pub(super) return_frame: Option<String>,
    #[serde(default)]
    pub(super) max_width: Option<u32>,
    #[serde(default)]
    pub(super) quality: Option<u8>,
    #[serde(default)]
    pub(super) channel_tol: Option<u8>,
}

pub(super) async fn handle_wait_settle(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let req: WaitSettleRequest = if request.body.is_empty() {
        WaitSettleRequest::default()
    } else {
        request.json()?
    };
    let val = execute_wait_settle(state, req).await?;
    Ok(json_response(200, val))
}

async fn execute_wait_settle(
    state: &Arc<ServerState>,
    req: WaitSettleRequest,
) -> Result<Value, ApiError> {
    if req.console_idx != 0 {
        return Err(ApiError::bad_request(
            "wait/settle only supports primary console_idx=0",
        ));
    }
    let quiet_ms = req.quiet_ms.unwrap_or(250);
    let timeout_ms = req.timeout_ms.unwrap_or(5_000);
    if quiet_ms > MAX_SETTLE_QUIET_MS || timeout_ms > MAX_SETTLE_TIMEOUT_MS {
        return Err(ApiError::bad_request(format!(
            "quiet_ms must be <= {MAX_SETTLE_QUIET_MS} and timeout_ms <= {MAX_SETTLE_TIMEOUT_MS}"
        )));
    }
    let min_change_pct = req.min_change_pct.unwrap_or(0.5);
    if !min_change_pct.is_finite() || !(0.0..=100.0).contains(&min_change_pct) {
        return Err(ApiError::bad_request(
            "min_change_pct must be a finite number in 0.0..=100.0",
        ));
    }
    let require_initial_change = req.require_initial_change.unwrap_or(false);
    let return_fmt = match req
        .return_frame
        .as_deref()
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "none" => None,
        "jpeg" | "jpg" => Some(FrameFormat::Jpeg),
        "png" => Some(FrameFormat::Png),
        other => {
            return Err(ApiError::bad_request(format!(
                "invalid return_frame {other:?} (expected none, jpeg, or png)"
            )));
        }
    };
    let max_width = validate_max_width(req.max_width)?;
    let quality = validate_quality(req.quality)?;
    let channel_tol = req.channel_tol.unwrap_or(frame_guard::DEFAULT_CELL_DELTA);

    let hub = &state.hub;
    let started = Instant::now();
    let deadline = tokio::time::Instant::from_std(started + Duration::from_millis(timeout_ms));
    let quiet = Duration::from_millis(quiet_ms);

    hub.active_waiters.fetch_add(1, Ordering::AcqRel);
    let _waiter_guard = ActiveWaiterGuard {
        counter: &hub.active_waiters,
    };
    if let Some(notify) = hub.refresh_notify.as_ref() {
        notify.notify_one();
    }
    hub.request_refresh(Duration::from_millis(timeout_ms.min(500)))
        .await;

    let mut changes = hub.subscribe_changes();
    let _ = changes.borrow_and_update();

    let initial_snap = hub
        .snapshot()
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
    let initial_thumb = hub.latest_thumb().or_else(|| {
        frame_guard::Thumbnail::from_bgra(
            initial_snap.frame_seq,
            initial_snap.width,
            initial_snap.height,
            &initial_snap.pixels,
        )
    });
    let (initial_seq, initial_hash) = frame_hash_async(state)
        .await?
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;

    let mut prev_seq = initial_seq.max(initial_snap.frame_seq);
    let mut prev_thumb = initial_thumb.clone();
    let mut frames_seen: u64 = 0;
    let mut saw_initial_change = !require_initial_change;
    let mut quiet_since = tokio::time::Instant::now();
    let settled: bool;

    let is_significant = |pct: f64| -> bool {
        if min_change_pct == 0.0 {
            pct > 0.0
        } else {
            pct >= min_change_pct
        }
    };

    loop {
        let now = tokio::time::Instant::now();
        if saw_initial_change {
            let quiet_deadline = quiet_since + quiet;
            if now >= quiet_deadline {
                settled = true;
                break;
            }
            if now >= deadline {
                settled = false;
                break;
            }
            let wake_at = quiet_deadline.min(deadline);
            let woke = tokio::select! {
                biased;
                res = changes.changed() => res.is_ok(),
                _ = tokio::time::sleep_until(wake_at) => false,
            };
            if !woke && hub.frame_seq() == prev_seq {
                continue;
            }
        } else {
            if now >= deadline {
                settled = false;
                break;
            }
            let woke = tokio::select! {
                biased;
                res = changes.changed() => res.is_ok(),
                _ = tokio::time::sleep_until(deadline) => false,
            };
            if !woke && hub.frame_seq() == prev_seq {
                continue;
            }
        }

        let seq = *changes.borrow_and_update();
        let live_seq = hub.frame_seq();
        let observed_seq = if live_seq != prev_seq { live_seq } else { seq };
        if observed_seq == prev_seq {
            continue;
        }
        frames_seen = frames_seen.saturating_add(1);
        let cur_thumb = hub.latest_thumb();

        if !saw_initial_change {
            let delta_from_initial = match (&initial_thumb, &cur_thumb) {
                (Some(init), Some(cur)) => frame_guard::changed_pct(init, cur, channel_tol),
                _ => 100.0,
            };
            let triggered = if min_change_pct == 0.0 && delta_from_initial == 0.0 {
                frame_hash_async(state)
                    .await?
                    .is_some_and(|(_, h)| h != initial_hash)
            } else {
                is_significant(delta_from_initial)
            };
            if triggered {
                saw_initial_change = true;
                quiet_since = tokio::time::Instant::now();
            }
        } else {
            let step_pct = match (&prev_thumb, &cur_thumb) {
                (Some(prev), Some(cur)) => frame_guard::changed_pct(prev, cur, channel_tol),
                _ => 100.0,
            };
            if is_significant(step_pct) {
                quiet_since = tokio::time::Instant::now();
            }
        }
        prev_seq = observed_seq;
        prev_thumb = cur_thumb;
    }

    let final_snap = hub
        .snapshot()
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
    let final_thumb = hub.latest_thumb().or_else(|| {
        frame_guard::Thumbnail::from_bgra(
            final_snap.frame_seq,
            final_snap.width,
            final_snap.height,
            &final_snap.pixels,
        )
    });
    let (frame_seq, frame_hash) = frame_hash_async(state)
        .await?
        .unwrap_or_else(|| (final_snap.frame_seq, initial_hash.clone()));

    let changed_pct = match (&initial_thumb, &final_thumb) {
        (Some(init), Some(fin)) => round_pct(frame_guard::changed_pct(init, fin, channel_tol)),
        _ => 0.0,
    };
    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut resp = json!({
        "settled": settled,
        "elapsed_ms": elapsed,
        "changed_pct": changed_pct,
        "frames_seen": frames_seen,
        "frame_seq": frame_seq,
        "frame_hash": frame_hash,
    });

    if let Some(fmt) = return_fmt {
        let snap_clone = final_snap.clone();
        let (out_w, out_h, encoded) = state
            .run_cpu_job(move || encode_snapshot_frame(&snap_clone, fmt, max_width, quality))
            .await?
            .map_err(ApiError::bad_request)?;
        if let Value::Object(ref mut map) = resp {
            map.insert("width".to_string(), json!(out_w));
            map.insert("height".to_string(), json!(out_h));
            map.insert("frame_format".to_string(), json!(fmt.as_str()));
            map.insert("frame_b64".to_string(), json!(base64_encode(&encoded)));
        }
    }

    Ok(resp)
}

// ---------------------------------------------------------------------------
// POST /api/v1/actions/batch
// ---------------------------------------------------------------------------

fn default_return_frame_none() -> String {
    "none".to_string()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ActionsBatchRequest {
    pub(super) actions: Vec<Value>,
    #[serde(default = "default_true_bool")]
    pub(super) humanize: bool,
    #[serde(default = "default_true_bool")]
    pub(super) stop_on_error: bool,
    #[serde(default = "default_return_frame_none")]
    pub(super) return_frame: String,
    #[serde(default)]
    pub(super) format: Option<String>,
    #[serde(default)]
    pub(super) max_width: Option<u32>,
    #[serde(default)]
    pub(super) quality: Option<u8>,
    #[serde(default)]
    pub(super) console_idx: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchReturnFrame {
    None,
    IfChanged,
    Always,
}

impl BatchReturnFrame {
    fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "none" => Ok(Self::None),
            "if_changed" => Ok(Self::IfChanged),
            "always" => Ok(Self::Always),
            other => Err(ApiError::bad_request(format!(
                "invalid return_frame {other:?} (expected none, if_changed, or always)"
            ))),
        }
    }
}

pub(super) async fn handle_actions_batch(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let req: ActionsBatchRequest = request.json()?;
    let val = execute_actions_batch(state, req).await?;
    Ok(json_response(200, val))
}

async fn execute_actions_batch(
    state: &Arc<ServerState>,
    req: ActionsBatchRequest,
) -> Result<Value, ApiError> {
    if req.actions.len() > MAX_BATCH_ACTIONS {
        return Err(ApiError::bad_request(format!(
            "actions/batch supports at most {MAX_BATCH_ACTIONS} actions"
        )));
    }
    let return_mode = BatchReturnFrame::parse(&req.return_frame)?;
    let frame_format = match req.format.as_deref() {
        Some(raw) => FrameFormat::parse(raw)?,
        None => FrameFormat::Jpeg,
    };
    let max_width = validate_max_width(req.max_width)?;
    let quality = validate_quality(req.quality)?;
    let lock = state.console_lock(req.console_idx)?;
    let _console_guard = lock.lock().await;

    let total_started = Instant::now();
    let batch_deadline = total_started + MAX_INPUT_REQUEST_TIMEOUT;
    let initial_hash = frame_hash_async(state).await?.map(|(_, h)| h);
    let initial_thumb = state.hub.latest_thumb();

    let mut steps_out = Vec::with_capacity(req.actions.len());
    let mut all_ok = true;

    for (index, raw_step) in req.actions.into_iter().enumerate() {
        let step_started = Instant::now();
        let rem = batch_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            all_ok = false;
            steps_out.push(json!({
                "index": index,
                "action": extract_step_name(&raw_step),
                "ok": false,
                "elapsed_ms": 0,
                "error": "batch execution exceeded 30s timeout",
            }));
            break;
        }
        let step_name = extract_step_name(&raw_step);
        let outcome = execute_rich_step(state, raw_step, req.humanize, req.console_idx, rem).await;
        let step_ms = u64::try_from(step_started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match outcome {
            Ok((resolved_name, maybe_data)) => {
                let mut entry = json!({
                    "index": index,
                    "action": resolved_name,
                    "ok": true,
                    "elapsed_ms": step_ms,
                });
                if let (Some(data), Value::Object(map)) = (maybe_data, &mut entry) {
                    map.insert("data".to_string(), data);
                }
                steps_out.push(entry);
            }
            Err(err) => {
                all_ok = false;
                steps_out.push(json!({
                    "index": index,
                    "action": step_name,
                    "ok": false,
                    "elapsed_ms": step_ms,
                    "error": err.message,
                }));
                if req.stop_on_error {
                    break;
                }
            }
        }
    }

    state.hub.request_refresh(Duration::from_millis(200)).await;
    let final_hash_pair = frame_hash_async(state).await?;
    let final_seq = final_hash_pair
        .as_ref()
        .map_or_else(|| state.hub.frame_seq(), |(s, _)| *s);
    let final_hash = final_hash_pair.map(|(_, h)| h);
    let frame_changed = match (&initial_hash, &final_hash) {
        (Some(a), Some(b)) => a != b,
        (None, Some(_)) => true,
        _ => false,
    };
    let final_thumb = state.hub.latest_thumb();
    let changed_pct = match (&initial_thumb, &final_thumb) {
        (Some(a), Some(b)) => round_pct(frame_guard::changed_pct(
            a,
            b,
            frame_guard::DEFAULT_CELL_DELTA,
        )),
        (None, Some(_)) => 100.0,
        _ => 0.0,
    };

    let total_elapsed_ms = u64::try_from(total_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let mut resp = json!({
        "ok": all_ok,
        "steps": steps_out,
        "total_elapsed_ms": total_elapsed_ms,
        "frame_seq": final_seq,
        "frame_hash": final_hash,
        "frame_changed": frame_changed,
        "changed_pct": changed_pct,
    });

    let should_encode = match return_mode {
        BatchReturnFrame::None => false,
        BatchReturnFrame::IfChanged => frame_changed,
        BatchReturnFrame::Always => true,
    };
    if should_encode && let Some(snap) = state.hub.snapshot() {
        let (out_w, out_h, encoded) = state
            .run_cpu_job(move || encode_snapshot_frame(&snap, frame_format, max_width, quality))
            .await?
            .map_err(ApiError::bad_request)?;
        if let Value::Object(ref mut map) = resp {
            map.insert("width".to_string(), json!(out_w));
            map.insert("height".to_string(), json!(out_h));
            map.insert("frame_format".to_string(), json!(frame_format.as_str()));
            map.insert("frame_b64".to_string(), json!(base64_encode(&encoded)));
        }
    }

    Ok(resp)
}

fn extract_step_name(raw: &Value) -> String {
    raw.get("action")
        .or_else(|| raw.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string()
}

fn field_u32(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u32>, ApiError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let n = v
        .as_u64()
        .and_then(|u| u32::try_from(u).ok())
        .ok_or_else(|| {
            ApiError::bad_request(format!("field {key:?} must be a non-negative integer"))
        })?;
    Ok(Some(n))
}

fn field_i32(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<i32>, ApiError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let n = v
        .as_i64()
        .and_then(|i| i32::try_from(i).ok())
        .ok_or_else(|| ApiError::bad_request(format!("field {key:?} must be an integer")))?;
    Ok(Some(n))
}

fn field_u64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<u64>, ApiError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let n = v.as_u64().ok_or_else(|| {
        ApiError::bad_request(format!("field {key:?} must be a non-negative integer"))
    })?;
    Ok(Some(n))
}

fn field_bool(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<bool>, ApiError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let b = v
        .as_bool()
        .ok_or_else(|| ApiError::bad_request(format!("field {key:?} must be a boolean")))?;
    Ok(Some(b))
}

fn field_str<'a>(
    obj: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<&'a str>, ApiError> {
    let Some(v) = obj.get(key) else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let s = v
        .as_str()
        .ok_or_else(|| ApiError::bad_request(format!("field {key:?} must be a string")))?;
    Ok(Some(s))
}

fn field_point(
    obj: &serde_json::Map<String, Value>,
    pair_key: &str,
    x_key: &str,
    y_key: &str,
) -> Result<[u32; 2], ApiError> {
    if let Some(arr) = obj.get(pair_key).and_then(Value::as_array) {
        if arr.len() != 2 {
            return Err(ApiError::bad_request(format!(
                "{pair_key} must be a 2-element [x, y] array"
            )));
        }
        let x = arr[0]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| ApiError::bad_request(format!("{pair_key}[0] must be a u32")))?;
        let y = arr[1]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| ApiError::bad_request(format!("{pair_key}[1] must be a u32")))?;
        return Ok([x, y]);
    }
    let x = field_u32(obj, x_key)?
        .ok_or_else(|| ApiError::bad_request(format!("missing {pair_key} or {x_key}/{y_key}")))?;
    let y = field_u32(obj, y_key)?
        .ok_or_else(|| ApiError::bad_request(format!("missing {pair_key} or {x_key}/{y_key}")))?;
    Ok([x, y])
}

/// Parses a chord specification into `(primary_key, modifiers)`.
/// Accepts `keys: ["ctrl", "shift", "t"]`, `chord: "ctrl+shift+t"`, or
/// `key` + `modifiers`.
fn parse_chord_step(
    obj: &serde_json::Map<String, Value>,
) -> Result<(String, Vec<String>), ApiError> {
    if let Some(arr) = obj.get("keys").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err(ApiError::bad_request("chord keys array must be non-empty"));
        }
        let mut names = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ApiError::bad_request("chord keys must be non-empty strings"))?;
            names.push(s.to_string());
        }
        let primary = names.pop().expect("non-empty chord keys");
        // Validate modifier names and primary key eagerly for clear errors.
        for m in &names {
            let _ = parse_modifier(m)?;
        }
        let _ = parse_key_code(&primary)?;
        return Ok((primary, names));
    }
    if let Some(expr) = field_str(obj, "chord")? {
        let mut parts: Vec<String> = expr
            .split('+')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Err(ApiError::bad_request("chord string must be non-empty"));
        }
        let primary = parts.pop().expect("non-empty chord");
        for m in &parts {
            let _ = parse_modifier(m)?;
        }
        let _ = parse_key_code(&primary)?;
        return Ok((primary, parts));
    }
    let primary = field_str(obj, "key")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("chord requires keys, chord, or key+modifiers"))?
        .to_string();
    let modifiers = match obj.get("modifiers") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| ApiError::bad_request("modifiers must be non-empty strings"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => {
            return Err(ApiError::bad_request(
                "modifiers must be an array of strings",
            ));
        }
    };
    for m in &modifiers {
        let _ = parse_modifier(m)?;
    }
    let _ = parse_key_code(&primary)?;
    Ok((primary, modifiers))
}

async fn execute_input_with_budget(
    state: &Arc<ServerState>,
    action: Action,
    budget: Duration,
) -> Result<Value, ApiError> {
    let mut cursor = state.input.cursor.lock().await;
    tokio::time::timeout(budget, state.input.execute(&mut cursor, &state.hub, action))
        .await
        .map_err(|_| ApiError {
            status: 408,
            message: "input action exceeded timeout".to_string(),
        })?
}

async fn execute_rich_step(
    state: &Arc<ServerState>,
    raw_step: Value,
    default_humanize: bool,
    default_console_idx: u32,
    budget: Duration,
) -> Result<(String, Option<Value>), ApiError> {
    let obj = raw_step
        .as_object()
        .ok_or_else(|| ApiError::bad_request("each batch action must be a JSON object"))?;
    let action_raw = obj
        .get("action")
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ApiError::bad_request("action step missing \"action\" (or \"type\") field")
        })?;
    let action_kind = action_raw.trim().to_ascii_lowercase();
    let console_idx = field_u32(obj, "console_idx")?.unwrap_or(default_console_idx);
    let humanize = Some(field_bool(obj, "humanize")?.unwrap_or(default_humanize));

    match action_kind.as_str() {
        "click" => {
            let req = MouseClickRequest {
                console_idx,
                x: field_u32(obj, "x")?,
                y: field_u32(obj, "y")?,
                button: field_str(obj, "button")?.map(str::to_string),
                count: field_u32(obj, "count")?,
                hold_ms: field_u64(obj, "hold_ms")?,
                humanize,
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Click(req), budget).await?;
            Ok(("click".to_string(), None))
        }
        "double_click" => {
            let req = MouseClickRequest {
                console_idx,
                x: field_u32(obj, "x")?,
                y: field_u32(obj, "y")?,
                button: field_str(obj, "button")?.map(str::to_string),
                count: Some(2),
                hold_ms: field_u64(obj, "hold_ms")?,
                humanize,
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Click(req), budget).await?;
            Ok(("double_click".to_string(), None))
        }
        "right_click" => {
            let req = MouseClickRequest {
                console_idx,
                x: field_u32(obj, "x")?,
                y: field_u32(obj, "y")?,
                button: Some("right".to_string()),
                count: field_u32(obj, "count")?.or(Some(1)),
                hold_ms: field_u64(obj, "hold_ms")?,
                humanize,
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Click(req), budget).await?;
            Ok(("right_click".to_string(), None))
        }
        "move" => {
            let x = field_u32(obj, "x")?
                .ok_or_else(|| ApiError::bad_request("move requires x and y"))?;
            let y = field_u32(obj, "y")?
                .ok_or_else(|| ApiError::bad_request("move requires x and y"))?;
            let req = MouseMoveRequest {
                console_idx,
                x,
                y,
                steps: field_u32(obj, "steps")?.unwrap_or_else(default_move_steps),
                duration_ms: field_u64(obj, "duration_ms")?.unwrap_or(0),
                humanize,
            };
            execute_input_with_budget(state, Action::Move(req), budget).await?;
            Ok(("move".to_string(), None))
        }
        "hover" => {
            let x = field_u32(obj, "x")?
                .ok_or_else(|| ApiError::bad_request("hover requires x and y"))?;
            let y = field_u32(obj, "y")?
                .ok_or_else(|| ApiError::bad_request("hover requires x and y"))?;
            let dwell_ms = field_u64(obj, "dwell_ms")?
                .or(field_u64(obj, "hold_ms")?)
                .unwrap_or(0);
            if dwell_ms > MAX_BATCH_SLEEP_MS {
                return Err(ApiError::bad_request(format!(
                    "hover dwell_ms must be at most {MAX_BATCH_SLEEP_MS}"
                )));
            }
            let req = MouseMoveRequest {
                console_idx,
                x,
                y,
                steps: field_u32(obj, "steps")?.unwrap_or_else(default_move_steps),
                duration_ms: field_u64(obj, "duration_ms")?.unwrap_or(0),
                humanize,
            };
            execute_input_with_budget(state, Action::Move(req), budget).await?;
            if dwell_ms > 0 {
                let sleep_dur = Duration::from_millis(dwell_ms).min(budget);
                tokio::time::sleep(sleep_dur).await;
            }
            Ok(("hover".to_string(), None))
        }
        "drag" => {
            let from = field_point(obj, "from", "from_x", "from_y")?;
            let to = field_point(obj, "to", "to_x", "to_y")?;
            let req = MouseDragRequest {
                console_idx,
                from,
                to,
                button: field_str(obj, "button")?.map(str::to_string),
                steps: field_u32(obj, "steps")?.unwrap_or_else(default_drag_steps),
                duration_ms: field_u64(obj, "duration_ms")?.unwrap_or_else(default_drag_duration),
                humanize,
            };
            execute_input_with_budget(state, Action::Drag(req), budget).await?;
            Ok(("drag".to_string(), None))
        }
        "scroll" => {
            let req = MouseScrollRequest {
                console_idx,
                x: field_u32(obj, "x")?,
                y: field_u32(obj, "y")?,
                dx: field_i32(obj, "dx")?,
                dy: field_i32(obj, "dy")?,
                humanize,
            };
            execute_input_with_budget(state, Action::Scroll(req), budget).await?;
            Ok(("scroll".to_string(), None))
        }
        "type" => {
            let text = field_str(obj, "text")?
                .ok_or_else(|| ApiError::bad_request("type requires text"))?
                .to_string();
            let req = KeyboardTypeRequest {
                console_idx,
                text,
                key_delay_ms: field_u64(obj, "key_delay_ms")?.unwrap_or_else(default_type_delay),
                hold_ms: field_u64(obj, "hold_ms")?,
                paste: field_bool(obj, "paste")?.unwrap_or(false),
                paste_shortcut: field_str(obj, "paste_shortcut")?.map(str::to_string),
                paste_fallback: field_str(obj, "paste_fallback")?.map(str::to_string),
                humanize,
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Type(req), budget).await?;
            Ok(("type".to_string(), None))
        }
        "key" => {
            let key = field_str(obj, "key")?
                .ok_or_else(|| ApiError::bad_request("key requires key"))?
                .to_string();
            let key_action = field_str(obj, "key_action")?
                .or(field_str(obj, "mode")?)
                .map(str::to_string)
                .unwrap_or_else(default_key_action);
            let modifiers = match obj.get("modifiers") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| ApiError::bad_request("modifiers must be strings"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err(ApiError::bad_request("modifiers must be an array")),
            };
            let req = KeyboardKeyRequest {
                console_idx,
                key,
                action: key_action,
                modifiers,
                hold_ms: field_u64(obj, "hold_ms")?,
                humanize,
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Key(req), budget).await?;
            Ok(("key".to_string(), None))
        }
        "chord" => {
            let (primary, modifiers) = parse_chord_step(obj)?;
            let req = KeyboardKeyRequest {
                console_idx,
                key: primary,
                action: "tap".to_string(),
                modifiers,
                hold_ms: field_u64(obj, "hold_ms")?,
                humanize,
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Key(req), budget).await?;
            Ok(("chord".to_string(), None))
        }
        "sleep" => {
            let ms = field_u64(obj, "ms")?
                .or(field_u64(obj, "duration_ms")?)
                .ok_or_else(|| ApiError::bad_request("sleep requires ms"))?;
            if ms > MAX_BATCH_SLEEP_MS {
                return Err(ApiError::bad_request(format!(
                    "sleep ms must be at most {MAX_BATCH_SLEEP_MS}"
                )));
            }
            execute_input_with_budget(state, Action::Sleep(ms), budget).await?;
            Ok(("sleep".to_string(), None))
        }
        "wait_settle" => {
            let mut settle_obj = obj.clone();
            settle_obj.remove("action");
            settle_obj.remove("type");
            let settle_req: WaitSettleRequest = serde_json::from_value(Value::Object(settle_obj))
                .map_err(|e| {
                ApiError::bad_request(format!("invalid wait_settle params: {e}"))
            })?;
            let val = tokio::time::timeout(budget, execute_wait_settle(state, settle_req))
                .await
                .map_err(|_| ApiError {
                    status: 408,
                    message: "wait_settle exceeded batch timeout".to_string(),
                })??;
            Ok(("wait_settle".to_string(), Some(val)))
        }
        "clipboard_set" => {
            let text = field_str(obj, "text")?.map(str::to_string);
            let png_b64 = field_str(obj, "png_base64")?.map(str::to_string);
            let ev = match (text, png_b64) {
                (Some(t), None) => ClipboardEvent::Grab {
                    selection: CLIPBOARD_SELECTION_CLIPBOARD,
                    text: t,
                },
                (None, Some(b64)) => {
                    let png = base64_decode(&b64).map_err(ApiError::bad_request)?;
                    ClipboardEvent::GrabPng {
                        selection: CLIPBOARD_SELECTION_CLIPBOARD,
                        png,
                    }
                }
                _ => {
                    return Err(ApiError::bad_request(
                        "clipboard_set requires exactly one of text or png_base64",
                    ));
                }
            };
            if let Err(err) = validate_clipboard_event(&ev) {
                if err.contains("exceeds") {
                    return Err(payload_too_large(err));
                }
                return Err(ApiError::bad_request(err));
            }
            let seq = state
                .hub
                .send_clipboard(ev)
                .await
                .map_err(ApiError::unavailable)?;
            Ok(("clipboard_set".to_string(), Some(json!({ "seq": seq }))))
        }
        "clipboard_get" => {
            let snap = state.hub.clipboard_snapshot();
            Ok((
                "clipboard_get".to_string(),
                Some(json!({
                    "available": state.hub.has_clipboard(),
                    "text": snap.text,
                    "png_base64": snap.png.as_deref().map(base64_encode),
                    "seq": snap.seq,
                })),
            ))
        }
        "touch" => {
            let mut touch_obj = obj.clone();
            touch_obj.remove("action");
            touch_obj.remove("type");
            if !touch_obj.contains_key("humanize") {
                touch_obj.insert("humanize".to_string(), json!(default_humanize));
            }
            if !touch_obj.contains_key("console_idx") {
                touch_obj.insert("console_idx".to_string(), json!(console_idx));
            }
            let req: TouchRequest = serde_json::from_value(Value::Object(touch_obj))
                .map_err(|e| ApiError::bad_request(format!("invalid touch params: {e}")))?;
            execute_input_with_budget(state, Action::Touch(req), budget).await?;
            Ok(("touch".to_string(), None))
        }
        "rel" => {
            let mut rel_obj = obj.clone();
            rel_obj.remove("action");
            rel_obj.remove("type");
            if !rel_obj.contains_key("console_idx") {
                rel_obj.insert("console_idx".to_string(), json!(console_idx));
            }
            let req: MouseRelRequest = serde_json::from_value(Value::Object(rel_obj))
                .map_err(|e| ApiError::bad_request(format!("invalid rel params: {e}")))?;
            execute_input_with_budget(state, Action::Rel(req), budget).await?;
            Ok(("rel".to_string(), None))
        }
        "release_all" => {
            execute_input_with_budget(state, Action::ReleaseAll, budget).await?;
            Ok(("release_all".to_string(), None))
        }
        "totp" => {
            let secret = field_str(obj, "secret")?
                .ok_or_else(|| ApiError::bad_request("totp requires secret"))?
                .to_string();
            let type_code = match obj.get("type") {
                Some(Value::Bool(b)) => *b,
                // When `"type": "totp"` is used as the step discriminator, allow
                // optional `"type_code": true|false` without colliding.
                Some(Value::String(_)) | Some(Value::Null) | None => {
                    field_bool(obj, "type_code")?.unwrap_or(false)
                }
                Some(_) => {
                    return Err(ApiError::bad_request("field \"type\" must be a boolean"));
                }
            };
            let req = TotpRequest {
                secret,
                digits: field_u32(obj, "digits")?,
                period: field_u64(obj, "period")?,
                algorithm: field_str(obj, "algorithm")?.map(str::to_string),
                type_code,
                humanize: field_bool(obj, "humanize")?.unwrap_or(default_humanize),
                submit: field_bool(obj, "submit")?.unwrap_or(false),
                console_idx,
            };
            let val = execute_totp(state, req, false, budget).await?;
            Ok(("totp".to_string(), Some(val)))
        }
        "serial_exec" => {
            let mut exec_obj = obj.clone();
            exec_obj.remove("action");
            exec_obj.remove("type");
            let req: SerialExecRequest = serde_json::from_value(Value::Object(exec_obj))
                .map_err(|e| ApiError::bad_request(format!("invalid serial_exec params: {e}")))?;
            let val = execute_serial_exec(state, req).await?;
            Ok(("serial_exec".to_string(), Some(val)))
        }
        "vm_pause" => {
            let val = tokio::time::timeout(budget, execute_vm_pause(state))
                .await
                .map_err(|_| ApiError {
                    status: 408,
                    message: "vm_pause exceeded batch timeout".to_string(),
                })??;
            Ok(("vm_pause".to_string(), Some(val)))
        }
        "vm_resume" => {
            let sync_clock = field_bool(obj, "sync_clock")?;
            let val = tokio::time::timeout(budget, execute_vm_resume(state, sync_clock))
                .await
                .map_err(|_| ApiError {
                    status: 408,
                    message: "vm_resume exceeded batch timeout".to_string(),
                })??;
            Ok(("vm_resume".to_string(), Some(val)))
        }
        other => Err(ApiError::bad_request(format!(
            "unsupported batch action {other:?}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// POST /api/v1/2fa/totp — Pure-Rust RFC 6238 TOTP & Optional HID Injection
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TotpRequest {
    secret: String,
    #[serde(default)]
    digits: Option<u32>,
    #[serde(default)]
    period: Option<u64>,
    #[serde(default)]
    algorithm: Option<String>,
    #[serde(rename = "type", alias = "type_code", default)]
    type_code: bool,
    #[serde(default = "default_true_bool")]
    humanize: bool,
    #[serde(default)]
    submit: bool,
    #[serde(default)]
    console_idx: u32,
}

impl fmt::Debug for TotpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TotpRequest")
            .field("secret", &"<redacted>")
            .field("digits", &self.digits)
            .field("period", &self.period)
            .field("algorithm", &self.algorithm)
            .field("type", &self.type_code)
            .field("humanize", &self.humanize)
            .field("submit", &self.submit)
            .field("console_idx", &self.console_idx)
            .finish()
    }
}

pub(super) async fn handle_totp(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let req: TotpRequest = request.json()?;
    let val = execute_totp(state, req, true, MAX_INPUT_REQUEST_TIMEOUT).await?;
    Ok(json_response(200, val))
}

async fn execute_totp(
    state: &Arc<ServerState>,
    req: TotpRequest,
    acquire_console_lock: bool,
    budget: Duration,
) -> Result<Value, ApiError> {
    let digits = req.digits.unwrap_or(DEFAULT_TOTP_DIGITS);
    let period = req.period.unwrap_or(DEFAULT_TOTP_PERIOD);
    let algorithm = match req.algorithm.as_deref() {
        Some(raw) => TotpAlgorithm::parse(raw).map_err(ApiError::bad_request)?,
        None => TotpAlgorithm::Sha1,
    };
    let generated =
        generate_totp_now(&req.secret, digits, period, algorithm).map_err(ApiError::bad_request)?;

    let mut typed = false;
    if req.type_code {
        let _console_guard = if acquire_console_lock {
            let lock = state.console_lock(req.console_idx)?;
            Some(lock.lock_owned().await)
        } else {
            None
        };
        let started = Instant::now();
        let type_req = KeyboardTypeRequest {
            console_idx: req.console_idx,
            text: generated.code.clone(),
            key_delay_ms: default_type_delay(),
            hold_ms: None,
            paste: false,
            paste_shortcut: None,
            paste_fallback: None,
            humanize: Some(req.humanize),
            expected_frame: None,
            region_tol: None,
            settle: None,
        };
        execute_input_with_budget(state, Action::Type(type_req), budget).await?;
        if req.submit {
            let rem = budget.saturating_sub(started.elapsed());
            if rem.is_zero() {
                return Err(ApiError {
                    status: 408,
                    message: "totp submit exceeded timeout".to_string(),
                });
            }
            let enter_req = KeyboardKeyRequest {
                console_idx: req.console_idx,
                key: "Return".to_string(),
                action: "tap".to_string(),
                modifiers: Vec::new(),
                hold_ms: None,
                humanize: Some(req.humanize),
                expected_frame: None,
                region_tol: None,
                settle: None,
            };
            execute_input_with_budget(state, Action::Key(enter_req), rem).await?;
        }
        typed = true;
    }

    Ok(json!({
        "ok": true,
        "code": generated.code,
        "remaining_seconds": generated.remaining_seconds,
        "typed": typed,
    }))
}

// ---------------------------------------------------------------------------
// GET /api/v1/stream — Full-Duplex RFC 6455 WebSocket (Change-Driven Push & Inline Commands)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamMode {
    Frames,
    Meta,
}

impl StreamMode {
    fn parse(raw: &str) -> Result<Self, ApiError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "frames" => Ok(Self::Frames),
            "meta" => Ok(Self::Meta),
            other => Err(ApiError::bad_request(format!(
                "invalid stream mode {other:?} (expected frames or meta)"
            ))),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Frames => "frames",
            Self::Meta => "meta",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct StreamConfig {
    mode: StreamMode,
    max_fps: f64,
    max_width: Option<u32>,
    quality: u8,
    format: FrameFormat,
}

impl StreamConfig {
    fn from_query(query: &HashMap<String, String>) -> Result<Self, ApiError> {
        let mode = match query.get("mode") {
            Some(v) => StreamMode::parse(v)?,
            None => StreamMode::Frames,
        };
        let max_fps = match query.get("max_fps") {
            Some(raw) => {
                let f: f64 = raw
                    .parse()
                    .map_err(|_| ApiError::bad_request("max_fps must be a valid number"))?;
                if !f.is_finite() || !(0.0..=MAX_STREAM_FPS).contains(&f) {
                    return Err(ApiError::bad_request(format!(
                        "max_fps must be between 0 and {MAX_STREAM_FPS}"
                    )));
                }
                f
            }
            None => DEFAULT_STREAM_MAX_FPS,
        };
        let max_width = match query.get("max_width") {
            Some(raw) if !raw.is_empty() => {
                let w: u32 = raw
                    .parse()
                    .map_err(|_| ApiError::bad_request("max_width must be a positive integer"))?;
                validate_max_width(Some(w))?
            }
            _ => None,
        };
        let quality = match query.get("quality") {
            Some(raw) if !raw.is_empty() => {
                let q: u8 = raw
                    .parse()
                    .map_err(|_| ApiError::bad_request("quality must be an integer in 1..=100"))?;
                validate_quality(Some(q))?
            }
            _ => 80,
        };
        let format = match query.get("format") {
            Some(raw) if !raw.is_empty() => FrameFormat::parse(raw)?,
            _ => FrameFormat::Jpeg,
        };
        Ok(Self {
            mode,
            max_fps,
            max_width,
            quality,
            format,
        })
    }

    fn to_json(self) -> Value {
        json!({
            "mode": self.mode.as_str(),
            "max_fps": self.max_fps,
            "max_width": self.max_width,
            "quality": self.quality,
            "format": self.format.as_str(),
        })
    }

    fn min_interval(self) -> Option<Duration> {
        if self.max_fps <= 0.0 {
            None
        } else {
            Some(Duration::from_secs_f64((1.0 / self.max_fps).max(0.001)))
        }
    }
}

#[derive(Debug)]
enum WsFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

#[derive(Debug)]
enum OutboundWs {
    Text(String),
    Pong(Vec<u8>),
    Close(u16),
}

fn ws_accept_key(client_key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(client_key.trim().as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let digest = hasher.finalize();
    base64_encode(&digest)
}

async fn read_exact_buffered<R: AsyncRead + Unpin>(
    reader: &mut R,
    leftover: &mut Vec<u8>,
    out: &mut [u8],
) -> io::Result<bool> {
    if out.is_empty() {
        return Ok(true);
    }
    let mut filled = 0usize;
    if !leftover.is_empty() {
        let take = leftover.len().min(out.len());
        out[..take].copy_from_slice(&leftover[..take]);
        leftover.drain(..take);
        filled += take;
    }
    if filled == out.len() {
        return Ok(true);
    }
    // For small reads (WS headers, mask keys, compact JSON commands), read up
    // to 4 KiB into `leftover` in one syscall so an entire client WS frame is
    // parsed without 3-4 separate tiny `read()` syscalls.
    if out.len() - filled <= 4096 {
        let mut scratch = [0u8; 4096];
        while filled < out.len() {
            let n = reader.read(&mut scratch).await?;
            if n == 0 {
                if filled == 0 {
                    return Ok(false);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated ws frame",
                ));
            }
            let need = out.len() - filled;
            let take = need.min(n);
            out[filled..filled + take].copy_from_slice(&scratch[..take]);
            filled += take;
            if n > take {
                leftover.extend_from_slice(&scratch[take..n]);
            }
        }
        return Ok(true);
    }
    while filled < out.len() {
        let n = reader.read(&mut out[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws frame",
            ));
        }
        filled += n;
    }
    Ok(true)
}

async fn ws_read_single_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    leftover: &mut Vec<u8>,
) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut hdr = [0u8; 2];
    if !read_exact_buffered(reader, leftover, &mut hdr).await? {
        return Ok(None);
    }
    let fin = (hdr[0] & 0x80) != 0;
    let rsv = hdr[0] & 0x70;
    if rsv != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ws non-zero RSV bits rejected",
        ));
    }
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    if !masked {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unmasked client ws frame rejected",
        ));
    }
    let mut len = u64::from(hdr[1] & 0x7F);
    if len == 126 {
        let mut ext = [0u8; 2];
        if !read_exact_buffered(reader, leftover, &mut ext).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws extended length",
            ));
        }
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        if !read_exact_buffered(reader, leftover, &mut ext).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws 64-bit length",
            ));
        }
        len = u64::from_be_bytes(ext);
    }
    let is_control = opcode >= 0x8;
    if is_control && (!fin || len > MAX_WS_CONTROL_FRAME_BYTES as u64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ws control frame",
        ));
    }
    if len > MAX_WS_CMD_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ws command frame exceeds limit",
        ));
    }
    let mut mask = [0u8; 4];
    if !read_exact_buffered(reader, leftover, &mut mask).await? {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated ws mask key",
        ));
    }
    let mut payload = vec![0u8; len as usize];
    if !payload.is_empty() {
        if !read_exact_buffered(reader, leftover, &mut payload).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws payload",
            ));
        }
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }
    }
    Ok(Some((fin, opcode, payload)))
}

async fn ws_read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    leftover: &mut Vec<u8>,
) -> io::Result<Option<WsFrame>> {
    let mut frag_buf: Option<Vec<u8>> = None;
    loop {
        let Some((fin, opcode, payload)) = ws_read_single_frame(reader, leftover).await? else {
            if frag_buf.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF mid-fragmented ws message",
                ));
            }
            return Ok(None);
        };
        match opcode {
            0x8 => return Ok(Some(WsFrame::Close)),
            0x9 => return Ok(Some(WsFrame::Ping(payload))),
            0xA => return Ok(Some(WsFrame::Pong)),
            0x1 => {
                if frag_buf.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected new text frame during fragmentation",
                    ));
                }
                if fin {
                    let s = String::from_utf8(payload).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in ws text")
                    })?;
                    return Ok(Some(WsFrame::Text(s)));
                }
                frag_buf = Some(payload);
            }
            0x0 => {
                let Some(buf) = frag_buf.as_mut() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected ws continuation frame",
                    ));
                };
                if buf.len().saturating_add(payload.len()) > MAX_WS_CMD_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "fragmented ws message exceeds limit",
                    ));
                }
                buf.extend_from_slice(&payload);
                if fin {
                    let assembled = frag_buf.take().unwrap_or_default();
                    let s = String::from_utf8(assembled).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in ws text")
                    })?;
                    return Ok(Some(WsFrame::Text(s)));
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsupported ws opcode",
                ));
            }
        }
    }
}

async fn ws_write_raw<W: AsyncWrite + Unpin>(
    writer: &mut W,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = [0u8; 10];
    header[0] = 0x80 | (opcode & 0x0F);
    let hdr_len = if payload.len() < 126 {
        header[1] = payload.len() as u8;
        2
    } else if payload.len() <= u16::MAX as usize {
        header[1] = 126;
        header[2..4].copy_from_slice(&(payload.len() as u16).to_be_bytes());
        4
    } else {
        header[1] = 127;
        header[2..10].copy_from_slice(&(payload.len() as u64).to_be_bytes());
        10
    };
    tokio::time::timeout(WS_WRITE_TIMEOUT, async {
        if payload.is_empty() {
            writer.write_all(&header[..hdr_len]).await?;
        } else if payload.len() <= 256 * 1024 {
            let mut combined = Vec::with_capacity(hdr_len + payload.len());
            combined.extend_from_slice(&header[..hdr_len]);
            combined.extend_from_slice(payload);
            writer.write_all(&combined).await?;
        } else {
            writer.write_all(&header[..hdr_len]).await?;
            writer.write_all(payload).await?;
        }
        writer.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ws write timed out"))?
}

/// Checks if a request targets `GET /api/v1/stream` and is a WebSocket upgrade.
pub(super) fn is_ws_stream_route(method: &str, path: &str) -> bool {
    method == "GET" && path == "/api/v1/stream"
}

/// Handles an authenticated `GET /api/v1/stream` WebSocket connection.
pub(super) async fn handle_ws_stream<S>(
    mut stream: S,
    leftover: &mut Vec<u8>,
    req: StreamingRequest,
    state: Arc<ServerState>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let is_upgrade = req
        .headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let Some(ws_key) = req
        .headers
        .get("sec-websocket-key")
        .filter(|k| !k.trim().is_empty())
    else {
        return write_response(
            &mut stream,
            json_error(
                400,
                "WebSocket upgrade required (Upgrade: websocket and Sec-WebSocket-Key)",
            ),
            false,
        )
        .await;
    };
    if !is_upgrade {
        return write_response(
            &mut stream,
            json_error(400, "Upgrade: websocket header is required"),
            false,
        )
        .await;
    }
    let init_cfg = match StreamConfig::from_query(&req.query) {
        Ok(c) => c,
        Err(err) => {
            return write_response(&mut stream, json_error(err.status, err.message), false).await;
        }
    };
    let initial_since_hash = req
        .query
        .get("since_hash")
        .map(|s| normalize_hash_token(s).to_string())
        .filter(|s| !s.is_empty());

    let accept = ws_accept_key(ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).await?;
    stream.flush().await?;

    let init_leftover = std::mem::take(leftover);
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (out_tx, mut out_rx) = mpsc::channel::<OutboundWs>(64);
    let (cfg_tx, cfg_rx) = watch::channel(init_cfg);
    let (stop_tx, stop_rx) = watch::channel(false);

    // Writer task serializes all outbound WebSocket frames.
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let res = match msg {
                OutboundWs::Text(txt) => ws_write_raw(&mut writer, 0x1, txt.as_bytes()).await,
                OutboundWs::Pong(data) => ws_write_raw(&mut writer, 0xA, &data).await,
                OutboundWs::Close(code) => {
                    let _ = ws_write_raw(&mut writer, 0x8, &code.to_be_bytes()).await;
                    break;
                }
            };
            if res.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    // Change-driven, hash-gated frame / metadata push task.
    let pusher_state = Arc::clone(&state);
    let pusher_out = out_tx.clone();
    let pusher_stop = stop_rx.clone();
    let pusher_task = tokio::spawn(async move {
        run_frame_pusher(
            pusher_state,
            cfg_rx,
            pusher_stop,
            pusher_out,
            initial_since_hash,
        )
        .await;
    });

    // Live QMP async VM event push task (`SHUTDOWN`, `RESET`, `STOP`, `RESUME`,
    // `BLOCK_IO_ERROR`, `NIC_RX_FILTER_CHANGED`).
    let mut vm_events_rx = state.shared_qmp.subscribe_events();
    let vm_ev_out = out_tx.clone();
    let mut vm_ev_stop = stop_rx;
    let vm_event_task = tokio::spawn(async move {
        loop {
            let ev = tokio::select! {
                biased;
                _ = vm_ev_stop.changed() => break,
                res = vm_events_rx.recv() => match res {
                    Ok(ev) => ev,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            };
            if !crate::qmp::is_vm_stream_event(&ev.event) {
                continue;
            }
            let mut msg = json!({
                "type": "vm_event",
                "event": ev.event,
            });
            if let Value::Object(ref mut map) = msg {
                if let Some(ts) = ev.timestamp {
                    map.insert("timestamp".to_string(), ts);
                }
                if let Some(data) = ev.data {
                    map.insert("data".to_string(), data);
                }
            }
            if vm_ev_out
                .send(OutboundWs::Text(msg.to_string()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // Ordered per-connection command queue for stateful HID/settle commands.
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<(Value, String, Value)>(32);
    let exec_state = Arc::clone(&state);
    let exec_out = out_tx.clone();
    let executor_task = tokio::spawn(async move {
        while let Some((id, cmd, body)) = cmd_rx.recv().await {
            let result_msg = execute_queued_ws_command(&exec_state, &id, &cmd, body).await;
            if exec_out
                .send(OutboundWs::Text(result_msg.to_string()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut immediate_tasks = JoinSet::new();
    let mut rd_leftover = init_leftover;
    loop {
        tokio::select! {
            Some(_) = immediate_tasks.join_next(), if !immediate_tasks.is_empty() => {}
            frame = ws_read_frame(&mut reader, &mut rd_leftover) => {
                match frame {
                    Ok(Some(WsFrame::Text(txt))) => {
                        handle_ws_client_text(
                            &txt,
                            &state,
                            &cfg_tx,
                            &out_tx,
                            &cmd_tx,
                            &mut immediate_tasks,
                        ).await;
                    }
                    Ok(Some(WsFrame::Ping(payload))) => {
                        if out_tx.send(OutboundWs::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(WsFrame::Pong)) => {}
                    Ok(Some(WsFrame::Close)) | Ok(None) => {
                        let _ = out_tx.send(OutboundWs::Close(1000)).await;
                        break;
                    }
                    Err(err) => {
                        debug!(target: "automation", err = %err, "ws stream read error");
                        let _ = out_tx.send(OutboundWs::Close(1002)).await;
                        break;
                    }
                }
            }
        }
    }

    let _ = stop_tx.send(true);
    drop(cmd_tx);
    drop(out_tx);
    immediate_tasks.abort_all();
    while immediate_tasks.join_next().await.is_some() {}
    pusher_task.abort();
    vm_event_task.abort();
    executor_task.abort();
    let _ = writer_task.await;
    Ok(())
}

async fn run_frame_pusher(
    state: Arc<ServerState>,
    mut cfg_rx: watch::Receiver<StreamConfig>,
    mut stop_rx: watch::Receiver<bool>,
    out_tx: mpsc::Sender<OutboundWs>,
    initial_since_hash: Option<String>,
) {
    state.hub.active_waiters.fetch_add(1, Ordering::AcqRel);
    let _waiter_guard = ActiveWaiterGuard {
        counter: &state.hub.active_waiters,
    };
    if let Some(notify) = state.hub.refresh_notify.as_ref() {
        notify.notify_one();
    }
    let mut changes = state.hub.subscribe_changes();
    let _ = changes.borrow_and_update();

    let mut last_pushed_hash: Option<String> = initial_since_hash;
    let mut last_push_at: Option<tokio::time::Instant> = None;

    // Attempt initial push if a framebuffer already exists.
    let mut pending = state.hub.frame_seq() > 0;

    loop {
        if *stop_rx.borrow() {
            return;
        }
        let cfg = *cfg_rx.borrow_and_update();
        if pending && let Some(min_interval) = cfg.min_interval() {
            if let Some(last) = last_push_at {
                let next_allowed = last + min_interval;
                let now = tokio::time::Instant::now();
                if now < next_allowed {
                    tokio::select! {
                        biased;
                        _ = stop_rx.changed() => return,
                        _ = cfg_rx.changed() => continue,
                        _ = tokio::time::sleep_until(next_allowed) => {}
                    }
                }
            }
            pending = false;
            if let Ok(Some((seq, hash))) = frame_hash_async(&state).await
                && last_pushed_hash.as_deref() != Some(hash.as_str())
            {
                let changed_pct = round_pct(state.hub.last_changed_pct());
                let event = match cfg.mode {
                    StreamMode::Meta => {
                        let (w, h) = state
                            .hub
                            .dimensions()
                            .unwrap_or((state.config.display_width, state.config.display_height));
                        Some(json!({
                            "type": "frame_meta",
                            "frame_seq": seq,
                            "frame_hash": hash,
                            "changed_pct": changed_pct,
                            "width": w,
                            "height": h,
                        }))
                    }
                    StreamMode::Frames => {
                        if let Some(snap) = state.hub.snapshot() {
                            let fmt = cfg.format;
                            let max_w = cfg.max_width;
                            let quality = cfg.quality;
                            match state
                                .run_cpu_job(move || {
                                    encode_snapshot_frame(&snap, fmt, max_w, quality)
                                })
                                .await
                            {
                                Ok(Ok((out_w, out_h, bytes))) => Some(json!({
                                    "type": "frame",
                                    "frame_seq": seq,
                                    "frame_hash": hash,
                                    "changed_pct": changed_pct,
                                    "width": out_w,
                                    "height": out_h,
                                    "format": fmt.as_str(),
                                    "frame_b64": base64_encode(&bytes),
                                })),
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(msg) = event {
                    match out_tx.try_send(OutboundWs::Text(msg.to_string())) {
                        Ok(()) => {
                            last_pushed_hash = Some(hash);
                            last_push_at = Some(tokio::time::Instant::now());
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => return,
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            // Drop stale frame rather than stalling command results;
                            // retry on next interval/update.
                            last_push_at = Some(tokio::time::Instant::now());
                        }
                    }
                }
            }
        }

        // Wait for either new framebuffer update, live config change, or shutdown.
        tokio::select! {
            biased;
            _ = stop_rx.changed() => return,
            res = cfg_rx.changed() => {
                if res.is_err() {
                    return;
                }
                if state.hub.frame_seq() > 0 {
                    pending = true;
                }
            }
            res = changes.changed() => {
                if res.is_err() {
                    return;
                }
                let _ = changes.borrow_and_update();
                pending = true;
            }
        }
    }
}

async fn handle_ws_client_text(
    txt: &str,
    state: &Arc<ServerState>,
    cfg_tx: &watch::Sender<StreamConfig>,
    out_tx: &mpsc::Sender<OutboundWs>,
    cmd_tx: &mpsc::Sender<(Value, String, Value)>,
    immediate_tasks: &mut JoinSet<()>,
) {
    let val: Value = match serde_json::from_str(txt) {
        Ok(v) => v,
        Err(err) => {
            let _ = out_tx
                .send(OutboundWs::Text(
                    json!({
                        "type": "result",
                        "ok": false,
                        "error": format!("invalid JSON command: {err}"),
                    })
                    .to_string(),
                ))
                .await;
            return;
        }
    };
    let id = val.get("id").cloned().unwrap_or(Value::Null);
    let cmd = val
        .get("type")
        .or_else(|| val.get("cmd"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match cmd.as_str() {
        "ping" => {
            let (seq, hash) = match frame_hash_async(state).await {
                Ok(Some((s, h))) => (s, Some(h)),
                _ => (state.hub.frame_seq(), None),
            };
            let mut reply = json!({
                "type": "result",
                "cmd": "ping",
                "id": id,
                "ok": true,
                "pong": true,
                "frame_seq": seq,
                "frame_hash": hash,
            });
            if let (Some(ts), Value::Object(map)) = (val.get("ts"), &mut reply) {
                map.insert("ts".to_string(), ts.clone());
            }
            let _ = out_tx.send(OutboundWs::Text(reply.to_string())).await;
        }
        "configure" => {
            let payload = val.get("payload").unwrap_or(&val);
            let current = *cfg_tx.borrow();
            match apply_configure(current, payload) {
                Ok(updated) => {
                    let _ = cfg_tx.send(updated);
                    let _ = out_tx
                        .send(OutboundWs::Text(
                            json!({
                                "type": "result",
                                "cmd": "configure",
                                "id": id,
                                "ok": true,
                                "config": updated.to_json(),
                            })
                            .to_string(),
                        ))
                        .await;
                }
                Err(err) => {
                    let _ = out_tx
                        .send(OutboundWs::Text(
                            json!({
                                "type": "result",
                                "cmd": "configure",
                                "id": id,
                                "ok": false,
                                "error": err.message,
                            })
                            .to_string(),
                        ))
                        .await;
                }
            }
        }
        "screenshot" => {
            let cur_cfg = *cfg_tx.borrow();
            let params = match parse_ws_screenshot_params(cur_cfg, &val) {
                Ok(p) => p,
                Err(err_msg) => {
                    let _ = out_tx
                        .send(OutboundWs::Text(
                            json!({
                                "type": "result",
                                "cmd": "screenshot",
                                "id": id,
                                "ok": false,
                                "error": err_msg,
                            })
                            .to_string(),
                        ))
                        .await;
                    return;
                }
            };
            // Ultra-fast unchanged short-circuit: when no refresh is pending and
            // the cached frame hash already matches `since_hash`, reply directly
            // without spawning a task, touching raw pixels, or re-hashing BGRA.
            if !state.hub.needs_refresh()
                && let Some(ref since) = params.since_hash
                && let Some((frame_seq, frame_hash)) = state.hub.cached_frame_hash()
                && since_hash_matches(since, &frame_hash)
            {
                let msg = build_ws_screenshot_unchanged(
                    state,
                    &id,
                    frame_seq,
                    frame_hash,
                    params.max_width,
                );
                let _ = out_tx.send(OutboundWs::Text(msg.to_string())).await;
                return;
            }
            let st = Arc::clone(state);
            let tx = out_tx.clone();
            immediate_tasks.spawn(async move {
                let msg = execute_ws_screenshot(&st, &id, params).await;
                let _ = tx.send(OutboundWs::Text(msg.to_string())).await;
            });
        }
        "action" | "batch" | "wait_settle" | "serial_exec" | "vm_pause" | "vm_resume" => {
            let ack = json!({
                "type": "ack",
                "cmd": cmd,
                "id": id,
                "accepted": true,
            });
            if out_tx
                .send(OutboundWs::Text(ack.to_string()))
                .await
                .is_err()
            {
                return;
            }
            if cmd_tx.try_send((id.clone(), cmd.clone(), val)).is_err() {
                let _ = out_tx
                    .send(OutboundWs::Text(
                        json!({
                            "type": "result",
                            "cmd": cmd,
                            "id": id,
                            "ok": false,
                            "error": "command queue full",
                        })
                        .to_string(),
                    ))
                    .await;
            }
        }
        other => {
            let _ = out_tx
                .send(OutboundWs::Text(
                    json!({
                        "type": "result",
                        "cmd": other,
                        "id": id,
                        "ok": false,
                        "error": format!("unknown stream command {other:?}"),
                    })
                    .to_string(),
                ))
                .await;
        }
    }
}

fn apply_configure(mut cfg: StreamConfig, payload: &Value) -> Result<StreamConfig, ApiError> {
    let Some(obj) = payload.as_object() else {
        return Err(ApiError::bad_request("configure payload must be an object"));
    };
    if let Some(m) = field_str(obj, "mode")? {
        cfg.mode = StreamMode::parse(m)?;
    }
    if let Some(v) = obj.get("max_fps") {
        let f = v
            .as_f64()
            .ok_or_else(|| ApiError::bad_request("max_fps must be a number"))?;
        if !f.is_finite() || !(0.0..=MAX_STREAM_FPS).contains(&f) {
            return Err(ApiError::bad_request(format!(
                "max_fps must be between 0 and {MAX_STREAM_FPS}"
            )));
        }
        cfg.max_fps = f;
    }
    if let Some(v) = obj.get("max_width") {
        if v.is_null() {
            cfg.max_width = None;
        } else {
            let w = v
                .as_u64()
                .and_then(|u| u32::try_from(u).ok())
                .ok_or_else(|| {
                    ApiError::bad_request("max_width must be a positive integer or null")
                })?;
            cfg.max_width = validate_max_width(Some(w))?;
        }
    }
    if let Some(v) = obj.get("quality") {
        let q = v
            .as_u64()
            .and_then(|u| u8::try_from(u).ok())
            .ok_or_else(|| ApiError::bad_request("quality must be an integer in 1..=100"))?;
        cfg.quality = validate_quality(Some(q))?;
    }
    if let Some(f) = field_str(obj, "format")? {
        cfg.format = FrameFormat::parse(f)?;
    }
    Ok(cfg)
}

struct WsScreenshotParams {
    format: FrameFormat,
    max_width: Option<u32>,
    quality: u8,
    since_hash: Option<String>,
}

fn parse_ws_screenshot_params(
    cur_cfg: StreamConfig,
    val: &Value,
) -> Result<WsScreenshotParams, String> {
    let payload = val.get("payload").unwrap_or(val);
    let Some(obj) = payload.as_object() else {
        return Err("screenshot payload must be an object".to_string());
    };
    let format = match field_str(obj, "format").map_err(|e| e.message)? {
        Some(f) => FrameFormat::parse(f).map_err(|e| e.message)?,
        None => cur_cfg.format,
    };
    let max_width = match field_u32(obj, "max_width")
        .and_then(validate_max_width)
        .map_err(|e| e.message)?
    {
        Some(w) => Some(w),
        None => cur_cfg.max_width,
    };
    let quality = match field_u32(obj, "quality").map_err(|e| e.message)? {
        Some(q) if (1..=100).contains(&q) => q as u8,
        Some(_) => return Err("quality must be between 1 and 100".to_string()),
        None => cur_cfg.quality,
    };
    let since_hash = field_str(obj, "since_hash")
        .ok()
        .flatten()
        .map(str::to_string);
    Ok(WsScreenshotParams {
        format,
        max_width,
        quality,
        since_hash,
    })
}

fn build_ws_screenshot_unchanged(
    state: &ServerState,
    id: &Value,
    frame_seq: u64,
    frame_hash: String,
    max_width: Option<u32>,
) -> Value {
    let changed_pct = round_pct(state.hub.last_changed_pct());
    let (w, h) = state
        .hub
        .dimensions()
        .unwrap_or((state.config.display_width, state.config.display_height));
    let (out_w, out_h) = scaled_dims_for_max_width(w, h, max_width);
    json!({
        "type": "result",
        "cmd": "screenshot",
        "id": id,
        "ok": true,
        "unchanged": true,
        "frame_seq": frame_seq,
        "frame_hash": frame_hash,
        "changed_pct": changed_pct,
        "width": out_w,
        "height": out_h,
    })
}

async fn execute_ws_screenshot(
    state: &Arc<ServerState>,
    id: &Value,
    params: WsScreenshotParams,
) -> Value {
    if state.hub.needs_refresh() {
        state.hub.request_refresh(Duration::from_millis(500)).await;
    }
    let hash_pair = match frame_hash_async(state).await {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return json!({
                "type": "result",
                "cmd": "screenshot",
                "id": id,
                "ok": false,
                "error": "no framebuffer has been captured yet",
            });
        }
        Err(err) => {
            return json!({
                "type": "result",
                "cmd": "screenshot",
                "id": id,
                "ok": false,
                "error": err.message,
            });
        }
    };
    let (frame_seq, frame_hash) = hash_pair;

    if let Some(ref since) = params.since_hash
        && since_hash_matches(since, &frame_hash)
    {
        return build_ws_screenshot_unchanged(state, id, frame_seq, frame_hash, params.max_width);
    }

    let changed_pct = round_pct(state.hub.last_changed_pct());
    let Some(snap) = state.hub.snapshot() else {
        return json!({
            "type": "result",
            "cmd": "screenshot",
            "id": id,
            "ok": false,
            "error": "no framebuffer has been captured yet",
        });
    };
    let fmt = params.format;
    let max_width = params.max_width;
    let quality = params.quality;
    match state
        .run_cpu_job(move || encode_snapshot_frame(&snap, fmt, max_width, quality))
        .await
    {
        Ok(Ok((out_w, out_h, bytes))) => json!({
            "type": "result",
            "cmd": "screenshot",
            "id": id,
            "ok": true,
            "unchanged": false,
            "frame_seq": frame_seq,
            "frame_hash": frame_hash,
            "changed_pct": changed_pct,
            "width": out_w,
            "height": out_h,
            "format": fmt.as_str(),
            "frame_b64": base64_encode(&bytes),
        }),
        Ok(Err(msg)) => json!({
            "type": "result",
            "cmd": "screenshot",
            "id": id,
            "ok": false,
            "error": msg,
        }),
        Err(err) => json!({
            "type": "result",
            "cmd": "screenshot",
            "id": id,
            "ok": false,
            "error": err.message,
        }),
    }
}

async fn execute_queued_ws_command(
    state: &Arc<ServerState>,
    id: &Value,
    cmd: &str,
    val: Value,
) -> Value {
    match cmd {
        "action" => {
            let started = Instant::now();
            let step_val = if let Some(payload) = val.get("payload") {
                payload.clone()
            } else {
                let mut m = val.as_object().cloned().unwrap_or_default();
                m.remove("id");
                m.remove("type");
                m.remove("cmd");
                Value::Object(m)
            };
            let default_h = state.config.input_style.is_human();
            let console_idx = step_val
                .get("console_idx")
                .and_then(Value::as_u64)
                .and_then(|u| u32::try_from(u).ok())
                .unwrap_or(0);
            let lock = match state.console_lock(console_idx) {
                Ok(l) => l,
                Err(err) => {
                    return json!({
                        "type": "result",
                        "cmd": "action",
                        "id": id,
                        "ok": false,
                        "error": err.message,
                    });
                }
            };
            let _guard = lock.lock().await;
            match execute_rich_step(
                state,
                step_val,
                default_h,
                console_idx,
                MAX_INPUT_REQUEST_TIMEOUT,
            )
            .await
            {
                Ok((action_name, maybe_data)) => {
                    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    let (frame_seq, frame_hash) = match frame_hash_async(state).await {
                        Ok(Some((s, h))) => (s, Some(h)),
                        _ => (state.hub.frame_seq(), None),
                    };
                    let mut out = json!({
                        "type": "result",
                        "cmd": "action",
                        "id": id,
                        "ok": true,
                        "action": action_name,
                        "elapsed_ms": elapsed,
                        "frame_seq": frame_seq,
                        "frame_hash": frame_hash,
                    });
                    if let (Some(data), Value::Object(map)) = (maybe_data, &mut out) {
                        map.insert("data".to_string(), data);
                    }
                    out
                }
                Err(err) => json!({
                    "type": "result",
                    "cmd": "action",
                    "id": id,
                    "ok": false,
                    "error": err.message,
                }),
            }
        }
        "batch" => {
            let batch_val = if let Some(payload) = val.get("payload") {
                payload.clone()
            } else {
                let mut m = val.as_object().cloned().unwrap_or_default();
                m.remove("id");
                m.remove("type");
                m.remove("cmd");
                Value::Object(m)
            };
            let req: ActionsBatchRequest = match serde_json::from_value(batch_val) {
                Ok(r) => r,
                Err(err) => {
                    return json!({
                        "type": "result",
                        "cmd": "batch",
                        "id": id,
                        "ok": false,
                        "error": format!("invalid batch payload: {err}"),
                    });
                }
            };
            match execute_actions_batch(state, req).await {
                Ok(mut res) => {
                    if let Value::Object(ref mut map) = res {
                        map.insert("type".to_string(), json!("result"));
                        map.insert("cmd".to_string(), json!("batch"));
                        map.insert("id".to_string(), id.clone());
                    }
                    res
                }
                Err(err) => json!({
                    "type": "result",
                    "cmd": "batch",
                    "id": id,
                    "ok": false,
                    "error": err.message,
                }),
            }
        }
        "wait_settle" => {
            let settle_val = if let Some(payload) = val.get("payload") {
                payload.clone()
            } else {
                let mut m = val.as_object().cloned().unwrap_or_default();
                m.remove("id");
                m.remove("type");
                m.remove("cmd");
                Value::Object(m)
            };
            let req: WaitSettleRequest = match serde_json::from_value(settle_val) {
                Ok(r) => r,
                Err(err) => {
                    return json!({
                        "type": "result",
                        "cmd": "wait_settle",
                        "id": id,
                        "ok": false,
                        "error": format!("invalid wait_settle payload: {err}"),
                    });
                }
            };
            match execute_wait_settle(state, req).await {
                Ok(mut res) => {
                    if let Value::Object(ref mut map) = res {
                        map.insert("type".to_string(), json!("result"));
                        map.insert("cmd".to_string(), json!("wait_settle"));
                        map.insert("id".to_string(), id.clone());
                        map.insert("ok".to_string(), json!(true));
                    }
                    res
                }
                Err(err) => json!({
                    "type": "result",
                    "cmd": "wait_settle",
                    "id": id,
                    "ok": false,
                    "error": err.message,
                }),
            }
        }
        "serial_exec" => {
            let exec_val = if let Some(payload) = val.get("payload") {
                payload.clone()
            } else {
                let mut m = val.as_object().cloned().unwrap_or_default();
                m.remove("id");
                m.remove("type");
                Value::Object(m)
            };
            let req: SerialExecRequest = match serde_json::from_value(exec_val) {
                Ok(r) => r,
                Err(err) => {
                    return json!({
                        "type": "result",
                        "cmd": "serial_exec",
                        "id": id,
                        "ok": false,
                        "error": format!("invalid serial_exec payload: {err}"),
                    });
                }
            };
            match execute_serial_exec(state, req).await {
                Ok(mut res) => {
                    if let Value::Object(ref mut map) = res {
                        map.insert("type".to_string(), json!("result"));
                        map.insert("cmd".to_string(), json!("serial_exec"));
                        map.insert("id".to_string(), id.clone());
                    }
                    res
                }
                Err(err) => json!({
                    "type": "result",
                    "cmd": "serial_exec",
                    "id": id,
                    "ok": false,
                    "error": err.message,
                }),
            }
        }
        "vm_pause" => match execute_vm_pause(state).await {
            Ok(mut res) => {
                if let Value::Object(ref mut map) = res {
                    map.insert("type".to_string(), json!("result"));
                    map.insert("cmd".to_string(), json!("vm_pause"));
                    map.insert("id".to_string(), id.clone());
                }
                res
            }
            Err(err) => json!({
                "type": "result",
                "cmd": "vm_pause",
                "id": id,
                "ok": false,
                "error": err.message,
            }),
        },
        "vm_resume" => {
            let payload = val.get("payload").unwrap_or(&val);
            let sync_clock = match payload
                .as_object()
                .map(|o| field_bool(o, "sync_clock"))
                .transpose()
            {
                Ok(v) => v.flatten(),
                Err(err) => {
                    return json!({
                        "type": "result",
                        "cmd": "vm_resume",
                        "id": id,
                        "ok": false,
                        "error": err.message,
                    });
                }
            };
            match execute_vm_resume(state, sync_clock).await {
                Ok(mut res) => {
                    if let Value::Object(ref mut map) = res {
                        map.insert("type".to_string(), json!("result"));
                        map.insert("cmd".to_string(), json!("vm_resume"));
                        map.insert("id".to_string(), id.clone());
                    }
                    res
                }
                Err(err) => json!({
                    "type": "result",
                    "cmd": "vm_resume",
                    "id": id,
                    "ok": false,
                    "error": err.message,
                }),
            }
        }
        other => json!({
            "type": "result",
            "cmd": other,
            "id": id,
            "ok": false,
            "error": format!("unknown queued command {other:?}"),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automation::{
        AutomationServerConfig, FrameSnapshotHub, PNG_MAGIC, Request, route_request, run_server,
    };
    use crate::automation_perception::sha256_hex;
    use crate::config::{Backend, FileTransferMode};
    use crate::human_input::InputStyle;
    use crate::types::InputEvent;
    use tokio::net::TcpStream;

    fn solid_bgra(width: u32, height: u32, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut out = vec![0u8; (width as usize) * (height as usize) * 4];
        for px in out.as_chunks_mut::<4>().0 {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        out
    }

    fn paint_rect_bgra(buf: &mut [u8], frame_w: u32, x: u32, y: u32, w: u32, h: u32, bgr: [u8; 3]) {
        for py in y..y + h {
            for px in x..x + w {
                let off = (py as usize * frame_w as usize + px as usize) * 4;
                buf[off] = bgr[0];
                buf[off + 1] = bgr[1];
                buf[off + 2] = bgr[2];
                buf[off + 3] = 255;
            }
        }
    }

    fn make_state(hub: Arc<FrameSnapshotHub>) -> (Arc<ServerState>, mpsc::Receiver<InputEvent>) {
        let cfg = AutomationServerConfig {
            socket: None,
            listen: None,
            token: Some("test-tok".to_string()),
            allow_remote: false,
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 64,
            display_height: 32,
            upload_dir: None,
            ocr_model_dir: None,
            enable_serial: false,
            enable_ui_tools: false,
            file_transfers: FileTransferMode::None,
            file_transfer_dir: std::path::PathBuf::from("/transfer"),
            media_dirs: Vec::new(),
            qmp_socket: None,
            qga_socket: None,
            checkpoints_enabled: false,
            input_style: InputStyle::Deterministic,
        };
        let (tx, rx) = mpsc::channel(256);
        (
            Arc::new(ServerState::new_full(cfg, hub, tx, None, None, None, None)),
            rx,
        )
    }

    fn header_value<'a>(resp: &'a HttpResponse, name: &str) -> Option<&'a str> {
        resp.extra_headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    async fn ws_client_send_masked<W: AsyncWrite + Unpin>(w: &mut W, opcode: u8, payload: &[u8]) {
        let mask = [0x37u8, 0xFA, 0x21, 0x3D];
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0F));
        if payload.len() < 126 {
            frame.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        w.write_all(&frame).await.unwrap();
        w.flush().await.unwrap();
    }

    async fn ws_client_read_server_frame<R: AsyncRead + Unpin>(
        r: &mut R,
        leftover: &mut Vec<u8>,
    ) -> (u8, Vec<u8>) {
        let mut hdr = [0u8; 2];
        assert!(read_exact_buffered(r, leftover, &mut hdr).await.unwrap());
        let opcode = hdr[0] & 0x0F;
        assert_eq!(hdr[1] & 0x80, 0, "server frames must be unmasked");
        let mut len = u64::from(hdr[1] & 0x7F);
        if len == 126 {
            let mut ext = [0u8; 2];
            assert!(read_exact_buffered(r, leftover, &mut ext).await.unwrap());
            len = u64::from(u16::from_be_bytes(ext));
        } else if len == 127 {
            let mut ext = [0u8; 8];
            assert!(read_exact_buffered(r, leftover, &mut ext).await.unwrap());
            len = u64::from_be_bytes(ext);
        }
        let mut payload = vec![0u8; len as usize];
        if !payload.is_empty() {
            assert!(
                read_exact_buffered(r, leftover, &mut payload)
                    .await
                    .unwrap()
            );
        }
        (opcode, payload)
    }

    async fn ws_client_read_json<R: AsyncRead + Unpin>(r: &mut R, leftover: &mut Vec<u8>) -> Value {
        let (op, payload) = tokio::time::timeout(
            Duration::from_secs(3),
            ws_client_read_server_frame(r, leftover),
        )
        .await
        .expect("timed out waiting for server WS frame");
        assert_eq!(op, 0x1, "expected text frame");
        serde_json::from_slice(&payload).unwrap()
    }

    #[test]
    fn frame_hash_is_deterministic_across_seq_bumps_and_tracks_changed_pct() {
        let hub = FrameSnapshotHub::new();
        let bg = solid_bgra(64, 32, 20, 40, 60);
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();

        let (seq1, h1) = hub.frame_hash().unwrap();
        assert_eq!(seq1, 1);
        assert_eq!(h1.len(), 64);
        assert_eq!(hub.last_changed_pct(), 100.0);

        // Verify streaming sha256_frame_hex equals sha256_hex over concatenated bytes.
        let mut concat = Vec::with_capacity(8 + bg.len());
        concat.extend_from_slice(&64u32.to_le_bytes());
        concat.extend_from_slice(&32u32.to_le_bytes());
        concat.extend_from_slice(&bg);
        assert_eq!(h1, sha256_hex(&concat));

        // Identical pixels with bumped frame_seq keep identical hash & 0% change.
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        let (seq2, h2) = hub.frame_hash().unwrap();
        assert_eq!(seq2, 2);
        assert_eq!(h1, h2);
        assert_eq!(hub.last_changed_pct(), 0.0);

        // Paint half the frame bright white -> hash changes and changed_pct ~ 50%.
        let mut half = bg.clone();
        paint_rect_bgra(&mut half, 64, 0, 0, 32, 32, [240, 240, 240]);
        hub.update_full_bgra(64, 32, 64 * 4, &half).unwrap();
        let (seq3, h3) = hub.frame_hash().unwrap();
        assert_eq!(seq3, 3);
        assert_ne!(h1, h3);
        assert!(
            (hub.last_changed_pct() - 50.0).abs() < 2.0,
            "expected ~50% change, got {}",
            hub.last_changed_pct()
        );
    }

    #[test]
    fn vp8l_webp_encoder_produces_valid_riff_webp_for_solid_dual_and_gradient_frames() {
        // 1. Solid (single-symbol simple codes)
        let solid = vec![120u8; 8 * 8 * 3];
        let w1 = encode_rgb_webp(8, 8, &solid).unwrap();
        assert_eq!(&w1[0..4], b"RIFF");
        assert_eq!(&w1[8..12], b"WEBP");
        assert_eq!(&w1[12..16], b"VP8L");
        assert_eq!(w1[20], 0x2F);
        let riff_len = u32::from_le_bytes(w1[4..8].try_into().unwrap()) as usize;
        assert_eq!(riff_len + 8, w1.len());

        // 2. Two-tone checkerboard (dual-symbol simple codes)
        let mut dual = vec![0u8; 16 * 12 * 3];
        for (i, px) in dual.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            if i % 2 == 0 {
                *px = [10, 200, 30];
            } else {
                *px = [250, 40, 220];
            }
        }
        let w2 = encode_rgb_webp(16, 12, &dual).unwrap();
        assert_eq!(&w2[0..4], b"RIFF");
        assert_eq!(&w2[8..16], b"WEBPVP8L");

        // 3. Multi-color gradient (uniform 8-bit prefix codes)
        let mut grad = Vec::with_capacity(24 * 16 * 3);
        for y in 0..16u8 {
            for x in 0..24u8 {
                grad.push(x.wrapping_mul(10));
                grad.push(y.wrapping_mul(15));
                grad.push(x.wrapping_add(y).wrapping_mul(7));
            }
        }
        let w3 = encode_rgb_webp(24, 16, &grad).unwrap();
        assert_eq!(&w3[0..4], b"RIFF");
        assert_eq!(&w3[8..16], b"WEBPVP8L");
        assert_eq!(w3[20], 0x2F);
        // Header bits: (24-1)=23 in bits 0..14, (16-1)=15 in bits 14..28
        let hdr_u32 = u32::from_le_bytes(w3[21..25].try_into().unwrap());
        assert_eq!((hdr_u32 & 0x3FFF) + 1, 24);
        assert_eq!(((hdr_u32 >> 14) & 0x3FFF) + 1, 16);
    }

    #[tokio::test]
    async fn screenshot_etag_if_none_match_and_since_hash_short_circuit_304_and_max_width() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let bg = solid_bgra(64, 32, 30, 60, 90);
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        let (state, _rx) = make_state(Arc::clone(&hub));

        // Capabilities & info expose new fields.
        let caps = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/capabilities".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(caps.status, 200);
        let caps_json: Value = serde_json::from_slice(&caps.body).unwrap();
        assert_eq!(caps_json["frame_hash"], true);
        assert_eq!(caps_json["wait_settle"], true);
        assert_eq!(caps_json["actions_batch"], true);
        assert_eq!(caps_json["ws_stream"], true);
        assert_eq!(caps_json["totp"], true);

        let info = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/info".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        let info_json: Value = serde_json::from_slice(&info.body).unwrap();
        let expected_hash = info_json["frame_hash"].as_str().unwrap().to_string();
        assert_eq!(expected_hash.len(), 64);

        // 1. Cold JPEG screenshot returns 200 with ETag & X-Frame-Hash.
        let shot1 = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/screenshot".to_string(),
                query: HashMap::from([("format".to_string(), "jpeg".to_string())]),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(shot1.status, 200);
        assert_eq!(&shot1.body[..2], &[0xFF, 0xD8]);
        assert_eq!(
            header_value(&shot1, "X-Frame-Hash"),
            Some(expected_hash.as_str())
        );
        assert_eq!(
            header_value(&shot1, "ETag"),
            Some(format!("\"{expected_hash}\"").as_str())
        );

        // 2. If-None-Match (quoted, weak, and multi-ETag) short-circuits 304 with empty body.
        for inm in [
            format!("\"{expected_hash}\""),
            format!("W/\"{expected_hash}\""),
            format!("\"other\", \"{expected_hash}\""),
        ] {
            let not_mod = route_request(
                Request {
                    method: "GET".to_string(),
                    path: "/api/v1/screenshot".to_string(),
                    query: HashMap::from([("format".to_string(), "jpeg".to_string())]),
                    headers: HashMap::from([("if-none-match".to_string(), inm)]),
                    body: Vec::new(),
                    keep_alive: false,
                },
                &state,
            )
            .await;
            assert_eq!(not_mod.status, 304);
            assert!(not_mod.body.is_empty());
            assert_eq!(header_value(&not_mod, "X-Cache"), Some("not-modified"));
            assert_eq!(
                header_value(&not_mod, "X-Frame-Hash"),
                Some(expected_hash.as_str())
            );
        }

        // 3. Duplicate frame (bumped frame_seq, identical pixels) STILL hits 304 via since_hash!
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        assert_eq!(hub.frame_seq(), 2);
        let since_hit = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/screenshot".to_string(),
                query: HashMap::from([
                    ("format".to_string(), "png".to_string()),
                    ("since_hash".to_string(), expected_hash.clone()),
                ]),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(since_hit.status, 304);
        assert!(since_hit.body.is_empty());

        // 4. Visual change breaks 304 and honors max_width proportional scaling.
        let mut modified = bg.clone();
        paint_rect_bgra(&mut modified, 64, 0, 0, 32, 32, [240, 240, 240]);
        hub.update_full_bgra(64, 32, 64 * 4, &modified).unwrap();
        let shot2 = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/screenshot".to_string(),
                query: HashMap::from([
                    ("format".to_string(), "jpeg".to_string()),
                    ("since_hash".to_string(), expected_hash.clone()),
                    ("max_width".to_string(), "32".to_string()),
                ]),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(shot2.status, 200);
        assert_eq!(&shot2.body[..2], &[0xFF, 0xD8]);
        assert_eq!(header_value(&shot2, "X-Frame-Width"), Some("32"));
        assert_eq!(header_value(&shot2, "X-Frame-Height"), Some("16"));
        assert_ne!(
            header_value(&shot2, "X-Frame-Hash"),
            Some(expected_hash.as_str())
        );
    }

    #[tokio::test]
    async fn wait_settle_tracks_activity_resets_quiet_window_and_returns_optional_frame() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let bg = solid_bgra(64, 32, 20, 20, 20);
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        let (state, _rx) = make_state(Arc::clone(&hub));

        // 1. Static screen with require_initial_change=false settles after quiet_ms.
        let resp1 = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/wait/settle".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "quiet_ms": 35,
                    "timeout_ms": 500,
                    "require_initial_change": false,
                    "return_frame": "none"
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(resp1.status, 200);
        let j1: Value = serde_json::from_slice(&resp1.body).unwrap();
        assert_eq!(j1["settled"], true);
        assert_eq!(j1["frames_seen"], 0);
        assert_eq!(j1["changed_pct"], 0.0);
        assert_eq!(j1["frame_hash"].as_str().unwrap().len(), 64);
        assert!(j1.get("frame_b64").is_none());

        // 2. require_initial_change=true times out cleanly if no change arrives.
        let resp_to = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/wait/settle".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "quiet_ms": 30,
                    "timeout_ms": 60,
                    "require_initial_change": true,
                    "min_change_pct": 1.0
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(resp_to.status, 200);
        let j_to: Value = serde_json::from_slice(&resp_to.body).unwrap();
        assert_eq!(j_to["settled"], false);

        // 3. Activity + settle with return_frame="jpeg" & max_width=32.
        let hub_bg = Arc::clone(&hub);
        let base_bg = bg.clone();
        let writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut f1 = base_bg.clone();
            paint_rect_bgra(&mut f1, 64, 0, 0, 20, 32, [200, 200, 200]);
            hub_bg.update_full_bgra(64, 32, 64 * 4, &f1).unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut f2 = f1;
            paint_rect_bgra(&mut f2, 64, 20, 0, 20, 32, [240, 240, 240]);
            hub_bg.update_full_bgra(64, 32, 64 * 4, &f2).unwrap();
        });

        let resp2 = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/wait/settle".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "quiet_ms": 60,
                    "timeout_ms": 1000,
                    "min_change_pct": 5.0,
                    "require_initial_change": true,
                    "return_frame": "jpeg",
                    "max_width": 32,
                    "quality": 75
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        writer.await.unwrap();
        assert_eq!(resp2.status, 200);
        let j2: Value = serde_json::from_slice(&resp2.body).unwrap();
        assert_eq!(j2["settled"], true);
        assert!(j2["frames_seen"].as_u64().unwrap() >= 2);
        assert!(j2["changed_pct"].as_f64().unwrap() > 50.0);
        assert_eq!(j2["width"], 32);
        assert_eq!(j2["height"], 16);
        assert_eq!(j2["frame_format"], "jpeg");
        let jpeg_bytes = base64_decode(j2["frame_b64"].as_str().unwrap()).unwrap();
        assert_eq!(&jpeg_bytes[..2], &[0xFF, 0xD8]);

        // 4. return_frame="png" produces valid PNG header.
        let resp3 = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/wait/settle".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "quiet_ms": 15,
                    "timeout_ms": 500,
                    "return_frame": "png"
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        let j3: Value = serde_json::from_slice(&resp3.body).unwrap();
        assert_eq!(j3["frame_format"], "png");
        let png_bytes = base64_decode(j3["frame_b64"].as_str().unwrap()).unwrap();
        assert_eq!(&png_bytes[..8], PNG_MAGIC);
    }

    #[tokio::test]
    async fn actions_batch_executes_all_actions_stop_on_error_and_return_frame_modes() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let bg = solid_bgra(64, 32, 10, 20, 30);
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        let (clip_tx, mut clip_rx) = mpsc::channel(8);
        hub.set_clipboard_tx(Some(clip_tx));
        let (state, mut input_rx) = make_state(Arc::clone(&hub));

        // 1. All 14 action types in a single batch (humanize: false for speed) + return_frame: if_changed (unchanged -> no frame).
        let resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": false,
                    "return_frame": "if_changed",
                    "actions": [
                        {"action": "move", "x": 10, "y": 10},
                        {"action": "hover", "x": 15, "y": 12, "dwell_ms": 5},
                        {"action": "click", "x": 20, "y": 15, "hold_ms": 0},
                        {"action": "double_click", "x": 22, "y": 15, "hold_ms": 0},
                        {"action": "right_click", "x": 24, "y": 15, "hold_ms": 0},
                        {"action": "drag", "from": [5, 5], "to": [30, 20], "steps": 2, "duration_ms": 0},
                        {"action": "scroll", "x": 20, "y": 10, "dy": -2},
                        {"action": "type", "text": "ab", "key_delay_ms": 0},
                        {"action": "key", "key": "enter", "hold_ms": 0},
                        {"action": "chord", "keys": ["ctrl", "c"], "hold_ms": 0},
                        {"action": "sleep", "ms": 5},
                        {"action": "wait_settle", "quiet_ms": 10, "timeout_ms": 200},
                        {"action": "clipboard_set", "text": "batch-clip"},
                        {"action": "clipboard_get"}
                    ]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(resp.status, 200);
        let j: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(j["ok"], true, "batch response: {j}");
        let steps = j["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 14);
        for (idx, s) in steps.iter().enumerate() {
            assert_eq!(s["index"], idx);
            assert_eq!(s["ok"], true);
            assert!(s["elapsed_ms"].is_u64());
        }
        assert_eq!(steps[13]["data"]["text"], "batch-clip");
        assert_eq!(j["frame_changed"], false);
        assert!(
            j.get("frame_b64").is_none(),
            "if_changed must omit frame_b64 when unchanged"
        );
        assert!(clip_rx.try_recv().is_ok());

        // Drain emitted input events and confirm right-click + double-click + chord events arrived.
        let mut events = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            events.push(ev);
        }
        assert!(events.len() >= 15);

        // 2. Default humanize=true emits curved multi-waypoint moves when omitted.
        let h_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "actions": [{"action": "move", "x": 60, "y": 30}]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(h_resp.status, 200);
        let mut motion_count = 0usize;
        while let Ok(ev) = input_rx.try_recv() {
            if matches!(ev, InputEvent::PointerMotionAbs { .. }) {
                motion_count += 1;
            }
        }
        assert!(
            motion_count >= 5,
            "default humanize=true should emit multi-waypoint Bezier path, got {motion_count}"
        );

        // 3. stop_on_error: true (default) halts at first error.
        let stop_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": false,
                    "actions": [
                        {"action": "move", "x": 5, "y": 5},
                        {"action": "key", "key": "not_a_real_key_xyz"},
                        {"action": "move", "x": 10, "y": 10}
                    ]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(stop_resp.status, 200);
        let j_stop: Value = serde_json::from_slice(&stop_resp.body).unwrap();
        assert_eq!(j_stop["ok"], false);
        let stop_steps = j_stop["steps"].as_array().unwrap();
        assert_eq!(stop_steps.len(), 2);
        assert_eq!(stop_steps[0]["ok"], true);
        assert_eq!(stop_steps[1]["ok"], false);
        assert!(!stop_steps[1]["error"].as_str().unwrap().is_empty());

        // 4. stop_on_error: false continues past errors + return_frame: "always" returns frame.
        let cont_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": false,
                    "stop_on_error": false,
                    "return_frame": "always",
                    "max_width": 32,
                    "quality": 70,
                    "actions": [
                        {"action": "move", "x": 5, "y": 5},
                        {"action": "bogus_action"},
                        {"action": "move", "x": 12, "y": 12}
                    ]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        let j_cont: Value = serde_json::from_slice(&cont_resp.body).unwrap();
        assert_eq!(j_cont["ok"], false);
        let cont_steps = j_cont["steps"].as_array().unwrap();
        assert_eq!(cont_steps.len(), 3);
        assert_eq!(cont_steps[0]["ok"], true);
        assert_eq!(cont_steps[1]["ok"], false);
        assert_eq!(cont_steps[2]["ok"], true);
        assert_eq!(j_cont["width"], 32);
        assert_eq!(j_cont["height"], 16);
        assert!(j_cont["frame_b64"].as_str().is_some());

        // 5. return_frame: "if_changed" returns frame when screen updates mid-batch.
        let hub_bg = Arc::clone(&hub);
        let mut changed_px = bg.clone();
        paint_rect_bgra(&mut changed_px, 64, 0, 0, 32, 32, [250, 250, 250]);
        let updater = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            hub_bg
                .update_full_bgra(64, 32, 64 * 4, &changed_px)
                .unwrap();
        });
        let chg_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": false,
                    "return_frame": "if_changed",
                    "actions": [{"action": "sleep", "ms": 40}]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        updater.await.unwrap();
        let j_chg: Value = serde_json::from_slice(&chg_resp.body).unwrap();
        assert_eq!(j_chg["ok"], true);
        assert_eq!(j_chg["frame_changed"], true);
        let frame_bytes = base64_decode(j_chg["frame_b64"].as_str().unwrap()).unwrap();
        assert_eq!(&frame_bytes[..2], &[0xFF, 0xD8]);
    }

    #[tokio::test]
    async fn ws_stream_auth_hash_gated_push_and_full_duplex_commands_over_tcp() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        let bg = solid_bgra(64, 32, 15, 25, 35);
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        let (input_tx, mut input_rx) = mpsc::channel(256);
        let (sd_tx, sd_rx) = watch::channel(false);

        let cfg = AutomationServerConfig {
            socket: None,
            listen: Some(addr.to_string()),
            token: Some("stream-secret".to_string()),
            allow_remote: false,
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 64,
            display_height: 32,
            upload_dir: None,
            ocr_model_dir: None,
            enable_serial: false,
            enable_ui_tools: false,
            file_transfers: FileTransferMode::None,
            file_transfer_dir: std::path::PathBuf::from("/transfer"),
            media_dirs: Vec::new(),
            qmp_socket: None,
            qga_socket: None,
            checkpoints_enabled: false,
            input_style: InputStyle::Deterministic,
        };
        let srv_hub = Arc::clone(&hub);
        let srv_task = tokio::spawn(async move {
            let _ = run_server(cfg, srv_hub, input_tx, None, sd_rx).await;
        });
        // Wait for TCP listener bind.
        let mut connected = false;
        for _ in 0..40 {
            if TcpStream::connect(addr).await.is_ok() {
                connected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(connected, "automation TCP listener did not come up");

        // 1. Unauthenticated /api/v1/stream fails with 401 before upgrade.
        {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(
                b"GET /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
            )
            .await
            .unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            let txt = String::from_utf8_lossy(&buf);
            assert!(txt.starts_with("HTTP/1.1 401 "), "got: {txt}");
        }

        // 2. Non-upgrade GET /api/v1/stream fails with 400.
        {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(
                b"GET /api/v1/stream HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer stream-secret\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            let txt = String::from_utf8_lossy(&buf);
            assert!(txt.starts_with("HTTP/1.1 400 "), "got: {txt}");
        }

        // 3. Authenticated WS upgrade in mode=meta.
        let mut ws = TcpStream::connect(addr).await.unwrap();
        let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
        let req = format!(
            "GET /api/v1/stream?mode=meta&max_fps=30 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer stream-secret\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).await.unwrap();
        let mut leftover = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = leftover.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = ws.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            leftover.extend_from_slice(&chunk[..n]);
        };
        let head = std::str::from_utf8(&leftover[..header_end - 4]).unwrap();
        assert!(
            head.starts_with("HTTP/1.1 101 Switching Protocols"),
            "{head}"
        );
        assert!(
            head.contains(&format!("Sec-WebSocket-Accept: {}", ws_accept_key(ws_key))),
            "{head}"
        );
        leftover.drain(..header_end);

        // Initial frame_meta push arrives immediately.
        let m0 = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(m0["type"], "frame_meta");
        let h0 = m0["frame_hash"].as_str().unwrap().to_string();
        assert_eq!(h0.len(), 64);
        assert!(m0.get("frame_b64").is_none());

        // Pushing an IDENTICAL frame (seq=2) must NOT emit a duplicate push.
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Ping arrives immediately and proves no duplicate frame_meta was queued before it.
        ws_client_send_masked(&mut ws, 0x1, br#"{"id":"p1","type":"ping","ts":12345}"#).await;
        let p_res = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(p_res["type"], "result");
        assert_eq!(p_res["cmd"], "ping");
        assert_eq!(p_res["id"], "p1");
        assert_eq!(p_res["pong"], true);
        assert_eq!(p_res["ts"], 12345);

        // Screenshot with matching since_hash returns unchanged: true with zero encode.
        ws_client_send_masked(
            &mut ws,
            0x1,
            json!({"id":"sc1","type":"screenshot","since_hash": h0})
                .to_string()
                .as_bytes(),
        )
        .await;
        let sc1 = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(sc1["id"], "sc1");
        assert_eq!(sc1["ok"], true);
        assert_eq!(sc1["unchanged"], true);
        assert!(sc1.get("frame_b64").is_none());

        // On-demand WebP screenshot with max_width=32.
        ws_client_send_masked(
            &mut ws,
            0x1,
            br#"{"id":"sc2","type":"screenshot","format":"webp","max_width":32}"#,
        )
        .await;
        let sc2 = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(sc2["id"], "sc2");
        assert_eq!(sc2["ok"], true);
        assert_eq!(sc2["unchanged"], false);
        assert_eq!(sc2["format"], "webp");
        assert_eq!(sc2["width"], 32);
        let webp_bytes = base64_decode(sc2["frame_b64"].as_str().unwrap()).unwrap();
        assert_eq!(&webp_bytes[0..4], b"RIFF");
        assert_eq!(&webp_bytes[8..12], b"WEBP");

        // Configure live to mode=frames, format=jpeg, max_width=32.
        ws_client_send_masked(
            &mut ws,
            0x1,
            br#"{"id":"cfg1","type":"configure","mode":"frames","format":"jpeg","max_width":32,"quality":75,"max_fps":30}"#,
        )
        .await;
        let cfg_res = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(cfg_res["id"], "cfg1");
        assert_eq!(cfg_res["ok"], true);
        assert_eq!(cfg_res["config"]["mode"], "frames");

        // Modify framebuffer -> server pushes full `frame` event with new hash + JPEG base64.
        let mut f_new = bg.clone();
        paint_rect_bgra(&mut f_new, 64, 0, 0, 32, 32, [245, 245, 245]);
        hub.update_full_bgra(64, 32, 64 * 4, &f_new).unwrap();
        let f_push = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(f_push["type"], "frame");
        assert_eq!(f_push["format"], "jpeg");
        assert_eq!(f_push["width"], 32);
        assert_eq!(f_push["height"], 16);
        assert_ne!(f_push["frame_hash"].as_str().unwrap(), h0);
        let push_jpeg = base64_decode(f_push["frame_b64"].as_str().unwrap()).unwrap();
        assert_eq!(&push_jpeg[..2], &[0xFF, 0xD8]);

        // Send `action` -> receives `ack` then `result`, and HID events hit input_rx.
        ws_client_send_masked(
            &mut ws,
            0x1,
            br#"{"id":"a1","type":"action","action":"click","x":12,"y":8,"hold_ms":0,"humanize":false}"#,
        )
        .await;
        let a_ack = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(a_ack["type"], "ack");
        assert_eq!(a_ack["id"], "a1");
        let a_res = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(a_res["type"], "result");
        assert_eq!(a_res["id"], "a1");
        assert_eq!(a_res["ok"], true);
        let mut saw_button = false;
        while let Ok(ev) = input_rx.try_recv() {
            if matches!(ev, InputEvent::PointerButton { .. }) {
                saw_button = true;
            }
        }
        assert!(saw_button, "expected PointerButton from WS action");

        // Send `batch` -> receives `ack` then `result`.
        ws_client_send_masked(
            &mut ws,
            0x1,
            br#"{"id":"b1","type":"batch","humanize":false,"actions":[{"action":"type","text":"hi","key_delay_ms":0},{"action":"chord","chord":"ctrl+a","hold_ms":0}]}"#,
        )
        .await;
        let b_ack = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(b_ack["type"], "ack");
        assert_eq!(b_ack["id"], "b1");
        let b_res = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(b_res["type"], "result");
        assert_eq!(b_res["id"], "b1");
        assert_eq!(b_res["ok"], true);
        assert_eq!(b_res["steps"].as_array().unwrap().len(), 2);

        // Send `wait_settle` -> receives `ack` then `result`.
        ws_client_send_masked(
            &mut ws,
            0x1,
            br#"{"id":"s1","type":"wait_settle","quiet_ms":25,"timeout_ms":500}"#,
        )
        .await;
        let s_ack = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(s_ack["type"], "ack");
        assert_eq!(s_ack["id"], "s1");
        let s_res = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(s_res["type"], "result");
        assert_eq!(s_res["id"], "s1");
        assert_eq!(s_res["ok"], true);
        assert_eq!(s_res["settled"], true);

        // RFC 6455 Ping -> Pong echo.
        ws_client_send_masked(&mut ws, 0x9, b"hello").await;
        let (pong_op, pong_body) = ws_client_read_server_frame(&mut ws, &mut leftover).await;
        assert_eq!(pong_op, 0xA);
        assert_eq!(pong_body, b"hello");

        // Graceful Close.
        ws_client_send_masked(&mut ws, 0x8, &1000u16.to_be_bytes()).await;
        let (close_op, _) = ws_client_read_server_frame(&mut ws, &mut leftover).await;
        assert_eq!(close_op, 0x8);

        let _ = sd_tx.send(true);
        let _ = srv_task.await;
    }

    #[tokio::test]
    async fn ws_screenshot_reuses_cached_frame_hash_and_short_circuits_unchanged() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        // Use a realistic 1280x720 framebuffer (3.68 MB BGRA) so any accidental
        // re-hashing is immediately caught by both `hash_computations()` and timing.
        let hub = Arc::new(FrameSnapshotHub::new());
        let bg = solid_bgra(1280, 720, 24, 48, 72);
        hub.update_full_bgra(1280, 720, 1280 * 4, &bg).unwrap();
        let (input_tx, _input_rx) = mpsc::channel(64);
        let (sd_tx, sd_rx) = watch::channel(false);

        let cfg = AutomationServerConfig {
            socket: None,
            listen: Some(addr.to_string()),
            token: Some("hash-cache-tok".to_string()),
            allow_remote: false,
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 1280,
            display_height: 720,
            upload_dir: None,
            ocr_model_dir: None,
            enable_serial: false,
            enable_ui_tools: false,
            file_transfers: FileTransferMode::None,
            file_transfer_dir: std::path::PathBuf::from("/transfer"),
            media_dirs: Vec::new(),
            qmp_socket: None,
            qga_socket: None,
            checkpoints_enabled: false,
            input_style: InputStyle::Deterministic,
        };
        let srv_hub = Arc::clone(&hub);
        let srv_task = tokio::spawn(async move {
            let _ = run_server(cfg, srv_hub, input_tx, None, sd_rx).await;
        });
        let mut connected = false;
        for _ in 0..40 {
            if TcpStream::connect(addr).await.is_ok() {
                connected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(connected);

        let mut ws = TcpStream::connect(addr).await.unwrap();
        let _ = ws.set_nodelay(true);
        let ws_key = "dGhlIHNhbXBsZSBub25jZQ==";
        let req = format!(
            "GET /api/v1/stream?mode=meta&max_fps=30 HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer hash-cache-tok\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {ws_key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(req.as_bytes()).await.unwrap();
        let mut leftover = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = leftover.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = ws.read(&mut chunk).await.unwrap();
            assert!(n > 0);
            leftover.extend_from_slice(&chunk[..n]);
        };
        leftover.drain(..header_end);

        // Initial frame_meta hashes the 1280x720 framebuffer exactly once.
        let m0 = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(m0["type"], "frame_meta");
        let h0 = m0["frame_hash"].as_str().unwrap().to_string();
        assert_eq!(hub.hash_computations(), 1);

        // Repeated WS `screenshot` calls with matching `since_hash` must reuse the
        // cached hash (0 extra SHA-256 computations) and short-circuit immediately.
        let payload =
            json!({"id": "unchanged", "type": "screenshot", "since_hash": h0}).to_string();
        for i in 0..20 {
            ws_client_send_masked(&mut ws, 0x1, payload.as_bytes()).await;
            let res = ws_client_read_json(&mut ws, &mut leftover).await;
            assert_eq!(res["ok"], true, "iter {i}: {res}");
            assert_eq!(res["unchanged"], true, "iter {i}: {res}");
            assert_eq!(res["frame_hash"], h0);
            assert!(res.get("frame_b64").is_none());
        }
        assert_eq!(
            hub.hash_computations(),
            1,
            "unchanged WS screenshots must never re-hash BGRA bytes"
        );

        // Duplicate identical-pixel full & dirty-rect updates bump frame_seq but
        // carry forward the cached hash — still ZERO re-hashing!
        hub.update_full_bgra(1280, 720, 1280 * 4, &bg).unwrap();
        let rect_same = solid_bgra(32, 32, 24, 48, 72);
        hub.update_rect_bgra(0, 0, 32, 32, 32 * 4, &rect_same)
            .unwrap();
        assert_eq!(hub.frame_seq(), 3);

        ws_client_send_masked(&mut ws, 0x1, payload.as_bytes()).await;
        let res_dup = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(res_dup["ok"], true);
        assert_eq!(res_dup["unchanged"], true);
        assert_eq!(res_dup["frame_seq"], 3);
        assert_eq!(res_dup["frame_hash"], h0);
        assert_eq!(
            hub.hash_computations(),
            1,
            "identical-pixel seq bumps must carry forward cached hash without re-hashing"
        );

        // Actual pixel modification invalidates cache, recomputes hash once, and
        // returns `unchanged: false` with a fresh frame.
        let rect_changed = solid_bgra(32, 32, 240, 240, 240);
        hub.update_rect_bgra(0, 0, 32, 32, 32 * 4, &rect_changed)
            .unwrap();
        // Wait for the server push (`frame_meta`) from the visual change.
        let m1 = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(m1["type"], "frame_meta");
        let h1 = m1["frame_hash"].as_str().unwrap().to_string();
        assert_ne!(h1, h0);
        assert_eq!(hub.hash_computations(), 2);

        ws_client_send_masked(
            &mut ws,
            0x1,
            json!({"id": "changed", "type": "screenshot", "since_hash": h0, "max_width": 320})
                .to_string()
                .as_bytes(),
        )
        .await;
        let sc_chg = ws_client_read_json(&mut ws, &mut leftover).await;
        assert_eq!(sc_chg["id"], "changed");
        assert_eq!(sc_chg["ok"], true);
        assert_eq!(sc_chg["unchanged"], false);
        assert_eq!(sc_chg["frame_hash"], h1);
        assert_eq!(sc_chg["width"], 320);
        assert!(sc_chg["frame_b64"].as_str().is_some());
        assert_eq!(
            hub.hash_computations(),
            2,
            "screenshot after frame_meta push must reuse the newly cached hash"
        );

        let _ = sd_tx.send(true);
        let _ = srv_task.await;
    }

    #[tokio::test]
    async fn totp_http_route_batch_step_ws_and_invalid_base32_handling() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let bg = solid_bgra(64, 32, 10, 20, 30);
        hub.update_full_bgra(64, 32, 64 * 4, &bg).unwrap();
        let (state, mut input_rx) = make_state(Arc::clone(&hub));

        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

        // 0. Debug impl must redact secret.
        let dbg_req = TotpRequest {
            secret: secret.to_string(),
            digits: Some(6),
            period: Some(30),
            algorithm: Some("sha1".to_string()),
            type_code: false,
            humanize: true,
            submit: false,
            console_idx: 0,
        };
        let dbg_str = format!("{dbg_req:?}");
        assert!(dbg_str.contains("<redacted>"));
        assert!(!dbg_str.contains(secret));

        // 1. GET /api/v1/2fa/totp returns 405 Method Not Allowed.
        let method_resp = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/2fa/totp".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(method_resp.status, 405);

        // 2. POST /api/v1/2fa/totp (generate only, type defaults to false).
        let gen_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/2fa/totp".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({ "secret": secret })).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(gen_resp.status, 200);
        let j_gen: Value = serde_json::from_slice(&gen_resp.body).unwrap();
        assert_eq!(j_gen["ok"], true);
        let code = j_gen["code"].as_str().unwrap();
        assert_eq!(code.len(), 6);
        assert!(code.bytes().all(|b| b.is_ascii_digit()));
        let rem = j_gen["remaining_seconds"].as_u64().unwrap();
        assert!((1..=30).contains(&rem));
        assert_eq!(j_gen["typed"], false);
        assert!(
            input_rx.try_recv().is_err(),
            "type=false must not emit HID events"
        );

        // 3. POST /api/v1/2fa/totp with type=true, submit=true, digits=8, algorithm=sha256, humanize=false.
        let type_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/2fa/totp".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "secret": secret,
                    "digits": 8,
                    "period": 30,
                    "algorithm": "sha256",
                    "type": true,
                    "humanize": false,
                    "submit": true
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(type_resp.status, 200);
        let j_type: Value = serde_json::from_slice(&type_resp.body).unwrap();
        assert_eq!(j_type["ok"], true);
        assert_eq!(j_type["code"].as_str().unwrap().len(), 8);
        assert_eq!(j_type["typed"], true);
        let mut keys = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::Key {
                evdev_code,
                pressed,
            } = ev
            {
                keys.push((evdev_code, pressed));
            }
        }
        // 8 digits (16 events) + Enter (2 events) = 18 key events; last two are KEY_ENTER (28).
        assert_eq!(keys.len(), 18, "expected 8 digits + Enter, got {keys:?}");
        assert_eq!(keys[16], (28, true));
        assert_eq!(keys[17], (28, false));

        // 4. Invalid Base32, digits, period, and algorithm return 400 and never echo secret.
        let bad_secret = "BAD-SECRET-0189!!!";
        for bad_body in [
            json!({ "secret": bad_secret }),
            json!({ "secret": "" }),
            json!({ "secret": secret, "digits": 5 }),
            json!({ "secret": secret, "digits": 9 }),
            json!({ "secret": secret, "period": 0 }),
            json!({ "secret": secret, "algorithm": "md5" }),
        ] {
            let err_resp = route_request(
                Request {
                    method: "POST".to_string(),
                    path: "/api/v1/2fa/totp".to_string(),
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: serde_json::to_vec(&bad_body).unwrap(),
                    keep_alive: false,
                },
                &state,
            )
            .await;
            assert_eq!(err_resp.status, 400, "expected 400 for {bad_body}");
            let body_txt = String::from_utf8_lossy(&err_resp.body);
            assert!(
                !body_txt.contains(bad_secret) && !body_txt.contains(secret),
                "400 response must never echo TOTP secret: {body_txt}"
            );
        }

        // 5. `totp` step inside POST /api/v1/actions/batch (with type=true & submit=true).
        let batch_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": false,
                    "actions": [
                        {
                            "action": "totp",
                            "secret": secret,
                            "digits": 6,
                            "algorithm": "sha512",
                            "type": true,
                            "submit": true
                        }
                    ]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(batch_resp.status, 200);
        let j_batch: Value = serde_json::from_slice(&batch_resp.body).unwrap();
        assert_eq!(j_batch["ok"], true, "{j_batch}");
        let step0 = &j_batch["steps"][0];
        assert_eq!(step0["action"], "totp");
        assert_eq!(step0["ok"], true);
        assert_eq!(step0["data"]["ok"], true);
        assert_eq!(step0["data"]["typed"], true);
        assert_eq!(step0["data"]["code"].as_str().unwrap().len(), 6);
        let mut batch_keys = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::Key {
                evdev_code,
                pressed,
            } = ev
            {
                batch_keys.push((evdev_code, pressed));
            }
        }
        assert_eq!(batch_keys.len(), 14); // 6 digits + Enter
        assert_eq!(batch_keys[12], (28, true));
        assert_eq!(batch_keys[13], (28, false));

        // 6. `totp` via WS `action` and `batch` commands.
        let ws_action = execute_queued_ws_command(
            &state,
            &json!("ws-totp-1"),
            "action",
            json!({
                "id": "ws-totp-1",
                "type": "action",
                "payload": {
                    "action": "totp",
                    "secret": secret,
                    "digits": 7,
                    "type": true,
                    "humanize": false,
                    "submit": false
                }
            }),
        )
        .await;
        assert_eq!(ws_action["ok"], true, "{ws_action}");
        assert_eq!(ws_action["action"], "totp");
        assert_eq!(ws_action["data"]["typed"], true);
        assert_eq!(ws_action["data"]["code"].as_str().unwrap().len(), 7);
        let mut ws_keys = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::Key {
                evdev_code,
                pressed,
            } = ev
            {
                ws_keys.push((evdev_code, pressed));
            }
        }
        assert_eq!(ws_keys.len(), 14); // 7 digits, no Enter
    }

    #[tokio::test]
    async fn serial_exec_in_actions_batch_and_ws_stream() {
        use crate::dbus::serial::SerialConsoleManager;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let hub = Arc::new(FrameSnapshotHub::new());
        let serial = Arc::new(SerialConsoleManager::new(true));
        let (host_stream, mut guest_stream) = tokio::net::UnixStream::pair().unwrap();
        let (sd_tx, mut sd_rx) = watch::channel(false);
        let s_clone = Arc::clone(&serial);
        let session = tokio::spawn(async move {
            let _ = s_clone
                .run_session(
                    "org.qemu.console.serial.0".to_string(),
                    host_stream,
                    None,
                    &mut sd_rx,
                )
                .await;
        });
        for _ in 0..50 {
            if serial.status().attached {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let guest = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            for _ in 0..3 {
                let n = guest_stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                let line = String::from_utf8_lossy(&buf[..n]).to_string();
                guest_stream.write_all(line.as_bytes()).await.unwrap();
                let nonce = line
                    .split('\'')
                    .find(|tok| tok.len() == 16 && tok.bytes().all(|b| b.is_ascii_hexdigit()))
                    .unwrap();
                if line.contains("fail7") {
                    let reply = format!(
                        "__SQ_EXEC_S_{nonce}__\n\n__SQ_EXEC_ERR_{nonce}__\nbad-arg\n__SQ_EXEC_E_{nonce}_7__\n"
                    );
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                } else if line.contains("ws-top") {
                    let reply = format!(
                        "__SQ_EXEC_S_{nonce}__\nws-ok\n__SQ_EXEC_ERR_{nonce}__\n\n__SQ_EXEC_E_{nonce}_0__\n"
                    );
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                } else {
                    let reply = format!(
                        "__SQ_EXEC_S_{nonce}__\nLinux\n__SQ_EXEC_ERR_{nonce}__\n\n__SQ_EXEC_E_{nonce}_0__\n"
                    );
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });

        let cfg = AutomationServerConfig {
            socket: None,
            listen: None,
            token: Some("tok".to_string()),
            allow_remote: false,
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 64,
            display_height: 32,
            upload_dir: None,
            ocr_model_dir: None,
            enable_serial: true,
            enable_ui_tools: false,
            file_transfers: FileTransferMode::None,
            file_transfer_dir: std::path::PathBuf::from("/transfer"),
            media_dirs: Vec::new(),
            qmp_socket: None,
            qga_socket: None,
            checkpoints_enabled: false,
            input_style: InputStyle::Deterministic,
        };
        let (input_tx, _input_rx) = mpsc::channel(32);
        let state = Arc::new(ServerState::new(
            cfg,
            Arc::clone(&hub),
            input_tx,
            None,
            Some(serial),
        ));

        // 1. `serial_exec` step inside POST /api/v1/actions/batch.
        let batch_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/actions/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "actions": [
                        {
                            "action": "serial_exec",
                            "cmd": "uname -s",
                            "shell": "sh",
                            "timeout_ms": 2000
                        }
                    ]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(batch_resp.status, 200);
        let jb: Value = serde_json::from_slice(&batch_resp.body).unwrap();
        assert_eq!(jb["ok"], true, "{jb}");
        assert_eq!(jb["steps"][0]["action"], "serial_exec");
        assert_eq!(jb["steps"][0]["data"]["ok"], true);
        assert_eq!(jb["steps"][0]["data"]["exit_code"], 0);
        assert_eq!(jb["steps"][0]["data"]["stdout"], "Linux");

        // 2. Top-level `serial_exec` command over GET /api/v1/stream WS.
        let ws_top = execute_queued_ws_command(
            &state,
            &json!(10),
            "serial_exec",
            json!({
                "id": 10,
                "type": "serial_exec",
                "cmd": "echo ws-top",
                "shell": "bash",
                "timeout_ms": 2000
            }),
        )
        .await;
        assert_eq!(ws_top["type"], "result");
        assert_eq!(ws_top["cmd"], "serial_exec");
        assert_eq!(ws_top["id"], 10);
        assert_eq!(ws_top["ok"], true, "{ws_top}");
        assert_eq!(ws_top["exit_code"], 0);
        assert_eq!(ws_top["stdout"], "ws-ok");

        // 3. `serial_exec` via WS `action` envelope (non-zero exit code).
        let ws_act = execute_queued_ws_command(
            &state,
            &json!(11),
            "action",
            json!({
                "id": 11,
                "type": "action",
                "payload": {
                    "action": "serial_exec",
                    "cmd": "fail7"
                }
            }),
        )
        .await;
        assert_eq!(ws_act["ok"], true, "{ws_act}");
        assert_eq!(ws_act["action"], "serial_exec");
        assert_eq!(ws_act["data"]["ok"], false);
        assert_eq!(ws_act["data"]["exit_code"], 7);
        assert_eq!(ws_act["data"]["stderr"], "bad-arg");

        // 4. Disabled serial cleanly surfaces error on WS `serial_exec`.
        let (disabled_state, _disabled_rx) = make_state(Arc::clone(&hub));
        let ws_dis = execute_queued_ws_command(
            &disabled_state,
            &json!(12),
            "serial_exec",
            json!({"id": 12, "type": "serial_exec", "cmd": "id"}),
        )
        .await;
        assert_eq!(ws_dis["ok"], false);
        assert!(ws_dis["error"].as_str().unwrap_or("").contains("disabled"));

        let _ = sd_tx.send(true);
        let _ = session.await;
        let _ = guest.await;
    }

    #[tokio::test]
    async fn actions_batch_and_ws_stream_execute_vm_pause_resume_and_push_live_qmp_vm_events() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::UnixListener;

        let mut rnd = [0u8; 4];
        let _ = getrandom::fill(&mut rnd);
        let suffix = u32::from_le_bytes(rnd);
        let qmp_path = std::env::temp_dir().join(format!(
            "selkies-stream-qmp-{}-{suffix:08x}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&qmp_path);
        let qmp_listener = UnixListener::bind(&qmp_path).unwrap();

        let (emit_tx, mut emit_rx) = mpsc::channel::<String>(16);
        let qmp_srv = tokio::spawn(async move {
            let (stream, _) = qmp_listener.accept().await.unwrap();
            let (rd, mut wr) = stream.into_split();
            wr.write_all(
                b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11}},\"capabilities\":[]}}\n",
            )
            .await
            .unwrap();
            let mut reader = BufReader::new(rd);
            let mut line = String::new();
            loop {
                tokio::select! {
                    Some(ev_line) = emit_rx.recv() => {
                        if wr.write_all(ev_line.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    res = reader.read_line(&mut line) => {
                        match res {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let req: Value = serde_json::from_str(&line).unwrap();
                                let id = req["id"].as_u64().unwrap();
                                let cmd = req["execute"].as_str().unwrap();
                                let reply = format!("{{\"return\":{{}},\"id\":{id}}}\n");
                                if wr.write_all(reply.as_bytes()).await.is_err() {
                                    break;
                                }
                                if cmd == "stop" {
                                    let _ = wr.write_all(
                                        b"{\"event\":\"STOP\",\"timestamp\":{\"seconds\":1700000001,\"microseconds\":50}}\n",
                                    ).await;
                                } else if cmd == "cont" {
                                    let _ = wr.write_all(
                                        b"{\"event\":\"RESUME\",\"timestamp\":{\"seconds\":1700000002,\"microseconds\":60}}\n",
                                    ).await;
                                }
                                line.clear();
                            }
                        }
                    }
                }
            }
        });

        // Pick a free loopback TCP port for the real automation server.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        hub.update_full_bgra(64, 32, 64 * 4, &solid_bgra(64, 32, 10, 20, 30))
            .unwrap();
        let (input_tx, _input_rx) = mpsc::channel(64);
        let (sd_tx, sd_rx) = watch::channel(false);

        let cfg = AutomationServerConfig {
            socket: None,
            listen: Some(addr.to_string()),
            token: Some("vm-stream-tok".to_string()),
            allow_remote: false,
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 64,
            display_height: 32,
            upload_dir: None,
            ocr_model_dir: None,
            enable_serial: false,
            enable_ui_tools: false,
            file_transfers: FileTransferMode::None,
            file_transfer_dir: std::path::PathBuf::from("/transfer"),
            media_dirs: Vec::new(),
            qmp_socket: Some(qmp_path.clone()),
            qga_socket: None,
            checkpoints_enabled: false,
            input_style: InputStyle::Deterministic,
        };
        let srv_hub = Arc::clone(&hub);
        let srv_task = tokio::spawn(async move {
            let _ = run_server(cfg, srv_hub, input_tx, None, sd_rx).await;
        });

        let mut connected = false;
        for _ in 0..40 {
            if TcpStream::connect(addr).await.is_ok() {
                connected = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(connected);

        // 1. Connect WS client to GET /api/v1/stream?mode=meta&max_fps=0
        let mut ws = TcpStream::connect(addr).await.unwrap();
        let upgrade = format!(
            "GET /api/v1/stream?mode=meta&max_fps=0 HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Authorization: Bearer vm-stream-tok\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        );
        ws.write_all(upgrade.as_bytes()).await.unwrap();
        let mut leftover = Vec::new();
        let mut hdr_buf = Vec::new();
        let mut tmp_b = [0u8; 512];
        loop {
            let n = ws.read(&mut tmp_b).await.unwrap();
            assert!(n > 0);
            hdr_buf.extend_from_slice(&tmp_b[..n]);
            if let Some(end) = hdr_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                leftover.extend_from_slice(&hdr_buf[end + 4..]);
                let head = String::from_utf8_lossy(&hdr_buf[..end]);
                assert!(head.contains("101 Switching Protocols"), "{head}");
                break;
            }
        }

        // 2. Execute `vm_pause` + `vm_resume` via WS `batch` command and verify both
        //    result AND live pushed `vm_event` frames (`STOP` and `RESUME`)!
        let batch_cmd = json!({
            "type": "batch",
            "id": "vm-b1",
            "actions": [
                {"action": "vm_pause"},
                {"action": "vm_resume", "sync_clock": false}
            ]
        })
        .to_string();
        ws_client_send_masked(&mut ws, 0x1, batch_cmd.as_bytes()).await;

        let mut saw_batch_result = false;
        let mut saw_events: Vec<Value> = Vec::new();

        // Also emit an unrelated event (must be filtered out) + BLOCK_IO_ERROR + SHUTDOWN.
        emit_tx
            .send("{\"event\":\"VSERPORT_CHANGE\",\"data\":{\"id\":\"s0\"}}\n".to_string())
            .await
            .unwrap();
        emit_tx
            .send(
                "{\"event\":\"BLOCK_IO_ERROR\",\"data\":{\"device\":\"disk0\",\"operation\":\"write\"}}\n"
                    .to_string(),
            )
            .await
            .unwrap();
        emit_tx
            .send(
                "{\"event\":\"SHUTDOWN\",\"timestamp\":{\"seconds\":1700000010,\"microseconds\":0},\"data\":{\"guest\":true}}\n"
                    .to_string(),
            )
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            if saw_batch_result
                && saw_events.iter().any(|e| e["event"] == "STOP")
                && saw_events.iter().any(|e| e["event"] == "RESUME")
                && saw_events.iter().any(|e| e["event"] == "BLOCK_IO_ERROR")
                && saw_events.iter().any(|e| e["event"] == "SHUTDOWN")
            {
                break;
            }
            let (opcode, payload) = tokio::time::timeout(
                Duration::from_millis(500),
                ws_client_read_server_frame(&mut ws, &mut leftover),
            )
            .await
            .expect("ws read timed out");
            assert_eq!(opcode, 0x1);
            let msg: Value = serde_json::from_slice(&payload).unwrap();
            match msg["type"].as_str() {
                Some("result") if msg["id"] == "vm-b1" => {
                    assert_eq!(msg["ok"], true, "{msg}");
                    assert_eq!(msg["steps"][0]["action"], "vm_pause");
                    assert_eq!(msg["steps"][0]["data"]["status"], "paused");
                    assert_eq!(msg["steps"][1]["action"], "vm_resume");
                    assert_eq!(msg["steps"][1]["data"]["status"], "running");
                    saw_batch_result = true;
                }
                Some("vm_event") => {
                    assert_ne!(
                        msg["event"], "VSERPORT_CHANGE",
                        "non-allowlisted QMP event must not leak to WS stream"
                    );
                    saw_events.push(msg);
                }
                _ => {}
            }
        }
        assert!(saw_batch_result, "expected batch result");
        let shutdown_ev = saw_events
            .iter()
            .find(|e| e["event"] == "SHUTDOWN")
            .expect("expected SHUTDOWN vm_event");
        assert_eq!(shutdown_ev["data"]["guest"], true);
        assert_eq!(shutdown_ev["timestamp"]["seconds"], 1_700_000_010);

        // 3. Top-level WS `vm_pause` command also works cleanly.
        let top_cmd = json!({"type": "vm_pause", "id": "vm-p1"}).to_string();
        ws_client_send_masked(&mut ws, 0x1, top_cmd.as_bytes()).await;
        let mut saw_top_pause = false;
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline2 && !saw_top_pause {
            let (opcode, payload) = tokio::time::timeout(
                Duration::from_millis(500),
                ws_client_read_server_frame(&mut ws, &mut leftover),
            )
            .await
            .expect("ws read top vm_pause");
            assert_eq!(opcode, 0x1);
            let msg: Value = serde_json::from_slice(&payload).unwrap();
            if msg["type"] == "result" && msg["id"] == "vm-p1" {
                assert_eq!(msg["ok"], true, "{msg}");
                assert_eq!(msg["status"], "paused");
                assert_eq!(msg["running"], false);
                saw_top_pause = true;
            }
        }
        assert!(saw_top_pause);

        let _ = sd_tx.send(true);
        drop(ws);
        let _ = srv_task.await;
        qmp_srv.abort();
        let _ = std::fs::remove_file(&qmp_path);
    }
}
