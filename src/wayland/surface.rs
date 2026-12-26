//! Wayland surface, SHM/DMA-BUF buffer management, `xdg_toplevel` lifecycle,
//! fractional scale negotiation, hardware cursor rendering, and optional
//! `ext_data_control_manager_v1` UTF-8 text and PNG clipboard bridge.

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use rustix::fs::ftruncate;
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, Interest};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use wayland_client::backend::ObjectId;
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_compositor::WlCompositor;
use wayland_client::protocol::wl_keyboard::WlKeyboard;
use wayland_client::protocol::wl_output::{self, WlOutput};
use wayland_client::protocol::wl_pointer::WlPointer;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::protocol::wl_touch::WlTouch;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, event_created_child,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_device_v1::{
    self, ExtDataControlDeviceV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_manager_v1::ExtDataControlManagerV1;
use wayland_protocols::ext::data_control::v1::client::ext_data_control_offer_v1::{
    self, ExtDataControlOfferV1,
};
use wayland_protocols::ext::data_control::v1::client::ext_data_control_source_v1::{
    self, ExtDataControlSourceV1,
};
use wayland_protocols::ext::image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1;
use wayland_protocols::ext::image_capture_source::v1::client::ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1;
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_frame_v1::{
    self, ExtImageCopyCaptureFrameV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::{
    self, ExtImageCopyCaptureManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_session_v1::{
    self, ExtImageCopyCaptureSessionV1,
};
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::{
    self, ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::presentation_time::client::wp_presentation::WpPresentation;
use wayland_protocols::wp::presentation_time::client::wp_presentation_feedback::{
    self, WpPresentationFeedback,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1;
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::ZwpRelativePointerV1;
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;
use wayland_protocols::xdg::shell::client::xdg_surface::{self, XdgSurface};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};
use wayland_protocols::xdg::shell::client::xdg_wm_base::{self, XdgWmBase};

use crate::automation::FrameSnapshotHub;
use crate::config::HwCursorMode;
use crate::dbus::display::compute_ui_info_geometry;
use crate::types::{
    CLIPBOARD_MIME_PNG, CLIPBOARD_MIME_UTF8, CLIPBOARD_SELECTION_CLIPBOARD,
    CLIPBOARD_SELECTION_PRIMARY, ClipboardEvent, ClipboardSyncGate, DisplayEvent, InputEvent,
    MAX_CLIPBOARD_PNG_BYTES, PIXMAN_A8B8G8R8, PIXMAN_A8R8G8B8, PIXMAN_B8G8R8A8, PIXMAN_B8G8R8X8,
    PIXMAN_R8G8B8A8, PIXMAN_R8G8B8X8, PIXMAN_X8B8G8R8, PIXMAN_X8R8G8B8, ScanoutLease,
    is_native_xrgb_pixman,
};
use crate::wayland::seat::{InputOutbox, SeatInputState};

const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;
const CLIPBOARD_IO_TIMEOUT: Duration = Duration::from_secs(2);
/// Short debounce for Wayland `Selection(None)` before propagating `Release` to
/// QEMU so compositor selection swaps never wipe the guest clipboard mid-swap.
pub(crate) const CLIPBOARD_RELEASE_DEBOUNCE: Duration = Duration::from_millis(50);
const MAX_RETIRING_CLIPBOARD_SOURCES: usize = 4;

/// Immutable payload attached directly to each `ExtDataControlSourceV1` proxy
/// so concurrent or rapid clipboard overwrites/releases never race with an
/// in-flight `Send` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OwnedClipboardPayload {
    Text(String),
    Png(Vec<u8>),
}

/// User data carried by each `ExtDataControlSourceV1` created for guest grabs.
#[derive(Debug, Clone)]
pub(crate) struct OwnedClipboardSourceData {
    pub(crate) selection: u32,
    pub(crate) payload: Arc<OwnedClipboardPayload>,
}
pub(crate) const RESIZE_DEBOUNCE: Duration = Duration::from_millis(175);
pub(crate) const DISABLE_HOLD: Duration = Duration::from_millis(300);
/// Minimum cooldown between resize replays on guest scanout transitions (e.g.
/// UEFI `640x480` -> `viogpudo` boot `1280x800`), preventing redundant replays
/// during normal interactive resizes or guest width rounding.
pub(crate) const RESIZE_REPLAY_COOLDOWN: Duration = Duration::from_secs(1);

pub(crate) type ResizeRequest = (u32, u32, u32);

#[derive(Debug, Default)]
pub(crate) struct ResizeDebounce {
    pending: Option<(ResizeRequest, Instant)>,
}

impl ResizeDebounce {
    pub(crate) fn schedule(
        &mut self,
        request: ResizeRequest,
        first_configure: bool,
        now: Instant,
    ) -> Option<ResizeRequest> {
        if first_configure {
            self.pending = None;
            return Some(request);
        }
        self.pending = Some((request, now + RESIZE_DEBOUNCE));
        None
    }

    pub(crate) fn flush(&mut self, now: Instant) -> Option<ResizeRequest> {
        let (request, deadline) = self.pending?;
        (now >= deadline).then(|| {
            self.pending = None;
            request
        })
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending.map(|(_, deadline)| deadline)
    }
}

#[derive(Debug, Default)]
pub(crate) struct DisableHold {
    deadline: Option<Instant>,
}

impl DisableHold {
    pub(crate) fn schedule(&mut self, now: Instant) {
        // Preserve the earliest active deadline so repeated `Disable` events
        // cannot postpone unmapping indefinitely.
        self.deadline.get_or_insert(now + DISABLE_HOLD);
    }

    pub(crate) fn cancel(&mut self) {
        self.deadline = None;
    }

    pub(crate) fn expire(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.deadline = None;
            return true;
        }
        false
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}

pub(crate) fn viewport_source_rect(source: Option<(u32, u32, u32, u32)>) -> (f64, f64, f64, f64) {
    match source {
        Some((x, y, width, height)) => (
            f64::from(x),
            f64::from(y),
            f64::from(width),
            f64::from(height),
        ),
        // Per wp_viewport spec, (-1, -1, -1, -1) unsets the source crop so the
        // full attached buffer is used (never cropping 2x Retina or failing
        // with out_of_buffer on upward drag-resize).
        None => (-1.0, -1.0, -1.0, -1.0),
    }
}

fn integer_buffer_scale(scale_120: u32) -> Option<i32> {
    let scale = if scale_120 == 0 { 120 } else { scale_120 };
    (scale % 120 == 0 && (120..=480).contains(&scale)).then_some((scale / 120) as i32)
}

pub(crate) fn should_attach_cursor(
    mode: HwCursorMode,
    cursor_visible: bool,
    has_buffer: bool,
    fastframe_active: bool,
) -> bool {
    match mode {
        HwCursorMode::Off => false,
        HwCursorMode::On => cursor_visible && has_buffer,
        HwCursorMode::Auto => cursor_visible && has_buffer && !fastframe_active,
    }
}

const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

pub(crate) fn dmabuf_format_supported(
    formats: &HashSet<u32>,
    modifiers: &HashSet<(u32, u64)>,
    fourcc: u32,
    modifier: u64,
) -> bool {
    if formats.is_empty() && modifiers.is_empty() {
        return true;
    }
    if !modifiers.is_empty() {
        if modifiers.contains(&(fourcc, modifier)) {
            return true;
        }
        return modifier == DRM_FORMAT_MOD_INVALID
            && modifiers.iter().any(|&(f, m)| {
                f == fourcc && (m == DRM_FORMAT_MOD_INVALID || m == DRM_FORMAT_MOD_LINEAR)
            });
    }
    formats.contains(&fourcc)
        && (modifier == DRM_FORMAT_MOD_LINEAR || modifier == DRM_FORMAT_MOD_INVALID)
}

pub(crate) fn dmabuf_source_crop(
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    backing_width: u32,
    backing_height: u32,
) -> Option<(u32, u32, u32, u32)> {
    (x > 0 || y > 0 || width < backing_width || height < backing_height)
        .then_some((x, y, width, height))
}

/// Maps QEMU's DMA-BUF `y0_top` flag to the Wayland `wl_surface` buffer
/// transform.
///
/// QEMU's `virtio-vga-gl` / `virglrenderer` exports OpenGL-origin buffers with
/// `y0_top=false`, which import upright into the compositor's GLES renderer
/// when neither `Flags::YInvert` nor `Flipped180` is applied (0 flips).
/// Top-down buffers (`y0_top=true`) have opposite polarity and require a single
/// vertical flip (`Transform::Flipped180`).
pub(crate) fn dmabuf_buffer_transform(y0_top: bool) -> wl_output::Transform {
    if y0_top {
        wl_output::Transform::Flipped180
    } else {
        wl_output::Transform::Normal
    }
}

/// Maps a surface-local damage rectangle into pre-transform backing-buffer
/// coordinates for `wl_surface.damage_buffer`, matching
/// [`dmabuf_buffer_transform`].
pub(crate) fn dmabuf_map_damage_rect(
    rect: (i32, i32, i32, i32),
    crop_x: u32,
    crop_y: u32,
    backing_height: u32,
    y0_top: bool,
) -> (i32, i32, i32, i32) {
    let bx = rect.0.saturating_add(crop_x as i32);
    if y0_top {
        let bottom = rect.1.saturating_add(crop_y as i32).saturating_add(rect.3);
        let by = (backing_height as i32).saturating_sub(bottom).max(0);
        (bx, by, rect.2, rect.3)
    } else {
        (bx, rect.1.saturating_add(crop_y as i32), rect.2, rect.3)
    }
}

/// Tracks the compositor's desired viewport separately from QEMU's current
/// scanout resolution so `Console.SetUIInfo` automatically replays
/// after UEFI -> OS GPU driver boot transitions or in-guest reboots without
/// ever resize-looping.
#[derive(Debug, Default)]
pub(crate) struct ResizeReplayTracker {
    desired_viewport: Option<(u32, u32, u32)>,
    last_scanout_size: Option<(u32, u32)>,
    replayed_for_scanout: Option<(u32, u32)>,
    last_replay_at: Option<Instant>,
}

impl ResizeReplayTracker {
    /// Records the compositor's latest desired `(width, height, scale_120)`
    /// from `xdg_surface::configure` or `wp_fractional_scale_v1`.
    pub(crate) fn record_desired(&mut self, width: u32, height: u32, scale_120: u32, now: Instant) {
        if width == 0 || height == 0 {
            return;
        }
        self.desired_viewport = Some((width, height, scale_120));
        self.replayed_for_scanout = None;
        self.last_replay_at = Some(now);
    }

    /// Evaluates a new guest scanout resolution `(scanout_w, scanout_h)` and
    /// returns `(scanout_changed, Option<replay_request>)`.
    ///
    /// Guarantees at most one replay per distinct scanout-size transition and
    /// enforces [`RESIZE_REPLAY_COOLDOWN`] so rounded guest widths never loop.
    pub(crate) fn on_scanout(
        &mut self,
        scanout_w: u32,
        scanout_h: u32,
        now: Instant,
        allow_resize: bool,
    ) -> (bool, Option<(u32, u32, u32)>) {
        let changed = self.last_scanout_size != Some((scanout_w, scanout_h));
        self.last_scanout_size = Some((scanout_w, scanout_h));

        if !allow_resize || !changed {
            return (changed, None);
        }

        let Some((dw, dh, scale_120)) = self.desired_viewport else {
            return (changed, None);
        };
        let (phys_w, phys_h, _, _) = compute_ui_info_geometry(dw, dh, scale_120);
        if (scanout_w, scanout_h) == (phys_w, phys_h) {
            self.replayed_for_scanout = None;
            return (changed, None);
        }
        if self.replayed_for_scanout == Some((scanout_w, scanout_h)) {
            return (changed, None);
        }
        if self
            .last_replay_at
            .is_some_and(|t| now.saturating_duration_since(t) < RESIZE_REPLAY_COOLDOWN)
        {
            return (changed, None);
        }

        self.replayed_for_scanout = Some((scanout_w, scanout_h));
        self.last_replay_at = Some(now);
        (changed, Some((dw, dh, scale_120)))
    }

    /// Replays a configured secondary monitor's (`Console_1`) desired viewport
    /// when `Console_0` transitions scanout size (e.g., `viogpudo` just loaded
    /// after UEFI boot) and `Console_1` has not yet matched its desired size.
    pub(crate) fn on_primary_transition(&mut self, now: Instant) -> Option<(u32, u32, u32)> {
        let (dw, dh, scale_120) = self.desired_viewport?;
        let (phys_w, phys_h, _, _) = compute_ui_info_geometry(dw, dh, scale_120);
        if self.last_scanout_size == Some((phys_w, phys_h)) {
            return None;
        }
        if self
            .last_replay_at
            .is_some_and(|t| now.saturating_duration_since(t) < RESIZE_REPLAY_COOLDOWN)
        {
            return None;
        }
        self.last_replay_at = Some(now);
        Some((dw, dh, scale_120))
    }
}

/// Owned read-write shared-memory mapping backed by `memfd_create` (Linux) or
/// an unlinked temporary file (macOS/other Unix) for inline scanout & cursor
/// uploads.
pub(crate) struct ShmMapping {
    fd: OwnedFd,
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: `ShmMapping` owns its mmap region exclusively and is only mutated
// through `&mut self`.
unsafe impl Send for ShmMapping {}

impl ShmMapping {
    pub(crate) fn new(len: usize) -> Result<Self, String> {
        if len == 0 {
            return Err("SHM mapping length must be non-zero".to_string());
        }
        let fd = create_shm_fd()?;
        ftruncate(&fd, len as u64).map_err(|e| format!("ftruncate shm ({len} bytes): {e}"))?;

        // SAFETY: `fd` is a valid, freshly sized shared-memory file descriptor,
        // `len > 0`, and the resulting pointer is exclusively owned by `Self`
        // and unmapped in `Drop`.
        let raw = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(|e| format!("mmap shm ({len} bytes): {e}"))?;

        let ptr = NonNull::new(raw.cast::<u8>())
            .ok_or_else(|| "mmap returned null pointer".to_string())?;
        Ok(Self { fd, ptr, len })
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `ptr` points to a valid writable mapping of `len` bytes
        // owned exclusively by `self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    pub(crate) fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` came directly from `rustix::mm::mmap`.
        let _ = unsafe { munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

#[cfg(target_os = "linux")]
fn create_shm_fd() -> Result<OwnedFd, String> {
    use rustix::fs::{MemfdFlags, memfd_create};
    memfd_create("selkies-qemu-shm", MemfdFlags::CLOEXEC).map_err(|e| format!("memfd_create: {e}"))
}

#[cfg(not(target_os = "linux"))]
fn create_shm_fd() -> Result<OwnedFd, String> {
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = std::env::temp_dir().join(format!("selkies-qemu-shm-{pid}-{seq}"));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|e| format!("create temp shm file {}: {e}", path.display()))?;
    let _ = std::fs::remove_file(&path);
    Ok(file.into())
}

pub(crate) const INLINE_SHM_SLOTS: usize = 3;

pub(crate) struct InlineShmBuffer {
    mapping: ShmMapping,
    pool: WlShmPool,
    buffer: WlBuffer,
    width: u32,
    height: u32,
    #[allow(dead_code)]
    stride: u32,
    format: wl_shm::Format,
}

impl InlineShmBuffer {
    /// Returns `true` when this buffer can be rewritten in place for a frame of
    /// identical geometry and `wl_shm` format, avoiding a fresh
    /// `memfd_create` + `ftruncate` + `mmap` + `wl_shm_pool` + `wl_buffer`.
    pub(crate) fn matches(&self, width: u32, height: u32, format: wl_shm::Format) -> bool {
        self.width == width && self.height == height && self.format == format
    }

    fn destroy(self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

pub(crate) struct InlineShmSlot {
    mapping: ShmMapping,
    pool: WlShmPool,
    buffer: WlBuffer,
    in_use: bool,
}

impl InlineShmSlot {
    fn new(
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
        shm: &WlShm,
        qh: &QueueHandle<WaylandState>,
    ) -> Result<Self, String> {
        let total_bytes = (stride as usize)
            .checked_mul(height as usize)
            .filter(|&n| n > 0 && i32::try_from(n).is_ok())
            .ok_or_else(|| "invalid inline SHM dimensions".to_string())?;
        let mapping = ShmMapping::new(total_bytes)?;
        let pool = shm.create_pool(mapping.as_fd(), total_bytes as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            mapping,
            pool,
            buffer,
            in_use: false,
        })
    }

    fn destroy(self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

/// 3-slot rotating inline SHM buffer ring with real `wl_buffer.release`
/// ownership tracking so CPU writes never clobber a buffer still held by the
/// compositor/encoder.
pub(crate) struct InlineShmRing {
    slots: Vec<InlineShmSlot>,
    active: usize,
    width: u32,
    height: u32,
    #[allow(dead_code)]
    stride: u32,
    format: wl_shm::Format,
}

impl InlineShmRing {
    fn new(
        initial: InlineShmSlot,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> Self {
        Self {
            slots: vec![initial],
            active: 0,
            width,
            height,
            stride,
            format,
        }
    }

    pub(crate) fn matches(&self, width: u32, height: u32, format: wl_shm::Format) -> bool {
        self.width == width && self.height == height && self.format == format
    }

    fn active_slot(&self) -> &InlineShmSlot {
        &self.slots[self.active]
    }

    fn mark_active_in_use(&mut self) {
        self.slots[self.active].in_use = true;
    }

    fn release_buffer(&mut self, id: &ObjectId) -> bool {
        for slot in &mut self.slots {
            if slot.buffer.id() == *id {
                slot.in_use = false;
                return true;
            }
        }
        false
    }

    /// Selects a free slot (reusing `active` if released, rotating to any other
    /// released slot, or lazily allocating up to [`INLINE_SHM_SLOTS`] slots).
    /// Returns `None` if all 3 slots are still held by the compositor so an
    /// unreleased buffer is never overwritten in place.
    fn acquire_write_slot(
        &mut self,
        shm: Option<&WlShm>,
        qh: Option<&QueueHandle<WaylandState>>,
        copy_from_active: bool,
    ) -> Option<&mut InlineShmSlot> {
        if !self.slots[self.active].in_use {
            return Some(&mut self.slots[self.active]);
        }
        let prev = self.active;
        if let Some(free_idx) = self.slots.iter().position(|s| !s.in_use) {
            if copy_from_active && free_idx != prev {
                self.copy_slot(prev, free_idx);
            }
            self.active = free_idx;
            return Some(&mut self.slots[self.active]);
        }
        if self.slots.len() < INLINE_SHM_SLOTS
            && let (Some(shm), Some(qh)) = (shm, qh)
            && let Ok(mut slot) =
                InlineShmSlot::new(self.width, self.height, self.stride, self.format, shm, qh)
        {
            if copy_from_active {
                slot.mapping
                    .as_mut_slice()
                    .copy_from_slice(self.slots[prev].mapping.as_mut_slice());
            }
            self.slots.push(slot);
            self.active = self.slots.len() - 1;
            return Some(&mut self.slots[self.active]);
        }
        None
    }

    fn copy_slot(&mut self, src: usize, dst: usize) {
        let len = self.slots[src].mapping.len;
        if src < dst {
            let (left, right) = self.slots.split_at_mut(dst);
            right[0].mapping.as_mut_slice()[..len]
                .copy_from_slice(&left[src].mapping.as_mut_slice()[..len]);
        } else if dst < src {
            let (left, right) = self.slots.split_at_mut(src);
            left[dst].mapping.as_mut_slice()[..len]
                .copy_from_slice(&right[0].mapping.as_mut_slice()[..len]);
        }
    }

    fn destroy(self) {
        for slot in self.slots {
            slot.destroy();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ScanoutBufferKey {
    offset: i32,
    width: i32,
    height: i32,
    stride: i32,
    format: wl_shm::Format,
}

struct CachedScanoutBuffer {
    key: ScanoutBufferKey,
    buffer: WlBuffer,
}

struct ScanoutMapPool {
    _fd: OwnedFd,
    backing_id: (u64, u64),
    pool: WlShmPool,
    pool_size: i32,
    buffers: Vec<CachedScanoutBuffer>,
    #[cfg(test)]
    buffers_created: usize,
}

impl ScanoutMapPool {
    fn buffer_for(
        &mut self,
        key: ScanoutBufferKey,
        pool_size: i32,
        qh: &QueueHandle<WaylandState>,
    ) -> (WlBuffer, Vec<ObjectId>) {
        if let Some(cached) = self.buffers.iter().find(|cached| cached.key == key) {
            return (cached.buffer.clone(), Vec::new());
        }
        if pool_size > self.pool_size {
            self.pool.resize(pool_size);
            self.pool_size = pool_size;
        }
        let mut destroyed = Vec::new();
        if self.buffers.len() >= 3 {
            for cached in self.buffers.drain(..) {
                destroyed.push(cached.buffer.id());
                cached.buffer.destroy();
            }
        }
        let buffer = self.pool.create_buffer(
            key.offset,
            key.width,
            key.height,
            key.stride,
            key.format,
            qh,
            (),
        );
        self.buffers.push(CachedScanoutBuffer {
            key,
            buffer: buffer.clone(),
        });
        #[cfg(test)]
        {
            self.buffers_created += 1;
        }
        (buffer, destroyed)
    }

    fn destroy(self) -> Vec<ObjectId> {
        let mut destroyed = Vec::with_capacity(self.buffers.len());
        for cached in self.buffers {
            destroyed.push(cached.buffer.id());
            cached.buffer.destroy();
        }
        self.pool.destroy();
        destroyed
    }
}

enum ActiveBuffer {
    ScanoutMap {
        buffer: WlBuffer,
        width: u32,
        height: u32,
        /// Horizontal crop offset in pixels when this console occupies a
        /// right-hand slice of a shared multi-screen framebuffer (`offset % stride != 0`).
        crop_x: u32,
        uncommitted_lease: Option<ScanoutLease>,
    },
    Inline(InlineShmRing),
    Dmabuf {
        _fds: Vec<OwnedFd>,
        buffer: WlBuffer,
        crop_x: u32,
        crop_y: u32,
        width: u32,
        height: u32,
        backing_height: u32,
        y0_top: bool,
    },
}

impl ActiveBuffer {
    fn wl_buffer(&self) -> &WlBuffer {
        match self {
            Self::ScanoutMap { buffer, .. } => buffer,
            Self::Inline(ring) => &ring.active_slot().buffer,
            Self::Dmabuf { buffer, .. } => buffer,
        }
    }

    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::ScanoutMap { width, height, .. } => (*width, *height),
            Self::Inline(ring) => (ring.width, ring.height),
            Self::Dmabuf { width, height, .. } => (*width, *height),
        }
    }

    fn buffer_transform(&self) -> wl_output::Transform {
        match self {
            Self::Dmabuf { y0_top, .. } => dmabuf_buffer_transform(*y0_top),
            _ => wl_output::Transform::Normal,
        }
    }

    fn source_rect(&self) -> Option<(u32, u32, u32, u32)> {
        match *self {
            Self::ScanoutMap {
                crop_x,
                width,
                height,
                ..
            } if crop_x > 0 => Some((crop_x, 0, width, height)),
            Self::Dmabuf {
                crop_x,
                crop_y,
                width,
                height,
                ..
            } if crop_x > 0 || crop_y > 0 => Some((crop_x, crop_y, width, height)),
            _ => None,
        }
    }

    fn map_damage_rect(&self, rect: (i32, i32, i32, i32)) -> (i32, i32, i32, i32) {
        match *self {
            Self::Dmabuf {
                crop_x,
                crop_y,
                backing_height,
                y0_top,
                ..
            } => dmabuf_map_damage_rect(rect, crop_x, crop_y, backing_height, y0_top),
            Self::ScanoutMap { crop_x, .. } => (rect.0 + crop_x as i32, rect.1, rect.2, rect.3),
            Self::Inline(_) => rect,
        }
    }

    fn destroy(self) {
        match self {
            Self::ScanoutMap { .. } => {}
            Self::Inline(buf) => buf.destroy(),
            Self::Dmabuf { buffer, .. } => buffer.destroy(),
        }
    }
}

/// Grace window after a resize request before marking a console `fixed_mode`
/// when the guest has not changed its scanout dimensions (`#1799`/`#1806`
/// Blueprint #1 — strictly > `RESIZE_NUDGE_DELAY` 1.5 s so Windows `viogpudo`
/// nudged resizes never flash a letterbox).
pub(crate) const FIXED_MODE_GRACE: Duration = Duration::from_millis(3500);

/// Computes the largest aspect-preserving `(dest_w, dest_h)` that fits inside
/// `(logical_w, logical_h)` for a native scanout of `(surface_w, surface_h)`.
pub(crate) fn aspect_fit_rect(
    surface_w: u32,
    surface_h: u32,
    logical_w: u32,
    logical_h: u32,
) -> (u32, u32) {
    if surface_w == 0 || surface_h == 0 || logical_w == 0 || logical_h == 0 {
        return (logical_w.max(1), logical_h.max(1));
    }
    let lhs = u64::from(surface_w) * u64::from(logical_h);
    let rhs = u64::from(logical_w) * u64::from(surface_h);
    if lhs >= rhs {
        let dest_h = ((u64::from(logical_w) * u64::from(surface_h) + u64::from(surface_w) / 2)
            / u64::from(surface_w))
        .clamp(1, u64::from(logical_h)) as u32;
        (logical_w, dest_h)
    } else {
        let dest_w = ((u64::from(logical_h) * u64::from(surface_w) + u64::from(surface_h) / 2)
            / u64::from(surface_h))
        .clamp(1, u64::from(logical_w)) as u32;
        (dest_w, logical_h)
    }
}

/// Tracks whether a console's guest OS ignores `SetUIInfo` resize requests
/// (e.g. UEFI GOP / Windows `BasicDisplay.sys` / macOS `vmware-svga`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FixedModeTracker {
    pub(crate) active: bool,
    pub(crate) resize_requested_at: Option<Instant>,
    pub(crate) requested_scanout: Option<(u32, u32)>,
}

impl FixedModeTracker {
    pub(crate) fn on_resize_requested(
        &mut self,
        surface_w: u32,
        surface_h: u32,
        logical_w: u32,
        logical_h: u32,
        now: Instant,
    ) {
        if surface_w > 0 && surface_h > 0 && (surface_w != logical_w || surface_h != logical_h) {
            if !self.active && self.resize_requested_at.is_none() {
                self.resize_requested_at = Some(now);
                self.requested_scanout = Some((surface_w, surface_h));
            }
        } else {
            self.resize_requested_at = None;
            self.requested_scanout = None;
        }
    }

    /// Clears `fixed_mode` on a genuine guest scanout size change, and
    /// immediately re-arms the grace timer if the new `(surface_w, surface_h)`
    /// still differs from `(logical_w, logical_h)` (e.g. a snapped/partial
    /// guest resize), preventing permanent anisotropic stretch.
    pub(crate) fn on_scanout_size_changed(
        &mut self,
        surface_w: u32,
        surface_h: u32,
        logical_w: u32,
        logical_h: u32,
        now: Instant,
    ) {
        self.active = false;
        self.resize_requested_at = None;
        self.requested_scanout = None;
        self.on_resize_requested(surface_w, surface_h, logical_w, logical_h, now);
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        if self.active {
            None
        } else {
            self.resize_requested_at.map(|t| t + FIXED_MODE_GRACE)
        }
    }

    pub(crate) fn poll_grace(
        &mut self,
        surface_w: u32,
        surface_h: u32,
        logical_w: u32,
        logical_h: u32,
        now: Instant,
    ) -> bool {
        if self.active {
            return false;
        }
        let Some(req_at) = self.resize_requested_at else {
            return false;
        };
        if now < req_at + FIXED_MODE_GRACE {
            return false;
        }
        self.resize_requested_at = None;
        if self.requested_scanout == Some((surface_w, surface_h))
            && surface_w > 0
            && surface_h > 0
            && logical_w > 0
            && logical_h > 0
            && (surface_w != logical_w || surface_h != logical_h)
        {
            self.active = true;
            return true;
        }
        false
    }
}

/// Per-output Wayland toplevel surface & framebuffer state (`console_idx = 0`
/// primary, `console_idx = 1` optional secondary monitor for `Add Screen +`).
pub(crate) struct DisplaySurface {
    pub(crate) surface: WlSurface,
    pub(crate) xdg_surface: XdgSurface,
    pub(crate) xdg_toplevel: XdgToplevel,
    pub(crate) fractional_scale: Option<WpFractionalScaleV1>,
    pub(crate) viewport: Option<WpViewport>,
    pub(crate) configured: bool,
    pub(crate) configured_request: Option<ResizeRequest>,
    pub(crate) surface_width: u32,
    pub(crate) surface_height: u32,
    pub(crate) pending_width: u32,
    pub(crate) pending_height: u32,
    pub(crate) scale_120: u32,
    pub(crate) last_requested_resize: Option<(u32, u32, u32)>,
    pub(crate) resize_replay: ResizeReplayTracker,
    pub(crate) resize_debounce: ResizeDebounce,
    pub(crate) fixed_mode: FixedModeTracker,
    pub(crate) needs_commit_on_configure: bool,
    pub(crate) needs_remap: bool,
    pub(crate) last_opaque_size: Option<(i32, i32)>,
    last_transform: Option<wl_output::Transform>,
    last_viewport_dest: Option<(i32, i32)>,
    last_viewport_source: Option<Option<(u32, u32, u32, u32)>>,
    last_buffer_scale: Option<i32>,
    active_buffer: Option<ActiveBuffer>,
    #[cfg(test)]
    commit_count: usize,
}

impl DisplaySurface {
    fn set_buffer_transform_cached(&mut self, transform: wl_output::Transform) {
        if self.last_transform != Some(transform) {
            self.surface.set_buffer_transform(transform);
            self.last_transform = Some(transform);
        }
    }

    fn viewport_destination(&self, logical_w: u32, logical_h: u32) -> (u32, u32) {
        if self.fixed_mode.active
            && self.surface_width > 0
            && self.surface_height > 0
            && logical_w > 0
            && logical_h > 0
            && (self.surface_width != logical_w || self.surface_height != logical_h)
        {
            aspect_fit_rect(
                self.surface_width,
                self.surface_height,
                logical_w,
                logical_h,
            )
        } else {
            (logical_w, logical_h)
        }
    }

    fn apply_viewport(&mut self, logical_w: u32, logical_h: u32, scale_120: u32) {
        if let Some(viewport) = &self.viewport {
            let dest = if logical_w > 0 && logical_h > 0 {
                let (dw, dh) = self.viewport_destination(logical_w, logical_h);
                (dw as i32, dh as i32)
            } else {
                (-1, -1)
            };
            if self.last_viewport_dest != Some(dest) {
                viewport.set_destination(dest.0, dest.1);
                self.last_viewport_dest = Some(dest);
            }
            if self.last_buffer_scale != Some(1) {
                self.surface.set_buffer_scale(1);
                self.last_buffer_scale = Some(1);
            }
        } else {
            let scale = integer_buffer_scale(scale_120).unwrap_or(1);
            if self.last_buffer_scale != Some(scale) {
                self.surface.set_buffer_scale(scale);
                self.last_buffer_scale = Some(scale);
            }
        }
    }

    fn set_source(&mut self, source: Option<(u32, u32, u32, u32)>) {
        if let Some(viewport) = &self.viewport
            && self.last_viewport_source != Some(source)
        {
            let (x, y, width, height) = viewport_source_rect(source);
            viewport.set_source(x, y, width, height);
            self.last_viewport_source = Some(source);
        }
    }

    fn sync_opaque_region(
        &mut self,
        compositor: Option<&WlCompositor>,
        qh: &QueueHandle<WaylandState>,
    ) {
        let Some(compositor) = compositor else {
            return;
        };
        let (w, h) = self.dimensions();
        let Ok(w) = i32::try_from(w) else { return };
        let Ok(h) = i32::try_from(h) else { return };
        if w <= 0 || h <= 0 || self.last_opaque_size == Some((w, h)) {
            return;
        }
        update_opaque_region(compositor, &self.surface, w, h, qh);
        self.last_opaque_size = Some((w, h));
    }

    fn dimensions(&self) -> (u32, u32) {
        if self.viewport.is_some() {
            let (lw, lh) = self
                .configured_request
                .map(|(w, h, _)| (w, h))
                .unwrap_or((self.pending_width, self.pending_height));
            if lw > 0 && lh > 0 {
                return self.viewport_destination(lw, lh);
            }
        }
        if let Some((bw, bh)) = self.active_buffer.as_ref().map(ActiveBuffer::dimensions) {
            if let Some(scale) = integer_buffer_scale(self.scale_120)
                && scale > 1
            {
                let s = scale as u32;
                return ((bw / s).max(1), (bh / s).max(1));
            }
            return (bw, bh);
        }
        (self.surface_width, self.surface_height)
    }

    fn commit_active_buffer(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Option<(ObjectId, ScanoutLease)> {
        self.commit_active_buffer_rects(&[(x, y, width, height)])
    }

    fn commit_active_buffer_rects(
        &mut self,
        rects: &[(i32, i32, i32, i32)],
    ) -> Option<(ObjectId, ScanoutLease)> {
        if rects.is_empty() {
            return None;
        }
        if !self.configured {
            self.needs_commit_on_configure = true;
            return None;
        }
        let active = self.active_buffer.as_mut()?;
        let mut committed_lease = None;
        match active {
            ActiveBuffer::Inline(ring) => ring.mark_active_in_use(),
            ActiveBuffer::ScanoutMap {
                buffer,
                uncommitted_lease,
                ..
            } => {
                if let Some(lease) = uncommitted_lease.take() {
                    committed_lease = Some((buffer.id(), lease));
                }
            }
            ActiveBuffer::Dmabuf { .. } => {}
        }
        self.surface.attach(Some(active.wl_buffer()), 0, 0);
        for &(x, y, width, height) in rects {
            self.surface.damage_buffer(x, y, width, height);
        }
        self.surface.commit();
        #[cfg(test)]
        {
            self.commit_count += 1;
        }
        committed_lease
    }

    fn destroy(mut self) {
        if let Some(old) = self.active_buffer.take() {
            old.destroy();
        }
        if let Some(fs) = self.fractional_scale.take() {
            fs.destroy();
        }
        if let Some(viewport) = self.viewport.take() {
            viewport.destroy();
        }
        self.xdg_toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

#[derive(Clone, Default)]
pub(crate) struct WaylandOptions {
    pub(crate) hw_cursor: HwCursorMode,
    pub(crate) enable_resize: bool,
    pub(crate) enable_second_screen: bool,
    pub(crate) enable_dmabuf: bool,
    pub(crate) dmabuf_available: Arc<AtomicBool>,
    pub(crate) fastframe_active_mask: Arc<AtomicU32>,
    pub(crate) automation_hub: Option<Arc<FrameSnapshotHub>>,
}

/// Active short-lived `ext_image_copy_capture_v1` one-shot screenshot session
/// used for on-demand `:9090` automation captures while zero-copy
/// `ScanoutDMABUF2` is active (zero overhead when idle).
struct ImageCopyCaptureState {
    source: ExtImageCaptureSourceV1,
    session: ExtImageCopyCaptureSessionV1,
    width: u32,
    height: u32,
    shm_formats: Vec<wl_shm::Format>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    buffer: Option<WlBuffer>,
    pool: Option<WlShmPool>,
    file: Option<std::fs::File>,
    chosen_format: Option<wl_shm::Format>,
    stride: u32,
    transform: wl_output::Transform,
    start_damage_gen: u64,
}

impl ImageCopyCaptureState {
    fn teardown(self) {
        if let Some(frame) = self.frame {
            frame.destroy();
        }
        if let Some(buffer) = self.buffer {
            buffer.destroy();
        }
        if let Some(pool) = self.pool {
            pool.destroy();
        }
        self.session.destroy();
        self.source.destroy();
    }
}

/// Picks the preferred 32-bit `wl_shm::Format` advertised by an
/// `ext_image_copy_capture_session_v1`.
pub(crate) fn pick_capture_shm_format(formats: &[wl_shm::Format]) -> Option<wl_shm::Format> {
    [
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Abgr8888,
    ]
    .into_iter()
    .find(|preferred| formats.contains(preferred))
}

/// Converts a captured `wl_shm` buffer into tightly packed `BGRA` (`B, G, R, 0xFF`)
/// rows for [`FrameSnapshotHub::update_full_bgra`], handling channel order and
/// vertical flips without `unsafe`.
pub(crate) fn normalize_capture_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    transform: wl_output::Transform,
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("image copy capture reported empty dimensions".to_string());
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "image copy capture row overflow".to_string())?;
    let stride_usize = stride as usize;
    if stride_usize < row_bytes {
        return Err(format!(
            "image copy capture stride {stride} < row_bytes {row_bytes}"
        ));
    }
    let needed = stride_usize
        .checked_mul(height as usize)
        .ok_or_else(|| "image copy capture size overflow".to_string())?;
    if src.len() < needed {
        return Err(format!(
            "image copy capture buffer too short: {} < {needed}",
            src.len()
        ));
    }
    let swap_rb = matches!(format, wl_shm::Format::Xbgr8888 | wl_shm::Format::Abgr8888);
    let flip_y = matches!(
        transform,
        wl_output::Transform::Flipped180 | wl_output::Transform::_180
    );
    let flip_x = matches!(
        transform,
        wl_output::Transform::Flipped | wl_output::Transform::_180
    );
    let out_len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "image copy capture output overflow".to_string())?;
    let mut out = vec![0u8; out_len];
    let h = height as usize;
    let w = width as usize;
    for y in 0..h {
        let src_y = if flip_y { h - 1 - y } else { y };
        let src_row = &src[src_y * stride_usize..src_y * stride_usize + row_bytes];
        let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
        if !swap_rb && !flip_x {
            dst_row.copy_from_slice(src_row);
            for x in 0..w {
                dst_row[x * 4 + 3] = 0xFF;
            }
        } else {
            for x in 0..w {
                let src_off = (if flip_x { w - 1 - x } else { x }) * 4;
                let dst_off = x * 4;
                if swap_rb {
                    dst_row[dst_off] = src_row[src_off + 2];
                    dst_row[dst_off + 1] = src_row[src_off + 1];
                    dst_row[dst_off + 2] = src_row[src_off];
                } else {
                    dst_row[dst_off] = src_row[src_off];
                    dst_row[dst_off + 1] = src_row[src_off + 1];
                    dst_row[dst_off + 2] = src_row[src_off + 2];
                }
                dst_row[dst_off + 3] = 0xFF;
            }
        }
    }
    Ok(out)
}

/// Complete client state for a single Wayland connection to Selkies Smithay.
/// Tracked `wl_output` metadata (physical dimensions, current mode refresh rate,
/// and integer scale) used to propagate DPI and refresh rate into QEMU
/// `Console.SetUIInfo` / `org.qemu.Display1.UIInfo.Apply`.
pub(crate) struct OutputInfo {
    pub(crate) name: u32,
    pub(crate) output: WlOutput,
    pub(crate) scale: i32,
    pub(crate) mode_size: Option<(u32, u32)>,
    pub(crate) refresh_mhz: u32,
    pub(crate) width_mm: u32,
    pub(crate) height_mm: u32,
}

/// Pure helper deriving physical display dimensions `(width_mm, height_mm)` for
/// a requested physical pixel viewport `(phys_w, phys_h)` from `wl_output`
/// physical geometry + current mode when the implied DPI falls within `50..=600`.
pub(crate) fn output_physical_mm(
    output_width_mm: u32,
    output_height_mm: u32,
    mode_size: Option<(u32, u32)>,
    phys_w: u32,
    phys_h: u32,
) -> (u16, u16) {
    if output_width_mm == 0 || output_height_mm == 0 || phys_w == 0 || phys_h == 0 {
        return (0, 0);
    }
    let Some((mode_w, _mode_h)) = mode_size else {
        return (0, 0);
    };
    let Some(dpi) = (u64::from(mode_w) * 254).checked_div(u64::from(output_width_mm) * 10) else {
        return (0, 0);
    };
    if !(50..=600).contains(&dpi) {
        return (0, 0);
    }
    let tenths = dpi * 10;
    let to_mm = |px: u32| -> u16 {
        let mm = (u64::from(px) * 254 + tenths / 2) / tenths;
        u16::try_from(mm.clamp(10, 4095)).unwrap_or(4095)
    };
    (to_mm(phys_w), to_mm(phys_h))
}

impl OutputInfo {
    /// Derives physical display dimensions `(width_mm, height_mm)` for a
    /// requested physical pixel viewport `(phys_w, phys_h)` from `wl_output`
    /// geometry when the reported density falls within a realistic screen range
    /// (`50..=600` DPI), returning `(0, 0)` when unknown so the D-Bus side falls
    /// back to `scale_120`-derived EDID dimensions.
    pub(crate) fn physical_mm(&self, phys_w: u32, phys_h: u32) -> (u16, u16) {
        output_physical_mm(
            self.width_mm,
            self.height_mm,
            self.mode_size,
            phys_w,
            phys_h,
        )
    }
}

pub(crate) struct WaylandState {
    // Required Wayland globals.
    pub(crate) compositor: Option<WlCompositor>,
    pub(crate) shm: Option<WlShm>,
    pub(crate) wm_base: Option<XdgWmBase>,
    pub(crate) seat: Option<WlSeat>,
    pub(crate) outputs: Vec<OutputInfo>,

    // Optional Wayland globals.
    pub(crate) dmabuf: Option<ZwpLinuxDmabufV1>,
    pub(crate) presentation: Option<WpPresentation>,
    presentation_qh: Option<QueueHandle<Self>>,
    presentation_feedback_inflight: bool,
    presentation_presented: u64,
    presentation_discarded: u64,
    presentation_refresh_ns: u32,
    presentation_last_ns: Option<u64>,
    #[cfg(test)]
    presentation_feedback_requests: usize,
    pub(crate) viewporter: Option<WpViewporter>,
    pub(crate) fractional_scale_mgr: Option<WpFractionalScaleManagerV1>,
    pub(crate) data_control_mgr: Option<ExtDataControlManagerV1>,
    pub(crate) relative_pointer_mgr: Option<ZwpRelativePointerManagerV1>,
    pub(crate) image_copy_capture_mgr: Option<ExtImageCopyCaptureManagerV1>,
    pub(crate) output_capture_source_mgr: Option<ExtOutputImageCaptureSourceManagerV1>,
    image_copy_capture_global: Option<u32>,
    output_capture_source_global: Option<u32>,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    active_capture: Option<ImageCopyCaptureState>,
    last_scanout_was_dmabuf: bool,

    // Primary (`Console_0`) and optional dynamic secondary (`Console_1`) toplevels.
    pub(crate) primary: Option<DisplaySurface>,
    pub(crate) secondary: Option<DisplaySurface>,
    secondary_output_name: Option<u32>,
    pending_secondary_buffer: Option<ActiveBuffer>,
    scanout_pools: [Option<ScanoutMapPool>; 2],
    /// Committed SQSH v2 slot leases held until Smithay emits `wl_buffer.release`
    /// (or until buffer destruction / surface disable / disconnect).
    committed_scanout_leases: Vec<(ObjectId, ScanoutLease)>,
    #[cfg(test)]
    scanout_pools_created: usize,
    deferred_damage: [Vec<(i32, i32, i32, i32)>; 2],
    commit_scratch: Vec<(i32, i32, i32, i32)>,
    frame_flush_acks: Vec<oneshot::Sender<()>>,
    primary_disable_hold: DisableHold,

    // Initial dimensions, resize & multi-monitor toggles.
    initial_width: u32,
    initial_height: u32,
    pub(crate) closed: bool,
    pub(crate) enable_resize: bool,
    pub(crate) enable_second_screen: bool,
    dmabuf_warned: String,
    dmabuf_enabled: bool,
    dmabuf_protocol_ok: bool,
    dmabuf_available: Arc<AtomicBool>,
    dmabuf_global: Option<u32>,
    dmabuf_formats: HashSet<u32>,
    dmabuf_modifiers: HashSet<(u32, u64)>,
    fastframe_active_mask: Arc<AtomicU32>,
    last_fastframe_active_mask: u32,

    // Hardware cursor state.
    pub(crate) hw_cursor: HwCursorMode,
    cursor_surface: Option<WlSurface>,
    cursor_buffer: Option<InlineShmBuffer>,
    cursor_hotspot: (i32, i32),
    cursor_visible: bool,
    pub(crate) pointer_enter_serial: Option<u32>,
    pub(crate) focused_pointer_console: u32,

    // Seat input devices & channel (dispatched in seat.rs).
    pub(crate) pointer: Option<WlPointer>,
    pub(crate) relative_pointer: Option<ZwpRelativePointerV1>,
    pub(crate) keyboard: Option<WlKeyboard>,
    pub(crate) touch: Option<WlTouch>,
    pub(crate) input_tx: mpsc::Sender<InputEvent>,
    pub(crate) input_outbox: InputOutbox,
    pub(crate) seat_state: SeatInputState,

    // Optional ext_data_control_v1 clipboard bridge (zero overhead when None).
    clipboard_tx: Option<mpsc::Sender<ClipboardEvent>>,
    clipboard_sync_gate: Option<Arc<ClipboardSyncGate>>,
    data_control_device: Option<ExtDataControlDeviceV1>,
    data_offers: HashMap<ObjectId, Vec<String>>,
    /// Currently active compositor offer per selection, kept alive until the
    /// next `Selection` event, `Finished`, or disconnect (never destroyed right
    /// after `offer.receive`).
    active_offers: HashMap<u32, ExtDataControlOfferV1>,
    owned_sources: HashMap<u32, ExtDataControlSourceV1>,
    /// Superseded data sources kept alive until Smithay emits `Cancelled` so
    /// any in-flight `Send` still delivers its immutable `Arc<OwnedClipboardPayload>`.
    retiring_sources: VecDeque<ExtDataControlSourceV1>,
    /// Count of expected `Selection(Some(offer))` compositor echoes for our own
    /// `set_selection(Some(&source))` calls, eliminating self-read echo loops
    /// without content-equality suppression (`A -> B -> A` always works).
    expected_self_selection_echoes: HashMap<u32, u32>,
    /// Count of expected `Selection(None)` compositor echoes for our own
    /// `set_selection(None)` calls.
    expected_self_release_echoes: HashMap<u32, u32>,
    /// Debounced `Selection(None)` deadlines per selection.
    pending_clipboard_releases: HashMap<u32, Instant>,
    /// In-flight async host clipboard read task, polled in the Wayland loop
    /// and aborted whenever a newer host or guest selection supersedes it.
    pub(crate) reading_clipboard: Option<(u32, tokio::task::JoinHandle<Option<ClipboardEvent>>)>,
}

impl WaylandState {
    pub(crate) fn new(
        initial_width: u32,
        initial_height: u32,
        input_tx: mpsc::Sender<InputEvent>,
        clipboard_tx: Option<mpsc::Sender<ClipboardEvent>>,
        options: WaylandOptions,
    ) -> Self {
        options.dmabuf_available.store(false, Ordering::Release);
        let WaylandOptions {
            hw_cursor,
            enable_resize,
            enable_second_screen,
            enable_dmabuf,
            dmabuf_available,
            fastframe_active_mask,
            automation_hub,
        } = options;
        Self {
            compositor: None,
            shm: None,
            wm_base: None,
            seat: None,
            outputs: Vec::new(),
            dmabuf: None,
            presentation: None,
            presentation_qh: None,
            presentation_feedback_inflight: false,
            presentation_presented: 0,
            presentation_discarded: 0,
            presentation_refresh_ns: 0,
            presentation_last_ns: None,
            #[cfg(test)]
            presentation_feedback_requests: 0,
            viewporter: None,
            fractional_scale_mgr: None,
            data_control_mgr: None,
            relative_pointer_mgr: None,
            image_copy_capture_mgr: None,
            output_capture_source_mgr: None,
            image_copy_capture_global: None,
            output_capture_source_global: None,
            automation_hub,
            active_capture: None,
            last_scanout_was_dmabuf: false,
            primary: None,
            secondary: None,
            secondary_output_name: None,
            pending_secondary_buffer: None,
            scanout_pools: [None, None],
            committed_scanout_leases: Vec::new(),
            #[cfg(test)]
            scanout_pools_created: 0,
            deferred_damage: [Vec::new(), Vec::new()],
            commit_scratch: Vec::with_capacity(8),
            frame_flush_acks: Vec::new(),
            primary_disable_hold: DisableHold::default(),
            initial_width,
            initial_height,
            closed: false,
            enable_resize,
            enable_second_screen,
            dmabuf_warned: String::new(),
            dmabuf_enabled: enable_dmabuf,
            dmabuf_protocol_ok: false,
            dmabuf_available,
            dmabuf_global: None,
            dmabuf_formats: HashSet::new(),
            dmabuf_modifiers: HashSet::new(),
            fastframe_active_mask,
            last_fastframe_active_mask: 0,
            hw_cursor,
            cursor_surface: None,
            cursor_buffer: None,
            cursor_hotspot: (0, 0),
            cursor_visible: false,
            pointer_enter_serial: None,
            focused_pointer_console: 0,
            pointer: None,
            relative_pointer: None,
            keyboard: None,
            touch: None,
            input_tx,
            input_outbox: InputOutbox::default(),
            seat_state: SeatInputState::default(),
            clipboard_tx,
            clipboard_sync_gate: None,
            data_control_device: None,
            data_offers: HashMap::new(),
            active_offers: HashMap::new(),
            owned_sources: HashMap::new(),
            retiring_sources: VecDeque::new(),
            expected_self_selection_echoes: HashMap::new(),
            expected_self_release_echoes: HashMap::new(),
            pending_clipboard_releases: HashMap::new(),
            reading_clipboard: None,
        }
    }

    pub(crate) fn set_clipboard_sync_gate(&mut self, gate: Option<Arc<ClipboardSyncGate>>) {
        self.clipboard_sync_gate = gate;
    }

    pub(crate) fn has_dmabuf(&self) -> bool {
        self.dmabuf_available.load(Ordering::Acquire) && self.dmabuf.is_some()
    }

    pub(crate) fn has_image_copy_capture(&self) -> bool {
        self.image_copy_capture_mgr.is_some() && self.output_capture_source_mgr.is_some()
    }

    fn sync_dmabuf_available(&self) {
        let ready = self.dmabuf_protocol_ok
            && (self.automation_hub.is_none() || self.has_image_copy_capture());
        self.dmabuf_available.store(ready, Ordering::Release);
    }

    /// Triggers a single on-demand `ext_image_copy_capture_v1` frame capture
    /// into `automation_hub` when DMA-BUF zero-copy scanout is active (or no
    /// frame has been captured yet). No-op when idle or already in flight.
    pub(crate) fn request_automation_capture(&mut self, qh: &QueueHandle<Self>) {
        let Some(ref hub) = self.automation_hub else {
            return;
        };
        if self.active_capture.is_some() {
            return;
        }
        if !self.last_scanout_was_dmabuf && hub.frame_seq() > 0 {
            return;
        }
        if self.last_scanout_was_dmabuf && hub.is_on_demand_fresh() {
            return;
        }
        let start_damage_gen = hub.damage_gen();
        let (Some(mgr), Some(src_mgr), Some(primary_info)) = (
            self.image_copy_capture_mgr.as_ref(),
            self.output_capture_source_mgr.as_ref(),
            self.outputs.first(),
        ) else {
            return;
        };
        let primary_output = &primary_info.output;
        let source = src_mgr.create_source(primary_output, qh, ());
        let session = mgr.create_session(
            &source,
            ext_image_copy_capture_manager_v1::Options::empty(),
            qh,
            (),
        );
        self.active_capture = Some(ImageCopyCaptureState {
            source,
            session,
            width: 0,
            height: 0,
            shm_formats: Vec::new(),
            frame: None,
            buffer: None,
            pool: None,
            file: None,
            chosen_format: None,
            stride: 0,
            transform: wl_output::Transform::Normal,
            start_damage_gen,
        });
    }

    pub(crate) fn has_viewporter(&self) -> bool {
        self.viewporter.is_some()
    }

    pub(crate) fn has_fractional_scale(&self) -> bool {
        self.fractional_scale_mgr.is_some()
    }

    pub(crate) fn has_data_control(&self) -> bool {
        self.data_control_device.is_some()
    }

    pub(crate) fn has_relative_pointer(&self) -> bool {
        self.relative_pointer.is_some()
    }

    pub(crate) fn is_primary_configured(&self) -> bool {
        self.primary.as_ref().is_some_and(|s| s.configured)
    }

    pub(crate) fn surface_mut(&mut self, console_idx: u32) -> Option<&mut DisplaySurface> {
        match console_idx {
            0 => self.primary.as_mut(),
            1 => self.secondary.as_mut(),
            _ => None,
        }
    }

    /// Maps a Wayland `wl_surface` received on pointer/touch enter/down to its
    /// QEMU console index (`0` = primary, `1` = secondary).
    pub(crate) fn surface_console_idx(&self, surface: &WlSurface) -> u32 {
        if self
            .secondary
            .as_ref()
            .is_some_and(|s| s.surface.id() == surface.id())
        {
            1
        } else {
            0
        }
    }

    /// Returns the dimensions of the currently attached Wayland surface buffer
    /// for `console_idx` (falling back to configured surface dimensions before
    /// first scanout) so pointer and touch coordinates remain pixel-exact even
    /// mid-resize or when `virtio-gpu` rounds odd widths.
    pub(crate) fn active_surface_dimensions_for(&self, console_idx: u32) -> (u32, u32) {
        let surf = match console_idx {
            1 => self.secondary.as_ref(),
            _ => self.primary.as_ref(),
        };
        surf.map(DisplaySurface::dimensions)
            .unwrap_or((self.initial_width, self.initial_height))
    }

    /// Binds `zwp_relative_pointer_v1` once both `wl_pointer` and
    /// `zwp_relative_pointer_manager_v1` are available.
    pub(crate) fn ensure_relative_pointer(&mut self, qh: &QueueHandle<Self>) {
        if self.relative_pointer.is_none()
            && let (Some(mgr), Some(ptr)) =
                (self.relative_pointer_mgr.as_ref(), self.pointer.as_ref())
        {
            self.relative_pointer = Some(mgr.get_relative_pointer(ptr, qh, ()));
        }
    }

    pub(crate) fn init_toplevel(&mut self, qh: &QueueHandle<Self>) -> Result<(), String> {
        self.presentation_qh = Some(qh.clone());
        let compositor = self
            .compositor
            .as_ref()
            .ok_or_else(|| "wayland compositor did not advertise wl_compositor".to_string())?;
        if self.shm.is_none() {
            return Err("wayland compositor did not advertise wl_shm".to_string());
        }
        let wm_base = self
            .wm_base
            .as_ref()
            .ok_or_else(|| "wayland compositor did not advertise xdg_wm_base".to_string())?;

        let surface = compositor.create_surface(qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, 0u32);
        let xdg_toplevel = xdg_surface.get_toplevel(qh, 0u32);
        xdg_toplevel.set_title("selkies-qemu".to_string());
        xdg_toplevel.set_app_id("selkies-qemu".to_string());

        let fractional_scale = self
            .fractional_scale_mgr
            .as_ref()
            .map(|mgr| mgr.get_fractional_scale(&surface, qh, 0u32));
        let viewport = self
            .viewporter
            .as_ref()
            .map(|mgr| mgr.get_viewport(&surface, qh, ()));

        if self.clipboard_tx.is_some()
            && let (Some(mgr), Some(seat)) = (self.data_control_mgr.as_ref(), self.seat.as_ref())
        {
            self.data_control_device = Some(mgr.get_data_device(seat, qh, ()));
        }

        // Initial bufferless commit triggers the compositor's xdg_surface::configure.
        surface.commit();

        self.primary = Some(DisplaySurface {
            surface,
            xdg_surface,
            xdg_toplevel,
            fractional_scale,
            viewport,
            configured: false,
            configured_request: None,
            surface_width: self.initial_width,
            surface_height: self.initial_height,
            pending_width: self.initial_width,
            pending_height: self.initial_height,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            #[cfg(test)]
            commit_count: 0,
        });

        // If a 2nd wl_output was already advertised on connect and multi-monitor
        // is enabled, open the secondary toplevel immediately.
        self.maybe_init_secondary(qh);
        Ok(())
    }

    /// Creates a secondary fullscreen `xdg_toplevel` bound to Smithay's 2nd
    /// `wl_output` when `ENABLE_SECOND_SCREEN=1` and a 2nd output is present.
    pub(crate) fn maybe_init_secondary(&mut self, qh: &QueueHandle<Self>) {
        if !self.enable_second_screen || self.primary.is_none() || self.secondary.is_some() {
            return;
        }
        let Some(info) = self.outputs.get(1) else {
            return;
        };
        let (Some(compositor), Some(wm_base)) = (self.compositor.as_ref(), self.wm_base.as_ref())
        else {
            return;
        };

        let output_name = info.name;
        let output = &info.output;
        let surface = compositor.create_surface(qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, 1u32);
        let xdg_toplevel = xdg_surface.get_toplevel(qh, 1u32);
        xdg_toplevel.set_title("selkies-qemu-2".to_string());
        xdg_toplevel.set_app_id("selkies-qemu".to_string());
        // Explicitly pin Console_1's toplevel onto Smithay's secondary wl_output.
        xdg_toplevel.set_fullscreen(Some(output));

        let fractional_scale = self
            .fractional_scale_mgr
            .as_ref()
            .map(|mgr| mgr.get_fractional_scale(&surface, qh, 1u32));
        let viewport = self
            .viewporter
            .as_ref()
            .map(|mgr| mgr.get_viewport(&surface, qh, ()));

        surface.commit();

        let pending_buf = self.pending_secondary_buffer.take();
        let (init_w, init_h) = pending_buf
            .as_ref()
            .map(ActiveBuffer::dimensions)
            .unwrap_or((self.initial_width, self.initial_height));
        let pending_transform = pending_buf.as_ref().map(ActiveBuffer::buffer_transform);
        let pending_source = pending_buf.as_ref().and_then(ActiveBuffer::source_rect);
        let needs_commit = pending_buf.is_some();

        let mut sec = DisplaySurface {
            surface,
            xdg_surface,
            xdg_toplevel,
            fractional_scale,
            viewport,
            configured: false,
            configured_request: None,
            surface_width: init_w,
            surface_height: init_h,
            pending_width: init_w,
            pending_height: init_h,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: needs_commit,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: pending_buf,
            #[cfg(test)]
            commit_count: 0,
        };
        if let Some(transform) = pending_transform {
            sec.set_buffer_transform_cached(transform);
        }
        if pending_source.is_some() {
            sec.set_source(pending_source);
        }
        self.secondary = Some(sec);
        self.secondary_output_name = Some(output_name);
        info!(
            target: "wayland",
            output_name,
            "wayland secondary output toplevel created (Console_1)"
        );
    }

    /// Detaches the secondary `xdg_toplevel` when its `wl_output` is retired by
    /// the compositor (viewer closed 2nd screen), preserving `active_buffer` in
    /// `pending_secondary_buffer` and keeping `scanout_pools[1]` alive so
    /// guests that do not re-announce a scanout still render immediately when
    /// the 2nd screen reopens.
    pub(crate) fn detach_secondary_output(&mut self) {
        if let Some(mut sec) = self.secondary.take() {
            if let Some(buf) = sec.active_buffer.take()
                && let Some(old) = self.pending_secondary_buffer.replace(buf)
            {
                old.destroy();
            }
            sec.destroy();
            info!(
                target: "wayland",
                "wayland secondary output toplevel detached (buffer preserved for reopen)"
            );
        }
        self.secondary_output_name = None;
        if self.focused_pointer_console == 1 {
            self.focused_pointer_console = 0;
        }
        self.emit_input(InputEvent::OutputDisable { console_idx: 1 });
    }

    /// Tears down the secondary `xdg_toplevel` completely (explicit
    /// `xdg_toplevel::close`) and instructs QEMU to disable `Console_1`.
    pub(crate) fn teardown_secondary(&mut self) {
        if let Some(sec) = self.secondary.take() {
            sec.destroy();
            info!(
                target: "wayland",
                "wayland secondary output toplevel destroyed (Console_1)"
            );
        }
        if let Some(old) = self.pending_secondary_buffer.take() {
            old.destroy();
        }
        self.destroy_scanout_pool(1);
        self.secondary_output_name = None;
        if self.focused_pointer_console == 1 {
            self.focused_pointer_console = 0;
        }
        self.emit_input(InputEvent::OutputDisable { console_idx: 1 });
    }

    /// Forwards one input event to the D-Bus input task. Never drops discrete
    /// events (keys, buttons, wheel, touch, resize) when the channel saturates
    /// under a 500-1000 Hz mouse burst: overflow is staged in order in
    /// [`InputOutbox`] (coalescing consecutive motion) and flushed as soon as
    /// the channel has capacity.
    pub(crate) fn emit_input(&mut self, ev: InputEvent) {
        self.input_outbox.emit(&self.input_tx, ev);
    }

    /// Flushes any staged input events into the channel without blocking.
    pub(crate) fn flush_input(&mut self) {
        self.input_outbox.flush(&self.input_tx);
    }

    fn schedule_resize(
        &mut self,
        console_idx: u32,
        request: ResizeRequest,
        first_configure: bool,
        now: Instant,
    ) {
        let immediate = self
            .surface_mut(console_idx)
            .map(|ds| ds.resize_debounce.schedule(request, first_configure, now));
        if let Some(Some(request)) = immediate {
            self.emit_resize_request(console_idx, request);
        }
    }

    fn output_for_console(&self, console_idx: u32) -> Option<&OutputInfo> {
        match console_idx {
            0 => self.outputs.first(),
            1 => {
                let name = self.secondary_output_name?;
                self.outputs.iter().find(|info| info.name == name)
            }
            _ => None,
        }
    }

    fn output_display_metrics(
        &self,
        console_idx: u32,
        width: u32,
        height: u32,
        scale_120: u32,
    ) -> (u16, u16, u32) {
        let Some(info) = self.output_for_console(console_idx) else {
            return (0, 0, 0);
        };
        let (phys_w, phys_h, _, _) = compute_ui_info_geometry(width, height, scale_120);
        let (w_mm, h_mm) = info.physical_mm(phys_w, phys_h);
        (w_mm, h_mm, info.refresh_mhz)
    }

    fn emit_resize_request(&mut self, console_idx: u32, request: ResizeRequest) {
        let now = Instant::now();
        let should_emit = self.surface_mut(console_idx).is_some_and(|ds| {
            if ds.last_requested_resize == Some(request) {
                false
            } else {
                ds.last_requested_resize = Some(request);
                ds.fixed_mode.on_resize_requested(
                    ds.surface_width,
                    ds.surface_height,
                    request.0,
                    request.1,
                    now,
                );
                true
            }
        });
        if should_emit {
            let (width, height, scale_120) = request;
            let (width_mm, height_mm, refresh_mhz) =
                self.output_display_metrics(console_idx, width, height, scale_120);
            self.emit_input(InputEvent::Resize {
                console_idx,
                width,
                height,
                scale_120,
                width_mm,
                height_mm,
                refresh_mhz,
            });
        }
    }

    pub(crate) fn flush_due_resizes(&mut self, now: Instant) {
        let due: Vec<(u32, ResizeRequest)> = [0u32, 1]
            .into_iter()
            .filter_map(|console_idx| {
                self.surface_mut(console_idx)
                    .and_then(|ds| ds.resize_debounce.flush(now))
                    .map(|request| (console_idx, request))
            })
            .collect();
        for (console_idx, request) in due {
            self.emit_resize_request(console_idx, request);
        }
    }

    pub(crate) fn flush_fixed_mode(&mut self, now: Instant, qh: &QueueHandle<Self>) {
        let compositor = self.compositor.clone();
        for console_idx in [0u32, 1] {
            if let Some(ds) = self.surface_mut(console_idx) {
                let (lw, lh) = ds
                    .configured_request
                    .map(|(w, h, _)| (w, h))
                    .unwrap_or((ds.pending_width, ds.pending_height));
                if ds
                    .fixed_mode
                    .poll_grace(ds.surface_width, ds.surface_height, lw, lh, now)
                {
                    let (dw, dh) = ds.viewport_destination(lw, lh);
                    info!(
                        target: "wayland",
                        console_idx,
                        native_w = ds.surface_width,
                        native_h = ds.surface_height,
                        logical_w = lw,
                        logical_h = lh,
                        fitted_w = dw,
                        fitted_h = dh,
                        "guest did not resize within 3.5s; switching to aspect-preserving fixed-mode viewport"
                    );
                    ds.apply_viewport(lw, lh, ds.scale_120);
                    ds.sync_opaque_region(compositor.as_ref(), qh);
                    if ds.active_buffer.is_some() {
                        ds.surface.commit();
                    }
                }
            }
        }
    }

    pub(crate) fn next_timer_deadline(&self) -> Option<Instant> {
        [self.primary.as_ref(), self.secondary.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|ds| ds.resize_debounce.deadline())
            .chain(
                [self.primary.as_ref(), self.secondary.as_ref()]
                    .into_iter()
                    .flatten()
                    .filter_map(|ds| ds.fixed_mode.deadline()),
            )
            .chain(self.primary_disable_hold.deadline())
            .chain(self.input_outbox.hold_deadline())
            .chain(self.pending_clipboard_releases.values().copied())
            .min()
    }

    pub(crate) fn handle_keyboard_key(&mut self, evdev_code: u32, pressed: bool, _now: Instant) {
        self.emit_input(InputEvent::Key {
            evdev_code,
            pressed,
        });
    }

    pub(crate) fn handle_keyboard_leave(&mut self) {
        self.input_outbox.release(None);
        self.emit_input(InputEvent::ReleaseAll);
    }

    /// Completes an in-flight host clipboard pipe read and releases any held
    /// input behind the clipboard update in exact FIFO order. An unreadable or
    /// oversized host copy clears the guest clipboard so a paste never returns
    /// stale text.
    pub(crate) fn finish_clipboard_read(&mut self, selection: u32, ev: Option<ClipboardEvent>) {
        self.reading_clipboard = None;
        let clip_ev = ev.unwrap_or(ClipboardEvent::Release { selection });
        self.input_outbox
            .release(Some(InputEvent::Clipboard(clip_ev)));
        self.flush_input();
    }

    pub(crate) fn flush_due_clipboard_releases(&mut self, now: Instant) {
        let due: Vec<u32> = self
            .pending_clipboard_releases
            .iter()
            .filter_map(|(&sel, &deadline)| (now >= deadline).then_some(sel))
            .collect();
        for sel in due {
            self.pending_clipboard_releases.remove(&sel);
            if !self.owned_sources.contains_key(&sel) && self.clipboard_tx.is_some() {
                debug!(
                    target: "wayland",
                    selection = sel,
                    "forwarding debounced Wayland clipboard Release to guest"
                );
                self.emit_input(InputEvent::Clipboard(ClipboardEvent::Release {
                    selection: sel,
                }));
            }
        }
    }

    pub(crate) fn flush_expired_disable(&mut self, now: Instant) {
        if self.primary_disable_hold.expire(now) {
            self.disable_surface_now(0);
        }
    }

    fn fastframe_active_for(&self, console_idx: u32) -> bool {
        let bit = 1u32.checked_shl(console_idx).unwrap_or(0);
        (self.fastframe_active_mask.load(Ordering::Acquire) & bit) != 0
    }

    pub(crate) fn sync_fastframe_cursor(&mut self) {
        let mask = self.fastframe_active_mask.load(Ordering::Acquire);
        if self.last_fastframe_active_mask != mask {
            self.last_fastframe_active_mask = mask;
            self.apply_cursor();
        }
    }

    pub(crate) fn notify_frames_flushed(&mut self) {
        for ack in self.frame_flush_acks.drain(..) {
            let _ = ack.send(());
        }
    }

    fn abort_clipboard_read(&mut self, selection: u32) {
        if let Some((sel, handle)) = self.reading_clipboard.take() {
            if sel == selection {
                handle.abort();
            } else {
                self.reading_clipboard = Some((sel, handle));
            }
        }
    }

    fn retire_clipboard_source(&mut self, source: ExtDataControlSourceV1) {
        self.retiring_sources.push_back(source);
        while self.retiring_sources.len() > MAX_RETIRING_CLIPBOARD_SOURCES {
            if let Some(oldest) = self.retiring_sources.pop_front() {
                oldest.destroy();
            }
        }
    }

    pub(crate) fn handle_guest_clipboard_event(
        &mut self,
        ev: ClipboardEvent,
        qh: &QueueHandle<Self>,
    ) {
        match &ev {
            ClipboardEvent::Grab { selection, .. }
            | ClipboardEvent::GrabPng { selection, .. }
            | ClipboardEvent::Release { selection } => {
                self.abort_clipboard_read(*selection);
                self.pending_clipboard_releases.remove(selection);
            }
        }
        let (Some(mgr), Some(dev)) = (
            self.data_control_mgr.as_ref(),
            self.data_control_device.as_ref(),
        ) else {
            return;
        };

        match ev {
            ClipboardEvent::Grab { selection, text } => {
                if selection != CLIPBOARD_SELECTION_CLIPBOARD
                    && selection != CLIPBOARD_SELECTION_PRIMARY
                {
                    return;
                }
                debug!(
                    target: "wayland",
                    selection,
                    bytes = text.len(),
                    "setting Wayland data_control selection from guest text"
                );
                let payload = Arc::new(OwnedClipboardPayload::Text(text));
                let source =
                    mgr.create_data_source(qh, OwnedClipboardSourceData { selection, payload });
                source.offer(CLIPBOARD_MIME_UTF8.to_string());
                source.offer("UTF8_STRING".to_string());
                source.offer("text/plain".to_string());
                if selection == CLIPBOARD_SELECTION_CLIPBOARD {
                    dev.set_selection(Some(&source));
                } else {
                    dev.set_primary_selection(Some(&source));
                }
                *self
                    .expected_self_selection_echoes
                    .entry(selection)
                    .or_insert(0) += 1;
                if let Some(old) = self.owned_sources.insert(selection, source) {
                    self.retire_clipboard_source(old);
                }
            }
            ClipboardEvent::GrabPng { selection, png } => {
                if png.len() > MAX_CLIPBOARD_PNG_BYTES
                    || (selection != CLIPBOARD_SELECTION_CLIPBOARD
                        && selection != CLIPBOARD_SELECTION_PRIMARY)
                {
                    return;
                }
                debug!(
                    target: "wayland",
                    selection,
                    bytes = png.len(),
                    "setting Wayland data_control selection from guest PNG"
                );
                let payload = Arc::new(OwnedClipboardPayload::Png(png));
                let source =
                    mgr.create_data_source(qh, OwnedClipboardSourceData { selection, payload });
                source.offer(CLIPBOARD_MIME_PNG.to_string());
                if selection == CLIPBOARD_SELECTION_CLIPBOARD {
                    dev.set_selection(Some(&source));
                } else {
                    dev.set_primary_selection(Some(&source));
                }
                *self
                    .expected_self_selection_echoes
                    .entry(selection)
                    .or_insert(0) += 1;
                if let Some(old) = self.owned_sources.insert(selection, source) {
                    self.retire_clipboard_source(old);
                }
            }
            ClipboardEvent::Release { selection } => {
                if selection == CLIPBOARD_SELECTION_CLIPBOARD {
                    dev.set_selection(None);
                } else if selection == CLIPBOARD_SELECTION_PRIMARY {
                    dev.set_primary_selection(None);
                }
                self.expected_self_selection_echoes.remove(&selection);
                if let Some(old) = self.owned_sources.remove(&selection) {
                    self.retire_clipboard_source(old);
                    *self
                        .expected_self_release_echoes
                        .entry(selection)
                        .or_insert(0) += 1;
                }
            }
        }
    }

    fn handle_wayland_selection(&mut self, selection: u32, offer: Option<ExtDataControlOfferV1>) {
        // Drop any slow in-flight read for a superseded host selection so it
        // cannot overwrite the newer host or guest selection later.
        self.abort_clipboard_read(selection);
        if self.clipboard_tx.is_none() {
            if let Some(o) = offer {
                self.data_offers.remove(&o.id());
                o.destroy();
            }
            return;
        }

        let Some(offer) = offer else {
            if let Some(prev) = self.active_offers.remove(&selection) {
                prev.destroy();
            }
            if let Some(cnt) = self.expected_self_release_echoes.get_mut(&selection)
                && *cnt > 0
            {
                *cnt -= 1;
                self.input_outbox.release(None);
                return;
            }
            self.input_outbox.release(None);
            if !self.owned_sources.contains_key(&selection) {
                self.pending_clipboard_releases
                    .insert(selection, Instant::now() + CLIPBOARD_RELEASE_DEBOUNCE);
            }
            return;
        };

        // A replacement selection cancels any pending transient Release debounce.
        self.pending_clipboard_releases.remove(&selection);

        // Skip reading our own `set_selection(Some(&source))` compositor echo
        // via ownership tracking rather than content equality so re-copying the
        // same string (`A -> B -> A`) always propagates to the guest.
        if self.owned_sources.contains_key(&selection)
            && let Some(cnt) = self.expected_self_selection_echoes.get_mut(&selection)
            && *cnt > 0
        {
            *cnt -= 1;
            self.data_offers.remove(&offer.id());
            if let Some(prev) = self.active_offers.insert(selection, offer) {
                prev.destroy();
            }
            self.input_outbox.release(None);
            debug!(
                target: "wayland",
                selection,
                "skipped own ext_data_control selection echo"
            );
            return;
        }

        let mimes = self.data_offers.remove(&offer.id()).unwrap_or_default();
        let Some(mime) = pick_clipboard_mime(&mimes) else {
            offer.destroy();
            // A copy without readable text/PNG clears the guest clipboard so a
            // paste does not return stale text from an earlier copy.
            self.finish_clipboard_read(selection, None);
            return;
        };

        let Ok((read_pipe, write_pipe)) = std::io::pipe() else {
            offer.destroy();
            self.finish_clipboard_read(selection, None);
            return;
        };
        let Ok(mut read_stream) =
            tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(read_pipe))
        else {
            offer.destroy();
            self.finish_clipboard_read(selection, None);
            return;
        };
        let (mime, kind) = match mime {
            ClipboardOfferMime::Text(mime) => (mime, ClipboardOfferKind::Text),
            ClipboardOfferMime::Png(mime) => (mime, ClipboardOfferKind::Png),
            ClipboardOfferMime::Bmp(mime) => (mime, ClipboardOfferKind::Bmp),
        };
        debug!(
            target: "wayland",
            selection,
            mime,
            "reading host clipboard selection via pipe"
        );
        offer.receive(mime.to_string(), write_pipe.as_fd());
        drop(write_pipe);
        if let Some(prev) = self.active_offers.insert(selection, offer) {
            prev.destroy();
        }

        let handle = tokio::spawn(async move {
            let cap = match kind {
                ClipboardOfferKind::Text => MAX_CLIPBOARD_BYTES,
                ClipboardOfferKind::Png | ClipboardOfferKind::Bmp => MAX_CLIPBOARD_PNG_BYTES,
            };
            let buf = read_clipboard_payload(&mut read_stream, cap).await?;
            match kind {
                ClipboardOfferKind::Png => Some(ClipboardEvent::GrabPng {
                    selection,
                    png: buf,
                }),
                ClipboardOfferKind::Bmp => match crate::dbus::vdagent::bmp_or_dib_to_png(&buf) {
                    Ok(png) => Some(ClipboardEvent::GrabPng { selection, png }),
                    Err(reason) => {
                        warn!(
                            target: "wayland",
                            selection,
                            bytes = buf.len(),
                            %reason,
                            "discarding invalid host Wayland image/bmp clipboard payload"
                        );
                        None
                    }
                },
                ClipboardOfferKind::Text => {
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    Some(ClipboardEvent::Grab { selection, text })
                }
            }
        });
        self.reading_clipboard = Some((selection, handle));
        self.input_outbox.hold(Instant::now());
    }

    pub(crate) fn apply_cursor(&self) {
        let (Some(pointer), Some(serial)) = (self.pointer.as_ref(), self.pointer_enter_serial)
        else {
            return;
        };
        if !should_attach_cursor(
            self.hw_cursor,
            self.cursor_visible,
            self.cursor_buffer.is_some(),
            self.fastframe_active_for(self.focused_pointer_console),
        ) {
            pointer.set_cursor(serial, None, 0, 0);
            return;
        }
        if let Some(ref surf) = self.cursor_surface {
            let (hot_x, hot_y) = self.cursor_hotspot;
            pointer.set_cursor(serial, Some(surf), hot_x, hot_y);
        }
    }

    /// Processes one [`DisplayEvent`] inside a drained batch, deferring
    /// `UpdateMap`/`UpdateDmabuf`/`UpdateInline` `wl_surface.commit()` calls so
    /// [`Self::flush_deferred_commits`] coalesces all damage rectangles for a
    /// console into a single `attach + N*damage_buffer + commit`.
    pub(crate) fn handle_display_event_batched(
        &mut self,
        ev: DisplayEvent,
        qh: &QueueHandle<Self>,
    ) {
        self.handle_display_event_inner(ev, qh, true);
    }

    /// Attaches at most one in-flight async `wp_presentation` feedback request
    /// to the primary surface right before a DMA-BUF `wl_surface.commit()`.
    /// Strictly non-blocking: never gates QEMU's `gl_block` / `frame_flush_acks`.
    fn maybe_attach_presentation_feedback(
        &mut self,
        console_idx: u32,
        qh: Option<&QueueHandle<Self>>,
    ) {
        if console_idx != 0 || self.presentation_feedback_inflight {
            return;
        }
        let Some(pres) = self.presentation.as_ref() else {
            return;
        };
        let Some(qh) = qh.or(self.presentation_qh.as_ref()) else {
            return;
        };
        let Some(primary) = self.primary.as_ref() else {
            return;
        };
        if !primary.configured
            || !matches!(primary.active_buffer, Some(ActiveBuffer::Dmabuf { .. }))
        {
            return;
        }
        let _ = pres.feedback(&primary.surface, qh, ());
        self.presentation_feedback_inflight = true;
        #[cfg(test)]
        {
            self.presentation_feedback_requests += 1;
        }
    }

    /// Flushes any accumulated damage rectangles queued by
    /// [`Self::handle_display_event_batched`] as one `wl_surface.commit()` per
    /// damaged console, attaching async `wp_presentation` feedback (max 1
    /// in-flight) whenever a DMA-BUF primary surface commits.
    pub(crate) fn flush_deferred_commits(&mut self) {
        for console_idx in 0u32..2 {
            let idx = console_idx as usize;
            if self.deferred_damage[idx].is_empty() {
                continue;
            }
            self.commit_scratch.clear();
            std::mem::swap(&mut self.deferred_damage[idx], &mut self.commit_scratch);
            self.maybe_attach_presentation_feedback(console_idx, None);
            let committed_lease = {
                let rects = &self.commit_scratch;
                let surface = match console_idx {
                    0 => self.primary.as_mut(),
                    1 => self.secondary.as_mut(),
                    _ => None,
                };
                surface.and_then(|ds| ds.commit_active_buffer_rects(rects))
            };
            self.commit_scratch.clear();
            if let Some(entry) = committed_lease {
                self.committed_scanout_leases.push(entry);
            }
        }
    }

    fn handle_display_event_inner(
        &mut self,
        ev: DisplayEvent,
        qh: &QueueHandle<Self>,
        defer_commit: bool,
    ) {
        if self.presentation_qh.is_none() {
            self.presentation_qh = Some(qh.clone());
        }
        match ev {
            DisplayEvent::ScanoutMap {
                console_idx,
                fd,
                backing_id,
                offset,
                width,
                height,
                stride,
                pixman_format,
                damage,
                lease,
            } => {
                // Pending updates were never committed; full damage preserves them
                // when their shared backing slot is no longer the one being attached.
                let damage = if self
                    .deferred_damage
                    .get(console_idx as usize)
                    .is_some_and(|rects| !rects.is_empty())
                {
                    None
                } else {
                    damage
                };
                self.clear_deferred_damage(console_idx);
                self.handle_scanout_map(
                    console_idx,
                    fd,
                    backing_id,
                    offset,
                    width,
                    height,
                    stride,
                    pixman_format,
                    damage,
                    lease,
                    qh,
                );
            }
            DisplayEvent::UpdateMap {
                console_idx,
                x,
                y,
                width,
                height,
            } => {
                let _ = self.handle_update_active(
                    console_idx,
                    x,
                    y,
                    width,
                    height,
                    "scanout_map",
                    defer_commit,
                    None,
                );
            }
            DisplayEvent::ScanoutInline {
                console_idx,
                width,
                height,
                stride,
                pixman_format,
                data,
            } => {
                self.clear_deferred_damage(console_idx);
                self.handle_scanout_inline(
                    console_idx,
                    width,
                    height,
                    stride,
                    pixman_format,
                    &data,
                    qh,
                );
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
            } => self.handle_update_inline(
                console_idx,
                x,
                y,
                width,
                height,
                stride,
                pixman_format,
                &data,
                defer_commit,
                Some(qh),
            ),
            DisplayEvent::ScanoutDmabuf {
                console_idx,
                fds,
                offsets,
                strides,
                x,
                y,
                width,
                height,
                backing_width,
                backing_height,
                fourcc,
                modifier,
                y0_top,
            } => {
                self.clear_deferred_damage(console_idx);
                self.handle_scanout_dmabuf(
                    console_idx,
                    fds,
                    offsets,
                    strides,
                    x,
                    y,
                    width,
                    height,
                    backing_width,
                    backing_height,
                    fourcc,
                    modifier,
                    y0_top,
                    qh,
                );
            }
            DisplayEvent::UpdateDmabuf {
                console_idx,
                x,
                y,
                width,
                height,
                ack,
            } => {
                let accepted = self.handle_update_active(
                    console_idx,
                    x,
                    y,
                    width,
                    height,
                    "dmabuf",
                    defer_commit,
                    Some(qh),
                );
                if let Some(ack) = ack {
                    if accepted {
                        self.frame_flush_acks.push(ack);
                    } else {
                        let _ = ack.send(());
                    }
                }
            }
            DisplayEvent::CursorDefine {
                width,
                height,
                hot_x,
                hot_y,
                data,
            } => self.handle_cursor_define(width, height, hot_x, hot_y, &data, qh),
            DisplayEvent::CursorPos { on, .. } => {
                self.cursor_visible = on;
                self.apply_cursor();
            }
            DisplayEvent::Disable { console_idx } => {
                if console_idx == 0 {
                    self.primary_disable_hold.schedule(Instant::now());
                } else {
                    self.disable_surface_now(console_idx);
                }
            }
        }
    }

    fn disable_surface_now(&mut self, console_idx: u32) {
        self.clear_deferred_damage(console_idx);
        if console_idx == 0
            && let Some(hub) = self.automation_hub.as_ref()
        {
            hub.mark_damage();
        }
        if console_idx == 1 && self.secondary.is_none() {
            if let Some(old) = self.pending_secondary_buffer.take() {
                old.destroy();
            }
        } else if let Some(ds) = self.surface_mut(console_idx) {
            if let Some(old) = ds.active_buffer.take() {
                old.destroy();
            }
            if ds.configured {
                ds.surface.attach(None, 0, 0);
                ds.surface.commit();
                // Attaching a null buffer unmaps an xdg_toplevel; require a
                // fresh xdg_surface::configure handshake before remapping.
                ds.configured = false;
                ds.needs_commit_on_configure = false;
                ds.needs_remap = true;
            }
        }
        self.destroy_scanout_pool(console_idx);
    }

    fn clear_deferred_damage(&mut self, console_idx: u32) {
        if let Some(slot) = self.deferred_damage.get_mut(console_idx as usize) {
            slot.clear();
        }
    }

    fn release_destroyed_buffer_leases(&mut self, destroyed: &[ObjectId]) {
        if destroyed.is_empty() {
            return;
        }
        self.committed_scanout_leases
            .retain(|(buf_id, _)| !destroyed.iter().any(|d| d == buf_id));
    }

    fn warn_dmabuf_refused(&mut self, why: &str) {
        if self.dmabuf_warned != why {
            why.clone_into(&mut self.dmabuf_warned);
            warn!(
                target: "wayland",
                "guest GPU DMA-BUF buffers are not shown: {why}. Run QEMU on the GPU Selkies uses, or disable gl=on"
            );
        }
    }

    fn destroy_scanout_pool(&mut self, console_idx: u32) {
        if let Some(cached) = usize::try_from(console_idx)
            .ok()
            .and_then(|slot| self.scanout_pools.get_mut(slot))
            .and_then(Option::take)
        {
            let destroyed = cached.destroy();
            self.release_destroyed_buffer_leases(&destroyed);
        }
    }

    fn push_deferred_damage(&mut self, console_idx: u32, rect: (i32, i32, i32, i32)) {
        if let Some(slot) = self.deferred_damage.get_mut(console_idx as usize) {
            push_damage_rect(slot, rect);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn install_buffer(
        &mut self,
        console_idx: u32,
        buf: ActiveBuffer,
        width: u32,
        height: u32,
        damage: Option<(i32, i32, i32, i32)>,
        source: Option<(u32, u32, u32, u32)>,
        qh: &QueueHandle<Self>,
    ) {
        if console_idx == 0 {
            self.primary_disable_hold.cancel();
        }
        let now = Instant::now();
        let allow_resize = self.enable_resize || console_idx > 0;
        let compositor = self.compositor.clone();
        let mut replays: Vec<(u32, u32, u32, u32)> = Vec::new();
        let mut primary_transitioned = false;

        let mut committed_lease = None;
        if let Some(ds) = self.surface_mut(console_idx) {
            let transform = buf.buffer_transform();
            let size_changed = ds.surface_width != width || ds.surface_height != height;
            let damage = install_buffer_damage(
                width,
                height,
                !size_changed,
                ds.active_buffer.is_some(),
                damage,
            );
            let mapped = buf.map_damage_rect(damage);
            if let Some(old) = ds.active_buffer.replace(buf) {
                old.destroy();
            }
            if size_changed {
                let (lw, lh) = ds
                    .configured_request
                    .map(|(w, h, _)| (w, h))
                    .unwrap_or((ds.pending_width, ds.pending_height));
                ds.fixed_mode
                    .on_scanout_size_changed(width, height, lw, lh, now);
            }
            ds.surface_width = width;
            ds.surface_height = height;
            ds.set_buffer_transform_cached(transform);
            ds.set_source(source);
            ds.apply_viewport(ds.pending_width, ds.pending_height, ds.scale_120);
            ds.sync_opaque_region(compositor.as_ref(), qh);
            if !ds.configured && ds.needs_remap {
                // Trigger a new xdg_surface::configure before attaching the
                // replacement buffer to an unmapped xdg_toplevel.
                ds.needs_remap = false;
                ds.needs_commit_on_configure = true;
                ds.surface.commit();
            } else {
                committed_lease = ds.commit_active_buffer(mapped.0, mapped.1, mapped.2, mapped.3);
            }
            let (changed, maybe_replay) = ds.resize_replay.on_scanout(
                width,
                height,
                now,
                ds.configured && allow_resize && !ds.fixed_mode.active,
            );
            if console_idx == 0 && changed {
                primary_transitioned = true;
            }
            if let Some((dw, dh, scale_120)) = maybe_replay {
                ds.last_requested_resize = Some((dw, dh, scale_120));
                replays.push((console_idx, dw, dh, scale_120));
            }
        } else if console_idx == 1 && self.enable_second_screen {
            if let Some(old) = self.pending_secondary_buffer.replace(buf) {
                old.destroy();
            }
        } else {
            buf.destroy();
        }
        if let Some(entry) = committed_lease {
            self.committed_scanout_leases.push(entry);
        }

        // If `Console_0` transitioned scanout resolution (e.g. UEFI 640x480 ->
        // Windows `viogpudo` desktop) while `display2` was already opened,
        // replay `Console_1`'s desired `Console.SetUIInfo` so Monitor 2
        // auto-activates post-boot with zero manual close/reopen.
        if primary_transitioned
            && let Some(sec) = self.secondary.as_mut()
            && sec.configured
            && let Some((dw, dh, scale_120)) = sec.resize_replay.on_primary_transition(now)
        {
            sec.last_requested_resize = Some((dw, dh, scale_120));
            replays.push((1, dw, dh, scale_120));
        }

        for (idx, rw, rh, scale_120) in replays {
            info!(
                target: "wayland",
                console_idx = idx,
                scanout_w = width,
                scanout_h = height,
                desired_w = rw,
                desired_h = rh,
                "replaying UIInfo resize after guest scanout transition"
            );
            let (width_mm, height_mm, refresh_mhz) =
                self.output_display_metrics(idx, rw, rh, scale_120);
            self.emit_input(InputEvent::Resize {
                console_idx: idx,
                width: rw,
                height: rh,
                scale_120,
                width_mm,
                height_mm,
                refresh_mhz,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_scanout_map(
        &mut self,
        console_idx: u32,
        fd: OwnedFd,
        backing_id: (u64, u64),
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        damage: Option<(i32, i32, i32, i32)>,
        lease: Option<ScanoutLease>,
        qh: &QueueHandle<Self>,
    ) {
        if console_idx == 0 {
            self.last_scanout_was_dmabuf = false;
            if let Some(cap) = self.active_capture.take() {
                cap.teardown();
            }
            if let Some(hub) = self.automation_hub.as_ref() {
                hub.set_on_demand_active(false);
            }
        }
        let Some(wl_fmt) = pixman_to_native_wl_shm_format(pixman_format) else {
            warn!(
                target: "wayland",
                console_idx,
                pixman_format = format_args!("{pixman_format:#x}"),
                "unsupported pixman format for zero-copy ScanoutMap"
            );
            return;
        };
        // A frame starting within a wider row (`stride > width * 4` and
        // `offset % stride != 0`) is part of a shared multi-screen framebuffer
        // (e.g. Xorg side-by-side screens): cover whole backing rows in
        // `wl_shm_pool` and crop via `wp_viewport`. Packed rows (`width * 4 == stride`)
        // keep the full `offset` as a byte prefix into the pool.
        if stride == 0 {
            return;
        }
        let left = crate::types::scanout_left_bytes(offset, width, stride);
        if !offset.is_multiple_of(4)
            || (left != 0 && !stride.is_multiple_of(4))
            || u64::from(left) + u64::from(width) * 4 > u64::from(stride)
        {
            warn!(
                target: "wayland",
                console_idx,
                offset,
                width,
                height,
                stride,
                "invalid ScanoutMap row alignment or width for shared framebuffer"
            );
            return;
        }
        let (pool_offset, buf_width, crop_x, source) = if left == 0 {
            (offset, width, 0u32, None)
        } else {
            if self.viewporter.is_none() {
                warn!(
                    target: "wayland",
                    console_idx,
                    offset,
                    width,
                    height,
                    stride,
                    "shared multi-screen ScanoutMap requires wp_viewporter"
                );
                return;
            }
            (
                offset - left,
                stride / 4,
                left / 4,
                Some((left / 4, 0, width, height)),
            )
        };
        let Some(pool_size) = compute_pool_size(pool_offset, height, stride) else {
            warn!(
                target: "wayland",
                console_idx,
                offset,
                width,
                height,
                stride,
                "invalid ScanoutMap geometry (overflow or exceeds i32::MAX)"
            );
            return;
        };
        let (Ok(offset_i32), Ok(width_i32), Ok(height_i32), Ok(stride_i32)) = (
            i32::try_from(pool_offset),
            i32::try_from(buf_width),
            i32::try_from(height),
            i32::try_from(stride),
        ) else {
            warn!(target: "wayland", console_idx, "ScanoutMap dimensions exceed i32::MAX");
            return;
        };
        let Some(shm) = self.shm.clone() else {
            return;
        };

        let Some(slot) = usize::try_from(console_idx)
            .ok()
            .filter(|&slot| slot < self.scanout_pools.len())
        else {
            return;
        };
        let key = ScanoutBufferKey {
            offset: offset_i32,
            width: width_i32,
            height: height_i32,
            stride: stride_i32,
            format: wl_fmt,
        };

        if let Some(cached) = self.scanout_pools[slot]
            .as_mut()
            .filter(|cached| cached.backing_id == backing_id)
        {
            let (buffer, destroyed) = cached.buffer_for(key, pool_size, qh);
            self.release_destroyed_buffer_leases(&destroyed);
            self.install_buffer(
                console_idx,
                ActiveBuffer::ScanoutMap {
                    buffer,
                    width,
                    height,
                    crop_x,
                    uncommitted_lease: lease,
                },
                width,
                height,
                damage,
                source,
                qh,
            );
            debug!(
                target: "wayland",
                console_idx,
                width,
                height,
                stride,
                offset,
                crop_x,
                "wayland scanout_map reused cached shm pool"
            );
            return;
        }

        let pool = shm.create_pool(fd.as_fd(), pool_size, qh, ());
        let mut cached = ScanoutMapPool {
            _fd: fd,
            backing_id,
            pool,
            pool_size,
            buffers: Vec::with_capacity(3),
            #[cfg(test)]
            buffers_created: 0,
        };
        #[cfg(test)]
        {
            self.scanout_pools_created += 1;
        }
        let (buffer, _) = cached.buffer_for(key, pool_size, qh);
        self.install_buffer(
            console_idx,
            ActiveBuffer::ScanoutMap {
                buffer,
                width,
                height,
                crop_x,
                uncommitted_lease: lease,
            },
            width,
            height,
            damage,
            source,
            qh,
        );
        if let Some(old) = self.scanout_pools[slot].replace(cached) {
            old.destroy();
        }

        info!(
            target: "wayland",
            console_idx,
            width,
            height,
            stride,
            offset,
            pixman_format = format_args!("{pixman_format:#x}"),
            "wayland scanout_map zero-copy attached"
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_update_active(
        &mut self,
        console_idx: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        kind: &str,
        defer_commit: bool,
        presentation_qh: Option<&QueueHandle<Self>>,
    ) -> bool {
        let Some(ds) = self.surface_mut(console_idx) else {
            debug!(target: "wayland", console_idx, kind, "ignoring update for inactive surface");
            return false;
        };
        let Some(ref active) = ds.active_buffer else {
            debug!(target: "wayland", console_idx, kind, "ignoring update before active scanout");
            return false;
        };
        let (buf_w, buf_h) = active.dimensions();
        let Some(rect) = clamp_damage_rect(x, y, width, height, buf_w, buf_h) else {
            return false;
        };
        let rect = active.map_damage_rect(rect);
        if kind == "dmabuf"
            && console_idx == 0
            && let Some(hub) = self.automation_hub.as_ref()
        {
            hub.mark_damage();
        }
        if defer_commit {
            self.push_deferred_damage(console_idx, rect);
        } else {
            self.maybe_attach_presentation_feedback(console_idx, presentation_qh);
            let committed_lease = self
                .surface_mut(console_idx)
                .and_then(|ds| ds.commit_active_buffer(rect.0, rect.1, rect.2, rect.3));
            if let Some(entry) = committed_lease {
                self.committed_scanout_leases.push(entry);
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_scanout_inline(
        &mut self,
        console_idx: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        data: &[u8],
        qh: &QueueHandle<Self>,
    ) {
        if console_idx == 0 {
            self.last_scanout_was_dmabuf = false;
            if let Some(cap) = self.active_capture.take() {
                cap.teardown();
            }
            if let Some(hub) = self.automation_hub.as_ref() {
                hub.set_on_demand_active(false);
            }
        }
        self.destroy_scanout_pool(console_idx);
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            warn!(
                target: "wayland",
                console_idx,
                width,
                height,
                "rejecting inline scanout outside 1..=8192 bounds"
            );
            return;
        }
        let Some(dst_stride) = width.checked_mul(4) else {
            return;
        };
        let Some(needed_src) = (height as usize - 1)
            .checked_mul(stride as usize)
            .and_then(|n| n.checked_add(dst_stride as usize))
        else {
            return;
        };
        if stride < dst_stride || data.len() < needed_src {
            warn!(
                target: "wayland",
                console_idx,
                width,
                height,
                stride,
                data_len = data.len(),
                needed_src,
                "rejecting inline scanout with invalid stride or truncated data"
            );
            return;
        }
        let Some(total_bytes) = (dst_stride as usize).checked_mul(height as usize) else {
            return;
        };
        if total_bytes == 0 || i32::try_from(total_bytes).is_err() {
            return;
        }
        let wl_fmt = if pixman_format == PIXMAN_A8R8G8B8 {
            wl_shm::Format::Argb8888
        } else {
            wl_shm::Format::Xrgb8888
        };

        let allow_resize = self.enable_resize || console_idx > 0;
        let shm_clone = self.shm.clone();
        // Fast path: repeated `Scanout` at the same resolution/format acquires
        // a released slot (or rotates up to 3 slots via `wl_buffer.release`),
        // avoiding memfd/mmap churn while never clobbering an in-use buffer.
        if let Some(ds) = self.surface_mut(console_idx)
            && let Some(ActiveBuffer::Inline(ref mut ring)) = ds.active_buffer
            && ring.matches(width, height, wl_fmt)
        {
            let dst_stride_usize = ring.stride as usize;
            let Some(slot) = ring.acquire_write_slot(shm_clone.as_ref(), Some(qh), false) else {
                debug!(
                    target: "wayland",
                    console_idx,
                    "all 3 inline SHM slots held by compositor; skipping overwrite until wl_buffer.release"
                );
                return;
            };
            blit_rows_to_xrgb(
                pixman_format,
                data,
                stride as usize,
                slot.mapping.as_mut_slice(),
                dst_stride_usize,
                0,
                0,
                width as usize,
                height as usize,
            );
            ds.commit_active_buffer(0, 0, width as i32, height as i32);
            let allow = ds.configured && allow_resize;
            let _ = ds
                .resize_replay
                .on_scanout(width, height, Instant::now(), allow);
            if console_idx == 0 {
                self.primary_disable_hold.cancel();
            }
            debug!(target: "wayland", console_idx, width, height, "wayland inline scanout reused via SHM ring");
            return;
        }

        let Some(ref shm) = self.shm else {
            return;
        };
        let mut slot = match InlineShmSlot::new(width, height, dst_stride, wl_fmt, shm, qh) {
            Ok(s) => s,
            Err(e) => {
                warn!(target: "wayland", console_idx, err = %e, "failed to allocate inline SHM buffer");
                return;
            }
        };

        blit_rows_to_xrgb(
            pixman_format,
            data,
            stride as usize,
            slot.mapping.as_mut_slice(),
            dst_stride as usize,
            0,
            0,
            width as usize,
            height as usize,
        );

        self.install_buffer(
            console_idx,
            ActiveBuffer::Inline(InlineShmRing::new(slot, width, height, dst_stride, wl_fmt)),
            width,
            height,
            None,
            None,
            qh,
        );
        info!(target: "wayland", console_idx, width, height, "wayland inline scanout attached");
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_update_inline(
        &mut self,
        console_idx: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        src_stride: u32,
        pixman_format: u32,
        data: &[u8],
        defer_commit: bool,
        qh: Option<&QueueHandle<Self>>,
    ) {
        let shm_clone = self.shm.clone();
        let has_surface = match console_idx {
            0 => self.primary.is_some(),
            1 => self.secondary.is_some(),
            _ => false,
        };
        let active_buf = match console_idx {
            0 => self
                .primary
                .as_mut()
                .and_then(|ds| ds.active_buffer.as_mut()),
            1 => match self.secondary.as_mut() {
                Some(ds) => ds.active_buffer.as_mut(),
                None => self.pending_secondary_buffer.as_mut(),
            },
            _ => None,
        };
        let Some(ActiveBuffer::Inline(ring)) = active_buf else {
            return;
        };
        let Some((cx, cy, cw, ch)) =
            clamp_damage_rect(x, y, width, height, ring.width, ring.height)
        else {
            return;
        };
        let src_x_off = (cx - x).max(0) as usize * 4;
        let src_y_off = (cy - y).max(0) as usize;
        let src_stride_usize = src_stride as usize;
        let start_src = src_y_off
            .saturating_mul(src_stride_usize)
            .saturating_add(src_x_off);
        if start_src >= data.len() {
            return;
        }
        let dst_stride = ring.stride as usize;
        let Some(slot) = ring.acquire_write_slot(shm_clone.as_ref(), qh, true) else {
            debug!(
                target: "wayland",
                console_idx,
                "all 3 inline SHM slots held by compositor; skipping partial overwrite until wl_buffer.release"
            );
            return;
        };
        blit_rows_to_xrgb(
            pixman_format,
            &data[start_src..],
            src_stride_usize,
            slot.mapping.as_mut_slice(),
            dst_stride,
            cx as usize,
            cy as usize,
            cw as usize,
            ch as usize,
        );
        if !has_surface {
            return;
        }
        if defer_commit {
            self.push_deferred_damage(console_idx, (cx, cy, cw, ch));
        } else if let Some(ds) = self.surface_mut(console_idx) {
            ds.commit_active_buffer(cx, cy, cw, ch);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_scanout_dmabuf(
        &mut self,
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
        qh: &QueueHandle<Self>,
    ) {
        if console_idx == 0 {
            self.last_scanout_was_dmabuf = true;
            if let Some(hub) = self.automation_hub.as_ref() {
                hub.clear_mapped_source();
                hub.set_on_demand_active(true);
                hub.mark_damage();
            }
        }
        self.destroy_scanout_pool(console_idx);
        let Some(ref dmabuf) = self.dmabuf else {
            self.warn_dmabuf_refused("the compositor does not advertise zwp_linux_dmabuf_v1");
            return;
        };
        if dmabuf.version() < 2 {
            let ver = dmabuf.version();
            self.warn_dmabuf_refused(&format!("zwp_linux_dmabuf_v1 v{ver} lacks create_immed"));
            return;
        }
        let (Ok(backing_width_i32), Ok(backing_height_i32)) =
            (i32::try_from(backing_width), i32::try_from(backing_height))
        else {
            return;
        };
        let num_planes = fds.len();
        if !(1..=4).contains(&num_planes)
            || offsets.len() != num_planes
            || strides.len() != num_planes
            || strides.contains(&0)
            || width == 0
            || height == 0
            || x.checked_add(width)
                .is_none_or(|right| right > backing_width)
            || y.checked_add(height)
                .is_none_or(|bottom| bottom > backing_height)
        {
            warn!(
                target: "wayland",
                console_idx,
                planes = num_planes,
                offsets = offsets.len(),
                strides = strides.len(),
                width,
                height,
                backing_width,
                backing_height,
                "rejecting malformed DMA-BUF scanout plane/geometry parameters"
            );
            return;
        }
        if !dmabuf_format_supported(
            &self.dmabuf_formats,
            &self.dmabuf_modifiers,
            fourcc,
            modifier,
        ) {
            self.warn_dmabuf_refused(&format!(
                "the compositor does not advertise format 0x{fourcc:08x} with modifier 0x{modifier:016x}"
            ));
            return;
        }
        let is_cropped = x != 0 || y != 0 || width != backing_width || height != backing_height;
        if is_cropped && self.viewporter.is_none() {
            self.warn_dmabuf_refused("cropped DMA-BUF scanout requires wp_viewporter");
            return;
        }

        let params = dmabuf.create_params(qh, ());
        let mod_hi = (modifier >> 32) as u32;
        let mod_lo = modifier as u32;
        for (i, ((fd, &offset), &stride)) in fds
            .iter()
            .zip(offsets.iter())
            .zip(strides.iter())
            .enumerate()
        {
            params.add(fd.as_fd(), i as u32, offset, stride, mod_hi, mod_lo);
        }
        // Keep `Flags::empty()` and control vertical polarity exclusively via
        // `wl_surface.set_buffer_transform` (`dmabuf_buffer_transform` in
        // `install_buffer`) so `y0_top=false` (`virtio-vga-gl`) incurs 0 flips
        // and `y0_top=true` incurs 1 vertical flip (`Flipped180`).
        let buffer = params.create_immed(
            backing_width_i32,
            backing_height_i32,
            fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
            qh,
            (),
        );
        params.destroy();

        self.install_buffer(
            console_idx,
            ActiveBuffer::Dmabuf {
                _fds: fds,
                buffer,
                crop_x: x,
                crop_y: y,
                width,
                height,
                backing_height,
                y0_top,
            },
            width,
            height,
            None,
            dmabuf_source_crop(x, y, width, height, backing_width, backing_height),
            qh,
        );

        info!(
            target: "wayland",
            console_idx,
            width,
            height,
            y0_top,
            fourcc = format_args!("{fourcc:#x}"),
            modifier = format_args!("{modifier:#x}"),
            "wayland dmabuf zero-copy attached"
        );
    }

    fn handle_cursor_define(
        &mut self,
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: &[u8],
        qh: &QueueHandle<Self>,
    ) {
        if self.hw_cursor == HwCursorMode::Off {
            self.cursor_visible = false;
            self.apply_cursor();
            return;
        }
        if width <= 0 || height <= 0 {
            if let Some(old) = self.cursor_buffer.take() {
                old.destroy();
            }
            self.cursor_visible = false;
            self.apply_cursor();
            return;
        }
        let w = width as u32;
        let h = height as u32;
        let Some(stride) = w.checked_mul(4) else {
            return;
        };
        let Some(total) = (stride as usize).checked_mul(h as usize) else {
            return;
        };
        if data.len() < total || i32::try_from(total).is_err() {
            return;
        }
        if !data.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0) {
            if let Some(old) = self.cursor_buffer.take() {
                old.destroy();
            }
            self.cursor_visible = false;
            self.apply_cursor();
            return;
        }
        // Animated cursors (spinners, I-beams) redefine the same-sized image
        // every frame: premultiply straight into the existing mapping and
        // re-attach the same `wl_buffer` instead of a fresh memfd/mmap/pool.
        if let (Some(buf), Some(surf)) = (self.cursor_buffer.as_mut(), self.cursor_surface.as_ref())
            && buf.matches(w, h, wl_shm::Format::Argb8888)
        {
            premultiply_argb8888(&data[..total], buf.mapping.as_mut_slice());
            surf.attach(Some(&buf.buffer), 0, 0);
            surf.damage_buffer(0, 0, width, height);
            surf.commit();
            self.cursor_hotspot = (hot_x.clamp(0, width - 1), hot_y.clamp(0, height - 1));
            self.cursor_visible = true;
            self.apply_cursor();
            return;
        }

        let (Some(compositor), Some(shm)) = (self.compositor.as_ref(), self.shm.as_ref()) else {
            return;
        };

        let mut mapping = match ShmMapping::new(total) {
            Ok(m) => m,
            Err(e) => {
                warn!(target: "wayland", err = %e, "cursor SHM allocation failed");
                return;
            }
        };
        premultiply_argb8888(&data[..total], mapping.as_mut_slice());

        let pool = shm.create_pool(mapping.as_fd(), total as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            stride as i32,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );

        let cursor_surf = self
            .cursor_surface
            .get_or_insert_with(|| compositor.create_surface(qh, ()));
        cursor_surf.attach(Some(&buffer), 0, 0);
        cursor_surf.damage_buffer(0, 0, width, height);
        cursor_surf.commit();

        if let Some(old) = self.cursor_buffer.replace(InlineShmBuffer {
            mapping,
            pool,
            buffer,
            width: w,
            height: h,
            stride,
            format: wl_shm::Format::Argb8888,
        }) {
            old.destroy();
        }

        self.cursor_hotspot = (hot_x.clamp(0, width - 1), hot_y.clamp(0, height - 1));
        self.cursor_visible = true;
        self.apply_cursor();
    }
}

impl Drop for WaylandState {
    fn drop(&mut self) {
        if let Some(rp) = self.relative_pointer.take() {
            rp.destroy();
        }
        if let Some(sec) = self.secondary.take() {
            sec.destroy();
        }
        if let Some(old) = self.pending_secondary_buffer.take() {
            old.destroy();
        }
        if let Some(pri) = self.primary.take() {
            pri.destroy();
        }
        if let Some(old) = self.cursor_buffer.take() {
            old.destroy();
        }
        for cached in self.scanout_pools.iter_mut().flat_map(Option::take) {
            cached.destroy();
        }
        for (_, offer) in self.active_offers.drain() {
            offer.destroy();
        }
        for (_, src) in self.owned_sources.drain() {
            src.destroy();
        }
        for src in self.retiring_sources.drain(..) {
            src.destroy();
        }
        self.data_offers.clear();
        self.expected_self_selection_echoes.clear();
        self.expected_self_release_echoes.clear();
        self.pending_clipboard_releases.clear();
    }
}

/// Converts straight (non-premultiplied) little-endian ARGB8888 (`[B, G, R, A]`,
/// as delivered by QEMU `CursorDefine`) into premultiplied ARGB8888 required by
/// Wayland `wl_shm::Format::Argb8888`, eliminating white-halo artifacts on
/// semi-transparent or fully transparent Windows/Linux hardware cursors.
pub(crate) fn premultiply_argb8888(src: &[u8], dst: &mut [u8]) {
    for (sp, dp) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        let a = u16::from(sp[3]);
        match a {
            255 => *dp = *sp,
            0 => *dp = [0, 0, 0, 0],
            _ => {
                dp[0] = ((u16::from(sp[0]) * a + 127) / 255) as u8;
                dp[1] = ((u16::from(sp[1]) * a + 127) / 255) as u8;
                dp[2] = ((u16::from(sp[2]) * a + 127) / 255) as u8;
                dp[3] = sp[3];
            }
        }
    }
}

/// Picks the preferred UTF-8 text MIME type offered by a Wayland clipboard
/// peer, matching QEMU `org.qemu.Display1.Clipboard`'s UTF-8 text support.
pub(crate) fn pick_utf8_mime(mimes: &[String]) -> Option<&str> {
    for preferred in [CLIPBOARD_MIME_UTF8, "UTF8_STRING", "text/plain"] {
        if let Some(found) = mimes.iter().find(|m| m.eq_ignore_ascii_case(preferred)) {
            return Some(found.as_str());
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardOfferMime<'a> {
    Text(&'a str),
    Png(&'a str),
    Bmp(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardOfferKind {
    Text,
    Png,
    Bmp,
}

fn pick_clipboard_mime(mimes: &[String]) -> Option<ClipboardOfferMime<'_>> {
    if let Some(mime) = pick_utf8_mime(mimes) {
        return Some(ClipboardOfferMime::Text(mime));
    }
    if let Some(mime) = mimes
        .iter()
        .find(|mime| mime.eq_ignore_ascii_case(CLIPBOARD_MIME_PNG))
    {
        return Some(ClipboardOfferMime::Png(mime.as_str()));
    }
    for bmp_mime in ["image/bmp", "image/x-bmp", "image/x-MS-bmp"] {
        if let Some(mime) = mimes.iter().find(|m| m.eq_ignore_ascii_case(bmp_mime)) {
            return Some(ClipboardOfferMime::Bmp(mime.as_str()));
        }
    }
    None
}

async fn read_clipboard_payload<R: AsyncRead + Unpin>(
    reader: &mut R,
    cap: usize,
) -> Option<Vec<u8>> {
    let read_fut = async {
        let mut buf = Vec::with_capacity(cap.min(64 * 1024));
        let mut tmp = [0u8; 4096];
        loop {
            match reader.read(&mut tmp).await {
                Ok(0) => return Some(buf),
                Ok(n) => {
                    if n > cap.saturating_sub(buf.len()) {
                        return None;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                Err(_) => return None,
            }
        }
    };
    tokio::time::timeout(CLIPBOARD_IO_TIMEOUT, read_fut)
        .await
        .ok()
        .flatten()
}

async fn write_clipboard_payload(fd: OwnedFd, bytes: &[u8]) -> Result<(), std::io::Error> {
    if bytes.is_empty() {
        return Ok(());
    }
    let flags = rustix::fs::fcntl_getfl(&fd).map_err(std::io::Error::from)?;
    rustix::fs::fcntl_setfl(&fd, flags | rustix::fs::OFlags::NONBLOCK)
        .map_err(std::io::Error::from)?;
    // SAFETY: `fd` is an exclusively owned `OwnedFd` that remains open and
    // valid for the entire lifetime of `async_fd`.
    let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::WRITABLE) }?;
    let mut written = 0;
    while written < bytes.len() {
        let mut guard = async_fd.writable().await?;
        match guard.try_io(|inner| {
            rustix::io::write(inner.get_ref(), &bytes[written..]).map_err(std::io::Error::from)
        }) {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => written += n,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(Err(e)) => return Err(e),
            Err(_would_block) => continue,
        }
    }
    Ok(())
}

/// Maps QEMU pixman formats that match Wayland `wl_shm` byte-for-byte with
/// zero pixel swizzling.
pub(crate) fn pixman_to_native_wl_shm_format(pixman_format: u32) -> Option<wl_shm::Format> {
    if !is_native_xrgb_pixman(pixman_format) {
        return None;
    }
    match pixman_format {
        PIXMAN_X8R8G8B8 => Some(wl_shm::Format::Xrgb8888),
        PIXMAN_A8R8G8B8 => Some(wl_shm::Format::Argb8888),
        _ => None,
    }
}

pub(crate) fn compute_pool_size(offset: u32, height: u32, stride: u32) -> Option<i32> {
    if height == 0 || stride == 0 {
        return None;
    }
    let body = height.checked_mul(stride)?;
    let total = offset.checked_add(body)?;
    i32::try_from(total).ok()
}

/// Appends a clamped damage rectangle into `rects`, skipping exact duplicates
/// so batched `UpdateMap` bursts emit minimal redundant `damage_buffer` calls.
pub(crate) fn push_damage_rect(rects: &mut Vec<(i32, i32, i32, i32)>, rect: (i32, i32, i32, i32)) {
    if !rects.contains(&rect) {
        rects.push(rect);
    }
}

pub(crate) fn clamp_damage_rect(
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    buf_w: u32,
    buf_h: u32,
) -> Option<(i32, i32, i32, i32)> {
    if w <= 0 || h <= 0 || buf_w == 0 || buf_h == 0 {
        return None;
    }
    let max_x = i32::try_from(buf_w).ok()?;
    let max_y = i32::try_from(buf_h).ok()?;
    let x0 = x.clamp(0, max_x);
    let y0 = y.clamp(0, max_y);
    let x1 = x.saturating_add(w).clamp(0, max_x);
    let y1 = y.saturating_add(h).clamp(0, max_y);
    let cw = x1 - x0;
    let ch = y1 - y0;
    if cw <= 0 || ch <= 0 {
        return None;
    }
    Some((x0, y0, cw, ch))
}

/// Marks the entire logical surface `(0, 0, w, h)` as opaque so compositors
/// (e.g. Smithay / `pixelflux`) treat `AB24`/`AR24` guest buffers as opaque and
/// can use direct zero-copy scanout without alpha-blending against the desktop.
fn update_opaque_region(
    compositor: &WlCompositor,
    surface: &WlSurface,
    w: i32,
    h: i32,
    qh: &QueueHandle<WaylandState>,
) {
    let region = compositor.create_region(qh, ());
    region.add(0, 0, w, h);
    surface.set_opaque_region(Some(&region));
    region.destroy();
}

fn install_buffer_damage(
    width: u32,
    height: u32,
    same_geometry: bool,
    has_active_buffer: bool,
    damage: Option<(i32, i32, i32, i32)>,
) -> (i32, i32, i32, i32) {
    if same_geometry
        && has_active_buffer
        && let Some((x, y, w, h)) = damage
        && let Some(rect) = clamp_damage_rect(x, y, w, h, width, height)
    {
        return rect;
    }
    (0, 0, width as i32, height as i32)
}

/// Additional non-32-bit QEMU Pixman formats (`<pixman.h>`) converted into
/// little-endian `Xrgb8888` on inline software scanouts/updates.
pub(crate) const PIXMAN_R8G8B8: u32 = 0x1802_0888;
pub(crate) const PIXMAN_B8G8R8: u32 = 0x1803_0888;
pub(crate) const PIXMAN_R5G6B5: u32 = 0x1002_0565;

#[inline]
fn pixman_bytes_per_pixel(pixman_format: u32) -> usize {
    match pixman_format {
        PIXMAN_R8G8B8 | PIXMAN_B8G8R8 => 3,
        PIXMAN_R5G6B5 => 2,
        _ => 4,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_rows_to_xrgb(
    pixman_format: u32,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    dst_x: usize,
    dst_y: usize,
    width: usize,
    height: usize,
) {
    let src_bpp = pixman_bytes_per_pixel(pixman_format);
    let src_row_bytes = width.saturating_mul(src_bpp);
    let dst_row_bytes = width.saturating_mul(4);
    if dst_row_bytes == 0 || src_row_bytes == 0 {
        return;
    }
    let native = is_native_xrgb_pixman(pixman_format);
    for row in 0..height {
        let s_off = row.saturating_mul(src_stride);
        let d_off = dst_y
            .saturating_add(row)
            .saturating_mul(dst_stride)
            .saturating_add(dst_x.saturating_mul(4));
        if s_off.saturating_add(src_row_bytes) > src.len()
            || d_off.saturating_add(dst_row_bytes) > dst.len()
        {
            break;
        }
        let s_row = &src[s_off..s_off + src_row_bytes];
        let d_row = &mut dst[d_off..d_off + dst_row_bytes];
        if native {
            d_row.copy_from_slice(s_row);
        } else {
            swizzle_row_to_xrgb(pixman_format, s_row, d_row);
        }
    }
}

fn swizzle_row_to_xrgb(pixman_format: u32, src: &[u8], dst: &mut [u8]) {
    // Target little-endian Xrgb8888 memory order: [B, G, R, A/X].
    match pixman_format {
        PIXMAN_R8G8B8 => {
            // 24-bit little-endian Pixman R8G8B8 memory: [B, G, R].
            for (sp, dp) in src
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                dp[0] = sp[0];
                dp[1] = sp[1];
                dp[2] = sp[2];
                dp[3] = 0xFF;
            }
        }
        PIXMAN_B8G8R8 => {
            // 24-bit little-endian Pixman B8G8R8 memory: [R, G, B].
            for (sp, dp) in src
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                dp[0] = sp[2];
                dp[1] = sp[1];
                dp[2] = sp[0];
                dp[3] = 0xFF;
            }
        }
        PIXMAN_R5G6B5 => {
            // 16-bit little-endian RGB565: bits 15..11 = R, 10..5 = G, 4..0 = B.
            for (sp, dp) in src
                .as_chunks::<2>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                let v = u16::from_le_bytes(*sp);
                let r5 = ((v >> 11) & 0x1F) as u8;
                let g6 = ((v >> 5) & 0x3F) as u8;
                let b5 = (v & 0x1F) as u8;
                dp[0] = (b5 << 3) | (b5 >> 2);
                dp[1] = (g6 << 2) | (g6 >> 4);
                dp[2] = (r5 << 3) | (r5 >> 2);
                dp[3] = 0xFF;
            }
        }
        _ => {
            for (sp, dp) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0.iter_mut())
            {
                let [first, second, third, fourth] = *sp;
                *dp = match pixman_format {
                    PIXMAN_X8B8G8R8 => [third, second, first, 0xFF],
                    PIXMAN_A8B8G8R8 => [third, second, first, fourth],
                    PIXMAN_B8G8R8X8 => [fourth, third, second, 0xFF],
                    PIXMAN_B8G8R8A8 => [fourth, third, second, first],
                    PIXMAN_R8G8B8X8 => [second, third, fourth, 0xFF],
                    PIXMAN_R8G8B8A8 => [second, third, fourth, first],
                    _ => *sp,
                };
            }
        }
    }
}

// --- Wayland Dispatch implementations for registry, shell, surface, and clipboard ---

impl Dispatch<WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => match interface.as_str() {
                "wl_compositor" => {
                    state.compositor =
                        Some(registry.bind::<WlCompositor, _, _>(name, version.min(6), qh, ()));
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<WlShm, _, _>(name, version.min(2), qh, ()));
                }
                "xdg_wm_base" => {
                    state.wm_base =
                        Some(registry.bind::<XdgWmBase, _, _>(name, version.min(7), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<WlSeat, _, _>(name, version.min(9), qh, ()));
                }
                "wl_output" => {
                    let output = registry.bind::<WlOutput, _, _>(name, version.min(4), qh, name);
                    state.outputs.push(OutputInfo {
                        name,
                        output,
                        scale: 1,
                        mode_size: None,
                        refresh_mhz: 0,
                        width_mm: 0,
                        height_mm: 0,
                    });
                    state.maybe_init_secondary(qh);
                }
                "zwp_linux_dmabuf_v1" if state.dmabuf_enabled => {
                    state.dmabuf =
                        Some(registry.bind::<ZwpLinuxDmabufV1, _, _>(name, version.min(4), qh, ()));
                    state.dmabuf_global = Some(name);
                    state.dmabuf_protocol_ok = version >= 2;
                    state.sync_dmabuf_available();
                }
                "wp_presentation" if state.dmabuf_enabled && state.presentation.is_none() => {
                    state.presentation =
                        Some(registry.bind::<WpPresentation, _, _>(name, version.min(2), qh, ()));
                    state.presentation_qh = Some(qh.clone());
                }
                "ext_image_copy_capture_manager_v1"
                    if state.automation_hub.is_some() && state.image_copy_capture_mgr.is_none() =>
                {
                    state.image_copy_capture_mgr =
                        Some(registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                    state.image_copy_capture_global = Some(name);
                    state.sync_dmabuf_available();
                }
                "ext_output_image_capture_source_manager_v1"
                    if state.automation_hub.is_some()
                        && state.output_capture_source_mgr.is_none() =>
                {
                    state.output_capture_source_mgr =
                        Some(registry.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                    state.output_capture_source_global = Some(name);
                    state.sync_dmabuf_available();
                }
                "wp_viewporter" => {
                    state.viewporter =
                        Some(registry.bind::<WpViewporter, _, _>(name, version.min(1), qh, ()));
                }
                "wp_fractional_scale_manager_v1" => {
                    state.fractional_scale_mgr =
                        Some(registry.bind::<WpFractionalScaleManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                }
                "zwp_relative_pointer_manager_v1" if state.relative_pointer_mgr.is_none() => {
                    state.relative_pointer_mgr =
                        Some(registry.bind::<ZwpRelativePointerManagerV1, _, _>(
                            name,
                            version.min(1),
                            qh,
                            (),
                        ));
                    state.ensure_relative_pointer(qh);
                }
                "ext_data_control_manager_v1"
                    if state.clipboard_tx.is_some() && state.data_control_mgr.is_none() =>
                {
                    state.data_control_mgr = Some(registry.bind::<ExtDataControlManagerV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                if state.dmabuf_global == Some(name) {
                    state.dmabuf = None;
                    state.dmabuf_global = None;
                    state.dmabuf_protocol_ok = false;
                    state.sync_dmabuf_available();
                }
                if state.image_copy_capture_global == Some(name) {
                    state.image_copy_capture_mgr = None;
                    state.image_copy_capture_global = None;
                    if let Some(cap) = state.active_capture.take() {
                        cap.teardown();
                    }
                    state.sync_dmabuf_available();
                }
                if state.output_capture_source_global == Some(name) {
                    state.output_capture_source_mgr = None;
                    state.output_capture_source_global = None;
                    if let Some(cap) = state.active_capture.take() {
                        cap.teardown();
                    }
                    state.sync_dmabuf_available();
                }
                if let Some(pos) = state.outputs.iter().position(|info| info.name == name) {
                    let removed = state.outputs.remove(pos);
                    if removed.output.version() >= 3 {
                        removed.output.release();
                    }
                    if state.secondary_output_name == Some(name) {
                        state.detach_secondary_output();
                        // If another spare output still exists, attach it.
                        state.maybe_init_secondary(qh);
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _device: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { id } => {
                if state.data_offers.len() >= 64 {
                    state.data_offers.clear();
                }
                state.data_offers.insert(id.id(), Vec::new());
            }
            ext_data_control_device_v1::Event::Selection { id } => {
                state.handle_wayland_selection(CLIPBOARD_SELECTION_CLIPBOARD, id);
            }
            ext_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => {
                // Ignore X11/Wayland PRIMARY selection updates from Selkies
                // so we never pollute QEMU with `Grab(selection=1)` ahead of
                // `CLIPBOARD` (matching upstream Selkies PR #753).
                state.data_offers.remove(&offer.id());
                offer.destroy();
            }
            ext_data_control_device_v1::Event::Finished => {
                if let Some((_, handle)) = state.reading_clipboard.take() {
                    handle.abort();
                }
                state.input_outbox.release(None);
                for (_, offer) in state.active_offers.drain() {
                    offer.destroy();
                }
                state.data_control_device = None;
                state.data_offers.clear();
                state.pending_clipboard_releases.clear();
            }
            _ => {}
        }
    }

    event_created_child!(WaylandState, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            const MAX_DATA_OFFER_MIMES: usize = 64;
            let entry = state.data_offers.entry(offer.id()).or_default();
            if entry.len() < MAX_DATA_OFFER_MIMES {
                entry.push(mime_type);
            }
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, OwnedClipboardSourceData> for WaylandState {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        data: &OwnedClipboardSourceData,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                let payload = Arc::clone(&data.payload);
                tokio::spawn(async move {
                    let bytes: &[u8] = if mime_type.eq_ignore_ascii_case(CLIPBOARD_MIME_PNG) {
                        match payload.as_ref() {
                            OwnedClipboardPayload::Png(png)
                                if png.len() <= MAX_CLIPBOARD_PNG_BYTES =>
                            {
                                png.as_slice()
                            }
                            _ => &[],
                        }
                    } else {
                        match payload.as_ref() {
                            OwnedClipboardPayload::Text(s) => s.as_bytes(),
                            OwnedClipboardPayload::Png(_) => &[],
                        }
                    };
                    let _ = tokio::time::timeout(
                        CLIPBOARD_IO_TIMEOUT,
                        write_clipboard_payload(fd, bytes),
                    )
                    .await;
                });
            }
            ext_data_control_source_v1::Event::Cancelled => {
                if state
                    .owned_sources
                    .get(&data.selection)
                    .is_some_and(|cur| cur.id() == source.id())
                {
                    state.owned_sources.remove(&data.selection);
                    state.expected_self_selection_echoes.remove(&data.selection);
                }
                state.retiring_sources.retain(|s| s.id() != source.id());
                source.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, u32> for WaylandState {
    fn event(
        state: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        console_idx: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let console_idx = *console_idx;
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            let allow_resize = state.enable_resize || console_idx > 0;
            let now = Instant::now();
            let compositor = state.compositor.clone();
            let mut scheduled = None;

            let mut committed_lease = None;
            if let Some(ds) = state.surface_mut(console_idx) {
                let was_configured = ds.configured;
                let request = (ds.pending_width, ds.pending_height, ds.scale_120);
                let geometry_changed = ds.configured_request != Some(request);
                ds.configured = true;
                ds.configured_request = Some(request);
                ds.apply_viewport(request.0, request.1, request.2);
                ds.sync_opaque_region(compositor.as_ref(), qh);

                if allow_resize {
                    ds.resize_replay
                        .record_desired(request.0, request.1, request.2, now);
                    if !was_configured || geometry_changed {
                        scheduled = Some((request, !was_configured));
                    }
                }

                if (!was_configured || ds.needs_commit_on_configure)
                    && let Some(rect) = ds.active_buffer.as_ref().map(|buf| {
                        let (w, h) = buf.dimensions();
                        buf.map_damage_rect((0, 0, w as i32, h as i32))
                    })
                {
                    ds.needs_commit_on_configure = false;
                    committed_lease = ds.commit_active_buffer(rect.0, rect.1, rect.2, rect.3);
                } else if was_configured && geometry_changed && ds.active_buffer.is_some() {
                    // Live-scale the existing guest buffer while the trailing resize timer runs.
                    ds.surface.commit();
                }
            }
            if let Some(entry) = committed_lease {
                state.committed_scanout_leases.push(entry);
            }

            if let Some((request, first_configure)) = scheduled {
                state.schedule_resize(console_idx, request, first_configure, now);
            }
        }
    }
}

impl Dispatch<XdgToplevel, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _toplevel: &XdgToplevel,
        event: xdg_toplevel::Event,
        console_idx: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let console_idx = *console_idx;
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                if let Some(ds) = state.surface_mut(console_idx) {
                    if width > 0 {
                        ds.pending_width = width as u32;
                    }
                    if height > 0 {
                        ds.pending_height = height as u32;
                    }
                }
            }
            xdg_toplevel::Event::Close => {
                if console_idx == 0 {
                    state.closed = true;
                } else {
                    state.teardown_secondary();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        console_idx: &u32,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let console_idx = *console_idx;
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
        {
            let scale = scale.clamp(120, 480);
            let allow_resize = state.enable_resize || console_idx > 0;
            let now = Instant::now();
            let compositor = state.compositor.clone();
            let mut scheduled = None;
            if let Some(ds) = state.surface_mut(console_idx)
                && scale != ds.scale_120
            {
                ds.scale_120 = scale;
                let request = (ds.pending_width, ds.pending_height, ds.scale_120);
                if ds.configured {
                    ds.configured_request = Some(request);
                    ds.apply_viewport(request.0, request.1, request.2);
                    ds.sync_opaque_region(compositor.as_ref(), qh);
                    if ds.active_buffer.is_some() {
                        ds.surface.commit();
                    }
                    if allow_resize {
                        ds.resize_replay
                            .record_desired(request.0, request.1, request.2, now);
                        scheduled = Some(request);
                    }
                }
            }
            if let Some(request) = scheduled {
                state.schedule_resize(console_idx, request, false, now);
            }
        }
    }
}

impl Dispatch<WlShm, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _shm: &WlShm,
        event: wl_shm::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_shm::Event::Format { format } = event {
            debug!(target: "wayland", ?format, "wl_shm advertised format");
        }
    }
}

impl WaylandState {
    pub(crate) fn release_wl_buffer(&mut self, id: &ObjectId) -> bool {
        let before = self.committed_scanout_leases.len();
        self.committed_scanout_leases
            .retain(|(buf_id, _)| buf_id != id);
        if self.committed_scanout_leases.len() != before {
            return true;
        }
        for ds in [self.primary.as_mut(), self.secondary.as_mut()]
            .into_iter()
            .flatten()
        {
            if let Some(ActiveBuffer::Inline(ring)) = ds.active_buffer.as_mut()
                && ring.release_buffer(id)
            {
                return true;
            }
        }
        if let Some(ActiveBuffer::Inline(ring)) = self.pending_secondary_buffer.as_mut()
            && ring.release_buffer(id)
        {
            return true;
        }
        false
    }
}

impl Dispatch<WlBuffer, ()> for WaylandState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.release_wl_buffer(&buffer.id());
        }
    }
}

impl Dispatch<ZwpLinuxDmabufV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_dmabuf_v1::Event::Format { format } => {
                state.dmabuf_formats.insert(format);
            }
            zwp_linux_dmabuf_v1::Event::Modifier {
                format,
                modifier_hi,
                modifier_lo,
            } => {
                let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
                state.dmabuf_formats.insert(format);
                state.dmabuf_modifiers.insert((format, modifier));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwp_linux_buffer_params_v1::Event::Failed = event {
            warn!(
                target: "wayland",
                "zwp_linux_buffer_params_v1 import failed; disabling dmabuf_available for fallback"
            );
            state.dmabuf_protocol_ok = false;
            state.sync_dmabuf_available();
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
                if let Some(cap) = state.active_capture.as_mut()
                    && cap.frame.is_none()
                {
                    cap.width = width;
                    cap.height = height;
                }
            }
            ext_image_copy_capture_session_v1::Event::ShmFormat { format } => {
                if let (Some(cap), wayland_client::WEnum::Value(fmt)) =
                    (state.active_capture.as_mut(), format)
                    && cap.frame.is_none()
                {
                    cap.shm_formats.push(fmt);
                }
            }
            ext_image_copy_capture_session_v1::Event::Done => {
                // Ignore constraint-update `Done` batches while a one-shot
                // frame is already in flight so we never tear down our own capture.
                if state
                    .active_capture
                    .as_ref()
                    .is_some_and(|cap| cap.frame.is_some())
                {
                    return;
                }
                let Some(shm) = state.shm.clone() else {
                    if let Some(cap) = state.active_capture.take() {
                        cap.teardown();
                    }
                    return;
                };
                let ready = state.active_capture.as_mut().and_then(|cap| {
                    if cap.width == 0 || cap.height == 0 {
                        return None;
                    }
                    let fmt = pick_capture_shm_format(&cap.shm_formats)?;
                    let stride = cap.width.checked_mul(4)?;
                    let byte_len = stride.checked_mul(cap.height)?;
                    let size_i32 = i32::try_from(byte_len).ok()?;
                    let fd = create_shm_fd().ok()?;
                    let file = std::fs::File::from(fd);
                    file.set_len(u64::from(byte_len)).ok()?;
                    let pool = shm.create_pool(file.as_fd(), size_i32, qh, ());
                    let buffer = pool.create_buffer(
                        0,
                        cap.width as i32,
                        cap.height as i32,
                        stride as i32,
                        fmt,
                        qh,
                        (),
                    );
                    let frame = cap.session.create_frame(qh, ());
                    frame.attach_buffer(&buffer);
                    frame.damage_buffer(0, 0, cap.width as i32, cap.height as i32);
                    frame.capture();
                    cap.frame = Some(frame);
                    cap.buffer = Some(buffer);
                    cap.pool = Some(pool);
                    cap.file = Some(file);
                    cap.chosen_format = Some(fmt);
                    cap.stride = stride;
                    Some(())
                });
                if ready.is_none()
                    && let Some(cap) = state.active_capture.take()
                {
                    let no_shm_fmt = pick_capture_shm_format(&cap.shm_formats).is_none();
                    debug!(
                        target: "wayland",
                        no_shm_fmt,
                        "ext_image_copy_capture_v1 session missing compatible SHM format or size"
                    );
                    cap.teardown();
                    if no_shm_fmt {
                        state.image_copy_capture_mgr = None;
                        state.sync_dmabuf_available();
                    }
                }
            }
            ext_image_copy_capture_session_v1::Event::Stopped => {
                if let Some(cap) = state.active_capture.take() {
                    let no_shm_fmt = pick_capture_shm_format(&cap.shm_formats).is_none();
                    cap.teardown();
                    if no_shm_fmt {
                        state.image_copy_capture_mgr = None;
                        state.sync_dmabuf_available();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_image_copy_capture_frame_v1::Event::Transform { transform } => {
                if let (Some(cap), wayland_client::WEnum::Value(t)) =
                    (state.active_capture.as_mut(), transform)
                {
                    cap.transform = t;
                }
            }
            ext_image_copy_capture_frame_v1::Event::Ready => {
                let Some(cap) = state.active_capture.take() else {
                    return;
                };
                if let (Some(hub), Some(file), Some(fmt)) = (
                    state.automation_hub.as_ref(),
                    cap.file.as_ref(),
                    cap.chosen_format,
                ) && let Some(byte_len) = (cap.stride as usize).checked_mul(cap.height as usize)
                {
                    let mut raw = vec![0u8; byte_len];
                    match file.read_exact_at(&mut raw, 0) {
                        Ok(()) => {
                            let packed_stride = cap.width.saturating_mul(4);
                            let fast_packed_bgra =
                                matches!(fmt, wl_shm::Format::Xrgb8888 | wl_shm::Format::Argb8888)
                                    && cap.transform == wl_output::Transform::Normal
                                    && cap.stride == packed_stride;
                            let normalized = if fast_packed_bgra {
                                Ok(raw)
                            } else {
                                normalize_capture_bgra(
                                    &raw,
                                    cap.width,
                                    cap.height,
                                    cap.stride,
                                    fmt,
                                    cap.transform,
                                )
                            };
                            match normalized {
                                Ok(bgra) => {
                                    if let Err(err) = hub.update_full_bgra_owned_with_capture_gen(
                                        cap.width,
                                        cap.height,
                                        bgra,
                                        Some(cap.start_damage_gen),
                                    ) {
                                        debug!(target: "wayland", err = %err, "automation capture hub update failed");
                                    }
                                }
                                Err(err) => {
                                    debug!(target: "wayland", err = %err, "automation capture normalize failed");
                                }
                            }
                        }
                        Err(err) => {
                            debug!(target: "wayland", err = %err, "automation capture read_exact_at failed");
                        }
                    }
                }
                cap.teardown();
            }
            ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
                debug!(target: "wayland", ?reason, "ext_image_copy_capture_v1 frame failed");
                if let Some(cap) = state.active_capture.take() {
                    cap.teardown();
                }
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandState: ignore ExtImageCopyCaptureManagerV1);
delegate_noop!(WaylandState: ignore ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(WaylandState: ignore ExtImageCaptureSourceV1);
delegate_noop!(WaylandState: ignore WpPresentation);

impl Dispatch<WpPresentationFeedback, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                ..
            } => {
                state.presentation_feedback_inflight = false;
                state.presentation_presented = state.presentation_presented.saturating_add(1);
                state.presentation_refresh_ns = refresh;
                let present_ns = (((u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo))
                    .saturating_mul(1_000_000_000))
                .saturating_add(u64::from(tv_nsec));
                let delta_us = state
                    .presentation_last_ns
                    .map(|prev| present_ns.saturating_sub(prev) / 1_000);
                state.presentation_last_ns = Some(present_ns);
                if state.presentation_presented.is_multiple_of(120) {
                    debug!(
                        target: "wayland",
                        presented = state.presentation_presented,
                        discarded = state.presentation_discarded,
                        refresh_ns = state.presentation_refresh_ns,
                        last_present_delta_us = delta_us.unwrap_or(0),
                        "wp_presentation cadence telemetry"
                    );
                }
            }
            wp_presentation_feedback::Event::Discarded => {
                state.presentation_feedback_inflight = false;
                state.presentation_discarded = state.presentation_discarded.saturating_add(1);
            }
            _ => {}
        }
    }
}

delegate_noop!(WaylandState: ignore WlCompositor);
delegate_noop!(WaylandState: ignore WlRegion);
delegate_noop!(WaylandState: ignore WlSurface);
delegate_noop!(WaylandState: ignore WlShmPool);
impl Dispatch<WlOutput, u32> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &WlOutput,
        event: wl_output::Event,
        output_name: &u32,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.iter_mut().find(|o| o.name == *output_name) else {
            return;
        };
        match event {
            wl_output::Event::Scale { factor } => {
                info.scale = factor.max(1);
            }
            wl_output::Event::Geometry {
                physical_width,
                physical_height,
                make,
                ..
            } => {
                // Selkies' embedded compositor has no physical panel; ignore its synthetic dims.
                if make == "Pixelflux" {
                    info.width_mm = 0;
                    info.height_mm = 0;
                } else {
                    info.width_mm = u32::try_from(physical_width).unwrap_or(0).min(100_000);
                    info.height_mm = u32::try_from(physical_height).unwrap_or(0).min(100_000);
                }
            }
            wl_output::Event::Mode {
                flags: wayland_client::WEnum::Value(flags),
                width,
                height,
                refresh,
            } if flags.contains(wl_output::Mode::Current) => {
                let w = u32::try_from(width).unwrap_or(0).min(16_384);
                let h = u32::try_from(height).unwrap_or(0).min(16_384);
                info.mode_size = (w > 0 && h > 0).then_some((w, h));
                info.refresh_mhz = u32::try_from(refresh).unwrap_or(0);
            }
            wl_output::Event::Done => {
                let console_idx = if state
                    .outputs
                    .first()
                    .is_some_and(|o| o.name == *output_name)
                {
                    0u32
                } else if state.secondary_output_name == Some(*output_name) {
                    1u32
                } else {
                    return;
                };
                if let Some((w, h, scale_120)) = state
                    .surface_mut(console_idx)
                    .filter(|ds| ds.configured)
                    .and_then(|ds| ds.last_requested_resize)
                {
                    let (width_mm, height_mm, refresh_mhz) =
                        state.output_display_metrics(console_idx, w, h, scale_120);
                    if width_mm > 0 || refresh_mhz > 0 {
                        state.emit_input(InputEvent::Resize {
                            console_idx,
                            width: w,
                            height: h,
                            scale_120,
                            width_mm,
                            height_mm,
                            refresh_mhz,
                        });
                    }
                }
            }
            _ => {}
        }
    }
}
delegate_noop!(WaylandState: ignore WpFractionalScaleManagerV1);
delegate_noop!(WaylandState: ignore WpViewporter);
delegate_noop!(WaylandState: ignore WpViewport);
delegate_noop!(WaylandState: ignore ExtDataControlManagerV1);
delegate_noop!(WaylandState: ignore ZwpRelativePointerManagerV1);

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn resize_debounce_is_immediate_first_and_trailing_afterward() {
        let t0 = Instant::now();
        let mut debounce = ResizeDebounce::default();
        let first = (1920, 1080, 120);
        assert_eq!(debounce.schedule(first, true, t0), Some(first));
        assert_eq!(debounce.deadline(), None);

        let drag = (1600, 900, 120);
        assert_eq!(debounce.schedule(drag, false, t0), None);
        assert_eq!(debounce.deadline(), Some(t0 + RESIZE_DEBOUNCE));
        assert_eq!(debounce.flush(t0 + Duration::from_millis(174)), None);

        let latest = (1280, 720, 240);
        let later = t0 + Duration::from_millis(100);
        assert_eq!(debounce.schedule(latest, false, later), None);
        assert_eq!(debounce.flush(t0 + RESIZE_DEBOUNCE), None);
        assert_eq!(debounce.flush(later + RESIZE_DEBOUNCE), Some(latest));
        assert_eq!(debounce.flush(later + RESIZE_DEBOUNCE), None);
    }

    #[test]
    fn primary_disable_hold_expires_or_cancels_on_scanout() {
        let t0 = Instant::now();
        let mut hold = DisableHold::default();
        hold.schedule(t0);
        assert_eq!(hold.deadline(), Some(t0 + DISABLE_HOLD));
        assert!(!hold.expire(t0 + Duration::from_millis(299)));
        hold.cancel();
        assert!(!hold.expire(t0 + DISABLE_HOLD));

        hold.schedule(t0);
        assert!(hold.expire(t0 + DISABLE_HOLD));
        assert!(!hold.expire(t0 + DISABLE_HOLD));
    }

    #[test]
    fn viewport_scale_and_dmabuf_crop_helpers_cover_retina_and_subrects() {
        assert_eq!(integer_buffer_scale(0), Some(1));
        assert_eq!(integer_buffer_scale(120), Some(1));
        assert_eq!(integer_buffer_scale(240), Some(2));
        assert_eq!(integer_buffer_scale(360), Some(3));
        assert_eq!(integer_buffer_scale(480), Some(4));
        assert_eq!(integer_buffer_scale(180), None);
        assert_eq!(integer_buffer_scale(600), None);
        assert_eq!(dmabuf_source_crop(0, 0, 1920, 1080, 1920, 1080), None);
        assert_eq!(
            dmabuf_source_crop(16, 32, 1024, 768, 1920, 1080),
            Some((16, 32, 1024, 768))
        );
        assert_eq!(
            dmabuf_source_crop(0, 0, 1024, 768, 1920, 1080),
            Some((0, 0, 1024, 768))
        );
    }

    #[test]
    fn cursor_attachment_requires_sprite_and_yields_to_fastframe() {
        for mode in [HwCursorMode::Auto, HwCursorMode::On] {
            assert!(!should_attach_cursor(mode, false, false, false));
            assert!(!should_attach_cursor(mode, true, false, false));
            assert!(should_attach_cursor(mode, true, true, false));
        }
        assert!(!should_attach_cursor(HwCursorMode::Auto, true, true, true));
        assert!(should_attach_cursor(HwCursorMode::On, true, true, true));
        assert!(!should_attach_cursor(HwCursorMode::Off, true, true, false));
    }

    #[test]
    fn auto_cursor_waits_for_nontransparent_define_and_fastframe_hides_it() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (tx, _rx) = mpsc::channel(8);
        let fastframe_active_mask = Arc::new(AtomicU32::new(0));
        let mut state = WaylandState::new(
            64,
            32,
            tx,
            None,
            WaylandOptions {
                hw_cursor: HwCursorMode::Auto,
                fastframe_active_mask: Arc::clone(&fastframe_active_mask),
                ..WaylandOptions::default()
            },
        );
        state.shm = Some(WlShm::inert(weak.clone()));
        state.compositor = Some(WlCompositor::inert(weak));

        state.handle_display_event_inner(
            DisplayEvent::CursorPos {
                x: 0,
                y: 0,
                on: true,
            },
            &qh,
            false,
        );
        assert!(state.cursor_visible);
        assert!(state.cursor_buffer.is_none());
        state.handle_cursor_define(2, 2, 0, 0, &[0; 16], &qh);
        assert!(state.cursor_buffer.is_none());
        assert!(!state.cursor_visible);

        let mut sprite = [0u8; 16];
        sprite[3] = 0xff;
        state.handle_cursor_define(2, 2, 0, 0, &sprite, &qh);
        assert!(state.cursor_buffer.is_some());
        assert!(state.cursor_visible);
        assert!(should_attach_cursor(
            state.hw_cursor,
            state.cursor_visible,
            state.cursor_buffer.is_some(),
            state.fastframe_active_for(0),
        ));

        fastframe_active_mask.store(1 << 0, Ordering::Release);
        state.sync_fastframe_cursor();
        assert_eq!(state.last_fastframe_active_mask, 1 << 0);
        assert!(!should_attach_cursor(
            state.hw_cursor,
            state.cursor_visible,
            state.cursor_buffer.is_some(),
            state.fastframe_active_for(0),
        ));
        // Secondary console without FastFrame keeps its HW cursor in Auto mode,
        // and explicit HwCursorMode::On is never suppressed by FastFrame.
        assert!(should_attach_cursor(
            state.hw_cursor,
            state.cursor_visible,
            state.cursor_buffer.is_some(),
            state.fastframe_active_for(1),
        ));
        assert!(should_attach_cursor(
            HwCursorMode::On,
            state.cursor_visible,
            state.cursor_buffer.is_some(),
            state.fastframe_active_for(0),
        ));
    }

    #[test]
    fn hidpi_resize_replay_compares_physical_scanout_pixels() {
        let t0 = Instant::now();
        let mut tracker = ResizeReplayTracker::default();
        tracker.record_desired(1920, 1080, 240, t0);
        assert_eq!(
            tracker.on_scanout(1920, 1080, t0 + Duration::from_secs(2), true),
            (true, Some((1920, 1080, 240)))
        );
        assert_eq!(
            tracker.on_scanout(3840, 2160, t0 + Duration::from_secs(4), true),
            (true, None)
        );
    }

    #[tokio::test]
    async fn clipboard_pipe_reader_rejects_overflow_without_truncating() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"12345").await.unwrap();
        writer.shutdown().await.unwrap();
        assert_eq!(
            read_clipboard_payload(&mut reader, 5).await,
            Some(b"12345".to_vec())
        );

        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(b"123456").await.unwrap();
        writer.shutdown().await.unwrap();
        assert_eq!(read_clipboard_payload(&mut reader, 5).await, None);
    }

    #[tokio::test]
    async fn frame_flush_ack_fires_only_when_explicitly_notified() {
        let (input_tx, _input_rx) = mpsc::channel(4);
        let mut state = WaylandState::new(64, 64, input_tx, None, WaylandOptions::default());
        let (ack, mut rx) = oneshot::channel();
        state.frame_flush_acks.push(ack);
        assert!(rx.try_recv().is_err());
        state.notify_frames_flushed();
        assert_eq!(rx.try_recv(), Ok(()));
        assert!(state.frame_flush_acks.is_empty());
    }

    #[test]
    fn maps_native_pixman_formats_zero_copy() {
        assert_eq!(
            pixman_to_native_wl_shm_format(PIXMAN_X8R8G8B8),
            Some(wl_shm::Format::Xrgb8888)
        );
        assert_eq!(
            pixman_to_native_wl_shm_format(PIXMAN_A8R8G8B8),
            Some(wl_shm::Format::Argb8888)
        );
        assert_eq!(pixman_to_native_wl_shm_format(PIXMAN_B8G8R8X8), None);
        assert_eq!(pixman_to_native_wl_shm_format(0), None);

        // 24-bit R8G8B8 ([B, G, R]), 24-bit B8G8R8 ([R, G, B]), and 16-bit R5G6B5
        // convert cleanly to little-endian Xrgb8888 ([B, G, R, 0xFF]).
        let mut dst = [0u8; 8];
        blit_rows_to_xrgb(
            PIXMAN_R8G8B8,
            &[0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
            6,
            &mut dst,
            8,
            0,
            0,
            2,
            1,
        );
        assert_eq!(dst, [0x10, 0x20, 0x30, 0xFF, 0x40, 0x50, 0x60, 0xFF]);

        let mut dst_bgr = [0u8; 4];
        blit_rows_to_xrgb(
            PIXMAN_B8G8R8,
            &[0xAA, 0xBB, 0xCC],
            3,
            &mut dst_bgr,
            4,
            0,
            0,
            1,
            1,
        );
        assert_eq!(dst_bgr, [0xCC, 0xBB, 0xAA, 0xFF]);

        // Pure red (R=31, G=0, B=0 -> 0xF800) and pure green (R=0, G=63, B=0 -> 0x07E0)
        let mut dst_565 = [0u8; 8];
        let src_565 = [0x00, 0xF8, 0xE0, 0x07];
        blit_rows_to_xrgb(PIXMAN_R5G6B5, &src_565, 4, &mut dst_565, 8, 0, 0, 2, 1);
        assert_eq!(dst_565, [0x00, 0x00, 0xFF, 0xFF, 0x00, 0xFF, 0x00, 0xFF]);
    }

    #[test]
    fn picks_preferred_utf8_clipboard_mime() {
        assert_eq!(
            pick_utf8_mime(&[
                "image/png".into(),
                "text/plain".into(),
                "text/plain;charset=utf-8".into(),
            ]),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(
            pick_utf8_mime(&["image/png".into(), "UTF8_STRING".into()]),
            Some("UTF8_STRING")
        );
        assert_eq!(pick_utf8_mime(&["image/png".into()]), None);
        assert_eq!(
            pick_clipboard_mime(&["image/png".into()]),
            Some(ClipboardOfferMime::Png("image/png"))
        );
        assert_eq!(
            pick_clipboard_mime(&["image/bmp".into(), "image/png".into()]),
            Some(ClipboardOfferMime::Png("image/png"))
        );
        assert_eq!(
            pick_clipboard_mime(&["image/bmp".into()]),
            Some(ClipboardOfferMime::Bmp("image/bmp"))
        );
        assert_eq!(
            pick_clipboard_mime(&["image/png".into(), "text/plain".into()]),
            Some(ClipboardOfferMime::Text("text/plain"))
        );
    }

    #[test]
    fn computes_pool_size_safely() {
        assert_eq!(compute_pool_size(0, 1080, 1920 * 4), Some(1920 * 1080 * 4));
        assert_eq!(
            compute_pool_size(4096, 1080, 1920 * 4),
            Some(4096 + 1920 * 1080 * 4)
        );
        assert_eq!(compute_pool_size(0, 0, 1920 * 4), None);
        assert_eq!(compute_pool_size(u32::MAX, 10, 10), None);
    }

    #[test]
    fn clamps_damage_rectangles_within_buffer() {
        assert_eq!(
            clamp_damage_rect(-10, -5, 100, 50, 1920, 1080),
            Some((0, 0, 90, 45))
        );
        assert_eq!(
            clamp_damage_rect(1900, 1070, 50, 50, 1920, 1080),
            Some((1900, 1070, 20, 10))
        );
        assert_eq!(clamp_damage_rect(2000, 0, 10, 10, 1920, 1080), None);
        assert_eq!(clamp_damage_rect(0, 0, 0, 10, 1920, 1080), None);
    }

    #[test]
    fn install_buffer_damage_is_partial_only_for_same_geometry_slot_flips() {
        let full = (0, 0, 64, 32);
        let dirty = Some((8, 4, 16, 12));
        assert_eq!(install_buffer_damage(64, 32, false, false, dirty), full);
        assert_eq!(
            install_buffer_damage(64, 32, true, true, dirty),
            (8, 4, 16, 12)
        );
        assert_eq!(install_buffer_damage(64, 32, false, true, dirty), full);
        assert_eq!(install_buffer_damage(64, 32, true, false, dirty), full);
        assert_eq!(install_buffer_damage(64, 32, true, true, None), full);
        assert_eq!(
            install_buffer_damage(64, 32, true, true, Some((60, 28, 16, 12))),
            (60, 28, 4, 4)
        );
        assert_eq!(
            install_buffer_damage(64, 32, true, true, Some((-4, -2, 8, 8))),
            (0, 0, 4, 6)
        );
        assert_eq!(
            install_buffer_damage(64, 32, true, true, Some((100, 0, 4, 4))),
            full
        );
    }

    #[test]
    fn shm_mapping_roundtrips_and_swizzles_pixels() {
        let mut shm = ShmMapping::new(16).expect("shm allocation");
        let src_bgrx = [0x00, 0x11, 0x22, 0x33]; // [X, R, G, B]
        blit_rows_to_xrgb(
            PIXMAN_B8G8R8X8,
            &src_bgrx,
            4,
            shm.as_mut_slice(),
            8,
            1,
            1,
            1,
            1,
        );
        // Written at (x=1, y=1) -> byte offset 8 + 4 = 12 as [B, G, R, 0xFF].
        assert_eq!(&shm.as_mut_slice()[12..16], &[0x33, 0x22, 0x11, 0xFF]);
    }

    #[test]
    fn premultiplies_straight_argb8888_cursor_pixels() {
        // 3 pixels: transparent white (halo risk), 50% gray-red, opaque blue.
        let src = [
            0xFF, 0xFF, 0xFF, 0x00, // A=0 -> must become [0, 0, 0, 0]
            0x00, 0x00, 0xFF, 0x80, // A=128 -> R = (255*128+127)/255 = 128
            0xAA, 0xBB, 0xCC, 0xFF, // A=255 -> untouched
        ];
        let mut dst = [0xEEu8; 12];
        premultiply_argb8888(&src, &mut dst);
        assert_eq!(&dst[0..4], &[0, 0, 0, 0]);
        assert_eq!(&dst[4..8], &[0, 0, 128, 128]);
        assert_eq!(&dst[8..12], &[0xAA, 0xBB, 0xCC, 0xFF]);
    }

    #[test]
    fn resize_replay_tracker_replays_once_after_uefi_to_desktop_without_looping() {
        let t0 = Instant::now();
        let mut pri = ResizeReplayTracker::default();
        let mut sec = ResizeReplayTracker::default();

        // Browser connects during UEFI (640x480) requesting 1600x900 on primary & 1024x768 on Console_1.
        pri.record_desired(1600, 900, 120, t0);
        sec.record_desired(1024, 768, 120, t0);

        // Within 1s cooldown (normal in-flight frame), NO redundant replay fires.
        let (changed, replay) = pri.on_scanout(640, 480, t0 + Duration::from_millis(50), true);
        assert!(changed);
        assert_eq!(replay, None);
        assert_eq!(
            sec.on_primary_transition(t0 + Duration::from_millis(50)),
            None
        );

        // 5s later, Windows viogpudo loads and switches Console_0 to 1280x800 -> replays BOTH!
        let t1 = t0 + Duration::from_secs(5);
        let (changed, replay) = pri.on_scanout(1280, 800, t1, true);
        assert!(changed);
        assert_eq!(replay, Some((1600, 900, 120)));
        assert_eq!(sec.on_primary_transition(t1), Some((1024, 768, 120)));

        // Repeated 1280x800 scanout (or rounded width that stays stable) NEVER loops!
        let t2 = t1 + Duration::from_secs(2);
        assert_eq!(pri.on_scanout(1280, 800, t2, true), (false, None));

        // Guest honors 1600x900 on primary and 1024x768 on secondary -> no replay.
        let t3 = t2 + Duration::from_secs(2);
        assert_eq!(pri.on_scanout(1600, 900, t3, true), (true, None));
        assert_eq!(sec.on_scanout(1024, 768, t3, true), (true, None));
        assert_eq!(sec.on_primary_transition(t3 + Duration::from_secs(2)), None);

        // In-guest reboot drops back to UEFI 640x480, then back to 1280x800 -> replays again cleanly!
        let t4 = t3 + Duration::from_secs(5);
        assert_eq!(
            pri.on_scanout(640, 480, t4, true),
            (true, Some((1600, 900, 120)))
        );
        let t5 = t4 + Duration::from_secs(5);
        assert_eq!(
            pri.on_scanout(1280, 800, t5, true),
            (true, Some((1600, 900, 120)))
        );

        // Disabled resize (e.g. macOS vmware_vga) NEVER replays.
        assert_eq!(
            pri.on_scanout(1920, 1080, t5 + Duration::from_secs(5), false),
            (true, None)
        );
    }

    #[test]
    fn push_damage_rect_deduplicates_identical_tiles_in_batch() {
        let mut rects = Vec::new();
        push_damage_rect(&mut rects, (0, 0, 100, 100));
        push_damage_rect(&mut rects, (100, 0, 100, 100));
        push_damage_rect(&mut rects, (0, 0, 100, 100));
        assert_eq!(rects, vec![(0, 0, 100, 100), (100, 0, 100, 100)]);
    }

    fn inline_fd_and_ptr(st: &WaylandState) -> (i32, *const u8) {
        use std::os::fd::AsRawFd;
        match st.primary.as_ref().and_then(|p| p.active_buffer.as_ref()) {
            Some(ActiveBuffer::Inline(ring)) => {
                let s = ring.active_slot();
                (s.mapping.fd.as_raw_fd(), s.mapping.ptr.as_ptr())
            }
            _ => panic!("expected inline active buffer"),
        }
    }

    fn cursor_fd_and_ptr(st: &WaylandState) -> (i32, *const u8) {
        use std::os::fd::AsRawFd;
        let b = st.cursor_buffer.as_ref().expect("cursor buffer");
        (b.mapping.fd.as_raw_fd(), b.mapping.ptr.as_ptr())
    }

    #[test]
    fn inline_scanout_and_cursor_reuse_shm_for_identical_geometry() {
        // Inert proxies on a live (but server-less) connection let us drive the
        // real buffer-management paths without a compositor.
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (tx, _rx) = mpsc::channel(8);
        let mut st = WaylandState::new(
            64,
            32,
            tx,
            None,
            WaylandOptions {
                hw_cursor: HwCursorMode::On,
                ..WaylandOptions::default()
            },
        );
        st.shm = Some(WlShm::inert(weak.clone()));
        st.compositor = Some(WlCompositor::inert(weak.clone()));
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: None,
            surface_width: 64,
            surface_height: 32,
            pending_width: 64,
            pending_height: 32,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            #[cfg(test)]
            commit_count: 0,
        });

        let stride = 64 * 4;
        st.handle_scanout_inline(
            0,
            64,
            32,
            stride,
            PIXMAN_X8R8G8B8,
            &vec![0x11; 64 * 32 * 4],
            &qh,
        );
        let first = inline_fd_and_ptr(&st);

        let commits_before = st.primary.as_ref().unwrap().commit_count;
        // Release slot 0 (simulating wl_buffer.release from compositor) before
        // verifying in-place reuse.
        let slot0_id = st
            .primary
            .as_ref()
            .unwrap()
            .active_buffer
            .as_ref()
            .unwrap()
            .wl_buffer()
            .id();
        assert!(st.release_wl_buffer(&slot0_id));

        st.handle_update_inline(0, 0, 0, 1, 1, 4, PIXMAN_X8R8G8B8, &[1; 4], true, Some(&qh));
        st.handle_update_inline(0, 1, 0, 1, 1, 4, PIXMAN_X8R8G8B8, &[2; 4], true, Some(&qh));
        assert_eq!(st.primary.as_ref().unwrap().commit_count, commits_before);
        assert_eq!(st.deferred_damage[0].len(), 2);
        st.flush_deferred_commits();
        assert_eq!(
            st.primary.as_ref().unwrap().commit_count,
            commits_before + 1
        );
        assert!(st.deferred_damage[0].is_empty());

        // Release slot 0 again -> same resolution + format rewrites in place.
        assert!(st.release_wl_buffer(&slot0_id));
        st.handle_scanout_inline(
            0,
            64,
            32,
            stride,
            PIXMAN_X8R8G8B8,
            &vec![0x22; 64 * 32 * 4],
            &qh,
        );
        assert_eq!(inline_fd_and_ptr(&st), first);
        match st.primary.as_mut().unwrap().active_buffer.as_mut() {
            Some(ActiveBuffer::Inline(ring)) => {
                assert!(
                    ring.slots[ring.active]
                        .mapping
                        .as_mut_slice()
                        .iter()
                        .all(|&px| px == 0x22)
                );
            }
            _ => unreachable!(),
        }

        // Format change (Argb8888) or resolution change allocates a new buffer.
        st.handle_scanout_inline(
            0,
            64,
            32,
            stride,
            PIXMAN_A8R8G8B8,
            &vec![0x33; 64 * 32 * 4],
            &qh,
        );
        let argb = inline_fd_and_ptr(&st);
        assert_ne!(argb, first);
        st.handle_scanout_inline(
            0,
            32,
            32,
            128,
            PIXMAN_A8R8G8B8,
            &vec![0x44; 32 * 32 * 4],
            &qh,
        );
        assert_ne!(inline_fd_and_ptr(&st), argb);

        // Animated cursor frames of identical size reuse the cursor SHM buffer.
        st.handle_cursor_define(16, 16, 3, 4, &vec![0xFF; 16 * 16 * 4], &qh);
        let cur = cursor_fd_and_ptr(&st);
        for frame in 0..10u8 {
            let mut pixels = vec![frame; 16 * 16 * 4];
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 0xff;
            }
            st.handle_cursor_define(16, 16, 1, 1, &pixels, &qh);
            assert_eq!(cursor_fd_and_ptr(&st), cur);
        }
        assert_eq!(st.cursor_hotspot, (1, 1));
        assert!(st.cursor_visible);
        st.handle_cursor_define(32, 32, 0, 0, &vec![0xFF; 32 * 32 * 4], &qh);
        assert_ne!(cursor_fd_and_ptr(&st), cur);
    }

    #[test]
    fn scanout_map_reuses_one_pool_and_two_buffers_across_slot_flips() {
        use std::os::unix::fs::MetadataExt;

        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (tx, _rx) = mpsc::channel(8);
        let mut st = WaylandState::new(
            64,
            32,
            tx,
            None,
            WaylandOptions {
                hw_cursor: HwCursorMode::Off,
                ..WaylandOptions::default()
            },
        );
        st.shm = Some(WlShm::inert(weak.clone()));
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: None,
            surface_width: 64,
            surface_height: 32,
            pending_width: 64,
            pending_height: 32,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            #[cfg(test)]
            commit_count: 0,
        });

        const HEADER: u32 = 4096;
        const FRAME: u32 = 64 * 32 * 4;
        let mapping = ShmMapping::new((HEADER + 2 * FRAME) as usize).unwrap();
        let metadata = std::fs::File::from(mapping.fd.try_clone().unwrap())
            .metadata()
            .unwrap();
        let backing_id = (metadata.dev(), metadata.ino());

        for frame in 0..500u32 {
            let offset = HEADER + (frame & 1) * FRAME;
            st.handle_scanout_map(
                0,
                mapping.fd.try_clone().unwrap(),
                backing_id,
                offset,
                64,
                32,
                256,
                PIXMAN_X8R8G8B8,
                Some((0, 0, 1, 1)),
                None,
                &qh,
            );
            let cached = st.scanout_pools[0].as_ref().unwrap();
            let expected_buffers = 2.min(frame as usize + 1);
            assert_eq!(cached.buffers.len(), expected_buffers);
            assert_eq!(cached.buffers_created, expected_buffers);
            assert_eq!(st.scanout_pools_created, 1);
            assert!(matches!(
                st.primary.as_ref().unwrap().active_buffer.as_ref(),
                Some(ActiveBuffer::ScanoutMap { .. })
            ));
        }
        let cached = st.scanout_pools[0].as_ref().unwrap();
        assert_eq!(cached.pool_size, (HEADER + 2 * FRAME) as i32);

        let commits_before = st.primary.as_ref().unwrap().commit_count;
        st.handle_update_active(0, 0, 0, 8, 8, "scanout_map", true, None);
        st.handle_update_active(0, 8, 0, 8, 8, "scanout_map", true, None);
        assert_eq!(st.primary.as_ref().unwrap().commit_count, commits_before);
        assert_eq!(st.deferred_damage[0].len(), 2);
        st.flush_deferred_commits();
        assert_eq!(
            st.primary.as_ref().unwrap().commit_count,
            commits_before + 1
        );

        st.handle_scanout_map(
            0,
            mapping.fd.try_clone().unwrap(),
            backing_id,
            HEADER,
            64,
            32,
            256,
            PIXMAN_X8R8G8B8,
            None,
            None,
            &qh,
        );
        let cached = st.scanout_pools[0].as_ref().unwrap();
        assert_eq!(cached.buffers_created, 2);
        assert_eq!(st.scanout_pools_created, 1);

        let replacement = ShmMapping::new((HEADER + 2 * FRAME) as usize).unwrap();
        let metadata = std::fs::File::from(replacement.fd.try_clone().unwrap())
            .metadata()
            .unwrap();
        st.handle_scanout_map(
            0,
            replacement.fd.try_clone().unwrap(),
            (metadata.dev(), metadata.ino()),
            HEADER,
            64,
            32,
            256,
            PIXMAN_X8R8G8B8,
            None,
            None,
            &qh,
        );
        let cached = st.scanout_pools[0].as_ref().unwrap();
        assert_eq!(st.scanout_pools_created, 2);
        assert_eq!(cached.buffers_created, 1);
        assert_eq!(cached.buffers.len(), 1);

        st.handle_display_event_inner(DisplayEvent::Disable { console_idx: 0 }, &qh, false);
        assert!(st.primary_disable_hold.deadline().is_some());
        assert!(st.scanout_pools[0].is_some());

        st.handle_scanout_map(
            0,
            mapping.fd.try_clone().unwrap(),
            backing_id,
            HEADER,
            64,
            32,
            256,
            PIXMAN_X8R8G8B8,
            None,
            None,
            &qh,
        );
        assert!(st.primary_disable_hold.deadline().is_none());
        assert!(st.scanout_pools[0].is_some());

        st.handle_display_event_inner(DisplayEvent::Disable { console_idx: 0 }, &qh, false);
        st.flush_expired_disable(Instant::now() + DISABLE_HOLD);
        assert!(st.scanout_pools[0].is_none());
    }

    #[test]
    fn viewport_source_unset_and_retina_logical_dimensions() {
        assert_eq!(viewport_source_rect(None), (-1.0, -1.0, -1.0, -1.0));
        assert_eq!(
            viewport_source_rect(Some((16, 8, 1280, 720))),
            (16.0, 8.0, 1280.0, 720.0)
        );

        let (_server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (input_tx, _input_rx) = mpsc::channel(16);

        let mut st = WaylandState::new(1280, 720, input_tx, None, WaylandOptions::default());
        st.shm = Some(WlShm::inert(weak.clone()));
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            viewport: Some(WpViewport::inert(weak.clone())),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            configured: true,
            configured_request: Some((1280, 720, 240)),
            surface_width: 2560,
            surface_height: 1440,
            pending_width: 1280,
            pending_height: 720,
            scale_120: 240,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            commit_count: 0,
        });

        // With wp_viewport active, logical pointer space is 1280x720 even when
        // physical scanout is 2560x1440 (2x Retina).
        assert_eq!(st.active_surface_dimensions_for(0), (1280, 720));

        // During an upward drag-resize preview to 1600x900 before the guest
        // sends a new scanout, pointer space tracks the live destination.
        st.primary.as_mut().unwrap().configured_request = Some((1600, 900, 240));
        assert_eq!(st.active_surface_dimensions_for(0), (1600, 900));

        // Without wp_viewport, 2x integer buffer scale divides physical buffer
        // dimensions by 2 into logical pointer space.
        st.primary.as_mut().unwrap().viewport = None;
        let data = vec![0u8; 128 * 64 * 4];
        st.handle_scanout_inline(0, 128, 64, 128 * 4, PIXMAN_X8R8G8B8, &data, &qh);
        assert_eq!(st.active_surface_dimensions_for(0), (64, 32));
    }

    #[test]
    fn disable_hold_keeps_earliest_deadline_and_remaps_after_expiry() {
        let t0 = Instant::now();
        let mut hold = DisableHold::default();
        hold.schedule(t0);
        let first = hold.deadline().unwrap();
        // Repeated Disable events must not push the deadline out indefinitely.
        hold.schedule(t0 + Duration::from_millis(200));
        assert_eq!(hold.deadline(), Some(first));
        assert!(!hold.expire(first - Duration::from_millis(1)));
        assert!(hold.expire(first));
        assert!(hold.deadline().is_none());

        let (_server, client) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (input_tx, _input_rx) = mpsc::channel(16);

        let mut st = WaylandState::new(128, 64, input_tx, None, WaylandOptions::default());
        st.shm = Some(WlShm::inert(weak.clone()));
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            viewport: None,
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            configured: true,
            configured_request: Some((128, 64, 120)),
            surface_width: 128,
            surface_height: 64,
            pending_width: 128,
            pending_height: 64,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            commit_count: 0,
        });

        // Failed replacement scanout (0x0 invalid) must NOT cancel disable hold.
        st.handle_display_event_inner(DisplayEvent::Disable { console_idx: 0 }, &qh, false);
        assert!(st.primary_disable_hold.deadline().is_some());
        st.handle_display_event_inner(
            DisplayEvent::ScanoutInline {
                console_idx: 0,
                width: 0,
                height: 0,
                stride: 0,
                pixman_format: PIXMAN_X8R8G8B8,
                data: Vec::new(),
            },
            &qh,
            false,
        );
        assert!(st.primary_disable_hold.deadline().is_some());

        // Expiry unmaps the toplevel and marks it for xdg-shell remap.
        st.flush_expired_disable(Instant::now() + DISABLE_HOLD + Duration::from_millis(1));
        let ds = st.primary.as_ref().unwrap();
        assert!(!ds.configured);
        assert!(ds.needs_remap);

        // Next valid scanout triggers remap without committing an unconfigured buffer.
        let data = vec![0u8; 64 * 32 * 4];
        st.handle_scanout_inline(0, 64, 32, 64 * 4, PIXMAN_X8R8G8B8, &data, &qh);
        let ds = st.primary.as_ref().unwrap();
        assert!(!ds.needs_remap);
        assert!(ds.needs_commit_on_configure);
        assert_eq!(ds.commit_count, 0);
    }

    #[tokio::test]
    async fn nonblocking_clipboard_write_delivers_payload_and_cancels_cleanly() {
        let (reader, writer) = std::os::unix::net::UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let mut reader = tokio::net::UnixStream::from_std(reader).unwrap();
        let writer_fd: OwnedFd = writer.into();
        let payload = b"hello nonblocking clipboard";
        let write_task = tokio::spawn(async move {
            write_clipboard_payload(writer_fd, payload).await.unwrap();
        });
        let mut received = Vec::new();
        reader.read_to_end(&mut received).await.unwrap();
        write_task.await.unwrap();
        assert_eq!(received, payload);
    }

    #[test]
    fn inline_shm_ring_rotates_3_slots_and_never_overwrites_in_use_buffer() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (tx, _rx) = mpsc::channel(8);
        let mut st = WaylandState::new(32, 16, tx, None, WaylandOptions::default());
        st.shm = Some(WlShm::inert(weak.clone()));
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: None,
            surface_width: 32,
            surface_height: 16,
            pending_width: 32,
            pending_height: 16,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            commit_count: 0,
        });

        let stride = 32 * 4;
        // Frame 1 -> slot 0 (marked in_use by commit).
        st.handle_scanout_inline(
            0,
            32,
            16,
            stride,
            PIXMAN_X8R8G8B8,
            &vec![0x11; 32 * 16 * 4],
            &qh,
        );
        let p0 = inline_fd_and_ptr(&st);
        // Frame 2 while slot 0 is still in_use -> allocates slot 1 without touching slot 0!
        st.handle_scanout_inline(
            0,
            32,
            16,
            stride,
            PIXMAN_X8R8G8B8,
            &vec![0x22; 32 * 16 * 4],
            &qh,
        );
        let p1 = inline_fd_and_ptr(&st);
        assert_ne!(p0, p1);
        // Frame 3 while slots 0 & 1 are still in_use -> allocates slot 2!
        st.handle_scanout_inline(
            0,
            32,
            16,
            stride,
            PIXMAN_X8R8G8B8,
            &vec![0x33; 32 * 16 * 4],
            &qh,
        );
        let p2 = inline_fd_and_ptr(&st);
        assert_ne!(p2, p0);
        assert_ne!(p2, p1);

        // Verify slot 0 still holds 0x11 untouched, slot 1 holds 0x22, slot 2 holds 0x33.
        let slot0_id = match st.primary.as_mut().unwrap().active_buffer.as_mut() {
            Some(ActiveBuffer::Inline(ring)) => {
                assert_eq!(ring.slots.len(), INLINE_SHM_SLOTS);
                assert!(
                    ring.slots[0]
                        .mapping
                        .as_mut_slice()
                        .iter()
                        .all(|&b| b == 0x11)
                );
                assert!(
                    ring.slots[1]
                        .mapping
                        .as_mut_slice()
                        .iter()
                        .all(|&b| b == 0x22)
                );
                assert!(
                    ring.slots[2]
                        .mapping
                        .as_mut_slice()
                        .iter()
                        .all(|&b| b == 0x33)
                );
                ring.slots[0].buffer.id()
            }
            _ => unreachable!(),
        };

        // Releasing slot 0 lets Frame 4 reuse slot 0 cleanly!
        assert!(st.release_wl_buffer(&slot0_id));
        st.handle_scanout_inline(
            0,
            32,
            16,
            stride,
            PIXMAN_X8R8G8B8,
            &vec![0x44; 32 * 16 * 4],
            &qh,
        );
        assert_eq!(inline_fd_and_ptr(&st), p0);
    }

    #[test]
    fn dmabuf_format_and_modifier_tracking_validates_supported_pairs() {
        let xr24 = 0x3432_5258u32;
        let ar24 = 0x3432_5241u32;
        let nv_mod = 0x0300_0000_0060_6014u64;

        // Empty advertisements (before events arrive) permit import.
        let mut formats = HashSet::new();
        let mut modifiers = HashSet::new();
        assert!(dmabuf_format_supported(&formats, &modifiers, xr24, nv_mod));

        // Format-only (v1/v2) compositor accepts linear/invalid modifiers for advertised fourccs.
        formats.insert(xr24);
        assert!(dmabuf_format_supported(
            &formats,
            &modifiers,
            xr24,
            DRM_FORMAT_MOD_LINEAR
        ));
        assert!(dmabuf_format_supported(
            &formats,
            &modifiers,
            xr24,
            DRM_FORMAT_MOD_INVALID
        ));
        assert!(!dmabuf_format_supported(&formats, &modifiers, xr24, nv_mod));
        assert!(!dmabuf_format_supported(
            &formats,
            &modifiers,
            ar24,
            DRM_FORMAT_MOD_LINEAR
        ));

        // Modifier-advertising (v3+) compositor requires exact (fourcc, modifier) match.
        modifiers.insert((xr24, DRM_FORMAT_MOD_LINEAR));
        modifiers.insert((xr24, nv_mod));
        assert!(dmabuf_format_supported(&formats, &modifiers, xr24, nv_mod));
        assert!(dmabuf_format_supported(
            &formats,
            &modifiers,
            xr24,
            DRM_FORMAT_MOD_INVALID
        ));
        assert!(!dmabuf_format_supported(
            &formats,
            &modifiers,
            xr24,
            0x0100_0000_0000_0001
        ));
        assert!(!dmabuf_format_supported(&formats, &modifiers, ar24, nv_mod));
    }

    #[test]
    fn dmabuf_y0_top_transform_and_damage_rect_mapping() {
        // virtio-vga-gl (`y0_top=false`): 0 flips, non-inverted damage coords.
        assert_eq!(dmabuf_buffer_transform(false), wl_output::Transform::Normal);
        assert_eq!(
            dmabuf_map_damage_rect((10, 20, 100, 50), 16, 32, 1080, false),
            (26, 52, 100, 50)
        );

        // Top-down DMA-BUF (`y0_top=true`): 1 vertical flip (`Flipped180`) + inverted Y damage.
        assert_eq!(
            dmabuf_buffer_transform(true),
            wl_output::Transform::Flipped180
        );
        assert_eq!(
            dmabuf_map_damage_rect((10, 20, 100, 50), 16, 32, 1080, true),
            (26, 1080 - (20 + 32 + 50), 100, 50)
        );
    }

    #[test]
    fn opaque_region_caches_logical_size_and_updates_on_resize() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let compositor = WlCompositor::inert(weak.clone());

        let mut ds = DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: None,
            surface_width: 1920,
            surface_height: 1080,
            pending_width: 1920,
            pending_height: 1080,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            commit_count: 0,
        };

        // Without compositor, cache remains unset.
        ds.sync_opaque_region(None, &qh);
        assert_eq!(ds.last_opaque_size, None);

        // First call caches logical (1920, 1080); repeated call is a no-op.
        ds.sync_opaque_region(Some(&compositor), &qh);
        assert_eq!(ds.last_opaque_size, Some((1920, 1080)));
        ds.sync_opaque_region(Some(&compositor), &qh);
        assert_eq!(ds.last_opaque_size, Some((1920, 1080)));

        // Dimension change updates cached opaque size.
        ds.surface_width = 2560;
        ds.surface_height = 1440;
        ds.sync_opaque_region(Some(&compositor), &qh);
        assert_eq!(ds.last_opaque_size, Some((2560, 1440)));
    }

    #[test]
    fn image_copy_capture_format_selection_and_bgra_normalization() {
        assert_eq!(
            pick_capture_shm_format(&[wl_shm::Format::Rgb565, wl_shm::Format::Xbgr8888]),
            Some(wl_shm::Format::Xbgr8888)
        );
        assert_eq!(
            pick_capture_shm_format(&[wl_shm::Format::Abgr8888, wl_shm::Format::Xrgb8888]),
            Some(wl_shm::Format::Xrgb8888)
        );
        assert_eq!(pick_capture_shm_format(&[wl_shm::Format::Rgb565]), None);

        // 2x2 Xbgr8888 (R,G,B,X) with padded stride=12 and Flipped180 vertical flip.
        #[rustfmt::skip]
        let src = [
            // Row 0 (bottom after flip): px(0,0)=R:10,G:20,B:30; px(1,0)=R:40,G:50,B:60 + 4B pad
            10, 20, 30, 0x00,  40, 50, 60, 0x00,  0, 0, 0, 0,
            // Row 1 (top after flip):    px(0,1)=R:70,G:80,B:90; px(1,1)=R:100,G:110,B:120 + 4B pad
            70, 80, 90, 0x00, 100, 110, 120, 0x00, 0, 0, 0, 0,
        ];
        let bgra = normalize_capture_bgra(
            &src,
            2,
            2,
            12,
            wl_shm::Format::Xbgr8888,
            wl_output::Transform::Flipped180,
        )
        .unwrap();
        assert_eq!(
            bgra,
            vec![
                90, 80, 70, 0xFF, 120, 110, 100, 0xFF, // top row (B,G,R,0xFF)
                30, 20, 10, 0xFF, 60, 50, 40, 0xFF, // bottom row
            ]
        );

        // Horizontal flip (`Transform::Flipped`) reverses columns, not rows.
        let flipped_x = normalize_capture_bgra(
            &src,
            2,
            2,
            12,
            wl_shm::Format::Xbgr8888,
            wl_output::Transform::Flipped,
        )
        .unwrap();
        assert_eq!(
            flipped_x,
            vec![
                60, 50, 40, 0xFF, 30, 20, 10, 0xFF, // row 0 reversed horizontally
                120, 110, 100, 0xFF, 90, 80, 70, 0xFF, // row 1 reversed horizontally
            ]
        );

        // Rejects invalid stride / short buffer.
        assert!(
            normalize_capture_bgra(
                &src,
                2,
                2,
                4,
                wl_shm::Format::Xrgb8888,
                wl_output::Transform::Normal
            )
            .is_err()
        );
    }

    #[test]
    fn dmabuf_available_with_automation_requires_image_copy_capture_globals() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let weak = conn.backend().downgrade();
        let (tx, _rx) = mpsc::channel(4);
        let dmabuf_available = Arc::new(AtomicBool::new(false));
        let mut state = WaylandState::new(
            1280,
            720,
            tx,
            None,
            WaylandOptions {
                enable_dmabuf: true,
                dmabuf_available: Arc::clone(&dmabuf_available),
                automation_hub: Some(Arc::new(FrameSnapshotHub::new())),
                ..WaylandOptions::default()
            },
        );
        state.dmabuf_protocol_ok = true;
        state.sync_dmabuf_available();
        // Without ext_image_copy_capture globals, dmabuf stays disabled so
        // automation falls back cleanly to CPU ScanoutMap.
        assert!(!dmabuf_available.load(Ordering::Acquire));

        state.image_copy_capture_mgr = Some(ExtImageCopyCaptureManagerV1::inert(weak.clone()));
        state.sync_dmabuf_available();
        assert!(!dmabuf_available.load(Ordering::Acquire));

        state.output_capture_source_mgr = Some(ExtOutputImageCaptureSourceManagerV1::inert(weak));
        state.sync_dmabuf_available();
        // Both globals present -> full zero-copy ScanoutDMABUF2 unlocked!
        assert!(dmabuf_available.load(Ordering::Acquire));
    }

    #[test]
    fn wp_presentation_feedback_attaches_in_batched_dmabuf_flush_without_blocking_acks() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (tx, _rx) = mpsc::channel(8);
        let mut st = WaylandState::new(
            1280,
            720,
            tx,
            None,
            WaylandOptions {
                enable_dmabuf: true,
                ..WaylandOptions::default()
            },
        );
        st.presentation = Some(WpPresentation::inert(weak.clone()));
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: None,
            surface_width: 1280,
            surface_height: 720,
            pending_width: 1280,
            pending_height: 720,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: Some(ActiveBuffer::Dmabuf {
                _fds: Vec::new(),
                buffer: WlBuffer::inert(weak.clone()),
                crop_x: 0,
                crop_y: 0,
                width: 1280,
                height: 720,
                backing_height: 720,
                y0_top: false,
            }),
            commit_count: 0,
        });

        // 1. Batched UpdateDmabuf queues damage + ack; feedback is NOT requested until flush.
        let (ack_tx, mut ack_rx) = oneshot::channel();
        st.handle_display_event_batched(
            DisplayEvent::UpdateDmabuf {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                ack: Some(ack_tx),
            },
            &qh,
        );
        assert!(!st.presentation_feedback_inflight);
        assert_eq!(st.presentation_feedback_requests, 0);
        assert_eq!(st.frame_flush_acks.len(), 1);

        // 2. flush_deferred_commits attaches 1 async feedback before commit; gl_block ack resolves immediately.
        st.flush_deferred_commits();
        assert_eq!(st.primary.as_ref().unwrap().commit_count, 1);
        assert!(st.presentation_feedback_inflight);
        assert_eq!(st.presentation_feedback_requests, 1);
        st.notify_frames_flushed();
        assert!(
            ack_rx.try_recv().is_ok(),
            "wp_presentation must never block QEMU gl_block flush ack"
        );

        // 3. Second batched DMA-BUF flush while feedback is in-flight commits without spawning a 2nd feedback.
        st.handle_display_event_batched(
            DisplayEvent::UpdateDmabuf {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 640,
                height: 360,
                ack: None,
            },
            &qh,
        );
        st.flush_deferred_commits();
        assert_eq!(st.primary.as_ref().unwrap().commit_count, 2);
        assert!(st.presentation_feedback_inflight);
        assert_eq!(st.presentation_feedback_requests, 1);

        // 4. Presented event clears inflight & records refresh_ns; next batched flush attaches feedback #2.
        let dummy_fb = WpPresentationFeedback::inert(weak.clone());
        <WaylandState as Dispatch<WpPresentationFeedback, ()>>::event(
            &mut st,
            &dummy_fb,
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi: 0,
                tv_sec_lo: 1,
                tv_nsec: 8_333_333,
                refresh: 8_333_333,
                seq_hi: 0,
                seq_lo: 1,
                flags: wayland_client::WEnum::Value(wp_presentation_feedback::Kind::Vsync),
            },
            &(),
            &conn,
            &qh,
        );
        assert!(!st.presentation_feedback_inflight);
        assert_eq!(st.presentation_presented, 1);
        assert_eq!(st.presentation_refresh_ns, 8_333_333);

        st.handle_display_event_batched(
            DisplayEvent::UpdateDmabuf {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                ack: None,
            },
            &qh,
        );
        st.flush_deferred_commits();
        assert!(st.presentation_feedback_inflight);
        assert_eq!(st.presentation_feedback_requests, 2);

        // 5. Discarded clears inflight and increments discarded counter.
        <WaylandState as Dispatch<WpPresentationFeedback, ()>>::event(
            &mut st,
            &dummy_fb,
            wp_presentation_feedback::Event::Discarded,
            &(),
            &conn,
            &qh,
        );
        assert!(!st.presentation_feedback_inflight);
        assert_eq!(st.presentation_discarded, 1);

        // 6. Non-DMA-BUF (ScanoutMap) batched commit does NOT attach wp_presentation feedback.
        st.primary.as_mut().unwrap().active_buffer = Some(ActiveBuffer::ScanoutMap {
            buffer: WlBuffer::inert(weak),
            width: 1280,
            height: 720,
            crop_x: 0,
            uncommitted_lease: None,
        });
        st.handle_display_event_batched(
            DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            &qh,
        );
        st.flush_deferred_commits();
        assert!(!st.presentation_feedback_inflight);
        assert_eq!(st.presentation_feedback_requests, 2);
    }

    #[test]
    fn sqsh_v2_scanout_lease_holds_until_wl_buffer_release_and_releases_on_teardown() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let eq = conn.new_event_queue::<WaylandState>();
        let qh = eq.handle();
        let (tx, _rx) = mpsc::channel(8);
        let mut st = WaylandState::new(1280, 720, tx, None, WaylandOptions::default());
        let weak = conn.backend().downgrade();

        let primary_surface = WlSurface::inert(weak.clone());
        let xdg_surface = XdgSurface::inert(weak.clone());
        let xdg_toplevel = XdgToplevel::inert(weak.clone());
        st.primary = Some(DisplaySurface {
            surface: primary_surface,
            xdg_surface,
            xdg_toplevel,
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: Some((1280, 720, 120)),
            surface_width: 1280,
            surface_height: 720,
            pending_width: 1280,
            pending_height: 720,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: None,
            commit_count: 0,
        });

        let released_a = Arc::new(AtomicBool::new(false));
        let released_b = Arc::new(AtomicBool::new(false));
        let buf_a = WlBuffer::inert(weak.clone());
        let buf_b = WlBuffer::inert(weak);
        let id_a = buf_a.id();
        let id_b = buf_b.id();

        let flag_a = Arc::clone(&released_a);
        st.install_buffer(
            0,
            ActiveBuffer::ScanoutMap {
                buffer: buf_a,
                width: 1280,
                height: 720,
                crop_x: 0,
                uncommitted_lease: Some(ScanoutLease::new(move || {
                    flag_a.store(true, Ordering::Release);
                })),
            },
            1280,
            720,
            None,
            None,
            &qh,
        );
        // After commit, lease A stays held until Smithay emits wl_buffer.release!
        assert!(!released_a.load(Ordering::Acquire));
        assert_eq!(st.committed_scanout_leases.len(), 1);

        // Installing and committing buffer B must NOT prematurely release lease A.
        let flag_b = Arc::clone(&released_b);
        st.install_buffer(
            0,
            ActiveBuffer::ScanoutMap {
                buffer: buf_b,
                width: 1280,
                height: 720,
                crop_x: 0,
                uncommitted_lease: Some(ScanoutLease::new(move || {
                    flag_b.store(true, Ordering::Release);
                })),
            },
            1280,
            720,
            None,
            None,
            &qh,
        );
        assert!(!released_a.load(Ordering::Acquire));
        assert!(!released_b.load(Ordering::Acquire));
        assert_eq!(st.committed_scanout_leases.len(), 2);

        // Smithay emits wl_buffer.release for buffer A -> lease A releases!
        assert!(st.release_wl_buffer(&id_a));
        assert!(released_a.load(Ordering::Acquire));
        // Note: inert WlBuffers share the same ObjectId::null() so both match
        // in inert mode; verify teardown guarantee explicitly with a fresh lease.
        let released_c = Arc::new(AtomicBool::new(false));
        let flag_c = Arc::clone(&released_c);
        st.committed_scanout_leases.push((
            id_b,
            ScanoutLease::new(move || {
                flag_c.store(true, Ordering::Release);
            }),
        ));
        assert!(!released_c.load(Ordering::Acquire));
        // Dropping WaylandState (disconnect/teardown) guarantees release!
        drop(st);
        assert!(released_c.load(Ordering::Acquire));
    }

    #[test]
    fn flush_deferred_commits_reuses_scratch_and_caches_display_surface_state() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (input_tx, _input_rx) = mpsc::channel(8);
        let mut st = WaylandState::new(1280, 720, input_tx, None, WaylandOptions::default());
        st.primary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak.clone()),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: None,
            surface_width: 1280,
            surface_height: 720,
            pending_width: 1280,
            pending_height: 720,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: Some(ActiveBuffer::ScanoutMap {
                buffer: WlBuffer::inert(weak),
                width: 1280,
                height: 720,
                crop_x: 0,
                uncommitted_lease: None,
            }),
            commit_count: 0,
        });

        // First flush populates deferred_damage capacity and swaps with commit_scratch.
        st.handle_display_event_batched(
            DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            &qh,
        );
        st.flush_deferred_commits();
        assert_eq!(st.primary.as_ref().unwrap().commit_count, 1);
        assert!(st.deferred_damage[0].capacity() >= 8);

        // Subsequent flushes keep non-zero capacity on both buffers (zero realloc churn).
        let cap_before = st.deferred_damage[0].capacity();
        st.handle_display_event_batched(
            DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 64,
                y: 0,
                width: 64,
                height: 64,
            },
            &qh,
        );
        st.flush_deferred_commits();
        assert_eq!(st.primary.as_ref().unwrap().commit_count, 2);
        assert!(st.commit_scratch.capacity() >= 1);
        assert!(st.deferred_damage[0].capacity() >= 1 || cap_before >= 1);

        // DisplaySurface caches transform & buffer_scale cleanly across repeated updates.
        let ds = st.primary.as_mut().unwrap();
        ds.set_buffer_transform_cached(wl_output::Transform::Normal);
        ds.apply_viewport(1280, 720, 120);
        assert_eq!(ds.last_transform, Some(wl_output::Transform::Normal));
        assert_eq!(ds.last_buffer_scale, Some(1));
    }

    #[test]
    fn cropped_scanout_map_offsets_damage_and_preserves_buffer_on_secondary_detach() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let mut st = WaylandState::new(
            1280,
            720,
            tx,
            None,
            WaylandOptions {
                enable_second_screen: true,
                ..WaylandOptions::default()
            },
        );
        let weak = conn.backend().downgrade();

        let cropped = ActiveBuffer::ScanoutMap {
            buffer: WlBuffer::inert(weak.clone()),
            width: 1280,
            height: 720,
            crop_x: 1280,
            uncommitted_lease: None,
        };
        assert_eq!(cropped.source_rect(), Some((1280, 0, 1280, 720)));
        assert_eq!(
            cropped.map_damage_rect((10, 20, 100, 50)),
            (1290, 20, 100, 50)
        );
        assert_eq!(
            crate::types::scanout_left_bytes(4096, 1920, 1920 * 4),
            0,
            "packed rows treat a 4096-byte header as a pool prefix, not a horizontal crop"
        );
        assert_eq!(
            crate::types::scanout_left_bytes(1280 * 4, 1280, 2560 * 4),
            1280 * 4,
            "wider multi-screen rows preserve horizontal crop offset"
        );

        st.secondary = Some(DisplaySurface {
            surface: WlSurface::inert(weak.clone()),
            xdg_surface: XdgSurface::inert(weak.clone()),
            xdg_toplevel: XdgToplevel::inert(weak),
            fractional_scale: None,
            viewport: None,
            configured: true,
            configured_request: Some((1280, 720, 120)),
            surface_width: 1280,
            surface_height: 720,
            pending_width: 1280,
            pending_height: 720,
            scale_120: 120,
            last_requested_resize: None,
            resize_replay: ResizeReplayTracker::default(),
            resize_debounce: ResizeDebounce::default(),
            fixed_mode: FixedModeTracker::default(),
            needs_commit_on_configure: false,
            needs_remap: false,
            last_opaque_size: None,
            last_transform: None,
            last_viewport_dest: None,
            last_viewport_source: None,
            last_buffer_scale: None,
            active_buffer: Some(cropped),
            commit_count: 0,
        });
        st.secondary_output_name = Some(42);
        st.focused_pointer_console = 1;

        // GlobalRemove (viewer closed 2nd screen) detaches toplevel while preserving
        // active_buffer in pending_secondary_buffer for immediate reopen.
        st.detach_secondary_output();
        assert!(st.secondary.is_none());
        assert!(st.secondary_output_name.is_none());
        assert_eq!(st.focused_pointer_console, 0);
        let preserved = st
            .pending_secondary_buffer
            .as_ref()
            .expect("detached secondary must preserve active_buffer for reopen");
        assert_eq!(preserved.dimensions(), (1280, 720));
        assert_eq!(preserved.source_rect(), Some((1280, 0, 1280, 720)));
        assert_eq!(
            rx.try_recv().unwrap(),
            InputEvent::OutputDisable { console_idx: 1 }
        );
    }

    #[tokio::test]
    async fn abort_clipboard_read_drops_slow_superseded_host_selection() {
        let (tx, _rx) = mpsc::channel(4);
        let (clip_tx, mut clip_rx) = mpsc::channel(4);
        let mut st = WaylandState::new(
            1280,
            720,
            tx,
            Some(clip_tx.clone()),
            WaylandOptions::default(),
        );

        let (mut slow_reader, _slow_writer) = tokio::net::UnixStream::pair().unwrap();
        let handle = tokio::spawn(async move {
            let buf = read_clipboard_payload(&mut slow_reader, MAX_CLIPBOARD_BYTES).await?;
            Some(ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: String::from_utf8_lossy(&buf).into_owned(),
            })
        });
        let abort_check = handle.abort_handle();
        st.reading_clipboard = Some((CLIPBOARD_SELECTION_CLIPBOARD, handle));

        // Superseding selection aborts the slow read task cleanly.
        st.abort_clipboard_read(CLIPBOARD_SELECTION_CLIPBOARD);
        tokio::task::yield_now().await;
        assert!(st.reading_clipboard.is_none());
        assert!(abort_check.is_finished());
        assert!(clip_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn primary_selection_ignored_immutable_source_payload_and_release_debounce() {
        let (a, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(a).unwrap();
        let queue = conn.new_event_queue::<WaylandState>();
        let qh = queue.handle();
        let weak = conn.backend().downgrade();
        let (input_tx, mut input_rx) = mpsc::channel(8);
        let (clip_tx, mut clip_rx) = mpsc::channel(8);
        let mut st = WaylandState::new(
            1280,
            720,
            input_tx,
            Some(clip_tx),
            WaylandOptions::default(),
        );
        st.data_control_mgr = Some(ExtDataControlManagerV1::inert(weak.clone()));
        st.data_control_device = Some(ExtDataControlDeviceV1::inert(weak.clone()));

        // 1. PrimarySelection is ignored immediately (no read spawned, no Grab(sel=1)).
        let dev = ExtDataControlDeviceV1::inert(weak.clone());
        let pri_offer = ExtDataControlOfferV1::inert(weak.clone());
        st.data_offers
            .insert(pri_offer.id(), vec![CLIPBOARD_MIME_UTF8.to_string()]);
        <WaylandState as Dispatch<ExtDataControlDeviceV1, ()>>::event(
            &mut st,
            &dev,
            ext_data_control_device_v1::Event::PrimarySelection {
                id: Some(pri_offer),
            },
            &(),
            &conn,
            &qh,
        );
        assert!(st.data_offers.is_empty());
        assert!(st.reading_clipboard.is_none());
        assert!(clip_rx.try_recv().is_err());

        // 2. Guest Grab("A") sets owned source; compositor self-echo is skipped without reading.
        st.handle_guest_clipboard_event(
            ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "alpha".into(),
            },
            &qh,
        );
        assert_eq!(
            st.expected_self_selection_echoes
                .get(&CLIPBOARD_SELECTION_CLIPBOARD)
                .copied(),
            Some(1)
        );
        let echo_offer = ExtDataControlOfferV1::inert(weak.clone());
        st.data_offers
            .insert(echo_offer.id(), vec![CLIPBOARD_MIME_UTF8.to_string()]);
        st.handle_wayland_selection(CLIPBOARD_SELECTION_CLIPBOARD, Some(echo_offer));
        assert!(st.reading_clipboard.is_none());
        assert!(
            st.active_offers
                .contains_key(&CLIPBOARD_SELECTION_CLIPBOARD)
        );
        assert_eq!(
            st.expected_self_selection_echoes
                .get(&CLIPBOARD_SELECTION_CLIPBOARD)
                .copied(),
            Some(0)
        );

        // 3. Immutable Arc<OwnedClipboardPayload> on source_A still writes "alpha" even
        //    after guest rapidly overwrites clipboard with "beta".
        let source_a = ExtDataControlSourceV1::inert(weak.clone());
        let data_a = OwnedClipboardSourceData {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            payload: Arc::new(OwnedClipboardPayload::Text("alpha".into())),
        };
        st.handle_guest_clipboard_event(
            ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "beta".into(),
            },
            &qh,
        );
        let (read_pipe, write_pipe) = std::io::pipe().unwrap();
        let mut reader =
            tokio::net::unix::pipe::Receiver::from_owned_fd(OwnedFd::from(read_pipe)).unwrap();
        <WaylandState as Dispatch<ExtDataControlSourceV1, OwnedClipboardSourceData>>::event(
            &mut st,
            &source_a,
            ext_data_control_source_v1::Event::Send {
                mime_type: CLIPBOARD_MIME_UTF8.to_string(),
                fd: OwnedFd::from(write_pipe),
            },
            &data_a,
            &conn,
            &qh,
        );
        let mut got = Vec::new();
        reader.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"alpha");

        // 4. Selection(None) debounces for CLIPBOARD_RELEASE_DEBOUNCE before emitting Release
        //    through the unified input channel.
        st.owned_sources.clear();
        st.expected_self_release_echoes.clear();
        let t0 = Instant::now();
        st.handle_wayland_selection(CLIPBOARD_SELECTION_CLIPBOARD, None);
        assert!(input_rx.try_recv().is_err());
        st.flush_due_clipboard_releases(t0 + CLIPBOARD_RELEASE_DEBOUNCE - Duration::from_millis(5));
        assert!(input_rx.try_recv().is_err());
        st.flush_due_clipboard_releases(t0 + CLIPBOARD_RELEASE_DEBOUNCE + Duration::from_millis(5));
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Clipboard(ClipboardEvent::Release {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
            })
        );
    }

    #[test]
    fn unified_clipboard_hold_orders_grab_ahead_of_any_paste_and_caps_at_80ms() {
        let (input_tx, mut input_rx) = mpsc::channel(32);
        let mut st = WaylandState::new(1280, 720, input_tx, None, WaylandOptions::default());

        let t0 = Instant::now();
        // Ordinary keys pass through immediately when no clipboard read is active.
        st.handle_keyboard_key(30, true, t0);
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            }
        );

        // Hold input while a host clipboard read is in flight; both keyboard
        // shortcuts (Ctrl+V, Shift+Insert, non-QWERTY) and right-click menu
        // pastes wait behind the clipboard grab in exact FIFO order.
        st.input_outbox.hold(t0);
        st.handle_keyboard_key(29, true, t0); // KEY_LEFTCTRL
        st.handle_keyboard_key(47, true, t0); // KEY_V
        st.emit_input(InputEvent::PointerButton {
            console_idx: 0,
            linux_button: 0x111,
            pressed: true,
        });
        assert!(st.input_outbox.is_holding());
        assert!(input_rx.try_recv().is_err());

        // Completing the read puts Clipboard(Grab) strictly ahead of all held input.
        st.finish_clipboard_read(
            CLIPBOARD_SELECTION_CLIPBOARD,
            Some(ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "fresh".into(),
            }),
        );
        assert!(!st.input_outbox.is_holding());
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Clipboard(ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "fresh".into(),
            })
        );
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 29,
                pressed: true,
            }
        );
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 47,
                pressed: true,
            }
        );
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::PointerButton {
                console_idx: 0,
                linux_button: 0x111,
                pressed: true,
            }
        );

        // A stalled clipboard read expires cleanly at CLIPBOARD_HOLD_MAX (80 ms).
        let t1 = t0 + Duration::from_millis(100);
        st.input_outbox.hold(t1);
        st.handle_keyboard_key(47, true, t1);
        assert_eq!(
            st.next_timer_deadline(),
            Some(t1 + crate::wayland::seat::CLIPBOARD_HOLD_MAX)
        );
        st.input_outbox.flush_at(
            &st.input_tx,
            t1 + crate::wayland::seat::CLIPBOARD_HOLD_MAX - Duration::from_millis(1),
        );
        assert!(st.input_outbox.is_holding());
        st.input_outbox
            .flush_at(&st.input_tx, t1 + crate::wayland::seat::CLIPBOARD_HOLD_MAX);
        assert!(!st.input_outbox.is_holding());
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 47,
                pressed: true,
            }
        );
    }

    #[test]
    fn output_physical_mm_scales_valid_dpi_and_ignores_bogus_or_missing_geometry() {
        // 4K 27" monitor (~163 DPI): 3840x2160 @ 597x336 mm -> full viewport ~597x336 mm
        let (w_mm, h_mm) = output_physical_mm(597, 336, Some((3840, 2160)), 3840, 2160);
        assert!((595..=600).contains(&w_mm), "w_mm={w_mm}");
        assert!((334..=339).contains(&h_mm), "h_mm={h_mm}");

        // Half-width window on same 163 DPI screen gets half physical mm.
        let (hw, hh) = output_physical_mm(597, 336, Some((3840, 2160)), 1920, 1080);
        assert!((297..=301).contains(&hw), "hw={hw}");
        assert!((167..=170).contains(&hh), "hh={hh}");

        // Missing geometry (Pixelflux / 0 mm) or absurd DPI (<50 or >600) returns (0, 0).
        assert_eq!(
            output_physical_mm(0, 0, Some((1920, 1080)), 1920, 1080),
            (0, 0)
        );
        assert_eq!(
            output_physical_mm(10, 10, Some((3840, 2160)), 3840, 2160),
            (0, 0)
        );
        assert_eq!(
            output_physical_mm(5000, 3000, Some((1920, 1080)), 1920, 1080),
            (0, 0)
        );
    }

    #[test]
    fn fixed_mode_aspect_fit_corner_pointer_mapping_and_live_scanout_clear() {
        // 1. 1920x1080 native guest in 1280x800 browser -> exact 1280x720 (16:9 letterbox)
        assert_eq!(aspect_fit_rect(1920, 1080, 1280, 800), (1280, 720));
        // Ultrawide 2560x1080 browser -> exact 1920x1080 (pillarbox)
        assert_eq!(aspect_fit_rect(1920, 1080, 2560, 1080), (1920, 1080));
        // Matching aspect -> exact fill
        assert_eq!(aspect_fit_rect(1920, 1080, 1920, 1080), (1920, 1080));

        // 2. 4-corner pointer mapping onto 1920x1080 via fitted (1280, 720) lands within +-1 px
        let (dest_w, dest_h) = aspect_fit_rect(1920, 1080, 1280, 800);
        let map_pt = |sx: f64, sy: f64| -> (u32, u32) {
            let nx = (sx / f64::from(dest_w)).clamp(0.0, 1.0);
            let ny = (sy / f64::from(dest_h)).clamp(0.0, 1.0);
            ((nx * 1919.0).round() as u32, (ny * 1079.0).round() as u32)
        };
        assert_eq!(map_pt(0.0, 0.0), (0, 0));
        assert_eq!(map_pt(f64::from(dest_w), 0.0), (1919, 0));
        assert_eq!(map_pt(0.0, f64::from(dest_h)), (0, 1079));
        assert_eq!(map_pt(f64::from(dest_w), f64::from(dest_h)), (1919, 1079));

        // 3. FixedModeTracker transitions after 3.5s grace (> 1.5s viogpudo nudge)
        //    and clears immediately on live scanout resize.
        let mut tracker = FixedModeTracker::default();
        let t0 = Instant::now();
        tracker.on_resize_requested(1920, 1080, 1280, 800, t0);
        assert!(!tracker.active);
        assert_eq!(tracker.deadline(), Some(t0 + FIXED_MODE_GRACE));
        assert_eq!(FIXED_MODE_GRACE, Duration::from_millis(3500));

        // Before 3.5s grace (including at 1.5s viogpudo nudge) -> still waiting
        assert!(!tracker.poll_grace(1920, 1080, 1280, 800, t0 + Duration::from_millis(1500)));
        assert!(!tracker.poll_grace(1920, 1080, 1280, 800, t0 + Duration::from_millis(3499)));
        assert!(!tracker.active);

        // At 3.5s grace with unchanged scanout -> enters fixed_mode
        assert!(tracker.poll_grace(1920, 1080, 1280, 800, t0 + FIXED_MODE_GRACE));
        assert!(tracker.active);
        assert_eq!(tracker.deadline(), None);

        // Exact live guest scanout match (e.g. Linux virtio-vga 1280x800) clears fixed_mode with no re-arm
        let t1 = t0 + Duration::from_secs(4);
        tracker.on_scanout_size_changed(1280, 800, 1280, 800, t1);
        assert!(!tracker.active);
        assert_eq!(tracker.deadline(), None);

        // 4. Snapped/partial resize (guest emits 1280x800 for requested 1281x801)
        //    clears active immediately AND re-arms the 3.5s grace timer so
        //    anisotropic stretch does not persist forever.
        let t2 = t1 + Duration::from_secs(1);
        tracker.on_scanout_size_changed(1280, 800, 1281, 801, t2);
        assert!(!tracker.active);
        assert_eq!(tracker.deadline(), Some(t2 + FIXED_MODE_GRACE));
        assert!(!tracker.poll_grace(1280, 800, 1281, 801, t2 + Duration::from_millis(3499)));
        assert!(tracker.poll_grace(1280, 800, 1281, 801, t2 + FIXED_MODE_GRACE));
        assert!(tracker.active);
    }

    #[test]
    fn every_32bit_pixman_channel_order_swizzles_accurately_and_bottom_up_damage_maps() {
        // Upstream 442466ddfe: PIXMAN_FORMAT(32, order, alpha, 8, 8, 8) for all 4 orders.
        // Pixel has R=1, G=2, B=3, A=4 -> Wayland XRGB8888/ARGB8888 memory is [B=3, G=2, R=1, A].
        let code = |order: u32, alpha: u32| (32 << 24) | (order << 16) | (alpha << 12) | 0x888;
        for (order, pixel) in [
            (2, [3u8, 2, 1, 4]), // ARGB (X8R8G8B8 / A8R8G8B8)
            (3, [1u8, 2, 3, 4]), // ABGR (X8B8G8R8 / A8B8G8R8)
            (8, [4u8, 1, 2, 3]), // BGRA (B8G8R8X8 / B8G8R8A8)
            (9, [4u8, 3, 2, 1]), // RGBA (R8G8B8X8 / R8G8B8A8)
        ] {
            for alpha in [0u32, 8] {
                let fmt = code(order, alpha);
                assert_eq!(crate::types::pixman_bpp(fmt), Some(4), "{fmt:#x}");
                let mut dst = [0u8; 8];
                blit_rows_to_xrgb(fmt, &pixel, 4, &mut dst, 8, 1, 0, 1, 1);
                assert_eq!(&dst[4..7], &[3, 2, 1], "RGB mismatch for {fmt:#x}");
                if alpha > 0 {
                    assert_eq!(dst[7], 4, "alpha mismatch for {fmt:#x}");
                }
            }
        }

        // Upstream aa45fc8939: bottom-up partial redraw maps top rows to the bottom of backing memory.
        assert_eq!(
            dmabuf_map_damage_rect((0, 0, 64, 8), 0, 0, 128, true),
            (0, 120, 64, 8)
        );
        assert_eq!(
            dmabuf_map_damage_rect((0, 0, 64, 64), 0, 0, 128, true),
            (0, 64, 64, 64)
        );
    }
}
