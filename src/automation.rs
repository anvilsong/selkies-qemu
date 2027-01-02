// SPDX-License-Identifier: MPL-2.0
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![forbid(unsafe_code)]

//! Opt-in host-side screenshots and input automation for the QEMU D-Bus backend.
//! No guest agent, browser, encoder, or unsafe code is involved in this module.

#[path = "frame_guard.rs"]
pub mod frame_guard;
#[path = "automation_stream.rs"]
mod stream;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Mutex, Notify, OwnedMutexGuard, Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::automation_perception::{
    PerceptionEngine, Rect, TemplateRegistry, UiScope, diff_bgra_tiles, sha256_frame_hex,
    sha256_hex,
};
use crate::automation_plan::{
    AutomationHost, BoxFuture, HostClipboard, HostError, HostTemplateMatch, HostUiElement,
    HostUiTree, HostUploadResult, HostWaitChange, HostWaitStable, PlanEngine, PlanRequest,
    ResumePlanRequest,
};
use crate::checkpoints::{CheckpointError, CheckpointManager, CheckpointMode};
use crate::config::{Backend, Config, FileTransferMode};
use crate::dbus::serial::{
    BOOTSTRAP_READY_SENTINEL, BOOTSTRAP_STAGE1_SENTINEL, BootstrapOs, DEFAULT_BOOTSTRAP_IDLE_SECS,
    DEFAULT_BOOTSTRAP_READY_TIMEOUT_MS, MAX_EXEC_TIMEOUT_MS, MAX_READ_BYTES, MAX_WRITE_BYTES,
    SERIAL_RING_CAPACITY, SerialConsoleManager, SerialError, SerialShell, build_bootstrap_spec,
};
use crate::files_api::{
    FilesError, JailedFiles, MAX_FILES_UPLOAD_BYTES, TransferConfig, TransferManager,
    files_mode_name,
};
use crate::human_input::{
    HumanRng, InputStyle, MAX_HUMAN_SCROLL_TICKS, MAX_HUMAN_TYPE_CHARS, is_typing_pause_char,
    plan_human_move, plan_human_scroll,
};
use crate::qmp::{MediaDeviceTarget, QmpClient, SharedQmp, VmStatus, run_qmp_event_supervisor};
use crate::types::{
    CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, DisplayEvent, InputEvent,
    MAX_CLIPBOARD_PNG_BYTES, PIXMAN_B8G8R8A8, PIXMAN_B8G8R8X8, PIXMAN_R8G8B8A8, PIXMAN_R8G8B8X8,
    TouchKind, is_native_xrgb_pixman,
};
use crate::ui_proxy::stream_file_download_response;
use crate::usbredir::UsbRedirInput;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_SCREENDUMP_PPM_BYTES: u64 = 128 * 1024 * 1024;
const VM_INFO_QMP_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_UPLOAD_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 64;
const MAX_CONCURRENT_CPU_JOBS: usize = 4;
const MAX_AUTOMATION_FRAME_DIM: u32 = 8192;
const MAX_TEMPLATE_DIM: u32 = 256;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REQUESTS_PER_CONN: usize = 1000;
const MAX_BATCH_ACTIONS: usize = 64;
const MAX_TYPE_BYTES: usize = 4096;
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Validates clipboard payload size and PNG signature across all automation paths.
pub(crate) fn validate_clipboard_event(ev: &ClipboardEvent) -> Result<(), String> {
    match ev {
        ClipboardEvent::Grab { text, .. } => {
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Err("clipboard text exceeds 4 MiB".to_string());
            }
            Ok(())
        }
        ClipboardEvent::GrabPng { png, .. } => {
            if png.len() > MAX_CLIPBOARD_PNG_BYTES {
                return Err("clipboard PNG exceeds 16 MiB".to_string());
            }
            if png.len() < PNG_MAGIC.len() || &png[..PNG_MAGIC.len()] != PNG_MAGIC {
                return Err("clipboard PNG payload missing valid PNG header".to_string());
            }
            Ok(())
        }
        ClipboardEvent::Release { .. } => Ok(()),
    }
}

#[derive(Debug, Clone)]
struct StoredFrame {
    width: u32,
    height: u32,
    pixels: Arc<[u8]>,
    frame_seq: u64,
    updated_at: Instant,
}

/// Owned packed-BGRA framebuffer snapshot returned by [`FrameSnapshotHub`].
#[derive(Debug, Clone)]
pub struct FrameSnapshot {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<[u8]>,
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

/// Latest clipboard snapshot observed by the automation bridge.
#[derive(Debug, Clone, Default)]
pub struct AutomationClipboardSnapshot {
    pub text: Option<String>,
    pub png: Option<Vec<u8>>,
    pub seq: u64,
}

/// Latest primary-console pixels and a sequence notification channel.
///
/// The synchronous lock is only held while copying or comparing pixels, never
/// across an `.await`. All public update methods validate their inputs.
#[derive(Debug)]
struct MappedScanoutSource {
    file: File,
    backing_id: (u64, u64),
    offset: u32,
    width: u32,
    height: u32,
    stride: u32,
    pixman_format: u32,
}

#[derive(Debug)]
pub struct FrameSnapshotHub {
    frame: RwLock<Option<StoredFrame>>,
    change_tx: watch::Sender<u64>,
    refresh_notify: Option<Arc<Notify>>,
    on_demand_active: AtomicBool,
    active_waiters: AtomicUsize,
    damage_gen: AtomicU64,
    captured_gen: AtomicU64,
    mapped_source: std::sync::Mutex<Option<MappedScanoutSource>>,
    clipboard_state: RwLock<AutomationClipboardSnapshot>,
    clipboard_tx: RwLock<Option<mpsc::Sender<ClipboardEvent>>>,
    multitouch_max_slots: AtomicU32,
    thumb_ring: RwLock<frame_guard::ThumbRing>,
    hash_cache: RwLock<Option<(u64, String)>>,
    last_changed_pct: AtomicU64,
    #[cfg(test)]
    hash_computations: AtomicU64,
}

impl Default for FrameSnapshotHub {
    fn default() -> Self {
        Self::new()
    }
}

pub struct ActiveWaiterGuard<'a> {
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
            damage_gen: AtomicU64::new(1),
            captured_gen: AtomicU64::new(0),
            mapped_source: std::sync::Mutex::new(None),
            clipboard_state: RwLock::new(AutomationClipboardSnapshot::default()),
            clipboard_tx: RwLock::new(None),
            multitouch_max_slots: AtomicU32::new(0),
            thumb_ring: RwLock::new(frame_guard::ThumbRing::default()),
            hash_cache: RwLock::new(None),
            last_changed_pct: AtomicU64::new(0.0f64.to_bits()),
            #[cfg(test)]
            hash_computations: AtomicU64::new(0),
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
            damage_gen: AtomicU64::new(1),
            captured_gen: AtomicU64::new(0),
            mapped_source: std::sync::Mutex::new(None),
            clipboard_state: RwLock::new(AutomationClipboardSnapshot::default()),
            clipboard_tx: RwLock::new(None),
            multitouch_max_slots: AtomicU32::new(0),
            thumb_ring: RwLock::new(frame_guard::ThumbRing::default()),
            hash_cache: RwLock::new(None),
            last_changed_pct: AtomicU64::new(0.0f64.to_bits()),
            #[cfg(test)]
            hash_computations: AtomicU64::new(0),
        }
    }

    /// Subscribes to monotonic `frame_seq` updates for change-driven streaming.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.change_tx.subscribe()
    }

    fn record_thumb(&self, frame_seq: u64, width: u32, height: u32, pixels: &[u8]) {
        if let Some(thumb) = frame_guard::Thumbnail::from_bgra(frame_seq, width, height, pixels) {
            let mut ring = self.thumb_ring.write().unwrap_or_else(|e| e.into_inner());
            let pct = match ring.latest() {
                Some(prev) => {
                    frame_guard::changed_pct(prev, &thumb, frame_guard::DEFAULT_CELL_DELTA)
                }
                None => 100.0,
            };
            self.last_changed_pct
                .store(pct.to_bits(), Ordering::Relaxed);
            ring.push(thumb);
        }
    }

    /// Reuses the latest thumbnail with updated `frame_seq` and `0.0` change
    /// percentage when a framebuffer update is byte-identical to the prior frame.
    fn record_unchanged_thumb(&self, frame_seq: u64) {
        let mut ring = self.thumb_ring.write().unwrap_or_else(|e| e.into_inner());
        if let Some(mut prev) = ring.latest().cloned() {
            self.last_changed_pct
                .store(0.0f64.to_bits(), Ordering::Relaxed);
            prev.frame_seq = frame_seq;
            ring.push(prev);
        }
    }

    /// Carries forward an already-cached SHA-256 hash across a byte-identical
    /// `frame_seq` increment so static/duplicate scanouts never invalidate the
    /// hash cache or trigger full-frame re-hashing.
    fn carry_forward_frame_hash(&self, old_seq: u64, new_seq: u64) {
        if old_seq == 0 || new_seq == 0 {
            return;
        }
        let mut guard = self.hash_cache.write().unwrap_or_else(|e| e.into_inner());
        if let Some((cached_seq, _)) = guard.as_mut()
            && *cached_seq == old_seq
        {
            *cached_seq = new_seq;
        }
    }

    #[cfg(test)]
    pub(crate) fn record_hash_computation(&self) {
        self.hash_computations.fetch_add(1, Ordering::Relaxed);
    }

    #[cfg(not(test))]
    #[inline]
    pub(crate) fn record_hash_computation(&self) {}

    #[cfg(test)]
    pub(crate) fn hash_computations(&self) -> u64 {
        self.hash_computations.load(Ordering::Relaxed)
    }

    /// Returns the cached deterministic SHA-256 hex digest for the current
    /// `frame_seq` if already computed, without touching pixel data.
    pub fn cached_frame_hash(&self) -> Option<(u64, String)> {
        let seq = self.frame_seq();
        if seq == 0 {
            return None;
        }
        let guard = self.hash_cache.read().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|(cached_seq, _)| *cached_seq == seq)
            .cloned()
    }

    /// Stores a computed SHA-256 hex digest for `frame_seq` into the cache
    /// (monotonically ignoring stale older sequences).
    pub fn store_frame_hash(&self, frame_seq: u64, hash: String) {
        if frame_seq == 0 {
            return;
        }
        let mut guard = self.hash_cache.write().unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_none_or(|(cached_seq, _)| frame_seq >= *cached_seq)
        {
            *guard = Some((frame_seq, hash));
        }
    }

    /// Returns the deterministic SHA-256 hex digest `(frame_seq, hash)` of the
    /// latest framebuffer, computing and caching it lazily on first access.
    pub fn frame_hash(&self) -> Option<(u64, String)> {
        if let Some(hit) = self.cached_frame_hash() {
            return Some(hit);
        }
        let snap = self.snapshot()?;
        self.record_hash_computation();
        let hash = sha256_frame_hex(snap.width, snap.height, &snap.pixels);
        self.store_frame_hash(snap.frame_seq, hash.clone());
        Some((snap.frame_seq, hash))
    }

    /// Percentage (`0.0..=100.0`) of thumbnail cells changed on the most recent
    /// framebuffer update compared to the preceding frame.
    pub fn last_changed_pct(&self) -> f64 {
        f64::from_bits(self.last_changed_pct.load(Ordering::Relaxed))
    }

    /// Returns a cloned thumbnail for `frame_seq` if still retained in the ring.
    pub fn thumb_snapshot(&self, frame_seq: u64) -> Option<frame_guard::Thumbnail> {
        self.thumb_ring
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(frame_seq)
            .cloned()
    }

    /// Returns the most recently recorded thumbnail in the ring.
    pub fn latest_thumb(&self) -> Option<frame_guard::Thumbnail> {
        self.thumb_ring
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .latest()
            .cloned()
    }

    /// Returns the current number of thumbnails retained in the ring.
    pub fn thumb_ring_len(&self) -> usize {
        self.thumb_ring
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Records QEMU `org.qemu.Display1.MultiTouch.MaxSlots` probed at connect time.
    pub fn set_multitouch_max_slots(&self, slots: u32) {
        self.multitouch_max_slots.store(slots, Ordering::Relaxed);
    }

    /// Returns QEMU `org.qemu.Display1.MultiTouch.MaxSlots` (`0` if unavailable).
    pub fn multitouch_max_slots(&self) -> u32 {
        self.multitouch_max_slots.load(Ordering::Relaxed)
    }

    /// Registers or clears the guest-bound clipboard sender (wired by `vdagent.rs`).
    pub fn set_clipboard_tx(&self, tx: Option<mpsc::Sender<ClipboardEvent>>) {
        *self
            .clipboard_tx
            .write()
            .expect("clipboard_tx lock poisoned") = tx;
    }

    /// Returns `true` when a live guest clipboard bridge is connected.
    pub fn has_clipboard(&self) -> bool {
        self.clipboard_tx
            .read()
            .expect("clipboard_tx lock poisoned")
            .is_some()
    }

    /// Records a guest-originated clipboard update for `GET /api/v1/clipboard`.
    pub fn record_guest_clipboard(&self, ev: &ClipboardEvent) {
        if let Err(err) = validate_clipboard_event(ev) {
            warn!(target: "automation", err = %err, "ignoring invalid clipboard event in automation hub");
            return;
        }
        let mut st = self
            .clipboard_state
            .write()
            .expect("clipboard_state lock poisoned");
        match ev {
            ClipboardEvent::Grab { text, .. } => {
                st.text = Some(text.clone());
                st.png = None;
                st.seq = st.seq.saturating_add(1);
            }
            ClipboardEvent::GrabPng { png, .. } => {
                st.png = Some(png.clone());
                st.text = None;
                st.seq = st.seq.saturating_add(1);
            }
            ClipboardEvent::Release { .. } => {
                st.text = None;
                st.png = None;
                st.seq = st.seq.saturating_add(1);
            }
        }
    }

    /// Returns the latest cached clipboard snapshot.
    pub fn clipboard_snapshot(&self) -> AutomationClipboardSnapshot {
        self.clipboard_state
            .read()
            .expect("clipboard_state lock poisoned")
            .clone()
    }

    /// Pushes a host-originated clipboard update to the guest via `vdagent` and
    /// updates the cached snapshot (bounded by a 2 s timeout so a stalled
    /// `vdagent` queue can never deadlock subsequent input operations).
    pub async fn send_clipboard(&self, ev: ClipboardEvent) -> Result<u64, String> {
        validate_clipboard_event(&ev)?;
        let tx = self
            .clipboard_tx
            .read()
            .expect("clipboard_tx lock poisoned")
            .clone()
            .ok_or_else(|| "guest clipboard bridge is not connected".to_string())?;
        tokio::time::timeout(Duration::from_secs(2), tx.send(ev.clone()))
            .await
            .map_err(|_| "guest clipboard send timed out".to_string())?
            .map_err(|_| "guest clipboard channel closed".to_string())?;
        self.record_guest_clipboard(&ev);
        Ok(self.clipboard_snapshot().seq)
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

    /// Records new display damage (called by Wayland when applying DMA-BUF
    /// scanout/update/disable events) so on-demand captures know the cached
    /// snapshot is stale.
    pub fn mark_damage(&self) -> u64 {
        self.damage_gen
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1)
    }

    /// Returns the current display damage generation counter.
    pub fn damage_gen(&self) -> u64 {
        self.damage_gen.load(Ordering::Acquire)
    }

    /// Marks `start_gen` (snapshotted *before* starting capture) as captured
    /// after publishing a completed frame. Never advances past concurrent
    /// damage that arrived mid-capture.
    pub fn mark_captured(&self, start_gen: u64) {
        self.captured_gen.fetch_max(start_gen, Ordering::AcqRel);
    }

    /// Returns `true` when display damage has occurred since the last completed
    /// on-demand capture (or no capture has completed yet).
    pub fn has_pending_damage(&self) -> bool {
        self.damage_gen.load(Ordering::Acquire) > self.captured_gen.load(Ordering::Acquire)
    }

    /// Returns `true` when at least one snapshot exists and no new damage has
    /// arrived since it was captured.
    pub fn is_on_demand_fresh(&self) -> bool {
        self.frame_seq() > 0 && !self.has_pending_damage()
    }

    /// Number of in-flight `wait_change` requests currently observing this hub.
    pub fn active_waiters(&self) -> usize {
        self.active_waiters.load(Ordering::Acquire)
    }

    /// Registers an active frame consumer (e.g. MJPEG viewer, WS stream, or
    /// settle waiter), waking any on-demand capture producer until the returned
    /// guard is dropped.
    pub fn acquire_waiter(&self) -> ActiveWaiterGuard<'_> {
        self.active_waiters.fetch_add(1, Ordering::AcqRel);
        if let Some(notify) = self.refresh_notify.as_ref() {
            notify.notify_one();
        }
        ActiveWaiterGuard {
            counter: &self.active_waiters,
        }
    }

    /// Registers or updates the demand-driven zero-copy mapped scanout source
    /// (used by `FastFrame` `SQSH` so hot-path frames incur zero `pread` /
    /// pixel-copy overhead when `:9090` is idle). Reuses the duplicated `File`
    /// descriptor whenever `backing_id` matches across rotating SQSH slots.
    #[allow(clippy::too_many_arguments)]
    pub fn set_mapped_source(
        &self,
        fd: &BorrowedFd<'_>,
        backing_id: (u64, u64),
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
    ) -> Result<(), String> {
        let mut guard = self.mapped_source.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.as_mut()
            && existing.backing_id == backing_id
            && backing_id != (0, 0)
        {
            existing.offset = offset;
            existing.width = width;
            existing.height = height;
            existing.stride = stride;
            existing.pixman_format = pixman_format;
            return Ok(());
        }
        let file = duplicate_file(fd)?;
        *guard = Some(MappedScanoutSource {
            file,
            backing_id,
            offset,
            width,
            height,
            stride,
            pixman_format,
        });
        Ok(())
    }

    /// Clears any registered demand-driven mapped scanout source (e.g. when
    /// switching back to inline or DMA-BUF capture).
    pub fn clear_mapped_source(&self) {
        *self.mapped_source.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Reads the latest frame on-demand from the registered mapped scanout
    /// source if pending damage exists (or no snapshot has been captured yet).
    /// Returns `Ok(true)` if a mapped source is registered (whether refreshed
    /// or already up-to-date), `Ok(false)` if no mapped source is active.
    pub fn refresh_mapped_source_if_dirty(&self) -> Result<bool, String> {
        let snapshot = {
            let guard = self.mapped_source.lock().unwrap_or_else(|e| e.into_inner());
            let Some(src) = guard.as_ref() else {
                return Ok(false);
            };
            let start_gen = self.damage_gen();
            if self.frame_seq() > 0 && self.captured_gen.load(Ordering::Acquire) >= start_gen {
                return Ok(true);
            }
            let file = src.file.try_clone().map_err(|e| e.to_string())?;
            (
                file,
                src.offset,
                src.width,
                src.height,
                src.stride,
                src.pixman_format,
                start_gen,
            )
        };
        let (file, offset, width, height, stride, pixman_format, start_gen) = snapshot;
        let raw = read_map_rows(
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
        let packed = if is_native_xrgb_pixman(pixman_format) {
            raw
        } else {
            convert_packed_pixman(width, height, width * 4, pixman_format, &raw)?
        };
        self.update_full_bgra_owned_with_capture_gen(width, height, packed, Some(start_gen))?;
        Ok(true)
    }

    /// Returns `false` when the hub already holds an up-to-date frame and no
    /// mapped-scanout or on-demand capture refresh is needed.
    pub fn needs_refresh(&self) -> bool {
        if let Ok(guard) = self.mapped_source.lock()
            && guard.is_some()
        {
            return self.frame_seq() == 0
                || self.captured_gen.load(Ordering::Acquire) < self.damage_gen();
        }
        if self.refresh_notify.is_none() {
            return false;
        }
        if self.frame_seq() == 0 {
            return true;
        }
        self.on_demand_active.load(Ordering::Acquire)
            && self.captured_gen.load(Ordering::Acquire) < self.damage_gen()
    }

    /// Signals an on-demand capture producer (when configured and active) and
    /// waits up to `timeout` for capture to cover the current `damage_gen`
    /// (or for `frame_seq` to advance on backends that do not track
    /// `captured_gen`, such as X11 RDP). No-op when `refresh_notify` is `None`,
    /// push-based CPU capture already populated the hub, or an on-demand
    /// capture already matches the latest `damage_gen`.
    pub async fn request_refresh(&self, timeout: Duration) {
        match self.refresh_mapped_source_if_dirty() {
            Ok(true) => return,
            Ok(false) => {}
            Err(err) => {
                debug!(
                    target: "automation",
                    err = %err,
                    "on-demand mapped scanout refresh failed"
                );
                return;
            }
        }
        let Some(notify) = self.refresh_notify.as_ref() else {
            return;
        };
        // Subscribe BEFORE checking freshness so a completion racing with the
        // check can never cause a lost wakeup.
        let mut changes = self.change_tx.subscribe();
        let start_seq = *changes.borrow_and_update();
        let on_demand = self.on_demand_active.load(Ordering::Acquire);
        if !on_demand && start_seq > 0 {
            return;
        }
        let target_gen = self.damage_gen();
        if on_demand && start_seq > 0 && self.captured_gen.load(Ordering::Acquire) >= target_gen {
            return;
        }
        notify.notify_one();
        let wait = async {
            loop {
                if changes.changed().await.is_err() {
                    return;
                }
                let seq = *changes.borrow_and_update();
                if !self.on_demand_active.load(Ordering::Acquire) {
                    return;
                }
                let cap_gen = self.captured_gen.load(Ordering::Acquire);
                if cap_gen >= target_gen || (cap_gen == 0 && seq != start_seq) {
                    return;
                }
                // An older in-flight capture finished before `target_gen`;
                // re-signal the producer to capture the newer damage.
                notify.notify_one();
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

    pub fn dimensions_and_seq(&self) -> Option<(u32, u32, u64)> {
        self.read_frame()
            .as_ref()
            .map(|f| (f.width, f.height, f.frame_seq))
    }

    pub fn frame_age(&self) -> Option<Duration> {
        self.read_frame().as_ref().map(|f| f.updated_at.elapsed())
    }

    pub fn snapshot(&self) -> Option<FrameSnapshot> {
        self.read_frame().as_ref().map(|f| FrameSnapshot {
            width: f.width,
            height: f.height,
            pixels: Arc::clone(&f.pixels),
            frame_seq: f.frame_seq,
            updated_at: f.updated_at,
        })
    }

    /// Returns a zero-copy `Arc<[u8]>` snapshot when uncropped, or clones only
    /// the validated crop rectangle while holding the read lock.
    pub fn snapshot_region(&self, crop: Option<(u32, u32, u32, u32)>) -> Option<FrameSnapshot> {
        let guard = self.read_frame();
        let frame = guard.as_ref()?;
        let (x, y, w, h) = validate_crop(frame.width, frame.height, crop).ok()?;
        if x == 0 && y == 0 && w == frame.width && h == frame.height {
            return Some(FrameSnapshot {
                width: frame.width,
                height: frame.height,
                pixels: Arc::clone(&frame.pixels),
                frame_seq: frame.frame_seq,
                updated_at: frame.updated_at,
            });
        }
        let row_bytes = w as usize * 4;
        let mut pixels = Vec::with_capacity(row_bytes.checked_mul(h as usize)?);
        for row in 0..h as usize {
            let start = (y as usize + row) * frame.width as usize * 4 + x as usize * 4;
            pixels.extend_from_slice(&frame.pixels[start..start + row_bytes]);
        }
        Some(FrameSnapshot {
            width: w,
            height: h,
            pixels: Arc::from(pixels),
            frame_seq: frame.frame_seq,
            updated_at: frame.updated_at,
        })
    }

    fn publish(&self, guard: &mut Option<StoredFrame>, width: u32, height: u32, pixels: Vec<u8>) {
        if let Some(existing) = guard.as_mut()
            && existing.width == width
            && existing.height == height
            && existing.pixels.as_ref() == pixels.as_slice()
        {
            let old_seq = existing.frame_seq;
            let frame_seq = old_seq.wrapping_add(1);
            existing.frame_seq = frame_seq;
            existing.updated_at = Instant::now();
            self.carry_forward_frame_hash(old_seq, frame_seq);
            self.record_unchanged_thumb(frame_seq);
            self.change_tx.send_replace(frame_seq);
            return;
        }
        let frame_seq = guard.as_ref().map_or(1, |f| f.frame_seq.wrapping_add(1));
        self.record_thumb(frame_seq, width, height, &pixels);
        *guard = Some(StoredFrame {
            width,
            height,
            pixels: Arc::from(pixels),
            frame_seq,
            updated_at: Instant::now(),
        });
        self.change_tx.send_replace(frame_seq);
    }

    /// Replaces the framebuffer from an already-packed BGRA `Vec<u8>` with zero
    /// extra pixel copy, optionally advancing `captured_gen` BEFORE notifying
    /// `change_tx` waiters so `request_refresh` never observes stale `captured_gen`.
    pub fn update_full_bgra_owned(
        &self,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    ) -> Result<(), String> {
        self.update_full_bgra_owned_with_capture_gen(width, height, pixels, None)
    }

    pub fn update_full_bgra_owned_with_capture_gen(
        &self,
        width: u32,
        height: u32,
        pixels: Vec<u8>,
        captured_gen: Option<u64>,
    ) -> Result<(), String> {
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| "frame stride overflow".to_string())?;
        let (_, packed_len) = validate_frame_geometry(width, height, stride, pixels.len())?;
        if pixels.len() != packed_len {
            return Err(format!(
                "owned BGRA buffer has {} bytes, expected {packed_len}",
                pixels.len()
            ));
        }
        let mut guard = self.write_frame();
        if let Some(start_gen) = captured_gen {
            self.captured_gen.fetch_max(start_gen, Ordering::AcqRel);
        }
        self.publish(&mut guard, width, height, pixels);
        Ok(())
    }

    /// Replaces the framebuffer from tightly packed or padded BGRA/XRGB rows.
    ///
    /// Mutates the existing backing buffer in place via `Arc::get_mut` when no
    /// concurrent reader holds a snapshot, falling back to Copy-on-Write only
    /// when shared.
    pub fn update_full_bgra(
        &self,
        width: u32,
        height: u32,
        stride: u32,
        src: &[u8],
    ) -> Result<(), String> {
        let (row_bytes, packed_len) = validate_frame_geometry(width, height, stride, src.len())?;
        let mut guard = self.write_frame();
        if let Some(frame) = guard.as_mut()
            && frame.width == width
            && frame.height == height
            && frame.pixels.len() == packed_len
            && let Some(buf) = Arc::get_mut(&mut frame.pixels)
        {
            let identical = if stride as usize == row_bytes {
                buf[..] == src[..packed_len]
            } else {
                (0..height as usize).all(|row| {
                    let src_start = row * stride as usize;
                    buf[row * row_bytes..(row + 1) * row_bytes]
                        == src[src_start..src_start + row_bytes]
                })
            };
            let old_seq = frame.frame_seq;
            if !identical {
                if stride as usize == row_bytes {
                    buf.copy_from_slice(&src[..packed_len]);
                } else {
                    for row in 0..height as usize {
                        let src_start = row * stride as usize;
                        buf[row * row_bytes..(row + 1) * row_bytes]
                            .copy_from_slice(&src[src_start..src_start + row_bytes]);
                    }
                }
            }
            frame.frame_seq = old_seq.wrapping_add(1);
            frame.updated_at = Instant::now();
            let frame_seq = frame.frame_seq;
            if identical {
                self.carry_forward_frame_hash(old_seq, frame_seq);
                self.record_unchanged_thumb(frame_seq);
            } else {
                self.record_thumb(frame_seq, width, height, buf);
            }
            drop(guard);
            self.change_tx.send_replace(frame_seq);
            return Ok(());
        }
        drop(guard);
        let mut packed = vec![0u8; packed_len];
        if stride as usize == row_bytes {
            packed.copy_from_slice(&src[..packed_len]);
        } else {
            for row in 0..height as usize {
                let src_start = row * stride as usize;
                packed[row * row_bytes..(row + 1) * row_bytes]
                    .copy_from_slice(&src[src_start..src_start + row_bytes]);
            }
        }
        let mut guard = self.write_frame();
        self.publish(&mut guard, width, height, packed);
        Ok(())
    }

    /// Patches a fully in-bounds dirty rectangle into the existing framebuffer.
    ///
    /// Mutates in place via `Arc::get_mut` when sole owner (zero full-frame
    /// copy on dirty rects) and uses Copy-on-Write when a reader holds a
    /// concurrent `FrameSnapshot`.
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
        let dst_stride = frame.width as usize * 4;
        let identical = (0..h as usize).all(|row| {
            let src_start = row * src_stride as usize;
            let dst_start = (y as usize + row) * dst_stride + x as usize * 4;
            frame.pixels[dst_start..dst_start + row_bytes] == src[src_start..src_start + row_bytes]
        });
        let old_seq = frame.frame_seq;
        if !identical {
            if let Some(buf) = Arc::get_mut(&mut frame.pixels) {
                for row in 0..h as usize {
                    let src_start = row * src_stride as usize;
                    let dst_start = (y as usize + row) * dst_stride + x as usize * 4;
                    buf[dst_start..dst_start + row_bytes]
                        .copy_from_slice(&src[src_start..src_start + row_bytes]);
                }
            } else {
                let mut buf = frame.pixels.to_vec();
                for row in 0..h as usize {
                    let src_start = row * src_stride as usize;
                    let dst_start = (y as usize + row) * dst_stride + x as usize * 4;
                    buf[dst_start..dst_start + row_bytes]
                        .copy_from_slice(&src[src_start..src_start + row_bytes]);
                }
                frame.pixels = Arc::from(buf);
            }
        }
        frame.frame_seq = old_seq.wrapping_add(1);
        frame.updated_at = Instant::now();
        let frame_seq = frame.frame_seq;
        if identical {
            self.carry_forward_frame_hash(old_seq, frame_seq);
            self.record_unchanged_thumb(frame_seq);
        } else {
            self.record_thumb(frame_seq, frame.width, frame.height, &frame.pixels);
        }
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
    if frame_width > MAX_AUTOMATION_FRAME_DIM
        || frame_height > MAX_AUTOMATION_FRAME_DIM
        || w > MAX_AUTOMATION_FRAME_DIM
        || h > MAX_AUTOMATION_FRAME_DIM
    {
        return Err(format!(
            "mapped frame exceeds {MAX_AUTOMATION_FRAME_DIM}x{MAX_AUTOMATION_FRAME_DIM} automation limit"
        ));
    }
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
    let total_bytes = rect_row_bytes
        .checked_mul(h as usize)
        .ok_or_else(|| "mapped buffer length overflow".to_string())?;
    let mut packed = vec![0u8; total_bytes];
    let file_len = file.metadata().map_err(|e| e.to_string())?.len();
    // Single contiguous pread fast-path when rows are tightly packed (`stride == w * 4`)
    // and reading full width (`x == 0 && w == frame_width`) — eliminates 1,080 per-row
    // syscalls for 1080p SQSH/ScanoutMap snapshots!
    if x == 0 && w == frame_width && stride as usize == rect_row_bytes {
        let at = offset
            .checked_add(u64::from(y) * u64::from(stride))
            .ok_or_else(|| "mapped read offset overflow".to_string())?;
        if at
            .checked_add(total_bytes as u64)
            .is_none_or(|end| end > file_len)
        {
            return Err("mapped read exceeds backing file".to_string());
        }
        read_exact_at(file, &mut packed, at)?;
        return Ok(packed);
    }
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
    demand_driven_maps: bool,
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
            demand_driven_maps: false,
        }
    }

    /// Creates a demand-driven tap for high-rate zero-copy `FastFrame` (`SQSH`)
    /// streams: `ScanoutMap` / `UpdateMap` record only the backing metadata and
    /// bump `damage_gen` (~5 ns, 0 copies) when `:9090` is idle, materializing
    /// snapshots via a single contiguous `pread` ONLY when `:9090` requests one
    /// or a `wait_change` waiter is actively observing.
    pub fn new_demand_driven(hub: Arc<FrameSnapshotHub>, console_idx: u32) -> Self {
        Self {
            hub,
            console_idx,
            map: None,
            demand_driven_maps: true,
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
                self.hub.clear_mapped_source();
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
                backing_id,
                offset,
                width,
                height,
                stride,
                pixman_format,
                ..
            } if *console_idx == self.console_idx => {
                if self.demand_driven_maps {
                    let res = self.hub.set_mapped_source(
                        &fd.as_fd(),
                        *backing_id,
                        *offset,
                        *width,
                        *height,
                        *stride,
                        *pixman_format,
                    );
                    if res.is_ok() {
                        self.hub.mark_damage();
                        if self.hub.active_waiters() > 0 {
                            let _ = self.hub.refresh_mapped_source_if_dirty();
                        }
                    }
                    res
                } else {
                    self.hub.clear_mapped_source();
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
            }
            DisplayEvent::UpdateMap {
                console_idx,
                x,
                y,
                width,
                height,
            } if *console_idx == self.console_idx => {
                if self.demand_driven_maps {
                    self.hub.mark_damage();
                    if self.hub.active_waiters() > 0 {
                        let _ = self.hub.refresh_mapped_source_if_dirty();
                    }
                    Ok(())
                } else {
                    let Some(map) = self.map.as_ref() else {
                        return;
                    };
                    update_mapped_rect(&self.hub, map, *x, *y, *width, *height)
                }
            }
            DisplayEvent::ScanoutDmabuf { console_idx, .. }
            | DisplayEvent::Disable { console_idx }
                if *console_idx == self.console_idx =>
            {
                self.map = None;
                self.hub.clear_mapped_source();
                self.hub.mark_damage();
                Ok(())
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

/// Encodes a 24-bit RGB PNG using fast pure-Rust zlib deflate (`miniz_oxide`),
/// fusing BGRA->RGB conversion and PNG filter bytes into a single buffer.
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
        return Err("image dimensions must be non-zero".to_string());
    }
    let (x, y, w, h) = validate_crop(width, height, crop)?;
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
    let out_w = w.div_ceil(scale);
    let out_h = h.div_ceil(scale);
    let raw_row_bytes = (out_w as usize)
        .checked_mul(3)
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| "PNG row size overflow".to_string())?;
    let raw_len = raw_row_bytes
        .checked_mul(out_h as usize)
        .ok_or_else(|| "PNG raw buffer overflow".to_string())?;
    let mut raw = vec![0u8; raw_len];
    let step = scale as usize;
    let src_stride = width as usize * 4;
    for (oy, dst_row) in raw.chunks_exact_mut(raw_row_bytes).enumerate() {
        dst_row[0] = 0; // PNG filter type 0 (None)
        let dst_rgb = &mut dst_row[1..];
        let sy = y as usize + oy * step;
        let row_base = sy * src_stride;
        if step == 1 {
            let start = row_base + x as usize * 4;
            let end = start + w as usize * 4;
            let src_px = bgra[start..end].as_chunks::<4>().0;
            let dst_px = dst_rgb.as_chunks_mut::<3>().0;
            for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
            }
        } else {
            let dst_px = dst_rgb.as_chunks_mut::<3>().0;
            let mut idx = row_base + x as usize * 4;
            let step_bytes = step * 4;
            for dst in dst_px {
                dst[0] = bgra[idx + 2];
                dst[1] = bgra[idx + 1];
                dst[2] = bgra[idx];
                idx += step_bytes;
            }
        }
    }
    encode_png_from_raw(out_w, out_h, &raw)
}

fn encode_png_from_raw(width: u32, height: u32, raw: &[u8]) -> Result<Vec<u8>, String> {
    let zlib = miniz_oxide::deflate::compress_to_vec_zlib(raw, 1);
    let mut png = Vec::with_capacity(zlib.len() + 57);
    png.extend_from_slice(PNG_MAGIC);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut png, *b"IDAT", &zlib)?;
    push_png_chunk(&mut png, *b"IEND", &[])?;
    Ok(png)
}

/// Encodes a packed 24-bit RGB buffer into a fast zlib-compressed PNG.
pub fn encode_rgb_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("PNG dimensions must be non-zero".to_string());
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
    let row_bytes = width as usize * 3;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for row in rgb.chunks_exact(row_bytes) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    encode_png_from_raw(width, height, &raw)
}

/// Encodes a BGRA framebuffer (with optional crop and integer downscale) into a
/// pure-Rust JPEG at `quality` (`1..=100`, typically `80`).
///
/// Uses native `jpeg_encoder::ColorType::Bgra` directly when uncropped at
/// `scale == 1`, avoiding a 6.22 MiB intermediate RGB swizzle buffer at 1080p.
pub fn encode_jpeg(
    width: u32,
    height: u32,
    bgra: &[u8],
    crop: Option<(u32, u32, u32, u32)>,
    scale: u32,
    quality: u8,
) -> Result<Vec<u8>, String> {
    if crop.is_none() && scale == 1 {
        let w16 = u16::try_from(width)
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| "JPEG width must be in 1..=65535".to_string())?;
        let h16 = u16::try_from(height)
            .ok()
            .filter(|&v| v > 0)
            .ok_or_else(|| "JPEG height must be in 1..=65535".to_string())?;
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
        let quality = quality.clamp(1, 100);
        let mut out = Vec::with_capacity((expected / 16).max(4096));
        let encoder = jpeg_encoder::Encoder::new(&mut out, quality);
        encoder
            .encode(bgra, w16, h16, jpeg_encoder::ColorType::Bgra)
            .map_err(|e| format!("JPEG encode failed: {e}"))?;
        return Ok(out);
    }
    let (out_w, out_h, rgb) = extract_rgb_scaled(width, height, bgra, crop, scale)?;
    encode_rgb_jpeg(out_w, out_h, &rgb, quality)
}

/// Encodes a packed 24-bit RGB buffer into a pure-Rust JPEG.
pub fn encode_rgb_jpeg(
    width: u32,
    height: u32,
    rgb: &[u8],
    quality: u8,
) -> Result<Vec<u8>, String> {
    let w16 = u16::try_from(width)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| "JPEG width must be in 1..=65535".to_string())?;
    let h16 = u16::try_from(height)
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| "JPEG height must be in 1..=65535".to_string())?;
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
    let quality = quality.clamp(1, 100);
    let mut out = Vec::with_capacity((expected / 12).max(4096));
    let encoder = jpeg_encoder::Encoder::new(&mut out, quality);
    encoder
        .encode(rgb, w16, h16, jpeg_encoder::ColorType::Rgb)
        .map_err(|e| format!("JPEG encode failed: {e}"))?;
    Ok(out)
}

fn extract_rgb_scaled(
    width: u32,
    height: u32,
    bgra: &[u8],
    crop: Option<(u32, u32, u32, u32)>,
    scale: u32,
) -> Result<(u32, u32, Vec<u8>), String> {
    if !matches!(scale, 1 | 2 | 4) {
        return Err("scale must be one of 1, 2, or 4".to_string());
    }
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_string());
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
    let dst_row_bytes = out_w as usize * 3;
    let mut rgb = vec![0u8; dst_row_bytes * out_h as usize];
    let step = scale as usize;
    let src_stride = width as usize * 4;
    for (dy, dst_row) in rgb.chunks_exact_mut(dst_row_bytes).enumerate() {
        let sy = y as usize + dy * step;
        let row_base = sy * src_stride;
        if step == 1 {
            let start = row_base + x as usize * 4;
            let end = start + w as usize * 4;
            let src_px = bgra[start..end].as_chunks::<4>().0;
            let dst_px = dst_row.as_chunks_mut::<3>().0;
            for (src, dst) in src_px.iter().zip(dst_px.iter_mut()) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
            }
        } else {
            let dst_px = dst_row.as_chunks_mut::<3>().0;
            let mut idx = row_base + x as usize * 4;
            let step_bytes = step * 4;
            for dst in dst_px {
                dst[0] = bgra[idx + 2];
                dst[1] = bgra[idx + 1];
                dst[2] = bgra[idx];
                idx += step_bytes;
            }
        }
    }
    Ok((out_w, out_h, rgb))
}

#[cfg(test)]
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

#[cfg(test)]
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

    fn frame_changed(message: impl Into<String>) -> Self {
        Self {
            status: 409,
            message: format!("frame_changed: {}", message.into()),
        }
    }
}

const MAX_SETTLE_PHASE_MS: u64 = 15_000;
const MAX_SETTLE_TIMEOUT_MS: u64 = 30_000;

fn default_settle_first_ms() -> u64 {
    1200
}

fn default_settle_quiet_ms() -> u64 {
    500
}

fn default_settle_timeout_ms() -> u64 {
    6000
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct SettleOptions {
    #[serde(default = "default_settle_first_ms")]
    first_ms: u64,
    #[serde(default = "default_settle_quiet_ms")]
    quiet_ms: u64,
    #[serde(default = "default_settle_timeout_ms")]
    timeout_ms: u64,
}

fn validate_settle_options(opts: SettleOptions) -> Result<SettleOptions, ApiError> {
    if opts.first_ms > MAX_SETTLE_PHASE_MS {
        return Err(ApiError::bad_request(
            "settle.first_ms must be at most 15000",
        ));
    }
    if opts.quiet_ms > MAX_SETTLE_PHASE_MS {
        return Err(ApiError::bad_request(
            "settle.quiet_ms must be at most 15000",
        ));
    }
    if opts.timeout_ms > MAX_SETTLE_TIMEOUT_MS {
        return Err(ApiError::bad_request(
            "settle.timeout_ms must be at most 30000",
        ));
    }
    Ok(opts)
}

fn validate_region_tol(tol: Option<f32>) -> Result<f32, ApiError> {
    match tol {
        None => Ok(frame_guard::DEFAULT_REGION_TOL),
        Some(v) if v.is_finite() && (0.0..=1.0).contains(&v) => Ok(v),
        Some(_) => Err(ApiError::bad_request(
            "region_tol must be a finite number in 0.0..=1.0",
        )),
    }
}

fn check_expected_frame(
    hub: &FrameSnapshotHub,
    expected_frame: u64,
    point: Option<(f64, f64)>,
    tol: f32,
) -> Result<(), ApiError> {
    let latest_seq = hub.frame_seq();
    if latest_seq == expected_frame {
        return Ok(());
    }
    let Some(expected) = hub.thumb_snapshot(expected_frame) else {
        return Err(ApiError::frame_changed(format!(
            "expected frame {expected_frame} not in thumbnail ring (current={latest_seq})"
        )));
    };
    let Some(current) = hub.latest_thumb() else {
        return Err(ApiError::frame_changed(format!(
            "current framebuffer unavailable (expected={expected_frame}, current={latest_seq})"
        )));
    };
    let diff = match point {
        Some((x, y)) => frame_guard::region_diff(
            &expected,
            &current,
            x,
            y,
            frame_guard::DEFAULT_REGION_RADIUS,
        ),
        None => frame_guard::full_diff(&expected, &current),
    };
    if diff > tol {
        return Err(ApiError::frame_changed(format!(
            "expected frame {expected_frame}, current is {latest_seq} (diff={diff:.4} > tol={tol:.4})"
        )));
    }
    Ok(())
}

async fn settle_after_action(
    hub: &FrameSnapshotHub,
    baseline_thumb: Option<frame_guard::Thumbnail>,
    baseline_seq: u64,
    opts: SettleOptions,
) -> (u64, bool, bool) {
    let started = tokio::time::Instant::now();
    let total_deadline = started + Duration::from_millis(opts.timeout_ms);
    let first_deadline = (started + Duration::from_millis(opts.first_ms)).min(total_deadline);
    if opts.timeout_ms == 0 {
        return (hub.frame_seq(), false, true);
    }

    hub.active_waiters.fetch_add(1, Ordering::AcqRel);
    let _waiter_guard = ActiveWaiterGuard {
        counter: &hub.active_waiters,
    };
    if let Some(notify) = hub.refresh_notify.as_ref() {
        notify.notify_one();
    }
    let mut changes = hub.change_tx.subscribe();
    let _ = changes.borrow_and_update();

    let mut current_seq = hub.frame_seq();
    let mut current_thumb = hub.latest_thumb();
    let mut changed = false;

    // Check if frame already changed during action dispatch.
    if current_seq != baseline_seq {
        changed = match (&baseline_thumb, &current_thumb) {
            (Some(b), Some(c)) => frame_guard::frames_differ(
                b,
                c,
                frame_guard::DEFAULT_CELL_DELTA,
                frame_guard::DEFAULT_DIFF_RATIO,
            ),
            _ => true,
        };
    }

    // Phase 1: wait up to `first_ms` for the first differing frame.
    while !changed {
        let now = tokio::time::Instant::now();
        if now >= first_deadline {
            return (hub.frame_seq(), false, true);
        }
        let woke = tokio::select! {
            biased;
            res = changes.changed() => res.is_ok(),
            _ = tokio::time::sleep_until(first_deadline) => false,
        };
        if !woke {
            let seq = hub.frame_seq();
            if seq == current_seq {
                return (seq, false, true);
            }
            current_seq = seq;
        } else {
            current_seq = *changes.borrow_and_update();
        }
        if current_seq != baseline_seq {
            let next_thumb = hub.latest_thumb();
            let differs = match (&baseline_thumb, &next_thumb) {
                (Some(b), Some(c)) => frame_guard::frames_differ(
                    b,
                    c,
                    frame_guard::DEFAULT_CELL_DELTA,
                    frame_guard::DEFAULT_DIFF_RATIO,
                ),
                _ => true,
            };
            current_thumb = next_thumb;
            if differs {
                changed = true;
            }
        }
    }

    // Phase 2: wait until no further differing frame arrives for `quiet_ms`.
    let quiet = Duration::from_millis(opts.quiet_ms);
    let mut quiet_since = tokio::time::Instant::now();
    loop {
        let now = tokio::time::Instant::now();
        let quiet_deadline = quiet_since + quiet;
        if now >= quiet_deadline {
            return (hub.frame_seq(), true, true);
        }
        if now >= total_deadline {
            return (hub.frame_seq(), true, false);
        }
        let wake_at = quiet_deadline.min(total_deadline);
        let woke = tokio::select! {
            biased;
            res = changes.changed() => res.is_ok(),
            _ = tokio::time::sleep_until(wake_at) => false,
        };
        if !woke {
            continue;
        }
        let seq = *changes.borrow_and_update();
        if seq != current_seq {
            let next_thumb = hub.latest_thumb();
            let differs = match (&current_thumb, &next_thumb) {
                (Some(prev), Some(next)) => frame_guard::frames_differ(
                    prev,
                    next,
                    frame_guard::DEFAULT_CELL_DELTA,
                    frame_guard::DEFAULT_DIFF_RATIO,
                ),
                _ => true,
            };
            if differs {
                quiet_since = tokio::time::Instant::now();
            }
            current_seq = seq;
            current_thumb = next_thumb;
        }
    }
}

struct ActionGuardParams {
    expected_frame: Option<u64>,
    region_tol: Option<f32>,
    settle: Option<SettleOptions>,
    point: Option<(f64, f64)>,
}

fn action_guard_params(action: &Action) -> ActionGuardParams {
    match action {
        Action::Touch(r) => {
            let point =
                r.x.zip(r.y)
                    .or_else(|| r.from.map(|[x, y]| (x, y)))
                    .or_else(|| r.center.map(|[x, y]| (x, y)))
                    .or_else(|| {
                        r.events
                            .as_ref()
                            .and_then(|evs| evs.first())
                            .map(|e| (e.x, e.y))
                    });
            ActionGuardParams {
                expected_frame: r.expected_frame,
                region_tol: r.region_tol,
                settle: r.settle,
                point,
            }
        }
        Action::Click(r) => ActionGuardParams {
            expected_frame: r.expected_frame,
            region_tol: r.region_tol,
            settle: r.settle,
            point: r.x.zip(r.y).map(|(x, y)| (f64::from(x), f64::from(y))),
        },
        Action::Key(r) => ActionGuardParams {
            expected_frame: r.expected_frame,
            region_tol: r.region_tol,
            settle: r.settle,
            point: None,
        },
        Action::Type(r) => ActionGuardParams {
            expected_frame: r.expected_frame,
            region_tol: r.region_tol,
            settle: r.settle,
            point: None,
        },
        _ => ActionGuardParams {
            expected_frame: None,
            region_tol: None,
            settle: None,
            point: None,
        },
    }
}

async fn execute_guarded(
    input: &InputController,
    cursor: &mut CursorState,
    hub: &Arc<FrameSnapshotHub>,
    action: Action,
    input_budget: Duration,
) -> Result<Value, ApiError> {
    let params = action_guard_params(&action);
    let tol = validate_region_tol(params.region_tol)?;
    let settle = params.settle.map(validate_settle_options).transpose()?;
    if let Some(exp) = params.expected_frame {
        check_expected_frame(hub, exp, params.point, tol)?;
    }
    let baseline_seq = hub.frame_seq();
    let baseline_thumb = if settle.is_some() {
        hub.latest_thumb()
    } else {
        None
    };
    let mut result = tokio::time::timeout(input_budget, input.execute(cursor, hub, action))
        .await
        .map_err(|_| ApiError {
            status: 408,
            message: "input action exceeded 30s timeout".to_string(),
        })??;
    if let Some(opts) = settle {
        let (frame_seq, changed, settled) =
            settle_after_action(hub, baseline_thumb, baseline_seq, opts).await;
        if let Value::Object(ref mut map) = result {
            map.insert("frame_seq".to_string(), json!(frame_seq));
            map.insert("changed".to_string(), json!(changed));
            map.insert("settled".to_string(), json!(settled));
        }
    }
    Ok(result)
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

/// Default inter-key gap (ms) for deterministic `POST /api/v1/keyboard/type`
/// (paired with [`DEFAULT_TYPE_KEY_HOLD_MS`] = 12 ms -> ~41.7 chars/sec, keeping
/// QEMU's 16-slot `usb-kbd` FIFO 100% lossless against macOS `xhci` 8–10 ms polling).
const DEFAULT_TYPE_KEY_DELAY_MS: u64 = 12;
/// Default per-key hold duration (ms) for deterministic `POST /api/v1/keyboard/type`
/// when `hold_ms` is omitted and `key_delay_ms > 0`.
const DEFAULT_TYPE_KEY_HOLD_MS: u64 = 12;
const MAX_TYPE_KEY_PACING_MS: u64 = 500;

fn default_type_delay() -> u64 {
    DEFAULT_TYPE_KEY_DELAY_MS
}

/// Resolves the deterministic per-key down->up hold duration (ms) for
/// `Action::Type`. Explicit `hold_ms` is respected (clamped to 500 ms); when
/// omitted, defaults to `key_delay_ms.min(DEFAULT_TYPE_KEY_HOLD_MS)` so
/// default `key_delay_ms=12` yields `12 ms` hold + `12 ms` gap (~41.7 chars/sec)
/// while explicit `key_delay_ms=0` remains instant.
fn resolve_type_key_hold_ms(hold_ms: Option<u64>, key_delay_ms: u64) -> u64 {
    match hold_ms {
        Some(h) => h.min(MAX_TYPE_KEY_PACING_MS),
        None => key_delay_ms.min(DEFAULT_TYPE_KEY_HOLD_MS),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseMoveRequest {
    #[serde(default)]
    console_idx: u32,
    x: u32,
    y: u32,
    #[serde(default = "default_move_steps")]
    steps: u32,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    humanize: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseClickRequest {
    #[serde(default)]
    console_idx: u32,
    x: Option<u32>,
    y: Option<u32>,
    button: Option<String>,
    count: Option<u32>,
    hold_ms: Option<u64>,
    #[serde(default)]
    humanize: Option<bool>,
    #[serde(default)]
    expected_frame: Option<u64>,
    #[serde(default)]
    region_tol: Option<f32>,
    #[serde(default)]
    settle: Option<SettleOptions>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseDragRequest {
    #[serde(default)]
    console_idx: u32,
    from: [u32; 2],
    to: [u32; 2],
    button: Option<String>,
    #[serde(default = "default_drag_steps")]
    steps: u32,
    #[serde(default = "default_drag_duration")]
    duration_ms: u64,
    #[serde(default)]
    humanize: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseScrollRequest {
    #[serde(default)]
    console_idx: u32,
    x: Option<u32>,
    y: Option<u32>,
    dx: Option<i32>,
    dy: Option<i32>,
    #[serde(default)]
    humanize: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MouseRelRequest {
    #[serde(default)]
    console_idx: u32,
    dx: f64,
    dy: f64,
    button: Option<String>,
    pressed: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyboardKeyRequest {
    #[serde(default)]
    #[allow(dead_code)]
    console_idx: u32,
    key: String,
    #[serde(default = "default_key_action")]
    action: String,
    #[serde(default)]
    modifiers: Vec<String>,
    #[serde(default)]
    hold_ms: Option<u64>,
    #[serde(default)]
    humanize: Option<bool>,
    #[serde(default)]
    expected_frame: Option<u64>,
    #[serde(default)]
    region_tol: Option<f32>,
    #[serde(default)]
    settle: Option<SettleOptions>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyboardTypeRequest {
    #[serde(default)]
    #[allow(dead_code)]
    console_idx: u32,
    text: String,
    #[serde(default = "default_type_delay")]
    key_delay_ms: u64,
    #[serde(default)]
    hold_ms: Option<u64>,
    #[serde(default)]
    paste: bool,
    #[serde(default)]
    paste_shortcut: Option<String>,
    #[serde(default)]
    paste_fallback: Option<String>,
    #[serde(default)]
    humanize: Option<bool>,
    #[serde(default)]
    expected_frame: Option<u64>,
    #[serde(default)]
    region_tol: Option<f32>,
    #[serde(default)]
    settle: Option<SettleOptions>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitChangeRequest {
    #[serde(default)]
    #[allow(dead_code)]
    console_idx: u32,
    rect: Option<[u32; 4]>,
    timeout_ms: Option<u64>,
    min_changed_pixels: Option<u32>,
    sample_step: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitStableRequest {
    #[serde(default)]
    console_idx: u32,
    quiet_ms: Option<u64>,
    timeout_ms: Option<u64>,
    max_changed_ratio: Option<f32>,
    channel_tol: Option<u8>,
    rect: Option<[u32; 4]>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct UiTreePostRequest {
    #[serde(default)]
    #[allow(dead_code)]
    console_idx: u32,
    #[serde(alias = "since_rev")]
    since: Option<u64>,
    scope: Option<String>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterTemplateRequest {
    id: String,
    width: Option<u32>,
    height: Option<u32>,
    bgra_base64: Option<String>,
    rect: Option<[u32; 4]>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FindTemplateRequest {
    id: String,
    #[serde(default)]
    #[allow(dead_code)]
    console_idx: u32,
    region: Option<[u32; 4]>,
    threshold: Option<f32>,
    max_matches: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClipboardSetRequest {
    text: Option<String>,
    png_base64: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadJsonRequest {
    filename: String,
    content_base64: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TouchSequenceEvent {
    kind: String,
    #[serde(default)]
    slot: u64,
    x: f64,
    y: f64,
    #[serde(default)]
    delay_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TouchRequest {
    #[serde(default)]
    console_idx: u32,
    /// `"tap"` (default when `x`/`y` supplied), `"swipe"`, `"pinch"`, or `"sequence"`.
    #[serde(default)]
    mode: Option<String>,
    // `tap`
    x: Option<f64>,
    y: Option<f64>,
    hold_ms: Option<u64>,
    count: Option<u32>,
    slot: Option<u64>,
    // `swipe`
    from: Option<[f64; 2]>,
    to: Option<[f64; 2]>,
    // `pinch`
    center: Option<[f64; 2]>,
    start_distance: Option<f64>,
    end_distance: Option<f64>,
    #[serde(default)]
    angle_deg: f64,
    #[serde(default)]
    rotate_deg: f64,
    slots: Option<[u64; 2]>,
    // Shared motion controls (`swipe` / `pinch`)
    duration_ms: Option<u64>,
    steps: Option<u32>,
    // `sequence`
    events: Option<Vec<TouchSequenceEvent>>,
    #[serde(default)]
    humanize: Option<bool>,
    #[serde(default)]
    expected_frame: Option<u64>,
    #[serde(default)]
    region_tol: Option<f32>,
    #[serde(default)]
    settle: Option<SettleOptions>,
}

#[derive(Debug)]
enum Action {
    Move(MouseMoveRequest),
    Click(MouseClickRequest),
    Drag(MouseDragRequest),
    Scroll(MouseScrollRequest),
    Rel(MouseRelRequest),
    Touch(TouchRequest),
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
    Touch(TouchRequest),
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
            BatchAction::Touch(v) => Self::Touch(v),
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
    #[serde(default)]
    humanize: Option<bool>,
}

#[derive(Debug, Clone, Copy)]
struct CursorState {
    x: f64,
    y: f64,
}

/// Hard wall-clock cap on any single input or `/api/v1/batch` request so
/// humanized sequences cannot starve `console_lock`.
const MAX_INPUT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// RAII guard that emits a non-blocking `InputEvent::ReleaseAll` on `Drop` if
/// an input action holding a mouse button or keyboard modifier is cancelled
/// (timeout / client disconnect) or exits early on error before disarming.
struct InputReleaseGuard<'a> {
    tx: &'a mpsc::Sender<InputEvent>,
    armed: bool,
}

impl<'a> InputReleaseGuard<'a> {
    fn new(tx: &'a mpsc::Sender<InputEvent>) -> Self {
        Self { tx, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InputReleaseGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.try_send(InputEvent::ReleaseAll);
        }
    }
}

#[derive(Debug)]
struct InputController {
    tx: mpsc::Sender<InputEvent>,
    cursor: Mutex<CursorState>,
    fallback_width: u32,
    fallback_height: u32,
    default_style: InputStyle,
    rng: std::sync::Mutex<HumanRng>,
}

impl InputController {
    fn should_humanize(&self, override_opt: Option<bool>) -> bool {
        override_opt.unwrap_or_else(|| self.default_style.is_human())
    }

    fn with_rng<T>(&self, f: impl FnOnce(&mut HumanRng) -> T) -> T {
        let mut g = self.rng.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    async fn move_human(
        &self,
        cursor: &mut CursorState,
        hub: &FrameSnapshotHub,
        console_idx: u32,
        x: u32,
        y: u32,
    ) -> Result<(), ApiError> {
        let dims = self.dimensions(hub);
        let start = (cursor.x, cursor.y);
        let plan =
            self.with_rng(|rng| plan_human_move(start, (f64::from(x), f64::from(y)), dims, rng));
        for step in plan.steps {
            self.send_motion(cursor, hub, console_idx, step.x, step.y)
                .await?;
            if step.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(step.delay_ms)).await;
            }
        }
        Ok(())
    }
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
        console_idx: u32,
        x: f64,
        y: f64,
    ) -> Result<(), ApiError> {
        let (width, height) = self.dimensions(hub);
        let x = x.clamp(0.0, f64::from(width.saturating_sub(1)));
        let y = y.clamp(0.0, f64::from(height.saturating_sub(1)));
        self.send(InputEvent::PointerMotionAbs {
            console_idx,
            x,
            y,
            surface_w: width,
            surface_h: height,
            delta: None,
        })
        .await?;
        cursor.x = x;
        cursor.y = y;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn move_smooth(
        &self,
        cursor: &mut CursorState,
        hub: &FrameSnapshotHub,
        console_idx: u32,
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
            self.send_motion(cursor, hub, console_idx, px, py).await?;
            if duration_ms > 0 && step < steps {
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    fn max_touch_slots(hub: &FrameSnapshotHub) -> u64 {
        let probed = hub.multitouch_max_slots();
        if probed > 0 {
            u64::from(probed).min(10)
        } else {
            10
        }
    }

    async fn send_touch(
        &self,
        hub: &FrameSnapshotHub,
        console_idx: u32,
        kind: TouchKind,
        slot: u64,
        x: f64,
        y: f64,
    ) -> Result<(), ApiError> {
        let max_slots = Self::max_touch_slots(hub);
        if slot >= max_slots {
            return Err(ApiError::bad_request(format!(
                "touch slot must be between 0 and {}",
                max_slots - 1
            )));
        }
        if !x.is_finite() || !y.is_finite() {
            return Err(ApiError::bad_request("touch coordinates must be finite"));
        }
        let (width, height) = self.dimensions(hub);
        let cx = x.clamp(0.0, f64::from(width.saturating_sub(1)));
        let cy = y.clamp(0.0, f64::from(height.saturating_sub(1)));
        self.send(InputEvent::Touch {
            console_idx,
            kind,
            slot,
            x: cx,
            y: cy,
            surface_w: width,
            surface_h: height,
        })
        .await
    }

    async fn execute_touch(
        &self,
        hub: &FrameSnapshotHub,
        req: TouchRequest,
    ) -> Result<Value, ApiError> {
        let mode = match req.mode.as_deref() {
            Some(m) => m.trim().to_ascii_lowercase(),
            None if req.events.is_some() => "sequence".to_string(),
            None if req.center.is_some() => "pinch".to_string(),
            None if req.from.is_some() && req.to.is_some() => "swipe".to_string(),
            None => "tap".to_string(),
        };
        let humanize = self.should_humanize(req.humanize);

        match mode.as_str() {
            "tap" => {
                let x = req
                    .x
                    .ok_or_else(|| ApiError::bad_request("touch tap requires x and y"))?;
                let y = req
                    .y
                    .ok_or_else(|| ApiError::bad_request("touch tap requires x and y"))?;
                if !x.is_finite() || !y.is_finite() {
                    return Err(ApiError::bad_request("touch coordinates must be finite"));
                }
                let slot = req.slot.unwrap_or(0);
                let max_slots = Self::max_touch_slots(hub);
                if slot >= max_slots {
                    return Err(ApiError::bad_request(format!(
                        "touch slot must be between 0 and {}",
                        max_slots - 1
                    )));
                }
                let count = req.count.unwrap_or(1);
                if !(1..=5).contains(&count) {
                    return Err(ApiError::bad_request("count must be between 1 and 5"));
                }
                if let Some(h) = req.hold_ms
                    && h > 5000
                {
                    return Err(ApiError::bad_request("hold_ms must be at most 5000"));
                }
                let mut release_guard = InputReleaseGuard::new(&self.tx);
                for tap_idx in 0..count {
                    let hold_ms = if humanize {
                        req.hold_ms
                            .unwrap_or_else(|| self.with_rng(HumanRng::click_hold_ms))
                    } else {
                        req.hold_ms.unwrap_or(45)
                    };
                    self.send_touch(hub, req.console_idx, TouchKind::Begin, slot, x, y)
                        .await?;
                    if hold_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                    }
                    self.send_touch(hub, req.console_idx, TouchKind::End, slot, x, y)
                        .await?;
                    if tap_idx + 1 < count {
                        let gap = if humanize {
                            self.with_rng(HumanRng::click_gap_ms)
                        } else {
                            60
                        };
                        tokio::time::sleep(Duration::from_millis(gap)).await;
                    }
                }
                release_guard.disarm();
                Ok(json!({
                    "ok": true,
                    "mode": "tap",
                    "slot": slot,
                    "count": count,
                    "x": x,
                    "y": y,
                    "console_idx": req.console_idx,
                }))
            }
            "swipe" => {
                let from = req
                    .from
                    .ok_or_else(|| ApiError::bad_request("touch swipe requires from and to"))?;
                let to = req
                    .to
                    .ok_or_else(|| ApiError::bad_request("touch swipe requires from and to"))?;
                if !from[0].is_finite()
                    || !from[1].is_finite()
                    || !to[0].is_finite()
                    || !to[1].is_finite()
                {
                    return Err(ApiError::bad_request("touch coordinates must be finite"));
                }
                let slot = req.slot.unwrap_or(0);
                let max_slots = Self::max_touch_slots(hub);
                if slot >= max_slots {
                    return Err(ApiError::bad_request(format!(
                        "touch slot must be between 0 and {}",
                        max_slots - 1
                    )));
                }
                let steps = req.steps.unwrap_or(18);
                let duration_ms = req.duration_ms.unwrap_or(260);
                if !(1..=256).contains(&steps) {
                    return Err(ApiError::bad_request("steps must be between 1 and 256"));
                }
                if duration_ms > 5000 {
                    return Err(ApiError::bad_request("duration_ms must be at most 5000"));
                }
                let mut release_guard = InputReleaseGuard::new(&self.tx);
                self.send_touch(
                    hub,
                    req.console_idx,
                    TouchKind::Begin,
                    slot,
                    from[0],
                    from[1],
                )
                .await?;
                if humanize {
                    let dims = self.dimensions(hub);
                    let plan = self.with_rng(|rng| {
                        plan_human_move((from[0], from[1]), (to[0], to[1]), dims, rng)
                    });
                    for step in plan.steps {
                        if step.delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(step.delay_ms)).await;
                        }
                        self.send_touch(
                            hub,
                            req.console_idx,
                            TouchKind::Update,
                            slot,
                            step.x,
                            step.y,
                        )
                        .await?;
                    }
                } else {
                    let delay = Duration::from_millis(duration_ms) / steps;
                    for step in 1..=steps {
                        let u = f64::from(step) / f64::from(steps);
                        // Smooth cubic ease-out matches natural finger swipe deceleration.
                        let t = 1.0 - (1.0 - u).powi(3);
                        let px = from[0] + (to[0] - from[0]) * t;
                        let py = from[1] + (to[1] - from[1]) * t;
                        if duration_ms > 0 {
                            tokio::time::sleep(delay).await;
                        }
                        self.send_touch(hub, req.console_idx, TouchKind::Update, slot, px, py)
                            .await?;
                    }
                }
                self.send_touch(hub, req.console_idx, TouchKind::End, slot, to[0], to[1])
                    .await?;
                release_guard.disarm();
                Ok(json!({
                    "ok": true,
                    "mode": "swipe",
                    "slot": slot,
                    "from": from,
                    "to": to,
                    "console_idx": req.console_idx,
                }))
            }
            "pinch" => {
                let center = req
                    .center
                    .ok_or_else(|| ApiError::bad_request("touch pinch requires center"))?;
                if !center[0].is_finite() || !center[1].is_finite() {
                    return Err(ApiError::bad_request("touch center must be finite"));
                }
                if !req.angle_deg.is_finite() || !req.rotate_deg.is_finite() {
                    return Err(ApiError::bad_request(
                        "angle_deg and rotate_deg must be finite",
                    ));
                }
                let start_d = req
                    .start_distance
                    .ok_or_else(|| ApiError::bad_request("touch pinch requires start_distance"))?;
                let end_d = req
                    .end_distance
                    .ok_or_else(|| ApiError::bad_request("touch pinch requires end_distance"))?;
                if !start_d.is_finite() || !end_d.is_finite() || start_d <= 0.0 || end_d <= 0.0 {
                    return Err(ApiError::bad_request(
                        "start_distance and end_distance must be positive finite numbers",
                    ));
                }
                let slots = req.slots.unwrap_or([0, 1]);
                let max_slots = Self::max_touch_slots(hub);
                if slots[0] == slots[1] || slots[0] >= max_slots || slots[1] >= max_slots {
                    return Err(ApiError::bad_request(format!(
                        "pinch slots must be two distinct indices in 0..={}",
                        max_slots - 1
                    )));
                }
                let steps = req.steps.unwrap_or(20);
                let duration_ms = req.duration_ms.unwrap_or(320);
                if !(1..=256).contains(&steps) {
                    return Err(ApiError::bad_request("steps must be between 1 and 256"));
                }
                if duration_ms > 5000 {
                    return Err(ApiError::bad_request("duration_ms must be at most 5000"));
                }
                let finger_pts = |t: f64| -> ((f64, f64), (f64, f64)) {
                    let half = 0.5 * (start_d + (end_d - start_d) * t);
                    let rad = (req.angle_deg + req.rotate_deg * t).to_radians();
                    let dx = half * rad.cos();
                    let dy = half * rad.sin();
                    (
                        (center[0] - dx, center[1] - dy),
                        (center[0] + dx, center[1] + dy),
                    )
                };
                let (p0, p1) = finger_pts(0.0);
                let mut release_guard = InputReleaseGuard::new(&self.tx);
                self.send_touch(hub, req.console_idx, TouchKind::Begin, slots[0], p0.0, p0.1)
                    .await?;
                self.send_touch(hub, req.console_idx, TouchKind::Begin, slots[1], p1.0, p1.1)
                    .await?;
                let delay = Duration::from_millis(duration_ms) / steps;
                for step in 1..=steps {
                    let u = f64::from(step) / f64::from(steps);
                    let t = u * u * (3.0 - 2.0 * u); // smoothstep
                    let (q0, q1) = finger_pts(t);
                    if duration_ms > 0 {
                        tokio::time::sleep(delay).await;
                    }
                    self.send_touch(
                        hub,
                        req.console_idx,
                        TouchKind::Update,
                        slots[0],
                        q0.0,
                        q0.1,
                    )
                    .await?;
                    self.send_touch(
                        hub,
                        req.console_idx,
                        TouchKind::Update,
                        slots[1],
                        q1.0,
                        q1.1,
                    )
                    .await?;
                }
                let (e0, e1) = finger_pts(1.0);
                self.send_touch(hub, req.console_idx, TouchKind::End, slots[0], e0.0, e0.1)
                    .await?;
                self.send_touch(hub, req.console_idx, TouchKind::End, slots[1], e1.0, e1.1)
                    .await?;
                release_guard.disarm();
                Ok(json!({
                    "ok": true,
                    "mode": "pinch",
                    "slots": slots,
                    "center": center,
                    "start_distance": start_d,
                    "end_distance": end_d,
                    "console_idx": req.console_idx,
                }))
            }
            "sequence" => {
                const MAX_SEQUENCE_TOTAL_DELAY_MS: u64 = 30_000;
                let events = req
                    .events
                    .ok_or_else(|| ApiError::bad_request("touch sequence requires events array"))?;
                if events.is_empty() || events.len() > 512 {
                    return Err(ApiError::bad_request(
                        "touch sequence must contain between 1 and 512 events",
                    ));
                }
                // Pre-flight validate every event (kind, slot, coordinates, per-event and
                // cumulative delay budget) BEFORE emitting any `TouchKind::Begin` to QEMU.
                let max_slots = Self::max_touch_slots(hub);
                let mut total_delay_ms: u64 = 0;
                let mut parsed = Vec::with_capacity(events.len());
                for ev in events {
                    if ev.delay_ms > 5000 {
                        return Err(ApiError::bad_request("event delay_ms must be at most 5000"));
                    }
                    total_delay_ms = total_delay_ms
                        .checked_add(ev.delay_ms)
                        .filter(|&sum| sum <= MAX_SEQUENCE_TOTAL_DELAY_MS)
                        .ok_or_else(|| {
                            ApiError::bad_request(
                                "touch sequence total delay_ms must be at most 30000",
                            )
                        })?;
                    if ev.slot >= max_slots {
                        return Err(ApiError::bad_request(format!(
                            "touch slot must be between 0 and {}",
                            max_slots - 1
                        )));
                    }
                    if !ev.x.is_finite() || !ev.y.is_finite() {
                        return Err(ApiError::bad_request("touch coordinates must be finite"));
                    }
                    let kind = match ev.kind.trim().to_ascii_lowercase().as_str() {
                        "begin" | "down" => TouchKind::Begin,
                        "update" | "move" => TouchKind::Update,
                        "end" | "up" => TouchKind::End,
                        "cancel" => TouchKind::Cancel,
                        other => {
                            return Err(ApiError::bad_request(format!(
                                "invalid touch event kind {other:?} (expected begin|update|end|cancel)"
                            )));
                        }
                    };
                    parsed.push((kind, ev.slot, ev.x, ev.y, ev.delay_ms));
                }
                let mut release_guard = InputReleaseGuard::new(&self.tx);
                let mut sent = 0usize;
                for (kind, slot, x, y, delay_ms) in parsed {
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    self.send_touch(hub, req.console_idx, kind, slot, x, y)
                        .await?;
                    sent += 1;
                }
                release_guard.disarm();
                Ok(json!({
                    "ok": true,
                    "mode": "sequence",
                    "events_sent": sent,
                    "console_idx": req.console_idx,
                }))
            }
            other => Err(ApiError::bad_request(format!(
                "invalid touch mode {other:?} (expected tap|swipe|pinch|sequence)"
            ))),
        }
    }

    async fn execute(
        &self,
        cursor: &mut CursorState,
        hub: &Arc<FrameSnapshotHub>,
        action: Action,
    ) -> Result<Value, ApiError> {
        match action {
            Action::Touch(req) => self.execute_touch(hub, req).await,
            Action::Move(req) => {
                if !(1..=256).contains(&req.steps) {
                    return Err(ApiError::bad_request("steps must be between 1 and 256"));
                }
                if req.duration_ms > 5000 {
                    return Err(ApiError::bad_request("duration_ms must be at most 5000"));
                }
                if self.should_humanize(req.humanize) {
                    self.move_human(cursor, hub, req.console_idx, req.x, req.y)
                        .await?;
                } else {
                    self.move_smooth(
                        cursor,
                        hub,
                        req.console_idx,
                        req.x,
                        req.y,
                        req.steps,
                        req.duration_ms,
                    )
                    .await?;
                }
                Ok(
                    json!({"ok": true, "x": cursor.x, "y": cursor.y, "console_idx": req.console_idx}),
                )
            }
            Action::Click(req) => {
                let button = parse_button(req.button.as_deref().unwrap_or("left"))?;
                let count = req.count.unwrap_or(1);
                if !(1..=5).contains(&count) {
                    return Err(ApiError::bad_request("count must be between 1 and 5"));
                }
                if let Some(h) = req.hold_ms
                    && h > 5000
                {
                    return Err(ApiError::bad_request("hold_ms must be at most 5000"));
                }
                let humanize = self.should_humanize(req.humanize);
                if req.x.is_some() || req.y.is_some() {
                    let x = req.x.unwrap_or(cursor.x as u32);
                    let y = req.y.unwrap_or(cursor.y as u32);
                    let dist = (f64::from(x) - cursor.x).hypot(f64::from(y) - cursor.y);
                    if humanize && dist > 3.0 {
                        self.move_human(cursor, hub, req.console_idx, x, y).await?;
                    } else {
                        self.move_smooth(cursor, hub, req.console_idx, x, y, 1, 0)
                            .await?;
                    }
                }
                for click_idx in 0..count {
                    let hold_ms = if humanize {
                        req.hold_ms
                            .unwrap_or_else(|| self.with_rng(HumanRng::click_hold_ms))
                    } else {
                        req.hold_ms.unwrap_or(25)
                    };
                    let mut release_guard = InputReleaseGuard::new(&self.tx);
                    self.send(InputEvent::PointerButton {
                        console_idx: req.console_idx,
                        linux_button: button,
                        pressed: true,
                    })
                    .await?;
                    if hold_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                    }
                    self.send(InputEvent::PointerButton {
                        console_idx: req.console_idx,
                        linux_button: button,
                        pressed: false,
                    })
                    .await?;
                    release_guard.disarm();
                    if humanize && click_idx + 1 < count {
                        let gap = self.with_rng(HumanRng::click_gap_ms);
                        tokio::time::sleep(Duration::from_millis(gap)).await;
                    }
                }
                Ok(
                    json!({"ok": true, "count": count, "button": button, "console_idx": req.console_idx}),
                )
            }
            Action::Drag(req) => {
                if !(1..=256).contains(&req.steps) {
                    return Err(ApiError::bad_request("steps must be between 1 and 256"));
                }
                if req.duration_ms > 5000 {
                    return Err(ApiError::bad_request("duration_ms must be at most 5000"));
                }
                let button = parse_button(req.button.as_deref().unwrap_or("left"))?;
                let humanize = self.should_humanize(req.humanize);
                if humanize {
                    let approach_dist = (f64::from(req.from[0]) - cursor.x)
                        .hypot(f64::from(req.from[1]) - cursor.y);
                    if approach_dist > 3.0 {
                        self.move_human(cursor, hub, req.console_idx, req.from[0], req.from[1])
                            .await?;
                    } else {
                        self.move_smooth(
                            cursor,
                            hub,
                            req.console_idx,
                            req.from[0],
                            req.from[1],
                            1,
                            0,
                        )
                        .await?;
                    }
                    let mut release_guard = InputReleaseGuard::new(&self.tx);
                    self.send(InputEvent::PointerButton {
                        console_idx: req.console_idx,
                        linux_button: button,
                        pressed: true,
                    })
                    .await?;
                    let grab_pause = self.with_rng(HumanRng::drag_grab_pause_ms);
                    tokio::time::sleep(Duration::from_millis(grab_pause)).await;
                    let moved = self
                        .move_human(cursor, hub, req.console_idx, req.to[0], req.to[1])
                        .await;
                    if moved.is_ok() {
                        let settle_pause = self.with_rng(HumanRng::drag_settle_pause_ms);
                        tokio::time::sleep(Duration::from_millis(settle_pause)).await;
                    }
                    let released = self
                        .send(InputEvent::PointerButton {
                            console_idx: req.console_idx,
                            linux_button: button,
                            pressed: false,
                        })
                        .await;
                    if released.is_ok() {
                        release_guard.disarm();
                    }
                    moved?;
                    released?;
                } else {
                    self.move_smooth(cursor, hub, req.console_idx, req.from[0], req.from[1], 1, 0)
                        .await?;
                    let mut release_guard = InputReleaseGuard::new(&self.tx);
                    self.send(InputEvent::PointerButton {
                        console_idx: req.console_idx,
                        linux_button: button,
                        pressed: true,
                    })
                    .await?;
                    let moved = self
                        .move_smooth(
                            cursor,
                            hub,
                            req.console_idx,
                            req.to[0],
                            req.to[1],
                            req.steps,
                            req.duration_ms,
                        )
                        .await;
                    let released = self
                        .send(InputEvent::PointerButton {
                            console_idx: req.console_idx,
                            linux_button: button,
                            pressed: false,
                        })
                        .await;
                    if released.is_ok() {
                        release_guard.disarm();
                    }
                    moved?;
                    released?;
                }
                Ok(
                    json!({"ok": true, "x": cursor.x, "y": cursor.y, "console_idx": req.console_idx}),
                )
            }
            Action::Scroll(req) => {
                let vertical_steps = req.dy.unwrap_or(0);
                let horizontal_steps = req.dx.unwrap_or(0);
                let max_scroll = MAX_HUMAN_SCROLL_TICKS as u32;
                if vertical_steps.unsigned_abs() > max_scroll
                    || horizontal_steps.unsigned_abs() > max_scroll
                {
                    return Err(ApiError::bad_request(format!(
                        "scroll dx/dy must be between -{max_scroll} and {max_scroll}"
                    )));
                }
                let humanize = self.should_humanize(req.humanize);
                if req.x.is_some() || req.y.is_some() {
                    let x = req.x.unwrap_or(cursor.x as u32);
                    let y = req.y.unwrap_or(cursor.y as u32);
                    let dist = (f64::from(x) - cursor.x).hypot(f64::from(y) - cursor.y);
                    if humanize && dist > 3.0 {
                        self.move_human(cursor, hub, req.console_idx, x, y).await?;
                    } else {
                        self.move_smooth(cursor, hub, req.console_idx, x, y, 1, 0)
                            .await?;
                    }
                }
                if humanize && (vertical_steps != 0 || horizontal_steps != 0) {
                    let ticks = self
                        .with_rng(|rng| plan_human_scroll(horizontal_steps, vertical_steps, rng));
                    for (sx, sy, delay_ms) in ticks {
                        self.send(InputEvent::PointerAxis {
                            console_idx: req.console_idx,
                            vertical_steps: sy,
                            horizontal_steps: sx,
                        })
                        .await?;
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                    }
                } else {
                    self.send(InputEvent::PointerAxis {
                        console_idx: req.console_idx,
                        vertical_steps,
                        horizontal_steps,
                    })
                    .await?;
                }
                Ok(json!({"ok": true, "console_idx": req.console_idx}))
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
                    console_idx: req.console_idx,
                    dx: req.dx,
                    dy: req.dy,
                })
                .await?;
                if let Some(button) = button {
                    self.send(InputEvent::PointerButton {
                        console_idx: req.console_idx,
                        linux_button: button,
                        pressed: req.pressed.unwrap_or(true),
                    })
                    .await?;
                }
                Ok(json!({"ok": true, "console_idx": req.console_idx}))
            }
            Action::Key(req) => {
                let code = parse_key_code(&req.key)?;
                let action = req.action.to_ascii_lowercase();
                if let Some(h) = req.hold_ms
                    && h > 5000
                {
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
                        let humanize = self.should_humanize(req.humanize);
                        let modifiers = req
                            .modifiers
                            .iter()
                            .map(|name| parse_modifier(name))
                            .collect::<Result<Vec<_>, _>>()?;
                        let mut release_guard = InputReleaseGuard::new(&self.tx);
                        for &modifier in &modifiers {
                            self.send(InputEvent::Key {
                                evdev_code: modifier,
                                pressed: true,
                            })
                            .await?;
                            if humanize {
                                let lead = self.with_rng(HumanRng::modifier_press_lead_ms);
                                tokio::time::sleep(Duration::from_millis(lead)).await;
                            }
                        }
                        self.send(InputEvent::Key {
                            evdev_code: code,
                            pressed: true,
                        })
                        .await?;
                        let hold_ms = if humanize {
                            req.hold_ms
                                .unwrap_or_else(|| self.with_rng(HumanRng::key_tap_hold_ms))
                        } else {
                            req.hold_ms.unwrap_or_else(default_key_hold)
                        };
                        if hold_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                        }
                        self.send(InputEvent::Key {
                            evdev_code: code,
                            pressed: false,
                        })
                        .await?;
                        for &modifier in modifiers.iter().rev() {
                            if humanize {
                                let trail = self.with_rng(HumanRng::modifier_release_trail_ms);
                                tokio::time::sleep(Duration::from_millis(trail)).await;
                            }
                            self.send(InputEvent::Key {
                                evdev_code: modifier,
                                pressed: false,
                            })
                            .await?;
                        }
                        release_guard.disarm();
                    }
                    _ => return Err(ApiError::bad_request("action must be tap, down, or up")),
                }
                Ok(json!({"ok": true, "evdev_code": code}))
            }
            Action::Type(req) => {
                if req.text.len() > MAX_TYPE_BYTES {
                    return Err(ApiError::bad_request("text must be at most 4096 bytes"));
                }
                let humanize = self.should_humanize(req.humanize);
                let paste_fallback = match req
                    .paste_fallback
                    .as_deref()
                    .unwrap_or("never")
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "never" => 0u8,
                    "auto" => 1u8,
                    "always" => 2u8,
                    _ => {
                        return Err(ApiError::bad_request(
                            "paste_fallback must be auto, never, or always",
                        ));
                    }
                };
                let non_ascii = !req.text.is_ascii();
                let want_fallback_paste = paste_fallback == 2 || (paste_fallback == 1 && non_ascii);
                let should_paste = (req.paste && hub.has_clipboard()) || want_fallback_paste;
                if should_paste {
                    let mod_code = match req
                        .paste_shortcut
                        .as_deref()
                        .unwrap_or("ctrl")
                        .to_ascii_lowercase()
                        .as_str()
                    {
                        "meta" | "cmd" | "super" => 125u32, // KEY_LEFTMETA
                        "ctrl" | "control" => 29u32,        // KEY_LEFTCTRL
                        _ => {
                            return Err(ApiError::bad_request(
                                "paste_shortcut must be ctrl or meta",
                            ));
                        }
                    };
                    if want_fallback_paste && !hub.has_clipboard() {
                        return Err(ApiError::unavailable(if paste_fallback == 2 {
                            "paste_fallback=always requires a connected guest clipboard bridge"
                        } else {
                            "text contains non-ASCII characters and guest clipboard bridge is not connected"
                        }));
                    }
                    let (paste_body, trailing_returns) = if want_fallback_paste {
                        let body = req.text.trim_end_matches('\n');
                        (body, req.text.len() - body.len())
                    } else {
                        (req.text.as_str(), 0)
                    };
                    let clipboard_ok = if paste_body.is_empty() {
                        Ok(())
                    } else {
                        hub.send_clipboard(ClipboardEvent::Grab {
                            selection: CLIPBOARD_SELECTION_CLIPBOARD,
                            text: paste_body.to_string(),
                        })
                        .await
                        .map(|_| ())
                    };
                    if want_fallback_paste && let Err(err) = clipboard_ok.as_ref() {
                        return Err(ApiError::unavailable(err.clone()));
                    }
                    if clipboard_ok.is_ok() {
                        let mut release_guard = InputReleaseGuard::new(&self.tx);
                        if !paste_body.is_empty() {
                            let settle_ms = if humanize {
                                self.with_rng(HumanRng::paste_settle_ms)
                            } else {
                                25
                            };
                            tokio::time::sleep(Duration::from_millis(settle_ms)).await;
                            self.send(InputEvent::Key {
                                evdev_code: mod_code,
                                pressed: true,
                            })
                            .await?;
                            if humanize {
                                let lead = self.with_rng(HumanRng::modifier_press_lead_ms);
                                tokio::time::sleep(Duration::from_millis(lead)).await;
                            }
                            self.send(InputEvent::Key {
                                evdev_code: 47, // KEY_V
                                pressed: true,
                            })
                            .await?;
                            let hold_ms = if humanize {
                                self.with_rng(HumanRng::paste_hold_ms)
                            } else {
                                15
                            };
                            tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                            self.send(InputEvent::Key {
                                evdev_code: 47,
                                pressed: false,
                            })
                            .await?;
                            if humanize {
                                let trail = self.with_rng(HumanRng::modifier_release_trail_ms);
                                tokio::time::sleep(Duration::from_millis(trail)).await;
                            }
                            self.send(InputEvent::Key {
                                evdev_code: mod_code,
                                pressed: false,
                            })
                            .await?;
                        }
                        for idx in 0..trailing_returns {
                            if !paste_body.is_empty() || idx > 0 {
                                let gap_ms = if humanize {
                                    self.with_rng(|rng| rng.type_inter_key_ms(false))
                                } else {
                                    15
                                };
                                tokio::time::sleep(Duration::from_millis(gap_ms)).await;
                            }
                            self.send(InputEvent::Key {
                                evdev_code: 28, // KEY_ENTER
                                pressed: true,
                            })
                            .await?;
                            let hold_ms = if humanize {
                                self.with_rng(HumanRng::type_key_dwell_ms)
                            } else {
                                default_key_hold()
                            };
                            if hold_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(hold_ms)).await;
                            }
                            self.send(InputEvent::Key {
                                evdev_code: 28, // KEY_ENTER
                                pressed: false,
                            })
                            .await?;
                        }
                        release_guard.disarm();
                        let mut resp = json!({
                            "ok": true,
                            "chars": req.text.chars().count(),
                            "method": "clipboard_paste",
                        });
                        if trailing_returns > 0
                            && let Value::Object(ref mut map) = resp
                        {
                            map.insert("trailing_returns".to_string(), json!(trailing_returns));
                        }
                        return Ok(resp);
                    }
                }
                if humanize && req.text.chars().count() > MAX_HUMAN_TYPE_CHARS {
                    return Err(ApiError::bad_request(format!(
                        "humanized non-paste typing supports at most {MAX_HUMAN_TYPE_CHARS} characters (use paste=true or humanize=false for longer text)"
                    )));
                }
                let keys = ascii_type_plan(&req.text)?;
                let delay = Duration::from_millis(req.key_delay_ms.min(MAX_TYPE_KEY_PACING_MS));
                let hold =
                    Duration::from_millis(resolve_type_key_hold_ms(req.hold_ms, req.key_delay_ms));
                for (index, (code, shift, ch)) in keys.iter().copied().enumerate() {
                    let mut release_guard = InputReleaseGuard::new(&self.tx);
                    if shift {
                        self.send(InputEvent::Key {
                            evdev_code: 42,
                            pressed: true,
                        })
                        .await?;
                        if humanize {
                            let lead = self.with_rng(HumanRng::type_shift_lead_ms);
                            tokio::time::sleep(Duration::from_millis(lead)).await;
                        }
                    }
                    self.send(InputEvent::Key {
                        evdev_code: code,
                        pressed: true,
                    })
                    .await?;
                    if humanize {
                        let dwell = self.with_rng(HumanRng::type_key_dwell_ms);
                        tokio::time::sleep(Duration::from_millis(dwell)).await;
                    } else if hold > Duration::ZERO {
                        tokio::time::sleep(hold).await;
                    }
                    self.send(InputEvent::Key {
                        evdev_code: code,
                        pressed: false,
                    })
                    .await?;
                    if shift {
                        if humanize {
                            let trail = self.with_rng(HumanRng::type_shift_trail_ms);
                            tokio::time::sleep(Duration::from_millis(trail)).await;
                        }
                        self.send(InputEvent::Key {
                            evdev_code: 42,
                            pressed: false,
                        })
                        .await?;
                    }
                    release_guard.disarm();
                    if index + 1 < keys.len() {
                        if humanize {
                            let pause = is_typing_pause_char(ch);
                            let inter = self.with_rng(|rng| rng.type_inter_key_ms(pause));
                            tokio::time::sleep(Duration::from_millis(inter)).await;
                        } else if delay > Duration::ZERO {
                            tokio::time::sleep(delay).await;
                        }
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
        "mute" => 113,
        "volumedown" | "voldown" => 114,
        "volumeup" | "volup" => 115,
        "pause" => 119,
        "power" | "lock" => 116,
        "menu" | "compose" => 127,
        "android_menu" | "app_menu" => 139,
        "sleep" => 142,
        "wakeup" | "wake" => 143,
        "back" | "android_back" => 158,
        "play_pause" | "playpause" => 164,
        "homepage" | "android_home" => 172,
        "app_switcher" | "recents" => 580,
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

fn ascii_type_plan(text: &str) -> Result<Vec<(u32, bool, char)>, ApiError> {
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
        out.push((parse_key_code(&name)?, shift, ch as char));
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
    pub allow_remote: bool,
    pub backend: Backend,
    pub default_input_transport: &'static str,
    pub display_width: u32,
    pub display_height: u32,
    /// Optional upload directory (fail-closed `None` unless `ENABLE_FILE_TRANSFERS` permits upload).
    pub upload_dir: Option<PathBuf>,
    /// Optional OCR model directory (`AUTOMATION_OCR_MODEL_DIR`).
    pub ocr_model_dir: Option<PathBuf>,
    /// Opt-in native QEMU D-Bus serial console & zero-install shell plane
    /// (`AUTOMATION_ENABLE_SERIAL`, fail-closed without non-empty `token`).
    pub enable_serial: bool,
    /// Opt-in `:8080` UI tools proxy (`ENABLE_UI_TOOLS`).
    pub enable_ui_tools: bool,
    /// Jailed file-transfer direction (`ENABLE_FILE_TRANSFERS`).
    pub file_transfers: FileTransferMode,
    /// Jailed file-transfer root directory (`FILE_TRANSFER_DIR`).
    pub file_transfer_dir: PathBuf,
    /// Optional explicit allowlist of directories permitted for QMP media insertion (`MEDIA_DIR`).
    pub media_dirs: Vec<PathBuf>,
    /// Optional QEMU QMP Unix socket (`QMP_SOCKET`) enabling `/api/v1/vm/*` control & events.
    pub qmp_socket: Option<PathBuf>,
    /// Optional QEMU Guest Agent Unix socket (`QGA_SOCKET`) for post-resume clock sync.
    pub qga_socket: Option<PathBuf>,
    /// Opt-in Tier 1 QEMU VM Checkpoints (`CHECKPOINTS_ENABLED`).
    pub checkpoints_enabled: bool,
    /// Default input style (`AUTOMATION_INPUT_STYLE=deterministic|human`).
    pub input_style: InputStyle,
}

impl AutomationServerConfig {
    pub fn from_config(config: &Config) -> Self {
        Self {
            socket: config.automation_socket.clone(),
            listen: config.automation_listen.clone(),
            token: config.automation_token.clone(),
            allow_remote: config.automation_allow_remote,
            backend: config.backend,
            default_input_transport: match config.backend {
                Backend::DBus => "qemu-dbus",
                Backend::Rdp | Backend::X11 => "x11-xtest",
            },
            display_width: config.display_width,
            display_height: config.display_height,
            upload_dir: config.vdagent_file_xfer_dir.as_ref().map(PathBuf::from),
            ocr_model_dir: config.automation_ocr_model_dir.clone(),
            enable_serial: config.automation_enable_serial,
            enable_ui_tools: config.enable_ui_tools,
            file_transfers: config.file_transfers,
            file_transfer_dir: PathBuf::from(&config.file_transfer_dir),
            media_dirs: config.media_dirs.clone(),
            qmp_socket: (!config.qmp_socket.is_empty()).then(|| PathBuf::from(&config.qmp_socket)),
            qga_socket: config.qga_socket.clone(),
            checkpoints_enabled: config.checkpoints_enabled,
            input_style: config.automation_input_style,
        }
    }
}

const SCREENSHOT_CACHE_SLOTS: usize = 2;
const SCREENSHOT_CACHE_MAX_ENTRY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScreenshotCacheKey {
    frame_seq: u64,
    crop: (u32, u32, u32, u32),
    scale: u32,
    max_width: Option<u32>,
    is_jpeg: bool,
    quality: u8,
}

struct ServerState {
    config: AutomationServerConfig,
    hub: Arc<FrameSnapshotHub>,
    input: InputController,
    usb_input: Option<Arc<UsbRedirInput>>,
    serial: Option<Arc<SerialConsoleManager>>,
    transfers: Arc<TransferManager>,
    checkpoints: Option<Arc<CheckpointManager>>,
    shared_qmp: Arc<SharedQmp>,
    external_qmp_owner: bool,
    perception: Arc<Mutex<PerceptionEngine>>,
    templates: Arc<Mutex<TemplateRegistry>>,
    plans: PlanEngine,
    conn_semaphore: Arc<Semaphore>,
    cpu_semaphore: Arc<Semaphore>,
    console_locks: std::sync::Mutex<HashMap<u32, Arc<Mutex<()>>>>,
    screenshot_cache: std::sync::Mutex<VecDeque<(ScreenshotCacheKey, Arc<[u8]>)>>,
}

impl ServerState {
    #[cfg(test)]
    fn new(
        config: AutomationServerConfig,
        hub: Arc<FrameSnapshotHub>,
        input_tx: mpsc::Sender<InputEvent>,
        usb_input: Option<Arc<UsbRedirInput>>,
        serial: Option<Arc<SerialConsoleManager>>,
    ) -> Self {
        Self::new_full(config, hub, input_tx, usb_input, serial, None, None)
    }

    #[cfg(test)]
    fn new_full(
        config: AutomationServerConfig,
        hub: Arc<FrameSnapshotHub>,
        input_tx: mpsc::Sender<InputEvent>,
        usb_input: Option<Arc<UsbRedirInput>>,
        serial: Option<Arc<SerialConsoleManager>>,
        transfers: Option<Arc<TransferManager>>,
        checkpoints: Option<Arc<CheckpointManager>>,
    ) -> Self {
        Self::new_with_qmp(
            config,
            hub,
            input_tx,
            usb_input,
            serial,
            transfers,
            checkpoints,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_qmp(
        config: AutomationServerConfig,
        hub: Arc<FrameSnapshotHub>,
        input_tx: mpsc::Sender<InputEvent>,
        usb_input: Option<Arc<UsbRedirInput>>,
        serial: Option<Arc<SerialConsoleManager>>,
        transfers: Option<Arc<TransferManager>>,
        checkpoints: Option<Arc<CheckpointManager>>,
        shared_qmp: Option<Arc<SharedQmp>>,
    ) -> Self {
        let external_qmp_owner = shared_qmp.is_some();
        let shared_qmp = shared_qmp.unwrap_or_default();
        let transfers = transfers.unwrap_or_else(|| {
            Arc::new(TransferManager::new(
                JailedFiles::new(config.file_transfer_dir.clone(), config.file_transfers),
                TransferConfig::default(),
            ))
        });
        #[cfg(feature = "automation-ocr")]
        let ocr_backend: Option<Arc<dyn crate::automation_perception::OcrBackend>> =
            config.ocr_model_dir.as_ref().map(|dir| {
                Arc::new(crate::automation_perception::ocrs_backend::OcrsBackend::new(dir.clone()))
                    as Arc<dyn crate::automation_perception::OcrBackend>
            });
        #[cfg(not(feature = "automation-ocr"))]
        let ocr_backend = None;

        let display_width = config.display_width;
        let display_height = config.display_height;
        let default_style = config.input_style;
        Self {
            config,
            hub,
            input: InputController {
                tx: input_tx,
                cursor: Mutex::new(CursorState { x: 0.0, y: 0.0 }),
                fallback_width: display_width,
                fallback_height: display_height,
                default_style,
                rng: std::sync::Mutex::new(HumanRng::from_os()),
            },
            usb_input,
            serial,
            transfers,
            checkpoints,
            shared_qmp,
            external_qmp_owner,
            perception: Arc::new(Mutex::new(PerceptionEngine::new(ocr_backend))),
            templates: Arc::new(Mutex::new(TemplateRegistry::new())),
            plans: PlanEngine::new(),
            conn_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
            cpu_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_CPU_JOBS)),
            console_locks: std::sync::Mutex::new(HashMap::new()),
            screenshot_cache: std::sync::Mutex::new(VecDeque::with_capacity(
                SCREENSHOT_CACHE_SLOTS,
            )),
        }
    }

    async fn acquire_qmp(&self) -> Result<Arc<QmpClient>, ApiError> {
        if let Some(live) = self.shared_qmp.get().await {
            return Ok(live);
        }
        let Some(qmp_path) = self.config.qmp_socket.as_deref() else {
            return Err(ApiError {
                status: 404,
                message: "VM control unavailable: QMP_SOCKET is not configured".to_string(),
            });
        };
        if self.external_qmp_owner {
            return Err(ApiError::unavailable("QMP socket is not attached"));
        }
        let client = QmpClient::connect(qmp_path)
            .await
            .map_err(|e| ApiError::unavailable(format!("QMP socket unavailable: {e}")))?;
        let arc = Arc::new(client);
        self.shared_qmp.set(Some(Arc::clone(&arc))).await;
        Ok(arc)
    }

    async fn probe_vm_status_best_effort(&self) -> Option<VmStatus> {
        if self.config.qmp_socket.is_none() && self.shared_qmp.get().await.is_none() {
            return None;
        }
        tokio::time::timeout(VM_INFO_QMP_TIMEOUT, async {
            let qmp = self.acquire_qmp().await.ok()?;
            qmp.query_status().await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    fn lookup_screenshot_cache(&self, key: ScreenshotCacheKey) -> Option<Arc<[u8]>> {
        let mut cache = self
            .screenshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let pos = cache.iter().position(|(k, _)| *k == key)?;
        if pos + 1 < cache.len()
            && let Some(entry) = cache.remove(pos)
        {
            let bytes = Arc::clone(&entry.1);
            cache.push_back(entry);
            return Some(bytes);
        }
        cache.get(pos).map(|(_, v)| Arc::clone(v))
    }

    fn store_screenshot_cache(&self, key: ScreenshotCacheKey, body: Arc<[u8]>) {
        if body.len() > SCREENSHOT_CACHE_MAX_ENTRY_BYTES {
            return;
        }
        let mut cache = self
            .screenshot_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
            cache.remove(pos);
        }
        while cache.len() >= SCREENSHOT_CACHE_SLOTS {
            cache.pop_front();
        }
        cache.push_back((key, body));
    }

    fn console_lock(&self, console_idx: u32) -> Result<Arc<Mutex<()>>, ApiError> {
        if console_idx as usize >= crate::types::MAX_CONSOLES {
            return Err(ApiError::bad_request(format!(
                "console_idx {console_idx} exceeds maximum consoles"
            )));
        }
        let mut map = self.console_locks.lock().unwrap_or_else(|e| e.into_inner());
        Ok(Arc::clone(
            map.entry(console_idx)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }

    async fn run_cpu_job<T, F>(&self, f: F) -> Result<T, ApiError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let permit = Arc::clone(&self.cpu_semaphore)
            .acquire_owned()
            .await
            .map_err(|_| ApiError::unavailable("automation CPU worker pool closed"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        })
        .await
        .map_err(|e| ApiError {
            status: 500,
            message: format!("automation worker task failed: {e}"),
        })
    }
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
            .field("upload_dir", &self.upload_dir)
            .field("ocr_model_dir", &self.ocr_model_dir)
            .field("enable_serial", &self.enable_serial)
            .field("qmp_socket", &self.qmp_socket)
            .field("qga_socket", &self.qga_socket)
            .field("media_dirs", &self.media_dirs)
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
    run_server_with_serial(config, hub, input_tx, usb_input, None, shutdown).await
}

/// Runs all configured listeners with an optional opt-in [`SerialConsoleManager`].
pub async fn run_server_with_serial(
    config: AutomationServerConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    usb_input: Option<Arc<UsbRedirInput>>,
    serial: Option<Arc<SerialConsoleManager>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_server_full(
        config, hub, input_tx, usb_input, serial, None, None, shutdown,
    )
    .await
}

/// Runs all configured listeners with shared [`TransferManager`] and optional
/// [`SerialConsoleManager`] & [`CheckpointManager`].
#[allow(clippy::too_many_arguments)]
pub async fn run_server_full(
    config: AutomationServerConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    usb_input: Option<Arc<UsbRedirInput>>,
    serial: Option<Arc<SerialConsoleManager>>,
    transfers: Option<Arc<TransferManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_server_with_qmp(
        config,
        hub,
        input_tx,
        usb_input,
        serial,
        transfers,
        checkpoints,
        None,
        shutdown,
    )
    .await
}

/// Runs all configured listeners with shared [`TransferManager`], optional
/// [`SerialConsoleManager`], [`CheckpointManager`], and live [`SharedQmp`] handle.
#[allow(clippy::too_many_arguments)]
pub async fn run_server_with_qmp(
    config: AutomationServerConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    usb_input: Option<Arc<UsbRedirInput>>,
    serial: Option<Arc<SerialConsoleManager>>,
    transfers: Option<Arc<TransferManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    shared_qmp: Option<Arc<SharedQmp>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    if config.socket.is_none() && config.listen.is_none() {
        return Ok(());
    }
    if config.listen.is_some() && config.token.as_deref().is_none_or(|token| token.is_empty()) {
        return Err("automation TCP requires a non-empty bearer token".to_string());
    }
    if config.enable_serial && config.token.as_deref().is_none_or(|token| token.is_empty()) {
        return Err(
            "AUTOMATION_ENABLE_SERIAL=true requires a non-empty AUTOMATION_TOKEN".to_string(),
        );
    }
    if config.checkpoints_enabled && config.token.as_deref().is_none_or(|token| token.is_empty()) {
        return Err("CHECKPOINTS_ENABLED=true requires a non-empty AUTOMATION_TOKEN".to_string());
    }
    let state = Arc::new(ServerState::new_with_qmp(
        config,
        hub,
        input_tx,
        usb_input,
        serial,
        transfers,
        checkpoints,
        shared_qmp,
    ));

    // When `QMP_SOCKET` is configured and no external supervisor (such as
    // `dbus/display.rs`) owns `SharedQmp`, maintain a single lightweight
    // background QMP connection so async events broadcast immediately to
    // `/api/v1/stream` clients and `/api/v1/vm/*` commands reuse one socket.
    let qmp_supervisor = if !state.external_qmp_owner
        && let Some(qmp_path) = state.config.qmp_socket.clone()
    {
        let sq = Arc::clone(&state.shared_qmp);
        let sd = shutdown.clone();
        Some(tokio::spawn(async move {
            run_qmp_event_supervisor(qmp_path, sq, sd).await;
        }))
    } else {
        None
    };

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
    let res = tokio::try_join!(unix, tcp).map(|_| ());
    if let Some(handle) = qmp_supervisor {
        handle.abort();
    }
    res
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
                    let Ok(permit) = Arc::clone(&state.conn_semaphore).try_acquire_owned() else {
                        warn!(target: "automation", limit = MAX_CONCURRENT_CONNECTIONS, "automation Unix connection cap reached; rejecting client");
                        drop(stream);
                        continue;
                    };
                    let state = Arc::clone(&state);
                    connections.spawn(async move {
                        let _permit = permit;
                        serve_connection(stream, Transport::Unix, state).await;
                    });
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
                    let Ok(permit) = Arc::clone(&state.conn_semaphore).try_acquire_owned() else {
                        warn!(target: "automation", %peer, limit = MAX_CONCURRENT_CONNECTIONS, "automation TCP connection cap reached; rejecting client");
                        drop(stream);
                        continue;
                    };
                    let _ = stream.set_nodelay(true);
                    let state = Arc::clone(&state);
                    connections.spawn(async move {
                        let _permit = permit;
                        serve_connection(stream, Transport::Tcp, state).await;
                    });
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
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut read_buf = Vec::with_capacity(4096);
    let required_token =
        (transport == Transport::Tcp).then(|| state.config.token.as_deref().unwrap_or(""));
    let enforce_loopback_host = transport == Transport::Tcp && !state.config.allow_remote;
    for req_count in 0..MAX_REQUESTS_PER_CONN {
        let idle_timeout = if req_count == 0 {
            REQUEST_TIMEOUT
        } else {
            KEEP_ALIVE_IDLE_TIMEOUT
        };
        let (response, keep_alive) = match read_request(
            &mut stream,
            &mut read_buf,
            idle_timeout,
            required_token,
            enforce_loopback_host,
        )
        .await
        {
            Ok(Some(ReadOutcome::Buffered(request))) => {
                let want_ka = request.keep_alive && (req_count + 1) < MAX_REQUESTS_PER_CONN;
                (
                    route_request_with_transport(request, transport, &state).await,
                    want_ka,
                )
            }
            Ok(Some(ReadOutcome::Streaming(sreq))) => {
                let _ =
                    handle_streaming_files_request(&mut stream, &mut read_buf, sreq, &state).await;
                let _ = stream.shutdown().await;
                return;
            }
            Ok(Some(ReadOutcome::WebSocket(sreq))) => {
                let _ = stream::handle_ws_stream(stream, &mut read_buf, sreq, state).await;
                return;
            }
            Ok(None) => {
                // Clean EOF between keep-alive requests or idle timeout.
                let _ = stream.shutdown().await;
                return;
            }
            Err(err) => (json_error(err.status, err.message), false),
        };
        if let Err(err) = write_response(&mut stream, response, keep_alive).await {
            debug!(target: "automation", err = %err, "automation response write failed");
            return;
        }
        if !keep_alive {
            let _ = stream.shutdown().await;
            return;
        }
    }
    let _ = stream.shutdown().await;
}

#[derive(Debug)]
struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
    keep_alive: bool,
}

impl Request {
    fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T, ApiError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| ApiError::bad_request(format!("invalid JSON request body: {e}")))
    }
}

#[derive(Debug)]
enum ReadOutcome {
    Buffered(Request),
    Streaming(StreamingRequest),
    WebSocket(StreamingRequest),
}

#[derive(Debug)]
struct StreamingRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    content_length: Option<u64>,
}

fn is_streaming_files_route(method: &str, path: &str) -> bool {
    (matches!(method, "PUT" | "POST") && path == "/api/v1/files/upload")
        || (method == "PATCH" && path.starts_with("/api/v1/files/uploads/"))
        || (matches!(method, "GET" | "HEAD") && path == "/api/v1/files/download")
}

async fn read_request<S>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    idle_timeout: Duration,
    required_token: Option<&str>,
    enforce_loopback_host: bool,
) -> Result<Option<ReadOutcome>, ApiError>
where
    S: AsyncRead + Unpin,
{
    if buffer.is_empty() {
        let mut chunk = [0u8; 2048];
        match tokio::time::timeout(idle_timeout, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => return Ok(None),
            Ok(Ok(n)) => buffer.extend_from_slice(&chunk[..n]),
            Ok(Err(e)) => return Err(ApiError::bad_request(format!("request read failed: {e}"))),
            Err(_) => return Ok(None),
        }
    }
    tokio::time::timeout(
        REQUEST_TIMEOUT,
        read_request_inner(stream, buffer, required_token, enforce_loopback_host),
    )
    .await
    .map_err(|_| ApiError::bad_request("request read timed out"))?
    .map(Some)
}

fn is_loopback_host_header(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let host = if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((ipv6, tail)) = rest.split_once(']') else {
            return false;
        };
        if !tail.is_empty()
            && !tail
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return false;
        }
        ipv6
    } else if let Some((h, port)) = trimmed.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        h
    } else {
        trimmed
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn is_loopback_origin_header(raw: &str) -> bool {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    is_loopback_host_header(authority)
}

async fn read_request_inner<S>(
    stream: &mut S,
    buffer: &mut Vec<u8>,
    required_token: Option<&str>,
    enforce_loopback_host: bool,
) -> Result<ReadOutcome, ApiError>
where
    S: AsyncRead + Unpin,
{
    let header_end = loop {
        if let Some(pos) = find_subslice(buffer, b"\r\n\r\n") {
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
    let mut header_count = 0usize;
    for line in lines {
        header_count += 1;
        if header_count > MAX_HEADERS {
            return Err(ApiError::bad_request("too many HTTP headers"));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| ApiError::bad_request("malformed HTTP header"))?;
        if name.is_empty() || name.bytes().any(|b| b <= 0x20 || b >= 0x7F) {
            return Err(ApiError::bad_request("invalid HTTP header name"));
        }
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "content-length" | "host" | "authorization" | "origin"
        ) && headers.contains_key(&lower)
        {
            return Err(ApiError::bad_request(format!("duplicate {lower} header")));
        }
        headers.insert(lower, value.trim().to_string());
    }
    if headers.contains_key("transfer-encoding") {
        return Err(ApiError::bad_request("Transfer-Encoding is not supported"));
    }
    if enforce_loopback_host {
        if let Some(host) = headers.get("host")
            && !is_loopback_host_header(host)
        {
            return Err(ApiError {
                status: 403,
                message: "non-loopback Host header rejected".to_string(),
            });
        }
        if let Some(origin) = headers.get("origin")
            && !is_loopback_origin_header(origin)
        {
            return Err(ApiError {
                status: 403,
                message: "cross-origin Origin header rejected".to_string(),
            });
        }
    }
    // Verify Bearer auth right after headers, before buffering up to 8 MiB of body.
    if let Some(token) = required_token
        && !authorized_headers(&headers, Some(token))
    {
        return Err(ApiError {
            status: 401,
            message: "missing or invalid Authorization: Bearer token".to_string(),
        });
    }
    let (path, query) = parse_target(target)?;
    // Full-duplex WebSocket upgrade for `GET /api/v1/stream` (authenticated above
    // identically to every other `/api/v1/*` endpoint).
    if stream::is_ws_stream_route(method, &path) {
        let method = method.to_string();
        buffer.drain(..header_end);
        return Ok(ReadOutcome::WebSocket(StreamingRequest {
            method,
            path,
            query,
            headers,
            content_length: None,
        }));
    }
    // Zero-OOM streaming bypass for `/api/v1/files/{upload,uploads/*,download}`:
    // never cap at `MAX_UPLOAD_BODY_BYTES` or buffer the file in `Vec<u8>`.
    if is_streaming_files_route(method, &path) {
        let content_length = match headers.get("content-length") {
            Some(raw) => {
                if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(ApiError::bad_request("invalid Content-Length"));
                }
                Some(
                    raw.parse::<u64>()
                        .map_err(|_| ApiError::bad_request("invalid Content-Length"))?,
                )
            }
            None => None,
        };
        let method = method.to_string();
        buffer.drain(..header_end);
        return Ok(ReadOutcome::Streaming(StreamingRequest {
            method,
            path,
            query,
            headers,
            content_length,
        }));
    }
    let max_body = if matches!(path.as_str(), "/api/v1/upload" | "/api/v1/clipboard") {
        MAX_UPLOAD_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    };
    let content_length = match headers.get("content-length") {
        Some(raw) => {
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Err(ApiError::bad_request("invalid Content-Length"));
            }
            raw.parse::<usize>()
                .map_err(|_| ApiError::bad_request("invalid Content-Length"))?
        }
        None => 0,
    };
    if content_length > max_body {
        return Err(payload_too_large(format!(
            "request body exceeds {} bytes",
            max_body
        )));
    }
    let conn_hdr = headers
        .get("connection")
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_default();
    let keep_alive = match version {
        "HTTP/1.1" => !conn_hdr.split(',').any(|t| t.trim() == "close"),
        "HTTP/1.0" => conn_hdr.split(',').any(|t| t.trim() == "keep-alive"),
        _ => false,
    };

    let method = method.to_string();
    buffer.drain(..header_end);
    let mut body_chunk = [0u8; 16384];
    while buffer.len() < content_length {
        let remaining = content_length - buffer.len();
        let cap = remaining.min(body_chunk.len());
        let n = stream
            .read(&mut body_chunk[..cap])
            .await
            .map_err(|e| ApiError::bad_request(format!("request body read failed: {e}")))?;
        if n == 0 {
            return Err(ApiError::bad_request(
                "connection closed during request body",
            ));
        }
        buffer.extend_from_slice(&body_chunk[..n]);
    }
    let body: Vec<u8> = buffer.drain(..content_length).collect();
    Ok(ReadOutcome::Buffered(Request {
        method,
        path,
        query,
        headers,
        body,
        keep_alive,
    }))
}

async fn handle_streaming_files_request<S>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
    req: StreamingRequest,
    state: &Arc<ServerState>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if let Some(tok) = state.config.token.as_deref().filter(|t| !t.is_empty())
        && !authorized_headers(&req.headers, Some(tok))
    {
        return write_response(
            stream,
            json_error(401, "missing or invalid Authorization: Bearer token"),
            false,
        )
        .await;
    }
    let mgr = &state.transfers;
    let map_err = |e: FilesError| {
        let mut resp = json_error(e.status(), e.message());
        if let Some(off) = e.expected_offset() {
            resp.extra_headers
                .push(("X-Upload-Offset".to_string(), off.to_string()));
        }
        if let FilesError::RangeNotSatisfiable { total_size } = e {
            resp.extra_headers
                .push(("Content-Range".to_string(), format!("bytes */{total_size}")));
        }
        resp
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("PUT" | "POST", "/api/v1/files/upload") => {
            let Some(len) = req.content_length else {
                return write_response(
                    stream,
                    json_error(400, "Content-Length header is required"),
                    false,
                )
                .await;
            };
            let rel_dir = req.query.get("path").map(String::as_str).unwrap_or("");
            let filename = req
                .headers
                .get("x-filename")
                .map(String::as_str)
                .or_else(|| req.query.get("filename").map(String::as_str))
                .unwrap_or("");
            let default_overwrite = req.method != "PUT";
            let overwrite = req
                .query
                .get("overwrite")
                .map(|v| matches!(v.as_str(), "true" | "1" | "yes"))
                .unwrap_or(default_overwrite);
            let init = std::mem::take(leftover);
            let resp = match mgr
                .stream_direct_upload(rel_dir, filename, len, overwrite, &init, stream)
                .await
            {
                Ok(r) => json_response(200, serde_json::to_value(r).unwrap_or_else(|_| json!({}))),
                Err(e) => map_err(e),
            };
            write_response(stream, resp, false).await
        }
        ("PATCH", p) if p.starts_with("/api/v1/files/uploads/") => {
            let id = p.trim_start_matches("/api/v1/files/uploads/");
            let Some(off) = req
                .headers
                .get("x-upload-offset")
                .and_then(|v| v.parse::<u64>().ok())
            else {
                return write_response(
                    stream,
                    json_error(400, "missing or invalid X-Upload-Offset header"),
                    false,
                )
                .await;
            };
            let Some(len) = req.content_length else {
                return write_response(
                    stream,
                    json_error(400, "missing or invalid Content-Length header"),
                    false,
                )
                .await;
            };
            let init = std::mem::take(leftover);
            let resp = match mgr.write_chunk(id, off, len, &init, stream).await {
                Ok(new_off) => HttpResponse {
                    status: 204,
                    content_type: "application/octet-stream",
                    body: ResponseBody::Owned(Vec::new()),
                    extra_headers: vec![("X-Upload-Offset".to_string(), new_off.to_string())],
                },
                Err(e) => map_err(e),
            };
            write_response(stream, resp, false).await
        }
        ("GET" | "HEAD", "/api/v1/files/download") => {
            let rel = req.query.get("path").map(String::as_str).unwrap_or("");
            match mgr.resolve_download_info(rel) {
                Ok(target) => {
                    stream_file_download_response(
                        stream,
                        &target,
                        &req.headers,
                        req.method == "HEAD",
                    )
                    .await
                }
                Err(e) => write_response(stream, map_err(e), false).await,
            }
        }
        _ => write_response(stream, json_error(405, "method not allowed"), false).await,
    }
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

fn authorized_headers(headers: &HashMap<String, String>, token: Option<&str>) -> bool {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return false;
    };
    let Some(actual) = headers.get("authorization") else {
        return false;
    };
    let expected = format!("Bearer {token}");
    constant_time_eq(actual.as_bytes(), expected.as_bytes())
}

#[derive(Debug)]
enum ResponseBody {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

impl ResponseBody {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Shared(v) => v.as_ref(),
        }
    }
}

impl std::ops::Deref for ResponseBody {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

#[derive(Debug)]
struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: ResponseBody,
    extra_headers: Vec<(String, String)>,
}

fn json_response(status: u16, value: Value) -> HttpResponse {
    HttpResponse {
        status,
        content_type: "application/json",
        body: ResponseBody::Owned(
            serde_json::to_vec(&value)
                .unwrap_or_else(|_| b"{\"error\":\"serialization\"}".to_vec()),
        ),
        extra_headers: Vec::new(),
    }
}

fn json_error(status: u16, message: impl Into<String>) -> HttpResponse {
    json_response(status, json!({"error": message.into()}))
}

fn api_error(err: ApiError) -> HttpResponse {
    if err.status == 409 && err.message.starts_with("frame_changed:") {
        return json_response(
            err.status,
            json!({"error": err.message, "code": "frame_changed"}),
        );
    }
    json_error(err.status, err.message)
}

async fn write_response<S>(
    stream: &mut S,
    response: HttpResponse,
    keep_alive: bool,
) -> io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    let reason = match response.status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    };
    let conn_line = if keep_alive {
        format!(
            "Connection: keep-alive\r\nKeep-Alive: timeout={}, max={MAX_REQUESTS_PER_CONN}\r\n",
            KEEP_ALIVE_IDLE_TIMEOUT.as_secs()
        )
    } else {
        "Connection: close\r\n".to_string()
    };
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{}",
        response.status,
        reason,
        response.content_type,
        response.body.len(),
        conn_line
    );
    for (name, value) in response.extra_headers {
        head.push_str(&name);
        head.push_str(": ");
        head.push_str(&value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let body = response.body.as_slice();
        if body.len() <= 256 * 1024 {
            let mut combined = head.into_bytes();
            combined.extend_from_slice(body);
            stream.write_all(&combined).await?;
        } else {
            stream.write_all(head.as_bytes()).await?;
            stream.write_all(body).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "response write timed out"))?
}

#[cfg(test)]
async fn route_request(request: Request, state: &Arc<ServerState>) -> HttpResponse {
    route_request_with_transport(request, Transport::Tcp, state).await
}

async fn route_request_with_transport(
    request: Request,
    transport: Transport,
    state: &Arc<ServerState>,
) -> HttpResponse {
    match route_inner(&request, transport, state).await {
        Ok(response) => response,
        Err(err) => api_error(err),
    }
}

async fn route_inner(
    request: &Request,
    transport: Transport,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let method = request.method.as_str();
    let path = request.path.as_str();
    // Canonical `/v1/serial/*` plus `/api/v1/serial/*` alias for consistency with existing routes.
    let serial_path = path.strip_prefix("/api").unwrap_or(path);
    if serial_path.starts_with("/v1/serial/") {
        return route_serial(request, state, transport, method, serial_path).await;
    }
    if path.starts_with("/api/v1/files/") {
        return route_files(request, state, method, path).await;
    }
    if path == "/api/v1/vm/checkpoints" || path.starts_with("/api/v1/vm/checkpoints/") {
        return route_checkpoints(request, state, transport, method, path).await;
    }
    if matches!(
        path,
        "/api/v1/vm/status"
            | "/api/v1/vm/pause"
            | "/api/v1/vm/resume"
            | "/api/v1/vm/power"
            | "/api/v1/vm/network/link"
            | "/api/v1/vm/media"
            | "/api/v1/vm/screendump"
    ) {
        return route_vm_control(request, state, method, path).await;
    }
    match (method, path) {
        ("GET", "/api/v1/health") => Ok(json_response(200, json!({"ok": true}))),
        ("GET", "/api/v1/capabilities") => {
            let serial_enabled = state.config.enable_serial && state.serial.is_some();
            let serial_attached = state.serial.as_ref().is_some_and(|s| s.status().attached);
            let checkpoints_enabled = state.checkpoints.as_ref().is_some_and(|c| c.is_enabled());
            let vm_control = state.config.qmp_socket.is_some();
            Ok(json_response(
                200,
                json!({
                    "serial_enabled": serial_enabled,
                    "serial_attached": serial_attached,
                    "serial_exec": serial_enabled,
                    "files_enabled": state.config.file_transfers.is_enabled(),
                    "files_mode": files_mode_name(state.config.file_transfers),
                    "files_streaming": true,
                    "files_chunk_bytes": state.transfers.config().chunk_bytes,
                    "ui_tools_enabled": state.config.enable_ui_tools,
                    "checkpoints_enabled": checkpoints_enabled,
                    "vm_control": vm_control,
                    "multitouch_enabled": state.hub.multitouch_max_slots() > 0,
                    "multitouch_max_slots": state.hub.multitouch_max_slots(),
                    "frame_guard": true,
                    "frame_hash": true,
                    "wait_settle": true,
                    "actions_batch": true,
                    "ws_stream": true,
                    "totp": true,
                    "paste_fallback": true,
                    "thumb_ring_capacity": frame_guard::THUMB_RING_CAPACITY,
                    "input_style": state.config.input_style.as_str(),
                    "supported_shells": ["sh", "bash", "posix", "powershell", "cmd"],
                    "limits": {
                        "serial_ring_bytes": SERIAL_RING_CAPACITY,
                        "serial_max_read_bytes": MAX_READ_BYTES,
                        "serial_max_write_bytes": MAX_WRITE_BYTES,
                        "serial_max_exec_timeout_ms": MAX_EXEC_TIMEOUT_MS,
                        "files_max_upload_bytes": MAX_FILES_UPLOAD_BYTES,
                        "files_chunk_bytes": state.transfers.config().chunk_bytes,
                    }
                }),
            ))
        }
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
            let frame_hash = stream::frame_hash_async(state).await?.map(|(_, h)| h);
            let changed_pct = (state.hub.last_changed_pct() * 1000.0).round() / 1000.0;
            let vm_status = state.probe_vm_status_best_effort().await;
            let mut info = json!({
                "width": width,
                "height": height,
                "backend": state.config.backend.as_str(),
                "input_transport": if ready { "usbredir-1000hz" } else { state.config.default_input_transport },
                "usbredir_ready": ready,
                "multitouch_max_slots": state.hub.multitouch_max_slots(),
                "frame_seq": state.hub.frame_seq(),
                "frame_age_ms": frame_age_ms,
                "frame_hash": frame_hash,
                "changed_pct": changed_pct,
                "version": VERSION,
            });
            if let (Some(vm), Value::Object(map)) = (vm_status, &mut info) {
                map.insert(
                    "vm_status".to_string(),
                    json!({
                        "status": vm.status,
                        "running": vm.running,
                        "singlestep": vm.singlestep,
                    }),
                );
            }
            Ok(json_response(200, info))
        }
        ("GET", "/api/v1/screenshot") => screenshot(request, state).await,
        ("GET", "/api/v1/clipboard") => {
            let snap = state.hub.clipboard_snapshot();
            Ok(json_response(
                200,
                json!({
                    "available": state.hub.has_clipboard(),
                    "text": snap.text,
                    "png_base64": snap.png.as_deref().map(base64_encode),
                    "seq": snap.seq,
                }),
            ))
        }
        ("POST", "/api/v1/clipboard") => {
            let req: ClipboardSetRequest = request.json()?;
            let ev = match (req.text, req.png_base64) {
                (Some(text), None) => ClipboardEvent::Grab {
                    selection: CLIPBOARD_SELECTION_CLIPBOARD,
                    text,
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
                        "provide exactly one of text or png_base64",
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
            Ok(json_response(200, json!({"ok": true, "seq": seq})))
        }
        ("POST", "/api/v1/upload") => handle_upload(request, state).await,
        ("POST", "/api/v1/wait-stable") => {
            let req: WaitStableRequest = if request.body.is_empty() {
                WaitStableRequest::default()
            } else {
                request.json()?
            };
            let res = wait_stable_impl(
                &state.hub,
                Some(state.as_ref()),
                req.quiet_ms.unwrap_or(80),
                req.timeout_ms.unwrap_or(5_000),
                req.max_changed_ratio.unwrap_or(0.002),
                req.channel_tol.unwrap_or(6),
                req.rect.map(|[x, y, w, h]| Rect::new(x, y, w, h)),
            )
            .await?;
            Ok(json_response(
                200,
                json!({
                    "stable": res.stable,
                    "frame_seq": res.frame_seq,
                    "changed_ratio": res.changed_ratio,
                    "elapsed_ms": res.elapsed_ms,
                    "console_idx": req.console_idx,
                }),
            ))
        }
        ("GET", "/api/v1/ui-tree") => {
            let since = match query_u32(request, "since")? {
                Some(v) => Some(u64::from(v)),
                None => query_u32(request, "since_rev")?.map(u64::from),
            };
            let scope = parse_ui_scope(request.query.get("scope").map(String::as_str))?;
            let limit = query_u32(request, "limit")?.unwrap_or(256) as usize;
            handle_ui_tree(state, since, scope, limit).await
        }
        ("POST", "/api/v1/ui-tree") => {
            let req: UiTreePostRequest = if request.body.is_empty() {
                UiTreePostRequest::default()
            } else {
                request.json()?
            };
            let scope = parse_ui_scope(req.scope.as_deref())?;
            handle_ui_tree(state, req.since, scope, req.limit.unwrap_or(256)).await
        }
        ("GET", "/api/v1/ui-tree/crop") => handle_ui_tree_crop(request, state).await,
        ("POST", "/api/v1/templates") => handle_register_template(request, state).await,
        ("DELETE", "/api/v1/templates") => {
            let id = request
                .query
                .get("id")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ApiError::bad_request("query parameter id is required"))?;
            let removed = state.templates.lock().await.remove(id);
            Ok(json_response(200, json!({"ok": true, "removed": removed})))
        }
        ("POST", "/api/v1/find-template") => handle_find_template(request, state).await,
        ("POST", "/api/v1/plan") => {
            let req: PlanRequest = request.json()?;
            match state.plans.execute_plan(state.as_ref(), req).await {
                Ok(resp) => Ok(json_response(
                    200,
                    serde_json::to_value(resp).expect("PlanResponse serializes"),
                )),
                Err(err) => Err(ApiError {
                    status: err.status_code,
                    message: format!("{}: {}", err.code, err.message),
                }),
            }
        }
        ("POST", "/api/v1/plan/resume") => {
            let req: ResumePlanRequest = request.json()?;
            match state.plans.resume_plan(state.as_ref(), req).await {
                Ok(resp) => Ok(json_response(
                    200,
                    serde_json::to_value(resp).expect("PlanResponse serializes"),
                )),
                Err(err) => Err(ApiError {
                    status: err.status_code,
                    message: format!("{}: {}", err.code, err.message),
                }),
            }
        }
        ("POST", "/api/v1/wait/settle") => stream::handle_wait_settle(request, state).await,
        ("POST", "/api/v1/actions/batch") => stream::handle_actions_batch(request, state).await,
        ("POST", "/api/v1/2fa/totp") => stream::handle_totp(request, state).await,
        ("GET", "/api/v1/stream") => Err(ApiError::bad_request(
            "WebSocket upgrade required (Upgrade: websocket and Sec-WebSocket-Key)",
        )),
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
        ("POST", "/api/v1/touch") => execute_single(request, state, Action::Touch).await,
        ("POST", "/api/v1/keyboard/key") => execute_single(request, state, Action::Key).await,
        ("POST", "/api/v1/keyboard/type") => execute_single(request, state, Action::Type).await,
        ("POST", "/api/v1/keyboard/release-all") => {
            let lock = state.console_lock(0)?;
            let _console_guard = lock.lock().await;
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
            let lock = state.console_lock(0)?;
            let _console_guard = lock.lock().await;
            let mut results = Vec::with_capacity(batch.actions.len());
            let mut steps_executed = 0usize;
            let mut cursor = state.input.cursor.lock().await;
            let batch_deadline = Instant::now() + MAX_INPUT_REQUEST_TIMEOUT;
            for action in batch.actions {
                let rem = batch_deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(ApiError {
                        status: 408,
                        message: "batch execution exceeded 30s timeout".to_string(),
                    });
                }
                let mut action = Action::from(action);
                if let Some(batch_h) = batch.humanize {
                    match &mut action {
                        Action::Move(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        Action::Click(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        Action::Drag(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        Action::Scroll(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        Action::Touch(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        Action::Key(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        Action::Type(r) if r.humanize.is_none() => r.humanize = Some(batch_h),
                        _ => {}
                    }
                }
                let name = action_name(&action);
                let result =
                    execute_guarded(&state.input, &mut cursor, &state.hub, action, rem).await?;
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

fn api_error_from_serial(err: SerialError) -> ApiError {
    ApiError {
        status: err.status(),
        message: err.message().to_string(),
    }
}

#[derive(Debug, Deserialize)]
struct SerialLeaseRequest {
    owner: String,
    #[serde(default)]
    lease_id: Option<String>,
    #[serde(default)]
    ttl_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct SerialLeaseIdRequest {
    lease_id: String,
}

#[derive(Debug, Deserialize)]
struct SerialWriteRequest {
    lease_id: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    base64: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SerialExecRequest {
    #[serde(alias = "command")]
    cmd: String,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    lease_id: Option<String>,
}

/// Shared structured serial exec runner used by `POST /api/v1/serial/exec`
/// (`/v1/serial/exec`), `POST /api/v1/actions/batch`, and `GET /api/v1/stream`.
async fn execute_serial_exec(
    state: &Arc<ServerState>,
    req: SerialExecRequest,
) -> Result<Value, ApiError> {
    if !state.config.enable_serial {
        return Err(ApiError {
            status: 404,
            message: "serial console API is disabled (set AUTOMATION_ENABLE_SERIAL=true)"
                .to_string(),
        });
    }
    let Some(serial) = state.serial.as_ref() else {
        return Err(ApiError::unavailable(
            "serial console manager is not initialized",
        ));
    };
    let shell = match req.shell.as_deref() {
        Some(raw) => SerialShell::parse(raw).map_err(ApiError::bad_request)?,
        None => SerialShell::Posix,
    };
    let res = serial
        .exec_structured(req.lease_id.as_deref(), &req.cmd, shell, req.timeout_ms)
        .await
        .map_err(api_error_from_serial)?;
    Ok(serde_json::to_value(res).unwrap_or_else(|_| json!({"ok": false})))
}

#[derive(Debug, Deserialize)]
struct SerialBootstrapRequest {
    lease_id: String,
    os: String,
    #[serde(default)]
    shell: Option<String>,
    #[serde(default)]
    idle_timeout_secs: Option<u64>,
    #[serde(default)]
    ready_timeout_ms: Option<u64>,
}

async fn route_serial(
    request: &Request,
    state: &Arc<ServerState>,
    transport: Transport,
    method: &str,
    serial_path: &str,
) -> Result<HttpResponse, ApiError> {
    if !state.config.enable_serial {
        return Err(ApiError {
            status: 404,
            message: "serial console API is disabled (set AUTOMATION_ENABLE_SERIAL=true)"
                .to_string(),
        });
    }
    if transport == Transport::Tcp {
        let Some(token) = state.config.token.as_deref().filter(|tok| !tok.is_empty()) else {
            return Err(ApiError {
                status: 401,
                message: "serial console API requires non-empty AUTOMATION_TOKEN".to_string(),
            });
        };
        if !authorized_headers(&request.headers, Some(token)) {
            return Err(ApiError {
                status: 401,
                message: "missing or invalid Authorization: Bearer token".to_string(),
            });
        }
    }
    let Some(serial) = state.serial.as_ref() else {
        return Err(ApiError::unavailable(
            "serial console manager is not initialized",
        ));
    };

    match (method, serial_path) {
        ("GET", "/v1/serial/status") => {
            let st = serial.status();
            Ok(json_response(
                200,
                serde_json::to_value(st).unwrap_or_else(|_| json!({"enabled": true})),
            ))
        }
        ("POST", "/v1/serial/lease") => {
            let req: SerialLeaseRequest = request.json()?;
            let view = serial
                .acquire_or_renew_lease(&req.owner, req.lease_id.as_deref(), req.ttl_ms)
                .map_err(api_error_from_serial)?;
            Ok(json_response(
                200,
                serde_json::to_value(view).unwrap_or_else(|_| json!({})),
            ))
        }
        ("DELETE", "/v1/serial/lease") => {
            let req: SerialLeaseIdRequest = request.json()?;
            let released = serial.release_lease(&req.lease_id);
            Ok(json_response(200, json!({"released": released})))
        }
        ("POST", "/v1/serial/write") => {
            let req: SerialWriteRequest = request.json()?;
            let payload = match (req.text, req.base64) {
                (Some(text), None) => text.into_bytes(),
                (None, Some(b64)) => base64_decode(&b64).map_err(ApiError::bad_request)?,
                _ => {
                    return Err(ApiError::bad_request(
                        "provide exactly one of text or base64",
                    ));
                }
            };
            let (written, rx_cursor) = serial
                .write(&req.lease_id, &payload)
                .await
                .map_err(api_error_from_serial)?;
            Ok(json_response(
                200,
                json!({"written": written, "rx_cursor": rx_cursor}),
            ))
        }
        ("GET", "/v1/serial/read") => {
            let since = match request.query.get("since") {
                Some(raw) => raw
                    .parse::<u64>()
                    .map_err(|_| ApiError::bad_request("invalid since query parameter"))?,
                None => 0,
            };
            let wait_ms = match request.query.get("wait_ms") {
                Some(raw) => raw
                    .parse::<u64>()
                    .map_err(|_| ApiError::bad_request("invalid wait_ms query parameter"))?,
                None => 0,
            };
            let max_bytes = match request.query.get("max_bytes") {
                Some(raw) => raw
                    .parse::<usize>()
                    .map_err(|_| ApiError::bad_request("invalid max_bytes query parameter"))?,
                None => MAX_READ_BYTES,
            };
            let res = serial.read(since, wait_ms, max_bytes).await;
            let text = String::from_utf8_lossy(&res.bytes).into_owned();
            let b64 = base64_encode(&res.bytes);
            Ok(json_response(
                200,
                json!({
                    "cursor": res.cursor,
                    "text": text,
                    "base64": b64,
                    "dropped_bytes": res.dropped_bytes,
                }),
            ))
        }
        ("POST", "/v1/serial/break") => {
            let req: SerialLeaseIdRequest = request.json()?;
            let sent = serial
                .send_break(&req.lease_id)
                .await
                .map_err(api_error_from_serial)?;
            Ok(json_response(200, json!({"sent": sent})))
        }
        ("POST", "/v1/serial/exec") => {
            let req: SerialExecRequest = request.json()?;
            let val = execute_serial_exec(state, req).await?;
            Ok(json_response(200, val))
        }
        ("POST", "/v1/serial/bootstrap") => {
            let req: SerialBootstrapRequest = request.json()?;
            serial
                .validate_lease(&req.lease_id)
                .map_err(api_error_from_serial)?;
            if !serial.status().attached {
                return Err(ApiError::unavailable("serial console is not attached"));
            }
            let os = BootstrapOs::parse(&req.os).map_err(ApiError::bad_request)?;
            let idle_secs = req.idle_timeout_secs.unwrap_or(DEFAULT_BOOTSTRAP_IDLE_SECS);
            let ready_timeout_ms = req
                .ready_timeout_ms
                .unwrap_or(DEFAULT_BOOTSTRAP_READY_TIMEOUT_MS)
                .clamp(500, 60_000);
            let spec = build_bootstrap_spec(os, req.shell.as_deref(), idle_secs)
                .map_err(ApiError::bad_request)?;

            let mut cursor = serial.status().rx_cursor;
            inject_serial_bootstrap_hid(state, &spec).await?;

            let deadline = Instant::now() + Duration::from_millis(ready_timeout_ms);
            let mut acc = String::new();
            let mut stage2_sent = spec.stage2_serial_line.is_none();
            let mut ready = false;
            while Instant::now() < deadline {
                let rem_ms = u64::try_from(
                    deadline
                        .saturating_duration_since(Instant::now())
                        .as_millis(),
                )
                .unwrap_or(1)
                .clamp(1, 500);
                let chunk = serial.read(cursor, rem_ms, MAX_READ_BYTES).await;
                cursor = chunk.cursor;
                if !chunk.bytes.is_empty() {
                    acc.push_str(&String::from_utf8_lossy(&chunk.bytes));
                    // Cap bootstrap accumulator at 64 KiB on UTF-8 char boundaries (T2-12).
                    const MAX_BOOTSTRAP_ACC: usize = 65_536;
                    if acc.len() > MAX_BOOTSTRAP_ACC {
                        let mut cut = acc.len() - MAX_BOOTSTRAP_ACC;
                        while cut < acc.len() && !acc.is_char_boundary(cut) {
                            cut += 1;
                        }
                        acc.drain(..cut);
                    }
                    if !stage2_sent
                        && acc.contains(BOOTSTRAP_STAGE1_SENTINEL)
                        && spec.stage2_serial_line.is_some()
                    {
                        serial
                            .send_stage2_payload(&req.lease_id, &spec, &mut cursor)
                            .await
                            .map_err(api_error_from_serial)?;
                        stage2_sent = true;
                    }
                    if stage2_sent && acc.contains(BOOTSTRAP_READY_SENTINEL) {
                        ready = true;
                        break;
                    }
                }
            }
            if ready && spec.os == BootstrapOs::Windows {
                serial.set_bootstrapped_powershell(true);
            }
            let detail = if ready {
                format!(
                    "received {BOOTSTRAP_READY_SENTINEL} from {} {} serial bridge",
                    spec.os.as_str(),
                    spec.shell
                )
            } else {
                format!(
                    "timed out after {ready_timeout_ms}ms waiting for {BOOTSTRAP_READY_SENTINEL}"
                )
            };
            Ok(json_response(
                200,
                json!({
                    "ok": ready,
                    "os": spec.os.as_str(),
                    "shell": spec.shell,
                    "ready": ready,
                    "detail": detail,
                }),
            ))
        }
        (
            _,
            "/v1/serial/status"
            | "/v1/serial/lease"
            | "/v1/serial/write"
            | "/v1/serial/read"
            | "/v1/serial/break"
            | "/v1/serial/exec"
            | "/v1/serial/bootstrap",
        ) => Err(ApiError {
            status: 405,
            message: "method not allowed for this endpoint".to_string(),
        }),
        _ => Err(ApiError {
            status: 404,
            message: "endpoint not found".to_string(),
        }),
    }
}

async fn route_files(
    request: &Request,
    state: &Arc<ServerState>,
    method: &str,
    path: &str,
) -> Result<HttpResponse, ApiError> {
    if let Some(tok) = state.config.token.as_deref().filter(|t| !t.is_empty())
        && !authorized_headers(&request.headers, Some(tok))
    {
        return Err(ApiError {
            status: 401,
            message: "missing or invalid Authorization: Bearer token".to_string(),
        });
    }
    let map_err = |e: crate::files_api::FilesError| ApiError {
        status: e.status(),
        message: e.message(),
    };
    let mgr = &state.transfers;
    if path == "/api/v1/files/uploads" && method == "POST" {
        #[derive(Deserialize)]
        struct InitReq {
            #[serde(default)]
            path: String,
            filename: String,
            size: u64,
            #[serde(default = "default_true_bool")]
            overwrite: bool,
        }
        let req: InitReq = request.json()?;
        let view = mgr
            .create_upload(&req.path, &req.filename, req.size, req.overwrite)
            .map_err(map_err)?;
        return Ok(json_response(
            200,
            serde_json::to_value(view).unwrap_or_else(|_| json!({})),
        ));
    }
    if let Some(rest) = path.strip_prefix("/api/v1/files/uploads/") {
        if let Some(id) = rest.strip_suffix("/commit") {
            if method != "POST" {
                return Err(ApiError {
                    status: 405,
                    message: "method not allowed".to_string(),
                });
            }
            let res = mgr.commit_upload(id).await.map_err(map_err)?;
            return Ok(json_response(
                200,
                serde_json::to_value(res).unwrap_or_else(|_| json!({})),
            ));
        }
        if !rest.contains('/') {
            return match method {
                "GET" => {
                    let view = mgr.get_upload(rest).map_err(map_err)?;
                    Ok(json_response(
                        200,
                        serde_json::to_value(view).unwrap_or_else(|_| json!({})),
                    ))
                }
                "DELETE" => {
                    mgr.abort_upload(rest).map_err(map_err)?;
                    Ok(json_response(200, json!({"ok": true})))
                }
                _ => Err(ApiError {
                    status: 405,
                    message: "method not allowed".to_string(),
                }),
            };
        }
    }
    let jail = mgr.jail();
    match (method, path) {
        ("GET", "/api/v1/files/list") => {
            let rel = request.query.get("path").map(String::as_str).unwrap_or("");
            let listed = jail.list(rel).map_err(map_err)?;
            Ok(json_response(
                200,
                serde_json::to_value(listed).unwrap_or_else(|_| json!({})),
            ))
        }
        ("POST", "/api/v1/files/upload") => {
            let rel_dir = request.query.get("path").map(String::as_str).unwrap_or("");
            let filename = request
                .headers
                .get("x-filename")
                .map(String::as_str)
                .or_else(|| request.query.get("filename").map(String::as_str))
                .unwrap_or("");
            let (target_path, norm_path) = jail
                .resolve_upload_target(rel_dir, filename)
                .map_err(map_err)?;
            tokio::fs::write(&target_path, &request.body)
                .await
                .map_err(|e| ApiError {
                    status: 500,
                    message: format!("write uploaded file: {e}"),
                })?;
            let size = request.body.len() as u64;
            let sha256 = sha256_hex(&request.body);
            Ok(json_response(
                200,
                json!({
                    "ok": true,
                    "path": norm_path,
                    "size": size,
                    "sha256": sha256,
                }),
            ))
        }
        ("GET", "/api/v1/files/download") => {
            let rel = request.query.get("path").map(String::as_str).unwrap_or("");
            let (file_path, filename, _size) =
                jail.resolve_download_target(rel).map_err(map_err)?;
            let data = tokio::fs::read(&file_path).await.map_err(|e| ApiError {
                status: 500,
                message: format!("read download file: {e}"),
            })?;
            let safe_name = filename.replace(['"', '\\', '\r', '\n'], "_");
            Ok(HttpResponse {
                status: 200,
                content_type: "application/octet-stream",
                body: ResponseBody::Owned(data),
                extra_headers: vec![
                    (
                        "Content-Disposition".to_string(),
                        format!("attachment; filename=\"{safe_name}\""),
                    ),
                    ("X-Content-Type-Options".to_string(), "nosniff".to_string()),
                ],
            })
        }
        ("POST", "/api/v1/files/mkdir") => {
            #[derive(Deserialize)]
            struct MkdirReq {
                path: String,
            }
            let req: MkdirReq = request.json()?;
            let norm = jail.mkdir(&req.path).map_err(map_err)?;
            Ok(json_response(200, json!({"ok": true, "path": norm})))
        }
        ("DELETE", "/api/v1/files/item") => {
            let rel = request.query.get("path").map(String::as_str).unwrap_or("");
            jail.delete(rel).map_err(map_err)?;
            Ok(json_response(200, json!({"ok": true})))
        }
        (
            _,
            "/api/v1/files/list"
            | "/api/v1/files/upload"
            | "/api/v1/files/download"
            | "/api/v1/files/mkdir"
            | "/api/v1/files/item",
        ) => Err(ApiError {
            status: 405,
            message: "method not allowed for this endpoint".to_string(),
        }),
        _ => Err(ApiError {
            status: 404,
            message: "endpoint not found".to_string(),
        }),
    }
}

fn default_true_bool() -> bool {
    true
}

fn api_error_from_ckpt(err: CheckpointError) -> ApiError {
    ApiError {
        status: err.status(),
        message: err.message().to_string(),
    }
}

async fn route_checkpoints(
    request: &Request,
    state: &Arc<ServerState>,
    transport: Transport,
    method: &str,
    path: &str,
) -> Result<HttpResponse, ApiError> {
    let Some(ckpt) = state.checkpoints.as_ref().filter(|c| c.is_enabled()) else {
        return Err(ApiError {
            status: 404,
            message: "checkpoints are disabled (set CHECKPOINTS_ENABLED=true)".to_string(),
        });
    };
    if transport == Transport::Tcp {
        let Some(tok) = state.config.token.as_deref().filter(|t| !t.is_empty()) else {
            return Err(ApiError {
                status: 401,
                message: "AUTOMATION_TOKEN is required for checkpoints".to_string(),
            });
        };
        if !authorized_headers(&request.headers, Some(tok)) {
            return Err(ApiError {
                status: 401,
                message: "missing or invalid Authorization: Bearer token".to_string(),
            });
        }
    }

    if method == "GET" && path == "/api/v1/vm/checkpoints/capabilities" {
        let caps = ckpt.discover_capabilities().await;
        return Ok(json_response(
            200,
            serde_json::to_value(caps).unwrap_or_else(|_| json!({})),
        ));
    }
    if method == "GET" && path == "/api/v1/vm/checkpoints" {
        let list = ckpt.list();
        return Ok(json_response(
            200,
            serde_json::to_value(list).unwrap_or_else(|_| json!({})),
        ));
    }
    if method == "POST" && path == "/api/v1/vm/checkpoints" {
        #[derive(Default, Deserialize)]
        struct CreateReq {
            #[serde(default)]
            label: Option<String>,
            #[serde(default)]
            pinned: bool,
            #[serde(default)]
            mode: Option<String>,
            #[serde(default)]
            disk_only: Option<bool>,
        }
        let req: CreateReq = if request.body.is_empty() {
            CreateReq::default()
        } else {
            request.json()?
        };
        let mode = CheckpointMode::from_request(req.mode.as_deref(), req.disk_only)
            .map_err(api_error_from_ckpt)?;
        let acc = ckpt
            .start_create_with_mode(req.label, req.pinned, mode)
            .await
            .map_err(api_error_from_ckpt)?;
        return Ok(json_response(
            202,
            serde_json::to_value(acc).unwrap_or_else(|_| json!({})),
        ));
    }
    if let Some(job_id) = path.strip_prefix("/api/v1/vm/checkpoints/jobs/") {
        if method != "GET" {
            return Err(ApiError {
                status: 405,
                message: "method not allowed".to_string(),
            });
        }
        let j = ckpt.get_job(job_id).map_err(api_error_from_ckpt)?;
        return Ok(json_response(
            200,
            serde_json::to_value(j).unwrap_or_else(|_| json!({})),
        ));
    }
    if let Some(rest) = path.strip_prefix("/api/v1/vm/checkpoints/") {
        if let Some(id) = rest.strip_suffix("/restore") {
            if method != "POST" {
                return Err(ApiError {
                    status: 405,
                    message: "method not allowed".to_string(),
                });
            }
            #[derive(Deserialize)]
            struct RestoreReq {
                confirm_checkpoint_id: String,
                expected_vm_generation: u64,
                #[serde(default)]
                allow_irreversible: bool,
            }
            let req: RestoreReq = request.json()?;
            let acc = ckpt
                .start_restore(
                    id,
                    &req.confirm_checkpoint_id,
                    req.expected_vm_generation,
                    req.allow_irreversible,
                )
                .await
                .map_err(api_error_from_ckpt)?;
            return Ok(json_response(
                202,
                serde_json::to_value(acc).unwrap_or_else(|_| json!({})),
            ));
        }
        if !rest.contains('/') {
            return match method {
                "PATCH" => {
                    #[derive(Deserialize)]
                    struct PatchReq {
                        #[serde(default)]
                        label: Option<String>,
                        #[serde(default)]
                        pinned: Option<bool>,
                    }
                    let req: PatchReq = request.json()?;
                    let rec = ckpt
                        .update_checkpoint(rest, req.label, req.pinned)
                        .map_err(api_error_from_ckpt)?;
                    Ok(json_response(200, json!({"checkpoint": rec})))
                }
                "DELETE" => {
                    #[derive(Default, Deserialize)]
                    struct DelReq {
                        #[serde(default)]
                        confirm_checkpoint_id: Option<String>,
                        #[serde(default)]
                        allow_irreversible: Option<bool>,
                    }
                    let req: DelReq = if request.body.is_empty() {
                        DelReq::default()
                    } else {
                        request.json()?
                    };
                    let acc = ckpt
                        .start_delete(
                            rest,
                            req.confirm_checkpoint_id.as_deref(),
                            req.allow_irreversible,
                        )
                        .await
                        .map_err(api_error_from_ckpt)?;
                    Ok(json_response(
                        202,
                        serde_json::to_value(acc).unwrap_or_else(|_| json!({})),
                    ))
                }
                _ => Err(ApiError {
                    status: 405,
                    message: "method not allowed".to_string(),
                }),
            };
        }
    }
    Err(ApiError {
        status: 404,
        message: "endpoint not found".to_string(),
    })
}

// ---------------------------------------------------------------------------
// QMP Tier-1 VM Control & Telemetry (`/api/v1/vm/*`)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmEmptyRequest {}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmResumeRequest {
    #[serde(default)]
    sync_clock: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmPowerRequest {
    action: String,
    #[serde(default)]
    confirm: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmNetworkLinkRequest {
    up: bool,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmMediaRequest {
    action: String,
    #[serde(default)]
    device: Option<String>,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct VmScreendumpRequest {
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    quality: Option<u32>,
    #[serde(default)]
    max_width: Option<u32>,
}

fn api_error_from_qmp(err: String) -> ApiError {
    let low = err.to_ascii_lowercase();
    if low.contains("not found") || low.contains("devicenotfound") {
        return ApiError {
            status: 404,
            message: err,
        };
    }
    if low.contains("socket closed")
        || low.contains("timed out")
        || low.contains("qmp connect")
        || low.contains("qmp read: eof")
    {
        return ApiError::unavailable(err);
    }
    ApiError {
        status: 502,
        message: err,
    }
}

async fn execute_vm_pause(state: &Arc<ServerState>) -> Result<Value, ApiError> {
    let qmp = state.acquire_qmp().await?;
    qmp.stop().await.map_err(api_error_from_qmp)?;
    Ok(json!({
        "ok": true,
        "status": "paused",
        "running": false,
    }))
}

async fn execute_vm_resume(
    state: &Arc<ServerState>,
    sync_clock: Option<bool>,
) -> Result<Value, ApiError> {
    let qmp = state.acquire_qmp().await?;
    qmp.cont().await.map_err(api_error_from_qmp)?;
    let clock_synced = if sync_clock != Some(false)
        && let Some(qga_path) = state.config.qga_socket.as_deref()
    {
        match crate::qga::sync_guest_clock(qga_path, crate::qga::QGA_DEFAULT_TIMEOUT).await {
            Ok(()) => true,
            Err(err) => {
                debug!(
                    target: "automation",
                    qga_socket = %qga_path.display(),
                    err = %err,
                    "post-resume QGA clock sync failed (non-fatal)"
                );
                false
            }
        }
    } else {
        false
    };
    Ok(json!({
        "ok": true,
        "status": "running",
        "running": true,
        "clock_synced": clock_synced,
    }))
}

async fn route_vm_control(
    request: &Request,
    state: &Arc<ServerState>,
    method: &str,
    path: &str,
) -> Result<HttpResponse, ApiError> {
    match (method, path) {
        ("GET", "/api/v1/vm/status") => handle_vm_status(state).await,
        ("POST", "/api/v1/vm/pause") => handle_vm_pause(request, state).await,
        ("POST", "/api/v1/vm/resume") => handle_vm_resume(request, state).await,
        ("POST", "/api/v1/vm/power") => handle_vm_power(request, state).await,
        ("POST", "/api/v1/vm/network/link") => handle_vm_network_link(request, state).await,
        ("POST", "/api/v1/vm/media") => handle_vm_media(request, state).await,
        ("GET" | "POST", "/api/v1/vm/screendump") => handle_vm_screendump(request, state).await,
        _ => Err(ApiError {
            status: 405,
            message: "method not allowed".to_string(),
        }),
    }
}

async fn handle_vm_status(state: &Arc<ServerState>) -> Result<HttpResponse, ApiError> {
    let qmp = state.acquire_qmp().await?;
    let status = qmp.query_status().await.map_err(api_error_from_qmp)?;
    let block_io = qmp.query_blockstats().await.map_err(api_error_from_qmp)?;
    Ok(json_response(
        200,
        json!({
            "ok": true,
            "status": status.status,
            "running": status.running,
            "singlestep": status.singlestep,
            "block_io": {
                "rd_bytes": block_io.rd_bytes,
                "wr_bytes": block_io.wr_bytes,
                "rd_ops": block_io.rd_ops,
                "wr_ops": block_io.wr_ops,
            }
        }),
    ))
}

async fn handle_vm_pause(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    if !request.body.is_empty() {
        let _: VmEmptyRequest = request.json()?;
    }
    let body = execute_vm_pause(state).await?;
    Ok(json_response(200, body))
}

async fn handle_vm_resume(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let req: VmResumeRequest = if request.body.is_empty() {
        VmResumeRequest::default()
    } else {
        request.json()?
    };
    let body = execute_vm_resume(state, req.sync_clock).await?;
    Ok(json_response(200, body))
}

async fn handle_vm_power(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    if state.config.qmp_socket.is_none() && state.shared_qmp.get().await.is_none() {
        return Err(ApiError {
            status: 404,
            message: "VM control unavailable: QMP_SOCKET is not configured".to_string(),
        });
    }
    let req: VmPowerRequest = request.json()?;
    let action = req.action.trim().to_ascii_lowercase();
    match action.as_str() {
        "shutdown" => {
            let qmp = state.acquire_qmp().await?;
            qmp.system_powerdown().await.map_err(api_error_from_qmp)?;
            Ok(json_response(
                200,
                json!({"ok": true, "action": "shutdown"}),
            ))
        }
        "reset" => {
            if req.confirm != Some(true) {
                return Err(ApiError::bad_request(
                    "destructive action \"reset\" requires \"confirm\": true",
                ));
            }
            let qmp = state.acquire_qmp().await?;
            qmp.system_reset().await.map_err(api_error_from_qmp)?;
            Ok(json_response(200, json!({"ok": true, "action": "reset"})))
        }
        "poweroff" => {
            if req.confirm != Some(true) {
                return Err(ApiError::bad_request(
                    "destructive action \"poweroff\" requires \"confirm\": true",
                ));
            }
            let qmp = state.acquire_qmp().await?;
            qmp.quit().await.map_err(api_error_from_qmp)?;
            Ok(json_response(
                200,
                json!({"ok": true, "action": "poweroff"}),
            ))
        }
        other => Err(ApiError::bad_request(format!(
            "invalid power action {other:?} (expected shutdown, reset, or poweroff)"
        ))),
    }
}

async fn handle_vm_network_link(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    if state.config.qmp_socket.is_none() && state.shared_qmp.get().await.is_none() {
        return Err(ApiError {
            status: 404,
            message: "VM control unavailable: QMP_SOCKET is not configured".to_string(),
        });
    }
    let req: VmNetworkLinkRequest = request.json()?;
    let explicit_name = match req.name {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
            {
                return Err(ApiError::bad_request(
                    "network device name must be a non-empty printable string",
                ));
            }
            Some(trimmed)
        }
        None => None,
    };
    let qmp = state.acquire_qmp().await?;
    let name = match explicit_name {
        Some(name) => name,
        None => qmp
            .discover_primary_net_device()
            .await
            .map_err(api_error_from_qmp)?
            .ok_or_else(|| ApiError {
                status: 404,
                message: "no network device found".to_string(),
            })?,
    };
    qmp.set_link(&name, req.up)
        .await
        .map_err(api_error_from_qmp)?;
    Ok(json_response(
        200,
        json!({
            "ok": true,
            "name": name,
            "up": req.up,
        }),
    ))
}

async fn handle_vm_media(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    if state.config.qmp_socket.is_none() && state.shared_qmp.get().await.is_none() {
        return Err(ApiError {
            status: 404,
            message: "VM control unavailable: QMP_SOCKET is not configured".to_string(),
        });
    }
    let req: VmMediaRequest = request.json()?;
    let action = req.action.trim().to_ascii_lowercase();
    if !matches!(action.as_str(), "eject" | "insert") {
        return Err(ApiError::bad_request(format!(
            "invalid media action {action:?} (expected eject or insert)"
        )));
    }
    let explicit_target = match req.device {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty()
                || trimmed.contains('\0')
                || trimmed.bytes().any(|b| b < 0x20 || b == 0x7F)
            {
                return Err(ApiError::bad_request(
                    "media device name must be a non-empty printable string",
                ));
            }
            if trimmed.starts_with('/') {
                Some(MediaDeviceTarget::Id(trimmed))
            } else {
                Some(MediaDeviceTarget::Device(trimmed))
            }
        }
        None => None,
    };

    let resolved_insert_path = if action == "insert" {
        let raw_path = req
            .path
            .as_deref()
            .ok_or_else(|| ApiError::bad_request("media insert requires a non-empty path"))?;
        let canon = resolve_allowed_media_path(raw_path, &state.config)?;
        let canon_str = canon
            .to_str()
            .ok_or_else(|| ApiError::bad_request("media path must be valid UTF-8"))?
            .to_string();
        Some(canon_str)
    } else {
        if req.path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
            return Err(ApiError::bad_request(
                "media eject does not accept a path parameter",
            ));
        }
        None
    };

    let qmp = state.acquire_qmp().await?;
    let target = match explicit_target {
        Some(t) => t,
        None => qmp
            .discover_removable_media_device()
            .await
            .map_err(api_error_from_qmp)?
            .ok_or_else(|| ApiError {
                status: 404,
                message: "no removable media device found".to_string(),
            })?,
    };

    match action.as_str() {
        "eject" => {
            qmp.eject_media(&target).await.map_err(api_error_from_qmp)?;
            Ok(json_response(
                200,
                json!({
                    "ok": true,
                    "action": "eject",
                    "device": target.display_name(),
                }),
            ))
        }
        "insert" => {
            let path_str = resolved_insert_path.expect("validated insert path");
            qmp.insert_media(&target, &path_str)
                .await
                .map_err(api_error_from_qmp)?;
            Ok(json_response(
                200,
                json!({
                    "ok": true,
                    "action": "insert",
                    "device": target.display_name(),
                    "path": path_str,
                }),
            ))
        }
        _ => unreachable!(),
    }
}

fn resolve_allowed_media_path(
    raw: &str,
    config: &AutomationServerConfig,
) -> Result<PathBuf, ApiError> {
    if raw.contains('\0') || raw.contains('\\') || raw.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(ApiError::bad_request(
            "media path contains forbidden characters",
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("media path must not be empty"));
    }
    let raw_path = Path::new(trimmed);
    for comp in raw_path.components() {
        match comp {
            std::path::Component::ParentDir => {
                return Err(ApiError::bad_request(
                    "media path must not contain '..' traversal",
                ));
            }
            std::path::Component::Prefix(_) => {
                return Err(ApiError::bad_request("media path has invalid prefix"));
            }
            std::path::Component::Normal(seg) if seg == ".sqpart" => {
                return Err(ApiError {
                    status: 403,
                    message: "staging directory is reserved".to_string(),
                });
            }
            std::path::Component::RootDir
            | std::path::Component::CurDir
            | std::path::Component::Normal(_) => {}
        }
    }

    // Build allowlist roots from explicit `MEDIA_DIR` plus configured `FILE_TRANSFER_DIR`.
    let mut configured_roots: Vec<PathBuf> = config.media_dirs.clone();
    if !config.file_transfer_dir.as_os_str().is_empty()
        && config.file_transfer_dir != Path::new("/")
        && !configured_roots
            .iter()
            .any(|d| d == &config.file_transfer_dir)
    {
        configured_roots.push(config.file_transfer_dir.clone());
    }

    let mut canonical_roots: Vec<PathBuf> = Vec::new();
    for root in &configured_roots {
        if let Ok(canon_root) = std::fs::canonicalize(root)
            && canon_root.is_dir()
            && canon_root != Path::new("/")
            && !canonical_roots.iter().any(|r| r == &canon_root)
        {
            canonical_roots.push(canon_root);
        }
    }
    if canonical_roots.is_empty() {
        return Err(ApiError {
            status: 403,
            message: "media insert denied: no allowed media directory is accessible".to_string(),
        });
    }

    if raw_path.is_absolute() {
        match std::fs::canonicalize(raw_path) {
            Ok(canon) => {
                let inside = canonical_roots
                    .iter()
                    .any(|root| canon.starts_with(root) && canon != *root);
                if !inside {
                    return Err(ApiError {
                        status: 403,
                        message: "media path is outside allowed directories".to_string(),
                    });
                }
                if canon
                    .components()
                    .any(|c| matches!(c, std::path::Component::Normal(s) if s == ".sqpart"))
                {
                    return Err(ApiError {
                        status: 403,
                        message: "staging directory is reserved".to_string(),
                    });
                }
                if !canon.is_file() {
                    return Err(ApiError::bad_request("media path must be a regular file"));
                }
                Ok(canon)
            }
            Err(_) => {
                let syntactically_allowed = configured_roots
                    .iter()
                    .chain(canonical_roots.iter())
                    .any(|root| raw_path.starts_with(root) && raw_path != *root);
                if !syntactically_allowed {
                    return Err(ApiError {
                        status: 403,
                        message: "media path is outside allowed directories".to_string(),
                    });
                }
                Err(ApiError {
                    status: 404,
                    message: "media file not found".to_string(),
                })
            }
        }
    } else {
        for root in &canonical_roots {
            let candidate = root.join(raw_path);
            if let Ok(canon) = std::fs::canonicalize(&candidate) {
                if !canon.starts_with(root) || canon == *root {
                    return Err(ApiError {
                        status: 403,
                        message: "media path escapes allowed directory".to_string(),
                    });
                }
                if canon
                    .components()
                    .any(|c| matches!(c, std::path::Component::Normal(s) if s == ".sqpart"))
                {
                    return Err(ApiError {
                        status: 403,
                        message: "staging directory is reserved".to_string(),
                    });
                }
                if !canon.is_file() {
                    return Err(ApiError::bad_request("media path must be a regular file"));
                }
                return Ok(canon);
            }
        }
        Err(ApiError {
            status: 404,
            message: "media file not found in allowed directories".to_string(),
        })
    }
}

struct TempFileCleanup {
    path: PathBuf,
}

impl Drop for TempFileCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn create_secure_temp_ppm(preferred_dir: Option<&Path>) -> Result<TempFileCleanup, ApiError> {
    let mut dirs = Vec::with_capacity(2);
    if let Some(d) = preferred_dir
        && !d.as_os_str().is_empty()
    {
        dirs.push(d.to_path_buf());
    }
    let fallback = std::env::temp_dir();
    if dirs.first().is_none_or(|d| d != &fallback) {
        dirs.push(fallback);
    }
    let pid = std::process::id();
    let mut last_err = None;
    for dir in dirs {
        for _ in 0..4 {
            let mut rnd = [0u8; 16];
            getrandom::fill(&mut rnd).map_err(|e| ApiError {
                status: 500,
                message: format!("failed to generate random temp filename: {e}"),
            })?;
            let mut hex = String::with_capacity(32);
            for b in rnd {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            let path = dir.join(format!(".selkies-screendump-{pid}-{hex}.ppm"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(_) => return Ok(TempFileCleanup { path }),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    last_err = Some(e);
                    break;
                }
            }
        }
    }
    match last_err {
        Some(e) => Err(ApiError {
            status: 500,
            message: format!("create temp screendump file: {e}"),
        }),
        None => Err(ApiError {
            status: 500,
            message: "failed to allocate unique temp screendump file".to_string(),
        }),
    }
}

async fn handle_vm_screendump(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    if state.config.qmp_socket.is_none() && state.shared_qmp.get().await.is_none() {
        return Err(ApiError {
            status: 404,
            message: "VM control unavailable: QMP_SOCKET is not configured".to_string(),
        });
    }
    let body_req: VmScreendumpRequest = if request.method == "POST" && !request.body.is_empty() {
        request.json()?
    } else {
        VmScreendumpRequest::default()
    };

    let format_raw = request
        .query
        .get("format")
        .cloned()
        .or(body_req.format)
        .unwrap_or_else(|| "jpeg".to_string());
    let is_jpeg = match format_raw.trim().to_ascii_lowercase().as_str() {
        "jpeg" | "jpg" => true,
        "png" => false,
        other => {
            return Err(ApiError::bad_request(format!(
                "invalid screendump format {other:?} (expected jpeg or png)"
            )));
        }
    };
    let quality = match query_u32(request, "quality")? {
        Some(q) => q,
        None => body_req.quality.unwrap_or(80),
    };
    if !(1..=100).contains(&quality) {
        return Err(ApiError::bad_request("quality must be between 1 and 100"));
    }
    let max_width = match query_u32(request, "max_width")? {
        Some(w) => Some(w),
        None => body_req.max_width,
    };
    if let Some(mw) = max_width
        && !(1..=MAX_AUTOMATION_FRAME_DIM).contains(&mw)
    {
        return Err(ApiError::bad_request(format!(
            "max_width must be between 1 and {MAX_AUTOMATION_FRAME_DIM}"
        )));
    }

    let qmp = state.acquire_qmp().await?;
    let qmp_dir = state
        .config
        .qmp_socket
        .as_deref()
        .and_then(|p| Path::new(p).parent());
    let temp = create_secure_temp_ppm(qmp_dir)?;
    let path_str = temp
        .path
        .to_str()
        .ok_or_else(|| ApiError {
            status: 500,
            message: "temporary screendump path is not valid UTF-8".to_string(),
        })?
        .to_string();

    match qmp.screendump_sync(&path_str).await {
        Ok(()) => {}
        Err(qmp_err) if qmp_err.to_ascii_lowercase().contains("no surface") => {
            // QEMU GL/Venus/DMABUF scanouts (`virtio-gpu-gl-pci` with `-display dbus,gl=on`)
            // have no legacy CPU `DisplaySurface`, so QMP `screendump` returns `"no surface"`.
            // Fall back cleanly to the live D-Bus scanout captured in `state.hub`.
            drop(temp);
            state.hub.request_refresh(Duration::from_millis(500)).await;
            let Some(snapshot) = state.hub.snapshot_region(None) else {
                return Err(api_error_from_qmp(qmp_err));
            };
            let fmt = if is_jpeg {
                stream::FrameFormat::Jpeg
            } else {
                stream::FrameFormat::Png
            };
            let quality_u8 = quality as u8;
            let (out_w, out_h, encoded) = state
                .run_cpu_job(move || {
                    stream::encode_snapshot_frame(&snapshot, fmt, max_width, quality_u8)
                })
                .await?
                .map_err(|e| ApiError {
                    status: 502,
                    message: format!("encode screendump fallback frame: {e}"),
                })?;
            return Ok(HttpResponse {
                status: 200,
                content_type: if is_jpeg { "image/jpeg" } else { "image/png" },
                body: ResponseBody::Owned(encoded),
                extra_headers: vec![
                    ("X-Screendump-Width".to_string(), out_w.to_string()),
                    ("X-Screendump-Height".to_string(), out_h.to_string()),
                    (
                        "X-Screendump-Source".to_string(),
                        "dbus-scanout".to_string(),
                    ),
                    ("Cache-Control".to_string(), "no-store".to_string()),
                ],
            });
        }
        Err(qmp_err) => return Err(api_error_from_qmp(qmp_err)),
    }

    let meta = tokio::fs::metadata(&temp.path)
        .await
        .map_err(|e| ApiError {
            status: 502,
            message: format!("screendump output missing: {e}"),
        })?;
    if meta.len() > MAX_SCREENDUMP_PPM_BYTES {
        return Err(ApiError {
            status: 502,
            message: format!(
                "screendump PPM size {} exceeds {} byte safety cap",
                meta.len(),
                MAX_SCREENDUMP_PPM_BYTES
            ),
        });
    }
    let ppm_bytes = tokio::fs::read(&temp.path).await.map_err(|e| ApiError {
        status: 502,
        message: format!("read screendump PPM: {e}"),
    })?;
    // Delete temporary PPM immediately after reading into memory.
    drop(temp);

    let quality_u8 = quality as u8;
    let (out_w, out_h, encoded) = state
        .run_cpu_job(move || -> Result<(u32, u32, Vec<u8>), String> {
            let (w, h, rgb) = decode_ppm_p6(&ppm_bytes)?;
            let (out_w, out_h, rgb) = if max_width.is_some_and(|mw| mw < w) {
                resize_rgb_max_width(w, h, &rgb, max_width)?
            } else {
                (w, h, rgb)
            };
            let encoded = if is_jpeg {
                encode_rgb_jpeg(out_w, out_h, &rgb, quality_u8)?
            } else {
                encode_rgb_png(out_w, out_h, &rgb)?
            };
            Ok((out_w, out_h, encoded))
        })
        .await?
        .map_err(|e| ApiError {
            status: 502,
            message: format!("decode/encode screendump PPM: {e}"),
        })?;

    Ok(HttpResponse {
        status: 200,
        content_type: if is_jpeg { "image/jpeg" } else { "image/png" },
        body: ResponseBody::Owned(encoded),
        extra_headers: vec![
            ("X-Screendump-Width".to_string(), out_w.to_string()),
            ("X-Screendump-Height".to_string(), out_h.to_string()),
            ("X-Screendump-Source".to_string(), "qmp".to_string()),
            ("Cache-Control".to_string(), "no-store".to_string()),
        ],
    })
}

/// Pure-Rust Netpbm PPM P6 (`binary RGB`) decoder with comment support and strict
/// dimension bounds (`1..=MAX_AUTOMATION_FRAME_DIM`).
pub(crate) fn decode_ppm_p6(data: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    if data.len() < 3 || &data[..2] != b"P6" || !data[2].is_ascii_whitespace() {
        return Err("invalid PPM P6 header magic".to_string());
    }
    let mut pos = 2usize;
    let width = read_ppm_u32_token(data, &mut pos, "width")?;
    let height = read_ppm_u32_token(data, &mut pos, "height")?;
    let maxval = read_ppm_u32_token(data, &mut pos, "maxval")?;

    // Netpbm P6 mandates exactly ONE whitespace byte after `maxval` before raw pixel bytes.
    if pos >= data.len() || !data[pos].is_ascii_whitespace() {
        return Err("PPM P6 missing single whitespace delimiter after maxval".to_string());
    }
    pos += 1;

    if width == 0
        || height == 0
        || width > MAX_AUTOMATION_FRAME_DIM
        || height > MAX_AUTOMATION_FRAME_DIM
    {
        return Err(format!(
            "PPM P6 dimensions {width}x{height} out of bounds (1..={MAX_AUTOMATION_FRAME_DIM})"
        ));
    }
    if maxval == 0 || maxval > 65_535 {
        return Err(format!("PPM P6 maxval {maxval} out of bounds (1..=65535)"));
    }

    let samples = (width as usize)
        .checked_mul(height as usize)
        .and_then(|v| v.checked_mul(3))
        .ok_or_else(|| "PPM P6 pixel buffer size overflow".to_string())?;
    let payload = &data[pos..];

    if maxval == 255 {
        if payload.len() < samples {
            return Err(format!(
                "PPM P6 truncated pixel data: got {} bytes, expected {samples}",
                payload.len()
            ));
        }
        return Ok((width, height, payload[..samples].to_vec()));
    }

    if maxval < 255 {
        if payload.len() < samples {
            return Err(format!(
                "PPM P6 truncated pixel data: got {} bytes, expected {samples}",
                payload.len()
            ));
        }
        let mut rgb = Vec::with_capacity(samples);
        for &b in &payload[..samples] {
            let scaled = (u32::from(b) * 255 + maxval / 2) / maxval;
            rgb.push(scaled.min(255) as u8);
        }
        return Ok((width, height, rgb));
    }

    let expected_bytes = samples
        .checked_mul(2)
        .ok_or_else(|| "PPM P6 16-bit buffer overflow".to_string())?;
    if payload.len() < expected_bytes {
        return Err(format!(
            "PPM P6 truncated 16-bit pixel data: got {} bytes, expected {expected_bytes}",
            payload.len()
        ));
    }
    let mut rgb = Vec::with_capacity(samples);
    for pair in payload[..expected_bytes].as_chunks::<2>().0 {
        let v = u32::from(u16::from_be_bytes(*pair));
        let scaled = (v * 255 + maxval / 2) / maxval;
        rgb.push(scaled.min(255) as u8);
    }
    Ok((width, height, rgb))
}

fn read_ppm_u32_token(data: &[u8], pos: &mut usize, field: &str) -> Result<u32, String> {
    loop {
        while *pos < data.len() && data[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if *pos < data.len() && data[*pos] == b'#' {
            while *pos < data.len() && data[*pos] != b'\n' {
                *pos += 1;
            }
            continue;
        }
        break;
    }
    let start = *pos;
    while *pos < data.len() && data[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos == start {
        return Err(format!("PPM P6 missing {field} header token"));
    }
    let token = std::str::from_utf8(&data[start..*pos])
        .map_err(|_| format!("PPM P6 non-UTF8 {field} token"))?;
    token
        .parse::<u32>()
        .map_err(|_| format!("PPM P6 invalid {field} token {token:?}"))
}

fn resize_rgb_max_width(
    width: u32,
    height: u32,
    rgb: &[u8],
    max_width: Option<u32>,
) -> Result<(u32, u32, Vec<u8>), String> {
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_string());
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
    let (out_w, out_h) = stream::scaled_dims_for_max_width(width, height, max_width);
    if out_w == width && out_h == height {
        return Ok((width, height, rgb.to_vec()));
    }
    let out_len = (out_w as usize)
        .checked_mul(out_h as usize)
        .and_then(|v| v.checked_mul(3))
        .ok_or_else(|| "resized RGB buffer overflow".to_string())?;
    let mut out = vec![0u8; out_len];

    let src_w = width as usize;
    let src_h = height as usize;
    let dst_w = out_w as usize;
    let dst_h = out_h as usize;
    let stride = src_w * 3;
    let x_scale = (src_w as f64) / (dst_w as f64);
    let y_scale = (src_h as f64) / (dst_h as f64);

    let mut x_lut: Vec<(usize, usize, u32, u32)> = Vec::with_capacity(dst_w);
    for dx in 0..dst_w {
        let sx = ((dx as f64 + 0.5) * x_scale - 0.5).clamp(0.0, (src_w - 1) as f64);
        let x0 = sx.floor() as usize;
        let x1 = (x0 + 1).min(src_w - 1);
        let fx = ((sx - x0 as f64) * 256.0).round() as u32;
        x_lut.push((x0 * 3, x1 * 3, 256 - fx, fx));
    }

    for dy in 0..dst_h {
        let sy = ((dy as f64 + 0.5) * y_scale - 0.5).clamp(0.0, (src_h - 1) as f64);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(src_h - 1);
        let fy = ((sy - y0 as f64) * 256.0).round() as u32;
        let iy = 256 - fy;
        let row0 = y0 * stride;
        let row1 = y1 * stride;
        let dst_row = &mut out[dy * dst_w * 3..(dy + 1) * dst_w * 3];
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

            for c in 0..3 {
                let v = (u32::from(rgb[p00 + c]) * w00
                    + u32::from(rgb[p10 + c]) * w10
                    + u32::from(rgb[p01 + c]) * w01
                    + u32::from(rgb[p11 + c]) * w11
                    + 32_768)
                    >> 16;
                dst[c] = v as u8;
            }
        }
    }
    Ok((out_w, out_h, out))
}

/// Shared HID bootstrap injector used by both `:9090` `POST /v1/serial/bootstrap`
/// and `:8080` `/sq/serial/ws` `bootstrap` frames.
pub(crate) async fn inject_serial_bootstrap_hid_raw(
    input_tx: &mpsc::Sender<InputEvent>,
    hub: &Arc<FrameSnapshotHub>,
    spec: &crate::dbus::serial::BootstrapSpec,
) -> Result<(), String> {
    let controller = InputController {
        tx: input_tx.clone(),
        cursor: Mutex::new(CursorState { x: 0.0, y: 0.0 }),
        fallback_width: 1920,
        fallback_height: 1080,
        default_style: InputStyle::Deterministic,
        rng: std::sync::Mutex::new(HumanRng::from_seed(0)),
    };
    let mut cursor = controller.cursor.lock().await;
    inject_serial_bootstrap_with_controller(&controller, &mut cursor, hub, spec)
        .await
        .map_err(|e| e.message)
}

async fn inject_serial_bootstrap_hid(
    state: &Arc<ServerState>,
    spec: &crate::dbus::serial::BootstrapSpec,
) -> Result<(), ApiError> {
    let lock = state.console_lock(0)?;
    let _console_guard = lock.lock().await;
    let mut cursor = state.input.cursor.lock().await;
    inject_serial_bootstrap_with_controller(&state.input, &mut cursor, &state.hub, spec).await
}

async fn inject_serial_bootstrap_with_controller(
    input: &InputController,
    cursor: &mut CursorState,
    hub: &Arc<FrameSnapshotHub>,
    spec: &crate::dbus::serial::BootstrapSpec,
) -> Result<(), ApiError> {
    let tap_key = |key: &str, modifiers: Vec<&str>| {
        Action::Key(KeyboardKeyRequest {
            key: key.to_string(),
            action: "tap".to_string(),
            modifiers: modifiers.into_iter().map(str::to_string).collect(),
            hold_ms: Some(40),
            console_idx: 0,
            humanize: Some(false),
            expected_frame: None,
            region_tol: None,
            settle: None,
        })
    };
    let type_str = |text: &str, paste: bool, key_delay_ms: u64| {
        Action::Type(KeyboardTypeRequest {
            text: text.to_string(),
            key_delay_ms,
            hold_ms: Some(15),
            paste,
            paste_shortcut: None,
            paste_fallback: None,
            console_idx: 0,
            humanize: Some(false),
            expected_frame: None,
            region_tol: None,
            settle: None,
        })
    };

    match spec.os {
        BootstrapOs::Windows => {
            input
                .execute(cursor, hub, tap_key("r", vec!["meta"]))
                .await?;
            input.execute(cursor, hub, Action::Sleep(500)).await?;
            input
                .execute(cursor, hub, type_str(&spec.command_line, false, 20))
                .await?;
            input.execute(cursor, hub, Action::Sleep(150)).await?;
            input
                .execute(cursor, hub, tap_key("Return", vec![]))
                .await?;
        }
        BootstrapOs::Macos => {
            // Bring Finder frontmost from any app (Cmd+Option+Space), open Utilities
            // (Cmd+Shift+U), select "Terminal", and open (Cmd+O) — deterministic on
            // fresh Sonoma snapshots without touching Spotlight Web Search.
            input
                .execute(cursor, hub, tap_key("space", vec!["meta", "alt"]))
                .await?;
            input.execute(cursor, hub, Action::Sleep(600)).await?;
            input
                .execute(cursor, hub, tap_key("u", vec!["meta", "shift"]))
                .await?;
            input.execute(cursor, hub, Action::Sleep(400)).await?;
            input
                .execute(cursor, hub, type_str("Terminal", false, 20))
                .await?;
            input.execute(cursor, hub, Action::Sleep(250)).await?;
            input
                .execute(cursor, hub, tap_key("o", vec!["meta"]))
                .await?;
            input.execute(cursor, hub, Action::Sleep(1200)).await?;
            input
                .execute(cursor, hub, type_str(&spec.command_line, false, 20))
                .await?;
            input.execute(cursor, hub, Action::Sleep(150)).await?;
            input
                .execute(cursor, hub, tap_key("Return", vec![]))
                .await?;
        }
        BootstrapOs::Linux => {
            input
                .execute(cursor, hub, tap_key("t", vec!["ctrl", "alt"]))
                .await?;
            input.execute(cursor, hub, Action::Sleep(900)).await?;
            input
                .execute(cursor, hub, type_str(&spec.command_line, false, 20))
                .await?;
            input.execute(cursor, hub, Action::Sleep(150)).await?;
            input
                .execute(cursor, hub, tap_key("Return", vec![]))
                .await?;
        }
    }
    Ok(())
}

fn is_api_path(path: &str) -> bool {
    matches!(
        path,
        "/api/v1/info"
            | "/api/v1/health"
            | "/api/v1/capabilities"
            | "/api/v1/screenshot"
            | "/api/v1/clipboard"
            | "/api/v1/upload"
            | "/api/v1/wait-change"
            | "/api/v1/wait-stable"
            | "/api/v1/wait/settle"
            | "/api/v1/actions/batch"
            | "/api/v1/2fa/totp"
            | "/api/v1/stream"
            | "/api/v1/ui-tree"
            | "/api/v1/ui-tree/crop"
            | "/api/v1/templates"
            | "/api/v1/find-template"
            | "/api/v1/plan"
            | "/api/v1/plan/resume"
            | "/api/v1/mouse/move"
            | "/api/v1/mouse/click"
            | "/api/v1/mouse/drag"
            | "/api/v1/mouse/scroll"
            | "/api/v1/mouse/rel"
            | "/api/v1/touch"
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
    let action = wrap(req);
    let console_idx = action_console_idx(&action);
    let lock = state.console_lock(console_idx)?;
    let _console_guard = lock.lock().await;
    let mut cursor = state.input.cursor.lock().await;
    let result = execute_guarded(
        &state.input,
        &mut cursor,
        &state.hub,
        action,
        MAX_INPUT_REQUEST_TIMEOUT,
    )
    .await?;
    Ok(json_response(200, result))
}

fn action_console_idx(action: &Action) -> u32 {
    match action {
        Action::Move(r) => r.console_idx,
        Action::Click(r) => r.console_idx,
        Action::Drag(r) => r.console_idx,
        Action::Scroll(r) => r.console_idx,
        Action::Rel(r) => r.console_idx,
        Action::Touch(r) => r.console_idx,
        Action::Key(_)
        | Action::Type(_)
        | Action::Sleep(_)
        | Action::WaitChange(_)
        | Action::ReleaseAll => 0,
    }
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Move(_) => "move",
        Action::Click(_) => "click",
        Action::Drag(_) => "drag",
        Action::Scroll(_) => "scroll",
        Action::Rel(_) => "rel",
        Action::Touch(_) => "touch",
        Action::Key(_) => "key",
        Action::Type(_) => "type",
        Action::Sleep(_) => "sleep",
        Action::WaitChange(_) => "wait_change",
        Action::ReleaseAll => "release_all",
    }
}

async fn handle_upload(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let upload_dir = state.config.upload_dir.as_deref().ok_or_else(|| {
        ApiError::unavailable(
            "file upload is disabled (enable ENABLE_FILE_TRANSFERS=upload or upload,download)",
        )
    })?;
    let (filename, bytes) = if let Some(hdr_name) = request.headers.get("x-filename") {
        (hdr_name.clone(), request.body.clone())
    } else {
        let req: UploadJsonRequest = request.json()?;
        let bytes = base64_decode(&req.content_base64).map_err(ApiError::bad_request)?;
        (req.filename, bytes)
    };
    let clean_name = sanitize_upload_filename(&filename).map_err(ApiError::bad_request)?;
    if bytes.len() > MAX_UPLOAD_BODY_BYTES {
        return Err(payload_too_large("upload exceeds 8 MiB limit"));
    }
    let byte_len = bytes.len();
    let dir_owned = upload_dir.to_path_buf();
    let name_owned = clean_name.clone();
    state
        .run_cpu_job(move || atomic_write_upload(&dir_owned, &name_owned, &bytes))
        .await?
        .map_err(|e| ApiError {
            status: 500,
            message: format!("upload write failed: {e}"),
        })?;
    Ok(json_response(
        200,
        json!({
            "ok": true,
            "filename": clean_name,
            "bytes": byte_len,
        }),
    ))
}

fn sanitize_upload_filename(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 200 {
        return Err("filename must be 1..=200 bytes".to_string());
    }
    if name.starts_with('.')
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.bytes().any(|b| b < 0x20 || b == 0x7F)
    {
        return Err("filename contains disallowed path or control characters".to_string());
    }
    Ok(name.to_string())
}

struct TempPartGuard {
    path: Option<PathBuf>,
}

impl TempPartGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempPartGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn atomic_write_upload(dir: &Path, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    use std::io::Write;

    std::fs::create_dir_all(dir).map_err(|e| format!("create upload dir: {e}"))?;
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).map_err(|e| format!("csprng: {e}"))?;
    let mut hex = String::with_capacity(16);
    for b in rnd {
        hex.push_str(&format!("{b:02x}"));
    }
    // `.selkies-upload-*.part` is explicitly ignored by `vdagent.rs` until renamed.
    // `create_new(true)` uses `O_CREAT | O_EXCL` so symlinks are never followed.
    let part_path = dir.join(format!(".selkies-upload-{hex}.part"));
    let final_path = dir.join(filename);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&part_path)
        .map_err(|e| format!("create temp part: {e}"))?;
    let mut guard = TempPartGuard::new(part_path.clone());
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("write temp part: {e}"))?;
    drop(file);
    std::fs::rename(&part_path, &final_path).map_err(|e| format!("atomic rename: {e}"))?;
    guard.disarm();
    Ok(final_path)
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            vals.push(0u8);
            continue;
        }
        if pad > 0 {
            return Err("invalid base64 padding".to_string());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return Err("invalid base64 character".to_string()),
        };
        vals.push(v);
    }
    if vals.len() % 4 != 0 || pad > 2 {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity((vals.len() / 4) * 3);
    for chunk in vals.as_chunks::<4>().0 {
        let n = (u32::from(chunk[0]) << 18)
            | (u32::from(chunk[1]) << 12)
            | (u32::from(chunk[2]) << 6)
            | u32::from(chunk[3]);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
        out.push((n & 0xFF) as u8);
    }
    for _ in 0..pad {
        out.pop();
    }
    Ok(out)
}

async fn screenshot(request: &Request, state: &Arc<ServerState>) -> Result<HttpResponse, ApiError> {
    let hub = &state.hub;
    let format = request
        .query
        .get("format")
        .map(|v| v.to_ascii_lowercase())
        .unwrap_or_else(|| "png".to_string());
    let is_jpeg = match format.as_str() {
        "png" => false,
        "jpeg" | "jpg" => true,
        _ => {
            return Err(ApiError::bad_request("format must be png or jpeg"));
        }
    };
    let quality = query_u32(request, "quality")?.unwrap_or(80);
    if !(1..=100).contains(&quality) {
        return Err(ApiError::bad_request("quality must be between 1 and 100"));
    }
    let console_idx = query_u32(request, "console_idx")?.unwrap_or(0);
    if console_idx != 0 {
        return Err(ApiError::bad_request(
            "screenshot only supports primary console_idx=0",
        ));
    }
    let scale = query_u32(request, "scale")?.unwrap_or(1);
    if !matches!(scale, 1 | 2 | 4) {
        return Err(ApiError::bad_request("scale must be one of 1, 2, or 4"));
    }
    let max_width = query_u32(request, "max_width")?;
    if let Some(mw) = max_width
        && !(1..=MAX_AUTOMATION_FRAME_DIM).contains(&mw)
    {
        return Err(ApiError::bad_request(format!(
            "max_width must be between 1 and {MAX_AUTOMATION_FRAME_DIM}"
        )));
    }
    let since_hash = request.query.get("since_hash").map(String::as_str);
    let if_none_match = request.headers.get("if-none-match").map(String::as_str);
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
    let Some((width, height, initial_seq)) = hub.dimensions_and_seq() else {
        return Err(ApiError::unavailable(
            "no framebuffer has been captured yet",
        ));
    };
    let crop = validate_crop(width, height, crop).map_err(ApiError::bad_request)?;
    let is_full_frame = crop == (0, 0, width, height);
    let content_type = if is_jpeg { "image/jpeg" } else { "image/png" };
    let cache_quality = if is_jpeg { quality as u8 } else { 0 };
    let changed_pct_str = format!("{:.2}", hub.last_changed_pct());

    // Compute deterministic SHA-256 frame hash BEFORE encoding so matching
    // `If-None-Match` or `since_hash` short-circuits with 304 Not Modified and
    // ZERO JPEG/PNG encode cost.
    let mut precomputed_snap: Option<FrameSnapshot> = None;
    let (hash_seq, frame_hash) = if is_full_frame {
        stream::frame_hash_async(state)
            .await?
            .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?
    } else {
        let snap = hub
            .snapshot_region(Some(crop))
            .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
        let seq = snap.frame_seq;
        let snap_for_hash = snap.clone();
        let hash = state
            .run_cpu_job(move || {
                sha256_frame_hex(
                    snap_for_hash.width,
                    snap_for_hash.height,
                    &snap_for_hash.pixels,
                )
            })
            .await?;
        precomputed_snap = Some(snap);
        (seq, hash)
    };
    let etag = format!("\"{frame_hash}\"");
    let unchanged = since_hash.is_some_and(|sh| stream::since_hash_matches(sh, &frame_hash))
        || if_none_match.is_some_and(|inm| stream::etag_matches(inm, &frame_hash));
    if unchanged {
        return Ok(HttpResponse {
            status: 304,
            content_type,
            body: ResponseBody::Owned(Vec::new()),
            extra_headers: vec![
                ("ETag".to_string(), etag),
                ("X-Frame-Hash".to_string(), frame_hash),
                ("X-Frame-Seq".to_string(), hash_seq.to_string()),
                ("X-Frame-Changed-Pct".to_string(), changed_pct_str),
                ("X-Cache".to_string(), "not-modified".to_string()),
            ],
        });
    }

    let eff_max_width = max_width.filter(|&mw| mw < crop.2.div_ceil(scale));
    let initial_key = ScreenshotCacheKey {
        frame_seq: if is_full_frame { hash_seq } else { initial_seq },
        crop,
        scale,
        max_width: eff_max_width,
        is_jpeg,
        quality: cache_quality,
    };
    if let Some(cached) = state.lookup_screenshot_cache(initial_key) {
        let scaled_w = crop.2.div_ceil(scale);
        let scaled_h = crop.3.div_ceil(scale);
        let (image_width, image_height) =
            stream::scaled_dims_for_max_width(scaled_w, scaled_h, eff_max_width);
        return Ok(HttpResponse {
            status: 200,
            content_type,
            body: ResponseBody::Shared(cached),
            extra_headers: vec![
                ("ETag".to_string(), etag),
                ("X-Frame-Hash".to_string(), frame_hash),
                ("X-Frame-Seq".to_string(), initial_key.frame_seq.to_string()),
                ("X-Frame-Width".to_string(), image_width.to_string()),
                ("X-Frame-Height".to_string(), image_height.to_string()),
                ("X-Frame-Changed-Pct".to_string(), changed_pct_str),
                ("X-Encode-Ms".to_string(), "0".to_string()),
                ("X-Cache".to_string(), "hit".to_string()),
            ],
        });
    }
    let snapshot = match precomputed_snap {
        Some(s) => s,
        None => hub
            .snapshot_region(Some(crop))
            .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?,
    };
    let scaled_w = snapshot.width.div_ceil(scale);
    let scaled_h = snapshot.height.div_ceil(scale);
    let (image_width, image_height) =
        stream::scaled_dims_for_max_width(scaled_w, scaled_h, eff_max_width);
    let frame_seq = snapshot.frame_seq;
    // Recompute hash if the framebuffer advanced between hash check and snapshot.
    let (frame_hash, etag) = if frame_seq != hash_seq {
        let snap_for_hash = snapshot.clone();
        let h = state
            .run_cpu_job(move || {
                sha256_frame_hex(
                    snap_for_hash.width,
                    snap_for_hash.height,
                    &snap_for_hash.pixels,
                )
            })
            .await?;
        if is_full_frame {
            hub.store_frame_hash(frame_seq, h.clone());
        }
        let e = format!("\"{h}\"");
        (h, e)
    } else {
        (frame_hash, etag)
    };
    let store_key = ScreenshotCacheKey {
        frame_seq,
        crop: (crop.0, crop.1, snapshot.width, snapshot.height),
        scale,
        max_width: eff_max_width,
        is_jpeg,
        quality: cache_quality,
    };
    if store_key != initial_key
        && let Some(cached) = state.lookup_screenshot_cache(store_key)
    {
        return Ok(HttpResponse {
            status: 200,
            content_type,
            body: ResponseBody::Shared(cached),
            extra_headers: vec![
                ("ETag".to_string(), etag),
                ("X-Frame-Hash".to_string(), frame_hash),
                ("X-Frame-Seq".to_string(), frame_seq.to_string()),
                ("X-Frame-Width".to_string(), image_width.to_string()),
                ("X-Frame-Height".to_string(), image_height.to_string()),
                ("X-Frame-Changed-Pct".to_string(), changed_pct_str),
                ("X-Encode-Ms".to_string(), "0".to_string()),
                ("X-Cache".to_string(), "hit".to_string()),
            ],
        });
    }
    let t_enc = Instant::now();
    let encoded = state
        .run_cpu_job(move || {
            if let Some(mw) = eff_max_width
                && scale == 1
            {
                let fmt = if is_jpeg {
                    stream::FrameFormat::Jpeg
                } else {
                    stream::FrameFormat::Png
                };
                return stream::encode_snapshot_frame(&snapshot, fmt, Some(mw), quality as u8)
                    .map(|(_, _, b)| b);
            }
            if let Some(mw) = eff_max_width {
                let (sw, sh, rgb) = extract_rgb_scaled(
                    snapshot.width,
                    snapshot.height,
                    &snapshot.pixels,
                    None,
                    scale,
                )?;
                // Convert scaled RGB back to BGRA for max_width bilinear resize.
                let mut bgra = vec![255u8; (sw as usize) * (sh as usize) * 4];
                for (src, dst) in rgb
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(bgra.as_chunks_mut::<4>().0.iter_mut())
                {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                }
                let (ow, oh, out_rgb) =
                    stream::resize_bgra_to_rgb_max_width(sw, sh, &bgra, Some(mw))?;
                return if is_jpeg {
                    encode_rgb_jpeg(ow, oh, &out_rgb, quality as u8)
                } else {
                    encode_rgb_png(ow, oh, &out_rgb)
                };
            }
            if is_jpeg {
                encode_jpeg(
                    snapshot.width,
                    snapshot.height,
                    &snapshot.pixels,
                    None,
                    scale,
                    quality as u8,
                )
            } else {
                encode_png(
                    snapshot.width,
                    snapshot.height,
                    &snapshot.pixels,
                    None,
                    scale,
                )
            }
        })
        .await?
        .map_err(ApiError::bad_request)?;
    let encode_ms = u64::try_from(t_enc.elapsed().as_millis()).unwrap_or(u64::MAX);
    let shared: Arc<[u8]> = Arc::from(encoded);
    state.store_screenshot_cache(store_key, Arc::clone(&shared));
    Ok(HttpResponse {
        status: 200,
        content_type,
        body: ResponseBody::Shared(shared),
        extra_headers: vec![
            ("ETag".to_string(), etag),
            ("X-Frame-Hash".to_string(), frame_hash),
            ("X-Frame-Seq".to_string(), frame_seq.to_string()),
            ("X-Frame-Width".to_string(), image_width.to_string()),
            ("X-Frame-Height".to_string(), image_height.to_string()),
            ("X-Frame-Changed-Pct".to_string(), changed_pct_str),
            ("X-Encode-Ms".to_string(), encode_ms.to_string()),
            ("X-Cache".to_string(), "miss".to_string()),
        ],
    })
}

fn parse_ui_scope(raw: Option<&str>) -> Result<UiScope, ApiError> {
    match raw.unwrap_or("active").trim().to_ascii_lowercase().as_str() {
        "" | "active" => Ok(UiScope::Active),
        "full" => Ok(UiScope::Full),
        other => Err(ApiError::bad_request(format!(
            "invalid scope {other:?} (expected active or full)"
        ))),
    }
}

async fn wait_stable_impl(
    hub: &FrameSnapshotHub,
    cpu_state: Option<&ServerState>,
    quiet_ms: u64,
    timeout_ms: u64,
    max_changed_ratio: f32,
    channel_tol: u8,
    region: Option<Rect>,
) -> Result<HostWaitStable, ApiError> {
    if quiet_ms > 30_000 || timeout_ms > 60_000 {
        return Err(ApiError::bad_request(
            "quiet_ms must be <= 30000 and timeout_ms <= 60000",
        ));
    }
    if !(0.0..=1.0).contains(&max_changed_ratio) || !max_changed_ratio.is_finite() {
        return Err(ApiError::bad_request(
            "max_changed_ratio must be in 0.0..=1.0",
        ));
    }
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
    hub.request_refresh(Duration::from_millis(500)).await;
    let mut changes = hub.change_tx.subscribe();
    let _ = changes.borrow_and_update();
    let mut prev = hub
        .snapshot_region(None)
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
    let mut quiet_since = tokio::time::Instant::now();
    let mut last_ratio = 0.0f32;

    loop {
        let now = tokio::time::Instant::now();
        let quiet_deadline = quiet_since + quiet;
        if now >= quiet_deadline {
            return Ok(HostWaitStable {
                stable: true,
                frame_seq: prev.frame_seq,
                changed_ratio: last_ratio,
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
        }
        if now >= deadline {
            return Ok(HostWaitStable {
                stable: false,
                frame_seq: prev.frame_seq,
                changed_ratio: last_ratio,
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            });
        }
        let wake_at = quiet_deadline.min(deadline);
        let frame_changed = tokio::select! {
            biased;
            res = changes.changed() => {
                if res.is_err() {
                    tokio::time::sleep_until(wake_at).await;
                    false
                } else {
                    *changes.borrow_and_update() != prev.frame_seq
                }
            }
            _ = tokio::time::sleep_until(wake_at) => false,
        };
        if !frame_changed && hub.frame_seq() == prev.frame_seq {
            continue;
        }
        if let Some(cur) = hub.snapshot_region(None)
            && cur.frame_seq != prev.frame_seq
        {
            let prev_w = prev.width;
            let prev_h = prev.height;
            let prev_px = Arc::clone(&prev.pixels);
            let cur_w = cur.width;
            let cur_h = cur.height;
            let cur_px = Arc::clone(&cur.pixels);
            let diff = if let Some(state) = cpu_state {
                state
                    .run_cpu_job(move || {
                        diff_bgra_tiles(
                            prev_w,
                            prev_h,
                            &prev_px,
                            cur_w,
                            cur_h,
                            &cur_px,
                            region,
                            channel_tol,
                        )
                    })
                    .await?
            } else {
                tokio::task::spawn_blocking(move || {
                    diff_bgra_tiles(
                        prev_w,
                        prev_h,
                        &prev_px,
                        cur_w,
                        cur_h,
                        &cur_px,
                        region,
                        channel_tol,
                    )
                })
                .await
                .map_err(|e| ApiError {
                    status: 500,
                    message: format!("automation worker task failed: {e}"),
                })?
            };
            last_ratio = diff.changed_ratio;
            if diff.changed_ratio > max_changed_ratio {
                quiet_since = tokio::time::Instant::now();
            }
            prev = cur;
        }
    }
}

async fn handle_ui_tree(
    state: &Arc<ServerState>,
    since: Option<u64>,
    scope: UiScope,
    limit: usize,
) -> Result<HttpResponse, ApiError> {
    state.hub.request_refresh(Duration::from_millis(500)).await;
    let Some((width, height, frame_seq)) = state.hub.dimensions_and_seq() else {
        return Err(ApiError::unavailable(
            "no framebuffer has been captured yet",
        ));
    };
    let mut eng = Arc::clone(&state.perception).lock_owned().await;
    if eng.is_current(frame_seq, width, height) {
        let resp = eng
            .build_ui_tree(since, scope, limit)
            .ok_or_else(|| ApiError::unavailable("perception state unavailable"))?;
        return Ok(json_response(
            200,
            serde_json::to_value(resp).expect("UiTreeResponse serializes"),
        ));
    }
    let snap = state
        .hub
        .snapshot_region(None)
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
    let resp = state
        .run_cpu_job(move || {
            eng.observe_snapshot(&snap).map_err(|e| ApiError {
                status: 500,
                message: e,
            })?;
            eng.build_ui_tree(since, scope, limit)
                .ok_or_else(|| ApiError::unavailable("perception state unavailable"))
        })
        .await??;
    Ok(json_response(
        200,
        serde_json::to_value(resp).expect("UiTreeResponse serializes"),
    ))
}

async fn handle_ui_tree_crop(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let epoch = request
        .query
        .get("epoch")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("query parameter epoch is required"))?;
    let rev = query_u32(request, "rev")?
        .map(u64::from)
        .ok_or_else(|| ApiError::bad_request("query parameter rev is required"))?;
    let ids: Vec<String> = request
        .query
        .get("ids")
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let pad = query_u32(request, "pad")?.unwrap_or(32);
    let max_edge = query_u32(request, "max_edge")?.unwrap_or(1024);
    let annotate = !matches!(
        request.query.get("annotate").map(String::as_str),
        Some("0" | "false" | "no")
    );
    let neutral_labels = !matches!(
        request.query.get("neutral_labels").map(String::as_str),
        Some("0" | "false" | "no")
    );
    let format = request
        .query
        .get("format")
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| "jpeg".to_string());
    let is_jpeg = match format.as_str() {
        "jpeg" | "jpg" => true,
        "png" => false,
        _ => return Err(ApiError::bad_request("format must be jpeg or png")),
    };
    let quality = query_u32(request, "quality")?.unwrap_or(80);
    if !(1..=100).contains(&quality) {
        return Err(ApiError::bad_request("quality must be between 1 and 100"));
    }

    let epoch_owned = epoch.to_string();
    let eng = Arc::clone(&state.perception).lock_owned().await;
    let t_enc = Instant::now();
    let content_type = if is_jpeg { "image/jpeg" } else { "image/png" };
    let (crop, body) = state
        .run_cpu_job(move || {
            let crop = eng
                .render_annotated_crop(
                    &epoch_owned,
                    rev,
                    &ids,
                    pad,
                    max_edge,
                    annotate,
                    neutral_labels,
                )
                .map_err(|e| {
                    let status = if e.contains("matched") || e.contains("not found") {
                        404
                    } else {
                        409
                    };
                    ApiError { status, message: e }
                })?;
            let body = if is_jpeg {
                encode_rgb_jpeg(crop.width, crop.height, &crop.rgb, quality as u8)
                    .map_err(ApiError::bad_request)?
            } else {
                encode_rgb_png(crop.width, crop.height, &crop.rgb).map_err(ApiError::bad_request)?
            };
            Ok::<_, ApiError>((crop, body))
        })
        .await??;
    let encode_ms = u64::try_from(t_enc.elapsed().as_millis()).unwrap_or(u64::MAX);
    let label_map_json = serde_json::to_string(&crop.label_map).unwrap_or_else(|_| "[]".into());
    Ok(HttpResponse {
        status: 200,
        content_type,
        body: ResponseBody::Owned(body),
        extra_headers: vec![
            ("X-Epoch".to_string(), crop.epoch),
            ("X-Rev".to_string(), crop.rev.to_string()),
            ("X-Frame-Width".to_string(), crop.width.to_string()),
            ("X-Frame-Height".to_string(), crop.height.to_string()),
            (
                "X-Crop-Rect".to_string(),
                format!(
                    "{},{},{},{}",
                    crop.crop_rect.x, crop.crop_rect.y, crop.crop_rect.w, crop.crop_rect.h
                ),
            ),
            ("X-Label-Map".to_string(), label_map_json),
            ("X-Encode-Ms".to_string(), encode_ms.to_string()),
        ],
    })
}

async fn handle_register_template(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let req: RegisterTemplateRequest = request.json()?;
    let (w, h, bgra): (u32, u32, Arc<[u8]>) = if let Some([x, y, w, h]) = req.rect {
        if w == 0 || h == 0 || w > MAX_TEMPLATE_DIM || h > MAX_TEMPLATE_DIM {
            return Err(ApiError::bad_request(format!(
                "template dimensions must be 1..={MAX_TEMPLATE_DIM}"
            )));
        }
        state.hub.request_refresh(Duration::from_millis(500)).await;
        let snap = state
            .hub
            .snapshot_region(Some((x, y, w, h)))
            .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
        (snap.width, snap.height, snap.pixels)
    } else if let (Some(w), Some(h), Some(b64)) = (req.width, req.height, req.bgra_base64) {
        if w == 0 || h == 0 || w > MAX_TEMPLATE_DIM || h > MAX_TEMPLATE_DIM {
            return Err(ApiError::bad_request(format!(
                "template dimensions must be 1..={MAX_TEMPLATE_DIM}"
            )));
        }
        let bytes = base64_decode(&b64).map_err(ApiError::bad_request)?;
        (w, h, Arc::from(bytes))
    } else {
        return Err(ApiError::bad_request(
            "provide either rect:[x,y,w,h] or width+height+bgra_base64",
        ));
    };
    let mut reg = state.templates.lock().await;
    reg.register_bgra(&req.id, w, h, &bgra)
        .map_err(ApiError::bad_request)?;
    Ok(json_response(
        200,
        json!({
            "ok": true,
            "id": req.id,
            "width": w,
            "height": h,
            "count": reg.len(),
        }),
    ))
}

async fn handle_find_template(
    request: &Request,
    state: &Arc<ServerState>,
) -> Result<HttpResponse, ApiError> {
    let req: FindTemplateRequest = request.json()?;
    state.hub.request_refresh(Duration::from_millis(500)).await;
    let snap = state
        .hub
        .snapshot_region(None)
        .ok_or_else(|| ApiError::unavailable("no framebuffer has been captured yet"))?;
    let frame_seq = snap.frame_seq;
    let t0 = Instant::now();
    let reg = Arc::clone(&state.templates).lock_owned().await;
    let id = req.id;
    let region = req.region.map(|[x, y, w, h]| Rect::new(x, y, w, h));
    let threshold = req.threshold.unwrap_or(0.85);
    let max_matches = req.max_matches.unwrap_or(5);
    let matches = state
        .run_cpu_job(move || {
            reg.find_template(
                snap.width,
                snap.height,
                &snap.pixels,
                &id,
                region,
                threshold,
                max_matches,
            )
        })
        .await?
        .map_err(ApiError::bad_request)?;
    let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(json_response(
        200,
        json!({
            "ok": true,
            "frame_seq": frame_seq,
            "elapsed_ms": elapsed_ms,
            "matches": matches,
        }),
    ))
}

impl AutomationHost for ServerState {
    fn vm_generation(&self) -> u64 {
        self.checkpoints
            .as_ref()
            .map(|c| c.vm_generation())
            .unwrap_or(0)
    }

    fn acquire_console_lock<'a>(
        &'a self,
        console_idx: u32,
    ) -> BoxFuture<'a, Result<OwnedMutexGuard<()>, HostError>> {
        Box::pin(async move {
            let lock = self
                .console_lock(console_idx)
                .map_err(|e| HostError::new("bad_request", e.message))?;
            Ok(lock.lock_owned().await)
        })
    }

    fn ui_tree<'a>(
        &'a self,
        console_idx: u32,
        since_rev: Option<u64>,
        scope: &'a str,
    ) -> BoxFuture<'a, Result<HostUiTree, HostError>> {
        Box::pin(async move {
            if console_idx != 0 {
                return Err(HostError::new(
                    "bad_request",
                    "ui_tree only supports primary console_idx=0",
                ));
            }
            let parsed_scope = parse_ui_scope(Some(scope))
                .map_err(|e| HostError::new("bad_request", e.message))?;
            self.hub.request_refresh(Duration::from_millis(500)).await;
            let snap = self
                .hub
                .snapshot_region(None)
                .ok_or_else(|| HostError::new("unavailable", "no framebuffer captured yet"))?;
            let mut eng = Arc::clone(&self.perception).lock_owned().await;
            let (ckpt, full, diff_tree) = self
                .run_cpu_job(move || {
                    let ckpt = eng
                        .observe_snapshot(&snap)
                        .map_err(|e| HostError::new("perception_error", e))?;
                    let full = eng.build_ui_tree(None, parsed_scope, 512).ok_or_else(|| {
                        HostError::new("unavailable", "perception state unavailable")
                    })?;
                    let diff_tree =
                        eng.build_ui_tree(since_rev, parsed_scope, 512)
                            .ok_or_else(|| {
                                HostError::new("unavailable", "perception state unavailable")
                            })?;
                    Ok::<_, HostError>((ckpt, full, diff_tree))
                })
                .await
                .map_err(|e| HostError::new("internal_error", e.message))??;
            let elements = full
                .upsert
                .into_iter()
                .map(|row| HostUiElement {
                    id: row.0,
                    role: row.1,
                    text: row.2,
                    box_rect: [
                        row.3[0] as i32,
                        row.3[1] as i32,
                        row.3[2] as i32,
                        row.3[3] as i32,
                    ],
                    flags: u32::from(row.4),
                    known_flags: u32::from(row.5),
                    ocr_conf: row.6,
                    vis_conf: row.7,
                    track_conf: row.8,
                    parent: row.9,
                })
                .collect();
            let diff = serde_json::to_value(&diff_tree).unwrap_or(Value::Null);
            Ok(HostUiTree {
                epoch: ckpt.epoch,
                rev: ckpt.rev,
                screen_hash: ckpt.screen_hash,
                state_hash: ckpt.state_hash,
                elements,
                diff,
            })
        })
    }

    fn click<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        button: &'a str,
        count: u8,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.click_opt(console_idx, x, y, button, count, None)
    }

    fn click_opt<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        button: &'a str,
        count: u8,
        humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(
                    &mut cursor,
                    &self.hub,
                    Action::Click(MouseClickRequest {
                        console_idx,
                        x: Some(x.max(0) as u32),
                        y: Some(y.max(0) as u32),
                        button: Some(button.to_string()),
                        count: Some(u32::from(count)),
                        hold_ms: if humanize == Some(true) {
                            None
                        } else {
                            Some(20)
                        },
                        humanize,
                        expected_frame: None,
                        region_tol: None,
                        settle: None,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }

    fn move_mouse<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.move_mouse_opt(console_idx, x, y, None)
    }

    fn move_mouse_opt<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(
                    &mut cursor,
                    &self.hub,
                    Action::Move(MouseMoveRequest {
                        console_idx,
                        x: x.max(0) as u32,
                        y: y.max(0) as u32,
                        steps: 1,
                        duration_ms: 0,
                        humanize,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }

    fn drag<'a>(
        &'a self,
        console_idx: u32,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: &'a str,
        steps: u16,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.drag_opt(console_idx, from_x, from_y, to_x, to_y, button, steps, None)
    }

    fn drag_opt<'a>(
        &'a self,
        console_idx: u32,
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        button: &'a str,
        steps: u16,
        humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(
                    &mut cursor,
                    &self.hub,
                    Action::Drag(MouseDragRequest {
                        console_idx,
                        from: [from_x.max(0) as u32, from_y.max(0) as u32],
                        to: [to_x.max(0) as u32, to_y.max(0) as u32],
                        button: Some(button.to_string()),
                        steps: u32::from(steps.clamp(1, 256)),
                        duration_ms: 80,
                        humanize,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }

    fn scroll<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.scroll_opt(console_idx, x, y, dx, dy, None)
    }

    fn scroll_opt<'a>(
        &'a self,
        console_idx: u32,
        x: i32,
        y: i32,
        dx: i32,
        dy: i32,
        humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(
                    &mut cursor,
                    &self.hub,
                    Action::Scroll(MouseScrollRequest {
                        console_idx,
                        x: Some(x.max(0) as u32),
                        y: Some(y.max(0) as u32),
                        dx: Some(dx),
                        dy: Some(dy),
                        humanize,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }

    fn key<'a>(
        &'a self,
        console_idx: u32,
        key: &'a str,
        action: &'a str,
        modifiers: &'a [String],
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.key_opt(console_idx, key, action, modifiers, None)
    }

    fn key_opt<'a>(
        &'a self,
        console_idx: u32,
        key: &'a str,
        action: &'a str,
        modifiers: &'a [String],
        humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(
                    &mut cursor,
                    &self.hub,
                    Action::Key(KeyboardKeyRequest {
                        console_idx,
                        key: key.to_string(),
                        action: action.to_string(),
                        modifiers: modifiers.to_vec(),
                        hold_ms: if humanize == Some(true) {
                            None
                        } else {
                            Some(20)
                        },
                        humanize,
                        expected_frame: None,
                        region_tol: None,
                        settle: None,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }

    fn type_text<'a>(
        &'a self,
        console_idx: u32,
        text: &'a str,
        paste: bool,
        key_delay_ms: u64,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        self.type_text_opt(console_idx, text, paste, key_delay_ms, None)
    }

    fn type_text_opt<'a>(
        &'a self,
        console_idx: u32,
        text: &'a str,
        paste: bool,
        key_delay_ms: u64,
        humanize: Option<bool>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(
                    &mut cursor,
                    &self.hub,
                    Action::Type(KeyboardTypeRequest {
                        console_idx,
                        text: text.to_string(),
                        key_delay_ms,
                        hold_ms: None,
                        paste,
                        paste_shortcut: None,
                        paste_fallback: None,
                        humanize,
                        expected_frame: None,
                        region_tol: None,
                        settle: None,
                    }),
                )
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }

    fn clipboard_set<'a>(
        &'a self,
        text: Option<&'a str>,
        image_png: Option<&'a [u8]>,
    ) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let ev = match (text, image_png) {
                (Some(t), None) => ClipboardEvent::Grab {
                    selection: CLIPBOARD_SELECTION_CLIPBOARD,
                    text: t.to_string(),
                },
                (None, Some(png)) => ClipboardEvent::GrabPng {
                    selection: CLIPBOARD_SELECTION_CLIPBOARD,
                    png: png.to_vec(),
                },
                _ => {
                    return Err(HostError::new(
                        "bad_request",
                        "provide exactly one of text or image_png",
                    ));
                }
            };
            validate_clipboard_event(&ev).map_err(|e| HostError::new("bad_request", e))?;
            self.hub
                .send_clipboard(ev)
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("clipboard_unavailable", e))
        })
    }

    fn clipboard_get<'a>(&'a self) -> BoxFuture<'a, Result<HostClipboard, HostError>> {
        Box::pin(async move {
            let snap = self.hub.clipboard_snapshot();
            let mime = if snap.png.is_some() {
                Some("image/png".to_string())
            } else if snap.text.is_some() {
                Some("text/plain;charset=utf-8".to_string())
            } else {
                None
            };
            Ok(HostClipboard {
                text: snap.text,
                image_png_base64: snap.png.as_deref().map(base64_encode),
                mime,
            })
        })
    }

    fn upload_file<'a>(
        &'a self,
        filename: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<HostUploadResult, HostError>> {
        Box::pin(async move {
            let dir = self
                .config
                .upload_dir
                .as_deref()
                .ok_or_else(|| HostError::new("upload_disabled", "file upload is disabled"))?;
            let clean = sanitize_upload_filename(filename)
                .map_err(|e| HostError::new("invalid_filename", e))?;
            if bytes.len() > MAX_UPLOAD_BODY_BYTES {
                return Err(HostError::new(
                    "payload_too_large",
                    "upload exceeds 8 MiB limit",
                ));
            }
            let dir_owned = dir.to_path_buf();
            let clean_owned = clean.clone();
            let data_owned = bytes.to_vec();
            let len = data_owned.len();
            let digest = self
                .run_cpu_job(move || {
                    atomic_write_upload(&dir_owned, &clean_owned, &data_owned)?;
                    Ok::<_, String>(sha256_hex(&data_owned))
                })
                .await
                .map_err(|e| HostError::new("upload_failed", e.message))?
                .map_err(|e| HostError::new("upload_failed", e))?;
            Ok(HostUploadResult {
                filename: clean,
                bytes: len,
                sha256: Some(digest),
            })
        })
    }

    fn wait_change<'a>(
        &'a self,
        _console_idx: u32,
        _since_seq: Option<u64>,
        timeout_ms: u64,
        threshold_pixels: u32,
    ) -> BoxFuture<'a, Result<HostWaitChange, HostError>> {
        Box::pin(async move {
            let res = self
                .hub
                .wait_change(None, timeout_ms, threshold_pixels.max(1), 1)
                .await
                .map_err(|e| HostError::new("wait_change_failed", e))?;
            Ok(HostWaitChange {
                changed: res.changed,
                frame_seq: res.frame_seq,
                changed_pixels: res.changed_pixels,
                elapsed_ms: res.elapsed_ms,
            })
        })
    }

    fn wait_stable<'a>(
        &'a self,
        _console_idx: u32,
        quiet_ms: u64,
        timeout_ms: u64,
        max_changed_ratio: f32,
    ) -> BoxFuture<'a, Result<HostWaitStable, HostError>> {
        Box::pin(async move {
            wait_stable_impl(
                &self.hub,
                Some(self),
                quiet_ms,
                timeout_ms,
                max_changed_ratio,
                6,
                None,
            )
            .await
            .map_err(|e| HostError::new("wait_stable_failed", e.message))
        })
    }

    fn find_template<'a>(
        &'a self,
        _console_idx: u32,
        name: &'a str,
        threshold_milli: u16,
        max_matches: usize,
        region: Option<[i32; 4]>,
    ) -> BoxFuture<'a, Result<Vec<HostTemplateMatch>, HostError>> {
        Box::pin(async move {
            self.hub.request_refresh(Duration::from_millis(500)).await;
            let snap = self
                .hub
                .snapshot_region(None)
                .ok_or_else(|| HostError::new("unavailable", "no framebuffer captured yet"))?;
            let reg = Arc::clone(&self.templates).lock_owned().await;
            let rect = region.map(|[x, y, w, h]| {
                Rect::new(
                    x.max(0) as u32,
                    y.max(0) as u32,
                    w.max(0) as u32,
                    h.max(0) as u32,
                )
            });
            let name_owned = name.to_string();
            let matches = self
                .run_cpu_job(move || {
                    reg.find_template(
                        snap.width,
                        snap.height,
                        &snap.pixels,
                        &name_owned,
                        rect,
                        f32::from(threshold_milli) / 1000.0,
                        max_matches,
                    )
                })
                .await
                .map_err(|e| HostError::new("internal_error", e.message))?
                .map_err(|e| HostError::new("template_error", e))?;
            Ok(matches
                .into_iter()
                .map(|m| HostTemplateMatch {
                    x: m.x as i32,
                    y: m.y as i32,
                    w: m.w as i32,
                    h: m.h as i32,
                    score_milli: m.score_milli,
                })
                .collect())
        })
    }

    fn release_all<'a>(&'a self, _console_idx: u32) -> BoxFuture<'a, Result<(), HostError>> {
        Box::pin(async move {
            let mut cursor = self.input.cursor.lock().await;
            self.input
                .execute(&mut cursor, &self.hub, Action::ReleaseAll)
                .await
                .map(|_| ())
                .map_err(|e| HostError::new("input_error", e.message))
        })
    }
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
                b"IDAT" => {
                    idat = Some(
                        miniz_oxide::inflate::decompress_to_vec_zlib(&png[data_start..data_end])
                            .expect("valid zlib IDAT"),
                    )
                }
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
        assert_eq!(&*roi.pixels, &[20, 21, 22, 0, 23, 24, 25, 0]);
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
        assert_eq!(&*hub.snapshot().unwrap().pixels, &[1, 2, 3, 0, 4, 5, 6, 0]);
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
            lease: None,
        });
        file.write_all_at(&[9, 10, 11, 0], 68).unwrap();
        tap.observe(&DisplayEvent::UpdateMap {
            console_idx: 0,
            x: 1,
            y: 0,
            width: 1,
            height: 1,
        });
        assert_eq!(
            &*hub.snapshot().unwrap().pixels,
            &[1, 2, 3, 0, 9, 10, 11, 0]
        );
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
        assert_eq!(&*hub.snapshot().unwrap().pixels, &[30, 31, 32, 0]);
        assert_eq!(hub.frame_seq(), 4);
    }

    #[tokio::test]
    async fn demand_driven_fastframe_automation_tap_is_zero_copy_when_idle_and_refreshes_on_request()
     {
        let dir = TestDir::new("sqsh-demand");
        let path = dir.path.join("sqsh.bin");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        // Two 2x1 tightly-packed BGRA frames at offsets 64 and 128.
        file.write_all_at(&[10, 20, 30, 0, 40, 50, 60, 0], 64)
            .unwrap();
        file.write_all_at(&[70, 80, 90, 0, 100, 110, 120, 0], 128)
            .unwrap();

        let hub = Arc::new(FrameSnapshotHub::new());
        let mut tap = DisplayAutomationTap::new_demand_driven(Arc::clone(&hub), 0);
        let gen0 = hub.damage_gen();

        // Observing ScanoutMap + 100 UpdateMaps when `:9090` is idle must NOT
        // materialize or copy a single frame (`frame_seq() == 0`), only bump damage_gen!
        tap.observe(&DisplayEvent::ScanoutMap {
            console_idx: 0,
            fd: file.try_clone().unwrap().into(),
            backing_id: (42, 99),
            offset: 64,
            width: 2,
            height: 1,
            stride: 8,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            damage: None,
            lease: None,
        });
        for _ in 0..100 {
            tap.observe(&DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 2,
                height: 1,
            });
        }
        assert_eq!(
            hub.frame_seq(),
            0,
            "idle demand-driven tap must perform 0 snapshot copies"
        );
        assert!(hub.damage_gen() >= gen0 + 101);

        // When `:9090` requests a screenshot, request_refresh reads on-demand!
        hub.request_refresh(Duration::from_millis(200)).await;
        assert_eq!(hub.frame_seq(), 1);
        assert_eq!(
            &*hub.snapshot().unwrap().pixels,
            &[10, 20, 30, 0, 40, 50, 60, 0]
        );

        // Second request_refresh with no new damage is a zero-copy cache hit!
        hub.request_refresh(Duration::from_millis(200)).await;
        assert_eq!(hub.frame_seq(), 1);

        // Slot flip to offset 128 updates metadata lazily; next request_refresh gets new slot!
        tap.observe(&DisplayEvent::ScanoutMap {
            console_idx: 0,
            fd: file.try_clone().unwrap().into(),
            backing_id: (42, 99),
            offset: 128,
            width: 2,
            height: 1,
            stride: 8,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            damage: None,
            lease: None,
        });
        assert_eq!(hub.frame_seq(), 1, "slot flip stays lazy until requested");
        hub.request_refresh(Duration::from_millis(200)).await;
        assert_eq!(hub.frame_seq(), 2);
        assert_eq!(
            &*hub.snapshot().unwrap().pixels,
            &[70, 80, 90, 0, 100, 110, 120, 0]
        );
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
        assert_eq!(plan[0], (35, true, 'H'));
        assert_eq!(plan[1], (18, false, 'e'));
        assert_eq!(plan[5], (51, false, ','));
        assert_eq!(plan[6], (57, false, ' '));
        assert_eq!(plan[7], (17, true, 'W'));
        assert_eq!(plan[12], (2, true, '!'));
        assert_eq!(plan[13], (28, false, '\n'));
        for byte in 0x20..=0x7Eu8 {
            let text = String::from(char::from(byte));
            assert_eq!(ascii_type_plan(&text).unwrap().len(), 1, "ASCII {byte:#x}");
        }
        assert_eq!(ascii_type_plan("\t").unwrap(), vec![(15, false, '\t')]);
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
            allow_remote: false,
            backend: Backend::DBus,
            default_input_transport: "qemu-dbus",
            display_width: 4,
            display_height: 4,
            upload_dir: None,
            ocr_model_dir: None,
            enable_serial: false,
            enable_ui_tools: false,
            file_transfers: FileTransferMode::None,
            file_transfer_dir: PathBuf::from("/transfer"),
            media_dirs: Vec::new(),
            qmp_socket: None,
            qga_socket: None,
            checkpoints_enabled: false,
            input_style: InputStyle::Deterministic,
        }
    }

    fn test_state(
        config: AutomationServerConfig,
        hub: Arc<FrameSnapshotHub>,
    ) -> (Arc<ServerState>, mpsc::Receiver<InputEvent>) {
        let (input_tx, input_rx) = mpsc::channel(256);
        (
            Arc::new(ServerState::new(config, hub, input_tx, None, None)),
            input_rx,
        )
    }

    #[tokio::test]
    async fn serial_routes_are_disabled_by_default_and_fail_closed_without_token() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let (state_disabled, _rx) = test_state(test_config(None, Some("tok")), Arc::clone(&hub));
        let req = Request {
            method: "GET".to_string(),
            path: "/v1/serial/status".to_string(),
            query: HashMap::new(),
            headers: HashMap::from([("authorization".to_string(), "Bearer tok".to_string())]),
            body: Vec::new(),
            keep_alive: false,
        };
        let resp = route_request(req, &state_disabled).await;
        assert_eq!(resp.status, 404);

        // Enabled but missing Bearer header -> 401 Unauthorized.
        let mut cfg = test_config(None, Some("secret-token"));
        cfg.enable_serial = true;
        let serial = Arc::new(SerialConsoleManager::new(true));
        let (input_tx, _rx2) = mpsc::channel(16);
        let state = Arc::new(ServerState::new(cfg, hub, input_tx, None, Some(serial)));
        let unauth = Request {
            method: "GET".to_string(),
            path: "/v1/serial/status".to_string(),
            query: HashMap::new(),
            headers: HashMap::new(),
            body: Vec::new(),
            keep_alive: false,
        };
        let resp = route_request(unauth, &state).await;
        assert_eq!(resp.status, 401);
    }

    #[tokio::test]
    async fn serial_http_lifecycle_lease_read_write_break_and_alias() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut cfg = test_config(None, Some("serial-tok"));
        cfg.enable_serial = true;
        let serial = Arc::new(SerialConsoleManager::new(true));
        let (host_stream, mut guest_stream) = tokio::net::UnixStream::pair().unwrap();
        let (sd_tx, mut sd_rx) = watch::channel(false);
        let (break_tx, mut break_rx) = mpsc::channel(4);

        let s_clone = Arc::clone(&serial);
        let session = tokio::spawn(async move {
            let _ = s_clone
                .run_session(
                    "org.qemu.console.serial.0".to_string(),
                    host_stream,
                    Some(break_tx),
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

        let (input_tx, _rx) = mpsc::channel(32);
        let state = Arc::new(ServerState::new(cfg, hub, input_tx, None, Some(serial)));
        let auth_hdr =
            || HashMap::from([("authorization".to_string(), "Bearer serial-tok".to_string())]);

        // 1. GET /api/v1/serial/status (alias check)
        let st_resp = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/serial/status".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(st_resp.status, 200);
        let st_json: Value = serde_json::from_slice(&st_resp.body).unwrap();
        assert_eq!(st_json["attached"], true);
        assert_eq!(st_json["chardev"], "org.qemu.console.serial.0");

        // 1b. GET /api/v1/health & /api/v1/capabilities
        let cap_resp = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/capabilities".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(cap_resp.status, 200);
        let cap_json: Value = serde_json::from_slice(&cap_resp.body).unwrap();
        assert_eq!(cap_json["serial_enabled"], true);
        assert_eq!(cap_json["serial_attached"], true);
        assert_eq!(cap_json["files_enabled"], false);

        // 2. POST /v1/serial/lease + conflict check
        let lease_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/v1/serial/lease".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: serde_json::to_vec(&json!({"owner": "agent-1", "ttl_ms": 30000})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(lease_resp.status, 200);
        let lease_json: Value = serde_json::from_slice(&lease_resp.body).unwrap();
        let lease_id = lease_json["lease_id"].as_str().unwrap().to_string();

        // Status must NOT leak lease_id (security invariant).
        let st2_resp = route_request(
            Request {
                method: "GET".to_string(),
                path: "/v1/serial/status".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        let st2_json: Value = serde_json::from_slice(&st2_resp.body).unwrap();
        assert_eq!(st2_json["lease"]["owner"], "agent-1");
        assert!(st2_json["lease"].get("lease_id").is_none());

        let conflict = route_request(
            Request {
                method: "POST".to_string(),
                path: "/v1/serial/lease".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: serde_json::to_vec(&json!({"owner": "agent-2"})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(conflict.status, 409);

        // 3. POST /v1/serial/write + guest receives + replies -> GET /v1/serial/read
        let w_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/v1/serial/write".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: serde_json::to_vec(&json!({"lease_id": lease_id, "text": "ping\n"})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(w_resp.status, 200);
        let mut gbuf = [0u8; 32];
        let gn = guest_stream.read(&mut gbuf).await.unwrap();
        assert_eq!(&gbuf[..gn], b"ping\n");
        guest_stream.write_all(b"pong\n").await.unwrap();

        let r_resp = route_request(
            Request {
                method: "GET".to_string(),
                path: "/v1/serial/read".to_string(),
                query: HashMap::from([
                    ("since".to_string(), "0".to_string()),
                    ("wait_ms".to_string(), "2000".to_string()),
                ]),
                headers: auth_hdr(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_resp.status, 200);
        let r_json: Value = serde_json::from_slice(&r_resp.body).unwrap();
        assert_eq!(r_json["text"], "pong\n");

        // 4. POST /v1/serial/break
        let brk_responder = tokio::spawn(async move {
            if let Some(reply) = break_rx.recv().await {
                let _ = reply.send(Ok(()));
            }
        });
        let brk_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/v1/serial/break".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: serde_json::to_vec(&json!({"lease_id": lease_id})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(brk_resp.status, 200);
        brk_responder.await.unwrap();

        // 5. DELETE /v1/serial/lease
        let del_resp = route_request(
            Request {
                method: "DELETE".to_string(),
                path: "/v1/serial/lease".to_string(),
                query: HashMap::new(),
                headers: auth_hdr(),
                body: serde_json::to_vec(&json!({"lease_id": lease_id})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(del_resp.status, 200);
        let del_json: Value = serde_json::from_slice(&del_resp.body).unwrap();
        assert_eq!(del_json["released"], true);

        let _ = sd_tx.send(true);
        let _ = session.await;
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
            keep_alive: false,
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
            keep_alive: false,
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

    #[tokio::test]
    async fn keep_alive_reuses_single_tcp_connection_and_honors_close() {
        let hub = Arc::new(FrameSnapshotHub::new());
        hub.update_full_bgra(8, 8, 32, &[0x40u8; 256]).unwrap();
        let (state, _rx) = test_state(test_config(None, Some("tok123")), hub);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let server = tokio::spawn(run_tcp_listener(listener, state, sd_rx));

        let mut stream = TcpStream::connect(addr).await.unwrap();
        // Send two pipelined/sequential requests on the SAME TCP connection.
        let req1 = "GET /api/v1/info HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok123\r\nConnection: keep-alive\r\n\r\n";
        let req2 = "GET /api/v1/info HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok123\r\nConnection: close\r\n\r\n";
        stream.write_all(req1.as_bytes()).await.unwrap();
        stream.write_all(req2.as_bytes()).await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert_eq!(text.matches("HTTP/1.1 200 OK").count(), 2);
        assert!(text.contains("Connection: keep-alive"));
        assert!(text.contains("Connection: close"));

        sd_tx.send(true).unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn jpeg_and_compressed_png_screenshots_and_headers() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let bgra = vec![0x7Au8; 64 * 64 * 4];
        hub.update_full_bgra(64, 64, 256, &bgra).unwrap();
        let (state, _rx) = test_state(test_config(None, None), hub);

        let png_req = Request {
            method: "GET".to_string(),
            path: "/api/v1/screenshot".to_string(),
            query: HashMap::from([("format".to_string(), "png".to_string())]),
            headers: HashMap::new(),
            body: Vec::new(),
            keep_alive: false,
        };
        let png_resp = route_request(png_req, &state).await;
        assert_eq!(png_resp.status, 200);
        assert_eq!(png_resp.content_type, "image/png");
        // Zlib-compressed solid 64x64 PNG must be tiny (<512 B vs >12 KB raw).
        assert!(png_resp.body.len() < 512);
        assert!(
            png_resp
                .extra_headers
                .iter()
                .any(|(k, _)| k == "X-Encode-Ms")
        );

        let jpg_req = Request {
            method: "GET".to_string(),
            path: "/api/v1/screenshot".to_string(),
            query: HashMap::from([
                ("format".to_string(), "jpeg".to_string()),
                ("quality".to_string(), "80".to_string()),
            ]),
            headers: HashMap::new(),
            body: Vec::new(),
            keep_alive: false,
        };
        let jpg_resp = route_request(jpg_req, &state).await;
        assert_eq!(jpg_resp.status, 200);
        assert_eq!(jpg_resp.content_type, "image/jpeg");
        assert_eq!(&jpg_resp.body[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpg_resp.body[jpg_resp.body.len() - 2..], &[0xFF, 0xD9]);
    }

    #[tokio::test]
    async fn clipboard_upload_and_paste_type_into_endpoints() {
        let hub = Arc::new(FrameSnapshotHub::new());
        hub.update_full_bgra(16, 16, 64, &[0x11u8; 1024]).unwrap();
        let (clip_tx, mut clip_rx) = mpsc::channel(8);
        hub.set_clipboard_tx(Some(clip_tx));

        let tmp_dir =
            std::env::temp_dir().join(format!("selkies-auto-upload-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let mut cfg = test_config(None, None);
        cfg.upload_dir = Some(tmp_dir.clone());
        let (state, mut input_rx) = test_state(cfg, Arc::clone(&hub));

        // POST /api/v1/clipboard + GET /api/v1/clipboard
        let set_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/clipboard".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"text":"hello-v16"}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(set_resp.status, 200);
        assert!(matches!(
            clip_rx.try_recv(),
            Ok(ClipboardEvent::Grab { text, .. }) if text == "hello-v16"
        ));
        let get_resp = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/clipboard".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        let get_json: Value = serde_json::from_slice(&get_resp.body).unwrap();
        assert_eq!(get_json["available"], true);
        assert_eq!(get_json["text"], "hello-v16");

        // type_into with paste=true uses clipboard + Ctrl+V
        let paste_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"text":"fast-paste","paste":true}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(paste_resp.status, 200);
        let paste_json: Value = serde_json::from_slice(&paste_resp.body).unwrap();
        assert_eq!(paste_json["method"], "clipboard_paste");
        assert!(matches!(
            input_rx.try_recv(),
            Ok(InputEvent::Key {
                evdev_code: 29,
                pressed: true
            })
        ));

        // POST /api/v1/upload atomic write + traversal rejection
        let payload = b"atomic-upload-payload";
        let up_body = json!({
            "filename": "report.txt",
            "content_base64": base64_encode(payload),
        });
        let up_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/upload".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&up_body).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(up_resp.status, 200);
        assert_eq!(std::fs::read(tmp_dir.join("report.txt")).unwrap(), payload);

        let bad_up = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/upload".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"filename":"../escape.txt","content_base64":"AA=="}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bad_up.status, 400);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn wait_stable_ui_tree_crop_templates_and_plan_e2e() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut bgra = vec![24u8; 128 * 96 * 4];
        // Draw a bright 32x24 box at (20, 20) so geometry & template matching find it.
        for y in 20..44u32 {
            for x in 20..52u32 {
                let i = (y * 128 + x) as usize * 4;
                bgra[i..i + 4].copy_from_slice(&[240, 240, 240, 255]);
            }
        }
        hub.update_full_bgra(128, 96, 128 * 4, &bgra).unwrap();
        let (state, mut input_rx) = test_state(test_config(None, None), hub);

        // 1. wait-stable
        let ws = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/wait-stable".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"quiet_ms":20,"timeout_ms":500}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(ws.status, 200);
        let ws_json: Value = serde_json::from_slice(&ws.body).unwrap();
        assert_eq!(ws_json["stable"], true);

        // 2. ui-tree + revision-bound annotated crop
        let ut = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/ui-tree".to_string(),
                query: HashMap::from([("format".to_string(), "compact".to_string())]),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(ut.status, 200);
        let ut_json: Value = serde_json::from_slice(&ut.body).unwrap();
        assert_eq!(ut_json["schema"], "ui.1");
        let epoch = ut_json["epoch"].as_str().unwrap().to_string();
        let rev = ut_json["rev"].as_u64().unwrap().to_string();

        let crop = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/ui-tree/crop".to_string(),
                query: HashMap::from([
                    ("epoch".to_string(), epoch),
                    ("rev".to_string(), rev),
                    ("format".to_string(), "jpeg".to_string()),
                ]),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(crop.status, 200);
        assert_eq!(crop.content_type, "image/jpeg");
        assert_eq!(&crop.body[..2], &[0xFF, 0xD8]);

        // 3. register template from rect + find-template
        let reg = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/templates".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"id":"box","rect":[16,16,40,32]}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(reg.status, 200);
        let found = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/find-template".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"id":"box","threshold":0.9}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(found.status, 200);
        let found_json: Value = serde_json::from_slice(&found.body).unwrap();
        assert!(!found_json["matches"].as_array().unwrap().is_empty());

        // 4. POST /api/v1/plan with console_idx routing
        let plan = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/plan".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: br#"{"steps":[{"op":"click","x":30,"y":30,"console_idx":1}]}"#.to_vec(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(plan.status, 200);
        let plan_json: Value = serde_json::from_slice(&plan.body).unwrap();
        assert_eq!(plan_json["status"], "completed");
        assert!(matches!(
            input_rx.try_recv(),
            Ok(InputEvent::PointerMotionAbs { console_idx: 1, .. })
        ));
    }

    #[tokio::test]
    async fn phase2_hardening_http_upload_clipboard_and_damage_gen() {
        // P1-1: loopback Host & Origin validation
        assert!(is_loopback_host_header("127.0.0.1:9090"));
        assert!(is_loopback_host_header("localhost:9090"));
        assert!(is_loopback_host_header("[::1]:9090"));
        assert!(!is_loopback_host_header("evil.example.com:9090"));
        assert!(!is_loopback_host_header("203.0.113.5:9090"));
        assert!(is_loopback_origin_header("http://127.0.0.1:9090"));
        assert!(!is_loopback_origin_header("https://evil.example.com"));

        // P1-1: reject non-digit Content-Length (+5) and duplicate Host
        let raw_plus = b"POST /api/v1/info HTTP/1.1\r\nHost: 127.0.0.1:9090\r\nContent-Length: +5\r\n\r\nhello";
        let mut cursor = std::io::Cursor::new(raw_plus.as_slice());
        let mut buf = Vec::new();
        assert!(
            read_request_inner(&mut cursor, &mut buf, None, true)
                .await
                .is_err()
        );

        let raw_rebind = b"GET /api/v1/info HTTP/1.1\r\nHost: attacker.example:9090\r\n\r\n";
        let mut cursor = std::io::Cursor::new(raw_rebind.as_slice());
        let mut buf = Vec::new();
        let err = read_request_inner(&mut cursor, &mut buf, None, true)
            .await
            .unwrap_err();
        assert_eq!(err.status, 403);

        // P1-2: control characters rejected in upload filename & no internal "path" leaked
        assert!(sanitize_upload_filename("bad\x07name.txt").is_err());
        assert!(sanitize_upload_filename("bad\x7fname.txt").is_err());
        assert_eq!(sanitize_upload_filename("good.txt").unwrap(), "good.txt");

        // P1-3: centralized clipboard validation rejects invalid PNG magic & oversized text
        let hub = Arc::new(FrameSnapshotHub::new());
        hub.record_guest_clipboard(&ClipboardEvent::GrabPng {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            png: b"not-a-png".to_vec(),
        });
        assert!(hub.clipboard_snapshot().png.is_none());

        // P2-1: atomic (damage_gen, captured_gen) short-circuits idle on-demand refresh
        // and preserves mid-capture damage.
        let notify = Arc::new(Notify::new());
        let dmabuf_hub = FrameSnapshotHub::with_on_demand_refresh(Arc::clone(&notify));
        assert!(dmabuf_hub.has_pending_damage());
        let start_gen = dmabuf_hub.damage_gen();
        dmabuf_hub
            .update_full_bgra_owned(2, 2, vec![10u8; 16])
            .unwrap();
        // Zero-copy Arc<[u8]> snapshot (P2-2)
        let s1 = dmabuf_hub.snapshot().unwrap();
        let s2 = dmabuf_hub.snapshot().unwrap();
        assert!(Arc::ptr_eq(&s1.pixels, &s2.pixels));
        dmabuf_hub.mark_captured(start_gen);
        assert!(dmabuf_hub.is_on_demand_fresh());
        let t0 = Instant::now();
        dmabuf_hub.request_refresh(Duration::from_millis(200)).await;
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "fresh on-demand hub must short-circuit request_refresh without waiting"
        );
        // Mid-capture damage: start_gen = 2, concurrent damage -> 3, mark_captured(2) stays dirty!
        let g2 = dmabuf_hub.mark_damage();
        assert!(dmabuf_hub.has_pending_damage());
        let _g3 = dmabuf_hub.mark_damage();
        dmabuf_hub.mark_captured(g2);
        assert!(
            dmabuf_hub.has_pending_damage(),
            "mid-capture damage must not be cleared by older start_gen"
        );

        // P2-3: native BGRA JPEG fast path & fused single-buffer PNG
        let jpeg = encode_jpeg(2, 2, &s1.pixels, None, 1, 80).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        let png = encode_png(2, 2, &s1.pixels, None, 1).unwrap();
        assert_eq!(&png[..8], PNG_MAGIC);
    }

    #[test]
    fn update_rect_and_full_bgra_mutate_in_place_when_sole_owner_and_cow_when_shared() {
        let hub = FrameSnapshotHub::new();
        let initial = vec![10u8; 4 * 4 * 4];
        hub.update_full_bgra(4, 4, 16, &initial).unwrap();

        // Capture pointer address while sole owner, then drop the snapshot so refcount returns to 1.
        let addr_before = {
            let s = hub.snapshot().unwrap();
            s.pixels.as_ptr() as usize
        };

        // Sole-owner dirty rect must mutate in place (same backing allocation, seq incremented).
        let patch = [200u8, 100, 50, 255];
        hub.update_rect_bgra(1, 1, 1, 1, 4, &patch).unwrap();
        let addr_after_rect = {
            let s = hub.snapshot().unwrap();
            assert_eq!(s.frame_seq, 2);
            let off = (4 + 1) * 4;
            assert_eq!(&s.pixels[off..off + 4], &patch);
            s.pixels.as_ptr() as usize
        };
        assert_eq!(
            addr_before, addr_after_rect,
            "sole-owner update_rect_bgra must mutate Arc<[u8]> in place"
        );

        // Sole-owner same-size full update must also mutate in place.
        let next_full = vec![33u8; 4 * 4 * 4];
        hub.update_full_bgra(4, 4, 16, &next_full).unwrap();
        let held = hub.snapshot().unwrap();
        assert_eq!(held.frame_seq, 3);
        assert_eq!(
            held.pixels.as_ptr() as usize,
            addr_before,
            "sole-owner update_full_bgra must mutate Arc<[u8]> in place"
        );

        // Holding `held` forces CoW on update_rect_bgra so `held` remains untouched!
        let patch2 = [9u8, 8, 7, 255];
        hub.update_rect_bgra(0, 0, 1, 1, 4, &patch2).unwrap();
        let after_cow = hub.snapshot().unwrap();
        assert_eq!(after_cow.frame_seq, 4);
        assert!(!Arc::ptr_eq(&held.pixels, &after_cow.pixels));
        assert_eq!(&held.pixels[0..4], &[33, 33, 33, 33]);
        assert_eq!(&after_cow.pixels[0..4], &patch2);
    }

    #[tokio::test]
    async fn screenshot_cache_hits_invalidates_evicts_and_normalizes_png_quality() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut bgra = vec![0u8; 32 * 32 * 4];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = (i & 0xFF) as u8;
            px[1] = ((i >> 3) & 0xFF) as u8;
            px[2] = 180;
            px[3] = 255;
        }
        hub.update_full_bgra(32, 32, 32 * 4, &bgra).unwrap();

        let (state, _input_rx) = test_state(test_config(None, None), Arc::clone(&hub));
        let make_req = |method: &str, path: &str, query: &[(&str, &str)]| Request {
            method: method.to_string(),
            path: path.to_string(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            headers: HashMap::new(),
            body: Vec::new(),
            keep_alive: false,
        };

        let header = |resp: &HttpResponse, name: &str| -> Option<String> {
            resp.extra_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.clone())
        };

        // 1. First JPEG request -> cache miss.
        let r1 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "jpeg"), ("quality", "80")],
            ),
            &state,
        )
        .await;
        assert_eq!(r1.status, 200);
        assert_eq!(header(&r1, "X-Cache").as_deref(), Some("miss"));
        assert_eq!(&r1.body[..2], &[0xFF, 0xD8]);

        // 2. Identical JPEG request on unchanged frame_seq -> cache hit with identical bytes & 0 ms.
        let r2 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "jpeg"), ("quality", "80")],
            ),
            &state,
        )
        .await;
        assert_eq!(r2.status, 200);
        assert_eq!(header(&r2, "X-Cache").as_deref(), Some("hit"));
        assert_eq!(header(&r2, "X-Encode-Ms").as_deref(), Some("0"));
        assert_eq!(r1.body.as_slice(), r2.body.as_slice());

        // 3. PNG request normalizes quality (quality=75 and quality=95 share one slot).
        let p1 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "png"), ("quality", "75")],
            ),
            &state,
        )
        .await;
        assert_eq!(p1.status, 200);
        assert_eq!(header(&p1, "X-Cache").as_deref(), Some("miss"));
        assert_eq!(&p1.body[..8], PNG_MAGIC);

        let p2 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "png"), ("quality", "95")],
            ),
            &state,
        )
        .await;
        assert_eq!(p2.status, 200);
        assert_eq!(header(&p2, "X-Cache").as_deref(), Some("hit"));
        assert_eq!(p1.body.as_slice(), p2.body.as_slice());

        // 4. Third distinct variant evicts the oldest slot (2-slot LRU cap).
        let j2 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "jpeg"), ("quality", "50")],
            ),
            &state,
        )
        .await;
        assert_eq!(j2.status, 200);
        assert_eq!(header(&j2, "X-Cache").as_deref(), Some("miss"));
        // Original JPEG q=80 was LRU-evicted, so re-requesting it is a miss.
        let r3 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "jpeg"), ("quality", "80")],
            ),
            &state,
        )
        .await;
        assert_eq!(header(&r3, "X-Cache").as_deref(), Some("miss"));

        // 5. Updating framebuffer advances frame_seq -> immediate cache invalidation.
        bgra[0] ^= 0xFF;
        hub.update_full_bgra(32, 32, 32 * 4, &bgra).unwrap();
        let r4 = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "jpeg"), ("quality", "80")],
            ),
            &state,
        )
        .await;
        assert_eq!(r4.status, 200);
        assert_eq!(header(&r4, "X-Cache").as_deref(), Some("miss"));
        assert_eq!(header(&r4, "X-Frame-Seq").as_deref(), Some("2"));

        // 6. Invalid parameters still fail with 400 and never hit or poison the cache.
        let bad = route_request(
            make_req(
                "GET",
                "/api/v1/screenshot",
                &[("format", "png"), ("quality", "999")],
            ),
            &state,
        )
        .await;
        assert_eq!(bad.status, 400);
    }

    #[tokio::test]
    async fn wait_stable_event_driven_resets_on_change_and_wakes_active_waiters() {
        let notify = Arc::new(Notify::new());
        let hub = Arc::new(FrameSnapshotHub::with_on_demand_refresh(Arc::clone(
            &notify,
        )));
        let start_gen = hub.damage_gen();
        hub.update_full_bgra_owned(16, 16, vec![20u8; 16 * 16 * 4])
            .unwrap();
        hub.mark_captured(start_gen);
        assert_eq!(hub.active_waiters(), 0);

        // Push one changed frame 30 ms into a 60 ms quiet window; wait_stable must reset
        // its quiet timer and report the new frame_seq after ~90 ms total.
        let hub_bg = Arc::clone(&hub);
        let saw_waiter = Arc::new(AtomicBool::new(false));
        let saw_waiter_bg = Arc::clone(&saw_waiter);
        let updater = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            if hub_bg.active_waiters() > 0 {
                saw_waiter_bg.store(true, Ordering::Release);
            }
            hub_bg
                .update_full_bgra_owned(16, 16, vec![220u8; 16 * 16 * 4])
                .unwrap();
        });

        let res = wait_stable_impl(&hub, None, 60, 1_500, 0.002, 6, None)
            .await
            .unwrap();
        updater.await.unwrap();

        assert!(res.stable);
        assert_eq!(res.frame_seq, 2);
        assert!(
            saw_waiter.load(Ordering::Acquire),
            "wait_stable_impl must register ActiveWaiterGuard while awaiting stability"
        );
        assert_eq!(
            hub.active_waiters(),
            0,
            "ActiveWaiterGuard must decrement active_waiters on exit"
        );
        assert!(
            res.elapsed_ms >= 75,
            "quiet timer must reset after frame change at 25 ms (elapsed={} ms)",
            res.elapsed_ms
        );
    }

    #[tokio::test]
    async fn ui_tree_unchanged_frame_seq_short_circuits_with_since_and_since_rev() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut bgra = vec![240u8; 160 * 120 * 4];
        // Draw a visible contrasting button box so UI tree has at least one element.
        for y in 20..52 {
            for x in 20..120 {
                let off = (y * 160 + x) * 4;
                bgra[off] = 40;
                bgra[off + 1] = 40;
                bgra[off + 2] = 40;
                bgra[off + 3] = 255;
            }
        }
        hub.update_full_bgra(160, 120, 160 * 4, &bgra).unwrap();

        let (state, _input_rx) = test_state(test_config(None, None), Arc::clone(&hub));

        let r1 = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/ui-tree".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r1.status, 200);
        let j1: Value = serde_json::from_slice(&r1.body).unwrap();
        let rev = j1["rev"].as_u64().unwrap();

        // Both `?since=` and `?since_rev=` short-circuit to empty delta on unchanged frame_seq.
        for param in ["since", "since_rev"] {
            let mut query = HashMap::new();
            query.insert(param.to_string(), rev.to_string());
            let r2 = route_request(
                Request {
                    method: "GET".to_string(),
                    path: "/api/v1/ui-tree".to_string(),
                    query,
                    headers: HashMap::new(),
                    body: Vec::new(),
                    keep_alive: false,
                },
                &state,
            )
            .await;
            assert_eq!(r2.status, 200);
            let j2: Value = serde_json::from_slice(&r2.body).unwrap();
            assert_eq!(j2["rev"].as_u64(), Some(rev));
            assert_eq!(j2["base_rev"].as_u64(), Some(rev));
            assert!(j2["upsert"].as_array().unwrap().is_empty());
            assert!(j2["remove"].as_array().unwrap().is_empty());
        }
    }

    #[test]
    fn encode_png_and_jpeg_scaled_and_cropped_succeed_for_all_scales() {
        let mut bgra = vec![0u8; 16 * 12 * 4];
        for y in 0..12u32 {
            for x in 0..16u32 {
                let off = ((y * 16 + x) * 4) as usize;
                bgra[off] = (x * 15) as u8;
                bgra[off + 1] = (y * 20) as u8;
                bgra[off + 2] = ((x + y) * 8) as u8;
                bgra[off + 3] = 255;
            }
        }
        for scale in [1u32, 2, 4] {
            for crop in [None, Some((2, 2, 11, 9))] {
                let png = encode_png(16, 12, &bgra, crop, scale).unwrap();
                assert_eq!(&png[..8], PNG_MAGIC);
                let jpg = encode_jpeg(16, 12, &bgra, crop, scale, 82).unwrap();
                assert_eq!(&jpg[..2], &[0xFF, 0xD8]);
                assert_eq!(&jpg[jpg.len() - 2..], &[0xFF, 0xD9]);
            }
        }
    }

    #[tokio::test]
    async fn humanized_input_endpoints_capabilities_batch_and_plan() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut cfg = test_config(None, None);
        cfg.display_width = 1920;
        cfg.display_height = 1080;
        let (state, mut input_rx) = test_state(cfg, hub);

        // 1. Capabilities exposes input_style = "deterministic" by default.
        let cap = route_request(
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
        assert_eq!(cap.status, 200);
        let cap_v: Value = serde_json::from_slice(&cap.body).unwrap();
        assert_eq!(cap_v["input_style"], "deterministic");

        // 2. /api/v1/mouse/move with humanize: true emits multiple curved waypoints and lands exactly.
        let mv = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/mouse/move".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"x": 400, "y": 300, "humanize": true})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(mv.status, 200);
        let mut motions = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::PointerMotionAbs { x, y, .. } = ev {
                motions.push((x, y));
            }
        }
        assert!(
            motions.len() >= 8,
            "expected >= 8 waypoints, got {}",
            motions.len()
        );
        assert_eq!(*motions.last().unwrap(), (400.0, 300.0));

        // 3. /api/v1/keyboard/type with humanize: true emits Shift lead + non-zero dwell + Shift trail.
        let t0 = Instant::now();
        let tp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"text": "Ab", "humanize": true})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(tp.status, 200);
        assert!(t0.elapsed() >= Duration::from_millis(80));
        let mut key_events = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::Key {
                evdev_code,
                pressed,
            } = ev
            {
                key_events.push((evdev_code, pressed));
            }
        }
        // 'A' = Shift(42) down, A(30) down, A(30) up, Shift(42) up; 'b' = B(48) down, B(48) up.
        assert_eq!(
            key_events,
            vec![
                (42, true),
                (30, true),
                (30, false),
                (42, false),
                (48, true),
                (48, false)
            ]
        );

        // 4. /api/v1/batch with batch-level humanize: true propagates into scroll ticks.
        let bt = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/batch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": true,
                    "actions": [{"type": "scroll", "dy": 3}]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bt.status, 200);
        let mut scroll_ticks = 0usize;
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::PointerAxis {
                vertical_steps: 1, ..
            } = ev
            {
                scroll_ticks += 1;
            }
        }
        assert_eq!(scroll_ticks, 3);

        // 5. /api/v1/plan accepts humanize: true and executes click step cleanly.
        let pl = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/plan".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "humanize": true,
                    "deadline_ms": 5000,
                    "steps": [{"op": "click", "x": 500, "y": 400}]
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(pl.status, 200);
        let pl_v: Value = serde_json::from_slice(&pl.body).unwrap();
        assert_eq!(pl_v["status"], "completed");

        // 6. H-01: Out-of-range scroll dy (i32::MAX / i32::MIN) rejected with 400 Bad Request.
        for extreme_dy in [i32::MAX, i32::MIN, 101, -101] {
            let sc = route_request(
                Request {
                    method: "POST".to_string(),
                    path: "/api/v1/mouse/scroll".to_string(),
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: serde_json::to_vec(&json!({"dy": extreme_dy, "humanize": true})).unwrap(),
                    keep_alive: false,
                },
                &state,
            )
            .await;
            assert_eq!(sc.status, 400, "expected 400 for dy={extreme_dy}");
        }

        // 7. H-02: Oversized humanized non-paste typing (> 256 chars) rejected with 400.
        let big_text = "a".repeat(MAX_HUMAN_TYPE_CHARS + 1);
        let big_tp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"text": big_text, "humanize": true})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(big_tp.status, 400);

        // 8. H-06: Action::Move validates steps/duration_ms even when humanize: true,
        //    and explicit hold_ms is honored on humanized key tap.
        let bad_mv = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/mouse/move".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "x": 100,
                    "y": 100,
                    "steps": 999,
                    "humanize": true
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bad_mv.status, 400);

        let t_key = Instant::now();
        let explicit_key = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/key".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "key": "a",
                    "action": "tap",
                    "hold_ms": 140,
                    "humanize": true
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(explicit_key.status, 200);
        assert!(t_key.elapsed() >= Duration::from_millis(120));

        // 9. H-03: Cancelling a mid-flight humanized click/type future drops InputReleaseGuard
        //    and emits InputEvent::ReleaseAll so buttons/Shift never stick down.
        while input_rx.try_recv().is_ok() {}
        let cancel_res = tokio::time::timeout(
            Duration::from_millis(15),
            route_request(
                Request {
                    method: "POST".to_string(),
                    path: "/api/v1/keyboard/type".to_string(),
                    query: HashMap::new(),
                    headers: HashMap::new(),
                    body: serde_json::to_vec(&json!({"text": "ABCD", "humanize": true})).unwrap(),
                    keep_alive: false,
                },
                &state,
            ),
        )
        .await;
        assert!(cancel_res.is_err(), "expected timeout mid-typing");
        let mut saw_release_all = false;
        while let Ok(ev) = input_rx.try_recv() {
            if matches!(ev, InputEvent::ReleaseAll) {
                saw_release_all = true;
            }
        }
        assert!(
            saw_release_all,
            "dropping cancelled humanized input must emit InputEvent::ReleaseAll"
        );
    }

    #[tokio::test]
    async fn touch_endpoint_tap_swipe_pinch_sequence_and_info_slots() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let (state, mut input_rx) = test_state(test_config(None, None), hub);
        state.hub.set_multitouch_max_slots(10);

        // 1. /api/v1/info exposes multitouch_max_slots
        let info_resp = route_request(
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
        assert_eq!(info_resp.status, 200);
        let info_json: Value = serde_json::from_slice(&info_resp.body).unwrap();
        assert_eq!(info_json["multitouch_max_slots"], 10);

        // 2. Tap mode emits Begin + End on slot 0
        let tap_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"mode": "tap", "x": 120, "y": 240, "hold_ms": 0}))
                    .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(tap_resp.status, 200);
        let evs = drain_events(&mut input_rx);
        assert_eq!(evs.len(), 2);
        assert!(matches!(
            evs[0],
            InputEvent::Touch {
                kind: TouchKind::Begin,
                slot: 0,
                ..
            }
        ));
        assert!(matches!(
            evs[1],
            InputEvent::Touch {
                kind: TouchKind::End,
                slot: 0,
                ..
            }
        ));

        // 3. Swipe mode emits Begin + N Updates + End
        let swipe_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "mode": "swipe",
                    "from": [100, 300],
                    "to": [100, 50],
                    "steps": 4,
                    "duration_ms": 0
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(swipe_resp.status, 200);
        let evs = drain_events(&mut input_rx);
        assert_eq!(evs.len(), 6);
        assert!(matches!(
            evs[0],
            InputEvent::Touch {
                kind: TouchKind::Begin,
                ..
            }
        ));
        assert!(matches!(
            evs[5],
            InputEvent::Touch {
                kind: TouchKind::End,
                ..
            }
        ));

        // 4. Pinch mode emits simultaneous 2-slot Begin, Update pairs, and End
        let pinch_resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "mode": "pinch",
                    "center": [200, 200],
                    "start_distance": 60,
                    "end_distance": 160,
                    "steps": 3,
                    "duration_ms": 0
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(pinch_resp.status, 200);
        let evs = drain_events(&mut input_rx);
        assert_eq!(evs.len(), 2 + 3 * 2 + 2);
        assert!(matches!(
            evs[0],
            InputEvent::Touch {
                kind: TouchKind::Begin,
                slot: 0,
                ..
            }
        ));
        assert!(matches!(
            evs[1],
            InputEvent::Touch {
                kind: TouchKind::Begin,
                slot: 1,
                ..
            }
        ));
        assert!(matches!(
            evs[evs.len() - 2],
            InputEvent::Touch {
                kind: TouchKind::End,
                slot: 0,
                ..
            }
        ));
        assert!(matches!(
            evs[evs.len() - 1],
            InputEvent::Touch {
                kind: TouchKind::End,
                slot: 1,
                ..
            }
        ));

        // 5. Reject out-of-range slot (>= 10), probed max_slots (< 10), and excessive sequence delay
        let bad = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"mode": "tap", "x": 10, "y": 10, "slot": 10}))
                    .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bad.status, 400);

        // Probed max_slots=4 rejects slot=4 before emitting any event.
        state.hub.set_multitouch_max_slots(4);
        let bad_probed = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"mode": "tap", "x": 10, "y": 10, "slot": 4}))
                    .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bad_probed.status, 400);
        assert!(drain_events(&mut input_rx).is_empty());

        // Sequence exceeding 30 s cumulative delay budget fails pre-flight without emitting Begin.
        let long_seq: Vec<Value> = (0..7)
            .map(|_| json!({"kind": "begin", "slot": 0, "x": 10, "y": 10, "delay_ms": 5000}))
            .collect();
        let bad_seq = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"mode": "sequence", "events": long_seq})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bad_seq.status, 400);
        assert!(drain_events(&mut input_rx).is_empty());
    }

    #[tokio::test]
    async fn keyboard_type_default_usb_kbd_pacing_floor_and_overrides() {
        // Default safe usb-kbd pacing: 12 ms hold + 12 ms inter-key gap (~41.7 chars/sec)
        assert_eq!(default_type_delay(), 12);
        assert_eq!(resolve_type_key_hold_ms(None, default_type_delay()), 12);
        // Explicit key_delay_ms=0 stays instant; faster explicit delay is respected
        assert_eq!(resolve_type_key_hold_ms(None, 0), 0);
        assert_eq!(resolve_type_key_hold_ms(None, 5), 5);
        assert_eq!(resolve_type_key_hold_ms(None, 25), 12);
        // Explicit hold_ms overrides default and clamps at 500 ms
        assert_eq!(resolve_type_key_hold_ms(Some(0), 12), 0);
        assert_eq!(resolve_type_key_hold_ms(Some(20), 12), 20);
        assert_eq!(resolve_type_key_hold_ms(Some(9999), 12), 500);

        let hub = Arc::new(FrameSnapshotHub::new());
        let (state, mut input_rx) = test_state(test_config(None, None), hub);

        // Default omitted key_delay_ms/hold_ms on 2 chars takes >= 24 ms (2*12 hold + 12 gap = 36 ms)
        let t0 = Instant::now();
        let resp = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"text": "ab"})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        let elapsed = t0.elapsed();
        assert_eq!(resp.status, 200);
        assert!(
            elapsed >= Duration::from_millis(24),
            "expected default usb-kbd safe pacing >= 24 ms for 2 chars, got {elapsed:?}"
        );
        let evs = drain_events(&mut input_rx);
        assert_eq!(evs.len(), 4);

        // Explicit key_delay_ms=0 stays fast
        let resp_fast = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"text": "cd", "key_delay_ms": 0})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(resp_fast.status, 200);
        assert_eq!(drain_events(&mut input_rx).len(), 4);
    }

    #[test]
    fn mobile_key_aliases_map_to_expected_evdev_codes() {
        assert_eq!(parse_key_code("volumeup").unwrap(), 115);
        assert_eq!(parse_key_code("volup").unwrap(), 115);
        assert_eq!(parse_key_code("VOLUP").unwrap(), 115);
        assert_eq!(parse_key_code("volumedown").unwrap(), 114);
        assert_eq!(parse_key_code("voldown").unwrap(), 114);
        assert_eq!(parse_key_code("mute").unwrap(), 113);
        assert_eq!(parse_key_code("play_pause").unwrap(), 164);
        assert_eq!(parse_key_code("playpause").unwrap(), 164);
        assert_eq!(parse_key_code("app_switcher").unwrap(), 580);
        assert_eq!(parse_key_code("recents").unwrap(), 580);
        assert_eq!(parse_key_code("lock").unwrap(), 116);
    }

    #[tokio::test]
    async fn keyboard_type_paste_fallback_auto_never_always_and_trailing_newlines() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let (clip_tx, mut clip_rx) = mpsc::channel(8);
        hub.set_clipboard_tx(Some(clip_tx));
        let (state, mut input_rx) = test_state(test_config(None, None), Arc::clone(&hub));

        // Default ("never") rejects non-ASCII with 400.
        let r_never = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"text": "café"})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_never.status, 400);

        // Invalid paste_fallback value returns 400.
        let r_bad = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({"text": "hi", "paste_fallback": "maybe"}))
                    .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_bad.status, 400);

        // "auto" delegates non-ASCII via clipboard + Ctrl+V and preserves trailing \n as Return.
        let r_auto_non_ascii = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "text": "你好\n",
                    "paste_fallback": "auto",
                    "paste_shortcut": "meta"
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_auto_non_ascii.status, 200);
        let j: Value = serde_json::from_slice(&r_auto_non_ascii.body).unwrap();
        assert_eq!(j["method"], "clipboard_paste");
        assert_eq!(j["trailing_returns"], 1);
        assert_eq!(j["chars"], 3);
        match clip_rx.try_recv().unwrap() {
            ClipboardEvent::Grab { text, .. } => assert_eq!(text, "你好"),
            other => panic!("expected clipboard text grab, got {other:?}"),
        }
        let evs = drain_events(&mut input_rx);
        // Meta down, V down, V up, Meta up, Enter down, Enter up
        assert_eq!(evs.len(), 6);
        assert!(matches!(
            evs[0],
            InputEvent::Key {
                evdev_code: 125,
                pressed: true
            }
        ));
        assert!(matches!(
            evs[1],
            InputEvent::Key {
                evdev_code: 47,
                pressed: true
            }
        ));
        assert!(matches!(
            evs[4],
            InputEvent::Key {
                evdev_code: 28,
                pressed: true
            }
        ));
        assert!(matches!(
            evs[5],
            InputEvent::Key {
                evdev_code: 28,
                pressed: false
            }
        ));

        // "auto" on pure ASCII uses direct key typing (not clipboard).
        let r_auto_ascii = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "text": "ok",
                    "key_delay_ms": 0,
                    "paste_fallback": "auto"
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_auto_ascii.status, 200);
        let ja: Value = serde_json::from_slice(&r_auto_ascii.body).unwrap();
        assert_eq!(ja["characters"], 2);
        assert!(clip_rx.try_recv().is_err());
        let _ = drain_events(&mut input_rx);

        // "always" pastes ASCII even when paste=false.
        let r_always = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "text": "abc",
                    "paste_fallback": "always"
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_always.status, 200);
        let jw: Value = serde_json::from_slice(&r_always.body).unwrap();
        assert_eq!(jw["method"], "clipboard_paste");
        match clip_rx.try_recv().unwrap() {
            ClipboardEvent::Grab { text, .. } => assert_eq!(text, "abc"),
            other => panic!("expected clipboard text grab, got {other:?}"),
        }
        let _ = drain_events(&mut input_rx);

        // Without clipboard bridge, "auto" on non-ASCII returns 503.
        hub.set_clipboard_tx(None);
        let r_no_clip = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/type".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "text": "日本語",
                    "paste_fallback": "auto"
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_no_clip.status, 503);
    }

    #[tokio::test]
    async fn expected_frame_region_tol_and_inline_settle() {
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut frame1 = vec![20u8; 200 * 200 * 4];
        for px in frame1.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        hub.update_full_bgra(200, 200, 200 * 4, &frame1).unwrap();
        assert_eq!(hub.frame_seq(), 1);
        assert_eq!(hub.thumb_ring_len(), 1);

        // Paint bright square in top-left corner only for frame 2.
        let mut frame2 = frame1.clone();
        for y in 0..60 {
            for x in 0..60 {
                let off = (y * 200 + x) * 4;
                frame2[off] = 250;
                frame2[off + 1] = 250;
                frame2[off + 2] = 250;
            }
        }
        hub.update_full_bgra(200, 200, 200 * 4, &frame2).unwrap();
        assert_eq!(hub.frame_seq(), 2);

        let (state, mut input_rx) = test_state(test_config(None, None), Arc::clone(&hub));

        // Invalid region_tol rejected with 400.
        let r_bad_tol = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "mode": "tap",
                    "x": 20,
                    "y": 20,
                    "expected_frame": 1,
                    "region_tol": 1.5
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_bad_tol.status, 400);

        // Tap inside changed top-left region against expected_frame=1 returns 409 frame_changed.
        let r_drift = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "mode": "tap",
                    "x": 20,
                    "y": 20,
                    "hold_ms": 0,
                    "expected_frame": 1,
                    "region_tol": 0.08
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_drift.status, 409);
        let jd: Value = serde_json::from_slice(&r_drift.body).unwrap();
        assert_eq!(jd["code"], "frame_changed");
        assert!(drain_events(&mut input_rx).is_empty());

        // Tap in unchanged bottom-right corner against expected_frame=1 succeeds (local diff = 0).
        let r_local_ok = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "mode": "tap",
                    "x": 180,
                    "y": 180,
                    "hold_ms": 0,
                    "expected_frame": 1,
                    "region_tol": 0.05
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_local_ok.status, 200);
        let _ = drain_events(&mut input_rx);

        // Missing/evicted expected_frame returns 409 frame_changed.
        let r_missing = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/mouse/click".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "x": 50,
                    "y": 50,
                    "hold_ms": 0,
                    "expected_frame": 999
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_missing.status, 409);
        let jm: Value = serde_json::from_slice(&r_missing.body).unwrap();
        assert_eq!(jm["code"], "frame_changed");

        // Inline settle with static screen returns changed=false, settled=true.
        let r_static_settle = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/keyboard/key".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "key": "enter",
                    "hold_ms": 0,
                    "expected_frame": 2,
                    "settle": { "first_ms": 60, "quiet_ms": 40, "timeout_ms": 300 }
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_static_settle.status, 200);
        let js: Value = serde_json::from_slice(&r_static_settle.body).unwrap();
        assert_eq!(js["frame_seq"], 2);
        assert_eq!(js["changed"], false);
        assert_eq!(js["settled"], true);
        let _ = drain_events(&mut input_rx);

        // Inline settle observes frame change and settles once quiet.
        let hub_bg = Arc::clone(&hub);
        let mut frame3 = vec![240u8; 200 * 200 * 4];
        for px in frame3.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            hub_bg.update_full_bgra(200, 200, 200 * 4, &frame3).unwrap();
        });
        let r_changed_settle = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/touch".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: serde_json::to_vec(&json!({
                    "mode": "tap",
                    "x": 100,
                    "y": 100,
                    "hold_ms": 0,
                    "expected_frame": 2,
                    "settle": { "first_ms": 400, "quiet_ms": 50, "timeout_ms": 800 }
                }))
                .unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(r_changed_settle.status, 200);
        let jc: Value = serde_json::from_slice(&r_changed_settle.body).unwrap();
        assert_eq!(jc["frame_seq"], 3);
        assert_eq!(jc["changed"], true);
        assert_eq!(jc["settled"], true);
        let _ = drain_events(&mut input_rx);

        // subscribe_changes receives updates.
        let mut rx = hub.subscribe_changes();
        assert_eq!(*rx.borrow_and_update(), 3);
        hub.update_full_bgra(200, 200, 200 * 4, &frame1).unwrap();
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), 4);

        // Capabilities advertises frame_guard and paste_fallback.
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
        let jcaps: Value = serde_json::from_slice(&caps.body).unwrap();
        assert_eq!(jcaps["frame_guard"], true);
        assert_eq!(jcaps["paste_fallback"], true);
        assert_eq!(jcaps["thumb_ring_capacity"], 40);
    }

    #[tokio::test]
    async fn checkpoints_uds_trusts_socket_permissions_while_tcp_requires_bearer() {
        use crate::checkpoints::{CheckpointConfig, CheckpointManager};

        let temp = TestDir::new("ckpt-auth");
        let ckpt_dir = temp.path.join("ckpt");
        let sock_path = temp.path.join("a.sock");
        std::fs::create_dir_all(&ckpt_dir).unwrap();

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, _input_rx) = mpsc::channel(16);
        let ckpt = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: ckpt_dir,
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        ));
        let mut cfg = test_config(Some(sock_path.clone()), Some("ckpt-secret"));
        cfg.checkpoints_enabled = true;
        let state = Arc::new(ServerState::new_full(
            cfg,
            Arc::clone(&hub),
            input_tx,
            None,
            None,
            None,
            Some(ckpt),
        ));

        let unix_listener = bind_unix_listener(&sock_path).await.unwrap();
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let unix_task = tokio::spawn(run_unix_listener(
            unix_listener,
            Arc::clone(&state),
            sd_rx.clone(),
        ));
        let tcp_task = tokio::spawn(run_tcp_listener(tcp_listener, Arc::clone(&state), sd_rx));

        // 1. On 0600 local UDS, checkpoints endpoints match the rest of /api/v1/* (no Bearer needed).
        let uds_caps =
            unix_request(&sock_path, "GET", "/api/v1/vm/checkpoints/capabilities", "").await;
        assert_eq!(uds_caps.status, 200);
        assert_eq!(uds_caps.json()["enabled"], true);

        let uds_list = unix_request(&sock_path, "GET", "/api/v1/vm/checkpoints", "").await;
        assert_eq!(uds_list.status, 200);
        assert!(uds_list.json()["checkpoints"].is_array());

        // UDS with Bearer header also succeeds.
        let mut uds_auth_stream = UnixStream::connect(&sock_path).await.unwrap();
        uds_auth_stream
            .write_all(
                raw_request(
                    "GET",
                    "/api/v1/vm/checkpoints/capabilities",
                    "",
                    Some("Bearer ckpt-secret"),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        assert_eq!(read_test_response(uds_auth_stream).await.status, 200);

        // 2. On TCP, strict Bearer authentication remains enforced (missing/wrong -> 401, valid -> 200).
        let tcp_get = |auth: Option<&'static str>| async move {
            let mut stream = TcpStream::connect(tcp_addr).await.unwrap();
            stream
                .write_all(
                    raw_request("GET", "/api/v1/vm/checkpoints/capabilities", "", auth).as_bytes(),
                )
                .await
                .unwrap();
            read_test_response(stream).await
        };
        assert_eq!(tcp_get(None).await.status, 401);
        assert_eq!(tcp_get(Some("Bearer wrong")).await.status, 401);
        let tcp_ok = tcp_get(Some("Bearer ckpt-secret")).await;
        assert_eq!(tcp_ok.status, 200);
        assert_eq!(tcp_ok.json()["enabled"], true);

        // 3. Direct route_request defaults to Transport::Tcp (fail-closed without Bearer).
        let direct_unauth = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/vm/checkpoints/capabilities".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(direct_unauth.status, 401);

        sd_tx.send(true).unwrap();
        let _ = unix_task.await;
        let _ = tcp_task.await;
    }

    #[tokio::test]
    async fn checkpoints_http_accepts_disk_only_mode_when_full_is_blocked() {
        use crate::checkpoints::{CheckpointConfig, CheckpointManager};
        use crate::qmp::QmpClient;
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        tokio::spawn(async move {
            let _ = server_sock
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await;
            let mut reader = BufReader::new(server_sock);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let id = val.get("id").cloned().unwrap_or(Value::Null);
                let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                let ret = match exec {
                    "query-commands" => json!([
                        {"name": "snapshot-save"},
                        {"name": "snapshot-load"},
                        {"name": "snapshot-delete"},
                        {"name": "blockdev-snapshot-internal-sync"},
                        {"name": "blockdev-snapshot-delete-internal-sync"}
                    ]),
                    "query-block" => json!([{
                        "device": "virtio0",
                        "inserted": {"ro": false, "drv": "qcow2", "node-name": "drive0"}
                    }]),
                    "qom-list" => {
                        let p = val
                            .get("arguments")
                            .and_then(|a| a.get("path"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if p == "/machine/peripheral-anon" {
                            json!([{"name": "device[2]", "type": "child<virtio-gpu-gl-pci>"}])
                        } else {
                            json!([])
                        }
                    }
                    "query-migrate" => json!({
                        "status": "none",
                        "blocked-reasons": ["non-migratable device: 0000:00:03.0/3/usb-audio"]
                    }),
                    "blockdev-snapshot-internal-sync" => json!({}),
                    _ => json!({}),
                };
                let mut out = serde_json::to_vec(&json!({"return": ret, "id": id})).unwrap();
                out.push(b'\n');
                if reader.get_mut().write_all(&out).await.is_err() {
                    break;
                }
            }
        });

        let temp = TestDir::new("ckpt-disk-only");
        let ckpt_dir = temp.path.join("ckpt");
        let sock_path = temp.path.join("a.sock");
        std::fs::create_dir_all(&ckpt_dir).unwrap();

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, _input_rx) = mpsc::channel(16);
        let ckpt = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: ckpt_dir,
                max_unpinned: 4,
                max_pinned: 2,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            None,
        ));
        ckpt.set_qmp(Some(Arc::new(
            QmpClient::from_stream(client_sock).await.unwrap(),
        )))
        .await;

        let mut cfg = test_config(Some(sock_path.clone()), Some("ckpt-secret"));
        cfg.checkpoints_enabled = true;
        let state = Arc::new(ServerState::new_full(
            cfg,
            Arc::clone(&hub),
            input_tx,
            None,
            None,
            None,
            Some(Arc::clone(&ckpt)),
        ));
        let unix_listener = bind_unix_listener(&sock_path).await.unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let unix_task = tokio::spawn(run_unix_listener(unix_listener, state, sd_rx));

        // 1. Capabilities reports full.available=false, disk_only.available=true.
        let caps = unix_request(&sock_path, "GET", "/api/v1/vm/checkpoints/capabilities", "").await;
        assert_eq!(caps.status, 200);
        assert_eq!(caps.json()["full"]["available"], false);
        assert_eq!(caps.json()["disk_only"]["available"], true);

        // 2. Default (full) create returns 409 Conflict.
        let full_err = unix_request(&sock_path, "POST", "/api/v1/vm/checkpoints", "{}").await;
        assert_eq!(full_err.status, 409);

        // 3. Conflicting mode returns 400 Bad Request.
        let conflict = unix_request(
            &sock_path,
            "POST",
            "/api/v1/vm/checkpoints",
            r#"{"mode":"full","disk_only":true}"#,
        )
        .await;
        assert_eq!(conflict.status, 400);

        // 4. `{"mode":"disk_only"}` returns 202 and completes cleanly.
        let create_a = unix_request(
            &sock_path,
            "POST",
            "/api/v1/vm/checkpoints",
            r#"{"mode":"disk_only","label":"venus-a"}"#,
        )
        .await;
        assert_eq!(create_a.status, 202);
        let job_a = create_a.json()["job_id"].as_str().unwrap().to_string();
        for _ in 0..40 {
            let j = unix_request(
                &sock_path,
                "GET",
                &format!("/api/v1/vm/checkpoints/jobs/{job_a}"),
                "",
            )
            .await;
            if j.json()["status"] == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(ckpt.get_job(&job_a).unwrap().status, "succeeded");

        // 5. `{"disk_only":true}` returns 202 and completes cleanly.
        let create_b = unix_request(
            &sock_path,
            "POST",
            "/api/v1/vm/checkpoints",
            r#"{"disk_only":true,"label":"venus-b"}"#,
        )
        .await;
        assert_eq!(create_b.status, 202);
        let job_b = create_b.json()["job_id"].as_str().unwrap().to_string();
        for _ in 0..40 {
            if ckpt.get_job(&job_b).unwrap().status == "succeeded" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(ckpt.get_job(&job_b).unwrap().status, "succeeded");
        assert_eq!(ckpt.list().checkpoints.len(), 2);

        sd_tx.send(true).unwrap();
        let _ = unix_task.await;
    }

    #[tokio::test]
    async fn serial_exec_http_uds_tcp_auth_capabilities_and_error_cases() {
        let temp = TestDir::new("serial-exec-http");
        let sock_path = temp.path.join("a.sock");
        let hub = Arc::new(FrameSnapshotHub::new());

        // 1. Disabled serial -> capabilities reports serial_exec=false and POST returns 404.
        let (disabled_state, _rx_d) = test_state(test_config(None, Some("tok")), Arc::clone(&hub));
        let cap_disabled = route_request(
            Request {
                method: "GET".to_string(),
                path: "/api/v1/capabilities".to_string(),
                query: HashMap::new(),
                headers: HashMap::from([("authorization".to_string(), "Bearer tok".to_string())]),
                body: Vec::new(),
                keep_alive: false,
            },
            &disabled_state,
        )
        .await;
        assert_eq!(cap_disabled.status, 200);
        let cap_disabled_json: Value = serde_json::from_slice(&cap_disabled.body).unwrap();
        assert_eq!(cap_disabled_json["serial_exec"], false);

        let exec_disabled = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/serial/exec".to_string(),
                query: HashMap::new(),
                headers: HashMap::from([("authorization".to_string(), "Bearer tok".to_string())]),
                body: serde_json::to_vec(&json!({"cmd": "echo hi"})).unwrap(),
                keep_alive: false,
            },
            &disabled_state,
        )
        .await;
        assert_eq!(exec_disabled.status, 404);

        // 2. Enabled + unattached serial -> 503 Service Unavailable.
        let serial = Arc::new(SerialConsoleManager::new(true));
        let mut cfg = test_config(Some(sock_path.clone()), Some("serial-secret"));
        cfg.enable_serial = true;
        let (input_tx, _input_rx) = mpsc::channel(16);
        let state = Arc::new(ServerState::new(
            cfg,
            Arc::clone(&hub),
            input_tx,
            None,
            Some(Arc::clone(&serial)),
        ));
        let unattached = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/serial/exec".to_string(),
                query: HashMap::new(),
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer serial-secret".to_string(),
                )]),
                body: serde_json::to_vec(&json!({"cmd": "echo hi"})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(unattached.status, 503);

        // Unknown field rejected by deny_unknown_fields -> 400.
        let bad_field = route_request(
            Request {
                method: "POST".to_string(),
                path: "/api/v1/serial/exec".to_string(),
                query: HashMap::new(),
                headers: HashMap::from([(
                    "authorization".to_string(),
                    "Bearer serial-secret".to_string(),
                )]),
                body: serde_json::to_vec(&json!({"cmd": "echo hi", "bogus": 1})).unwrap(),
                keep_alive: false,
            },
            &state,
        )
        .await;
        assert_eq!(bad_field.status, 400);

        // 3. Attach mock serial console and bind both 0600 UDS + loopback TCP listeners.
        let (host_stream, mut guest_stream) = UnixStream::pair().unwrap();
        let (sd_tx, mut sd_rx) = watch::channel(false);
        let s_clone = Arc::clone(&serial);
        let session_task = tokio::spawn(async move {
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
        assert!(serial.status().attached);

        let guest_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            for _ in 0..4 {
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
                if line.contains("sleep-forever") {
                    continue;
                } else if line.contains("exit-9") {
                    let reply = format!(
                        "__SQ_EXEC_S_{nonce}__\nout-before-err\n__SQ_EXEC_ERR_{nonce}__\nfatal\n__SQ_EXEC_E_{nonce}_9__\n"
                    );
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                } else if line.contains("multi-out") {
                    let reply = format!(
                        "__SQ_EXEC_S_{nonce}__\nalpha\nbeta\ngamma\n__SQ_EXEC_ERR_{nonce}__\n\n__SQ_EXEC_E_{nonce}_0__\n"
                    );
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                } else {
                    let reply = format!(
                        "__SQ_EXEC_S_{nonce}__\nhello-uds\n__SQ_EXEC_ERR_{nonce}__\n\n__SQ_EXEC_E_{nonce}_0__\n"
                    );
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });

        let unix_listener = bind_unix_listener(&sock_path).await.unwrap();
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp_addr = tcp_listener.local_addr().unwrap();
        let unix_task = tokio::spawn(run_unix_listener(
            unix_listener,
            Arc::clone(&state),
            sd_tx.subscribe(),
        ));
        let tcp_task = tokio::spawn(run_tcp_listener(
            tcp_listener,
            Arc::clone(&state),
            sd_tx.subscribe(),
        ));

        // Capabilities on UDS (no Bearer needed) advertises serial_exec=true.
        let uds_caps = unix_request(&sock_path, "GET", "/api/v1/capabilities", "").await;
        assert_eq!(uds_caps.status, 200);
        assert_eq!(uds_caps.json()["serial_exec"], true);
        assert_eq!(uds_caps.json()["serial_attached"], true);

        // Normal stdout over 0600 UDS without Bearer header.
        let uds_ok = unix_request(
            &sock_path,
            "POST",
            "/api/v1/serial/exec",
            r#"{"cmd":"echo hello-uds","shell":"sh","timeout_ms":2000}"#,
        )
        .await;
        assert_eq!(uds_ok.status, 200);
        let j_uds = uds_ok.json();
        assert_eq!(j_uds["ok"], true);
        assert_eq!(j_uds["exit_code"], 0);
        assert_eq!(j_uds["stdout"], "hello-uds");
        assert_eq!(j_uds["stderr"], "");
        assert_eq!(j_uds["timed_out"], false);
        assert!(j_uds["elapsed_ms"].is_u64());

        // TCP requires Bearer auth (401 without, 200 with).
        let tcp_post = |body: &'static str, auth: Option<&'static str>| async move {
            let mut stream = TcpStream::connect(tcp_addr).await.unwrap();
            stream
                .write_all(raw_request("POST", "/api/v1/serial/exec", body, auth).as_bytes())
                .await
                .unwrap();
            read_test_response(stream).await
        };
        assert_eq!(tcp_post(r#"{"cmd":"multi-out"}"#, None).await.status, 401);

        // Multiline output over TCP with Bearer.
        let tcp_ml = tcp_post(
            r#"{"cmd":"multi-out","shell":"bash"}"#,
            Some("Bearer serial-secret"),
        )
        .await;
        assert_eq!(tcp_ml.status, 200);
        let j_ml = tcp_ml.json();
        assert_eq!(j_ml["ok"], true);
        assert_eq!(j_ml["stdout"], "alpha\nbeta\ngamma");
        assert_eq!(j_ml["stderr"], "");

        // Non-zero exit code + stderr over TCP.
        let tcp_err = tcp_post(r#"{"cmd":"exit-9"}"#, Some("Bearer serial-secret")).await;
        assert_eq!(tcp_err.status, 200);
        let j_err = tcp_err.json();
        assert_eq!(j_err["ok"], false);
        assert_eq!(j_err["exit_code"], 9);
        assert_eq!(j_err["stdout"], "out-before-err");
        assert_eq!(j_err["stderr"], "fatal");
        assert_eq!(j_err["timed_out"], false);

        // Timeout over UDS.
        let uds_to = unix_request(
            &sock_path,
            "POST",
            "/api/v1/serial/exec",
            r#"{"cmd":"sleep-forever","timeout_ms":120}"#,
        )
        .await;
        assert_eq!(uds_to.status, 200);
        let j_to = uds_to.json();
        assert_eq!(j_to["ok"], false);
        assert_eq!(j_to["exit_code"], -1);
        assert_eq!(j_to["timed_out"], true);

        sd_tx.send(true).unwrap();
        let _ = unix_task.await;
        let _ = tcp_task.await;
        let _ = session_task.await;
        let _ = guest_task.await;
    }

    #[test]
    fn decode_ppm_p6_handles_comments_whitespace_first_pixel_16bit_and_rejects_corrupt() {
        // 2x1 PPM P6 with comment AND first pixel starting with 0x20 (' ') and 0x0A ('\n')
        // so we prove we consume EXACTLY one whitespace byte after maxval.
        let mut ppm = b"P6\n# generated by mock qemu\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[0x20, 0x0A, 0x7F, 0xFF, 0x00, 0x11]);
        let (w, h, rgb) = decode_ppm_p6(&ppm).expect("valid 8-bit ppm");
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgb, vec![0x20, 0x0A, 0x7F, 0xFF, 0x00, 0x11]);

        // 1x1 16-bit maxval=65535 -> scaled cleanly to 8-bit RGB.
        let mut ppm16 = b"P6 1 1 65535 ".to_vec();
        ppm16.extend_from_slice(&[0xFF, 0xFF, 0x80, 0x00, 0x00, 0x00]);
        let (w16, h16, rgb16) = decode_ppm_p6(&ppm16).expect("valid 16-bit ppm");
        assert_eq!((w16, h16), (1, 1));
        assert_eq!(rgb16, vec![255, 128, 0]);

        // Corrupt headers / truncated pixels rejected.
        assert!(decode_ppm_p6(b"P3\n1 1\n255\n0 0 0").is_err());
        assert!(decode_ppm_p6(b"P6\n2 2\n255\n123").is_err());
        assert!(decode_ppm_p6(b"P6\n0 2\n255\n").is_err());
    }

    #[tokio::test]
    async fn vm_control_endpoints_end_to_end_over_mock_qmp_and_qga_unix_sockets() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let mut rnd = [0u8; 4];
        let _ = getrandom::fill(&mut rnd);
        let tmp = std::env::temp_dir().join(format!(
            "selkies-vm-tier1-{}-{:08x}",
            std::process::id(),
            u32::from_le_bytes(rnd)
        ));
        fn response_bytes(resp: &HttpResponse) -> &[u8] {
            match &resp.body {
                ResponseBody::Owned(b) => b.as_slice(),
                ResponseBody::Shared(b) => b.as_ref(),
            }
        }
        let transfer_dir = tmp.join("transfer");
        let media_dir = tmp.join("media");
        let outside_dir = tmp.join("outside");
        std::fs::create_dir_all(&transfer_dir).unwrap();
        std::fs::create_dir_all(&media_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::create_dir_all(transfer_dir.join(".sqpart")).unwrap();

        let iso_in_transfer = transfer_dir.join("drivers.iso");
        let iso_in_media = media_dir.join("installer.iso");
        let secret_outside = outside_dir.join("host-secret.img");
        let staging_iso = transfer_dir.join(".sqpart").join("partial.iso");
        std::fs::write(&iso_in_transfer, b"ISO-TRANSFER").unwrap();
        std::fs::write(&iso_in_media, b"ISO-MEDIA").unwrap();
        std::fs::write(&secret_outside, b"HOST-SECRET").unwrap();
        std::fs::write(&staging_iso, b"PARTIAL").unwrap();
        let escaping_link = transfer_dir.join("escape.iso");
        std::os::unix::fs::symlink(&secret_outside, &escaping_link).unwrap();

        // 1. Unset QMP_SOCKET -> capabilities vm_control=false and /api/v1/vm/* returns 404 cleanly.
        let hub = Arc::new(FrameSnapshotHub::new());
        let (no_qmp_state, _rx0) = test_state(test_config(None, Some("tok")), Arc::clone(&hub));
        let cap_off = route_inner(
            &Request {
                method: "GET".to_string(),
                path: "/api/v1/capabilities".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            Transport::Unix,
            &no_qmp_state,
        )
        .await
        .unwrap();
        let cap_off_json: Value = serde_json::from_slice(response_bytes(&cap_off)).unwrap();
        assert_eq!(cap_off_json["vm_control"], false);

        let unset_err = route_inner(
            &Request {
                method: "GET".to_string(),
                path: "/api/v1/vm/status".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            Transport::Unix,
            &no_qmp_state,
        )
        .await
        .unwrap_err();
        assert_eq!(unset_err.status, 404);

        // 2. Unattached QMP_SOCKET (socket path does not exist) -> 503 cleanly.
        let mut bad_cfg = test_config(None, Some("tok"));
        bad_cfg.qmp_socket = Some(tmp.join("missing-qmp.sock"));
        let (bad_qmp_state, _rx_bad) = test_state(bad_cfg, Arc::clone(&hub));
        let unattached_err = route_inner(
            &Request {
                method: "GET".to_string(),
                path: "/api/v1/vm/status".to_string(),
                query: HashMap::new(),
                headers: HashMap::new(),
                body: Vec::new(),
                keep_alive: false,
            },
            Transport::Unix,
            &bad_qmp_state,
        )
        .await
        .unwrap_err();
        assert_eq!(unattached_err.status, 503);

        // 3. Spin up mock QMP + mock QGA Unix socket servers.
        let qmp_path = tmp.join("qmp.sock");
        let qga_path = tmp.join("qga.sock");
        let qmp_listener = UnixListener::bind(&qmp_path).unwrap();
        let qga_listener = UnixListener::bind(&qga_path).unwrap();

        let recorded_cmds = Arc::new(std::sync::Mutex::new(Vec::<(String, Value)>::new()));
        let recorded_cmds_srv = Arc::clone(&recorded_cmds);
        let last_screendump_path = Arc::new(std::sync::Mutex::new(Option::<PathBuf>::None));
        let last_screendump_srv = Arc::clone(&last_screendump_path);
        let net_mode = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let net_mode_srv = Arc::clone(&net_mode);

        let qmp_srv = tokio::spawn(async move {
            let (stream, _) = qmp_listener.accept().await.unwrap();
            let mut r = BufReader::new(stream);
            r.get_mut()
                .write_all(
                    b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11}},\"capabilities\":[]}}\n",
                )
                .await
                .unwrap();
            let mut line = String::new();
            let mut running = true;
            loop {
                line.clear();
                let n = r.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                let cmd = req["execute"].as_str().unwrap().to_string();
                let args = req.get("arguments").cloned().unwrap_or(Value::Null);
                if cmd != "qmp_capabilities" {
                    recorded_cmds_srv
                        .lock()
                        .unwrap()
                        .push((cmd.clone(), args.clone()));
                }
                let reply = match cmd.as_str() {
                    "qmp_capabilities" => json!({"return": {}, "id": id}),
                    "query-status" => json!({
                        "return": {
                            "status": if running { "running" } else { "paused" },
                            "running": running,
                            "singlestep": false
                        },
                        "id": id
                    }),
                    "query-blockstats" => json!({
                        "return": [
                            {"device": "vda", "stats": {"rd_bytes": 4096, "wr_bytes": 8192, "rd_operations": 4, "wr_operations": 8}},
                            {"device": "ide1-cd0", "stats": {"rd_bytes": 1024, "wr_bytes": 0, "rd_operations": 1, "wr_operations": 0}}
                        ],
                        "id": id
                    }),
                    "stop" => {
                        running = false;
                        json!({"return": {}, "id": id})
                    }
                    "cont" => {
                        running = true;
                        json!({"return": {}, "id": id})
                    }
                    "system_powerdown"
                    | "system_reset"
                    | "quit"
                    | "set_link"
                    | "eject"
                    | "blockdev-change-medium" => json!({"return": {}, "id": id}),
                    "query-pci" => match net_mode_srv.load(Ordering::Relaxed) {
                        0 => json!({
                            "return": [{
                                "bus": 0,
                                "devices": [{
                                    "qdev_id": "net0",
                                    "class_info": {"class": 0x0200, "desc": "Ethernet controller"}
                                }]
                            }],
                            "id": id
                        }),
                        _ => json!({"return": [{"bus": 0, "devices": []}], "id": id}),
                    },
                    "qom-list" => match net_mode_srv.load(Ordering::Relaxed) {
                        1 => json!({
                            "return": [
                                {"name": "nic-qom", "type": "child<e1000e>"}
                            ],
                            "id": id
                        }),
                        _ => json!({"return": [], "id": id}),
                    },
                    "query-block" => json!({
                        "return": [
                            {"device": "vda", "removable": false},
                            {"device": "ide1-cd0", "removable": true}
                        ],
                        "id": id
                    }),
                    "screendump" => {
                        let fname = args["filename"].as_str().unwrap();
                        *last_screendump_srv.lock().unwrap() = Some(PathBuf::from(fname));
                        // Write a valid 8x4 PPM P6 image with header comment.
                        let mut ppm = b"P6\n# bios screen\n8 4\n255\n".to_vec();
                        for y in 0..4u8 {
                            for x in 0..8u8 {
                                ppm.push(x * 30);
                                ppm.push(y * 60);
                                ppm.push(180);
                            }
                        }
                        std::fs::write(fname, &ppm).unwrap();
                        json!({"return": {}, "id": id})
                    }
                    other => panic!("unexpected mock QMP cmd: {other}"),
                };
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(b'\n');
                if r.get_mut().write_all(&out).await.is_err() {
                    break;
                }
            }
        });

        let qga_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let qga_hits_srv = Arc::clone(&qga_hits);
        let qga_srv = tokio::spawn(async move {
            while let Ok((stream, _)) = qga_listener.accept().await {
                qga_hits_srv.fetch_add(1, Ordering::Relaxed);
                let mut r = BufReader::new(stream);
                let mut raw = Vec::new();
                let _ = r.read_until(b'\n', &mut raw).await;
                let json_start = raw.iter().position(|&b| b == b'{').unwrap_or(0);
                let sync_req: Value = serde_json::from_slice(&raw[json_start..]).unwrap();
                let id = sync_req["arguments"]["id"].as_i64().unwrap();
                let mut resp = vec![0xFFu8];
                resp.extend_from_slice(format!("{{\"return\":{id}}}\n").as_bytes());
                r.get_mut().write_all(&resp).await.unwrap();
                let mut set_line = String::new();
                let _ = r.read_line(&mut set_line).await;
                let set_req: Value = serde_json::from_str(&set_line).unwrap();
                assert_eq!(set_req["execute"], "guest-set-time");
                r.get_mut().write_all(b"{\"return\":{}}\n").await.unwrap();
            }
        });

        let mut cfg = test_config(None, Some("tok"));
        cfg.qmp_socket = Some(qmp_path.clone());
        cfg.qga_socket = Some(qga_path.clone());
        cfg.file_transfer_dir = transfer_dir.clone();
        cfg.media_dirs = vec![media_dir.clone()];
        let (state, _rx) = test_state(cfg, Arc::clone(&hub));

        let call = |method: &str, path: &str, query: Vec<(&str, &str)>, body: Option<Value>| {
            let st = Arc::clone(&state);
            let m = method.to_string();
            let p = path.to_string();
            let q: HashMap<String, String> = query
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let b = body
                .map(|v| serde_json::to_vec(&v).unwrap())
                .unwrap_or_default();
            async move {
                route_inner(
                    &Request {
                        method: m,
                        path: p,
                        query: q,
                        headers: HashMap::new(),
                        body: b,
                        keep_alive: false,
                    },
                    Transport::Unix,
                    &st,
                )
                .await
            }
        };

        // Capabilities advertises vm_control: true
        let cap_resp = call("GET", "/api/v1/capabilities", vec![], None)
            .await
            .unwrap();
        let cap_json: Value = serde_json::from_slice(response_bytes(&cap_resp)).unwrap();
        assert_eq!(cap_json["vm_control"], true);

        // GET /api/v1/info includes best-effort vm_status summary
        let info_resp = call("GET", "/api/v1/info", vec![], None).await.unwrap();
        let info_json: Value = serde_json::from_slice(response_bytes(&info_resp)).unwrap();
        assert_eq!(info_json["vm_status"]["status"], "running");
        assert_eq!(info_json["vm_status"]["running"], true);
        assert_eq!(info_json["vm_status"]["singlestep"], false);

        // GET /api/v1/vm/status returns status + aggregated block_io
        let status_resp = call("GET", "/api/v1/vm/status", vec![], None)
            .await
            .unwrap();
        let status_json: Value = serde_json::from_slice(response_bytes(&status_resp)).unwrap();
        assert_eq!(status_json["ok"], true);
        assert_eq!(status_json["status"], "running");
        assert_eq!(status_json["running"], true);
        assert_eq!(status_json["singlestep"], false);
        assert_eq!(status_json["block_io"]["rd_bytes"], 5120);
        assert_eq!(status_json["block_io"]["wr_bytes"], 8192);
        assert_eq!(status_json["block_io"]["rd_ops"], 5);
        assert_eq!(status_json["block_io"]["wr_ops"], 8);

        // POST /api/v1/vm/pause -> stop
        let pause_resp = call("POST", "/api/v1/vm/pause", vec![], None)
            .await
            .unwrap();
        let pause_json: Value = serde_json::from_slice(response_bytes(&pause_resp)).unwrap();
        assert_eq!(
            pause_json,
            json!({"ok": true, "status": "paused", "running": false})
        );

        // POST /api/v1/vm/resume -> cont + QGA clock sync
        let resume_resp = call("POST", "/api/v1/vm/resume", vec![], None)
            .await
            .unwrap();
        let resume_json: Value = serde_json::from_slice(response_bytes(&resume_resp)).unwrap();
        assert_eq!(
            resume_json,
            json!({"ok": true, "status": "running", "running": true, "clock_synced": true})
        );
        assert_eq!(qga_hits.load(Ordering::Relaxed), 1);

        // POST /api/v1/vm/resume with sync_clock: false skips QGA
        let resume_nosync = call(
            "POST",
            "/api/v1/vm/resume",
            vec![],
            Some(json!({"sync_clock": false})),
        )
        .await
        .unwrap();
        let nosync_json: Value = serde_json::from_slice(response_bytes(&resume_nosync)).unwrap();
        assert_eq!(nosync_json["clock_synced"], false);
        assert_eq!(qga_hits.load(Ordering::Relaxed), 1);

        // POST /api/v1/vm/power: shutdown ok without confirm; reset/poweroff require confirm: true
        let sd_resp = call(
            "POST",
            "/api/v1/vm/power",
            vec![],
            Some(json!({"action": "shutdown"})),
        )
        .await
        .unwrap();
        assert_eq!(sd_resp.status, 200);
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/power",
                vec![],
                Some(json!({"action": "reset"})),
            )
            .await
            .unwrap_err()
            .status,
            400
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/power",
                vec![],
                Some(json!({"action": "poweroff", "confirm": false})),
            )
            .await
            .unwrap_err()
            .status,
            400
        );
        // Unknown field rejected by deny_unknown_fields
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/power",
                vec![],
                Some(json!({"action": "shutdown", "extra": 1})),
            )
            .await
            .unwrap_err()
            .status,
            400
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/power",
                vec![],
                Some(json!({"action": "reset", "confirm": true})),
            )
            .await
            .unwrap()
            .status,
            200
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/power",
                vec![],
                Some(json!({"action": "poweroff", "confirm": true})),
            )
            .await
            .unwrap()
            .status,
            200
        );

        // POST /api/v1/vm/network/link: explicit + auto-discover (PCI, QOM, 404 none)
        let net_exp = call(
            "POST",
            "/api/v1/vm/network/link",
            vec![],
            Some(json!({"up": false, "name": "eth-custom"})),
        )
        .await
        .unwrap();
        let net_exp_json: Value = serde_json::from_slice(response_bytes(&net_exp)).unwrap();
        assert_eq!(
            net_exp_json,
            json!({"ok": true, "name": "eth-custom", "up": false})
        );

        net_mode.store(0, Ordering::Relaxed);
        let net_pci = call(
            "POST",
            "/api/v1/vm/network/link",
            vec![],
            Some(json!({"up": true})),
        )
        .await
        .unwrap();
        let net_pci_json: Value = serde_json::from_slice(response_bytes(&net_pci)).unwrap();
        assert_eq!(net_pci_json["name"], "net0");

        net_mode.store(1, Ordering::Relaxed);
        let net_qom = call(
            "POST",
            "/api/v1/vm/network/link",
            vec![],
            Some(json!({"up": false})),
        )
        .await
        .unwrap();
        let net_qom_json: Value = serde_json::from_slice(response_bytes(&net_qom)).unwrap();
        assert_eq!(net_qom_json["name"], "nic-qom");

        net_mode.store(2, Ordering::Relaxed);
        let net_none = call(
            "POST",
            "/api/v1/vm/network/link",
            vec![],
            Some(json!({"up": true})),
        )
        .await
        .unwrap_err();
        assert_eq!(net_none.status, 404);

        // POST /api/v1/vm/media: eject auto-discovered CD-ROM + insert allowlist + security rejections
        let eject_resp = call(
            "POST",
            "/api/v1/vm/media",
            vec![],
            Some(json!({"action": "eject"})),
        )
        .await
        .unwrap();
        let eject_json: Value = serde_json::from_slice(response_bytes(&eject_resp)).unwrap();
        assert_eq!(
            eject_json,
            json!({"ok": true, "action": "eject", "device": "ide1-cd0"})
        );

        // Allowed inside FILE_TRANSFER_DIR (relative and absolute) & MEDIA_DIR
        let ins_transfer = call(
            "POST",
            "/api/v1/vm/media",
            vec![],
            Some(json!({"action": "insert", "path": "drivers.iso"})),
        )
        .await
        .unwrap();
        assert_eq!(ins_transfer.status, 200);
        let ins_media = call(
            "POST",
            "/api/v1/vm/media",
            vec![],
            Some(json!({"action": "insert", "path": iso_in_media.to_str().unwrap()})),
        )
        .await
        .unwrap();
        assert_eq!(ins_media.status, 200);

        // Reject empty path, `..` traversal, NUL byte, arbitrary host path, symlink escape, `.sqpart`
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/media",
                vec![],
                Some(json!({"action": "insert", "path": ""})),
            )
            .await
            .unwrap_err()
            .status,
            400
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/media",
                vec![],
                Some(json!({"action": "insert", "path": "../outside/host-secret.img"})),
            )
            .await
            .unwrap_err()
            .status,
            400
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/media",
                vec![],
                Some(json!({"action": "insert", "path": "drivers.iso\0.png"})),
            )
            .await
            .unwrap_err()
            .status,
            400
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/media",
                vec![],
                Some(json!({"action": "insert", "path": secret_outside.to_str().unwrap()})),
            )
            .await
            .unwrap_err()
            .status,
            403
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/media",
                vec![],
                Some(json!({"action": "insert", "path": escaping_link.to_str().unwrap()})),
            )
            .await
            .unwrap_err()
            .status,
            403
        );
        assert_eq!(
            call(
                "POST",
                "/api/v1/vm/media",
                vec![],
                Some(json!({"action": "insert", "path": ".sqpart/partial.iso"})),
            )
            .await
            .unwrap_err()
            .status,
            403
        );

        // GET & POST /api/v1/vm/screendump -> JPEG default & PNG with max_width + temp PPM deleted
        let dump_jpg = call(
            "GET",
            "/api/v1/vm/screendump",
            vec![("quality", "85")],
            None,
        )
        .await
        .unwrap();
        assert_eq!(dump_jpg.status, 200);
        assert_eq!(dump_jpg.content_type, "image/jpeg");
        let jpg_bytes = response_bytes(&dump_jpg);
        assert!(
            jpg_bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
            "expected JPEG SOI"
        );
        let temp_ppm_1 = last_screendump_path.lock().unwrap().clone().unwrap();
        assert!(
            !temp_ppm_1.exists(),
            "temp PPM {} must be deleted immediately after read",
            temp_ppm_1.display()
        );

        let dump_png = call(
            "POST",
            "/api/v1/vm/screendump",
            vec![("format", "png"), ("max_width", "4")],
            None,
        )
        .await
        .unwrap();
        assert_eq!(dump_png.status, 200);
        assert_eq!(dump_png.content_type, "image/png");
        let png_bytes = response_bytes(&dump_png);
        assert!(png_bytes.starts_with(PNG_MAGIC), "expected PNG magic");
        let width_hdr = dump_png
            .extra_headers
            .iter()
            .find(|(k, _)| k == "X-Screendump-Width")
            .map(|(_, v)| v.as_str());
        assert_eq!(width_hdr, Some("4"));
        let temp_ppm_2 = last_screendump_path.lock().unwrap().clone().unwrap();
        assert!(!temp_ppm_2.exists());

        // POST /api/v1/actions/batch supports `vm_pause` and `vm_resume` steps directly.
        let batch_resp = call(
            "POST",
            "/api/v1/actions/batch",
            vec![],
            Some(json!({
                "actions": [
                    {"action": "vm_pause"},
                    {"action": "vm_resume", "sync_clock": false}
                ]
            })),
        )
        .await
        .unwrap();
        assert_eq!(batch_resp.status, 200);
        let batch_json: Value = serde_json::from_slice(response_bytes(&batch_resp)).unwrap();
        assert_eq!(batch_json["ok"], true);
        assert_eq!(batch_json["steps"][0]["action"], "vm_pause");
        assert_eq!(batch_json["steps"][0]["data"]["status"], "paused");
        assert_eq!(batch_json["steps"][1]["action"], "vm_resume");
        assert_eq!(batch_json["steps"][1]["data"]["status"], "running");
        assert_eq!(batch_json["steps"][1]["data"]["clock_synced"], false);

        // Verify QMP saw exact expected commands.
        let cmds: Vec<String> = recorded_cmds
            .lock()
            .unwrap()
            .iter()
            .map(|(c, _)| c.clone())
            .collect();
        assert!(cmds.contains(&"stop".to_string()));
        assert!(cmds.contains(&"cont".to_string()));
        assert!(cmds.contains(&"system_powerdown".to_string()));
        assert!(cmds.contains(&"system_reset".to_string()));
        assert!(cmds.contains(&"quit".to_string()));
        assert!(cmds.contains(&"set_link".to_string()));
        assert!(cmds.contains(&"eject".to_string()));
        assert!(cmds.contains(&"blockdev-change-medium".to_string()));
        assert!(cmds.contains(&"screendump".to_string()));

        state.shared_qmp.set(None).await;
        drop(state);
        qga_srv.abort();
        let _ = qmp_srv.await;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
