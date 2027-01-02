#![forbid(unsafe_code)]

//! Pure-Rust, zero-guest-agent visual perception engine for `:9090` desktop
//! automation (`selkies-qemu v1.6.0`).
//!
//! Provides:
//! - `32x32` dirty-tile framebuffer differencing (`diff_bgra_tiles`) for
//!   sub-3 ms change/quiescence detection (`wait-stable`) and incremental OCR.
//! - Dual 128-bit state digests: pixel-exact `screen_hash` (`px128:...`) and
//!   caret/clock-immune semantic `state_hash` (`st128:...`).
//! - Pure-Rust geometric UI-control candidate detection (`detect_ui_candidates`)
//!   with explicit `flags` + `known_flags` bitmasks.
//! - Bounded sub-5 ms coarse-to-fine NCC template matching (`TemplateRegistry`).
//! - Stable opaque element tracking (`epoch`, monotonic `rev`, short IDs) and
//!   compact columnar `ui.1` snapshots/diffs (`0.2-3 KB` typical).
//! - Revision-bound multimodal annotated escalation crops (`render_annotated_crop`)
//!   with neutral labels (`A`, `B`, `C`, ...) for permutation invariance.
//! - Backend-neutral [`OcrBackend`] trait + dirty-tile incremental OCR cache,
//!   plus an opt-in `#[cfg(feature = "automation-ocr")]` `ocrs` + `rten`
//!   backend with fail-closed `SHA256SUMS` verification (zero runtime downloads).

use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::automation::FrameSnapshot;

/// Tile edge length in pixels for dirty-tile tracking and incremental OCR.
pub const TILE_SIZE: u32 = 32;

/// Maximum templates retained in [`TemplateRegistry`] (anti-OOM bound).
pub const MAX_TEMPLATES: usize = 64;

/// Maximum width or height (in pixels) accepted for a registered template.
pub const MAX_TEMPLATE_DIM: u32 = 256;

/// Maximum historical element revisions kept for delta `since=<rev>` diffs.
pub const MAX_REV_HISTORY: usize = 16;

/// Maximum full-resolution BGRA snapshots retained for revision-bound crops.
pub const MAX_CROP_SNAPSHOTS: usize = 3;

/// Maximum UI elements returned when no caller limit is specified.
pub const DEFAULT_UI_LIMIT: usize = 64;

/// Hard ceiling on UI elements tracked in a single frame.
pub const MAX_TRACKED_ELEMENTS: usize = 256;

/// Maximum horizontal edge runs retained during geometric control detection (P1-5).
const MAX_H_RUNS: usize = 4_096;

/// Maximum horizontal-run pair checks during geometric control detection (P1-5).
const MAX_H_PAIR_CHECKS: usize = 65_536;

/// Maximum OCR regions evaluated per frame observation (P1-5).
const MAX_OCR_REGIONS: usize = 32;

/// Maximum aggregate OCR pixels evaluated per frame observation (P1-5).
const MAX_OCR_PIXELS: u64 = 4_194_304;

/// Maximum cached OCR spans retained across frames (P1-5).
const MAX_CACHED_OCR_SPANS: usize = 512;

/// Maximum element IDs accepted in a single annotated crop request (P1-5).
const MAX_CROP_IDS: usize = 64;

/// Maximum model file size accepted by `read_and_verify_model_bytes` (128 MiB).
const MAX_OCR_MODEL_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum pixel comparisons in direct/fallback template matching (P0-3).
const MAX_TEMPLATE_PIXEL_OPS: u64 = 4_000_000;

/// Maximum coarse candidates retained before fine NCC refinement (P0-3 / P2-4).
const MAX_COARSE_CANDIDATES: usize = 64;

/// Element state bitflags (`flags` and `known_flags` in `ui.1`).
pub const FLAG_VISIBLE: u16 = 1 << 0;
pub const FLAG_ENABLED: u16 = 1 << 1;
pub const FLAG_FOCUSED: u16 = 1 << 2;
pub const FLAG_SELECTED: u16 = 1 << 3;
pub const FLAG_CHECKED: u16 = 1 << 4;
pub const FLAG_OCCLUDED: u16 = 1 << 5;
pub const FLAG_SENSITIVE: u16 = 1 << 6;
pub const FLAG_READONLY: u16 = 1 << 7;

/// Axis-aligned pixel rectangle (`[x, y, w, h]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    #[inline]
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.w)
    }

    #[inline]
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.h)
    }

    #[inline]
    pub const fn area(self) -> u64 {
        (self.w as u64).saturating_mul(self.h as u64)
    }

    #[inline]
    pub const fn center(self) -> (u32, u32) {
        (
            self.x.saturating_add(self.w / 2),
            self.y.saturating_add(self.h / 2),
        )
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    #[inline]
    pub const fn to_array(self) -> [u32; 4] {
        [self.x, self.y, self.w, self.h]
    }

    #[inline]
    pub const fn from_array(a: [u32; 4]) -> Self {
        Self {
            x: a[0],
            y: a[1],
            w: a[2],
            h: a[3],
        }
    }

    /// Clamps `self` to `[0..width, 0..height]`, returning `None` if empty.
    pub fn clamp(self, width: u32, height: u32) -> Option<Self> {
        if self.x >= width || self.y >= height || self.is_empty() {
            return None;
        }
        let x2 = self.right().min(width);
        let y2 = self.bottom().min(height);
        if x2 <= self.x || y2 <= self.y {
            return None;
        }
        Some(Self::new(self.x, self.y, x2 - self.x, y2 - self.y))
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    #[inline]
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x1 = self.x.min(other.x);
        let y1 = self.y.min(other.y);
        let x2 = self.right().max(other.right());
        let y2 = self.bottom().max(other.bottom());
        Self::new(x1, y1, x2 - x1, y2 - y1)
    }

    /// Intersection-over-Union in `[0.0, 1.0]`.
    pub fn iou(self, other: Self) -> f32 {
        let ix1 = self.x.max(other.x);
        let iy1 = self.y.max(other.y);
        let ix2 = self.right().min(other.right());
        let iy2 = self.bottom().min(other.bottom());
        if ix2 <= ix1 || iy2 <= iy1 {
            return 0.0;
        }
        let inter = ((ix2 - ix1) as u64).saturating_mul((iy2 - iy1) as u64);
        let union = self
            .area()
            .saturating_add(other.area())
            .saturating_sub(inter);
        if union == 0 {
            0.0
        } else {
            inter as f32 / union as f32
        }
    }

    /// Expands the rectangle by `pad` pixels on all sides, clamped to viewport.
    pub fn expand_clamped(self, pad: u32, width: u32, height: u32) -> Option<Self> {
        let x1 = self.x.saturating_sub(pad);
        let y1 = self.y.saturating_sub(pad);
        let x2 = self.right().saturating_add(pad).min(width);
        let y2 = self.bottom().saturating_add(pad).min(height);
        if x2 <= x1 || y2 <= y1 {
            return None;
        }
        Some(Self::new(x1, y1, x2 - x1, y2 - y1))
    }
}

// ---------------------------------------------------------------------------
// Fast pure-Rust 128-bit digests & FIPS 180-4 SHA-256 (zero extra crates)
// ---------------------------------------------------------------------------

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[derive(Debug, Clone, Copy)]
struct Hash128 {
    h1: u64,
    h2: u64,
}

impl Hash128 {
    const fn new(seed1: u64, seed2: u64) -> Self {
        Self {
            h1: seed1,
            h2: seed2,
        }
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.h1 = self.h1.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(v);
        self.h1 = self.h1.rotate_left(27) ^ self.h2;
        self.h2 = self
            .h2
            .wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
            .wrapping_add(v.rotate_left(13));
        self.h2 = self.h2.rotate_left(31) ^ self.h1;
    }

    fn write_bytes(&mut self, data: &[u8]) {
        let mut i = 0usize;
        let len = data.len();
        while i + 8 <= len {
            let v = u64::from_le_bytes([
                data[i],
                data[i + 1],
                data[i + 2],
                data[i + 3],
                data[i + 4],
                data[i + 5],
                data[i + 6],
                data[i + 7],
            ]);
            self.write_u64(v);
            i += 8;
        }
        if i < len {
            let mut tail = [0u8; 8];
            let rem = len - i;
            tail[..rem].copy_from_slice(&data[i..]);
            self.write_u64(u64::from_le_bytes(tail));
        }
        self.write_u64(len as u64);
    }

    fn finish_hex(self, prefix: &str) -> String {
        let a = mix64(self.h1 ^ self.h2.rotate_left(17));
        let b = mix64(self.h2 ^ self.h1.rotate_left(41));
        format!("{prefix}:{a:016x}{b:016x}")
    }
}

/// Computes a fast 128-bit pixel hash (`"px128:<32 hex>"`) over packed BGRA
/// pixels. Used for exact frame caching and equality checks.
pub fn screen_hash_bgra(width: u32, height: u32, bgra: &[u8]) -> String {
    let mut h = Hash128::new(0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344);
    h.write_u64(((width as u64) << 32) | (height as u64));
    h.write_bytes(bgra);
    h.finish_hex("px128")
}

/// Computes a canonical 128-bit semantic UI digest (`"st128:<32 hex>"`) over
/// tracked UI elements, quantizing boxes to 4 px so blinking carets, clocks,
/// and minor sub-4px layout jitter do not falsely invalidate checkpoints.
pub fn state_hash_elements(epoch: &str, viewport: [u32; 2], elements: &[TrackedElement]) -> String {
    let mut sorted: Vec<&TrackedElement> = elements.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let mut h = Hash128::new(0x6a09_e667_f3bc_c908, 0xbb67_ae85_84ca_a73b);
    h.write_bytes(epoch.as_bytes());
    h.write_u64(((viewport[0] as u64) << 32) | (viewport[1] as u64));
    h.write_u64(sorted.len() as u64);
    for el in sorted {
        h.write_bytes(el.id.as_bytes());
        h.write_bytes(el.role.as_bytes());
        h.write_bytes(el.text.as_bytes());
        // Quantize coordinates to 4 px buckets for stability against tiny jitter.
        let qx = (el.bbox.x / 4) as u64;
        let qy = (el.bbox.y / 4) as u64;
        let qw = (el.bbox.w / 4) as u64;
        let qh = (el.bbox.h / 4) as u64;
        h.write_u64((qx << 48) | (qy << 32) | (qw << 16) | qh);
        h.write_u64(((el.flags as u64) << 16) | (el.known_flags as u64));
    }
    h.finish_hex("st128")
}

/// Streaming pure-Rust FIPS 180-4 SHA-256 hasher (zero heap allocation).
#[derive(Debug, Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    block_len: usize,
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    pub fn new() -> Self {
        Self {
            state: [
                0x6a09_e667,
                0xbb67_ae85,
                0x3c6e_f372,
                0xa54f_f53a,
                0x510e_527f,
                0x9b05_688c,
                0x1f83_d9ab,
                0x5be0_cd19,
            ],
            block: [0u8; 64],
            block_len: 0,
            total_bytes: 0,
        }
    }

    #[inline]
    fn compress_block(state: &mut [u32; 8], chunk: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (slot, word_bytes) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word_bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for (&k_r, &w_r) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_r)
                .wrapping_add(w_r);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.block_len > 0 {
            let need = 64 - self.block_len;
            if data.len() < need {
                self.block[self.block_len..self.block_len + data.len()].copy_from_slice(data);
                self.block_len += data.len();
                return;
            }
            self.block[self.block_len..64].copy_from_slice(&data[..need]);
            let blk = self.block;
            Self::compress_block(&mut self.state, &blk);
            self.block_len = 0;
            data = &data[need..];
        }
        let (chunks, rem) = data.as_chunks::<64>();
        for chunk in chunks {
            Self::compress_block(&mut self.state, chunk);
        }
        if !rem.is_empty() {
            self.block[..rem.len()].copy_from_slice(rem);
            self.block_len = rem.len();
        }
    }

    pub fn finalize_bytes(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.block[self.block_len] = 0x80;
        self.block_len += 1;
        if self.block_len > 56 {
            self.block[self.block_len..64].fill(0);
            let blk = self.block;
            Self::compress_block(&mut self.state, &blk);
            self.block_len = 0;
        }
        self.block[self.block_len..56].fill(0);
        self.block[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let blk = self.block;
        Self::compress_block(&mut self.state, &blk);

        let mut out = [0u8; 32];
        for (chunk, word) in out.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        let bytes = self.finalize_bytes();
        let mut out = String::with_capacity(64);
        for b in bytes {
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }
}

/// Pure-Rust FIPS 180-4 SHA-256 hex digest (used for fail-closed `SHA256SUMS`
/// model weight verification and deterministic framebuffer hashing without
/// adding an extra crate dependency).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

/// Deterministic SHA-256 hex digest over `(width, height, bgra)` with zero
/// intermediate buffer allocation.
pub fn sha256_frame_hex(width: u32, height: u32, bgra: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(&width.to_le_bytes());
    h.update(&height.to_le_bytes());
    h.update(bgra);
    h.finalize_hex()
}

/// Converts packed BGRA8888 into a caller-supplied 8-bit grayscale luma buffer
/// (`Y = (77R + 150G + 29B) >> 8`), reusing `out`'s existing allocation.
pub fn bgra_to_luma_into(
    width: u32,
    height: u32,
    bgra: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "framebuffer dimensions overflow".to_string())?;
    if bgra.len() != expected {
        return Err(format!(
            "BGRA buffer has {} bytes, expected {expected}",
            bgra.len()
        ));
    }
    let count = (width as usize) * (height as usize);
    if out.len() != count {
        out.resize(count, 0);
    }
    // Tight chunked iterator over 4-byte pixels lets LLVM auto-vectorize to AVX2/NEON.
    for (dst, px) in out.iter_mut().zip(bgra.as_chunks::<4>().0) {
        let b = u32::from(px[0]);
        let g = u32::from(px[1]);
        let r = u32::from(px[2]);
        *dst = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
    }
    Ok(())
}

/// Converts packed BGRA8888 to 8-bit grayscale luma (`Y = (77R + 150G + 29B) >> 8`).
pub fn bgra_to_luma(width: u32, height: u32, bgra: &[u8]) -> Result<Vec<u8>, String> {
    let mut luma = Vec::new();
    bgra_to_luma_into(width, height, bgra, &mut luma)?;
    Ok(luma)
}

/// Converts only `roi` from packed BGRA8888 into a tightly packed 8-bit luma plane.
pub fn bgra_region_to_luma(
    width: u32,
    height: u32,
    bgra: &[u8],
    roi: Rect,
) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "framebuffer dimensions overflow".to_string())?;
    if bgra.len() != expected {
        return Err(format!(
            "BGRA buffer has {} bytes, expected {expected}",
            bgra.len()
        ));
    }
    let roi = roi
        .clamp(width, height)
        .ok_or_else(|| "ROI outside framebuffer".to_string())?;
    let count = (roi.w as usize)
        .checked_mul(roi.h as usize)
        .ok_or_else(|| "ROI dimensions overflow".to_string())?;
    let mut luma = vec![0u8; count];
    let stride = (width as usize) * 4;
    let mut dst = 0usize;
    let mut y = roi.y;
    while y < roi.bottom() {
        let mut src = (y as usize) * stride + (roi.x as usize) * 4;
        let row_end = src + (roi.w as usize) * 4;
        while src < row_end {
            let b = bgra[src] as u32;
            let g = bgra[src + 1] as u32;
            let r = bgra[src + 2] as u32;
            luma[dst] = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            src += 4;
            dst += 1;
        }
        y += 1;
    }
    Ok(luma)
}

// ---------------------------------------------------------------------------
// 1. Dirty-Tile Tracker (32x32 grid, <3 ms full 1080p)
// ---------------------------------------------------------------------------

/// Result of comparing two packed-BGRA frames on a `32x32` tile grid.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DirtyTileDiff {
    pub changed_tiles: Vec<Rect>,
    pub dirty_regions: Vec<Rect>,
    pub dirty_bbox: Option<Rect>,
    pub total_tiles: u32,
    pub changed_tile_count: u32,
    pub changed_ratio: f32,
    pub dimension_changed: bool,
}

/// Compares two packed-BGRA frames on a `32x32` tile grid within optional `region`.
///
/// A tile is marked dirty as soon as any pixel within it differs in B, G, or R
/// by more than `channel_tol` (ignoring alpha). Adjacent dirty tiles are also
/// merged into coarse `dirty_regions` for incremental OCR.
#[allow(clippy::too_many_arguments)]
pub fn diff_bgra_tiles(
    prev_w: u32,
    prev_h: u32,
    prev_bgra: &[u8],
    cur_w: u32,
    cur_h: u32,
    cur_bgra: &[u8],
    region: Option<Rect>,
    channel_tol: u8,
) -> DirtyTileDiff {
    let roi = match region {
        Some(r) => match r.clamp(cur_w, cur_h) {
            Some(clamped) => clamped,
            None => {
                return DirtyTileDiff {
                    changed_tiles: Vec::new(),
                    dirty_regions: Vec::new(),
                    dirty_bbox: None,
                    total_tiles: 0,
                    changed_tile_count: 0,
                    changed_ratio: 0.0,
                    dimension_changed: prev_w != cur_w || prev_h != cur_h,
                };
            }
        },
        None => Rect::new(0, 0, cur_w, cur_h),
    };

    if roi.is_empty() {
        return DirtyTileDiff {
            changed_tiles: Vec::new(),
            dirty_regions: Vec::new(),
            dirty_bbox: None,
            total_tiles: 0,
            changed_tile_count: 0,
            changed_ratio: 0.0,
            dimension_changed: prev_w != cur_w || prev_h != cur_h,
        };
    }

    let expected_cur = (cur_w as usize)
        .saturating_mul(cur_h as usize)
        .saturating_mul(4);
    let expected_prev = (prev_w as usize)
        .saturating_mul(prev_h as usize)
        .saturating_mul(4);

    let tiles_x = roi.w.div_ceil(TILE_SIZE);
    let tiles_y = roi.h.div_ceil(TILE_SIZE);
    let total_tiles = tiles_x.saturating_mul(tiles_y);

    if prev_w != cur_w
        || prev_h != cur_h
        || prev_bgra.len() != expected_prev
        || cur_bgra.len() != expected_cur
    {
        return DirtyTileDiff {
            changed_tiles: vec![roi],
            dirty_regions: vec![roi],
            dirty_bbox: Some(roi),
            total_tiles,
            changed_tile_count: total_tiles,
            changed_ratio: 1.0,
            dimension_changed: true,
        };
    }

    let stride = (cur_w as usize) * 4;
    let mut changed_tiles = Vec::new();
    let mut dirty_bbox: Option<Rect> = None;

    let mut ty = 0u32;
    while ty < tiles_y {
        let y0 = roi.y + ty * TILE_SIZE;
        let y1 = (y0 + TILE_SIZE).min(roi.bottom());
        let mut tx = 0u32;
        while tx < tiles_x {
            let x0 = roi.x + tx * TILE_SIZE;
            let x1 = (x0 + TILE_SIZE).min(roi.right());

            let mut dirty = false;
            let mut y = y0;
            'tile: while y < y1 {
                let row_base = (y as usize) * stride;
                let start = row_base + (x0 as usize) * 4;
                let end = row_base + (x1 as usize) * 4;
                let prev_row = &prev_bgra[start..end];
                let cur_row = &cur_bgra[start..end];
                // Fast SIMD `memcmp` skip: byte-identical rows cannot differ in B/G/R
                // for any `channel_tol`.
                if prev_row == cur_row {
                    y += 1;
                    continue;
                }
                if channel_tol == 0 {
                    if prev_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(cur_row.as_chunks::<4>().0)
                        .any(|(p, c)| p[0] != c[0] || p[1] != c[1] || p[2] != c[2])
                    {
                        dirty = true;
                        break 'tile;
                    }
                } else if prev_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(cur_row.as_chunks::<4>().0)
                    .any(|(p, c)| {
                        p[0].abs_diff(c[0]) > channel_tol
                            || p[1].abs_diff(c[1]) > channel_tol
                            || p[2].abs_diff(c[2]) > channel_tol
                    })
                {
                    dirty = true;
                    break 'tile;
                }
                y += 1;
            }

            if dirty {
                let rect = Rect::new(x0, y0, x1 - x0, y1 - y0);
                dirty_bbox = Some(match dirty_bbox {
                    Some(b) => b.union(rect),
                    None => rect,
                });
                changed_tiles.push(rect);
            }
            tx += 1;
        }
        ty += 1;
    }

    let changed_tile_count = changed_tiles.len() as u32;
    let changed_ratio = if total_tiles == 0 {
        0.0
    } else {
        changed_tile_count as f32 / total_tiles as f32
    };
    let dirty_regions = merge_nearby_rects(&changed_tiles, TILE_SIZE, cur_w, cur_h);

    DirtyTileDiff {
        changed_tiles,
        dirty_regions,
        dirty_bbox,
        total_tiles,
        changed_tile_count,
        changed_ratio,
        dimension_changed: false,
    }
}

/// Merges overlapping or nearby rectangles (within `gap` pixels) into a compact
/// list of disjoint bounding boxes for incremental OCR.
pub fn merge_nearby_rects(rects: &[Rect], gap: u32, width: u32, height: u32) -> Vec<Rect> {
    if rects.is_empty() {
        return Vec::new();
    }
    let mut merged: Vec<Rect> = rects.to_vec();
    let mut changed = true;
    while changed && merged.len() > 1 {
        changed = false;
        let mut i = 0usize;
        while i < merged.len() {
            let expanded = merged[i]
                .expand_clamped(gap, width, height)
                .unwrap_or(merged[i]);
            let mut j = i + 1;
            while j < merged.len() {
                if expanded.intersects(merged[j]) {
                    merged[i] = merged[i].union(merged[j]);
                    merged.swap_remove(j);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }
    merged.sort_by_key(|r| (r.y, r.x));
    merged
}

// ---------------------------------------------------------------------------
// 2. Pure-Rust Geometric UI-Control Candidate Detector
// ---------------------------------------------------------------------------

/// A visually detected UI-control candidate before tracking/OCR fusion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeometricCandidate {
    pub role: &'static str,
    pub bbox: Rect,
    /// Calibrated visual detector confidence in `[0..1000]`.
    pub vis_confidence: u16,
    pub flags: u16,
    pub known_flags: u16,
}

/// Fast pure-Rust edge/border rectangular detector over packed BGRA8888 pixels.
///
/// Identifies rectangular UI controls (checkboxes, buttons, text inputs,
/// dialogs) by scanning horizontal contrast runs and verifying matching bottom
/// and vertical borders. Emits explicit `flags` and `known_flags` bitmasks so
/// visually uncertain states (such as disabled/focused) are never fabricated.
pub fn detect_ui_candidates(
    width: u32,
    height: u32,
    bgra: &[u8],
    region: Option<Rect>,
) -> Vec<GeometricCandidate> {
    let Ok(luma) = bgra_to_luma(width, height, bgra) else {
        return Vec::new();
    };
    detect_ui_candidates_luma(width, height, &luma, region)
}

/// Same as [`detect_ui_candidates`], operating directly on an 8-bit luma plane.
pub fn detect_ui_candidates_luma(
    width: u32,
    height: u32,
    luma: &[u8],
    region: Option<Rect>,
) -> Vec<GeometricCandidate> {
    if width < 16 || height < 16 || luma.len() != (width as usize) * (height as usize) {
        return Vec::new();
    }
    let Some(roi) = region
        .unwrap_or_else(|| Rect::new(0, 0, width, height))
        .clamp(width, height)
    else {
        return Vec::new();
    };

    const EDGE_THRESH: u8 = 24;
    const MIN_W: u32 = 14;
    const MAX_W: u32 = 1200;
    const MIN_H: u32 = 14;
    const MAX_H: u32 = 600;

    let w = width as usize;
    let x_start = roi.x.max(1);
    let x_end = roi.right().min(width - 1);
    let y_start = roi.y.max(1);
    let y_end = roi.bottom().min(height - 1);

    if x_end <= x_start + MIN_W || y_end <= y_start + MIN_H {
        return Vec::new();
    }

    // Collect horizontal border segments (strong vertical gradient).
    let mut h_runs: Vec<(u32, u32, u32)> = Vec::new(); // (y, x1, x2)
    let x_start_us = x_start as usize;
    let x_end_us = x_end as usize;
    let span_len = x_end_us - x_start_us;
    let mut y = y_start;
    while y < y_end {
        let row = (y as usize) * w;
        let prev_row = ((y - 1) as usize) * w;
        let cur_slice = &luma[row + x_start_us..row + x_end_us];
        let prev_slice = &luma[prev_row + x_start_us..prev_row + x_end_us];
        let mut idx = 0usize;
        while idx < span_len {
            // Fast 16-byte flat-background skip: LLVM vectorizes `abs_diff >= thresh`
            // across 16 pixels at once, skipping smooth desktop backgrounds in ~1 cycle.
            while idx + 16 <= span_len {
                let mut any_edge = false;
                for k in 0..16 {
                    if cur_slice[idx + k].abs_diff(prev_slice[idx + k]) >= EDGE_THRESH {
                        any_edge = true;
                        break;
                    }
                }
                if !any_edge {
                    idx += 16;
                } else {
                    break;
                }
            }
            if idx >= span_len {
                break;
            }
            if cur_slice[idx].abs_diff(prev_slice[idx]) >= EDGE_THRESH {
                let run_start = idx;
                idx += 1;
                while idx < span_len && cur_slice[idx].abs_diff(prev_slice[idx]) >= EDGE_THRESH {
                    idx += 1;
                }
                let run_w = (idx - run_start) as u32;
                if (MIN_W..=MAX_W).contains(&run_w) {
                    let rx1 = x_start + run_start as u32;
                    let rx2 = x_start + idx as u32;
                    h_runs.push((y, rx1, rx2));
                    if h_runs.len() >= MAX_H_RUNS {
                        break;
                    }
                }
            } else {
                idx += 1;
            }
        }
        if h_runs.len() >= MAX_H_RUNS {
            break;
        }
        y += 1;
    }

    // Pair top and bottom horizontal segments with aligned x spans and verify
    // left/right vertical borders (bounded pair checks for P1-5).
    let mut raw: Vec<GeometricCandidate> = Vec::new();
    let n_runs = h_runs.len();
    let mut pair_checks = 0usize;
    let mut i = 0usize;
    while i < n_runs && raw.len() < MAX_TRACKED_ELEMENTS * 2 && pair_checks < MAX_H_PAIR_CHECKS {
        let (y1, x1, x2) = h_runs[i];
        let bw = x2 - x1;
        let mut j = i + 1;
        while j < n_runs && pair_checks < MAX_H_PAIR_CHECKS {
            pair_checks += 1;
            let (y2, bx1, bx2) = h_runs[j];
            let bh = y2.saturating_sub(y1);
            if bh > MAX_H {
                break;
            }
            if bh >= MIN_H && x1.abs_diff(bx1) <= 3 && x2.abs_diff(bx2) <= 3 {
                let left_x = x1.min(bx1);
                let right_x = x2.max(bx2).min(width - 1);
                if verify_vertical_borders(luma, w, left_x, right_x, y1, y2, EDGE_THRESH) {
                    let rect = Rect::new(left_x, y1, right_x - left_x, bh);
                    let (role, vis) = classify_box(rect, bw, bh);
                    raw.push(GeometricCandidate {
                        role,
                        bbox: rect,
                        vis_confidence: vis,
                        flags: FLAG_VISIBLE,
                        known_flags: FLAG_VISIBLE,
                    });
                    break;
                }
            }
            j += 1;
        }
        i += 1;
    }

    // Deduplicate overlapping detections via NMS (IoU > 0.70).
    raw.sort_by(|a, b| {
        b.vis_confidence
            .cmp(&a.vis_confidence)
            .then_with(|| a.bbox.area().cmp(&b.bbox.area()))
    });
    let mut kept: Vec<GeometricCandidate> = Vec::with_capacity(raw.len().min(MAX_TRACKED_ELEMENTS));
    for cand in raw {
        if kept.len() >= MAX_TRACKED_ELEMENTS {
            break;
        }
        if kept.iter().any(|k| k.bbox.iou(cand.bbox) > 0.70) {
            continue;
        }
        kept.push(cand);
    }
    kept.sort_by_key(|c| (c.bbox.y, c.bbox.x));
    kept
}

fn verify_vertical_borders(
    luma: &[u8],
    stride: usize,
    x_left: u32,
    x_right: u32,
    y1: u32,
    y2: u32,
    thresh: u8,
) -> bool {
    if x_left == 0 || x_right as usize >= stride || y2 <= y1 + 4 {
        return false;
    }
    let span = y2 - y1;
    let step = (span / 12).max(1);
    let mut samples = 0u32;
    let mut hits_left = 0u32;
    let mut hits_right = 0u32;
    let mut y = y1 + 1;
    while y < y2 {
        let row = (y as usize) * stride;
        let xl = x_left as usize;
        let xr = x_right as usize;
        let dl = luma[row + xl].abs_diff(luma[row + xl - 1]);
        let dr = luma[row + xr].abs_diff(luma[row + xr - 1]);
        if dl >= thresh {
            hits_left += 1;
        }
        if dr >= thresh {
            hits_right += 1;
        }
        samples += 1;
        y += step;
    }
    samples > 0 && hits_left * 10 >= samples * 7 && hits_right * 10 >= samples * 7
}

fn classify_box(rect: Rect, bw: u32, bh: u32) -> (&'static str, u16) {
    if bw <= 32 && bh <= 32 && bw.abs_diff(bh) <= 6 {
        ("checkbox", 760)
    } else if bh <= 52 && bw <= 220 {
        ("button", 780)
    } else if bh <= 52 && bw > 220 {
        ("input", 740)
    } else if rect.area() >= 25_000 {
        ("dialog", 700)
    } else {
        ("panel", 650)
    }
}

// ---------------------------------------------------------------------------
// 3. Sub-5 ms Bounded Template Matching (TemplateRegistry + find_template)
// ---------------------------------------------------------------------------

/// A single template match returned by [`TemplateRegistry::find_template`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateMatch {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// Normalized cross-correlation score in `[0..1000]`.
    pub score_milli: u16,
}

#[derive(Debug, Clone)]
struct StoredTemplate {
    width: u32,
    height: u32,
    luma: Vec<u8>,
    mean: f32,
    denom: f32,
    // 4x downsampled coarse representation for fast candidate pruning.
    coarse_w: u32,
    coarse_h: u32,
    coarse_luma: Vec<u8>,
}

#[derive(Debug)]
struct CachedLumaFrame {
    frame_seq: u64,
    width: u32,
    height: u32,
    luma: Vec<u8>,
    coarse_w: u32,
    coarse_h: u32,
    coarse_luma: Vec<u8>,
}

/// Bounded in-memory template store (max [`MAX_TEMPLATES`], max
/// [`MAX_TEMPLATE_DIM`] px per edge) with coarse-to-fine NCC matching and
/// single-frame luma/pyramid caching.
#[derive(Debug, Default)]
pub struct TemplateRegistry {
    order: VecDeque<String>,
    templates: HashMap<String, StoredTemplate>,
    luma_cache: Mutex<Option<CachedLumaFrame>>,
}

impl TemplateRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.templates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.templates.is_empty()
    }

    /// Registers (or replaces) a packed-BGRA template under `id`.
    pub fn register_bgra(
        &mut self,
        id: impl Into<String>,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) -> Result<(), String> {
        let id = id.into();
        if id.is_empty() || id.len() > 128 {
            return Err("template id must be 1..=128 bytes".to_string());
        }
        if width == 0 || height == 0 || width > MAX_TEMPLATE_DIM || height > MAX_TEMPLATE_DIM {
            return Err(format!(
                "template dimensions {width}x{height} exceed 1..={MAX_TEMPLATE_DIM}"
            ));
        }
        let luma = bgra_to_luma(width, height, bgra)?;
        let n = luma.len() as f32;
        let sum: f32 = luma.iter().map(|&v| v as f32).sum();
        let mean = sum / n;
        let var: f32 = luma
            .iter()
            .map(|&v| {
                let d = v as f32 - mean;
                d * d
            })
            .sum();
        let denom = var.sqrt();

        let (coarse_w, coarse_h, coarse_luma) = downsample_luma_4x(width, height, &luma);

        if !self.templates.contains_key(&id) {
            while self.templates.len() >= MAX_TEMPLATES {
                if let Some(evicted) = self.order.pop_front() {
                    self.templates.remove(&evicted);
                } else {
                    break;
                }
            }
            self.order.push_back(id.clone());
        }
        self.templates.insert(
            id,
            StoredTemplate {
                width,
                height,
                luma,
                mean,
                denom,
                coarse_w,
                coarse_h,
                coarse_luma,
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> bool {
        if self.templates.remove(id).is_some() {
            self.order.retain(|k| k != id);
            true
        } else {
            false
        }
    }

    /// Finds matches of `template_id` in packed BGRA framebuffer `bgra` within
    /// optional `region`, returning up to `max_matches` sorted by `score_milli`.
    #[allow(clippy::too_many_arguments)]
    pub fn find_template(
        &self,
        width: u32,
        height: u32,
        bgra: &[u8],
        template_id: &str,
        region: Option<Rect>,
        threshold: f32,
        max_matches: usize,
    ) -> Result<Vec<TemplateMatch>, String> {
        self.find_template_for_frame(
            0,
            width,
            height,
            bgra,
            template_id,
            region,
            threshold,
            max_matches,
        )
    }

    /// Frame-sequence-aware variant of [`Self::find_template`] that reuses a
    /// cached `(luma, coarse_luma)` pyramid across multiple template queries on
    /// the same non-zero `frame_seq` (and crops directly to `region` on uncached
    /// ROI lookups).
    #[allow(clippy::too_many_arguments)]
    pub fn find_template_for_frame(
        &self,
        frame_seq: u64,
        width: u32,
        height: u32,
        bgra: &[u8],
        template_id: &str,
        region: Option<Rect>,
        threshold: f32,
        max_matches: usize,
    ) -> Result<Vec<TemplateMatch>, String> {
        let tmpl = self
            .templates
            .get(template_id)
            .ok_or_else(|| format!("unknown template id '{template_id}'"))?;
        let threshold = threshold.clamp(0.0, 1.0);
        let max_matches = max_matches.clamp(1, 32);

        let Some(roi) = region
            .unwrap_or_else(|| Rect::new(0, 0, width, height))
            .clamp(width, height)
        else {
            return Ok(Vec::new());
        };
        if tmpl.width > roi.w || tmpl.height > roi.h {
            return Ok(Vec::new());
        }

        // Fast path: reuse cached full-frame luma + coarse pyramid when frame_seq matches.
        if frame_seq != 0 {
            let mut cache = self.luma_cache.lock().unwrap_or_else(|e| e.into_inner());
            let hit = cache.as_ref().is_some_and(|c| {
                c.frame_seq == frame_seq && c.width == width && c.height == height
            });
            if !hit {
                let luma = bgra_to_luma(width, height, bgra)?;
                let (coarse_w, coarse_h, coarse_luma) = downsample_luma_4x(width, height, &luma);
                *cache = Some(CachedLumaFrame {
                    frame_seq,
                    width,
                    height,
                    luma,
                    coarse_w,
                    coarse_h,
                    coarse_luma,
                });
            }
            if let Some(c) = cache.as_ref() {
                return Ok(find_template_luma(
                    c.width,
                    c.height,
                    &c.luma,
                    Some((c.coarse_w, c.coarse_h, &c.coarse_luma)),
                    tmpl,
                    Some(roi),
                    threshold,
                    max_matches,
                ));
            }
        }

        // Uncached ROI fast path: convert ONLY the requested ROI to luma.
        if roi.x > 0 || roi.y > 0 || roi.w < width || roi.h < height {
            let roi_luma = bgra_region_to_luma(width, height, bgra, roi)?;
            let mut matches = find_template_luma(
                roi.w,
                roi.h,
                &roi_luma,
                None,
                tmpl,
                None,
                threshold,
                max_matches,
            );
            for m in &mut matches {
                m.x = m.x.saturating_add(roi.x);
                m.y = m.y.saturating_add(roi.y);
            }
            return Ok(matches);
        }

        let luma = bgra_to_luma(width, height, bgra)?;
        Ok(find_template_luma(
            width,
            height,
            &luma,
            None,
            tmpl,
            Some(roi),
            threshold,
            max_matches,
        ))
    }
}

fn downsample_luma_4x(width: u32, height: u32, luma: &[u8]) -> (u32, u32, Vec<u8>) {
    let cw = (width / 4).max(1);
    let ch = (height / 4).max(1);
    let mut out = vec![0u8; (cw as usize) * (ch as usize)];
    let w = width as usize;

    // Fast path for full aligned 4x4 blocks: unrolled sum + `>> 4`.
    if width >= 4 && height >= 4 {
        let mut cy = 0usize;
        while cy < ch as usize {
            let r0 = (cy * 4) * w;
            let r1 = r0 + w;
            let r2 = r1 + w;
            let r3 = r2 + w;
            let out_row = cy * (cw as usize);
            let mut cx = 0usize;
            while cx < cw as usize {
                let x = cx * 4;
                let s = luma[r0 + x] as u32
                    + luma[r0 + x + 1] as u32
                    + luma[r0 + x + 2] as u32
                    + luma[r0 + x + 3] as u32
                    + luma[r1 + x] as u32
                    + luma[r1 + x + 1] as u32
                    + luma[r1 + x + 2] as u32
                    + luma[r1 + x + 3] as u32
                    + luma[r2 + x] as u32
                    + luma[r2 + x + 1] as u32
                    + luma[r2 + x + 2] as u32
                    + luma[r2 + x + 3] as u32
                    + luma[r3 + x] as u32
                    + luma[r3 + x + 1] as u32
                    + luma[r3 + x + 2] as u32
                    + luma[r3 + x + 3] as u32;
                out[out_row + cx] = (s >> 4) as u8;
                cx += 1;
            }
            cy += 1;
        }
        return (cw, ch, out);
    }

    let mut cy = 0u32;
    while cy < ch {
        let y0 = (cy * 4).min(height - 1);
        let y1 = (y0 + 4).min(height);
        let mut cx = 0u32;
        while cx < cw {
            let x0 = (cx * 4).min(width - 1);
            let x1 = (x0 + 4).min(width);
            let mut sum = 0u32;
            let mut cnt = 0u32;
            let mut y = y0;
            while y < y1 {
                let row = (y as usize) * w;
                let mut x = x0;
                while x < x1 {
                    sum += luma[row + x as usize] as u32;
                    cnt += 1;
                    x += 1;
                }
                y += 1;
            }
            out[(cy as usize) * (cw as usize) + (cx as usize)] = (sum / cnt.max(1)) as u8;
            cx += 1;
        }
        cy += 1;
    }
    (cw, ch, out)
}

#[allow(clippy::too_many_arguments)]
fn find_template_luma(
    width: u32,
    height: u32,
    luma: &[u8],
    cached_coarse: Option<(u32, u32, &[u8])>,
    tmpl: &StoredTemplate,
    region: Option<Rect>,
    threshold: f32,
    max_matches: usize,
) -> Vec<TemplateMatch> {
    let Some(roi) = region
        .unwrap_or_else(|| Rect::new(0, 0, width, height))
        .clamp(width, height)
    else {
        return Vec::new();
    };
    if tmpl.width > roi.w || tmpl.height > roi.h {
        return Vec::new();
    }

    let max_x = roi.right() - tmpl.width;
    let max_y = roi.bottom() - tmpl.height;
    let stride = width as usize;

    let use_coarse = tmpl.width >= 8 && tmpl.height >= 8 && (max_x - roi.x) >= 8;

    if use_coarse {
        let owned_coarse;
        let (img_cw, img_ch, img_coarse): (u32, u32, &[u8]) = match cached_coarse {
            Some(c) => c,
            None => {
                owned_coarse = downsample_luma_4x(width, height, luma);
                (owned_coarse.0, owned_coarse.1, &owned_coarse.2)
            }
        };
        let cx_start = roi.x / 4;
        let cy_start = roi.y / 4;
        let cx_end = (max_x / 4).min(img_cw.saturating_sub(tmpl.coarse_w));
        let cy_end = (max_y / 4).min(img_ch.saturating_sub(tmpl.coarse_h));
        let max_sad_per_px = ((1.0 - threshold) * 255.0 * 2.5).max(24.0) as u32;
        let coarse_n = (tmpl.coarse_w * tmpl.coarse_h).max(1);
        let mut sad_cutoff = max_sad_per_px.saturating_mul(coarse_n);

        // Maintain a bounded max-heap of the best MAX_COARSE_CANDIDATES (lowest SAD)
        // so intermediate memory is O(64) instead of O(W*H/16).
        let mut top_heap: BinaryHeap<(u32, u32, u32)> =
            BinaryHeap::with_capacity(MAX_COARSE_CANDIDATES + 1);

        let mut cy = cy_start;
        while cy <= cy_end {
            let mut cx = cx_start;
            while cx <= cx_end {
                let mut sad = 0u32;
                let mut ty = 0u32;
                'coarse: while ty < tmpl.coarse_h {
                    let irow = ((cy + ty) as usize) * (img_cw as usize) + cx as usize;
                    let trow = (ty as usize) * (tmpl.coarse_w as usize);
                    let mut tx = 0u32;
                    while tx < tmpl.coarse_w {
                        sad += img_coarse[irow + tx as usize]
                            .abs_diff(tmpl.coarse_luma[trow + tx as usize])
                            as u32;
                        if sad > sad_cutoff {
                            break 'coarse;
                        }
                        tx += 1;
                    }
                    ty += 1;
                }
                if sad <= sad_cutoff {
                    if top_heap.len() < MAX_COARSE_CANDIDATES {
                        top_heap.push((sad, cx * 4, cy * 4));
                        if top_heap.len() == MAX_COARSE_CANDIDATES
                            && let Some(&(worst_sad, _, _)) = top_heap.peek()
                        {
                            sad_cutoff = sad_cutoff.min(worst_sad);
                        }
                    } else if let Some(&(worst_sad, _, _)) = top_heap.peek()
                        && sad < worst_sad
                    {
                        top_heap.pop();
                        top_heap.push((sad, cx * 4, cy * 4));
                        if let Some(&(new_worst, _, _)) = top_heap.peek() {
                            sad_cutoff = sad_cutoff.min(new_worst);
                        }
                    }
                }
                cx += 1;
            }
            cy += 1;
        }

        let mut scored: Vec<TemplateMatch> = Vec::with_capacity(MAX_COARSE_CANDIDATES * 4);
        let mut visited: HashSet<(u32, u32)> = HashSet::with_capacity(MAX_COARSE_CANDIDATES * 16);
        for (_, cx, cy) in top_heap.into_sorted_vec() {
            let rx0 = cx.saturating_sub(3).max(roi.x);
            let ry0 = cy.saturating_sub(3).max(roi.y);
            let rx1 = cx.saturating_add(3).min(max_x);
            let ry1 = cy.saturating_add(3).min(max_y);

            let mut y = ry0;
            while y <= ry1 {
                let mut x = rx0;
                while x <= rx1 {
                    if visited.insert((x, y)) {
                        let score = ncc_at(luma, stride, x, y, tmpl);
                        if score >= threshold {
                            scored.push(TemplateMatch {
                                x,
                                y,
                                w: tmpl.width,
                                h: tmpl.height,
                                score_milli: (score.clamp(0.0, 1.0) * 1000.0).round() as u16,
                            });
                        }
                    }
                    x += 1;
                }
                y += 1;
            }
        }
        return nms_template_matches(scored, max_matches);
    }

    // Direct streaming fallback for small (<8 px) templates or narrow ROIs (P0-3):
    // Zero 2M-entry candidates Vec, zero HashSet, bounded by MAX_TEMPLATE_PIXEL_OPS.
    let tmpl_pixels = ((tmpl.width as u64) * (tmpl.height as u64)).max(1);
    let max_positions = (MAX_TEMPLATE_PIXEL_OPS / tmpl_pixels).max(1);
    let cap = max_matches.saturating_mul(8).clamp(32, 256);
    let mut scored: Vec<TemplateMatch> = Vec::with_capacity(cap);
    let mut positions_checked = 0u64;

    let mut y = roi.y;
    'direct: while y <= max_y {
        let mut x = roi.x;
        while x <= max_x {
            if positions_checked >= max_positions {
                break 'direct;
            }
            positions_checked += 1;
            let score = ncc_at(luma, stride, x, y, tmpl);
            if score >= threshold {
                let candidate = TemplateMatch {
                    x,
                    y,
                    w: tmpl.width,
                    h: tmpl.height,
                    score_milli: (score.clamp(0.0, 1.0) * 1000.0).round() as u16,
                };
                if scored.len() < cap {
                    scored.push(candidate);
                } else if let Some((min_idx, min_m)) =
                    scored.iter().enumerate().min_by_key(|(_, m)| m.score_milli)
                    && candidate.score_milli > min_m.score_milli
                {
                    scored[min_idx] = candidate;
                }
            }
            x += 1;
        }
        y += 1;
    }

    nms_template_matches(scored, max_matches)
}

fn nms_template_matches(mut scored: Vec<TemplateMatch>, max_matches: usize) -> Vec<TemplateMatch> {
    scored.sort_by_key(|a| std::cmp::Reverse(a.score_milli));
    let mut kept: Vec<TemplateMatch> = Vec::with_capacity(max_matches);
    for m in scored {
        if kept.len() >= max_matches {
            break;
        }
        let mr = Rect::new(m.x, m.y, m.w, m.h);
        if kept
            .iter()
            .any(|k| Rect::new(k.x, k.y, k.w, k.h).iou(mr) > 0.30)
        {
            continue;
        }
        kept.push(m);
    }
    kept
}

fn ncc_at(luma: &[u8], stride: usize, x0: u32, y0: u32, tmpl: &StoredTemplate) -> f32 {
    let tw = tmpl.width as usize;
    let th = tmpl.height as usize;
    let n = (tw * th) as f32;

    // Flat-color template fallback: normalized inverse SAD in one pass.
    if tmpl.denom < 1e-3 {
        let mut sad = 0.0f32;
        let mut y = 0usize;
        while y < th {
            let irow = (y0 as usize + y) * stride + x0 as usize;
            let trow = y * tw;
            let mut x = 0usize;
            while x < tw {
                sad += (luma[irow + x] as f32 - tmpl.luma[trow + x] as f32).abs();
                x += 1;
            }
            y += 1;
        }
        return (1.0 - sad / (n * 255.0)).clamp(0.0, 1.0);
    }

    // Single-pass NCC via identity:
    // sum((I - mean_I)*(T - mean_T)) = sum(I*T) - mean_T * sum(I)
    // sum((I - mean_I)^2)            = sum(I^2) - (sum(I))^2 / N
    let mut sum_i = 0.0f64;
    let mut sum_ii = 0.0f64;
    let mut sum_it = 0.0f64;
    let mut y = 0usize;
    while y < th {
        let irow = (y0 as usize + y) * stride + x0 as usize;
        let trow = y * tw;
        let mut x = 0usize;
        while x < tw {
            let iv = luma[irow + x] as f64;
            let tv = tmpl.luma[trow + x] as f64;
            sum_i += iv;
            sum_ii += iv * iv;
            sum_it += iv * tv;
            x += 1;
        }
        y += 1;
    }
    let nf = n as f64;
    let num = sum_it - (tmpl.mean as f64) * sum_i;
    let var_i = (sum_ii - (sum_i * sum_i) / nf).max(0.0);
    let denom = (tmpl.denom as f64) * var_i.sqrt();
    if denom < 1e-6 {
        0.0
    } else {
        (num / denom).clamp(0.0, 1.0) as f32
    }
}

// ---------------------------------------------------------------------------
// 4. Backend-Neutral OCR Trait + Optional `ocrs` + `rten` Backend
// ---------------------------------------------------------------------------

/// A recognized text span returned by an [`OcrBackend`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OcrSpan {
    pub text: String,
    pub bbox: Rect,
    /// Calibrated OCR confidence in `[0..1000]`.
    pub confidence_milli: u16,
}

/// Backend-neutral OCR interface invoked ONLY on dirty regions (or full frame
/// on initial/resolution-change snapshots).
pub trait OcrBackend: Send + Sync {
    fn name(&self) -> &'static str;

    fn recognize_regions(
        &self,
        width: u32,
        height: u32,
        luma: &[u8],
        regions: &[Rect],
    ) -> Result<Vec<OcrSpan>, String>;
}

/// Reads each required model file ONCE (capped at [`MAX_OCR_MODEL_BYTES`]),
/// verifies it against `SHA256SUMS` (rejecting duplicate or path-traversal
/// entries), and returns the verified byte buffers so callers can load models
/// directly from memory without a second pathname open (P0-12 TOCTOU fix).
pub fn read_and_verify_model_bytes(
    model_dir: &Path,
    required_files: &[&str],
) -> Result<Vec<Vec<u8>>, String> {
    let sums_path = model_dir.join("SHA256SUMS");
    let content = std::fs::read_to_string(&sums_path)
        .map_err(|e| format!("read {}: {e}", sums_path.display()))?;
    let mut expected: HashMap<String, String> = HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(file) = parts.next() else { continue };
        if parts.next().is_some() {
            return Err(format!("malformed SHA256SUMS line for '{file}'"));
        }
        let hash_lower = hash.to_ascii_lowercase();
        if hash_lower.len() != 64 || !hash_lower.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid SHA-256 digest in SHA256SUMS for '{file}'"));
        }
        let clean_name = file.trim_start_matches('*').trim_start_matches("./");
        if clean_name.is_empty()
            || clean_name.contains('/')
            || clean_name.contains('\\')
            || clean_name.contains("..")
            || clean_name.starts_with('.')
        {
            return Err(format!("disallowed path in SHA256SUMS: '{file}'"));
        }
        if expected
            .insert(clean_name.to_string(), hash_lower)
            .is_some()
        {
            return Err(format!("duplicate SHA256SUMS entry for '{clean_name}'"));
        }
    }

    let mut verified_buffers = Vec::with_capacity(required_files.len());
    for &file in required_files {
        if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
            return Err(format!("disallowed model filename '{file}'"));
        }
        let want = expected
            .get(file)
            .ok_or_else(|| format!("SHA256SUMS missing entry for '{file}'"))?;
        let full = model_dir.join(file);
        let meta = std::fs::symlink_metadata(&full)
            .map_err(|e| format!("stat model {}: {e}", full.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("model {} is not a regular file", full.display()));
        }
        if meta.len() > MAX_OCR_MODEL_BYTES {
            return Err(format!(
                "model {} exceeds {} byte limit",
                full.display(),
                MAX_OCR_MODEL_BYTES
            ));
        }
        let bytes =
            std::fs::read(&full).map_err(|e| format!("read model {}: {e}", full.display()))?;
        let got = sha256_hex(&bytes);
        if &got != want {
            return Err(format!(
                "SHA-256 mismatch for '{file}': expected {want}, got {got}"
            ));
        }
        verified_buffers.push(bytes);
    }
    Ok(verified_buffers)
}

/// Verifies `SHA256SUMS` inside `model_dir` for every file in `required_files`,
/// failing closed on any missing, duplicate, traversal, or corrupted file.
pub fn verify_model_checksums(model_dir: &Path, required_files: &[&str]) -> Result<(), String> {
    read_and_verify_model_bytes(model_dir, required_files).map(|_| ())
}

/// Opt-in pure-Rust `ocrs` + `rten` OCR backend (zero C++ FFI, lazy-loaded
/// from `AUTOMATION_OCR_MODEL_DIR` with fail-closed single-read `SHA256SUMS`
/// verification).
#[cfg(feature = "automation-ocr")]
pub mod ocrs_backend {
    use super::{OcrBackend, OcrSpan, Rect, read_and_verify_model_bytes};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    const DET_RTEN: &str = "text-detection.rten";
    const REC_RTEN: &str = "text-recognition.rten";
    const DET_ONNX: &str = "text-detection.onnx";
    const REC_ONNX: &str = "text-recognition.onnx";

    pub struct OcrsBackend {
        model_dir: PathBuf,
        engine: OnceLock<Result<ocrs::OcrEngine, String>>,
    }

    impl OcrsBackend {
        pub fn new(model_dir: impl AsRef<Path>) -> Self {
            Self {
                model_dir: model_dir.as_ref().to_path_buf(),
                engine: OnceLock::new(),
            }
        }

        fn select_model_pair(&self) -> Result<(&'static str, &'static str), String> {
            if self.model_dir.join(DET_ONNX).exists() && self.model_dir.join(REC_ONNX).exists() {
                Ok((DET_ONNX, REC_ONNX))
            } else if self.model_dir.join(DET_RTEN).exists()
                && self.model_dir.join(REC_RTEN).exists()
            {
                Ok((DET_RTEN, REC_RTEN))
            } else {
                Err(format!(
                    "no OCR model pair (.onnx or .rten) found in {}",
                    self.model_dir.display()
                ))
            }
        }

        fn get_or_init(&self) -> Result<&ocrs::OcrEngine, String> {
            let res = self.engine.get_or_init(|| {
                let (det_file, rec_file) = self.select_model_pair()?;
                let mut verified =
                    read_and_verify_model_bytes(&self.model_dir, &[det_file, rec_file])?;
                let rec_bytes = verified
                    .pop()
                    .ok_or_else(|| "missing rec model".to_string())?;
                let det_bytes = verified
                    .pop()
                    .ok_or_else(|| "missing det model".to_string())?;
                let det =
                    rten::Model::load(det_bytes).map_err(|e| format!("load {det_file}: {e}"))?;
                let rec =
                    rten::Model::load(rec_bytes).map_err(|e| format!("load {rec_file}: {e}"))?;
                ocrs::OcrEngine::new(ocrs::OcrEngineParams {
                    detection_model: Some(det),
                    recognition_model: Some(rec),
                    ..Default::default()
                })
                .map_err(|e| format!("init ocrs engine: {e}"))
            });
            res.as_ref().map_err(Clone::clone)
        }
    }

    impl OcrBackend for OcrsBackend {
        fn name(&self) -> &'static str {
            "ocrs-rten"
        }

        fn recognize_regions(
            &self,
            width: u32,
            height: u32,
            luma: &[u8],
            regions: &[Rect],
        ) -> Result<Vec<OcrSpan>, String> {
            use ocrs::TextItem as _;

            let engine = self.get_or_init()?;
            let mut spans = Vec::new();
            let stride = width as usize;

            for &region in regions {
                let Some(roi) = region.clamp(width, height) else {
                    continue;
                };
                // Extract tight 1-channel grayscale crop for ocrs::ImageSource::from_bytes.
                let mut gray = Vec::with_capacity((roi.w as usize) * (roi.h as usize));
                let mut y = roi.y;
                while y < roi.bottom() {
                    let row = (y as usize) * stride;
                    let mut x = roi.x;
                    while x < roi.right() {
                        gray.push(luma[row + x as usize]);
                        x += 1;
                    }
                    y += 1;
                }
                let src = ocrs::ImageSource::from_bytes(&gray, (roi.w, roi.h))
                    .map_err(|e| format!("ocrs ImageSource: {e}"))?;
                let input = engine
                    .prepare_input(src)
                    .map_err(|e| format!("ocrs prepare_input: {e}"))?;
                let word_rects = engine
                    .detect_words(&input)
                    .map_err(|e| format!("ocrs detect_words: {e}"))?;
                let line_rects = engine.find_text_lines(&input, &word_rects);
                let line_texts = engine
                    .recognize_text(&input, &line_rects)
                    .map_err(|e| format!("ocrs recognize_text: {e}"))?;

                for line in line_texts.into_iter().flatten() {
                    let text = line.to_string();
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let br = line.bounding_rect();
                    let lx = roi.x.saturating_add(br.left().max(0) as u32);
                    let ly = roi.y.saturating_add(br.top().max(0) as u32);
                    let lw = br.width().max(1) as u32;
                    let lh = br.height().max(1) as u32;
                    if let Some(bbox) = Rect::new(lx, ly, lw, lh).clamp(width, height) {
                        spans.push(OcrSpan {
                            text: trimmed.to_string(),
                            bbox,
                            confidence_milli: 850,
                        });
                    }
                }
            }
            Ok(spans)
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Stable Opaque Element Tracker + Compact Columnar `ui.1` Schema
// ---------------------------------------------------------------------------

/// A tracked UI element with a session-stable opaque ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedElement {
    pub id: String,
    pub role: String,
    pub text: String,
    pub bbox: Rect,
    pub flags: u16,
    pub known_flags: u16,
    /// Calibrated OCR text confidence `[0..1000]`, or `None` if no OCR text.
    pub ocr: Option<u16>,
    /// Calibrated visual/role detector confidence `[0..1000]`.
    pub vis: Option<u16>,
    /// Calibrated cross-frame identity tracking confidence `[0..1000]`.
    pub track: Option<u16>,
    pub parent: Option<String>,
}

/// Lightweight checkpoint descriptor for `NEEDS_DECISION` / atomic `RESUME`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerceptionCheckpoint {
    pub epoch: String,
    pub rev: u64,
    pub frame_seq: u64,
    pub viewport: [u32; 2],
    pub screen_hash: String,
    pub state_hash: String,
}

/// Text matching policy for element lookup (`click_text`, `wait_text`, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TextMatchMode {
    Exact,
    #[default]
    Contains,
    CaseInsensitiveExact,
    CaseInsensitiveContains,
}

/// Scope filter for `GET /api/v1/ui-tree`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UiScope {
    #[default]
    Active,
    Full,
}

/// Compact columnar row in `ui.1`:
/// `[id, role, text, [x,y,w,h], flags, known_flags, ocr, vis, track, parent]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiRow(
    pub String,
    pub String,
    pub String,
    pub [u32; 4],
    pub u16,
    pub u16,
    pub Option<u16>,
    pub Option<u16>,
    pub Option<u16>,
    pub Option<String>,
);

impl From<&TrackedElement> for UiRow {
    fn from(el: &TrackedElement) -> Self {
        Self(
            el.id.clone(),
            el.role.clone(),
            el.text.clone(),
            el.bbox.to_array(),
            el.flags,
            el.known_flags,
            el.ocr,
            el.vis,
            el.track,
            el.parent.clone(),
        )
    }
}

/// Compact columnar `ui.1` snapshot or delta response (`0.2-3 KB` typical).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UiTreeResponse {
    pub schema: &'static str,
    pub epoch: String,
    pub rev: u64,
    pub base_rev: Option<u64>,
    pub frame_seq: u64,
    pub screen_hash: String,
    pub state_hash: String,
    pub viewport: [u32; 2],
    pub cols: &'static [&'static str],
    pub upsert: Vec<UiRow>,
    pub remove: Vec<String>,
    pub truncated: bool,
}

pub const UI_V1_COLS: &[&str] = &[
    "id",
    "role",
    "text",
    "box",
    "flags",
    "known_flags",
    "ocr",
    "vis",
    "track",
    "parent",
];

#[derive(Debug, Clone)]
struct RevisionRecord {
    rev: u64,
    frame_seq: u64,
    screen_hash: String,
    state_hash: String,
    elements: Vec<TrackedElement>,
}

#[derive(Debug, Clone)]
struct RetainedSnapshot {
    epoch: String,
    rev: u64,
    width: u32,
    height: u32,
    bgra: Arc<[u8]>,
    elements: Vec<TrackedElement>,
}

/// Stateful per-console visual perception engine.
pub struct PerceptionEngine {
    epoch_num: u64,
    rev: u64,
    next_id_num: u64,
    viewport: [u32; 2],
    last_frame_seq: u64,
    last_bgra: Option<Arc<[u8]>>,
    luma_scratch: Vec<u8>,
    cached_ocr: Vec<OcrSpan>,
    elements: Vec<TrackedElement>,
    rev_history: VecDeque<RevisionRecord>,
    crop_snapshots: VecDeque<RetainedSnapshot>,
    ocr_backend: Option<Arc<dyn OcrBackend>>,
    ocr_invocations: u64,
    dirty_ocr_invocations: u64,
}

impl Default for PerceptionEngine {
    fn default() -> Self {
        Self::new(None)
    }
}

impl PerceptionEngine {
    pub fn new(ocr_backend: Option<Arc<dyn OcrBackend>>) -> Self {
        Self {
            epoch_num: 1,
            rev: 0,
            next_id_num: 1,
            viewport: [0, 0],
            last_frame_seq: 0,
            last_bgra: None,
            luma_scratch: Vec::new(),
            cached_ocr: Vec::new(),
            elements: Vec::new(),
            rev_history: VecDeque::with_capacity(MAX_REV_HISTORY),
            crop_snapshots: VecDeque::with_capacity(MAX_CROP_SNAPSHOTS),
            ocr_backend,
            ocr_invocations: 0,
            dirty_ocr_invocations: 0,
        }
    }

    /// Returns `true` when the engine has already observed `(frame_seq, width, height)`
    /// so callers can short-circuit `spawn_blocking` and serve `build_ui_tree` directly.
    pub fn is_current(&self, frame_seq: u64, width: u32, height: u32) -> bool {
        self.rev > 0
            && self.last_frame_seq == frame_seq
            && self.viewport == [width, height]
            && !self.rev_history.is_empty()
    }

    pub fn epoch(&self) -> String {
        format!("e{}", self.epoch_num)
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn ocr_backend_name(&self) -> Option<&'static str> {
        self.ocr_backend.as_deref().map(OcrBackend::name)
    }

    pub fn ocr_stats(&self) -> (u64, u64) {
        (self.ocr_invocations, self.dirty_ocr_invocations)
    }

    /// Zero-copy wrapper around [`Self::observe`] taking a [`FrameSnapshot`],
    /// retaining `Arc::clone(&snap.pixels)` without duplicating the 8.3 MB BGRA buffer.
    pub fn observe_snapshot(
        &mut self,
        snap: &FrameSnapshot,
    ) -> Result<PerceptionCheckpoint, String> {
        self.observe_inner(
            snap.width,
            snap.height,
            &snap.pixels,
            Some(&snap.pixels),
            snap.frame_seq,
        )
    }

    /// Observes a packed-BGRA framebuffer snapshot, updating dirty tiles,
    /// incremental OCR cache, geometric candidates, stable opaque element IDs,
    /// and dual state digests.
    pub fn observe(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        frame_seq: u64,
    ) -> Result<PerceptionCheckpoint, String> {
        self.observe_inner(width, height, bgra, None, frame_seq)
    }

    fn observe_inner(
        &mut self,
        width: u32,
        height: u32,
        bgra: &[u8],
        owned_arc: Option<&Arc<[u8]>>,
        frame_seq: u64,
    ) -> Result<PerceptionCheckpoint, String> {
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
            .ok_or_else(|| "framebuffer dimensions overflow".to_string())?;
        if bgra.len() != expected {
            return Err(format!(
                "BGRA buffer has {} bytes, expected {expected}",
                bgra.len()
            ));
        }

        // Fast path: identical frame_seq and dimensions -> reuse latest checkpoint.
        if self.rev > 0
            && self.last_frame_seq == frame_seq
            && self.viewport == [width, height]
            && let Some(last) = self.rev_history.back()
        {
            return Ok(PerceptionCheckpoint {
                epoch: self.epoch(),
                rev: last.rev,
                frame_seq: last.frame_seq,
                viewport: self.viewport,
                screen_hash: last.screen_hash.clone(),
                state_hash: last.state_hash.clone(),
            });
        }

        let dim_changed = self.viewport != [width, height];
        if dim_changed && self.rev > 0 {
            self.epoch_num += 1;
            self.rev = 0;
            self.elements.clear();
            self.cached_ocr.clear();
            self.rev_history.clear();
        }

        let diff = match self.last_bgra.as_deref() {
            None => DirtyTileDiff {
                changed_tiles: vec![Rect::new(0, 0, width, height)],
                dirty_regions: vec![Rect::new(0, 0, width, height)],
                dirty_bbox: Some(Rect::new(0, 0, width, height)),
                total_tiles: width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE),
                changed_tile_count: width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE),
                changed_ratio: 1.0,
                dimension_changed: true,
            },
            Some(_) if dim_changed => DirtyTileDiff {
                changed_tiles: vec![Rect::new(0, 0, width, height)],
                dirty_regions: vec![Rect::new(0, 0, width, height)],
                dirty_bbox: Some(Rect::new(0, 0, width, height)),
                total_tiles: width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE),
                changed_tile_count: width.div_ceil(TILE_SIZE) * height.div_ceil(TILE_SIZE),
                changed_ratio: 1.0,
                dimension_changed: true,
            },
            Some(prev_bgra) => diff_bgra_tiles(
                self.viewport[0],
                self.viewport[1],
                prev_bgra,
                width,
                height,
                bgra,
                None,
                4,
            ),
        };

        // If pixels are unchanged on an existing revision, skip perception work.
        if !dim_changed && self.rev > 0 && diff.changed_tile_count == 0 {
            self.last_frame_seq = frame_seq;
            if let Some(last) = self.rev_history.back() {
                return Ok(PerceptionCheckpoint {
                    epoch: self.epoch(),
                    rev: last.rev,
                    frame_seq,
                    viewport: self.viewport,
                    screen_hash: last.screen_hash.clone(),
                    state_hash: last.state_hash.clone(),
                });
            }
        }

        bgra_to_luma_into(width, height, bgra, &mut self.luma_scratch)?;

        // Update incremental dirty-tile OCR cache if a backend is configured.
        if let Some(backend) = self.ocr_backend.as_ref() {
            let full_rescan = dim_changed || self.rev == 0 || diff.changed_ratio >= 0.35;
            let ocr_regions: Vec<Rect> = if full_rescan {
                self.cached_ocr.clear();
                vec![Rect::new(0, 0, width, height)]
            } else {
                // Invalidate only cached OCR spans intersecting dirty regions.
                let padded: Vec<Rect> = diff
                    .dirty_regions
                    .iter()
                    .filter_map(|r| r.expand_clamped(8, width, height))
                    .collect();
                self.cached_ocr
                    .retain(|span| !padded.iter().any(|dr| dr.intersects(span.bbox)));
                padded
            };
            let mut bounded_regions = Vec::new();
            let mut total_pixels = 0u64;
            for r in ocr_regions.into_iter().take(MAX_OCR_REGIONS) {
                let area = r.area();
                if total_pixels.saturating_add(area) > MAX_OCR_PIXELS {
                    break;
                }
                total_pixels = total_pixels.saturating_add(area);
                bounded_regions.push(r);
            }
            if !bounded_regions.is_empty() {
                self.ocr_invocations += 1;
                if !full_rescan {
                    self.dirty_ocr_invocations += 1;
                }
                if let Ok(new_spans) =
                    backend.recognize_regions(width, height, &self.luma_scratch, &bounded_regions)
                {
                    let room = MAX_CACHED_OCR_SPANS.saturating_sub(self.cached_ocr.len());
                    self.cached_ocr.extend(new_spans.into_iter().take(room));
                }
            }
        }

        // Detect geometric controls & fuse with cached OCR text spans.
        let geo = detect_ui_candidates_luma(width, height, &self.luma_scratch, None);
        let fused = fuse_geometry_and_ocr(&geo, &self.cached_ocr);

        // Associate with prior tracked elements to preserve stable opaque IDs.
        let next_elements = self.reconcile_elements(fused);

        let shared_bgra: Arc<[u8]> = match owned_arc {
            Some(arc) => Arc::clone(arc),
            None => Arc::from(bgra),
        };
        self.viewport = [width, height];
        self.last_frame_seq = frame_seq;
        self.last_bgra = Some(Arc::clone(&shared_bgra));
        self.rev += 1;
        self.elements = next_elements;

        let epoch = self.epoch();
        let screen_hash = screen_hash_bgra(width, height, bgra);
        let state_hash = state_hash_elements(&epoch, self.viewport, &self.elements);

        let rec = RevisionRecord {
            rev: self.rev,
            frame_seq,
            screen_hash: screen_hash.clone(),
            state_hash: state_hash.clone(),
            elements: self.elements.clone(),
        };
        if self.rev_history.len() >= MAX_REV_HISTORY {
            self.rev_history.pop_front();
        }
        self.rev_history.push_back(rec);

        if self.crop_snapshots.len() >= MAX_CROP_SNAPSHOTS {
            self.crop_snapshots.pop_front();
        }
        self.crop_snapshots.push_back(RetainedSnapshot {
            epoch: epoch.clone(),
            rev: self.rev,
            width,
            height,
            bgra: shared_bgra,
            elements: self.elements.clone(),
        });

        Ok(PerceptionCheckpoint {
            epoch,
            rev: self.rev,
            frame_seq,
            viewport: self.viewport,
            screen_hash,
            state_hash,
        })
    }

    fn alloc_id(&mut self) -> String {
        const ALPHABET: &[u8; 32] = b"23456789abcdefghjkmnpqrstuvwxyz_";
        let mut n = self.next_id_num;
        self.next_id_num = self.next_id_num.wrapping_add(1);
        // Scramble sequentially so opaque IDs carry zero positional ordering bias.
        n = mix64(n ^ 0x517c_c1b7_2722_0a95);
        let c0 = ALPHABET[(n & 31) as usize] as char;
        let c1 = ALPHABET[((n >> 5) & 31) as usize] as char;
        let c2 = ALPHABET[((n >> 10) & 31) as usize] as char;
        let c3 = ALPHABET[((n >> 15) & 31) as usize] as char;
        format!("{c0}{c1}{c2}{c3}")
    }

    fn reconcile_elements(&mut self, incoming: Vec<FusedElement>) -> Vec<TrackedElement> {
        let mut used_prev = vec![false; self.elements.len()];
        let mut out = Vec::with_capacity(incoming.len().min(MAX_TRACKED_ELEMENTS));

        for cand in incoming.into_iter().take(MAX_TRACKED_ELEMENTS) {
            let mut best_idx: Option<usize> = None;
            let mut best_score = 0.0f32;
            let mut second_score = 0.0f32;

            for (idx, prev) in self.elements.iter().enumerate() {
                if used_prev[idx] || prev.role != cand.role {
                    continue;
                }
                let iou = prev.bbox.iou(cand.bbox);
                let (pcx, pcy) = prev.bbox.center();
                let (ccx, ccy) = cand.bbox.center();
                let dist = (((pcx as f32 - ccx as f32).powi(2)
                    + (pcy as f32 - ccy as f32).powi(2))
                .sqrt())
                .min(200.0);
                let prox = (1.0 - dist / 64.0).max(0.0);
                let text_sim = text_similarity(&prev.text, &cand.text);
                let score = 0.45 * iou + 0.25 * prox + 0.30 * text_sim;
                if score > best_score {
                    second_score = best_score;
                    best_score = score;
                    best_idx = Some(idx);
                } else if score > second_score {
                    second_score = score;
                }
            }

            // Reject ambiguous reassociation (two prior elements nearly tied).
            let unambiguous = best_score >= 0.45 && (best_score - second_score) >= 0.12;
            let (id, track) = if let (true, Some(idx)) = (unambiguous, best_idx) {
                used_prev[idx] = true;
                let conf = ((best_score.clamp(0.0, 1.0) * 1000.0).round() as u16).min(999);
                (self.elements[idx].id.clone(), Some(conf))
            } else {
                (self.alloc_id(), Some(1000))
            };

            out.push(TrackedElement {
                id,
                role: cand.role,
                text: cand.text,
                bbox: cand.bbox,
                flags: cand.flags,
                known_flags: cand.known_flags,
                ocr: cand.ocr,
                vis: cand.vis,
                track,
                parent: None,
            });
        }

        out
    }

    /// Returns the latest checkpoint if at least one frame has been observed.
    pub fn current_checkpoint(&self) -> Option<PerceptionCheckpoint> {
        let last = self.rev_history.back()?;
        Some(PerceptionCheckpoint {
            epoch: self.epoch(),
            rev: last.rev,
            frame_seq: last.frame_seq,
            viewport: self.viewport,
            screen_hash: last.screen_hash.clone(),
            state_hash: last.state_hash.clone(),
        })
    }

    /// Looks up a tracked element by its stable opaque ID.
    pub fn find_by_id(&self, id: &str) -> Option<TrackedElement> {
        self.elements.iter().find(|e| e.id == id).cloned()
    }

    /// Finds tracked elements whose text matches `query` under `mode` and
    /// optional `min_confidence` (checked against `ocr` or `vis`).
    pub fn find_by_text(
        &self,
        query: &str,
        mode: TextMatchMode,
        min_confidence: Option<u16>,
    ) -> Vec<TrackedElement> {
        let q_lower = query.to_ascii_lowercase();
        self.elements
            .iter()
            .filter(|el| {
                if el.text.is_empty() {
                    return false;
                }
                if let Some(min_c) = min_confidence {
                    let eff = el.ocr.or(el.vis).unwrap_or(0);
                    if eff < min_c {
                        return false;
                    }
                }
                match mode {
                    TextMatchMode::Exact => el.text == query,
                    TextMatchMode::Contains => el.text.contains(query),
                    TextMatchMode::CaseInsensitiveExact => el.text.to_ascii_lowercase() == q_lower,
                    TextMatchMode::CaseInsensitiveContains => {
                        el.text.to_ascii_lowercase().contains(&q_lower)
                    }
                }
            })
            .cloned()
            .collect()
    }

    /// Builds a compact columnar `ui.1` snapshot or delta diff since `since_rev`.
    pub fn build_ui_tree(
        &self,
        since_rev: Option<u64>,
        scope: UiScope,
        limit: usize,
    ) -> Option<UiTreeResponse> {
        let cur = self.rev_history.back()?;
        let limit = limit.clamp(1, MAX_TRACKED_ELEMENTS);

        let filter_scope = |el: &TrackedElement| -> bool {
            match scope {
                UiScope::Full => true,
                UiScope::Active => {
                    el.role != "panel" || !el.text.is_empty() || el.bbox.area() < 150_000
                }
            }
        };

        // Fast path: unchanged revision delta -> zero allocations, zero HashMap/HashSet work.
        if since_rev == Some(cur.rev) {
            return Some(UiTreeResponse {
                schema: "ui.1",
                epoch: self.epoch(),
                rev: cur.rev,
                base_rev: Some(cur.rev),
                frame_seq: cur.frame_seq,
                screen_hash: cur.screen_hash.clone(),
                state_hash: cur.state_hash.clone(),
                viewport: self.viewport,
                cols: UI_V1_COLS,
                upsert: Vec::new(),
                remove: Vec::new(),
                truncated: false,
            });
        }

        let cur_filtered: Vec<&TrackedElement> =
            cur.elements.iter().filter(|e| filter_scope(e)).collect();

        // Check if `since_rev` is retained in the current epoch's history.
        let prev_record = since_rev.and_then(|sr| self.rev_history.iter().find(|r| r.rev == sr));

        let (base_rev, mut upsert, remove) = if let Some(prev) = prev_record {
            let prev_map: HashMap<&str, &TrackedElement> = prev
                .elements
                .iter()
                .filter(|e| filter_scope(e))
                .map(|e| (e.id.as_str(), e))
                .collect();
            let cur_ids: HashSet<&str> = cur_filtered.iter().map(|e| e.id.as_str()).collect();

            let mut upserts = Vec::new();
            for &el in &cur_filtered {
                let changed = match prev_map.get(el.id.as_str()) {
                    None => true,
                    Some(old) => {
                        old.role != el.role
                            || old.text != el.text
                            || old.bbox != el.bbox
                            || old.flags != el.flags
                            || old.known_flags != el.known_flags
                    }
                };
                if changed {
                    upserts.push(UiRow::from(el));
                }
            }
            let mut removes: Vec<String> = prev_map
                .keys()
                .filter(|id| !cur_ids.contains(*id))
                .map(|id| (*id).to_string())
                .collect();
            removes.sort();
            (Some(prev.rev), upserts, removes)
        } else {
            let upserts: Vec<UiRow> = cur_filtered.iter().map(|&el| UiRow::from(el)).collect();
            (None, upserts, Vec::new())
        };

        let truncated = upsert.len() > limit;
        if truncated {
            upsert.truncate(limit);
        }

        Some(UiTreeResponse {
            schema: "ui.1",
            epoch: self.epoch(),
            rev: cur.rev,
            base_rev,
            frame_seq: cur.frame_seq,
            screen_hash: cur.screen_hash.clone(),
            state_hash: cur.state_hash.clone(),
            viewport: self.viewport,
            cols: UI_V1_COLS,
            upsert,
            remove,
            truncated,
        })
    }

    /// Renders a revision-bound annotated escalation crop (`RGB24`) for `ids`.
    ///
    /// Strictly validates `(epoch, rev)` against retained snapshots (rejecting
    /// stale or evicted revisions rather than silently serving a newer frame).
    /// When `neutral_labels` is `true`, draws neutral labels (`A`, `B`, `C`, ...)
    /// and returns `label_map: Vec<(label, element_id)>` for permutation-invariant
    /// multimodal escalation.
    #[allow(clippy::too_many_arguments)]
    pub fn render_annotated_crop(
        &self,
        epoch: &str,
        rev: u64,
        ids: &[String],
        pad: u32,
        max_edge: u32,
        annotate: bool,
        neutral_labels: bool,
    ) -> Result<AnnotatedCrop, String> {
        let snap = self
            .crop_snapshots
            .iter()
            .find(|s| s.epoch == epoch && s.rev == rev)
            .ok_or_else(|| format!("revision ({epoch}, {rev}) is unavailable or evicted"))?;

        if ids.len() > MAX_CROP_IDS {
            return Err(format!("requested crop ids exceed limit ({MAX_CROP_IDS})"));
        }

        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(ids.len());
        let mut selected: Vec<&TrackedElement> = Vec::new();
        for id in ids {
            if !seen_ids.insert(id.as_str()) {
                continue;
            }
            if let Some(el) = snap.elements.iter().find(|e| e.id == *id) {
                selected.push(el);
            }
        }
        if !ids.is_empty() && selected.is_empty() {
            return Err("none of the requested element ids exist in this revision".to_string());
        }

        let crop_rect = if selected.is_empty() {
            Rect::new(0, 0, snap.width, snap.height)
        } else {
            let mut u = selected[0].bbox;
            for el in &selected[1..] {
                u = u.union(el.bbox);
            }
            u.expand_clamped(pad.min(256), snap.width, snap.height)
                .ok_or_else(|| "computed crop rectangle is empty".to_string())?
        };

        // Determine integer downscale factor if crop exceeds max_edge.
        let max_edge = max_edge.clamp(64, 4096);
        let longest = crop_rect.w.max(crop_rect.h);
        let scale = if longest > max_edge {
            longest.div_ceil(max_edge)
        } else {
            1
        };
        let out_w = crop_rect.w.div_ceil(scale);
        let out_h = crop_rect.h.div_ceil(scale);

        let rgb_len = (out_w as usize)
            .checked_mul(out_h as usize)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| "crop RGB allocation overflow".to_string())?;
        let mut rgb = vec![0u8; rgb_len];
        let src_stride = (snap.width as usize) * 4;
        let mut dy = 0u32;
        while dy < out_h {
            let sy = (crop_rect.y + dy * scale).min(snap.height - 1);
            let srow = (sy as usize) * src_stride;
            let drow = (dy as usize) * (out_w as usize) * 3;
            let mut dx = 0u32;
            while dx < out_w {
                let sx = (crop_rect.x + dx * scale).min(snap.width - 1);
                let si = srow + (sx as usize) * 4;
                let di = drow + (dx as usize) * 3;
                rgb[di] = snap.bgra[si + 2];
                rgb[di + 1] = snap.bgra[si + 1];
                rgb[di + 2] = snap.bgra[si];
                dx += 1;
            }
            dy += 1;
        }

        let mut label_map = Vec::with_capacity(selected.len());
        if annotate {
            for (idx, el) in selected.iter().enumerate() {
                let label = if neutral_labels {
                    neutral_label_for_index(idx)
                } else {
                    el.id.clone()
                };
                label_map.push((label.clone(), el.id.clone()));

                let bx = el.bbox.x.saturating_sub(crop_rect.x) / scale;
                let by = el.bbox.y.saturating_sub(crop_rect.y) / scale;
                let bw = (el.bbox.w / scale).max(2);
                let bh = (el.bbox.h / scale).max(2);
                draw_rect_outline(
                    &mut rgb,
                    out_w,
                    out_h,
                    Rect::new(bx, by, bw, bh),
                    [255, 64, 32],
                );
                draw_label_pill(&mut rgb, out_w, out_h, bx, by, &label);
            }
        }

        Ok(AnnotatedCrop {
            epoch: snap.epoch.clone(),
            rev: snap.rev,
            width: out_w,
            height: out_h,
            crop_rect,
            rgb,
            label_map,
        })
    }
}

/// Output of [`PerceptionEngine::render_annotated_crop`] ready for JPEG/PNG encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnotatedCrop {
    pub epoch: String,
    pub rev: u64,
    pub width: u32,
    pub height: u32,
    pub crop_rect: Rect,
    pub rgb: Vec<u8>,
    pub label_map: Vec<(String, String)>,
}

struct FusedElement {
    role: String,
    text: String,
    bbox: Rect,
    flags: u16,
    known_flags: u16,
    ocr: Option<u16>,
    vis: Option<u16>,
}

fn fuse_geometry_and_ocr(geo: &[GeometricCandidate], ocr: &[OcrSpan]) -> Vec<FusedElement> {
    let mut matched_ocr = vec![false; ocr.len()];
    let mut out = Vec::with_capacity(geo.len() + ocr.len());

    for g in geo {
        let mut texts: Vec<(u32, &str, u16)> = Vec::new();
        for (idx, span) in ocr.iter().enumerate() {
            let (cx, cy) = span.bbox.center();
            let inside =
                cx >= g.bbox.x && cx < g.bbox.right() && cy >= g.bbox.y && cy < g.bbox.bottom();
            if inside || g.bbox.iou(span.bbox) > 0.25 {
                matched_ocr[idx] = true;
                texts.push((span.bbox.x, span.text.as_str(), span.confidence_milli));
            }
        }
        texts.sort_by_key(|t| t.0);
        let (joined, ocr_conf) = if texts.is_empty() {
            (String::new(), None)
        } else {
            let s = texts.iter().map(|t| t.1).collect::<Vec<_>>().join(" ");
            let min_c = texts.iter().map(|t| t.2).min().unwrap_or(0);
            (s, Some(min_c))
        };

        out.push(FusedElement {
            role: g.role.to_string(),
            text: joined,
            bbox: g.bbox,
            flags: g.flags,
            known_flags: g.known_flags,
            ocr: ocr_conf,
            vis: Some(g.vis_confidence),
        });
    }

    // Standalone OCR spans (links, menu labels, headings without rectangular borders).
    for (idx, span) in ocr.iter().enumerate() {
        if matched_ocr[idx] {
            continue;
        }
        out.push(FusedElement {
            role: "text".to_string(),
            text: span.text.clone(),
            bbox: span.bbox,
            flags: FLAG_VISIBLE,
            known_flags: FLAG_VISIBLE,
            ocr: Some(span.confidence_milli),
            vis: None,
        });
    }

    out.sort_by_key(|e| (e.bbox.y, e.bbox.x));
    out
}

fn text_similarity(a: &str, b: &str) -> f32 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let max_len = ab.len().max(bb.len());
    let mut matches = 0usize;
    let min_len = ab.len().min(bb.len());
    let mut i = 0usize;
    while i < min_len {
        if ab[i].eq_ignore_ascii_case(&bb[i]) {
            matches += 1;
        }
        i += 1;
    }
    matches as f32 / max_len as f32
}

fn neutral_label_for_index(idx: usize) -> String {
    if idx < 26 {
        ((b'A' + idx as u8) as char).to_string()
    } else {
        let hi = ((b'A' + ((idx / 26) - 1).min(25) as u8) as char).to_string();
        let lo = ((b'A' + (idx % 26) as u8) as char).to_string();
        format!("{hi}{lo}")
    }
}

// ---------------------------------------------------------------------------
// Minimal 5x7 pure-Rust RGB24 drawing primitives for SoM escalation crops
// ---------------------------------------------------------------------------

fn set_rgb(rgb: &mut [u8], w: u32, h: u32, x: u32, y: u32, color: [u8; 3]) {
    if x < w && y < h {
        let idx = ((y as usize) * (w as usize) + (x as usize)) * 3;
        rgb[idx] = color[0];
        rgb[idx + 1] = color[1];
        rgb[idx + 2] = color[2];
    }
}

fn draw_rect_outline(rgb: &mut [u8], w: u32, h: u32, rect: Rect, color: [u8; 3]) {
    let rx = rect.x;
    let ry = rect.y;
    let x2 = rect.right().min(w);
    let y2 = rect.bottom().min(h);
    if x2 <= rx || y2 <= ry {
        return;
    }
    let mut t = 0u32;
    while t < 2 {
        let mut x = rx;
        while x < x2 {
            set_rgb(rgb, w, h, x, ry.saturating_add(t), color);
            set_rgb(rgb, w, h, x, y2.saturating_sub(1 + t), color);
            x += 1;
        }
        let mut y = ry;
        while y < y2 {
            set_rgb(rgb, w, h, rx.saturating_add(t), y, color);
            set_rgb(rgb, w, h, x2.saturating_sub(1 + t), y, color);
            y += 1;
        }
        t += 1;
    }
}

fn draw_label_pill(rgb: &mut [u8], w: u32, h: u32, rx: u32, ry: u32, label: &str) {
    let char_count = label.len().min(8) as u32;
    if char_count == 0 {
        return;
    }
    let pill_w = char_count * 6 + 4;
    let pill_h = 11u32;
    let px = rx.min(w.saturating_sub(pill_w));
    let py = ry.saturating_sub(pill_h).min(h.saturating_sub(pill_h));

    let mut y = py;
    while y < (py + pill_h).min(h) {
        let mut x = px;
        while x < (px + pill_w).min(w) {
            set_rgb(rgb, w, h, x, y, [24, 24, 28]);
            x += 1;
        }
        y += 1;
    }

    for (ci, ch) in label.chars().take(8).enumerate() {
        let glyph = glyph_5x7(ch.to_ascii_uppercase());
        let gx = px + 2 + (ci as u32) * 6;
        let gy = py + 2;
        for (row_idx, &bits) in glyph.iter().enumerate() {
            let mut col = 0u32;
            while col < 5 {
                if (bits & (1 << (4 - col))) != 0 {
                    set_rgb(rgb, w, h, gx + col, gy + row_idx as u32, [255, 255, 255]);
                }
                col += 1;
            }
        }
    }
}

fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        'A' => [0x0e, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'B' => [0x1e, 0x11, 0x11, 0x1e, 0x11, 0x11, 0x1e],
        'C' => [0x0e, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0e],
        'D' => [0x1c, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1c],
        'E' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x1f],
        'F' => [0x1f, 0x10, 0x10, 0x1e, 0x10, 0x10, 0x10],
        'G' => [0x0e, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0f],
        'H' => [0x11, 0x11, 0x11, 0x1f, 0x11, 0x11, 0x11],
        'I' => [0x0e, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0e],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0c],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1f],
        'M' => [0x11, 0x1b, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0e, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'P' => [0x1e, 0x11, 0x11, 0x1e, 0x10, 0x10, 0x10],
        'Q' => [0x0e, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0d],
        'R' => [0x1e, 0x11, 0x11, 0x1e, 0x14, 0x12, 0x11],
        'S' => [0x0f, 0x10, 0x10, 0x0e, 0x01, 0x01, 0x1e],
        'T' => [0x1f, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0e],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0a, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1b, 0x11],
        'X' => [0x11, 0x11, 0x0a, 0x04, 0x0a, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0a, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1f],
        '0' => [0x0e, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0e],
        '1' => [0x04, 0x0c, 0x04, 0x04, 0x04, 0x04, 0x0e],
        '2' => [0x0e, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1f],
        '3' => [0x1e, 0x01, 0x01, 0x0e, 0x01, 0x01, 0x1e],
        '4' => [0x02, 0x06, 0x0a, 0x12, 0x1f, 0x02, 0x02],
        '5' => [0x1f, 0x10, 0x1e, 0x01, 0x01, 0x11, 0x0e],
        '6' => [0x0e, 0x10, 0x1e, 0x11, 0x11, 0x11, 0x0e],
        '7' => [0x1f, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0e, 0x11, 0x11, 0x0e, 0x11, 0x11, 0x0e],
        '9' => [0x0e, 0x11, 0x11, 0x0f, 0x01, 0x02, 0x1c],
        _ => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1f],
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn solid_bgra(w: u32, h: u32, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut i = 0usize;
        while i < buf.len() {
            buf[i] = b;
            buf[i + 1] = g;
            buf[i + 2] = r;
            buf[i + 3] = 255;
            i += 4;
        }
        buf
    }

    fn fill_rect_bgra(buf: &mut [u8], w: u32, h: u32, rect: Rect, b: u8, g: u8, r: u8) {
        let Some(clamped) = rect.clamp(w, h) else {
            return;
        };
        let mut y = clamped.y;
        while y < clamped.bottom() {
            let mut x = clamped.x;
            while x < clamped.right() {
                let idx = ((y as usize) * (w as usize) + (x as usize)) * 4;
                buf[idx] = b;
                buf[idx + 1] = g;
                buf[idx + 2] = r;
                buf[idx + 3] = 255;
                x += 1;
            }
            y += 1;
        }
    }

    fn draw_box_bgra(buf: &mut [u8], w: u32, h: u32, rect: Rect, fill: [u8; 3], border: [u8; 3]) {
        fill_rect_bgra(buf, w, h, rect, fill[0], fill[1], fill[2]);
        let top = Rect::new(rect.x, rect.y, rect.w, 1);
        let bot = Rect::new(rect.x, rect.bottom().saturating_sub(1), rect.w, 1);
        let left = Rect::new(rect.x, rect.y, 1, rect.h);
        let right = Rect::new(rect.right().saturating_sub(1), rect.y, 1, rect.h);
        for edge in [top, bot, left, right] {
            fill_rect_bgra(buf, w, h, edge, border[0], border[1], border[2]);
        }
    }

    struct MockOcr {
        spans: Vec<OcrSpan>,
        seen_regions: Mutex<Vec<Vec<Rect>>>,
    }

    impl OcrBackend for MockOcr {
        fn name(&self) -> &'static str {
            "mock-ocr"
        }

        fn recognize_regions(
            &self,
            _width: u32,
            _height: u32,
            _luma: &[u8],
            regions: &[Rect],
        ) -> Result<Vec<OcrSpan>, String> {
            self.seen_regions.lock().unwrap().push(regions.to_vec());
            Ok(self
                .spans
                .iter()
                .filter(|s| regions.iter().any(|r| r.intersects(s.bbox)))
                .cloned()
                .collect())
        }
    }

    #[test]
    fn sha256_matches_standard_test_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn dirty_tile_diff_isolates_changed_tiles_and_respects_tolerance() {
        let a = solid_bgra(128, 96, 30, 30, 30);
        let mut b = a.clone();
        // Sub-tolerance jitter should be ignored when channel_tol = 4.
        fill_rect_bgra(&mut b, 128, 96, Rect::new(40, 40, 8, 8), 33, 32, 31);
        let quiet = diff_bgra_tiles(128, 96, &a, 128, 96, &b, None, 4);
        assert_eq!(quiet.changed_tile_count, 0);
        assert_eq!(quiet.changed_ratio, 0.0);
        assert!(quiet.dirty_bbox.is_none());

        // Real change in tile (1, 1) -> x=32..64, y=32..64.
        fill_rect_bgra(&mut b, 128, 96, Rect::new(40, 40, 8, 8), 200, 200, 200);
        let dirty = diff_bgra_tiles(128, 96, &a, 128, 96, &b, None, 4);
        assert_eq!(dirty.total_tiles, 12);
        assert_eq!(dirty.changed_tile_count, 1);
        assert_eq!(dirty.dirty_bbox, Some(Rect::new(32, 32, 32, 32)));
    }

    #[test]
    fn geometry_detector_finds_buttons_and_inputs_with_known_flags() {
        let mut frame = solid_bgra(400, 240, 240, 240, 240);
        draw_box_bgra(
            &mut frame,
            400,
            240,
            Rect::new(20, 30, 100, 32),
            [220, 220, 220],
            [40, 40, 40],
        );
        draw_box_bgra(
            &mut frame,
            400,
            240,
            Rect::new(20, 90, 280, 34),
            [255, 255, 255],
            [30, 30, 30],
        );

        let cands = detect_ui_candidates(400, 240, &frame, None);
        assert!(
            cands
                .iter()
                .any(|c| c.role == "button" && c.bbox.iou(Rect::new(20, 30, 100, 32)) > 0.8),
            "expected button candidate, got {cands:?}"
        );
        assert!(
            cands
                .iter()
                .any(|c| c.role == "input" && c.bbox.iou(Rect::new(20, 90, 280, 34)) > 0.8),
            "expected input candidate, got {cands:?}"
        );
        // Never claim uncertain enabled/focused flags without evidence.
        for c in &cands {
            assert_eq!(c.known_flags, FLAG_VISIBLE);
            assert_eq!(c.flags, FLAG_VISIBLE);
        }
    }

    #[test]
    fn template_registry_finds_exact_icon_and_enforces_bounds() {
        let mut reg = TemplateRegistry::new();
        assert!(
            reg.register_bgra("", 8, 8, &solid_bgra(8, 8, 0, 0, 0))
                .is_err()
        );
        assert!(
            reg.register_bgra("too-big", MAX_TEMPLATE_DIM + 1, 8, &[])
                .is_err()
        );

        let mut tmpl = solid_bgra(24, 24, 20, 20, 20);
        fill_rect_bgra(&mut tmpl, 24, 24, Rect::new(4, 4, 16, 6), 240, 240, 240);
        fill_rect_bgra(&mut tmpl, 24, 24, Rect::new(10, 10, 4, 10), 180, 180, 180);
        reg.register_bgra("icon_t", 24, 24, &tmpl).unwrap();

        let mut screen = solid_bgra(320, 200, 50, 50, 50);
        let mut y = 0u32;
        while y < 24 {
            let mut x = 0u32;
            while x < 24 {
                let si = ((y as usize) * 24 + x as usize) * 4;
                let di = (((y + 73) as usize) * 320 + (x + 141) as usize) * 4;
                screen[di..di + 4].copy_from_slice(&tmpl[si..si + 4]);
                x += 1;
            }
            y += 1;
        }

        let matches = reg
            .find_template(320, 200, &screen, "icon_t", None, 0.95, 4)
            .unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].x, 141);
        assert_eq!(matches[0].y, 73);
        assert!(matches[0].score_milli >= 990);
    }

    #[test]
    fn dual_hashes_and_dirty_tile_ocr_cache_keep_stable_ids() {
        let ocr = Arc::new(MockOcr {
            spans: vec![
                OcrSpan {
                    text: "Submit".to_string(),
                    bbox: Rect::new(40, 38, 60, 16),
                    confidence_milli: 990,
                },
                OcrSpan {
                    text: "Cancel".to_string(),
                    bbox: Rect::new(170, 38, 60, 16),
                    confidence_milli: 985,
                },
            ],
            seen_regions: Mutex::new(Vec::new()),
        });
        let mut engine = PerceptionEngine::new(Some(ocr.clone()));

        let mut frame1 = solid_bgra(400, 240, 245, 245, 245);
        draw_box_bgra(
            &mut frame1,
            400,
            240,
            Rect::new(20, 30, 100, 32),
            [220, 220, 220],
            [30, 30, 30],
        );
        draw_box_bgra(
            &mut frame1,
            400,
            240,
            Rect::new(150, 30, 100, 32),
            [220, 220, 220],
            [30, 30, 30],
        );

        let cp1 = engine.observe(400, 240, &frame1, 1).unwrap();
        assert_eq!(cp1.epoch, "e1");
        assert_eq!(cp1.rev, 1);
        let submit1 = engine
            .find_by_text("Submit", TextMatchMode::Exact, Some(900))
            .pop()
            .expect("Submit found");

        // Simulate a blinking caret in an unrelated corner (bottom-right):
        // screen_hash MUST change, but state_hash and Submit ID MUST stay identical!
        let mut frame2 = frame1.clone();
        fill_rect_bgra(&mut frame2, 400, 240, Rect::new(370, 210, 2, 12), 0, 0, 0);
        let cp2 = engine.observe(400, 240, &frame2, 2).unwrap();
        assert_ne!(cp1.screen_hash, cp2.screen_hash);
        assert_eq!(cp1.state_hash, cp2.state_hash);

        let submit2 = engine
            .find_by_text("Submit", TextMatchMode::Exact, Some(900))
            .pop()
            .expect("Submit preserved");
        assert_eq!(submit1.id, submit2.id);

        // Second observation should have used dirty-tile OCR (not full 400x240).
        let regions = ocr.seen_regions.lock().unwrap();
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0], vec![Rect::new(0, 0, 400, 240)]);
        assert!(regions[1][0].area() < 400 * 240);

        // Delta ui.1 diff since rev 1 should have 0 upserts and 0 removes!
        let diff = engine.build_ui_tree(Some(1), UiScope::Active, 32).unwrap();
        assert_eq!(diff.schema, "ui.1");
        assert_eq!(diff.base_rev, Some(1));
        assert!(diff.upsert.is_empty());
        assert!(diff.remove.is_empty());
    }

    #[test]
    fn annotated_crop_validates_revision_and_maps_neutral_labels() {
        let mut engine = PerceptionEngine::new(None);
        let mut frame = solid_bgra(320, 200, 240, 240, 240);
        draw_box_bgra(
            &mut frame,
            320,
            200,
            Rect::new(40, 40, 80, 30),
            [210, 210, 210],
            [20, 20, 20],
        );
        let cp = engine.observe(320, 200, &frame, 1).unwrap();
        let tree = engine.build_ui_tree(None, UiScope::Full, 16).unwrap();
        let id = tree.upsert[0].0.clone();

        // Stale revision must be rejected.
        assert!(
            engine
                .render_annotated_crop(
                    &cp.epoch,
                    cp.rev + 1,
                    std::slice::from_ref(&id),
                    16,
                    512,
                    true,
                    true
                )
                .is_err()
        );

        let crop = engine
            .render_annotated_crop(
                &cp.epoch,
                cp.rev,
                std::slice::from_ref(&id),
                16,
                512,
                true,
                true,
            )
            .unwrap();
        assert_eq!(crop.label_map, vec![("A".to_string(), id)]);
        assert_eq!(
            crop.rgb.len(),
            (crop.width as usize) * (crop.height as usize) * 3
        );
    }

    #[test]
    fn verify_model_checksums_fails_closed_on_missing_or_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("sq-ocr-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let payload = b"fake-rten-model";
        std::fs::write(dir.join("text-detection.rten"), payload).unwrap();
        let hash = sha256_hex(payload);
        std::fs::write(
            dir.join("SHA256SUMS"),
            format!("{hash}  text-detection.rten\n"),
        )
        .unwrap();

        assert!(verify_model_checksums(&dir, &["text-detection.rten"]).is_ok());
        assert!(verify_model_checksums(&dir, &["missing.rten"]).is_err());

        std::fs::write(dir.join("text-detection.rten"), b"tampered").unwrap();
        assert!(verify_model_checksums(&dir, &["text-detection.rten"]).is_err());

        // P0-12: duplicate SHA256SUMS entries and path traversal must fail closed.
        std::fs::write(dir.join("text-detection.rten"), payload).unwrap();
        std::fs::write(
            dir.join("SHA256SUMS"),
            format!("{hash}  text-detection.rten\n{hash}  text-detection.rten\n"),
        )
        .unwrap();
        assert!(read_and_verify_model_bytes(&dir, &["text-detection.rten"]).is_err());

        std::fs::write(
            dir.join("SHA256SUMS"),
            format!("{hash}  ../text-detection.rten\n"),
        )
        .unwrap();
        assert!(read_and_verify_model_bytes(&dir, &["text-detection.rten"]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn small_template_fallback_and_frame_cache_stay_bounded_and_accurate() {
        let mut reg = TemplateRegistry::new();
        // 4x4 (<8 px) template triggers the direct streaming fallback (P0-3).
        let mut tiny = solid_bgra(4, 4, 10, 10, 10);
        fill_rect_bgra(&mut tiny, 4, 4, Rect::new(0, 0, 2, 2), 240, 240, 240);
        reg.register_bgra("tiny4", 4, 4, &tiny).unwrap();

        let mut screen = solid_bgra(256, 256, 80, 80, 80);
        let mut y = 0u32;
        while y < 4 {
            let mut x = 0u32;
            while x < 4 {
                let si = ((y as usize) * 4 + x as usize) * 4;
                let di = (((y + 50) as usize) * 256 + (x + 90) as usize) * 4;
                screen[di..di + 4].copy_from_slice(&tiny[si..si + 4]);
                x += 1;
            }
            y += 1;
        }

        let hits = reg
            .find_template_for_frame(
                42,
                256,
                256,
                &screen,
                "tiny4",
                Some(Rect::new(40, 30, 100, 60)),
                0.95,
                4,
            )
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!((hits[0].x, hits[0].y), (90, 50));

        // Second lookup on the same frame_seq hits the cached luma pyramid (P2-4).
        let hits2 = reg
            .find_template_for_frame(42, 256, 256, &screen, "tiny4", None, 0.95, 4)
            .unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!((hits2[0].x, hits2[0].y), (90, 50));
    }

    #[test]
    fn crop_rejects_excess_ids_and_unknown_explicit_ids() {
        let mut engine = PerceptionEngine::new(None);
        let frame = solid_bgra(128, 128, 100, 100, 100);
        let cp = engine.observe(128, 128, &frame, 1).unwrap();

        let too_many: Vec<String> = (0..=MAX_CROP_IDS).map(|i| format!("id{i}")).collect();
        assert!(
            engine
                .render_annotated_crop(&cp.epoch, cp.rev, &too_many, 8, 256, true, true)
                .is_err()
        );
        assert!(
            engine
                .render_annotated_crop(
                    &cp.epoch,
                    cp.rev,
                    &["nonexistent".to_string()],
                    8,
                    256,
                    true,
                    true,
                )
                .is_err()
        );
    }

    #[test]
    fn bgra_to_luma_into_reuses_capacity_and_matches_scalar_formula() {
        let mut bgra = vec![0u8; 64 * 32 * 4];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i.wrapping_mul(17) & 0xFF) as u8; // B
            px[1] = (i.wrapping_mul(31) & 0xFF) as u8; // G
            px[2] = (i.wrapping_mul(47) & 0xFF) as u8; // R
            px[3] = 255;
        }
        let mut scratch = Vec::with_capacity(4096);
        bgra_to_luma_into(64, 32, &bgra, &mut scratch).unwrap();
        let cap_after_first = scratch.capacity();
        let ptr_after_first = scratch.as_ptr();
        assert_eq!(scratch.len(), 64 * 32);

        for (i, &got) in scratch.iter().enumerate() {
            let b = u32::from(bgra[i * 4]);
            let g = u32::from(bgra[i * 4 + 1]);
            let r = u32::from(bgra[i * 4 + 2]);
            let expected = ((77 * r + 150 * g + 29 * b) >> 8) as u8;
            assert_eq!(got, expected, "luma mismatch at pixel {i}");
        }

        // Second call reuses existing allocation without reallocating.
        bgra_to_luma_into(64, 32, &bgra, &mut scratch).unwrap();
        assert_eq!(scratch.capacity(), cap_after_first);
        assert_eq!(scratch.as_ptr(), ptr_after_first);
        assert_eq!(scratch, bgra_to_luma(64, 32, &bgra).unwrap());
    }

    #[test]
    fn diff_bgra_tiles_fast_row_skip_preserves_exact_tol_and_alpha_semantics() {
        let base = solid_bgra(128, 128, 100, 110, 120);

        // Identical frames -> zero changed tiles via fast memcmp row skip.
        let same = diff_bgra_tiles(128, 128, &base, 128, 128, &base, None, 0);
        assert_eq!(same.changed_tile_count, 0);
        assert_eq!(same.changed_ratio, 0.0);

        // Alpha-only change must NOT count as a visible RGB change.
        let mut alpha_only = base.clone();
        alpha_only[3] = 12;
        let alpha_diff = diff_bgra_tiles(128, 128, &base, 128, 128, &alpha_only, None, 0);
        assert_eq!(alpha_diff.changed_tile_count, 0);

        // Channel change within tolerance ignored; above tolerance detected in exact tile.
        let mut small = base.clone();
        small[(40 * 128 + 70) * 4 + 2] = 125; // +5 on R (base R=120)
        assert_eq!(
            diff_bgra_tiles(128, 128, &base, 128, 128, &small, None, 5).changed_tile_count,
            0
        );
        let hit = diff_bgra_tiles(128, 128, &base, 128, 128, &small, None, 4);
        assert_eq!(hit.changed_tile_count, 1);
        assert_eq!(hit.dirty_regions.len(), 1);
    }

    #[test]
    fn observe_snapshot_shares_arc_zero_copy_and_unchanged_delta_is_empty() {
        let mut engine = PerceptionEngine::new(None);
        let mut frame = solid_bgra(160, 120, 235, 235, 235);
        fill_rect_bgra(&mut frame, 160, 120, Rect::new(20, 20, 100, 32), 40, 40, 40);
        let snap = crate::automation::FrameSnapshot {
            width: 160,
            height: 120,
            pixels: Arc::from(frame),
            frame_seq: 7,
            updated_at: std::time::Instant::now(),
        };

        assert!(!engine.is_current(7, 160, 120));
        let cp = engine.observe_snapshot(&snap).unwrap();
        assert!(engine.is_current(7, 160, 120));
        assert!(!engine.is_current(8, 160, 120));
        // Zero-copy Arc sharing with both last_bgra and retained crop snapshot!
        assert!(Arc::ptr_eq(
            engine.last_bgra.as_ref().unwrap(),
            &snap.pixels
        ));
        assert!(Arc::ptr_eq(
            &engine.crop_snapshots.back().unwrap().bgra,
            &snap.pixels
        ));

        // Unchanged revision delta takes the zero-allocation fast path.
        let delta = engine
            .build_ui_tree(Some(cp.rev), UiScope::Active, 256)
            .unwrap();
        assert_eq!(delta.rev, cp.rev);
        assert_eq!(delta.base_rev, Some(cp.rev));
        assert!(delta.upsert.is_empty());
        assert!(delta.remove.is_empty());
        assert!(!delta.truncated);
    }
}
