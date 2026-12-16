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

#![forbid(unsafe_code)]

//! Opt-in host-side screenshots and input automation for the QEMU D-Bus backend.
//! No guest agent, browser, encoder, or unsafe code is involved in this module.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileExt, FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::config::{Backend, Config};
use crate::types::{
    DisplayEvent, InputEvent, PIXMAN_B8G8R8A8, PIXMAN_B8G8R8X8, PIXMAN_R8G8B8A8, PIXMAN_R8G8B8X8,
    is_native_xrgb_pixman,
};
use crate::usbredir::UsbRedirInput;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BATCH_ACTIONS: usize = 64;
const MAX_TYPE_BYTES: usize = 4096;
const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
struct StoredFrame {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    frame_seq: u64,
    updated_at: Instant,
}

/// Owned packed-BGRA framebuffer snapshot returned by [`FrameSnapshotHub`].
#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub frame_seq: u64,
    pub updated_at: Instant,
}

/// Result returned by `POST /api/v1/wait-change`.
#[derive(Debug, Clone, Copy, serde::Serialize, PartialEq, Eq)]
pub struct WaitChangeResult {
    pub changed: bool,
    pub frame_seq: u64,
    pub changed_pixels: u32,
    pub elapsed_ms: u64,
}

/// Latest primary-console pixels and a sequence notification channel.
///
/// The synchronous lock is only held while copying or comparing pixels, never
/// across an `.await`. All public update methods validate their inputs.
#[derive(Debug)]
pub struct FrameSnapshotHub {
    frame: RwLock<Option<StoredFrame>>,
    change_tx: watch::Sender<u64>,
    refresh_notify: Option<Arc<Notify>>,
    on_demand_active: AtomicBool,
    active_waiters: AtomicUsize,
}

impl Default for FrameSnapshotHub {
    fn default() -> Self {
        Self::new()
    }
}

struct ActiveWaiterGuard<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for ActiveWaiterGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl FrameSnapshotHub {
    pub fn new() -> Self {
        let (change_tx, _) = watch::channel(0);
        Self {
            frame: RwLock::new(None),
            change_tx,
            refresh_notify: None,
            on_demand_active: AtomicBool::new(false),
            active_waiters: AtomicUsize::new(0),
        }
    }

    /// Creates a hub paired with an on-demand capture producer (used by
    /// `BACKEND=rdp` X11 capture and `BACKEND=dbus` DMA-BUF
    /// `ext_image_copy_capture_v1` so idle CPU stays at 0% until a screenshot
    /// or `wait-change` request arrives).
    pub fn with_on_demand_refresh(refresh_notify: Arc<Notify>) -> Self {
        let (change_tx, _) = watch::channel(0);
        Self {
            frame: RwLock::new(None),
            change_tx,
            refresh_notify: Some(refresh_notify),
            on_demand_active: AtomicBool::new(true),
            active_waiters: AtomicUsize::new(0),
        }
    }

    /// Enables or disables on-demand refresh waiting (e.g. `true` while
    /// DMA-BUF zero-copy scanouts are active, `false` when CPU-readable
    /// `ScanoutMap` frames are already pushed directly into this hub).
    pub fn set_on_demand_active(&self, active: bool) {
        self.on_demand_active.store(active, Ordering::Release);
    }

    /// Returns `true` when on-demand capture is currently active.
    pub fn is_on_demand_active(&self) -> bool {
        self.on_demand_active.load(Ordering::Acquire)
    }

    /// Number of in-flight `wait_change` requests currently observing this hub.
    pub fn active_waiters(&self) -> usize {
        self.active_waiters.load(Ordering::Acquire)
    }

    /// Signals an on-demand capture producer (when configured and active) and
    /// waits up to `timeout` for `frame_seq` to advance. No-op when
    /// `refresh_notify` is `None` or push-based CPU capture already populated
    /// the hub.
    pub async fn request_refresh(&self, timeout: Duration) {
        let Some(notify) = self.refresh_notify.as_ref() else {
            return;
        };
        if !self.on_demand_active.load(Ordering::Acquire) && self.frame_seq() > 0 {
            return;
        }
        let mut changes = self.change_tx.subscribe();
        let start_seq = *changes.borrow_and_update();
        notify.notify_one();
        let wait = async {
            loop {
                if changes.changed().await.is_err() {
                    return;
                }
                if *changes.borrow_and_update() != start_seq {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(timeout, wait).await;
    }

    fn read_frame(&self) -> std::sync::RwLockReadGuard<'_, Option<StoredFrame>> {
        self.frame.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write_frame(&self) -> std::sync::RwLockWriteGuard<'_, Option<StoredFrame>> {
        self.frame.write().unwrap_or_else(|e| e.into_inner())
    }

    pub fn frame_seq(&self) -> u64 {
        self.read_frame().as_ref().map_or(0, |f| f.frame_seq)
    }

    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.read_frame().as_ref().map(|f| (f.width, f.height))
    }

    pub fn frame_age(&self) -> Option<Duration> {
        self.read_frame().as_ref().map(|f| f.updated_at.elapsed())
    }

    pub fn snapshot(&self) -> Option<FrameSnapshot> {
        self.read_frame().as_ref().map(|f| FrameSnapshot {
            width: f.width,
            height: f.height,
            pixels: f.pixels.clone(),
            frame_seq: f.frame_seq,
            updated_at: f.updated_at,
        })
    }

    /// Clones only a validated crop while holding the read lock.
    pub fn snapshot_region(&self, crop: Option<(u32, u32, u32, u32)>) -> Option<FrameSnapshot> {
        let guard = self.read_frame();
        let frame = guard.as_ref()?;
        let (x, y, w, h) = validate_crop(frame.width, frame.height, crop).ok()?;
        let row_bytes = w as usize * 4;
        let mut pixels = Vec::with_capacity(row_bytes.checked_mul(h as usize)?);
        for row in 0..h as usize {
            let start = (y as usize + row) * frame.width as usize * 4 + x as usize * 4;
            pixels.extend_from_slice(&frame.pixels[start..start + row_bytes]);
        }
        Some(FrameSnapshot {
            width: w,
            height: h,
            pixels,
            frame_seq: frame.frame_seq,
            updated_at: frame.updated_at,
        })
    }

    fn publish(&self, guard: &mut Option<StoredFrame>, width: u32, height: u32, pixels: Vec<u8>) {
        let frame_seq = guard.as_ref().map_or(1, |f| f.frame_seq.wrapping_add(1));
        *guard = Some(StoredFrame {
            width,
            height,
            pixels,
            frame_seq,
            updated_at: Instant::now(),
        });
        self.change_tx.send_replace(frame_seq);
    }

    /// Replaces the framebuffer from tightly packed or padded BGRA/XRGB rows.
    pub fn update_full_bgra(
        &self,
        width: u32,
        height: u32,
        stride: u32,
        src: &[u8],
    ) -> Result<(), String> {
        let (row_bytes, packed_len) = validate_frame_geometry(width, height, stride, src.len())?;
        let mut packed = vec![0u8; packed_len];
        for row in 0..height as usize {
            let src_start = row * stride as usize;
            packed[row * row_bytes..(row + 1) * row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
        let mut guard = self.write_frame();
        self.publish(&mut guard, width, height, packed);
        Ok(())
    }

    /// Patches a fully in-bounds dirty rectangle into the existing framebuffer.
    pub fn update_rect_bgra(
        &self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        src_stride: u32,
        src: &[u8],
    ) -> Result<(), String> {
        let (row_bytes, _) = validate_frame_geometry(w, h, src_stride, src.len())?;
        let mut guard = self.write_frame();
        let Some(frame) = guard.as_mut() else {
            return Err("cannot apply a dirty rectangle before the first scanout".to_string());
        };
        let x_end = x
            .checked_add(w)
            .ok_or_else(|| "dirty x overflow".to_string())?;
        let y_end = y
            .checked_add(h)
            .ok_or_else(|| "dirty y overflow".to_string())?;
        if x_end > frame.width || y_end > frame.height {
            return Err(format!(
                "dirty rectangle {x},{y} {w}x{h} exceeds {}x{}",
                frame.width, frame.height
            ));
        }
        for row in 0..h as usize {
            let src_start = row * src_stride as usize;
            let dst_start = (y as usize + row) * frame.width as usize * 4 + x as usize * 4;
            frame.pixels[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
        frame.frame_seq = frame.frame_seq.wrapping_add(1);
        frame.updated_at = Instant::now();
        let frame_seq = frame.frame_seq;
        drop(guard);
        self.change_tx.send_replace(frame_seq);
        Ok(())
    }

    /// Safely reads a mapped BGRA scanout through a duplicated file descriptor.
    pub fn update_from_scanout_map(
        &self,
        fd: &BorrowedFd<'_>,
        width: u32,
        height: u32,
        stride: u32,
        offset: u64,
    ) -> Result<(), String> {
        let file = duplicate_file(fd)?;
        let packed = read_map_rows(&file, 0, 0, width, height, width, height, stride, offset)?;
        let mut guard = self.write_frame();
        self.publish(&mut guard, width, height, packed);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn update_rect_from_scanout_map(
        &self,
        fd: &BorrowedFd<'_>,
        frame_width: u32,
        frame_height: u32,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        stride: u32,
        offset: u64,
    ) -> Result<(), String> {
        let file = duplicate_file(fd)?;
        let packed = read_map_rows(&file, x, y, w, h, frame_width, frame_height, stride, offset)?;
        self.update_rect_bgra(x, y, w, h, w * 4, &packed)
    }

    /// Waits for sampled RGB changes relative to the framebuffer at call start.
    pub async fn wait_change(
        &self,
        rect: Option<[u32; 4]>,
        timeout_ms: u64,
        min_changed_pixels: u32,
        sample_step: u32,
    ) -> Result<WaitChangeResult, String> {
        let timeout_ms = timeout_ms.clamp(1, 30_000);
        let min_changed_pixels = min_changed_pixels.max(1);
        let sample_step = if sample_step == 0 {
            1
        } else {
            sample_step.clamp(1, 16)
        };
        let started = Instant::now();
        let deadline = tokio::time::Instant::from_std(started + Duration::from_millis(timeout_ms));
        self.active_waiters.fetch_add(1, Ordering::AcqRel);
        let _waiter_guard = ActiveWaiterGuard {
            counter: &self.active_waiters,
        };
        if let Some(notify) = self.refresh_notify.as_ref() {
            notify.notify_one();
        }
        // Refresh any stale cached frame before capturing the baseline when an
        // on-demand producer is attached (no-op for push-based BACKEND=dbus).
        self.request_refresh(Duration::from_millis(timeout_ms.min(500)))
            .await;
        let mut baseline = self.capture_wait_baseline(rect, sample_step)?;
        let mut changes = self.change_tx.subscribe();
        let mut latest_seq = baseline.as_ref().map_or(0, |b| b.frame_seq);
        let mut observed_changes = 0;

        loop {
            if let Some(current) = self.capture_wait_baseline(rect, sample_step)? {
                latest_seq = current.frame_seq;
                if let Some(base) = baseline.as_ref() {
                    let changed_pixels = count_changed_pixels(base, &current, sample_step);
                    observed_changes = changed_pixels;
                    if changed_pixels >= min_changed_pixels {
                        return Ok(WaitChangeResult {
                            changed: true,
                            frame_seq: latest_seq,
                            changed_pixels,
                            elapsed_ms: elapsed_ms(started),
                        });
                    }
                } else {
                    let changed_pixels = current.sampled_pixels(sample_step);
                    if changed_pixels >= min_changed_pixels {
                        return Ok(WaitChangeResult {
                            changed: true,
                            frame_seq: latest_seq,
                            changed_pixels,
                            elapsed_ms: elapsed_ms(started),
                        });
                    }
                    baseline = Some(current);
                }
            }

            let wait = async {
                loop {
                    if changes.changed().await.is_err() {
                        return;
                    }
                    let seq = *changes.borrow_and_update();
                    if seq != latest_seq {
                        return;
                    }
                }
            };
            if tokio::time::timeout_at(deadline, wait).await.is_err() {
                return Ok(WaitChangeResult {
                    changed: false,
                    frame_seq: latest_seq,
                    changed_pixels: observed_changes,
                    elapsed_ms: elapsed_ms(started),
                });
            }
        }
    }

    fn capture_wait_baseline(
        &self,
        rect: Option<[u32; 4]>,
        sample_step: u32,
    ) -> Result<Option<WaitBaseline>, String> {
        let guard = self.read_frame();
        let Some(frame) = guard.as_ref() else {
            return Ok(None);
        };
        let region = match rect {
            Some([x, y, w, h]) => {
                if w == 0 || h == 0 || x >= frame.width || y >= frame.height {
                    return Err(
                        "wait-change rect must be non-empty and inside the frame".to_string()
                    );
                }
                (x, y, w.min(frame.width - x), h.min(frame.height - y))
            }
            None => (0, 0, frame.width, frame.height),
        };
        let (x, y, w, h) = region;
        let sample_count = sample_grid_len(w, sample_step) * sample_grid_len(h, sample_step);
        let mut pixels = Vec::with_capacity(sample_count as usize * 3);
        for sy in (0..h).step_by(sample_step as usize) {
            for sx in (0..w).step_by(sample_step as usize) {
                let at = ((y + sy) * frame.width + (x + sx)) as usize * 4;
                pixels.extend_from_slice(&frame.pixels[at..at + 3]);
            }
        }
        Ok(Some(WaitBaseline {
            width: frame.width,
            height: frame.height,
            x,
            y,
            w,
            h,
            pixels,
            frame_seq: frame.frame_seq,
        }))
    }
}

#[derive(Debug)]
struct WaitBaseline {
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    pixels: Vec<u8>,
    frame_seq: u64,
}

impl WaitBaseline {
    fn sampled_pixels(&self, step: u32) -> u32 {
        sample_grid_len(self.w, step) * sample_grid_len(self.h, step)
    }
}

fn sample_grid_len(size: u32, step: u32) -> u32 {
    size.div_ceil(step)
}

fn count_changed_pixels(base: &WaitBaseline, current: &WaitBaseline, step: u32) -> u32 {
    if (base.width, base.height, base.x, base.y, base.w, base.h)
        != (
            current.width,
            current.height,
            current.x,
            current.y,
            current.w,
            current.h,
        )
    {
        return current.sampled_pixels(step);
    }
    base.pixels
        .as_chunks::<3>()
        .0
        .iter()
        .zip(current.pixels.as_chunks::<3>().0)
        .filter(|(a, b)| a != b)
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn validate_frame_geometry(
    width: u32,
    height: u32,
    stride: u32,
    src_len: usize,
) -> Result<(usize, usize), String> {
    if width == 0 || height == 0 {
        return Err("frame and rectangle dimensions must be non-zero".to_string());
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "row size overflow".to_string())?;
    if (stride as usize) < row_bytes {
        return Err(format!(
            "stride {stride} is smaller than width*4 {row_bytes}"
        ));
    }
    let packed_len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "frame size overflow".to_string())?;
    let required = (stride as usize)
        .checked_mul(height as usize - 1)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or_else(|| "source size overflow".to_string())?;
    if src_len < required {
        return Err(format!(
            "source has {src_len} bytes, requires at least {required}"
        ));
    }
    Ok((row_bytes, packed_len))
}

fn validate_crop(
    width: u32,
    height: u32,
    crop: Option<(u32, u32, u32, u32)>,
) -> Result<(u32, u32, u32, u32), String> {
    let Some((x, y, w, h)) = crop else {
        return Ok((0, 0, width, height));
    };
    if w == 0 || h == 0 || x >= width || y >= height {
        return Err("crop must be non-empty and start inside the frame".to_string());
    }
    Ok((x, y, w.min(width - x), h.min(height - y)))
}

fn duplicate_file(fd: &BorrowedFd<'_>) -> Result<File, String> {
    fd.try_clone_to_owned()
        .map(File::from)
        .map_err(|e| e.to_string())
}

#[allow(clippy::too_many_arguments)]
fn read_map_rows(
    file: &File,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    frame_width: u32,
    frame_height: u32,
    stride: u32,
    offset: u64,
) -> Result<Vec<u8>, String> {
    validate_frame_geometry(frame_width, frame_height, stride, usize::MAX)?;
    let x_end = x
        .checked_add(w)
        .ok_or_else(|| "mapped x overflow".to_string())?;
    let y_end = y
        .checked_add(h)
        .ok_or_else(|| "mapped y overflow".to_string())?;
    if w == 0 || h == 0 || x_end > frame_width || y_end > frame_height {
        return Err("mapped rectangle is empty or outside the frame".to_string());
    }
    let rect_row_bytes = w as usize * 4;
    let mut packed = vec![0u8; rect_row_bytes * h as usize];
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    for row in 0..h as usize {
        let at = offset
            .checked_add((y as usize + row) as u64 * u64::from(stride))
            .and_then(|v| v.checked_add(u64::from(x) * 4))
            .ok_or_else(|| "mapped read offset overflow".to_string())?;
        if at
            .checked_add(rect_row_bytes as u64)
            .is_none_or(|end| end > file_len)
        {
            return Err("mapped read exceeds backing file".to_string());
        }
        read_exact_at(
            file,
            &mut packed[row * rect_row_bytes..(row + 1) * rect_row_bytes],
            at,
        )?;
    }
    Ok(packed)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> Result<(), String> {
    while !buf.is_empty() {
        let n = file.read_at(buf, offset).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).to_string());
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Stateful safe tap for one console's inline and shared-memory display events.
#[derive(Debug)]
pub struct DisplayAutomationTap {
    hub: Arc<FrameSnapshotHub>,
    console_idx: u32,
    map: Option<MappedScanout>,
}

#[derive(Debug)]
struct MappedScanout {
    fd: std::os::fd::OwnedFd,
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
    pixman_format: u32,
}

impl DisplayAutomationTap {
    pub fn new(hub: Arc<FrameSnapshotHub>, console_idx: u32) -> Self {
        Self {
            hub,
            console_idx,
            map: None,
        }
    }

    pub fn observe(&mut self, event: &DisplayEvent) {
        let result = match event {
            DisplayEvent::ScanoutInline {
                console_idx,
                width,
                height,
                stride,
                pixman_format,
                data,
            } if *console_idx == self.console_idx => {
                self.map = None;
                update_full_pixman(&self.hub, *width, *height, *stride, *pixman_format, data)
            }
            DisplayEvent::UpdateInline {
                console_idx,
                x,
                y,
                width,
                height,
                stride,
                pixman_format,
                data,
            } if *console_idx == self.console_idx => update_inline_pixman(
                &self.hub,
                *x,
                *y,
                *width,
                *height,
                *stride,
                *pixman_format,
                data,
            ),
            DisplayEvent::ScanoutMap {
                console_idx,
                fd,
                offset,
                width,
                height,
                stride,
                pixman_format,
                ..
            } if *console_idx == self.console_idx => {
                let result = if is_native_xrgb_pixman(*pixman_format) {
                    self.hub.update_from_scanout_map(
                        &fd.as_fd(),
                        *width,
                        *height,
                        *stride,
                        u64::from(*offset),
                    )
                } else {
                    update_mapped_pixman(
                        &self.hub,
                        fd,
                        *width,
                        *height,
                        *stride,
                        *offset,
                        *pixman_format,
                    )
                };
                if result.is_ok() {
                    self.map = fd.try_clone().ok().map(|fd| MappedScanout {
                        fd,
                        offset: *offset,
                        width: *width,
                        height: *height,
                        stride: *stride,
                        pixman_format: *pixman_format,
                    });
                }
                result
            }
            DisplayEvent::UpdateMap {
                console_idx,
                x,
                y,
                width,
                height,
            } if *console_idx == self.console_idx => {
                let Some(map) = self.map.as_ref() else {
                    return;
                };
                update_mapped_rect(&self.hub, map, *x, *y, *width, *height)
            }
            _ => return,
        };
        if let Err(err) = result {
            debug!(target: "automation", err = %err, "display tap skipped an update");
        }
    }
}

fn update_full_pixman(
    hub: &FrameSnapshotHub,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    src: &[u8],
) -> Result<(), String> {
    if is_native_xrgb_pixman(format) {
        return hub.update_full_bgra(width, height, stride, src);
    }
    let packed = convert_packed_pixman(width, height, stride, format, src)?;
    hub.update_full_bgra(width, height, width * 4, &packed)
}

#[allow(clippy::too_many_arguments)]
fn update_inline_pixman(
    hub: &FrameSnapshotHub,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    stride: u32,
    format: u32,
    src: &[u8],
) -> Result<(), String> {
    if w <= 0 || h <= 0 {
        return Ok(());
    }
    let Some((frame_width, frame_height)) = hub.dimensions() else {
        return Ok(());
    };
    let Some((cx, cy, cw, ch, src_x, src_y)) =
        clip_rect(x, y, w as u32, h as u32, frame_width, frame_height)
    else {
        return Ok(());
    };
    let clipped = extract_rect(src, w as u32, h as u32, stride, src_x, src_y, cw, ch)?;
    if is_native_xrgb_pixman(format) {
        hub.update_rect_bgra(cx, cy, cw, ch, cw * 4, &clipped)
    } else {
        let converted = convert_packed_pixman(cw, ch, cw * 4, format, &clipped)?;
        hub.update_rect_bgra(cx, cy, cw, ch, cw * 4, &converted)
    }
}

fn clip_rect(
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    frame_w: u32,
    frame_h: u32,
) -> Option<(u32, u32, u32, u32, u32, u32)> {
    let x0 = i64::from(x).max(0);
    let y0 = i64::from(y).max(0);
    let x1 = (i64::from(x) + i64::from(w)).min(i64::from(frame_w));
    let y1 = (i64::from(y) + i64::from(h)).min(i64::from(frame_h));
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((
        x0 as u32,
        y0 as u32,
        (x1 - x0) as u32,
        (y1 - y0) as u32,
        (x0 - i64::from(x)) as u32,
        (y0 - i64::from(y)) as u32,
    ))
}

#[allow(clippy::too_many_arguments)]
fn extract_rect(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    stride: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
) -> Result<Vec<u8>, String> {
    validate_frame_geometry(src_w, src_h, stride, src.len())?;
    if x.checked_add(w).is_none_or(|end| end > src_w)
        || y.checked_add(h).is_none_or(|end| end > src_h)
    {
        return Err("clipped source rectangle is out of bounds".to_string());
    }
    let row_bytes = w as usize * 4;
    let mut out = vec![0u8; row_bytes * h as usize];
    for row in 0..h as usize {
        let start = (y as usize + row) * stride as usize + x as usize * 4;
        out[row * row_bytes..(row + 1) * row_bytes].copy_from_slice(&src[start..start + row_bytes]);
    }
    Ok(out)
}

fn convert_packed_pixman(
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    src: &[u8],
) -> Result<Vec<u8>, String> {
    let (row_bytes, packed_len) = validate_frame_geometry(width, height, stride, src.len())?;
    if !matches!(
        format,
        PIXMAN_B8G8R8X8 | PIXMAN_B8G8R8A8 | PIXMAN_R8G8B8X8 | PIXMAN_R8G8B8A8
    ) {
        return Err(format!("unsupported pixman format 0x{format:x}"));
    }
    let mut out = vec![0u8; packed_len];
    for row in 0..height as usize {
        let src_row = &src[row * stride as usize..row * stride as usize + row_bytes];
        let dst_row = &mut out[row * row_bytes..(row + 1) * row_bytes];
        for (sp, dp) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            match format {
                PIXMAN_B8G8R8X8 | PIXMAN_B8G8R8A8 => {
                    *dp = [sp[3], sp[2], sp[1], 0xFF];
                }
                PIXMAN_R8G8B8X8 | PIXMAN_R8G8B8A8 => {
                    *dp = [sp[1], sp[2], sp[3], 0xFF];
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(out)
}

fn update_mapped_pixman(
    hub: &FrameSnapshotHub,
    fd: &std::os::fd::OwnedFd,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    format: u32,
) -> Result<(), String> {
    let file = duplicate_file(&fd.as_fd())?;
    let packed = read_map_rows(
        &file,
        0,
        0,
        width,
        height,
        width,
        height,
        stride,
        u64::from(offset),
    )?;
    let converted = convert_packed_pixman(width, height, width * 4, format, &packed)?;
    hub.update_full_bgra(width, height, width * 4, &converted)
}

fn update_mapped_rect(
    hub: &FrameSnapshotHub,
    map: &MappedScanout,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) -> Result<(), String> {
    if w <= 0 || h <= 0 {
        return Ok(());
    }
    let Some((cx, cy, cw, ch, _, _)) = clip_rect(x, y, w as u32, h as u32, map.width, map.height)
    else {
        return Ok(());
    };
    if is_native_xrgb_pixman(map.pixman_format) {
        hub.update_rect_from_scanout_map(
            &map.fd.as_fd(),
            map.width,
            map.height,
            cx,
            cy,
            cw,
            ch,
            map.stride,
            u64::from(map.offset),
        )
    } else {
        let file = duplicate_file(&map.fd.as_fd())?;
        let packed = read_map_rows(
            &file,
            cx,
            cy,
            cw,
            ch,
            map.width,
            map.height,
            map.stride,
            u64::from(map.offset),
        )?;
        let converted = convert_packed_pixman(cw, ch, cw * 4, map.pixman_format, &packed)?;
        hub.update_rect_bgra(cx, cy, cw, ch, cw * 4, &converted)
    }
}

/// Encodes 24-bit RGB PNG with zlib stored deflate blocks and no dependencies.
pub fn encode_png(
    width: u32,
    height: u32,
    bgra: &[u8],
    crop: Option<(u32, u32, u32, u32)>,
    scale: u32,
) -> Result<Vec<u8>, String> {
    if !matches!(scale, 1 | 2 | 4) {
        return Err("scale must be one of 1, 2, or 4".to_string());
    }
    if width == 0 || height == 0 {
        return Err("PNG dimensions must be non-zero".to_string());
    }
    let (x, y, w, h) = validate_crop(width, height, crop)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(4))
        .ok_or_else(|| "framebuffer size overflow".to_string())?;
    if bgra.len() != expected {
        return Err(format!(
            "BGRA buffer has {} bytes, expected {expected}",
            bgra.len()
        ));
    }
    let out_w = w.div_ceil(scale);
    let out_h = h.div_ceil(scale);
    let scanline_bytes = out_w as usize * 3 + 1;
    let mut raw = Vec::with_capacity(scanline_bytes * out_h as usize);
    for dy in 0..out_h {
        raw.push(0);
        let sy = y + dy * scale;
        for dx in 0..out_w {
            let sx = x + dx * scale;
            let at = (sy * width + sx) as usize * 4;
            raw.extend_from_slice(&[bgra[at + 2], bgra[at + 1], bgra[at]]);
        }
    }

    let zlib = encode_zlib_stored(&raw);
    let mut png = Vec::with_capacity(zlib.len() + 57);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&out_w.to_be_bytes());
    ihdr.extend_from_slice(&out_h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut png, *b"IDAT", &zlib)?;
    push_png_chunk(&mut png, *b"IEND", &[])?;
    Ok(png)
}

fn encode_zlib_stored(raw: &[u8]) -> Vec<u8> {
    let blocks = raw.len().div_ceil(65_535).max(1);
    let mut out = Vec::with_capacity(raw.len() + blocks * 5 + 6);
    out.extend_from_slice(&[0x78, 0x01]);
    if raw.is_empty() {
        out.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    } else {
        for (index, block) in raw.chunks(65_535).enumerate() {
            out.push(u8::from(index + 1 == blocks));
            let len = block.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(block);
        }
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

fn adler32(bytes: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in bytes {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) -> Result<(), String> {
    let len = u32::try_from(data.len()).map_err(|_| "PNG chunk exceeds u32::MAX".to_string())?;
    out.extend_from_slice(&len.to_be_bytes());
    let crc_start = out.len();
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[crc_start..]);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}

// ---------------------------------------------------------------------------
// Input actions
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ApiError {
    status: u16,
    message: String,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        Self {
            status: 503,
            message: message.into(),
        }
    }
}

fn default_move_steps() -> u32 {
    1
}

fn default_drag_steps() -> u32 {
    12
}

fn default_drag_duration() -> u64 {
    120
}

fn default_key_hold() -> u64 {
    20
}

fn default_key_action() -> String {
    "tap".to_string()
}

fn default_type_delay() -> u64 {
    8
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseMoveRequest {
    x: u32,
    y: u32,
    #[serde(default = "default_move_steps")]
    steps: u32,
    #[serde(default)]
    duration_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseClickRequest {
    x: Option<u32>,
    y: Option<u32>,
    button: Option<String>,
    count: Option<u32>,
    hold_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseDragRequest {
    from: [u32; 2],
    to: [u32; 2],
    button: Option<String>,
    #[serde(default = "default_drag_steps")]
    steps: u32,
    #[serde(default = "default_drag_duration")]
    duration_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseScrollRequest {
    x: Option<u32>,
    y: Option<u32>,
    dx: Option<i32>,
    dy: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseRelRequest {
    dx: f64,
    dy: f64,
    button: Option<String>,
    pressed: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyboardKeyRequest {
    key: String,
    #[serde(default = "default_key_action")]
    action: String,
    #[serde(default)]
    modifiers: Vec<String>,
    #[serde(default = "default_key_hold")]
    hold_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyboardTypeRequest {
    text: String,
    #[serde(default = "default_type_delay")]
    key_delay_ms: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitChangeRequest {
    rect: Option<[u32; 4]>,
    timeout_ms: Option<u64>,
    min_changed_pixels: Option<u32>,
    sample_step: Option<u32>,
}

#[derive(Debug)]
enum Action {
    Move(MouseMoveRequest),
    Click(MouseClickRequest),
    Drag(MouseDragRequest),
    Scroll(MouseScrollRequest),
    Rel(MouseRelRequest),
    Key(KeyboardKeyRequest),
    Type(KeyboardTypeRequest),
    Sleep(u64),
    WaitChange(WaitChangeRequest),
    ReleaseAll,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BatchAction {
    Move(MouseMoveRequest),
    Click(MouseClickRequest),
    Drag(MouseDragRequest),
    Scroll(MouseScrollRequest),
    Rel(MouseRelRequest),
    Key(KeyboardKeyRequest),
    Type(KeyboardTypeRequest),
    Sleep { ms: u64 },
    WaitChange(WaitChangeRequest),
    ReleaseAll,
}

impl From<BatchAction> for Action {
    fn from(action: BatchAction) -> Self {
        match action {
            BatchAction::Move(v) => Self::Move(v),
            BatchAction::Click(v) => Self::Click(v),
            BatchAction::Drag(v) => Self::Drag(v),
            BatchAction::Scroll(v) => Self::Scroll(v),
            BatchAction::Rel(v) => Self::Rel(v),
            BatchAction::Key(v) => Self::Key(v),
            BatchAction::Type(v) => Self::Type(v),
            BatchAction::Sleep { ms } => Self::Sleep(ms),
            BatchAction::WaitChange(v) => Self::WaitChange(v),
            BatchAction::ReleaseAll => Self::ReleaseAll,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchRequest {
    actions: Vec<BatchAction>,
}

#[derive(Debug, Clone, Copy)]
struct CursorState {
    x: f64,
    y: f64,
}

#[derive(Debug)]
struct InputController {
    tx: mpsc::Sender<InputEvent>,
    cursor: Mutex<CursorState>,
    fallback_width: u32,
    fallback_height: u32,
}

impl InputController {
    fn dimensions(&self, hub: &FrameSnapshotHub) -> (u32, u32) {
        hub.dimensions()
            .unwrap_or((self.fallback_width, self.fallback_height))
    }

    async fn send(&self, event: InputEvent) -> Result<(), ApiError> {
        self.tx
            .send(event)
            .await
            .map_err(|_| ApiError::unavailable("QEMU input channel is closed"))
    }

    async fn send_motion(
        &self,
        cursor: &mut CursorState,
        hub: &FrameSnapshotHub,
        x: f64,
        y: f64,
    ) -> Result<(), ApiError> {
        let (width, height) = self.dimensions(hub);
        let x = x.clamp(0.0, f64::from(width.saturating_sub(1)));
        let y = y.clamp(0.0, f64::from(height.saturating_sub(1)));
        self.send(InputEvent::PointerMotionAbs {
            console_idx: 0,
            x,
            y,
            surface_w: width,
            surface_h: height,
        })
        .await?;
        cursor.x = x;
        cursor.y = y;
        Ok(())
    }

    async fn move_smooth(
        &self,
        cursor: &mut CursorState,
        hub: &FrameSnapshotHub,
        x: u32,
        y: u32,
        steps: u32,
        duration_ms: u64,
    ) -> Result<(), ApiError> {
        if !(1..=256).contains(&steps) {
            return Err(ApiError::bad_request("steps must be between 1 and 256"));
        }
        if duration_ms > 5000 {
            return Err(ApiError::bad_request("duration_ms must be at most 5000"));
        }
        let start = *cursor;
        let delay = Duration::from_millis(duration_ms) / steps;
        for step in 1..=steps {
            let t = f64::from(step) / f64::from(steps);
            let px = start.x + (f64::from(x) - start.x) * t;
            let py = start.y + (f64::from(y) - start.y) * t;
            self.send_motion(cursor, hub, px, py).await?;
            if duration_ms > 0 && step < steps {
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    async fn execute(
        &self,
        cursor: &mut CursorState,
        hub: &Arc<FrameSnapshotHub>,
        action: Action,
    ) -> Result<Value, ApiError> {
        match action {
            Action::Move(req) => {
                self.move_smooth(cursor, hub, req.x, req.y, req.steps, req.duration_ms)
                    .await?;
                Ok(json!({"ok": true, "x": cursor.x, "y": cursor.y}))
            }
            Action::Click(req) => {
                let button = parse_button(req.button.as_deref().unwrap_or("left"))?;
                let count = req.count.unwrap_or(1);
                if !(1..=5).contains(&count) {
                    return Err(ApiError::bad_request("count must be between 1 and 5"));
                }
                let hold_ms = req.hold_ms.unwrap_or(25);
                if hold_ms > 5000 {
                    return Err(ApiError::bad_request("hold_ms must be at most 5000"));
                }
                if req.x.is_some() || req.y.is_some() {
                    let x = req.x.unwrap_or(cursor.x as u32);
                    let y = req.y.unwrap_or(cursor.y as u32);
                    self.move_smooth(cursor, hub, x, y, 1, 0).await?;
                }
                for _ in 0..count {
                    self.send(InputEvent::PointerButton {
                        console_idx: 0,
                        linux_button: button,
                        pressed: true,
                    })
                    .await?;
                    if hold_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                    }
                    self.send(InputEvent::PointerButton {
                        console_idx: 0,
                        linux_button: button,
                        pressed: false,
                    })
                    .await?;
                }
                Ok(json!({"ok": true, "count": count, "button": button}))
            }
            Action::Drag(req) => {
                if !(1..=256).contains(&req.steps) {
                    return Err(ApiError::bad_request("steps must be between 1 and 256"));
                }
                if req.duration_ms > 5000 {
                    return Err(ApiError::bad_request("duration_ms must be at most 5000"));
                }
                let button = parse_button(req.button.as_deref().unwrap_or("left"))?;
                self.move_smooth(cursor, hub, req.from[0], req.from[1], 1, 0)
                    .await?;
                self.send(InputEvent::PointerButton {
                    console_idx: 0,
                    linux_button: button,
                    pressed: true,
                })
                .await?;
                let moved = self
                    .move_smooth(
                        cursor,
                        hub,
                        req.to[0],
                        req.to[1],
                        req.steps,
                        req.duration_ms,
                    )
                    .await;
                let released = self
                    .send(InputEvent::PointerButton {
                        console_idx: 0,
                        linux_button: button,
                        pressed: false,
                    })
                    .await;
                moved?;
                released?;
                Ok(json!({"ok": true, "x": cursor.x, "y": cursor.y}))
            }
            Action::Scroll(req) => {
                if req.x.is_some() || req.y.is_some() {
                    let x = req.x.unwrap_or(cursor.x as u32);
                    let y = req.y.unwrap_or(cursor.y as u32);
                    self.move_smooth(cursor, hub, x, y, 1, 0).await?;
                }
                let vertical_steps = req.dy.unwrap_or(0);
                let horizontal_steps = req.dx.unwrap_or(0);
                self.send(InputEvent::PointerAxis {
                    console_idx: 0,
                    vertical_steps,
                    horizontal_steps,
                })
                .await?;
                Ok(json!({"ok": true}))
            }
            Action::Rel(req) => {
                if !req.dx.is_finite() || !req.dy.is_finite() {
                    return Err(ApiError::bad_request("dx and dy must be finite numbers"));
                }
                if req.pressed.is_some() && req.button.is_none() {
                    return Err(ApiError::bad_request("pressed requires a button"));
                }
                let button = req.button.as_deref().map(parse_button).transpose()?;
                self.send(InputEvent::PointerMotionRel {
                    console_idx: 0,
                    dx: req.dx,
                    dy: req.dy,
                })
                .await?;
                if let Some(button) = button {
                    self.send(InputEvent::PointerButton {
                        console_idx: 0,
                        linux_button: button,
                        pressed: req.pressed.unwrap_or(true),
                    })
                    .await?;
                }
                Ok(json!({"ok": true}))
            }
            Action::Key(req) => {
                let code = parse_key_code(&req.key)?;
                let action = req.action.to_ascii_lowercase();
                if req.hold_ms > 5000 {
                    return Err(ApiError::bad_request("hold_ms must be at most 5000"));
                }
                match action.as_str() {
                    "down" | "up" => {
                        if !req.modifiers.is_empty() {
                            return Err(ApiError::bad_request(
                                "modifiers are only supported with action=tap",
                            ));
                        }
                        self.send(InputEvent::Key {
                            evdev_code: code,
                            pressed: action == "down",
                        })
                        .await?;
                    }
                    "tap" => {
                        let modifiers = req
                            .modifiers
                            .iter()
                            .map(|name| parse_modifier(name))
                            .collect::<Result<Vec<_>, _>>()?;
                        for &modifier in &modifiers {
                            self.send(InputEvent::Key {
                                evdev_code: modifier,
                                pressed: true,
                            })
                            .await?;
                        }
                        self.send(InputEvent::Key {
                            evdev_code: code,
                            pressed: true,
                        })
                        .await?;
                        if req.hold_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(req.hold_ms)).await;
                        }
                        self.send(InputEvent::Key {
                            evdev_code: code,
                            pressed: false,
                        })
                        .await?;
                        for &modifier in modifiers.iter().rev() {
                            self.send(InputEvent::Key {
                                evdev_code: modifier,
                                pressed: false,
                            })
                            .await?;
                        }
                    }
                    _ => return Err(ApiError::bad_request("action must be tap, down, or up")),
                }
                Ok(json!({"ok": true, "evdev_code": code}))
            }
            Action::Type(req) => {
                if req.text.len() > MAX_TYPE_BYTES {
                    return Err(ApiError::bad_request("text must be at most 4096 bytes"));
                }
                let keys = ascii_type_plan(&req.text)?;
                let delay = Duration::from_millis(req.key_delay_ms.min(500));
                for (index, (code, shift)) in keys.iter().copied().enumerate() {
                    if shift {
                        self.send(InputEvent::Key {
                            evdev_code: 42,
                            pressed: true,
                        })
                        .await?;
                    }
                    self.send(InputEvent::Key {
                        evdev_code: code,
                        pressed: true,
                    })
                    .await?;
                    self.send(InputEvent::Key {
                        evdev_code: code,
                        pressed: false,
                    })
                    .await?;
                    if shift {
                        self.send(InputEvent::Key {
                            evdev_code: 42,
                            pressed: false,
                        })
                        .await?;
                    }
                    if delay > Duration::ZERO && index + 1 < keys.len() {
                        tokio::time::sleep(delay).await;
                    }
                }
                Ok(json!({"ok": true, "characters": keys.len()}))
            }
            Action::Sleep(ms) => {
                if ms > 10_000 {
                    return Err(ApiError::bad_request("sleep must be at most 10000 ms"));
                }
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(json!({"ok": true, "slept_ms": ms}))
            }
            Action::WaitChange(req) => {
                let result = hub
                    .wait_change(
                        req.rect,
                        req.timeout_ms.unwrap_or(5000),
                        req.min_changed_pixels.unwrap_or(1),
                        req.sample_step.unwrap_or(1),
                    )
                    .await
                    .map_err(ApiError::bad_request)?;
                Ok(serde_json::to_value(result).expect("wait result serializes"))
            }
            Action::ReleaseAll => {
                self.send(InputEvent::ReleaseAll).await?;
                Ok(json!({"ok": true}))
            }
        }
    }
}

fn parse_button(name: &str) -> Result<u32, ApiError> {
    match name.trim().to_ascii_lowercase().as_str() {
        "left" => Ok(0x110),
        "right" => Ok(0x111),
        "middle" => Ok(0x112),
        "side" | "back" => Ok(0x113),
        "extra" | "forward" => Ok(0x114),
        _ => Err(ApiError::bad_request(
            "button must be left, right, middle, side/back, or extra/forward",
        )),
    }
}

fn parse_modifier(name: &str) -> Result<u32, ApiError> {
    let code = parse_key_code(name)?;
    if matches!(code, 29 | 97 | 42 | 54 | 56 | 100 | 125 | 126) {
        Ok(code)
    } else {
        Err(ApiError::bad_request(format!("{name:?} is not a modifier")))
    }
}

fn parse_key_code(name: &str) -> Result<u32, ApiError> {
    let normalized = name.trim().to_ascii_lowercase();
    if let Some(raw) = normalized.strip_prefix("evdev:") {
        return raw
            .parse::<u32>()
            .map_err(|_| ApiError::bad_request("raw key must be evdev:<u32>"));
    }
    if let Some(f) = normalized.strip_prefix('f')
        && let Ok(n) = f.parse::<u32>()
    {
        return match n {
            1..=10 => Ok(58 + n),
            11 | 12 => Ok(76 + n),
            13..=24 => Ok(170 + n),
            _ => Err(ApiError::bad_request(
                "function keys must be f1 through f24",
            )),
        };
    }
    if normalized.len() == 1 {
        let ch = normalized.as_bytes()[0];
        if ch.is_ascii_lowercase() {
            const LETTERS: [u32; 26] = [
                30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22,
                47, 17, 45, 21, 44,
            ];
            return Ok(LETTERS[(ch - b'a') as usize]);
        }
        if ch.is_ascii_digit() {
            return Ok(if ch == b'0' {
                11
            } else {
                1 + u32::from(ch - b'0')
            });
        }
    }
    let code = match normalized.as_str() {
        "enter" | "return" => 28,
        "esc" | "escape" => 1,
        "tab" => 15,
        "backspace" => 14,
        "delete" | "del" => 111,
        "insert" | "ins" => 110,
        "space" => 57,
        "up" => 103,
        "down" => 108,
        "left" => 105,
        "right" => 106,
        "home" => 102,
        "end" => 107,
        "pageup" | "pgup" => 104,
        "pagedown" | "pgdn" => 109,
        "capslock" => 58,
        "numlock" => 69,
        "scrolllock" => 70,
        "printscreen" | "prtsc" => 99,
        "pause" => 119,
        "menu" | "compose" => 127,
        "ctrl" | "lctrl" => 29,
        "rctrl" => 97,
        "shift" | "lshift" => 42,
        "rshift" => 54,
        "alt" | "option" | "lalt" => 56,
        "ralt" => 100,
        "meta" | "cmd" | "command" | "win" | "super" | "lmeta" => 125,
        "rmeta" => 126,
        "minus" => 12,
        "equal" => 13,
        "leftbrace" => 26,
        "rightbrace" => 27,
        "backslash" => 43,
        "semicolon" => 39,
        "apostrophe" => 40,
        "grave" => 41,
        "comma" => 51,
        "dot" | "period" => 52,
        "slash" => 53,
        _ => return Err(ApiError::bad_request(format!("unsupported key {name:?}"))),
    };
    Ok(code)
}

fn ascii_type_plan(text: &str) -> Result<Vec<(u32, bool)>, ApiError> {
    let mut out = Vec::with_capacity(text.len());
    for (index, ch) in text.bytes().enumerate() {
        let Some((dom, shift)) = crate::keymap::ascii_text_key(ch) else {
            let printable = text.chars().nth(index).unwrap_or('\u{FFFD}');
            return Err(ApiError::bad_request(format!(
                "unsupported character {printable:?} at byte {index}; only US-QWERTY ASCII, newline, and tab are supported"
            )));
        };
        let name = if let Some(letter) = dom.strip_prefix("Key") {
            letter.to_ascii_lowercase()
        } else if let Some(digit) = dom.strip_prefix("Digit") {
            digit.to_string()
        } else {
            match dom {
                "Enter" => "enter",
                "Tab" => "tab",
                "Space" => "space",
                "Minus" => "minus",
                "Equal" => "equal",
                "Comma" => "comma",
                "Period" => "period",
                "Slash" => "slash",
                "Quote" => "apostrophe",
                "Semicolon" => "semicolon",
                "BracketLeft" => "leftbrace",
                "BracketRight" => "rightbrace",
                "Backslash" => "backslash",
                "Backquote" => "grave",
                _ => return Err(ApiError::bad_request("unsupported ASCII key mapping")),
            }
            .to_string()
        };
        out.push((parse_key_code(&name)?, shift));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// HTTP/1.1 server
// ---------------------------------------------------------------------------

/// Validated subset of runtime configuration used by the automation server.
#[derive(Clone)]
pub struct AutomationServerConfig {
    pub socket: Option<PathBuf>,
    pub listen: Option<String>,
    pub token: Option<String>,
    pub backend: Backend,
    pub default_input_transport: &'static str,
    pub display_width: u32,
    pub display_height: u32,
}

impl AutomationServerConfig {
    pub fn from_config(config: &Config) -> Self {
        Self {
            socket: config.automation_socket.clone(),
            listen: config.automation_listen.clone(),
            token: config.automation_token.clone(),
            backend: config.backend,
            default_input_transport: match config.backend {
                Backend::DBus => "qemu-dbus",
                Backend::Rdp => "x11-xtest",
            },
            display_width: config.display_width,
            display_height: config.display_height,
        }
    }
}

#[derive(Debug)]
struct ServerState {
    config: AutomationServerConfig,
    hub: Arc<FrameSnapshotHub>,
    input: InputController,
    usb_input: Option<Arc<UsbRedirInput>>,
}

impl std::fmt::Debug for AutomationServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutomationServerConfig")
            .field("socket", &self.socket)
            .field("listen", &self.listen)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("backend", &self.backend)
            .field("default_input_transport", &self.default_input_transport)
            .field("display_width", &self.display_width)
            .field("display_height", &self.display_height)
            .finish()
    }
}

/// Runs all configured listeners until shutdown. With no listener configured,
/// this returns immediately without spawning a task or touching the framebuffer.
pub async fn run_server(
    config: AutomationServerConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    usb_input: Option<Arc<UsbRedirInput>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    if config.socket.is_none() && config.listen.is_none() {
        return Ok(());
    }
    if config.listen.is_some() && config.token.as_deref().is_none_or(|token| token.is_empty()) {
        return Err("automation TCP requires a non-empty bearer token".to_string());
    }
    let state = Arc::new(ServerState {
        input: InputController {
            tx: input_tx,
            cursor: Mutex::new(CursorState { x: 0.0, y: 0.0 }),
            fallback_width: config.display_width,
            fallback_height: config.display_height,
        },
        config,
        hub,
        usb_input,
    });

    let unix = async {
        if let Some(path) = state.config.socket.as_deref() {
            let listener = bind_unix_listener(path).await?;
            info!(target: "automation", path = %path.display(), "automation Unix socket listening (mode 0600)");
            run_unix_listener(listener, Arc::clone(&state), shutdown.clone()).await;
        }
        Ok::<(), String>(())
    };
    let tcp = async {
        if let Some(address) = state.config.listen.as_deref() {
            let listener = TcpListener::bind(address)
                .await
                .map_err(|e| format!("bind automation TCP {address:?}: {e}"))?;
            info!(target: "automation", address, "automation TCP listening with required Bearer authentication");
            run_tcp_listener(listener, Arc::clone(&state), shutdown.clone()).await;
        }
        Ok::<(), String>(())
    };
    tokio::try_join!(unix, tcp).map(|_| ())
}

async fn bind_unix_listener(path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("create automation socket parent {}: {e}", parent.display()))?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                return Err(format!(
                    "refusing to replace non-socket automation path {}",
                    path.display()
                ));
            }
            std::fs::remove_file(path)
                .map_err(|e| format!("remove stale automation socket {}: {e}", path.display()))?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("inspect automation socket {}: {e}", path.display())),
    }
    let listener = UnixListener::bind(path)
        .map_err(|e| format!("bind automation Unix socket {}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 automation socket {}: {e}", path.display()))?;
    Ok(listener)
}

async fn automation_shutdown(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|v| *v).await;
}

async fn run_unix_listener(
    listener: UnixListener,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = automation_shutdown(&mut shutdown) => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let state = Arc::clone(&state);
                    connections.spawn(async move { serve_connection(stream, Transport::Unix, state).await });
                }
                Err(err) => {
                    warn!(target: "automation", err = %err, "automation Unix accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

async fn run_tcp_listener(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = automation_shutdown(&mut shutdown) => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    let state = Arc::clone(&state);
                    connections.spawn(async move { serve_connection(stream, Transport::Tcp, state).await });
                    debug!(target: "automation", %peer, "automation TCP client connected");
                }
                Err(err) => {
                    warn!(target: "automation", err = %err, "automation TCP accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    connections.abort_all();
    while connections.join_next().await.is_some() {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transport {
    Unix,
    Tcp,
}

async fn serve_connection<S>(mut stream: S, transport: Transport, state: Arc<ServerState>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = match read_request(&mut stream).await {
        Ok(request) => {
            if transport == Transport::Tcp && !authorized(&request, state.config.token.as_deref()) {
                json_error(401, "missing or invalid Authorization: Bearer token")
            } else {
                route_request(request, &state).await
            }
        }
        Err(err) => json_error(err.status, err.message),
    };
    if let Err(err) = write_response(&mut stream, response).await {
        debug!(target: "automation", err = %err, "automation response write failed");
    }
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Request {
    fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T, ApiError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON request body: {e}")))
    }
}

async fn read_request<S>(stream: &mut S) -> Result<Request, ApiError>
where
    S: AsyncRead + Unpin,
{
    tokio::time::timeout(REQUEST_TIMEOUT, read_request_inner(stream))
        .await
        .map_err(|_| ApiError::bad_request("request read timed out"))?
}

async fn read_request_inner<S>(stream: &mut S) -> Result<Request, ApiError>
where
    S: AsyncRead + Unpin,
{
    let mut buffer = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(pos) = find_subslice(&buffer, b"\r\n\r\n") {
            let end = pos + 4;
            if end > MAX_HEADER_BYTES {
                return Err(payload_too_large("HTTP headers exceed 16 KiB"));
            }
            break end;
        }
        if buffer.len() >= MAX_HEADER_BYTES {
            return Err(payload_too_large("HTTP headers exceed 16 KiB"));
        }
        let mut chunk = [0u8; 2048];
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| ApiError::bad_request(format!("request read failed: {e}")))?;
        if n == 0 {
            return Err(ApiError::bad_request(
                "connection closed before complete headers",
            ));
        }
        buffer.extend_from_slice(&chunk[..n]);
    };

    let head = std::str::from_utf8(&buffer[..header_end - 4])
        .map_err(|_| ApiError::bad_request("HTTP headers must be valid UTF-8"))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ApiError::bad_request("malformed HTTP request line"));
    };
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(ApiError::bad_request(
            "only HTTP/1.0 and HTTP/1.1 are supported",
        ));
    }
    let mut headers = HashMap::new();
    for line in lines {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| ApiError::bad_request("malformed HTTP header"))?;
        if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7F) {
            return Err(ApiError::bad_request("invalid HTTP header name"));
        }
        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }
    if headers.contains_key("transfer-encoding") {
        return Err(ApiError::bad_request("Transfer-Encoding is not supported"));
    }
    let content_length = match headers.get("content-length") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| ApiError::bad_request("invalid Content-Length"))?,
        None => 0,
    };
    if content_length > MAX_BODY_BYTES {
        return Err(payload_too_large("request body exceeds 256 KiB"));
    }
    let mut body = buffer[header_end..].to_vec();
    if body.len() > content_length {
        body.truncate(content_length);
    }
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let mut chunk = vec![0u8; remaining.min(8192)];
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|e| ApiError::bad_request(format!("request body read failed: {e}")))?;
        if n == 0 {
            return Err(ApiError::bad_request(
                "connection closed during request body",
            ));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let (path, query) = parse_target(target)?;
    Ok(Request {
        method: method.to_string(),
        path,
        query,
        headers,
        body,
    })
}

fn payload_too_large(message: impl Into<String>) -> ApiError {
    ApiError {
        status: 413,
        message: message.into(),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_target(target: &str) -> Result<(String, HashMap<String, String>), ApiError> {
    if !target.starts_with('/') || target.contains('#') {
        return Err(ApiError::bad_request(
            "request target must be an origin-form path",
        ));
    }
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let mut query = HashMap::new();
    if !raw_query.is_empty() {
        for pair in raw_query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode(key)?;
            if query.insert(key, percent_decode(value)?).is_some() {
                return Err(ApiError::bad_request("duplicate query parameter"));
            }
        }
    }
    Ok((path.to_string(), query))
}

fn percent_decode(raw: &str) -> Result<String, ApiError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3])
                    .map_err(|_| ApiError::bad_request("invalid query escape"))?;
                let value = u8::from_str_radix(hex, 16)
                    .map_err(|_| ApiError::bad_request("invalid query escape"))?;
                out.push(value);
                index += 3;
            }
            b'%' => return Err(ApiError::bad_request("truncated query escape")),
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| ApiError::bad_request("query must be valid UTF-8"))
}

fn constant_time_eq(actual: &[u8], expected: &[u8]) -> bool {
    let mut difference = actual.len() ^ expected.len();
    let len = actual.len().max(expected.len());
    for index in 0..len {
        let a = actual.get(index).copied().unwrap_or(0);
        let b = expected.get(index).copied().unwrap_or(0);
        difference |= usize::from(a ^ b);
    }
    difference == 0
}

fn authorized(request: &Request, token: Option<&str>) -> bool {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return false;
    };
    let Some(actual) = request.headers.get("authorization") else {
        return false;
    };
    let expected = format!("Bearer {token}");
    constant_time_eq(actual.as_bytes(), expected.as_bytes())
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    extra_headers: Vec<(String, String)>,
}

fn json_response(status: u16, value: Value) -> HttpResponse {
    HttpResponse {
        status,
        content_type: "application/json",
        body: serde_json::to_vec(&value)
            .unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec()),
        extra_headers: Vec::new(),
    }
}

fn json_error(status: u16, message: impl Into<String>) -> HttpResponse {
    json_response(status, json!({"error": message.into()}))
}

fn api_error(err: ApiError) -> HttpResponse {
    json_error(err.status, err.message)
}

async fn write_response<S>(stream: &mut S, response: HttpResponse) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let reason = match response.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n",
        response.status,
        reason,
        response.content_type,
        response.body.len()
    );
    for (name, value) in response.extra_headers {
        head.push_str(&name);
        head.push_str(": ");
        head.push_str(&value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&response.body).await?;
    stream.shutdown().await
}

async fn route_request(request: Request, state: &Arc<ServerState>) -> HttpResponse {
    match route_inner(&request, state).await {
        Ok(response) => response,
        Err(err) => api_error(err),
    }
}

async fn route_inner(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let method = request.method.as_str();
    let path = request.path.as_str();
    match (method, path) {
        ("GET", "/api/v1/info") => {
            let ready = state
                .usb_input
                .as_ref()
                .is_some_and(|input| input.is_ready());
            let (width, height) = state
                .hub
                .dimensions()
                .unwrap_or((state.config.display_width, state.config.display_height));
            let frame_age_ms = state
                .hub
                .frame_age()
                .map(|age| u64::try_from(age.as_millis()).unwrap_or(u64::MAX));
            Ok(json_response(
                200,
                json!({
                    "width": width,
                    "height": height,
                    "backend": state.config.backend.as_str(),
                    "input_transport": if ready { "usbredir-1000hz" } else { state.config.default_input_transport },
                    "usbredir_ready": ready,
                    "frame_seq": state.hub.frame_seq(),
                    "frame_age_ms": frame_age_ms,
                    "version": VERSION,
                }),
            ))
        }
        ("GET", "/api/v1/screenshot") => screenshot(request, &state.hub).await,
        ("POST", "/api/v1/wait-change") => {
            let req: WaitChangeRequest = if request.body.is_empty() {
                WaitChangeRequest::default()
            } else {
                request.json()?
            };
            let result = state
                .hub
                .wait_change(
                    req.rect,
                    req.timeout_ms.unwrap_or(5000),
                    req.min_changed_pixels.unwrap_or(1),
                    req.sample_step.unwrap_or(1),
                )
                .await
                .map_err(ApiError::bad_request)?;
            Ok(json_response(
                200,
                serde_json::to_value(result).expect("wait result serializes"),
            ))
        }
        ("POST", "/api/v1/mouse/move") => execute_single(request, state, Action::Move).await,
        ("POST", "/api/v1/mouse/click") => execute_single(request, state, Action::Click).await,
        ("POST", "/api/v1/mouse/drag") => execute_single(request, state, Action::Drag).await,
        ("POST", "/api/v1/mouse/scroll") => execute_single(request, state, Action::Scroll).await,
        ("POST", "/api/v1/mouse/rel") => execute_single(request, state, Action::Rel).await,
        ("POST", "/api/v1/keyboard/key") => execute_single(request, state, Action::Key).await,
        ("POST", "/api/v1/keyboard/type") => execute_single(request, state, Action::Type).await,
        ("POST", "/api/v1/keyboard/release-all") => {
            let mut cursor = state.input.cursor.lock().await;
            let result = state
                .input
                .execute(&mut cursor, &state.hub, Action::ReleaseAll)
                .await?;
            Ok(json_response(200, result))
        }
        ("POST", "/api/v1/batch") => {
            let batch: BatchRequest = request.json()?;
            if batch.actions.len() > MAX_BATCH_ACTIONS {
                return Err(ApiError::bad_request("batch supports at most 64 actions"));
            }
            let mut results = Vec::with_capacity(batch.actions.len());
            let mut steps_executed = 0usize;
            let mut cursor = state.input.cursor.lock().await;
            for action in batch.actions {
                let action = Action::from(action);
                let name = action_name(&action);
                let result = state.input.execute(&mut cursor, &state.hub, action).await?;
                steps_executed += 1;
                results.push(json!({"action": name, "result": result}));
            }
            Ok(json_response(
                200,
                json!({
                    "ok": true,
                    "steps_executed": steps_executed,
                    "results": results,
                    "frame_seq": state.hub.frame_seq(),
                }),
            ))
        }
        (_, path) if is_api_path(path) => Err(ApiError {
            status: 405,
            message: "method not allowed for this endpoint".to_string(),
        }),
        _ => Err(ApiError {
            status: 404,
            message: "endpoint not found".to_string(),
        }),
    }
}

fn is_api_path(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/info"
            | "/api/v1/screenshot"
            | "/api/v1/wait-change"
            | "/api/v1/mouse/move"
            | "/api/v1/mouse/click"
            | "/api/v1/mouse/drag"
            | "/api/v1/mouse/scroll"
            | "/api/v1/mouse/rel"
            | "/api/v1/keyboard/key"
            | "/api/v1/keyboard/type"
            | "/api/v1/keyboard/release-all"
            | "/api/v1/batch"
    )
}

async fn execute_single<T>(
    request: &Request,
    state: &Arc<ServerState>,
    wrap: impl FnOnce(T) -> Action,
) -> Result<HttpResponse, ApiError>
where
    T: for<'de> Deserialize<'de>,
{
    let req: T = request.json()?;
    let mut cursor = state.input.cursor.lock().await;
    let result = state
        .input
        .execute(&mut cursor, &state.hub, wrap(req))
        .await?;
    Ok(json_response(200, result))
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Move(_) => "move",
        Action::Click(_) => "click",
        Action::Drag(_) => "drag",
        Action::Scroll(_) => "scroll",
        Action::Rel(_) => "rel",
        Action::Key(_) => "key",
        Action::Type(_) => "type",
        Action::Sleep(_) => "sleep",
        Action::WaitChange(_) => "wait_change",
        Action::ReleaseAll => "release_all",
    }
}

async fn screenshot(request: &Request, hub: &FrameSnapshotHub) -> Result<HttpResponse, ApiError> {
    if request.query.get("format").is_some_and(|v| v != "png") {
        return Err(ApiError::bad_request("only format=png is supported"));
    }
    let scale = query_u32(request, "scale")?.unwrap_or(1);
    if !matches!(scale, 1 | 2 | 4) {
        return Err(ApiError::bad_request("scale must be one of 1, 2, or 4"));
    }
    let keys = ["x", "y", "w", "h"];
    let present = keys.map(|key| request.query.contains_key(key));
    if present.iter().any(|v| *v) && !present.iter().all(|v| *v) {
        return Err(ApiError::bad_request(
            "crop requires x, y, w, and h together",
        ));
    }
    let crop = if present[0] {
        Some((
            query_u32(request, "x")?.unwrap_or(0),
            query_u32(request, "y")?.unwrap_or(0),
            query_u32(request, "w")?.unwrap_or(0),
            query_u32(request, "h")?.unwrap_or(0),
        ))
    } else {
        None
    };
    hub.request_refresh(Duration::from_millis(500)).await;
    let Some((width, height)) = hub.dimensions() else {
        return Err(ApiError::unavailable(
            "no framebuffer has been captured yet",
        ));
    };
    let crop = validate_crop(width, height, crop).map_err(ApiError::bad_request)?;
    let snapshot = hub
        .snapshot_region(Some(crop))
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
    let image_width = snapshot.width.div_ceil(scale);
    let image_height = snapshot.height.div_ceil(scale);
    let png = encode_png(
        snapshot.width,
        snapshot.height,
        &snapshot.pixels,
        None,
        scale,
    )
    .map_err(ApiError::bad_request)?;
    Ok(HttpResponse {
        status: 200,
        content_type: "image/png",
        body: png,
        extra_headers: vec![
            ("X-Frame-Seq".to_string(), snapshot.frame_seq.to_string()),
            ("X-Frame-Width".to_string(), image_width.to_string()),
            ("X-Frame-Height".to_string(), image_height.to_string()),
        ],
    })
}

fn query_u32(request: &Request, key: &str) -> Result<Option<u32>, ApiError> {
    request
        .query
        .get(key)
        .map(|raw| {
            raw.parse::<u32>()
                .map_err(|_| ApiError::bad_request(format!("{key} must be a non-negative integer")))
        })
        .transpose()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::{TcpStream, UnixStream};

    fn decode_zlib_stored(zlib: &[u8]) -> Vec<u8> {
        assert_eq!(&zlib[..2], &[0x78, 0x01]);
        let mut at = 2;
        let mut raw = Vec::new();
        loop {
            let header = zlib[at];
            at += 1;
            assert_eq!((header >> 1) & 0b11, 0, "deflate block must be stored");
            let len = u16::from_le_bytes([zlib[at], zlib[at + 1]]);
            let nlen = u16::from_le_bytes([zlib[at + 2], zlib[at + 3]]);
            assert_eq!(len, !nlen);
            at += 4;
            let end = at + usize::from(len);
            raw.extend_from_slice(&zlib[at..end]);
            at = end;
            if header & 1 != 0 {
                break;
            }
        }
        let checksum = u32::from_be_bytes(zlib[at..at + 4].try_into().unwrap());
        assert_eq!(checksum, adler32(&raw));
        assert_eq!(at + 4, zlib.len());
        raw
    }

    fn decode_test_png(png: &[u8]) -> (u32, u32, Vec<u8>) {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut at = 8;
        let mut dimensions = None;
        let mut idat = None;
        let mut chunks = Vec::new();
        while at < png.len() {
            let len = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
            let kind: [u8; 4] = png[at + 4..at + 8].try_into().unwrap();
            let data_start = at + 8;
            let data_end = data_start + len;
            let expected_crc = u32::from_be_bytes(png[data_end..data_end + 4].try_into().unwrap());
            assert_eq!(crc32(&png[at + 4..data_end]), expected_crc);
            chunks.push(kind);
            match &kind {
                b"IHDR" => {
                    assert_eq!(len, 13);
                    assert_eq!(&png[data_start + 8..data_end], &[8, 2, 0, 0, 0]);
                    dimensions = Some((
                        u32::from_be_bytes(png[data_start..data_start + 4].try_into().unwrap()),
                        u32::from_be_bytes(png[data_start + 4..data_start + 8].try_into().unwrap()),
                    ));
                }
                b"IDAT" => idat = Some(decode_zlib_stored(&png[data_start..data_end])),
                b"IEND" => assert_eq!(len, 0),
                other => panic!("unexpected PNG chunk {:?}", String::from_utf8_lossy(other)),
            }
            at = data_end + 4;
        }
        assert_eq!(chunks, [*b"IHDR", *b"IDAT", *b"IEND"]);
        assert_eq!(at, png.len());
        let (width, height) = dimensions.unwrap();
        let raw = idat.unwrap();
        assert_eq!(raw.len(), (width as usize * 3 + 1) * height as usize);
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for row in raw.chunks(width as usize * 3 + 1) {
            assert_eq!(row[0], 0, "PNG filter byte");
            rgb.extend_from_slice(&row[1..]);
        }
        (width, height, rgb)
    }

    #[test]
    fn png_has_valid_chunks_crc_zlib_adler_and_rgb_pixels() {
        let bgra = [1, 2, 3, 0, 4, 5, 6, 255];
        let png = encode_png(2, 1, &bgra, None, 1).unwrap();
        let (width, height, rgb) = decode_test_png(&png);
        assert_eq!((width, height), (2, 1));
        assert_eq!(rgb, [3, 2, 1, 6, 5, 4]);
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        assert!(encode_png(2, 1, &bgra, None, 3).is_err());
        assert!(encode_png(2, 1, &bgra[..7], None, 1).is_err());
        assert!(encode_png(0, 0, &[], None, 1).is_err());
    }

    #[test]
    fn png_crop_and_integer_downscale_select_expected_pixels() {
        let mut bgra = Vec::new();
        for y in 0..4u32 {
            for x in 0..4u32 {
                let r = (x + y * 4) as u8;
                bgra.extend_from_slice(&[200, 100, r, 0]);
            }
        }
        let png = encode_png(4, 4, &bgra, Some((1, 0, 3, 4)), 2).unwrap();
        let (width, height, rgb) = decode_test_png(&png);
        assert_eq!((width, height), (2, 2));
        let reds: Vec<u8> = rgb.as_chunks::<3>().0.iter().map(|p| p[0]).collect();
        assert_eq!(reds, [1, 3, 9, 11]);
        assert!(
            rgb.as_chunks::<3>()
                .0
                .iter()
                .all(|p| p[1] == 100 && p[2] == 200)
        );

        let png = encode_png(4, 4, &bgra, None, 4).unwrap();
        let (width, height, rgb) = decode_test_png(&png);
        assert_eq!((width, height), (1, 1));
        assert_eq!(rgb, [0, 100, 200]);

        let clamped = encode_png(4, 4, &bgra, Some((3, 3, 99, 99)), 1).unwrap();
        assert_eq!(decode_test_png(&clamped).0, 1);
        assert!(encode_png(4, 4, &bgra, Some((4, 0, 1, 1)), 1).is_err());
    }

    #[test]
    fn zlib_stored_blocks_cross_the_65535_byte_boundary() {
        let raw: Vec<u8> = (0..140_000u32).map(|i| (i % 251) as u8).collect();
        let encoded = encode_zlib_stored(&raw);
        assert_eq!(decode_zlib_stored(&encoded), raw);
        assert_eq!(
            decode_zlib_stored(&encode_zlib_stored(&[])),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn framebuffer_full_rect_and_roi_copies_are_packed() {
        let hub = FrameSnapshotHub::new();
        let src = [
            1, 2, 3, 0, 4, 5, 6, 0, 99, 99, 99, 99, 7, 8, 9, 0, 10, 11, 12, 0, 88, 88, 88, 88,
        ];
        hub.update_full_bgra(2, 2, 12, &src).unwrap();
        let snapshot = hub.snapshot().unwrap();
        assert_eq!(snapshot.frame_seq, 1);
        assert_eq!(snapshot.pixels.len(), 16);
        assert_eq!(&snapshot.pixels[..4], &[1, 2, 3, 0]);
        assert_eq!(&snapshot.pixels[12..], &[10, 11, 12, 0]);

        hub.update_rect_bgra(1, 0, 1, 2, 4, &[20, 21, 22, 0, 23, 24, 25, 0])
            .unwrap();
        let roi = hub.snapshot_region(Some((1, 0, 1, 2))).unwrap();
        assert_eq!(roi.pixels, [20, 21, 22, 0, 23, 24, 25, 0]);
        assert_eq!(roi.frame_seq, 2);
        assert!(hub.update_rect_bgra(2, 0, 1, 1, 4, &[0; 4]).is_err());
        assert!(hub.update_full_bgra(2, 2, 8, &[0; 4]).is_err());
    }

    #[test]
    fn scanout_map_is_read_without_unsafe_mapping() {
        let temp = TestDir::new("map");
        let path = temp.path.join("frame.bin");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap();
        file.write_all_at(&[1, 2, 3, 0, 4, 5, 6, 0], 64).unwrap();
        let hub = FrameSnapshotHub::new();
        hub.update_from_scanout_map(&file.as_fd(), 2, 1, 8, 64)
            .unwrap();
        assert_eq!(hub.snapshot().unwrap().pixels, [1, 2, 3, 0, 4, 5, 6, 0]);
    }

    #[test]
    fn display_tap_patches_mapped_dirty_rectangles() {
        let temp = TestDir::new("tap");
        let path = temp.path.join("frame.bin");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap();
        file.write_all_at(&[1, 2, 3, 0, 4, 5, 6, 0], 64).unwrap();
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut tap = DisplayAutomationTap::new(Arc::clone(&hub), 0);
        tap.observe(&DisplayEvent::ScanoutMap {
            console_idx: 0,
            fd: file.try_clone().unwrap().into(),
            backing_id: (0, 0),
            offset: 64,
            width: 2,
            height: 1,
            stride: 8,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            damage: None,
        });
        file.write_all_at(&[9, 10, 11, 0], 68).unwrap();
        tap.observe(&DisplayEvent::UpdateMap {
            console_idx: 0,
            x: 1,
            y: 0,
            width: 1,
            height: 1,
        });
        assert_eq!(hub.snapshot().unwrap().pixels, [1, 2, 3, 0, 9, 10, 11, 0]);
        assert_eq!(hub.frame_seq(), 2);

        tap.observe(&DisplayEvent::ScanoutInline {
            console_idx: 0,
            width: 1,
            height: 1,
            stride: 4,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            data: vec![20, 21, 22, 0],
        });
        tap.observe(&DisplayEvent::UpdateInline {
            console_idx: 0,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            stride: 4,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            data: vec![30, 31, 32, 0],
        });
        assert_eq!(hub.snapshot().unwrap().pixels, [30, 31, 32, 0]);
        assert_eq!(hub.frame_seq(), 4);
    }

    #[tokio::test]
    async fn wait_change_wakes_on_roi_rgb_difference_and_reports_timeout_count() {
        let hub = Arc::new(FrameSnapshotHub::new());
        hub.update_full_bgra(4, 4, 16, &[0; 64]).unwrap();
        let updater = Arc::clone(&hub);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            updater
                .update_rect_bgra(2, 1, 1, 1, 4, &[1, 2, 3, 0])
                .unwrap();
        });
        let changed = hub
            .wait_change(Some([0, 0, 4, 4]), 1000, 1, 1)
            .await
            .unwrap();
        task.await.unwrap();
        assert!(changed.changed);
        assert_eq!(changed.changed_pixels, 1);
        assert_eq!(changed.frame_seq, 2);

        hub.update_full_bgra(4, 4, 16, &[0; 64]).unwrap();
        let updater = Arc::clone(&hub);
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            updater
                .update_rect_bgra(0, 0, 1, 1, 4, &[9, 9, 9, 255])
                .unwrap();
        });
        let timeout = hub.wait_change(Some([0, 0, 4, 4]), 40, 2, 1).await.unwrap();
        task.await.unwrap();
        assert!(!timeout.changed);
        assert_eq!(timeout.changed_pixels, 1);

        let sampled = hub.wait_change(None, 1, 1000, 16).await.unwrap();
        assert!(!sampled.changed);
        assert!(sampled.elapsed_ms <= 30_000);
    }

    #[test]
    fn key_names_modifiers_and_ascii_typing_are_strict() {
        assert_eq!(parse_key_code("ReTuRn").unwrap(), 28);
        assert_eq!(parse_key_code("pgdn").unwrap(), 109);
        assert_eq!(parse_key_code("F1").unwrap(), 59);
        assert_eq!(parse_key_code("F12").unwrap(), 88);
        assert_eq!(parse_key_code("f24").unwrap(), 194);
        assert_eq!(parse_key_code("PrTsC").unwrap(), 99);
        assert_eq!(parse_key_code("command").unwrap(), 125);
        assert_eq!(parse_key_code("rctrl").unwrap(), 97);
        assert_eq!(parse_key_code("evdev:300").unwrap(), 300);
        assert!(parse_key_code("f25").is_err());
        assert!(parse_key_code("not-a-key").is_err());
        assert!(parse_modifier("a").is_err());

        let plan = ascii_type_plan("Hello, World!\n").unwrap();
        assert_eq!(plan[0], (35, true));
        assert_eq!(plan[1], (18, false));
        assert_eq!(plan[5], (51, false));
        assert_eq!(plan[6], (57, false));
        assert_eq!(plan[7], (17, true));
        assert_eq!(plan[12], (2, true));
        assert_eq!(plan[13], (28, false));
        for byte in 0x20..=0x7Eu8 {
            let text = String::from(char::from(byte));
            assert_eq!(ascii_type_plan(&text).unwrap().len(), 1, "ASCII {byte:#x}");
        }
        assert_eq!(ascii_type_plan("\t").unwrap(), vec![(15, false)]);
        assert!(ascii_type_plan("caf\u{e9}").is_err());
        assert!(ascii_type_plan("bad\u{7}").is_err());
    }

    #[test]
    fn constant_time_auth_comparison_handles_equal_and_unequal_inputs() {
        assert!(constant_time_eq(b"Bearer secret", b"Bearer secret"));
        assert!(!constant_time_eq(b"Bearer secret", b"Bearer Secret"));
        assert!(!constant_time_eq(b"Bearer secret", b"Bearer secre"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }

    static TEST_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let id = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path =
                PathBuf::from("/tmp").join(format!("sq-a-{label}-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Debug)]
    struct TestHttpResponse {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    impl TestHttpResponse {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap()
        }
    }

    async fn read_test_response<S>(mut stream: S) -> TestHttpResponse
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let header_end = find_subslice(&bytes, b"\r\n\r\n").unwrap() + 4;
        let head = std::str::from_utf8(&bytes[..header_end - 4]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            let (name, value) = line.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
        }
        let body = bytes[header_end..].to_vec();
        assert_eq!(
            headers["content-length"].parse::<usize>().unwrap(),
            body.len()
        );
        TestHttpResponse {
            status,
            headers,
            body,
        }
    }

    fn raw_request(method: &str, target: &str, body: &str, authorization: Option<&str>) -> String {
        let auth = authorization
            .map(|value| format!("Authorization: {value}\r\n"))
            .unwrap_or_default();
        format!(
            "{method} {target} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn unix_request(
        socket: &Path,
        method: &str,
        target: &str,
        body: &str,
    ) -> TestHttpResponse {
        let mut stream = UnixStream::connect(socket).await.unwrap();
        stream
            .write_all(raw_request(method, target, body, None).as_bytes())
            .await
            .unwrap();
        read_test_response(stream).await
    }

    async fn tcp_request(
        address: std::net::SocketAddr,
        authorization: Option<&str>,
    ) -> TestHttpResponse {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream
            .write_all(raw_request("GET", "/api/v1/info", "", authorization).as_bytes())
            .await
            .unwrap();
        read_test_response(stream).await
    }

    fn test_config(socket: Option<PathBuf>, token: Option<&str>) -> AutomationServerConfig {
        AutomationServerConfig {
            socket,
            listen: None,
            token: token.map(str::to_string),
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 4,
            display_height: 4,
        }
    }

    fn test_state(
        config: AutomationServerConfig,
        hub: Arc<FrameSnapshotHub>,
    ) -> (Arc<ServerState>, mpsc::Receiver<InputEvent>) {
        let (input_tx, input_rx) = mpsc::channel(256);
        (
            Arc::new(ServerState {
                input: InputController {
                    tx: input_tx,
                    cursor: Mutex::new(CursorState { x: 0.0, y: 0.0 }),
                    fallback_width: config.display_width,
                    fallback_height: config.display_height,
                },
                config,
                hub,
                usb_input: None,
            }),
            input_rx,
        )
    }

    fn drain_events(rx: &mut mpsc::Receiver<InputEvent>) -> Vec<InputEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn unix_socket_end_to_end_covers_screenshots_input_batches_and_wait_change() {
        let temp = TestDir::new("unix-e2e");
        let socket = temp.path.join("nested").join("automation.sock");
        let hub = Arc::new(FrameSnapshotHub::new());
        let pixels: Vec<u8> = (0..4 * 4 * 4).map(|i| i as u8).collect();
        hub.update_full_bgra(4, 4, 16, &pixels).unwrap();
        let (input_tx, mut input_rx) = mpsc::channel(256);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(run_server(
            test_config(Some(socket.clone()), None),
            Arc::clone(&hub),
            input_tx,
            None,
            shutdown_rx,
        ));
        for _ in 0..100 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(socket.exists());
        let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let info = unix_request(&socket, "GET", "/api/v1/info", "").await;
        assert_eq!(info.status, 200);
        assert_eq!(info.json()["width"], 4);
        assert_eq!(info.json()["backend"], "dbus");
        assert_eq!(info.json()["input_transport"], "qemu-dbus");
        assert_eq!(info.json()["usbredir_ready"], false);
        assert_eq!(info.json()["frame_seq"], 1);

        let screenshot = unix_request(
            &socket,
            "GET",
            "/api/v1/screenshot?x=1&y=0&w=2&h=4&scale=2&format=png",
            "",
        )
        .await;
        assert_eq!(screenshot.status, 200);
        assert_eq!(screenshot.headers["content-type"], "image/png");
        assert_eq!(screenshot.headers["x-frame-seq"], "1");
        assert_eq!(screenshot.headers["x-frame-width"], "1");
        assert_eq!(screenshot.headers["x-frame-height"], "2");
        assert_eq!(decode_test_png(&screenshot.body).0, 1);
        assert_eq!(
            unix_request(&socket, "GET", "/api/v1/screenshot?scale=3", "")
                .await
                .status,
            400
        );
        assert_eq!(
            unix_request(&socket, "GET", "/missing", "").await.status,
            404
        );
        assert_eq!(
            unix_request(&socket, "POST", "/api/v1/info", "{}")
                .await
                .status,
            405
        );

        let click = unix_request(
            &socket,
            "POST",
            "/api/v1/mouse/click",
            r#"{"x":1,"y":2,"button":"right","count":2,"hold_ms":0}"#,
        )
        .await;
        assert_eq!(
            click.status,
            200,
            "{}",
            String::from_utf8_lossy(&click.body)
        );
        let events = drain_events(&mut input_rx);
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[0],
            InputEvent::PointerMotionAbs { x: 1.0, y: 2.0, .. }
        ));
        assert_eq!(
            events
                .iter()
                .filter(|ev| matches!(
                    ev,
                    InputEvent::PointerButton {
                        linux_button: 0x111,
                        ..
                    }
                ))
                .count(),
            4
        );

        let drag = unix_request(
            &socket,
            "POST",
            "/api/v1/mouse/drag",
            r#"{"from":[0,0],"to":[3,3],"steps":2,"duration_ms":0}"#,
        )
        .await;
        assert_eq!(drag.status, 200);
        let events = drain_events(&mut input_rx);
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[1],
            InputEvent::PointerButton { pressed: true, .. }
        ));
        assert!(matches!(
            events[4],
            InputEvent::PointerButton { pressed: false, .. }
        ));

        let key = unix_request(
            &socket,
            "POST",
            "/api/v1/keyboard/key",
            r#"{"key":"a","action":"tap","modifiers":["ctrl"],"hold_ms":0}"#,
        )
        .await;
        assert_eq!(key.status, 200);
        let events = drain_events(&mut input_rx);
        let key_events: Vec<(u32, bool)> = events
            .into_iter()
            .map(|ev| match ev {
                InputEvent::Key {
                    evdev_code,
                    pressed,
                } => (evdev_code, pressed),
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(
            key_events,
            [(29, true), (30, true), (30, false), (29, false)]
        );

        let typed = unix_request(
            &socket,
            "POST",
            "/api/v1/keyboard/type",
            r#"{"text":"Hi!\n","key_delay_ms":0}"#,
        )
        .await;
        assert_eq!(typed.status, 200);
        assert!(drain_events(&mut input_rx).len() >= 11);
        assert_eq!(
            unix_request(
                &socket,
                "POST",
                "/api/v1/keyboard/type",
                r#"{"text":"caf\u00e9"}"#,
            )
            .await
            .status,
            400
        );

        let batch = unix_request(
            &socket,
            "POST",
            "/api/v1/batch",
            r#"{"actions":[
                {"type":"move","x":2,"y":2},
                {"type":"click","hold_ms":0},
                {"type":"scroll","dy":-1,"dx":1},
                {"type":"rel","dx":2.5,"dy":-1.0},
                {"type":"key","key":"esc","action":"down"},
                {"type":"key","key":"esc","action":"up"},
                {"type":"type","text":"A","key_delay_ms":0},
                {"type":"sleep","ms":0},
                {"type":"wait_change","timeout_ms":1},
                {"type":"release_all"}
            ]}"#,
        )
        .await;
        assert_eq!(
            batch.status,
            200,
            "{}",
            String::from_utf8_lossy(&batch.body)
        );
        assert_eq!(batch.json()["ok"], true);
        assert_eq!(batch.json()["steps_executed"], 10);
        assert_eq!(batch.json()["results"].as_array().unwrap().len(), 10);
        assert!(
            drain_events(&mut input_rx)
                .iter()
                .any(|ev| matches!(ev, InputEvent::ReleaseAll))
        );

        let wait_socket = socket.clone();
        let waiter = tokio::spawn(async move {
            unix_request(
                &wait_socket,
                "POST",
                "/api/v1/wait-change",
                r#"{"rect":[1,1,2,2],"timeout_ms":1000,"min_changed_pixels":1,"sample_step":1}"#,
            )
            .await
        });
        let sub_deadline = Instant::now() + Duration::from_secs(2);
        while hub.change_tx.receiver_count() == 0 {
            assert!(
                Instant::now() < sub_deadline,
                "wait-change did not subscribe in time"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        hub.update_rect_bgra(1, 1, 1, 1, 4, &[250, 251, 252, 0])
            .unwrap();
        let waited = waiter.await.unwrap();
        assert_eq!(waited.status, 200);
        assert_eq!(waited.json()["changed"], true);
        assert_eq!(waited.json()["changed_pixels"], 1);

        let release = unix_request(&socket, "POST", "/api/v1/keyboard/release-all", "").await;
        assert_eq!(release.status, 200);
        assert!(matches!(
            drain_events(&mut input_rx).as_slice(),
            [InputEvent::ReleaseAll]
        ));

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tcp_requires_exact_bearer_and_enforces_body_limit() {
        let hub = Arc::new(FrameSnapshotHub::new());
        hub.update_full_bgra(1, 1, 4, &[1, 2, 3, 0]).unwrap();
        let (state, _input_rx) = test_state(test_config(None, Some("secret")), hub);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(run_tcp_listener(listener, state, shutdown_rx));

        let missing = tcp_request(address, None).await;
        assert_eq!(missing.status, 401);
        assert!(missing.json()["error"].is_string());
        let wrong = tcp_request(address, Some("Bearer wrong")).await;
        assert_eq!(wrong.status, 401);
        let wrong_scheme = tcp_request(address, Some("Basic secret")).await;
        assert_eq!(wrong_scheme.status, 401);
        let valid = tcp_request(address, Some("Bearer secret")).await;
        assert_eq!(valid.status, 200);

        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "POST /api/v1/batch HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer secret\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        assert_eq!(read_test_response(stream).await.status, 413);

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tcp_without_a_configured_token_fails_closed() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let (state, _input_rx) = test_state(test_config(None, None), hub);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(run_tcp_listener(listener, state, shutdown_rx));
        assert_eq!(
            tcp_request(address, Some("Bearer anything")).await.status,
            401
        );
        shutdown_tx.send(true).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn on_demand_refresh_and_x11_xtest_transport_label() {
        let notify = Arc::new(Notify::new());
        let hub = Arc::new(FrameSnapshotHub::with_on_demand_refresh(Arc::clone(
            &notify,
        )));
        assert_eq!(hub.active_waiters(), 0);

        // Producer captures a frame only when notified.
        let producer_hub = Arc::clone(&hub);
        let producer_notify = Arc::clone(&notify);
        let producer = tokio::spawn(async move {
            producer_notify.notified().await;
            producer_hub
                .update_full_bgra(2, 2, 8, &[0x10u8; 16])
                .unwrap();
        });

        let mut cfg = test_config(None, None);
        cfg.backend = Backend::Rdp;
        cfg.default_input_transport = "x11-xtest";
        let (state, _input_rx) = test_state(cfg, Arc::clone(&hub));

        let info_req = Request {
            method: "GET".to_string(),
            path: "/api/v1/info".to_string(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let info_resp = route_request(info_req, &state).await;
        assert_eq!(info_resp.status, 200);
        let info_json: Value = serde_json::from_slice(&info_resp.body).unwrap();
        assert_eq!(info_json["backend"], "rdp");
        assert_eq!(info_json["input_transport"], "x11-xtest");

        let shot_req = Request {
            method: "GET".to_string(),
            path: "/api/v1/screenshot".to_string(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        let shot_resp = route_request(shot_req, &state).await;
        assert_eq!(shot_resp.status, 200);
        assert_eq!(shot_resp.content_type, "image/png");
        assert!(shot_resp.body.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(hub.frame_seq(), 1);
        producer.await.unwrap();
    }

    #[tokio::test]
    async fn on_demand_inactive_skips_refresh_wait_for_cpu_scanout() {
        let notify = Arc::new(tokio::sync::Notify::new());
        let hub = FrameSnapshotHub::with_on_demand_refresh(Arc::clone(&notify));
        hub.update_full_bgra(2, 2, 8, &[0x20u8; 16]).unwrap();
        hub.set_on_demand_active(false);
        assert!(!hub.is_on_demand_active());

        // With CPU ScanoutMap active (`on_demand_active == false`) and a frame
        // already present, `request_refresh` must return immediately instead of
        // waiting for the full 500 ms timeout.
        let started = Instant::now();
        hub.request_refresh(Duration::from_millis(500)).await;
        assert!(started.elapsed() < Duration::from_millis(100));
    }
}
