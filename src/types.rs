//! Shared event and media types connecting the QEMU D-Bus backend, the
//! Wayland Smithay frontend (`src/wayland/*`), and the supervisor layer.

use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{Notify, mpsc, oneshot};

/// Pixman format codes emitted by QEMU `org.qemu.Display1.Listener` (`Scanout`
/// and `ScanoutMap`), matching Pixman's `PIXMAN_FORMAT(bpp, type, a, r, g, b)`
/// encoding. Each names its channels from a pixel's highest byte down, so on
/// little-endian hosts `PIXMAN_X8R8G8B8` and `PIXMAN_A8R8G8B8` match Wayland
/// `wl_shm::Format::Xrgb8888` / `Argb8888` byte-for-byte with zero swizzling.
pub const PIXMAN_X8R8G8B8: u32 = 0x2002_0888;
pub const PIXMAN_A8R8G8B8: u32 = 0x2002_8888;
pub const PIXMAN_X8B8G8R8: u32 = 0x2003_0888;
pub const PIXMAN_A8B8G8R8: u32 = 0x2003_8888;
pub const PIXMAN_B8G8R8X8: u32 = 0x2008_0888;
pub const PIXMAN_B8G8R8A8: u32 = 0x2008_8888;
pub const PIXMAN_R8G8B8X8: u32 = 0x2009_0888;
pub const PIXMAN_R8G8B8A8: u32 = 0x2009_8888;

/// QEMU `org.qemu.Display1.Clipboard` selection constants.
pub const CLIPBOARD_SELECTION_CLIPBOARD: u32 = 0;
pub const CLIPBOARD_SELECTION_PRIMARY: u32 = 1;
pub const CLIPBOARD_SELECTION_SECONDARY: u32 = 2;

/// UTF-8 text MIME type used by QEMU `org.qemu.Display1.Clipboard`.
pub const CLIPBOARD_MIME_UTF8: &str = "text/plain;charset=utf-8";
/// PNG image MIME type used by QEMU `org.qemu.Display1.Clipboard`.
pub const CLIPBOARD_MIME_PNG: &str = "image/png";
/// Maximum PNG payload accepted in either clipboard direction.
pub const MAX_CLIPBOARD_PNG_BYTES: usize = 16 * 1024 * 1024;

/// Callback returning the number of active Selkies viewers (e.g. established
/// TCP connections on `SELKIES_PORT`), used to gate the QMP refresh pump.
pub type ViewerCountFn = Arc<dyn Fn() -> usize + Send + Sync>;

/// Multi-touch event kind matching QEMU `org.qemu.Display1.MultiTouch.SendEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TouchKind {
    Begin = 0,
    Update = 1,
    End = 2,
    Cancel = 3,
}

impl TouchKind {
    pub fn as_u32(self) -> u32 {
        self as u32
    }
}

/// Clipboard event exchanged between Wayland (`ext_data_control_manager_v1`
/// / `zwlr_data_control_manager_v1`) and QEMU (`org.qemu.Display1.Clipboard`).
/// Bytes to the left of the console in a shared framebuffer row.
///
/// A packed 32-bit image fills the row (`width * 4 == stride`), so its byte
/// offset starts the first row even when a header prefix takes up only part of
/// a stride. Wider rows keep `offset % stride` as a horizontal pixel crop
/// (e.g. Xorg side-by-side dual-screen framebuffers).
#[inline]
pub const fn scanout_left_bytes(offset: u32, width: u32, stride: u32) -> u32 {
    if stride == 0 {
        return 0;
    }
    match width.checked_mul(4) {
        Some(row_bytes) if row_bytes == stride => 0,
        _ => offset % stride,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// Peer claims clipboard ownership with UTF-8 text payload.
    Grab { selection: u32, text: String },
    /// Peer claims clipboard ownership with a bounded PNG payload.
    GrabPng { selection: u32, png: Vec<u8> },
    /// Peer releases clipboard ownership.
    Release { selection: u32 },
}

/// Lock-free synchronization gate shared between Wayland (`src/wayland/*`) and
/// the QEMU clipboard bridge (`src/dbus/{clipboard,vdagent,display}.rs`).
///
/// Tracks in-flight Wayland clipboard pipe reads and queued host->guest `Grab`
/// flushes so `Ctrl+V` / `Cmd+V` can wait briefly (`<= 80 ms` cap on the
/// Wayland side) for the freshly copied host clipboard selection to flush into
/// QEMU before delivering `KEY_V` to the guest.
#[derive(Default)]
pub struct ClipboardSyncGate {
    reads_in_flight: AtomicU32,
    pending_gen: AtomicU64,
    flushed_gen: AtomicU64,
    notify: Notify,
}

impl ClipboardSyncGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Marks one Wayland host clipboard read as in-flight and returns an RAII
    /// guard that decrements the counter and notifies waiters on drop.
    pub fn begin_read(self: &Arc<Self>) -> ClipboardReadGuard {
        self.reads_in_flight.fetch_add(1, Ordering::AcqRel);
        ClipboardReadGuard {
            gate: Arc::clone(self),
        }
    }

    /// Marks a host->guest clipboard `Grab` as enqueued toward QEMU. Call this
    /// *before* dropping [`ClipboardReadGuard`] so there is zero race window
    /// between pipe-read completion and QEMU dispatch.
    pub fn note_grab_queued(&self) -> u64 {
        self.pending_gen.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Marks all queued host->guest grabs up to the current generation as
    /// flushed onto QEMU and immediately wakes any deferred `Ctrl+V` waiter.
    pub fn note_grab_flushed(&self) {
        let cur = self.pending_gen.load(Ordering::Acquire);
        self.flushed_gen.fetch_max(cur, Ordering::AcqRel);
        self.notify.notify_waiters();
    }

    /// Returns `true` while a Wayland host clipboard read is in flight or a
    /// host->guest `Grab` has not yet flushed onto QEMU.
    pub fn is_busy(&self) -> bool {
        self.reads_in_flight.load(Ordering::Acquire) > 0
            || self.flushed_gen.load(Ordering::Acquire) < self.pending_gen.load(Ordering::Acquire)
    }

    /// Notification future woken whenever a read finishes or a grab flushes.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }
}

/// RAII guard for an in-flight Wayland host clipboard read tracked by
/// [`ClipboardSyncGate`].
pub struct ClipboardReadGuard {
    gate: Arc<ClipboardSyncGate>,
}

impl Drop for ClipboardReadGuard {
    fn drop(&mut self) {
        let mut cur = self.gate.reads_in_flight.load(Ordering::Acquire);
        while cur > 0 {
            match self.gate.reads_in_flight.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        if !self.gate.is_busy() {
            self.gate.notify.notify_waiters();
        }
    }
}

/// Bidirectional clipboard channel pair handed to the Wayland client when
/// `QEMU_DBUS_CLIPBOARD=1` is active.
pub struct ClipboardEndpoints {
    /// Outgoing clipboard updates from Wayland -> QEMU D-Bus guest.
    pub to_guest: mpsc::Sender<ClipboardEvent>,
    /// Incoming clipboard updates from QEMU D-Bus guest -> Wayland.
    pub from_guest: mpsc::Receiver<ClipboardEvent>,
    /// Optional paste-ordering synchronization gate shared with the QEMU D-Bus
    /// clipboard bridge (`Some` when `QEMU_DBUS_CLIPBOARD=1`).
    pub sync_gate: Option<Arc<ClipboardSyncGate>>,
}

/// RAII slot-ownership lease attached to a zero-copy [`DisplayEvent::ScanoutMap`].
///
/// Used by negotiated SQSH v2 3-slot ownership so the host holds a slot in
/// `IN_USE` until Smithay emits `wl_buffer.release` (or until an unattached
/// event is superseded in [`DisplayMailbox`] or torn down on disconnect),
/// guaranteeing zero premature overwrite races and zero slot deadlocks.
pub struct ScanoutLease {
    on_release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl ScanoutLease {
    pub fn new<F: FnOnce() + Send + Sync + 'static>(on_release: F) -> Self {
        Self {
            on_release: Some(Box::new(on_release)),
        }
    }
}

impl std::fmt::Debug for ScanoutLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanoutLease")
            .field("active", &self.on_release.is_some())
            .finish()
    }
}

impl Drop for ScanoutLease {
    fn drop(&mut self) {
        if let Some(release) = self.on_release.take() {
            release();
        }
    }
}

/// Display events produced by `src/dbus/display.rs` and consumed by
/// `src/wayland/surface.rs`.
#[derive(Debug)]
pub enum DisplayEvent {
    /// Zero-copy shared-memory scanout from `org.qemu.Display1.Listener.Unix.Map`.
    /// `fd` has already been validated against `offset + height * stride <= file_size`
    /// and may be handed directly to `wl_shm::create_pool`.
    ScanoutMap {
        console_idx: u32,
        fd: OwnedFd,
        /// `(st_dev, st_ino)` identifies the backing file across duplicated fds.
        backing_id: (u64, u64),
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        /// Exact damage for a same-geometry slot flip; `None` damages the full frame.
        damage: Option<(i32, i32, i32, i32)>,
        /// Optional SQSH v2 slot lease released once Smithay emits `wl_buffer.release`
        /// or this unattached frame is superseded/dropped.
        lease: Option<ScanoutLease>,
    },
    /// Dirty rectangle inside the currently active `ScanoutMap` buffer.
    UpdateMap {
        console_idx: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Inline full-frame scanout fallback (`org.qemu.Display1.Listener.Scanout`).
    ScanoutInline {
        console_idx: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        data: Vec<u8>,
    },
    /// Inline dirty rectangle fallback (`org.qemu.Display1.Listener.Update`).
    UpdateInline {
        console_idx: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        pixman_format: u32,
        data: Vec<u8>,
    },
    /// Zero-copy DMA-BUF scanout (`org.qemu.Display1.Listener.Unix.ScanoutDMABUF2`).
    ScanoutDmabuf {
        console_idx: u32,
        fds: Vec<OwnedFd>,
        offsets: Vec<u32>,
        strides: Vec<u32>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        backing_width: u32,
        backing_height: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    },
    /// Dirty rectangle on the active DMA-BUF scanout (`UpdateDMABUF`).
    UpdateDmabuf {
        console_idx: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        /// Completed only after the Wayland connection has flushed this update.
        ack: Option<oneshot::Sender<()>>,
    },
    /// Hardware cursor sprite (`org.qemu.Display1.Listener.CursorDefine`).
    /// `data` is 32-bit ARGB pixels (`width * height * 4` bytes).
    CursorDefine {
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: Vec<u8>,
    },
    /// Hardware cursor visibility and position (`org.qemu.Display1.Listener.MouseSet`).
    CursorPos { x: i32, y: i32, on: bool },
    /// Guest display output disabled (`org.qemu.Display1.Listener.Disable`).
    Disable { console_idx: u32 },
}

/// Input and resize events produced by `src/wayland/seat.rs` / `surface.rs`
/// and consumed by `src/dbus/display.rs`.
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    /// Keyboard event carrying raw Linux evdev keycode (NO X11 `+8` offset).
    Key { evdev_code: u32, pressed: bool },
    /// Absolute pointer position within the Wayland surface for `console_idx`,
    /// optionally carrying any unaccelerated relative delta delivered in the
    /// same `wl_pointer::Event::Frame`.
    PointerMotionAbs {
        console_idx: u32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
        delta: Option<(f64, f64)>,
    },
    /// Unaccelerated relative pointer motion (`zwp_relative_pointer_v1`) for
    /// pointer-lock / raw pointer mode on `console_idx`.
    PointerMotionRel { console_idx: u32, dx: f64, dy: f64 },
    /// Pointer button event carrying Linux `BTN_*` code (`0x110` = left, `0x111` = right, `0x112` = middle).
    PointerButton {
        console_idx: u32,
        linux_button: u32,
        pressed: bool,
    },
    /// Scroll wheel detents (`vertical_steps > 0` = wheel up, `< 0` = wheel down).
    PointerAxis {
        console_idx: u32,
        vertical_steps: i32,
        horizontal_steps: i32,
    },
    /// Multi-touch gesture event from `wl_touch` forwarded to `org.qemu.Display1.MultiTouch.SendEvent`.
    Touch {
        console_idx: u32,
        kind: TouchKind,
        slot: u64,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
    },
    /// Wayland surface resize (`xdg_toplevel::configure` / `wl_output::done`)
    /// forwarded to QEMU `Console.SetUIInfo` (or `UIInfo.Apply` on QEMU 11.2+
    /// when `refresh_mhz > 0`) on `console_idx`.
    /// `scale_120` is fractional scale in 1/120th units (`120` = 1.0x).
    /// `width_mm` / `height_mm` (`0` = unknown, derive from `scale_120`) and
    /// `refresh_mhz` (`0` = unknown) propagate physical display density and
    /// refresh rate from `wl_output`.
    Resize {
        console_idx: u32,
        width: u32,
        height: u32,
        scale_120: u32,
        width_mm: u16,
        height_mm: u16,
        refresh_mhz: u32,
    },
    /// Secondary Wayland output removed (`wl_registry::global_remove` or secondary
    /// `xdg_toplevel::close`) — unplugs `Console_{console_idx}` via zero-sized `SetUIInfo`.
    OutputDisable { console_idx: u32 },
    /// Host clipboard update ordered in-band with input events so any paste
    /// shortcut or menu click following a copy arrives after the guest grab.
    Clipboard(ClipboardEvent),
    /// Release all held keys and pointer buttons (e.g. pointer leave / disconnect).
    ReleaseAll,
}

/// Returns true when the given QEMU pixman format is 32-bit `xRGB`/`ARGB`
/// matching Wayland `wl_shm::Format::Xrgb8888` / `Argb8888` without swizzle.
pub fn is_native_xrgb_pixman(pixman_format: u32) -> bool {
    matches!(pixman_format, PIXMAN_X8R8G8B8 | PIXMAN_A8R8G8B8)
}

/// Returns bytes per pixel for supported 32-bit QEMU pixman formats, or `None`
/// if unsupported.
pub fn pixman_bpp(pixman_format: u32) -> Option<u32> {
    match pixman_format {
        PIXMAN_X8R8G8B8 | PIXMAN_A8R8G8B8 | PIXMAN_X8B8G8R8 | PIXMAN_A8B8G8R8 | PIXMAN_B8G8R8X8
        | PIXMAN_B8G8R8A8 | PIXMAN_R8G8B8X8 | PIXMAN_R8G8B8A8 => Some(4),
        _ => None,
    }
}

fn union_damage_rect(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
    let x1 = a.0.min(b.0);
    let y1 = a.1.min(b.1);
    let r1 = a.0.saturating_add(a.2).max(b.0.saturating_add(b.2));
    let b1 = a.1.saturating_add(a.3).max(b.1.saturating_add(b.3));
    (x1, y1, r1.saturating_sub(x1), b1.saturating_sub(y1))
}

/// Maximum number of QEMU consoles (`Console_0..Console_7`) tracked by
/// [`DisplayMailbox`] and dynamic D-Bus console listener discovery.
pub const MAX_CONSOLES: usize = 8;

/// Per-console latest-frame mailbox for replaceable zero-copy SHM/Map frames
/// (`ScanoutMap` / `UpdateMap`).
///
/// Overwrites stale unconsumed frames in O(1) while coalescing dirty rectangles
/// so slow downstream CPU encoding (`x264`) never builds up a 64-frame queue
/// or backpressures QEMU / `SQSH`. Ordered control barriers (`Disable`,
/// `Cursor*`, `ScanoutInline`, `UpdateInline`, `ScanoutDmabuf`, `UpdateDmabuf`)
/// bypass the mailbox onto the ordered `mpsc` control channel; mode-switch and
/// `Disable` barriers clear any pending stale frame for that console first.
pub struct DisplayMailbox {
    slots: Mutex<[Option<(u64, DisplayEvent)>; MAX_CONSOLES]>,
    notify: Notify,
    superseded: AtomicU64,
    barrier_gen: AtomicU64,
    applied_barrier_gen: AtomicU64,
}

impl Default for DisplayMailbox {
    fn default() -> Self {
        Self {
            slots: Mutex::new(std::array::from_fn(|_| None)),
            notify: Notify::new(),
            superseded: AtomicU64::new(0),
            barrier_gen: AtomicU64::new(0),
            applied_barrier_gen: AtomicU64::new(0),
        }
    }
}

impl DisplayMailbox {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Publishes `ev` into the per-console mailbox if it is a replaceable
    /// `ScanoutMap`/`UpdateMap` event for a console `< MAX_CONSOLES`, returning
    /// `None`. Control barriers are tagged with a monotonic `barrier_gen` and
    /// returned as `Some(ev)` for the ordered `mpsc` channel (clearing any
    /// stale pending frame on `Disable`/`ScanoutInline`/`ScanoutDmabuf`).
    pub fn publish(&self, ev: DisplayEvent) -> Option<DisplayEvent> {
        match ev {
            DisplayEvent::ScanoutMap { console_idx, .. }
            | DisplayEvent::UpdateMap { console_idx, .. }
                if (console_idx as usize) < MAX_CONSOLES =>
            {
                let slot_idx = console_idx as usize;
                let mut guard = self.slots.lock().unwrap();
                let bgen = self.barrier_gen.load(Ordering::Acquire);
                let prev = guard[slot_idx].take();
                let was_empty = prev.is_none();
                match (prev, ev) {
                    (None, next) => {
                        guard[slot_idx] = Some((bgen, next));
                    }
                    (
                        Some(_prev),
                        DisplayEvent::ScanoutMap {
                            damage: _,
                            console_idx,
                            fd,
                            backing_id,
                            offset,
                            width,
                            height,
                            stride,
                            pixman_format,
                            lease,
                        },
                    ) => {
                        // A superseded scanout or update was never committed; force full damage
                        // (dropping `_prev` immediately releases any superseded SQSH v2 lease).
                        guard[slot_idx] = Some((
                            bgen,
                            DisplayEvent::ScanoutMap {
                                console_idx,
                                fd,
                                backing_id,
                                offset,
                                width,
                                height,
                                stride,
                                pixman_format,
                                damage: None,
                                lease,
                            },
                        ));
                        self.superseded.fetch_add(1, Ordering::Relaxed);
                    }
                    (
                        Some((
                            _prev_gen,
                            DisplayEvent::ScanoutMap {
                                console_idx,
                                fd,
                                backing_id,
                                offset,
                                width,
                                height,
                                stride,
                                pixman_format,
                                damage: prev_damage,
                                lease,
                            },
                        )),
                        DisplayEvent::UpdateMap {
                            x,
                            y,
                            width: uw,
                            height: uh,
                            ..
                        },
                    ) => {
                        let merged = prev_damage.map(|d| union_damage_rect(d, (x, y, uw, uh)));
                        guard[slot_idx] = Some((
                            bgen,
                            DisplayEvent::ScanoutMap {
                                console_idx,
                                fd,
                                backing_id,
                                offset,
                                width,
                                height,
                                stride,
                                pixman_format,
                                damage: merged,
                                lease,
                            },
                        ));
                        self.superseded.fetch_add(1, Ordering::Relaxed);
                    }
                    (
                        Some((
                            _prev_gen,
                            DisplayEvent::UpdateMap {
                                console_idx,
                                x: x1,
                                y: y1,
                                width: w1,
                                height: h1,
                            },
                        )),
                        DisplayEvent::UpdateMap {
                            x: x2,
                            y: y2,
                            width: w2,
                            height: h2,
                            ..
                        },
                    ) => {
                        let (x, y, width, height) =
                            union_damage_rect((x1, y1, w1, h1), (x2, y2, w2, h2));
                        guard[slot_idx] = Some((
                            bgen,
                            DisplayEvent::UpdateMap {
                                console_idx,
                                x,
                                y,
                                width,
                                height,
                            },
                        ));
                        self.superseded.fetch_add(1, Ordering::Relaxed);
                    }
                    (_, next) => {
                        guard[slot_idx] = Some((bgen, next));
                    }
                }
                drop(guard);
                if was_empty {
                    self.notify.notify_one();
                }
                None
            }
            DisplayEvent::Disable { console_idx }
            | DisplayEvent::ScanoutInline { console_idx, .. }
            | DisplayEvent::ScanoutDmabuf { console_idx, .. } => {
                let mut guard = self.slots.lock().unwrap();
                if let Some(slot) = guard.get_mut(console_idx as usize)
                    && slot.take().is_some()
                {
                    self.superseded.fetch_add(1, Ordering::Relaxed);
                }
                self.barrier_gen.fetch_add(1, Ordering::AcqRel);
                drop(guard);
                Some(ev)
            }
            other => {
                self.barrier_gen.fetch_add(1, Ordering::AcqRel);
                Some(other)
            }
        }
    }

    /// Marks one control barrier received from `display_rx` as applied and
    /// wakes the Wayland loop if a mailbox entry is now eligible.
    pub fn note_barrier_applied(&self) {
        let applied = self.applied_barrier_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let has_ready = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .any(|(bgen, _)| *bgen <= applied);
        if has_ready {
            self.notify.notify_one();
        }
    }

    /// Drains all currently eligible per-console frames (in ascending console
    /// index order) whose preceding control barriers have already been applied.
    pub fn take_ready(&self, out: &mut Vec<DisplayEvent>) {
        let applied = self.applied_barrier_gen.load(Ordering::Acquire);
        let mut guard = self.slots.lock().unwrap();
        for slot in guard.iter_mut() {
            if slot.as_ref().is_some_and(|(bgen, _)| *bgen <= applied)
                && let Some((_, ev)) = slot.take()
            {
                out.push(ev);
            }
        }
    }

    /// Returns a future that resolves when a mailbox slot receives a frame.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// Total number of stale frames overwritten or coalesced in the mailbox.
    pub fn superseded_count(&self) -> u64 {
        self.superseded.load(Ordering::Relaxed)
    }
}

/// Zero-hop display event sender that publishes replaceable `ScanoutMap` /
/// `UpdateMap` frames inline into [`DisplayMailbox`] and routes ordered
/// control barriers (`UpdateDmabuf`, `ScanoutDmabuf`, `Cursor*`, `Disable`,
/// inline frames) directly into the Wayland `mpsc` channel without an
/// intermediate router task.
#[derive(Clone)]
pub struct DisplaySender {
    ctrl_tx: mpsc::Sender<DisplayEvent>,
    mailbox: Option<Arc<DisplayMailbox>>,
}

impl DisplaySender {
    /// Creates a mailbox-backed zero-hop sender (production Wayland path).
    pub fn new(ctrl_tx: mpsc::Sender<DisplayEvent>, mailbox: Arc<DisplayMailbox>) -> Self {
        Self {
            ctrl_tx,
            mailbox: Some(mailbox),
        }
    }

    /// Creates a direct channel sender with no mailbox (tests / direct sinks).
    pub fn direct(ctrl_tx: mpsc::Sender<DisplayEvent>) -> Self {
        Self {
            ctrl_tx,
            mailbox: None,
        }
    }

    /// Publishes `ev` inline into the mailbox or sends a barrier over `ctrl_tx`.
    #[allow(clippy::result_large_err)]
    pub async fn send(&self, ev: DisplayEvent) -> Result<(), mpsc::error::SendError<DisplayEvent>> {
        if let Some(ref mailbox) = self.mailbox {
            if self.ctrl_tx.is_closed() {
                return Err(mpsc::error::SendError(ev));
            }
            match mailbox.publish(ev) {
                None => Ok(()),
                Some(barrier) => self.ctrl_tx.send(barrier).await,
            }
        } else {
            self.ctrl_tx.send(ev).await
        }
    }

    /// Non-blocking variant of [`Self::send`].
    #[allow(clippy::result_large_err)]
    pub fn try_send(
        &self,
        ev: DisplayEvent,
    ) -> Result<(), mpsc::error::TrySendError<DisplayEvent>> {
        if let Some(ref mailbox) = self.mailbox {
            if self.ctrl_tx.is_closed() {
                return Err(mpsc::error::TrySendError::Closed(ev));
            }
            match mailbox.publish(ev) {
                None => Ok(()),
                Some(barrier) => self.ctrl_tx.try_send(barrier),
            }
        } else {
            self.ctrl_tx.try_send(ev)
        }
    }
}

impl From<mpsc::Sender<DisplayEvent>> for DisplaySender {
    fn from(tx: mpsc::Sender<DisplayEvent>) -> Self {
        Self::direct(tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_mailbox_coalesces_updates_supersedes_scanouts_and_preserves_barriers() {
        let mb = DisplayMailbox::new();

        // Coalesce two UpdateMap rects on Console 0 into their bounding union.
        assert!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 10,
                y: 20,
                width: 30,
                height: 40,
            })
            .is_none()
        );
        assert!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 50,
                y: 10,
                width: 20,
                height: 30,
            })
            .is_none()
        );
        assert_eq!(mb.superseded_count(), 1);

        let mut drained = Vec::new();
        mb.take_ready(&mut drained);
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            drained[0],
            DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 10,
                y: 10,
                width: 60,
                height: 50,
            }
        ));

        // Disable barrier clears stale pending mailbox frame for Console 0 and
        // blocks any post-Disable frame until note_barrier_applied() is called!
        assert!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            })
            .is_none()
        );
        let barrier = mb.publish(DisplayEvent::Disable { console_idx: 0 });
        assert!(matches!(
            barrier,
            Some(DisplayEvent::Disable { console_idx: 0 })
        ));
        assert!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 1,
                y: 1,
                width: 5,
                height: 5,
            })
            .is_none()
        );
        drained.clear();
        // Before Disable barrier is applied, the post-Disable frame is held back!
        mb.take_ready(&mut drained);
        assert!(drained.is_empty());
        // Once Disable barrier is applied, the post-Disable frame becomes eligible.
        mb.note_barrier_applied();
        mb.take_ready(&mut drained);
        assert_eq!(drained.len(), 1);
        assert_eq!(mb.superseded_count(), 2);

        // CursorPos passes through untouched without clearing Console 1's mailbox.
        assert!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: 1,
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            })
            .is_none()
        );
        assert!(matches!(
            mb.publish(DisplayEvent::CursorPos {
                x: 5,
                y: 6,
                on: true,
            }),
            Some(DisplayEvent::CursorPos {
                x: 5,
                y: 6,
                on: true
            })
        ));
        mb.note_barrier_applied();
        drained.clear();
        mb.take_ready(&mut drained);
        assert_eq!(drained.len(), 1);
    }

    #[test]
    fn display_mailbox_supports_dynamic_three_plus_consoles_up_to_max() {
        let mb = DisplayMailbox::new();
        for idx in [2u32, 0, 1] {
            assert!(
                mb.publish(DisplayEvent::UpdateMap {
                    console_idx: idx,
                    x: (idx * 10) as i32,
                    y: 0,
                    width: 10,
                    height: 10,
                })
                .is_none()
            );
        }
        // Coalesce a second update on Console_2 independently of Console_0/1.
        assert!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: 2,
                x: 30,
                y: 5,
                width: 10,
                height: 15,
            })
            .is_none()
        );
        // Disable Console_1 clears only Console_1, leaving Console_0 and Console_2 intact.
        assert!(matches!(
            mb.publish(DisplayEvent::Disable { console_idx: 1 }),
            Some(DisplayEvent::Disable { console_idx: 1 })
        ));
        mb.note_barrier_applied();

        let mut drained = Vec::new();
        mb.take_ready(&mut drained);
        assert_eq!(drained.len(), 2);
        assert!(matches!(
            drained[0],
            DisplayEvent::UpdateMap { console_idx: 0, .. }
        ));
        assert!(matches!(
            drained[1],
            DisplayEvent::UpdateMap {
                console_idx: 2,
                x: 20,
                y: 0,
                width: 20,
                height: 20,
            }
        ));

        // Out-of-bounds console (>= MAX_CONSOLES) bypasses mailbox safely as an ordered event.
        assert!(matches!(
            mb.publish(DisplayEvent::UpdateMap {
                console_idx: MAX_CONSOLES as u32,
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            }),
            Some(DisplayEvent::UpdateMap { console_idx, .. }) if console_idx == MAX_CONSOLES as u32
        ));
    }

    #[test]
    fn display_mailbox_releases_superseded_sqsh_lease_immediately() {
        use std::sync::atomic::AtomicBool;

        let mb = DisplayMailbox::new();
        let released_1 = Arc::new(AtomicBool::new(false));
        let released_2 = Arc::new(AtomicBool::new(false));
        let flag_1 = Arc::clone(&released_1);
        let flag_2 = Arc::clone(&released_2);

        let mk = |offset, flag: Arc<AtomicBool>| DisplayEvent::ScanoutMap {
            console_idx: 0,
            fd: std::fs::File::open("/dev/null").unwrap().into(),
            backing_id: (1, 1),
            offset,
            width: 64,
            height: 32,
            stride: 256,
            pixman_format: PIXMAN_X8R8G8B8,
            damage: None,
            lease: Some(ScanoutLease::new(move || {
                flag.store(true, Ordering::Release);
            })),
        };

        assert!(mb.publish(mk(4096, flag_1)).is_none());
        assert!(!released_1.load(Ordering::Acquire));

        // Superseding slot 0 with slot 1 must drop slot 0's unattached lease immediately.
        assert!(mb.publish(mk(12288, flag_2)).is_none());
        assert!(released_1.load(Ordering::Acquire));
        assert!(!released_2.load(Ordering::Acquire));

        // Disable barrier clears pending slot 1 and releases its lease immediately.
        assert!(
            mb.publish(DisplayEvent::Disable { console_idx: 0 })
                .is_some()
        );
        assert!(released_2.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn display_sender_routes_mailbox_inline_and_barriers_directly_to_ctrl_channel() {
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
        let mb = DisplayMailbox::new();
        let sender = DisplaySender::new(ctrl_tx, Arc::clone(&mb));

        // UpdateMap coalesces inline inside the mailbox without touching ctrl_rx.
        sender
            .send(DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 100,
                height: 50,
            })
            .await
            .unwrap();
        sender
            .send(DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 100,
                y: 50,
                width: 100,
                height: 50,
            })
            .await
            .unwrap();
        assert!(ctrl_rx.try_recv().is_err());
        assert_eq!(mb.superseded_count(), 1);

        let mut drained = Vec::new();
        mb.take_ready(&mut drained);
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            drained[0],
            DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 200,
                height: 100,
            }
        ));

        // UpdateDmabuf barrier bypasses the mailbox directly onto ctrl_rx.
        sender
            .send(DisplayEvent::UpdateDmabuf {
                console_idx: 0,
                x: 1,
                y: 2,
                width: 3,
                height: 4,
                ack: None,
            })
            .await
            .unwrap();
        assert!(matches!(
            ctrl_rx.try_recv(),
            Ok(DisplayEvent::UpdateDmabuf {
                console_idx: 0,
                x: 1,
                y: 2,
                width: 3,
                height: 4,
                ack: None,
            })
        ));
    }
}
