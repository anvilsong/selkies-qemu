// SPDX-License-Identifier: MPL-2.0
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![forbid(unsafe_code)]

//! Clean-room grayscale thumbnail ring and frame-diff helpers for stale-action
//! rejection (`expected_frame` / `region_tol`) and inline post-action settle.

use std::collections::VecDeque;

/// Default thumbnail width in pixels (aspect ratio preserved from source frame).
pub const THUMB_WIDTH: u32 = 96;
/// Maximum thumbnail height in pixels to cap memory on extreme aspect ratios.
pub const MAX_THUMB_HEIGHT: u32 = 384;
/// Default number of thumbnails retained in [`ThumbRing`].
pub const THUMB_RING_CAPACITY: usize = 40;
/// Default normalized mean absolute luma difference tolerance (`0.0..=1.0`).
pub const DEFAULT_REGION_TOL: f32 = 0.08;
/// Default per-cell luma delta (`0..=255`) required to mark a cell changed.
pub const DEFAULT_CELL_DELTA: u8 = 10;
/// Default fraction of changed cells required for [`frames_differ`] to return `true`.
pub const DEFAULT_DIFF_RATIO: f32 = 0.005;
/// Default half-width (in thumbnail pixels) around a target point for [`region_diff`].
pub const DEFAULT_REGION_RADIUS: u32 = 6;
/// Maximum samples per axis inside each downsampled cell (bounds CPU cost at 4K+).
const MAX_SAMPLES_PER_CELL_AXIS: u32 = 4;

/// Compact row-major BT.601 grayscale thumbnail of a framebuffer snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumbnail {
    pub frame_seq: u64,
    pub src_width: u32,
    pub src_height: u32,
    pub width: u32,
    pub height: u32,
    pub luma: Vec<u8>,
}

impl Thumbnail {
    /// Downsamples a tightly packed BGRA/BGRX buffer into a grayscale thumbnail
    /// up to [`THUMB_WIDTH`] pixels wide while preserving aspect ratio.
    ///
    /// Samples at most a 4x4 grid per output cell so cost is bounded regardless
    /// of source resolution.
    pub fn from_bgra(frame_seq: u64, src_width: u32, src_height: u32, bgra: &[u8]) -> Option<Self> {
        if src_width == 0 || src_height == 0 {
            return None;
        }
        let expected_len = (src_width as usize)
            .checked_mul(src_height as usize)?
            .checked_mul(4)?;
        if bgra.len() < expected_len {
            return None;
        }
        let width = src_width.clamp(1, THUMB_WIDTH);
        let scaled_h = (u64::from(src_height) * u64::from(width) + u64::from(src_width) / 2)
            / u64::from(src_width);
        let height = u32::try_from(scaled_h.max(1).min(u64::from(MAX_THUMB_HEIGHT))).ok()?;
        let mut luma = Vec::with_capacity((width as usize) * (height as usize));
        let stride = src_width as usize * 4;

        for ty in 0..height {
            let y0 = (u64::from(ty) * u64::from(src_height)) / u64::from(height);
            let y1 = (((u64::from(ty) + 1) * u64::from(src_height)) / u64::from(height))
                .max(y0 + 1)
                .min(u64::from(src_height));
            let sy_span = (y1 - y0) as u32;
            let sy_step = sy_span.div_ceil(MAX_SAMPLES_PER_CELL_AXIS).max(1);

            for tx in 0..width {
                let x0 = (u64::from(tx) * u64::from(src_width)) / u64::from(width);
                let x1 = (((u64::from(tx) + 1) * u64::from(src_width)) / u64::from(width))
                    .max(x0 + 1)
                    .min(u64::from(src_width));
                let sx_span = (x1 - x0) as u32;
                let sx_step = sx_span.div_ceil(MAX_SAMPLES_PER_CELL_AXIS).max(1);

                let mut sum: u32 = 0;
                let mut count: u32 = 0;
                let mut sy = y0 as u32;
                while sy < y1 as u32 {
                    let row_off = sy as usize * stride;
                    let mut sx = x0 as u32;
                    while sx < x1 as u32 {
                        let off = row_off + sx as usize * 4;
                        let b = u32::from(bgra[off]);
                        let g = u32::from(bgra[off + 1]);
                        let r = u32::from(bgra[off + 2]);
                        sum += (29 * b + 150 * g + 77 * r) >> 8;
                        count += 1;
                        sx += sx_step;
                    }
                    sy += sy_step;
                }
                let avg = sum.checked_div(count).unwrap_or(0) as u8;
                luma.push(avg);
            }
        }

        Some(Self {
            frame_seq,
            src_width,
            src_height,
            width,
            height,
            luma,
        })
    }

    /// Maps a coordinate in source framebuffer space into thumbnail coordinates.
    pub fn map_point(&self, x: f64, y: f64) -> (u32, u32) {
        if self.src_width == 0 || self.src_height == 0 || self.width == 0 || self.height == 0 {
            return (0, 0);
        }
        let max_sx = f64::from(self.src_width.saturating_sub(1)).max(1.0);
        let max_sy = f64::from(self.src_height.saturating_sub(1)).max(1.0);
        let nx = (x / max_sx).clamp(0.0, 1.0);
        let ny = (y / max_sy).clamp(0.0, 1.0);
        let tx = (nx * f64::from(self.width.saturating_sub(1))).round() as u32;
        let ty = (ny * f64::from(self.height.saturating_sub(1))).round() as u32;
        (tx, ty)
    }

    #[inline]
    fn has_same_geometry(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.src_width == other.src_width
            && self.src_height == other.src_height
            && self.luma.len() == other.luma.len()
            && !self.luma.is_empty()
    }
}

/// Bounded FIFO ring buffer storing the most recent [`Thumbnail`] snapshots.
#[derive(Debug, Clone)]
pub struct ThumbRing {
    capacity: usize,
    entries: VecDeque<Thumbnail>,
}

impl Default for ThumbRing {
    fn default() -> Self {
        Self::new(THUMB_RING_CAPACITY)
    }
}

impl ThumbRing {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: VecDeque::with_capacity(cap),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn push(&mut self, thumb: Thumbnail) {
        if self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back(thumb);
    }

    pub fn get(&self, frame_seq: u64) -> Option<&Thumbnail> {
        self.entries.iter().rev().find(|t| t.frame_seq == frame_seq)
    }

    pub fn latest(&self) -> Option<&Thumbnail> {
        self.entries.back()
    }
}

/// Normalized mean absolute luma difference (`0.0..=1.0`) over the full frame.
/// Returns `1.0` when thumbnail geometries differ or buffers are empty.
pub fn full_diff(a: &Thumbnail, b: &Thumbnail) -> f32 {
    if !a.has_same_geometry(b) {
        return 1.0;
    }
    let mut sum: u64 = 0;
    for (&pa, &pb) in a.luma.iter().zip(b.luma.iter()) {
        sum += u64::from(pa.abs_diff(pb));
    }
    (sum as f64 / (a.luma.len() as f64 * 255.0)) as f32
}

/// Normalized mean absolute luma difference (`0.0..=1.0`) in a square window
/// of half-width `radius` thumbnail pixels centered at source point `(x, y)`.
/// Returns `1.0` when thumbnail geometries differ or coordinates are non-finite.
pub fn region_diff(a: &Thumbnail, b: &Thumbnail, x: f64, y: f64, radius: u32) -> f32 {
    if !a.has_same_geometry(b) || !x.is_finite() || !y.is_finite() {
        return 1.0;
    }
    let (cx, cy) = a.map_point(x, y);
    let x0 = cx.saturating_sub(radius);
    let y0 = cy.saturating_sub(radius);
    let x1 = (cx.saturating_add(radius)).min(a.width - 1);
    let y1 = (cy.saturating_add(radius)).min(a.height - 1);
    let w = a.width as usize;

    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    for ty in y0..=y1 {
        let row = ty as usize * w;
        for tx in x0..=x1 {
            let idx = row + tx as usize;
            sum += u64::from(a.luma[idx].abs_diff(b.luma[idx]));
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }
    (sum as f64 / (count as f64 * 255.0)) as f32
}

/// Percentage (`0.0..=100.0`) of thumbnail cells whose luma delta exceeds
/// `channel_delta`. Returns `100.0` when thumbnail geometries differ.
pub fn changed_pct(a: &Thumbnail, b: &Thumbnail, channel_delta: u8) -> f64 {
    if !a.has_same_geometry(b) {
        return 100.0;
    }
    let mut changed: usize = 0;
    for (&pa, &pb) in a.luma.iter().zip(b.luma.iter()) {
        if pa.abs_diff(pb) > channel_delta {
            changed += 1;
        }
    }
    (changed as f64 / a.luma.len() as f64) * 100.0
}

/// Returns `true` when `a` and `b` have different geometry or when the fraction
/// of cells whose luma delta exceeds `channel_delta` is strictly greater than
/// `min_changed_ratio`.
pub fn frames_differ(
    a: &Thumbnail,
    b: &Thumbnail,
    channel_delta: u8,
    min_changed_ratio: f32,
) -> bool {
    if !a.has_same_geometry(b) {
        return true;
    }
    if !min_changed_ratio.is_finite() {
        return true;
    }
    let mut changed: usize = 0;
    for (&pa, &pb) in a.luma.iter().zip(b.luma.iter()) {
        if pa.abs_diff(pb) > channel_delta {
            changed += 1;
        }
    }
    let ratio = changed as f32 / a.luma.len() as f32;
    ratio > min_changed_ratio.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn paint_rect(buf: &mut [u8], frame_w: u32, rect: (u32, u32, u32, u32), bgr: [u8; 3]) {
        let (x, y, w, h) = rect;
        let [b, g, r] = bgr;
        for py in y..y + h {
            for px in x..x + w {
                let off = (py as usize * frame_w as usize + px as usize) * 4;
                buf[off] = b;
                buf[off + 1] = g;
                buf[off + 2] = r;
                buf[off + 3] = 255;
            }
        }
    }

    #[test]
    fn thumbnail_dimensions_preserve_aspect_and_cap_width() {
        let buf = solid_bgra(1080, 2400, 0, 0, 0);
        let t = Thumbnail::from_bgra(1, 1080, 2400, &buf).unwrap();
        assert_eq!(t.width, THUMB_WIDTH);
        assert_eq!(t.height, 213);
        assert_eq!(t.luma.len(), (t.width * t.height) as usize);

        let small = solid_bgra(48, 32, 100, 100, 100);
        let ts = Thumbnail::from_bgra(2, 48, 32, &small).unwrap();
        assert_eq!(ts.width, 48);
        assert_eq!(ts.height, 32);

        // Tall pathological strip caps height.
        let strip = solid_bgra(96, 8000, 10, 10, 10);
        let tt = Thumbnail::from_bgra(3, 96, 8000, &strip).unwrap();
        assert_eq!(tt.width, 96);
        assert_eq!(tt.height, MAX_THUMB_HEIGHT);
    }

    #[test]
    fn thumbnail_rejects_empty_or_short_buffers() {
        assert!(Thumbnail::from_bgra(1, 0, 100, &[]).is_none());
        assert!(Thumbnail::from_bgra(1, 100, 0, &[]).is_none());
        assert!(Thumbnail::from_bgra(1, 10, 10, &[0u8; 399]).is_none());
    }

    #[test]
    fn thumbnail_luma_matches_bt601_weights() {
        let r = Thumbnail::from_bgra(1, 1, 1, &[0, 0, 255, 255]).unwrap();
        let g = Thumbnail::from_bgra(1, 1, 1, &[0, 255, 0, 255]).unwrap();
        let b = Thumbnail::from_bgra(1, 1, 1, &[255, 0, 0, 255]).unwrap();
        let w = Thumbnail::from_bgra(1, 1, 1, &[255, 255, 255, 255]).unwrap();
        assert!(g.luma[0] > r.luma[0] && r.luma[0] > b.luma[0]);
        assert!(w.luma[0] >= 254);
    }

    #[test]
    fn ring_retains_capacity_and_evicts_oldest() {
        let mut ring = ThumbRing::new(THUMB_RING_CAPACITY);
        assert_eq!(ring.capacity(), 40);
        assert!(ring.is_empty());
        let px = solid_bgra(16, 16, 10, 20, 30);
        for seq in 1..=50u64 {
            ring.push(Thumbnail::from_bgra(seq, 16, 16, &px).unwrap());
        }
        assert_eq!(ring.len(), 40);
        assert!(ring.get(1).is_none());
        assert!(ring.get(10).is_none());
        assert_eq!(ring.get(11).unwrap().frame_seq, 11);
        assert_eq!(ring.get(50).unwrap().frame_seq, 50);
        assert_eq!(ring.latest().unwrap().frame_seq, 50);
    }

    #[test]
    fn region_diff_isolates_local_changes_and_ignores_distant_changes() {
        let base = solid_bgra(400, 400, 20, 20, 20);
        let mut changed = base.clone();
        // Bright square in top-left corner only.
        paint_rect(&mut changed, 400, (0, 0, 80, 80), [250, 250, 250]);
        let t0 = Thumbnail::from_bgra(1, 400, 400, &base).unwrap();
        let t1 = Thumbnail::from_bgra(2, 400, 400, &changed).unwrap();

        let local_tl = region_diff(&t0, &t1, 40.0, 40.0, DEFAULT_REGION_RADIUS);
        let local_br = region_diff(&t0, &t1, 360.0, 360.0, DEFAULT_REGION_RADIUS);
        assert!(local_tl > 0.7, "expected high local diff, got {local_tl}");
        assert_eq!(local_br, 0.0, "distant corner should stay identical");
        assert!(full_diff(&t0, &t1) > 0.02);
        assert!(frames_differ(
            &t0,
            &t1,
            DEFAULT_CELL_DELTA,
            DEFAULT_DIFF_RATIO
        ));
    }

    #[test]
    fn region_diff_and_frames_differ_handle_edge_cases() {
        let a_px = solid_bgra(200, 200, 100, 100, 100);
        let b_px = solid_bgra(200, 200, 105, 105, 105);
        let c_px = solid_bgra(300, 200, 100, 100, 100);
        let ta = Thumbnail::from_bgra(1, 200, 200, &a_px).unwrap();
        let tb = Thumbnail::from_bgra(2, 200, 200, &b_px).unwrap();
        let tc = Thumbnail::from_bgra(3, 300, 200, &c_px).unwrap();

        assert_eq!(region_diff(&ta, &ta, 100.0, 100.0, 6), 0.0);
        // Subtle 5-luma shift stays below DEFAULT_CELL_DELTA=10.
        assert!(!frames_differ(
            &ta,
            &tb,
            DEFAULT_CELL_DELTA,
            DEFAULT_DIFF_RATIO
        ));
        // Geometry change always differs.
        assert!(frames_differ(&ta, &tc, 255, 1.0));
        assert_eq!(region_diff(&ta, &tc, 50.0, 50.0, 6), 1.0);
        assert_eq!(full_diff(&ta, &tc), 1.0);
        // Non-finite coords fail closed.
        assert_eq!(region_diff(&ta, &ta, f64::NAN, 10.0, 6), 1.0);
        assert_eq!(region_diff(&ta, &ta, 10.0, f64::INFINITY, 6), 1.0);
    }

    #[test]
    fn region_diff_clamps_boundary_coordinates() {
        let base = solid_bgra(100, 100, 0, 0, 0);
        let t = Thumbnail::from_bgra(1, 100, 100, &base).unwrap();
        assert_eq!(region_diff(&t, &t, -50.0, -50.0, 6), 0.0);
        assert_eq!(region_diff(&t, &t, 9999.0, 9999.0, 6), 0.0);
    }
}
