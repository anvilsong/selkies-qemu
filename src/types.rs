//! Shared event and media types connecting the QEMU D-Bus backend, the
//! Wayland Smithay frontend (`src/wayland/*`), and the supervisor layer.

use std::os::fd::OwnedFd;
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};

/// Pixman format codes emitted by QEMU `org.qemu.Display1.Listener` (`Scanout`
/// and `ScanoutMap`). On little-endian hosts, `PIXMAN_X8R8G8B8` and
/// `PIXMAN_A8R8G8B8` match Wayland `wl_shm::Format::Xrgb8888` / `Argb8888`
/// byte-for-byte with zero pixel swizzling.
pub const PIXMAN_X8R8G8B8: u32 = 0x2002_0888;
pub const PIXMAN_A8R8G8B8: u32 = 0x2002_8888;
pub const PIXMAN_B8G8R8X8: u32 = 0x2003_0888;
pub const PIXMAN_B8G8R8A8: u32 = 0x2003_8888;
pub const PIXMAN_R8G8B8X8: u32 = 0x2005_0888;
pub const PIXMAN_R8G8B8A8: u32 = 0x2005_8888;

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardEvent {
    /// Peer claims clipboard ownership with UTF-8 text payload.
    Grab { selection: u32, text: String },
    /// Peer claims clipboard ownership with a bounded PNG payload.
    GrabPng { selection: u32, png: Vec<u8> },
    /// Peer releases clipboard ownership.
    Release { selection: u32 },
}

/// Bidirectional clipboard channel pair handed to the Wayland client when
/// `QEMU_DBUS_CLIPBOARD=1` is active.
pub struct ClipboardEndpoints {
    /// Outgoing clipboard updates from Wayland -> QEMU D-Bus guest.
    pub to_guest: mpsc::Sender<ClipboardEvent>,
    /// Incoming clipboard updates from QEMU D-Bus guest -> Wayland.
    pub from_guest: mpsc::Receiver<ClipboardEvent>,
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
    /// Absolute pointer position within the Wayland surface for `console_idx`.
    PointerMotionAbs {
        console_idx: u32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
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
    /// Wayland surface resize (`xdg_toplevel::configure`) forwarded to QEMU
    /// `Console.SetUIInfo` on `console_idx`.
    /// `scale_120` is fractional scale in 1/120th units (`120` = 1.0x).
    Resize {
        console_idx: u32,
        width: u32,
        height: u32,
        scale_120: u32,
    },
    /// Secondary Wayland output removed (`wl_registry::global_remove` or secondary
    /// `xdg_toplevel::close`) — unplugs `Console_{console_idx}` via zero-sized `SetUIInfo`.
    OutputDisable { console_idx: u32 },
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
        PIXMAN_X8R8G8B8 | PIXMAN_A8R8G8B8 | PIXMAN_B8G8R8X8 | PIXMAN_B8G8R8A8 | PIXMAN_R8G8B8X8
        | PIXMAN_R8G8B8A8 => Some(4),
        _ => None,
    }
}
