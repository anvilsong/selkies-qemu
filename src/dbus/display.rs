//! QEMU D-Bus display (`-display dbus`) capture & input driver.
//!
//! Implements:
//! - `org.qemu.Display1.Console` (`RegisterListener`, `SetUIInfo`)
//! - `org.qemu.Display1.Keyboard` (`Press`, `Release` with burst-credit 2 ms HID pacing + `ReleaseAll` + `ReleaseMeta`)
//! - `org.qemu.Display1.Mouse` (`SetAbsPosition`, `Press`, `Release`, wheel press-only)
//! - `org.qemu.Display1.Listener` (`Scanout`, `Update`, `Disable`, `MouseSet`, `CursorDefine`, `ScanoutDMABUF`, `UpdateDMABUF`)
//! - `org.qemu.Display1.Listener.Unix.Map` (`ScanoutMap` zero-copy `memfd` validation + sync `METHOD_RETURN`/`ERROR` fallback, `UpdateMap`)
//! - `org.qemu.Display1.Listener.Unix.ScanoutDMABUF2` (`ScanoutDMABUF2` zero-copy DMA-BUF)

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::automation::{DisplayAutomationTap, FrameSnapshotHub};
use crate::checkpoints::CheckpointManager;
use crate::config::{Config, QemuAudioMode, RefreshPumpMode};
use crate::dbus::audio::{
    MicRingBuffer, PcmDropOldestQueue, try_register_dbus_audio, try_register_dbus_audio_in,
};
use crate::dbus::chardev::{
    DBUS_CHARDEV_IFACE, attach_usbredir_chardevs_into, discover_managed_chardevs,
    infer_usbredir_device, is_usbredir_chardev, register_chardev_stream,
    select_serial_console_chardev,
};
use crate::dbus::clipboard::DBusClipboard;
use crate::dbus::serial::{BreakSender, SerialConsoleManager};
use crate::dbus::vdagent::{
    CAPS_REANNOUNCE_INTERVAL, DBUS_SPICE_VDAGENT_NAME, VdAgentClipboardChannels,
    VdAgentClipboardState, VdAgentMonitorConfig, VdAgentSessionConfig,
    run_vdagent_session_reusable,
};
use crate::dbus::wire::{
    DBUS_FLAG_NO_REPLY_EXPECTED, DBUS_TYPE_ERROR, DBUS_TYPE_METHOD_CALL, DBUS_TYPE_METHOD_RETURN,
    DBusConn, DBusMessage, DBusVal, DBusWriter, align, encode_get_all_interfaces_reply,
    encode_variant_string_array, parse_dbus_string, unix_socketpair_handover,
};
use crate::gamepad::{RelativeMouseHandle, spawn_gamepad_bridges, spawn_relative_mouse_bridge};
use crate::keymap::{
    QEMU_BTN_WHEEL_DOWN, QEMU_BTN_WHEEL_LEFT, QEMU_BTN_WHEEL_RIGHT, QEMU_BTN_WHEEL_UP,
    QEMU_KEY_META_LEFT, QEMU_KEY_META_RIGHT, evdev_to_qemu_key_number, linux_button_to_qemu,
};
use crate::qmp::{
    DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP, QmpClient, RefreshPumpGate, SharedQmp,
    run_audio_safe_pump,
};
use crate::types::{
    ClipboardEvent, ClipboardSyncGate, DisplayEvent, DisplaySender, InputEvent, MAX_CONSOLES,
    TouchKind, ViewerCountFn, is_native_xrgb_pixman,
};
use crate::usbredir::{
    UsbRedirInput, UsbRedirMouseHandle, UsbRedirRuntime, parse_socket_specs,
    spawn_gamepad_and_rumble_feeders_from_config, spawn_webcam_feeder_from_config,
};

pub const DBUS_VM_OBJ: &str = "/org/qemu/Display1/VM";
pub const DBUS_VM_IFACE: &str = "org.qemu.Display1.VM";
pub const DBUS_CONSOLE_OBJ: &str = "/org/qemu/Display1/Console_0";
pub const DBUS_CONSOLE_1_OBJ: &str = "/org/qemu/Display1/Console_1";
pub const DBUS_CONSOLE_IFACE: &str = "org.qemu.Display1.Console";
/// QEMU 11.2+ extended console UI info interface supporting `refresh_rate` (`Apply(a{sv})`).
pub const DBUS_UI_INFO_IFACE: &str = "org.qemu.Display1.UIInfo";
pub const DBUS_KEYBOARD_IFACE: &str = "org.qemu.Display1.Keyboard";
pub const DBUS_MOUSE_IFACE: &str = "org.qemu.Display1.Mouse";
pub const DBUS_MULTITOUCH_IFACE: &str = "org.qemu.Display1.MultiTouch";
pub const DBUS_LISTENER_IFACE: &str = "org.qemu.Display1.Listener";
pub const DBUS_LISTENER_UNIX_MAP_IFACE: &str = "org.qemu.Display1.Listener.Unix.Map";
pub const DBUS_LISTENER_DMABUF2_IFACE: &str = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2";
pub const DBUS_PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";
pub const DBUS_TYPE_SIGNAL: u8 = 4;
pub const DMABUF_UPDATE_ACK_TIMEOUT: Duration = Duration::from_millis(100);

/// Delay before emitting the single Windows `viogpudo` follow-up `SetUIInfo`
/// nudge (`width_mm + 1`) after the last resize in a burst (`selkies#57`).
pub const RESIZE_NUDGE_DELAY: Duration = Duration::from_millis(1500);

/// Computes the perturbed `width_mm` for the delayed `viogpudo` resize nudge so
/// QEMU's `dpy_set_ui_info` never deduplicates it as identical to the initial call.
pub const fn nudge_width_mm(width_mm: u16) -> u16 {
    if width_mm == 0 {
        1
    } else if width_mm == u16::MAX {
        u16::MAX - 1
    } else {
        width_mm + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingResizeNudge {
    deadline: tokio::time::Instant,
    width_mm: u16,
    height_mm: u16,
    phys_w: u32,
    phys_h: u32,
    refresh_mhz: u32,
    has_ui_info: bool,
}

/// Converts a logical Wayland viewport and fractional scale into the physical
/// guest mode and EDID physical dimensions used by `Console.SetUIInfo`.
pub fn compute_ui_info_geometry(
    logical_w: u32,
    logical_h: u32,
    scale_120: u32,
) -> (u32, u32, u16, u16) {
    let scale_120 = if scale_120 == 0 {
        120
    } else {
        scale_120.clamp(120, 480)
    };
    let rounded_w = (u64::from(logical_w) * u64::from(scale_120) + 60) / 120;
    let rounded_h = (u64::from(logical_h) * u64::from(scale_120) + 60) / 120;
    let phys_w = ((rounded_w + 4) / 8 * 8).clamp(64, 16384) as u32;
    let phys_h = ((rounded_h + 1) & !1).clamp(64, 16384) as u32;
    let dpi = ((96 * scale_120 + 60) / 120).max(96);
    let width_mm = ((f64::from(phys_w) * 25.4 / f64::from(dpi)).round() as u32).clamp(10, 4095);
    let height_mm = ((f64::from(phys_h) * 25.4 / f64::from(dpi)).round() as u32).clamp(10, 4095);
    (phys_w, phys_h, width_mm as u16, height_mm as u16)
}

/// Encodes the D-Bus `a{sv}` body for QEMU 11.2+ `org.qemu.Display1.UIInfo.Apply(a{sv})`.
pub fn encode_ui_info_apply_body(
    width_mm: u16,
    height_mm: u16,
    xoff: i32,
    yoff: i32,
    width: u32,
    height: u32,
    refresh_mhz: u32,
) -> Vec<u8> {
    let mut entries = Vec::with_capacity(192);
    let pairs: [(&str, &str, DBusVal<'_>); 7] = [
        ("width_mm", "q", DBusVal::Uint16(width_mm)),
        ("height_mm", "q", DBusVal::Uint16(height_mm)),
        ("xoff", "i", DBusVal::Int32(xoff)),
        ("yoff", "i", DBusVal::Int32(yoff)),
        ("width", "u", DBusVal::Uint32(width)),
        ("height", "u", DBusVal::Uint32(height)),
        ("refresh_rate", "u", DBusVal::Uint32(refresh_mhz)),
    ];
    for (idx, (key, sig, val)) in pairs.iter().enumerate() {
        if idx > 0 {
            let rem = entries.len() % 8;
            if rem != 0 {
                entries.resize(entries.len() + (8 - rem), 0);
            }
        }
        // Dict entry `{sv}` starts on an 8-byte boundary (offset 8 + entries.len()).
        crate::dbus::wire::enc_basic(&mut entries, &DBusVal::Str(key), 8);
        entries.push(sig.len() as u8);
        entries.extend_from_slice(sig.as_bytes());
        entries.push(0);
        crate::dbus::wire::enc_basic(&mut entries, val, 8);
    }
    let mut out = vec![0u8; 8 + entries.len()];
    out[0..4].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    out[8..].copy_from_slice(&entries);
    out
}

/// Sends a console screen description to QEMU: uses `org.qemu.Display1.UIInfo.Apply`
/// when QEMU 11.2+ exports it and `refresh_mhz > 0`, otherwise falls back cleanly
/// to `org.qemu.Display1.Console.SetUIInfo`.
#[allow(clippy::too_many_arguments)]
async fn send_console_ui_info(
    c: &mut DBusWriter,
    console_idx: u32,
    has_ui_info: bool,
    width_mm: u16,
    height_mm: u16,
    xoff: i32,
    width: u32,
    height: u32,
    refresh_mhz: u32,
) {
    let obj = dbus_console_path(console_idx);
    if has_ui_info && refresh_mhz > 0 {
        let body =
            encode_ui_info_apply_body(width_mm, height_mm, xoff, 0, width, height, refresh_mhz);
        let _ = c
            .call_no_reply_raw(&obj, DBUS_UI_INFO_IFACE, "Apply", "a{sv}", &body)
            .await;
        return;
    }
    let _ = c
        .call_no_reply(
            &obj,
            DBUS_CONSOLE_IFACE,
            "SetUIInfo",
            "qqiiuu",
            &[
                DBusVal::Uint16(width_mm),
                DBusVal::Uint16(height_mm),
                DBusVal::Int32(xoff),
                DBusVal::Int32(0),
                DBusVal::Uint32(width),
                DBusVal::Uint32(height),
            ],
        )
        .await;
}

/// Probes whether QEMU exports `org.qemu.Display1.UIInfo` (QEMU 11.2+) on
/// `/org/qemu/Display1/Console_{console_idx}` via `Introspectable.Introspect`.
/// Fails closed to `false` on QEMU <= 11.1, error, or timeout.
pub async fn probe_console_ui_info(
    client: &mut DBusConn,
    console_idx: u32,
    probe_timeout: Duration,
) -> bool {
    let obj = dbus_console_path(console_idx);
    let Ok(Ok(serial)) = timeout(
        probe_timeout,
        client.call(
            &obj,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            "",
            &[],
            None,
        ),
    )
    .await
    else {
        return false;
    };
    let deadline = Instant::now() + probe_timeout;
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        let Ok(Ok(msg)) = timeout(rem, client.read_message()).await else {
            return false;
        };
        if msg.reply_serial != serial {
            continue;
        }
        if msg.msg_type != DBUS_TYPE_METHOD_RETURN || msg.body.len() < 4 {
            return false;
        }
        let xml_len = u32::from_le_bytes(msg.body[0..4].try_into().unwrap()) as usize;
        if let Some(xml_bytes) = msg.body.get(4..4 + xml_len)
            && let Ok(xml) = std::str::from_utf8(xml_bytes)
        {
            return xml.contains(DBUS_UI_INFO_IFACE);
        }
        return false;
    }
}

/// Returns the QEMU D-Bus object path for `console_idx` (`0` -> `Console_0`,
/// `1` -> `Console_1`, etc.).
pub fn dbus_console_path(console_idx: u32) -> Cow<'static, str> {
    match console_idx {
        0 => Cow::Borrowed(DBUS_CONSOLE_OBJ),
        1 => Cow::Borrowed(DBUS_CONSOLE_1_OBJ),
        n => Cow::Owned(format!("/org/qemu/Display1/Console_{n}")),
    }
}

/// Parses a D-Bus `org.freedesktop.DBus.Properties.PropertiesChanged` signal
/// (`sa{sv}as`) on `/org/qemu/Display1/Console_*` for `org.qemu.Display1.Mouse`
/// and returns the new `IsAbsolute` boolean value if present.
pub fn parse_mouse_is_absolute_changed(msg: &DBusMessage) -> Option<bool> {
    if msg.msg_type != DBUS_TYPE_SIGNAL
        || msg.iface != DBUS_PROPERTIES_IFACE
        || msg.member != "PropertiesChanged"
        || !msg.path.starts_with("/org/qemu/Display1/Console_")
    {
        return None;
    }
    let body = &msg.body;
    let (iface, mut off) = parse_dbus_string(body, 0)?;
    if iface != DBUS_MOUSE_IFACE {
        return None;
    }
    off = align(off, 4);
    if off.checked_add(4)? > body.len() {
        return None;
    }
    let arr_len = u32::from_le_bytes(body[off..off + 4].try_into().ok()?) as usize;
    off += 4;
    off = align(off, 8);
    let end = off.checked_add(arr_len)?;
    if end > body.len() {
        return None;
    }
    while off < end {
        off = align(off, 8);
        if off >= end {
            break;
        }
        let (key, next) = parse_dbus_string(body, off)?;
        off = next;
        let sig_len = *body.get(off)? as usize;
        let sig_start = off.checked_add(1)?;
        let sig_end = sig_start.checked_add(sig_len)?;
        if sig_end >= end || body[sig_end] != 0 {
            return None;
        }
        let sig = &body[sig_start..sig_end];
        let mut val_off = sig_end + 1;
        if key == "IsAbsolute" && sig == b"b" {
            val_off = align(val_off, 4);
            if val_off.checked_add(4)? > end {
                return None;
            }
            let val = u32::from_le_bytes(body[val_off..val_off + 4].try_into().ok()?);
            return Some(val != 0);
        }
        off = match sig {
            b"y" => val_off.checked_add(1)?,
            b"n" | b"q" => align(val_off, 2).checked_add(2)?,
            b"b" | b"i" | b"u" | b"h" => align(val_off, 4).checked_add(4)?,
            b"x" | b"t" | b"d" => align(val_off, 8).checked_add(8)?,
            b"s" | b"o" => parse_dbus_string(body, val_off)?.1,
            b"g" => {
                let g_len = *body.get(val_off)? as usize;
                val_off.checked_add(1)?.checked_add(g_len)?.checked_add(1)?
            }
            _ => return None,
        };
        if off > end {
            return None;
        }
    }
    None
}

/// Decodes a little-endian D-Bus variant (`v`) containing a boolean (`b`) as
/// returned by `org.freedesktop.DBus.Properties.Get(..., "IsAbsolute")`.
pub fn parse_dbus_variant_bool(body: &[u8]) -> Option<bool> {
    if body.len() < 8 || body[0] != 1 || body[1] != b'b' || body[2] != 0 {
        return None;
    }
    let val = u32::from_le_bytes(body[4..8].try_into().ok()?);
    Some(val != 0)
}

/// Decodes a little-endian D-Bus variant (`v`) containing an `i32` (`i`) or
/// `u32` (`u`) as returned by `org.freedesktop.DBus.Properties.Get(..., "MaxSlots")`.
pub fn parse_dbus_variant_i32(body: &[u8]) -> Option<i32> {
    if body.len() < 8 || body[0] != 1 || body[2] != 0 {
        return None;
    }
    match body[1] {
        b'i' => Some(i32::from_le_bytes(body[4..8].try_into().ok()?)),
        b'u' => i32::try_from(u32::from_le_bytes(body[4..8].try_into().ok()?)).ok(),
        _ => None,
    }
}

/// Optional bidirectional clipboard channels owned by the D-Bus side of the bridge.
pub struct DbusClipboardChannels {
    pub from_wayland: mpsc::Receiver<ClipboardEvent>,
    pub to_wayland: mpsc::Sender<ClipboardEvent>,
    pub sync_gate: Option<Arc<ClipboardSyncGate>>,
}

/// Sustained minimum spacing between HID keyboard events to avoid overflowing
/// QEMU's 16-entry USB HID keyboard queue (`hw/input/hid.c` `QUEUE_LENGTH`).
pub const HID_KEY_GAP: Duration = Duration::from_millis(2);

/// Keyboard events that may be sent back-to-back with ZERO artificial delay
/// before [`HID_KEY_GAP`] pacing engages. Single taps, press+release pairs,
/// and 2-4 key chords (e.g. WASD diagonals, Ctrl+Shift+Esc) are never delayed,
/// while a sustained flood is still paced at one event per `HID_KEY_GAP`.
/// Even if every burst event expands to a 2-entry `E0`-prefixed scancode,
/// a full burst occupies at most 8 of QEMU's 16 HID queue slots.
pub const HID_KEY_BURST: u32 = 4;

/// Keyboard event pacing policy for `org.qemu.Display1.Keyboard` delivery.
///
/// - [`InputPacing::UsbHid`]: applies [`HidKeyPacer`] (burst-credit 2 ms gap)
///   to avoid overflowing QEMU's 16-entry emulated USB HID keyboard queue
///   (`hw/input/hid.c` `QUEUE_LENGTH`).
/// - [`InputPacing::Virtio`]: bypasses `HidKeyPacer` so native QEMU
///   `virtio-keyboard-pci` fires synchronously with `<0.1 ms` MSI-X latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputPacing {
    #[default]
    UsbHid,
    Virtio,
}

impl InputPacing {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "usbhid" | "usb-hid" | "hid" | "auto" => Ok(Self::UsbHid),
            "virtio" | "none" | "off" | "0" | "false" => Ok(Self::Virtio),
            other => Err(format!(
                "invalid QEMU_INPUT_PACING={other:?} (expected usbhid or virtio/none)"
            )),
        }
    }
}

/// Burst-credit (GCRA / leaky-bucket) keyboard pacer.
///
/// Holds up to `burst` credits that refill continuously at one credit per
/// `gap`. Each key event consumes one credit; when none are left the event
/// waits only until the next credit accrues. Long-run throughput is therefore
/// bounded by exactly `1 / gap` (identical to the previous fixed spacing),
/// but short bursts incur zero added latency.
#[derive(Debug, Clone)]
pub(crate) struct HidKeyPacer {
    gap: Duration,
    burst: u32,
    /// Theoretical arrival time of the next event when the bucket is empty.
    tat: Option<Instant>,
}

impl HidKeyPacer {
    pub(crate) fn new(gap: Duration, burst: u32) -> Self {
        Self {
            gap,
            burst: burst.max(1),
            tat: None,
        }
    }

    /// Books one key event arriving at `now` and returns how long the caller
    /// must wait before sending it (`Duration::ZERO` while credit remains).
    pub(crate) fn reserve(&mut self, now: Instant) -> Duration {
        if self.gap.is_zero() {
            return Duration::ZERO;
        }
        let tolerance = self.gap.saturating_mul(self.burst - 1);
        let tat = match self.tat {
            Some(t) if t > now => t,
            _ => now,
        };
        let wait = tat.saturating_duration_since(now).saturating_sub(tolerance);
        self.tat = Some(tat + self.gap);
        wait
    }
}

/// Per-console input and geometry state tracked by [`DBusInputState`] for
/// dynamic N-console routing (`Console_0`, `Console_1`, ..., `Console_N`).
#[derive(Debug, Clone)]
pub struct ConsoleState {
    pub last_abs: (u32, u32),
    /// Whether `last_abs` has been anchored by at least one absolute pointer
    /// sample (used to derive relative deltas for relative-only guests when a
    /// compositor does not attach `zwp_relative_pointer_v1` deltas).
    has_abs_anchor: bool,
    /// Last `(gx, gy)` sent via D-Bus `Mouse.SetAbsPosition` so sub-pixel
    /// browser pointer jitter rounding to the same guest pixel does not emit
    /// duplicate D-Bus wakeups.
    last_abs_sent: Option<(u32, u32)>,
    pub rel_accum: (f64, f64),
    pub guest_w: Arc<AtomicU32>,
    pub guest_h: Arc<AtomicU32>,
    pub requested_w: u32,
    pub requested_ui: Option<(u16, u16, u32, u32)>,
    pub requested_refresh_mhz: u32,
    pub has_ui_info: bool,
    pub usb_relative: bool,
    pub disabled: bool,
}

impl ConsoleState {
    pub fn new(guest_w: Arc<AtomicU32>, guest_h: Arc<AtomicU32>) -> Self {
        Self {
            last_abs: (0, 0),
            has_abs_anchor: false,
            last_abs_sent: None,
            rel_accum: (0.0, 0.0),
            guest_w,
            guest_h,
            requested_w: 0,
            requested_ui: None,
            requested_refresh_mhz: 0,
            has_ui_info: false,
            usb_relative: false,
            disabled: false,
        }
    }

    /// Effective horizontal width used to compute `xoff` for downstream consoles:
    /// returns `0` while disabled, otherwise prefers the latest requested
    /// `SetUIInfo` width over the last observed scanout width so back-to-back
    /// resizes never use stale guest geometry.
    pub fn effective_width(&self) -> u32 {
        if self.disabled {
            return 0;
        }
        if self.requested_w != 0 {
            self.requested_w
        } else {
            self.guest_w.load(Ordering::Relaxed)
        }
    }
}

impl Default for ConsoleState {
    fn default() -> Self {
        Self::new(Arc::new(AtomicU32::new(0)), Arc::new(AtomicU32::new(0)))
    }
}

/// Tracks active keyboard/pointer state for `ReleaseAll` on disconnect, routes
/// dynamic N-console pointer/resize events (`Console_0`, `Console_1`, ...,
/// `Console_N`), and handles raw pointer relative motion (`Mouse.RelMotion`,
/// opt-in uinput `EV_REL`, or clamped absolute integration fallback).
pub struct DBusInputState {
    client: Arc<Mutex<DBusWriter>>,
    pressed_keys: HashSet<u32>,
    pressed_buttons: HashSet<(u32, u32)>,
    active_touch_slots: BTreeMap<(u32, u64), (f64, f64)>,
    pointer_to_touch: bool,
    auto_pointer_to_touch: bool,
    ptr_touch_pos: BTreeMap<u32, (f64, f64)>,
    ptr_touch_down: HashSet<u32>,
    consoles: BTreeMap<u32, ConsoleState>,
    mouse_is_absolute: bool,
    rel_mouse: Option<RelativeMouseHandle>,
    usb_mouse: Option<UsbRedirMouseHandle>,
    usb_input: Option<Arc<UsbRedirInput>>,
    using_usb_keyboard: bool,
    using_usb_tablet: bool,
    using_usb_mouse: bool,
    fastframe_resize: Option<mpsc::Sender<(u32, u32, u32)>>,
    vdagent_monitors: Option<watch::Sender<Vec<VdAgentMonitorConfig>>>,
    input_pacing: InputPacing,
    key_pacer: HidKeyPacer,
    pending_resize_nudges: BTreeMap<u32, PendingResizeNudge>,
}

fn normalize_hid_axis(value: u32, size: u32) -> u16 {
    let Some(max) = size.checked_sub(1).filter(|&max| max > 0) else {
        return 0;
    };
    let value = u64::from(value.min(max));
    ((value * 32767 + u64::from(max) / 2) / u64::from(max)) as u16
}

fn linux_button_to_hid(button: u32) -> Option<u8> {
    match button {
        0x110 => Some(0), // BTN_LEFT
        0x111 => Some(1), // BTN_RIGHT
        0x112 => Some(2), // BTN_MIDDLE
        0x113 => Some(3), // BTN_SIDE
        0x114 => Some(4), // BTN_EXTRA
        _ => None,
    }
}

impl DBusInputState {
    pub fn new(
        client: Arc<Mutex<DBusWriter>>,
        guest_w: Arc<AtomicU32>,
        guest_h: Arc<AtomicU32>,
    ) -> Self {
        Self::new_multi(
            client,
            [guest_w, Arc::new(AtomicU32::new(0))],
            [guest_h, Arc::new(AtomicU32::new(0))],
            true,
            None,
        )
    }

    pub fn new_multi(
        client: Arc<Mutex<DBusWriter>>,
        guest_w: [Arc<AtomicU32>; 2],
        guest_h: [Arc<AtomicU32>; 2],
        mouse_is_absolute: bool,
        rel_mouse: Option<RelativeMouseHandle>,
    ) -> Self {
        let [gw0, gw1] = guest_w;
        let [gh0, gh1] = guest_h;
        Self::new_with_consoles(
            client,
            [(0, gw0, gh0), (1, gw1, gh1)],
            mouse_is_absolute,
            rel_mouse,
        )
    }

    /// Constructs input state pre-populated with an arbitrary set of QEMU
    /// console IDs (e.g. from `org.qemu.Display1.VM.ConsoleIDs`).
    pub fn new_with_consoles<I>(
        client: Arc<Mutex<DBusWriter>>,
        consoles: I,
        mouse_is_absolute: bool,
        rel_mouse: Option<RelativeMouseHandle>,
    ) -> Self
    where
        I: IntoIterator<Item = (u32, Arc<AtomicU32>, Arc<AtomicU32>)>,
    {
        let mut map = BTreeMap::new();
        for (idx, gw, gh) in consoles {
            map.insert(idx, ConsoleState::new(gw, gh));
        }
        Self {
            client,
            pressed_keys: HashSet::new(),
            pressed_buttons: HashSet::new(),
            active_touch_slots: BTreeMap::new(),
            pointer_to_touch: false,
            auto_pointer_to_touch: false,
            ptr_touch_pos: BTreeMap::new(),
            ptr_touch_down: HashSet::new(),
            consoles: map,
            mouse_is_absolute,
            rel_mouse,
            usb_mouse: None,
            usb_input: None,
            using_usb_keyboard: false,
            using_usb_tablet: false,
            using_usb_mouse: false,
            fastframe_resize: None,
            vdagent_monitors: None,
            input_pacing: InputPacing::UsbHid,
            key_pacer: HidKeyPacer::new(HID_KEY_GAP, HID_KEY_BURST),
            pending_resize_nudges: BTreeMap::new(),
        }
    }

    /// Configures keyboard pacing for `org.qemu.Display1.Keyboard`.
    /// Use [`InputPacing::Virtio`] for native `virtio-keyboard-pci` guests to
    /// bypass USB HID queue pacing completely.
    pub fn set_input_pacing(&mut self, pacing: InputPacing) {
        self.input_pacing = pacing;
    }

    /// Enables or disables cursor-free pointer-to-touch translation (routing
    /// pointer drag/click events to `org.qemu.Display1.MultiTouch` slot 0).
    pub fn set_pointer_to_touch(&mut self, enabled: bool) {
        self.pointer_to_touch = enabled;
    }

    /// Returns whether pointer-to-touch translation is currently active.
    pub fn pointer_to_touch(&self) -> bool {
        self.pointer_to_touch
    }

    /// Enables automatic `pointer_to_touch` toggling when `Mouse.IsAbsolute`
    /// changes dynamically (used when `ENABLE_MULTITOUCH=1`, `POINTER_TO_TOUCH=0`,
    /// and `multitouch_max_slots > 0`).
    pub fn set_auto_pointer_to_touch(&mut self, enabled: bool) {
        self.auto_pointer_to_touch = enabled;
    }

    /// Updates `mouse_is_absolute` dynamically in response to QEMU's
    /// `org.freedesktop.DBus.Properties.PropertiesChanged` signal on
    /// `org.qemu.Display1.Mouse`.
    pub async fn set_mouse_is_absolute(&mut self, is_absolute: bool) {
        if self.mouse_is_absolute == is_absolute {
            return;
        }
        self.mouse_is_absolute = is_absolute;
        for st in self.consoles.values_mut() {
            st.last_abs_sent = None;
        }
        if self.auto_pointer_to_touch {
            let next_p2t = !is_absolute;
            if self.pointer_to_touch && !next_p2t {
                self.release_dbus_touches().await;
            }
            self.pointer_to_touch = next_p2t;
        }
        info!(
            is_absolute,
            pointer_to_touch = self.pointer_to_touch,
            "Console Mouse.IsAbsolute changed dynamically"
        );
    }

    /// Returns the current `mouse_is_absolute` state.
    pub fn mouse_is_absolute(&self) -> bool {
        self.mouse_is_absolute
    }

    /// Returns the active keyboard pacing policy.
    pub fn input_pacing(&self) -> InputPacing {
        self.input_pacing
    }

    /// Registers or replaces the tracked state for `console_idx`.
    pub fn register_console(
        &mut self,
        console_idx: u32,
        guest_w: Arc<AtomicU32>,
        guest_h: Arc<AtomicU32>,
    ) {
        self.consoles
            .insert(console_idx, ConsoleState::new(guest_w, guest_h));
    }

    /// Unregisters `console_idx`, clearing any tracked button state on it and
    /// returning its previous [`ConsoleState`] if present.
    pub fn unregister_console(&mut self, console_idx: u32) -> Option<ConsoleState> {
        self.pressed_buttons.retain(|&(idx, _)| idx != console_idx);
        self.consoles.remove(&console_idx)
    }

    /// Returns the sorted list of currently registered QEMU console IDs.
    pub fn console_ids(&self) -> Vec<u32> {
        self.consoles.keys().copied().collect()
    }

    /// Returns an immutable reference to a registered console's state, if any.
    pub fn console_state(&self, console_idx: u32) -> Option<&ConsoleState> {
        self.consoles.get(&console_idx)
    }

    fn console_mut(&mut self, console_idx: u32) -> &mut ConsoleState {
        self.consoles.entry(console_idx).or_default()
    }

    /// Computes the horizontal `xoff` for `console_idx` by summing the effective
    /// widths of all registered consoles with ID `< console_idx`.
    pub fn xoff_for(&self, console_idx: u32) -> i32 {
        let mut total: u32 = 0;
        for (_, st) in self.consoles.range(..console_idx) {
            total = total.saturating_add(st.effective_width());
        }
        total.min(i32::MAX as u32) as i32
    }

    /// Records whether QEMU exports `org.qemu.Display1.UIInfo` (QEMU 11.2+) on
    /// `console_idx` so `Resize` can forward `refresh_rate` via `UIInfo.Apply`.
    pub fn set_console_ui_info(&mut self, console_idx: u32, available: bool) {
        self.console_mut(console_idx).has_ui_info = available;
    }

    /// Re-emits `SetUIInfo` (or `UIInfo.Apply` on QEMU 11.2+ with refresh rate)
    /// with updated `xoff` values for every registered console with ID
    /// `> changed_console_idx` that has an active requested mode.
    async fn cascade_xoff_after(&self, c: &mut DBusWriter, changed_console_idx: u32) {
        let mut running_xoff = self.xoff_for(changed_console_idx.saturating_add(1));
        for (&id, st) in self.consoles.range(changed_console_idx.saturating_add(1)..) {
            if let Some((wmm, hmm, w, h)) = st.requested_ui {
                send_console_ui_info(
                    c,
                    id,
                    st.has_ui_info,
                    wmm,
                    hmm,
                    running_xoff,
                    w,
                    h,
                    st.requested_refresh_mhz,
                )
                .await;
            }
            running_xoff =
                running_xoff.saturating_add(st.effective_width().min(i32::MAX as u32) as i32);
        }
    }

    /// Routes relative motion to the opt-in `usbredir` USB HID mouse
    /// (`USBREDIR_DEVICE=mouse|all`) whenever the guest is polling it.
    pub fn set_usb_mouse(&mut self, usb_mouse: Option<UsbRedirMouseHandle>) {
        self.usb_mouse = usb_mouse;
    }

    /// Routes keyboard and pointer input through the single-chardev composite HID
    /// whenever its guest driver is configured and polling.
    #[cfg(test)]
    fn using_any_usb(&self) -> bool {
        self.using_usb_keyboard || self.using_usb_tablet || self.using_usb_mouse
    }

    pub fn set_usb_input(&mut self, usb_input: Option<Arc<UsbRedirInput>>) {
        self.usb_input = usb_input;
        self.using_usb_keyboard = false;
        self.using_usb_tablet = false;
        self.using_usb_mouse = false;
    }

    async fn update_input_paths(&mut self, kb_usb: bool, tab_usb: bool, mouse_usb: bool) {
        if self.using_usb_keyboard != kb_usb {
            if kb_usb {
                self.release_dbus_keys().await;
            } else if let Some(input) = &self.usb_input {
                input.release_keyboard();
            }
            self.using_usb_keyboard = kb_usb;
        }
        if self.using_usb_tablet != tab_usb {
            if tab_usb {
                self.release_dbus_buttons().await;
            } else if let Some(input) = &self.usb_input {
                input.release_tablet();
            }
            self.using_usb_tablet = tab_usb;
        }
        if self.using_usb_mouse != mouse_usb {
            if mouse_usb {
                self.release_dbus_buttons().await;
            } else if let Some(input) = &self.usb_input {
                input.release_relative();
            }
            self.using_usb_mouse = mouse_usb;
        }
    }

    /// Mirrors validated `InputEvent::Resize` to the `FastFrame` guest
    /// (`ResizeCmd`) in addition to QEMU `SetUIInfo`.
    pub fn set_fastframe_resize(&mut self, tx: Option<mpsc::Sender<(u32, u32, u32)>>) {
        self.fastframe_resize = tx;
    }

    /// Publishes dynamic console layouts to the unified SPICE `vdagent`
    /// (`VD_AGENT_MONITORS_CONFIG`) whenever consoles resize or disable.
    pub fn set_vdagent_monitors(&mut self, tx: Option<watch::Sender<Vec<VdAgentMonitorConfig>>>) {
        self.vdagent_monitors = tx;
    }

    fn publish_vdagent_monitors(&self) {
        let Some(ref tx) = self.vdagent_monitors else {
            return;
        };
        let Some(&max_id) = self.consoles.keys().next_back() else {
            return;
        };
        let mut out = Vec::with_capacity((max_id as usize).saturating_add(1));
        for id in 0..=max_id {
            if let Some(st) = self.consoles.get(&id)
                && !st.disabled
            {
                let (w, h) = match st.requested_ui {
                    Some((_, _, rw, rh)) if rw > 0 && rh > 0 => (rw, rh),
                    _ => (
                        st.guest_w.load(Ordering::Relaxed),
                        st.guest_h.load(Ordering::Relaxed),
                    ),
                };
                if w > 0 && h > 0 {
                    out.push(VdAgentMonitorConfig {
                        width: w,
                        height: h,
                        depth: 32,
                        x: self.xoff_for(id),
                        y: 0,
                    });
                    continue;
                }
            }
            out.push(VdAgentMonitorConfig::DISABLED);
        }
        tx.send_if_modified(|cur| {
            if *cur == out {
                false
            } else {
                *cur = out;
                true
            }
        });
    }

    /// Sends a single mapped QEMU key event immediately over D-Bus without
    /// sleeping, updating `pressed_keys`.
    async fn send_dbus_key_now(&mut self, qemu_key: u32, pressed: bool) -> Result<bool, String> {
        let member = if pressed { "Press" } else { "Release" };
        {
            let mut c = self.client.lock().await;
            c.call_no_reply(
                DBUS_CONSOLE_OBJ,
                DBUS_KEYBOARD_IFACE,
                member,
                "u",
                &[DBusVal::Uint32(qemu_key)],
            )
            .await?;
        }
        if pressed {
            self.pressed_keys.insert(qemu_key);
        } else {
            self.pressed_keys.remove(&qemu_key);
        }
        // Kick pump on key-down, not key-up (matches Go xinput.go:192).
        Ok(pressed)
    }

    /// Handles one `InputEvent` without blocking on `HID_KEY_GAP`: when USB HID
    /// keyboard pacing requires a wait, the key is queued into `pending_keys`
    /// and `Ok((false, Some(wake_at)))` is returned so pointer motion can always
    /// preempt typing bursts with zero head-of-line delay.
    async fn handle_event_nonblocking(
        &mut self,
        ev: InputEvent,
        pending_keys: &mut VecDeque<(u32, bool)>,
    ) -> Result<(bool, Option<Instant>), String> {
        const MAX_PENDING_PACED_KEYS: usize = 512;
        if let InputEvent::Key {
            evdev_code,
            pressed,
        } = ev
        {
            let (kb_usb, tab_usb, mouse_usb) = match &self.usb_input {
                Some(input) => (
                    input.is_keyboard_ready(),
                    input.is_tablet_ready(),
                    input.is_mouse_ready(),
                ),
                None => (false, false, false),
            };
            self.update_input_paths(kb_usb, tab_usb, mouse_usb).await;
            if kb_usb {
                pending_keys.clear();
                if let Some(input) = &self.usb_input {
                    input.key_event(evdev_code, pressed);
                }
                return Ok((pressed, None));
            }
            let Some(qemu_key) = evdev_to_qemu_key_number(evdev_code) else {
                return Ok((false, None));
            };
            if self.input_pacing == InputPacing::UsbHid {
                if !pending_keys.is_empty() {
                    if pending_keys.len() < MAX_PENDING_PACED_KEYS {
                        pending_keys.push_back((qemu_key, pressed));
                    }
                    return Ok((false, None));
                }
                let now = Instant::now();
                let wait = self.key_pacer.reserve(now);
                if !wait.is_zero() {
                    pending_keys.push_back((qemu_key, pressed));
                    return Ok((false, Some(now + wait)));
                }
            }
            let kicked = self.send_dbus_key_now(qemu_key, pressed).await?;
            return Ok((kicked, None));
        }
        if matches!(ev, InputEvent::ReleaseAll) {
            pending_keys.clear();
        }
        let kicked = self.handle_event(ev).await?;
        Ok((kicked, None))
    }

    /// Sends the front key of `pending_keys` and books the next pacing deadline
    /// if more keys remain queued.
    async fn flush_one_pending_key(
        &mut self,
        pending_keys: &mut VecDeque<(u32, bool)>,
    ) -> Result<(bool, Option<Instant>), String> {
        let mut kicked = false;
        while let Some((qemu_key, pressed)) = pending_keys.pop_front() {
            if self.send_dbus_key_now(qemu_key, pressed).await? {
                kicked = true;
            }
            if pending_keys.is_empty() {
                return Ok((kicked, None));
            }
            let now = Instant::now();
            let wait = self.key_pacer.reserve(now);
            if !wait.is_zero() {
                return Ok((kicked, Some(now + wait)));
            }
        }
        Ok((kicked, None))
    }

    pub async fn handle_event(&mut self, ev: InputEvent) -> Result<bool, String> {
        let (kb_usb, tab_usb, mouse_usb) = match &self.usb_input {
            Some(input) => (
                input.is_keyboard_ready(),
                input.is_tablet_ready(),
                input.is_mouse_ready(),
            ),
            None => (false, false, false),
        };
        self.update_input_paths(kb_usb, tab_usb, mouse_usb).await;
        match ev {
            InputEvent::Key {
                evdev_code,
                pressed,
            } => {
                if kb_usb {
                    if let Some(input) = &self.usb_input {
                        input.key_event(evdev_code, pressed);
                    }
                    return Ok(pressed);
                }
                let Some(qemu_key) = evdev_to_qemu_key_number(evdev_code) else {
                    return Ok(false);
                };
                if self.input_pacing == InputPacing::UsbHid {
                    let wait = self.key_pacer.reserve(Instant::now());
                    if !wait.is_zero() {
                        sleep(wait).await;
                    }
                }
                self.send_dbus_key_now(qemu_key, pressed).await
            }
            InputEvent::PointerMotionAbs {
                console_idx,
                x,
                y,
                surface_w,
                surface_h,
                delta,
            } => {
                if self.pointer_to_touch && !tab_usb {
                    let (gx, gy) = self.scale_pointer_f64(console_idx, x, y, surface_w, surface_h);
                    self.ptr_touch_pos.insert(console_idx, (gx, gy));
                    if self.ptr_touch_down.contains(&console_idx) {
                        self.send_touch_event(console_idx, TouchKind::Update, 0, gx, gy)
                            .await?;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                let (gx, gy) = self.scale_pointer(console_idx, x, y, surface_w, surface_h);
                if !tab_usb && !self.mouse_is_absolute {
                    // Relative-only QEMU guest (no USB/virtio tablet attached):
                    // QEMU rejects `SetAbsPosition`, so translate paired
                    // relative delta (or anchor diff fallback) into `RelMotion`.
                    let maybe_delta = {
                        let st = self.console_mut(console_idx);
                        let prev = st.last_abs;
                        let had_anchor = st.has_abs_anchor;
                        st.last_abs = (gx, gy);
                        st.has_abs_anchor = true;
                        st.last_abs_sent = None;
                        delta.or_else(|| {
                            had_anchor.then(|| {
                                (
                                    f64::from(gx) - f64::from(prev.0),
                                    f64::from(gy) - f64::from(prev.1),
                                )
                            })
                        })
                    };
                    let Some((dx, dy)) = maybe_delta else {
                        return Ok(false);
                    };
                    let (ix, iy) = {
                        let st = self.console_mut(console_idx);
                        st.usb_relative = true;
                        st.rel_accum.0 += dx;
                        st.rel_accum.1 += dy;
                        let ix = st.rel_accum.0.trunc() as i32;
                        let iy = st.rel_accum.1.trunc() as i32;
                        st.rel_accum.0 -= f64::from(ix);
                        st.rel_accum.1 -= f64::from(iy);
                        (ix, iy)
                    };
                    if ix == 0 && iy == 0 {
                        return Ok(false);
                    }
                    if mouse_usb {
                        if let Some(input) = &self.usb_input {
                            input.rel_motion(ix, iy);
                        }
                        return Ok(true);
                    }
                    if let Some(ref usb) = self.usb_mouse
                        && usb.send_delta(ix, iy)
                    {
                        return Ok(true);
                    }
                    let obj = dbus_console_path(console_idx);
                    let mut c = self.client.lock().await;
                    c.call_no_reply(
                        &obj,
                        DBUS_MOUSE_IFACE,
                        "RelMotion",
                        "ii",
                        &[DBusVal::Int32(ix), DBusVal::Int32(iy)],
                    )
                    .await?;
                    return Ok(true);
                }
                let (gw, gh, dup_dbus_abs) = {
                    let st = self.console_mut(console_idx);
                    st.usb_relative = false;
                    st.last_abs = (gx, gy);
                    st.has_abs_anchor = true;
                    let dup = !tab_usb && st.last_abs_sent == Some((gx, gy));
                    if tab_usb {
                        st.last_abs_sent = None;
                    }
                    (
                        st.guest_w.load(Ordering::Relaxed),
                        st.guest_h.load(Ordering::Relaxed),
                        dup,
                    )
                };
                if tab_usb {
                    let width = if gw == 0 { surface_w } else { gw };
                    let height = if gh == 0 { surface_h } else { gh };
                    if let Some(input) = &self.usb_input {
                        input.tablet_abs(
                            normalize_hid_axis(gx, width),
                            normalize_hid_axis(gy, height),
                        );
                    }
                    return Ok(true);
                }
                if dup_dbus_abs {
                    return Ok(false);
                }
                let obj = dbus_console_path(console_idx);
                let mut c = self.client.lock().await;
                c.call_no_reply(
                    &obj,
                    DBUS_MOUSE_IFACE,
                    "SetAbsPosition",
                    "uu",
                    &[DBusVal::Uint32(gx), DBusVal::Uint32(gy)],
                )
                .await?;
                drop(c);
                self.console_mut(console_idx).last_abs_sent = Some((gx, gy));
                Ok(true)
            }
            InputEvent::PointerMotionRel {
                console_idx,
                dx,
                dy,
            } => {
                let (ix, iy) = {
                    let st = self.console_mut(console_idx);
                    st.usb_relative = true;
                    st.last_abs_sent = None;
                    st.rel_accum.0 += dx;
                    st.rel_accum.1 += dy;
                    let ix = st.rel_accum.0.trunc() as i32;
                    let iy = st.rel_accum.1.trunc() as i32;
                    st.rel_accum.0 -= f64::from(ix);
                    st.rel_accum.1 -= f64::from(iy);
                    (ix, iy)
                };
                if ix == 0 && iy == 0 {
                    return Ok(false);
                }

                if mouse_usb {
                    if let Some(input) = &self.usb_input {
                        input.rel_motion(ix, iy);
                    }
                    return Ok(true);
                }

                // Opt-in `usbredir` USB HID mouse: genuine relative deltas with no
                // tablet interaction, used only while the guest polls it.
                if let Some(ref usb) = self.usb_mouse
                    && usb.send_delta(ix, iy)
                {
                    return Ok(true);
                }

                if !self.mouse_is_absolute {
                    // Relative-only QEMU mouse (no tablet attached): RelMotion is accepted.
                    let obj = dbus_console_path(console_idx);
                    let mut c = self.client.lock().await;
                    c.call_no_reply(
                        &obj,
                        DBUS_MOUSE_IFACE,
                        "RelMotion",
                        "ii",
                        &[DBusVal::Int32(ix), DBusVal::Int32(iy)],
                    )
                    .await?;
                    return Ok(true);
                }

                // Tablet attached: QEMU rejects `Mouse.RelMotion` with "Mouse is not relative".
                // Prefer the opt-in per-VM `/dev/uinput` relative mouse (`virtio-input-host-pci`)
                // for genuine unbounded 3D/FPS hardware deltas when enabled and ready.
                if let Some(ref handle) = self.rel_mouse
                    && handle.send_delta(ix, iy)
                {
                    return Ok(true);
                }

                // Fallback when `ENABLE_RAW_POINTER=0`: integrate smoothly into clamped
                // absolute coordinates so desktop pointer lock works with zero QEMU errors.
                let (nx, ny) = {
                    let st = self.console_mut(console_idx);
                    let gw = st.guest_w.load(Ordering::Relaxed);
                    let gh = st.guest_h.load(Ordering::Relaxed);
                    let max_x = i64::from(gw.saturating_sub(1));
                    let max_y = i64::from(gh.saturating_sub(1));
                    let nx = if gw > 0 {
                        (i64::from(st.last_abs.0) + i64::from(ix)).clamp(0, max_x) as u32
                    } else {
                        (i64::from(st.last_abs.0) + i64::from(ix)).max(0) as u32
                    };
                    let ny = if gh > 0 {
                        (i64::from(st.last_abs.1) + i64::from(iy)).clamp(0, max_y) as u32
                    } else {
                        (i64::from(st.last_abs.1) + i64::from(iy)).max(0) as u32
                    };
                    st.last_abs = (nx, ny);
                    (nx, ny)
                };
                let obj = dbus_console_path(console_idx);
                let mut c = self.client.lock().await;
                c.call_no_reply(
                    &obj,
                    DBUS_MOUSE_IFACE,
                    "SetAbsPosition",
                    "uu",
                    &[DBusVal::Uint32(nx), DBusVal::Uint32(ny)],
                )
                .await?;
                Ok(true)
            }
            InputEvent::PointerButton {
                console_idx,
                linux_button,
                pressed,
            } => {
                let is_relative = self
                    .consoles
                    .get(&console_idx)
                    .is_some_and(|st| st.usb_relative);
                let use_ptr_usb = if is_relative { mouse_usb } else { tab_usb };
                if self.pointer_to_touch && !use_ptr_usb {
                    if linux_button != 0x110 {
                        return Ok(false);
                    }
                    let (gx, gy) = self
                        .ptr_touch_pos
                        .get(&console_idx)
                        .copied()
                        .unwrap_or((0.0, 0.0));
                    if pressed {
                        if self.ptr_touch_down.insert(console_idx) {
                            self.send_touch_event(console_idx, TouchKind::Begin, 0, gx, gy)
                                .await?;
                            return Ok(true);
                        }
                    } else if self.ptr_touch_down.remove(&console_idx) {
                        self.send_touch_event(console_idx, TouchKind::End, 0, gx, gy)
                            .await?;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                if use_ptr_usb {
                    if let (Some(input), Some(btn)) =
                        (&self.usb_input, linux_button_to_hid(linux_button))
                    {
                        if !pressed {
                            // Release on both pointer interfaces so a button pressed before
                            // entering/exiting pointer-lock can never stick.
                            input.tablet_button(btn, false);
                            input.rel_button(btn, false);
                        } else if is_relative {
                            input.rel_button(btn, true);
                        } else {
                            input.tablet_button(btn, true);
                        }
                    }
                    return Ok(true);
                }
                let Some(btn) = linux_button_to_qemu(linux_button) else {
                    return Ok(false);
                };
                let key = (console_idx, btn);
                if pressed == self.pressed_buttons.contains(&key) {
                    return Ok(false);
                }
                let member = if pressed { "Press" } else { "Release" };
                let obj = dbus_console_path(console_idx);
                {
                    let mut c = self.client.lock().await;
                    c.call_no_reply(&obj, DBUS_MOUSE_IFACE, member, "u", &[DBusVal::Uint32(btn)])
                        .await?;
                }
                if pressed {
                    self.pressed_buttons.insert(key);
                } else {
                    self.pressed_buttons.remove(&key);
                }
                Ok(true)
            }
            InputEvent::PointerAxis {
                console_idx,
                vertical_steps,
                horizontal_steps,
            } => {
                let is_relative = self
                    .consoles
                    .get(&console_idx)
                    .is_some_and(|st| st.usb_relative);
                let use_ptr_usb = if is_relative { mouse_usb } else { tab_usb };
                if use_ptr_usb {
                    let vertical = vertical_steps.clamp(-127, 127) as i8;
                    let horizontal = horizontal_steps.clamp(-127, 127) as i8;
                    if let Some(input) = &self.usb_input {
                        if is_relative {
                            input.rel_wheel(vertical, horizontal);
                        } else {
                            input.tablet_wheel(vertical, horizontal);
                        }
                    }
                    return Ok(vertical != 0 || horizontal != 0);
                }
                // Wheel presses ONLY (no Release: QEMU HID tablet wheel has no button-map bit).
                let obj = dbus_console_path(console_idx);
                let mut kicked = false;
                if vertical_steps != 0 {
                    let btn = if vertical_steps > 0 {
                        QEMU_BTN_WHEEL_UP
                    } else {
                        QEMU_BTN_WHEEL_DOWN
                    };
                    let count = vertical_steps.unsigned_abs().min(32);
                    let mut c = self.client.lock().await;
                    for _ in 0..count {
                        c.call_no_reply(
                            &obj,
                            DBUS_MOUSE_IFACE,
                            "Press",
                            "u",
                            &[DBusVal::Uint32(btn)],
                        )
                        .await?;
                    }
                    kicked = true;
                }
                if horizontal_steps != 0 {
                    let btn = if horizontal_steps > 0 {
                        QEMU_BTN_WHEEL_RIGHT
                    } else {
                        QEMU_BTN_WHEEL_LEFT
                    };
                    let count = horizontal_steps.unsigned_abs().min(32);
                    let mut c = self.client.lock().await;
                    for _ in 0..count {
                        c.call_no_reply(
                            &obj,
                            DBUS_MOUSE_IFACE,
                            "Press",
                            "u",
                            &[DBusVal::Uint32(btn)],
                        )
                        .await?;
                    }
                    kicked = true;
                }
                Ok(kicked)
            }
            InputEvent::Touch {
                console_idx,
                kind,
                slot,
                x,
                y,
                surface_w,
                surface_h,
            } => {
                let (gx, gy) = self.scale_pointer_f64(console_idx, x, y, surface_w, surface_h);
                self.send_touch_event(console_idx, kind, slot, gx, gy)
                    .await?;
                Ok(true)
            }
            InputEvent::Resize {
                console_idx,
                width,
                height,
                scale_120,
                width_mm: explicit_w_mm,
                height_mm: explicit_h_mm,
                refresh_mhz,
            } => {
                if width == 0 || height == 0 || width > 16384 || height > 16384 {
                    return Ok(false);
                }
                let (phys_w, phys_h, derived_w_mm, derived_h_mm) =
                    compute_ui_info_geometry(width, height, scale_120);
                let (width_mm, height_mm) = if explicit_w_mm > 0 && explicit_h_mm > 0 {
                    (explicit_w_mm, explicit_h_mm)
                } else {
                    (derived_w_mm, derived_h_mm)
                };
                let prev_eff_w = self
                    .consoles
                    .get(&console_idx)
                    .map_or(0, ConsoleState::effective_width);
                let has_ui_info = {
                    let st = self.console_mut(console_idx);
                    st.disabled = false;
                    st.last_abs_sent = None;
                    st.requested_w = phys_w;
                    st.requested_ui = Some((width_mm, height_mm, phys_w, phys_h));
                    st.requested_refresh_mhz = refresh_mhz;
                    st.has_ui_info
                };
                if let Some(ref tx) = self.fastframe_resize {
                    // Never block input; a full queue (no guest attached) drops.
                    let _ = tx.try_send((console_idx, phys_w, phys_h));
                }
                // Sum effective widths of all consoles with ID < console_idx.
                let xoff = self.xoff_for(console_idx);
                let mut c = self.client.lock().await;
                send_console_ui_info(
                    &mut c,
                    console_idx,
                    has_ui_info,
                    width_mm,
                    height_mm,
                    xoff,
                    phys_w,
                    phys_h,
                    refresh_mhz,
                )
                .await;
                if prev_eff_w != phys_w {
                    self.cascade_xoff_after(&mut c, console_idx).await;
                }
                drop(c);
                // Schedule ONE debounced follow-up nudge 1.5 s after the last resize
                // with `width_mm + 1` (or `1` when `width_mm == 0`) so QEMU's
                // `dpy_set_ui_info` re-delivers the mode to Windows `viogpudo`.
                self.pending_resize_nudges.insert(
                    console_idx,
                    PendingResizeNudge {
                        deadline: tokio::time::Instant::now() + RESIZE_NUDGE_DELAY,
                        width_mm: nudge_width_mm(width_mm),
                        height_mm,
                        phys_w,
                        phys_h,
                        refresh_mhz,
                        has_ui_info,
                    },
                );
                self.publish_vdagent_monitors();
                Ok(true)
            }
            InputEvent::OutputDisable { console_idx } => {
                if console_idx == 0 {
                    return Ok(false);
                }
                self.pending_resize_nudges.remove(&console_idx);
                let prev_eff_w = self
                    .consoles
                    .get(&console_idx)
                    .map_or(0, ConsoleState::effective_width);
                if let Some(st) = self.consoles.get_mut(&console_idx) {
                    st.disabled = true;
                    st.last_abs_sent = None;
                    st.guest_w.store(0, Ordering::Relaxed);
                    st.guest_h.store(0, Ordering::Relaxed);
                    st.requested_w = 0;
                    st.requested_ui = None;
                    st.requested_refresh_mhz = 0;
                }
                let obj = dbus_console_path(console_idx);
                let mut c = self.client.lock().await;
                let _ = c
                    .call_no_reply(
                        &obj,
                        DBUS_CONSOLE_IFACE,
                        "SetUIInfo",
                        "qqiiuu",
                        &[
                            DBusVal::Uint16(0),
                            DBusVal::Uint16(0),
                            DBusVal::Int32(0),
                            DBusVal::Int32(0),
                            DBusVal::Uint32(0),
                            DBusVal::Uint32(0),
                        ],
                    )
                    .await;
                if prev_eff_w != 0 {
                    self.cascade_xoff_after(&mut c, console_idx).await;
                }
                drop(c);
                self.publish_vdagent_monitors();
                Ok(false)
            }
            InputEvent::Clipboard(_) => Ok(false),
            InputEvent::ReleaseAll => {
                if let Some(input) = &self.usb_input {
                    input.release_all();
                }
                self.release_dbus_all().await;
                self.using_usb_keyboard = false;
                self.using_usb_tablet = false;
                self.using_usb_mouse = false;
                Ok(false)
            }
        }
    }

    fn scale_pointer_f64(
        &self,
        console_idx: u32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
    ) -> (f64, f64) {
        let (gw, gh) = self.consoles.get(&console_idx).map_or((0, 0), |st| {
            (
                st.guest_w.load(Ordering::Relaxed),
                st.guest_h.load(Ordering::Relaxed),
            )
        });
        if gw == 0 || gh == 0 {
            return (x.max(0.0), y.max(0.0));
        }
        let sx = if surface_w > 0 && surface_w != gw {
            x * (gw as f64) / (surface_w as f64)
        } else {
            x
        };
        let sy = if surface_h > 0 && surface_h != gh {
            y * (gh as f64) / (surface_h as f64)
        } else {
            y
        };
        (
            sx.clamp(0.0, (gw.saturating_sub(1)) as f64),
            sy.clamp(0.0, (gh.saturating_sub(1)) as f64),
        )
    }

    fn scale_pointer(
        &self,
        console_idx: u32,
        x: f64,
        y: f64,
        surface_w: u32,
        surface_h: u32,
    ) -> (u32, u32) {
        let (sx, sy) = self.scale_pointer_f64(console_idx, x, y, surface_w, surface_h);
        (sx.round() as u32, sy.round() as u32)
    }

    /// Releases every key held on the legacy D-Bus keyboard path.
    async fn release_dbus_keys(&mut self) {
        let keys: Vec<u32> = self.pressed_keys.drain().collect();
        if keys.is_empty() {
            return;
        }
        let mut c = self.client.lock().await;
        for k in keys {
            let _ = c
                .call_no_reply(
                    DBUS_CONSOLE_OBJ,
                    DBUS_KEYBOARD_IFACE,
                    "Release",
                    "u",
                    &[DBusVal::Uint32(k)],
                )
                .await;
        }
    }

    /// Releases every pointer button held on the legacy D-Bus mouse path.
    async fn release_dbus_buttons(&mut self) {
        let btns: Vec<(u32, u32)> = self.pressed_buttons.drain().collect();
        if btns.is_empty() {
            return;
        }
        let mut c = self.client.lock().await;
        for (console_idx, b) in btns {
            let obj = dbus_console_path(console_idx);
            let _ = c
                .call_no_reply(
                    &obj,
                    DBUS_MOUSE_IFACE,
                    "Release",
                    "u",
                    &[DBusVal::Uint32(b)],
                )
                .await;
        }
    }

    /// Emits a `MultiTouch.SendEvent` call and updates tracked active slots.
    async fn send_touch_event(
        &mut self,
        console_idx: u32,
        kind: TouchKind,
        slot: u64,
        gx: f64,
        gy: f64,
    ) -> Result<(), String> {
        match kind {
            TouchKind::Begin | TouchKind::Update => {
                self.active_touch_slots
                    .insert((console_idx, slot), (gx, gy));
            }
            TouchKind::End | TouchKind::Cancel => {
                self.active_touch_slots.remove(&(console_idx, slot));
            }
        }
        let obj = dbus_console_path(console_idx);
        let mut c = self.client.lock().await;
        c.call_no_reply(
            &obj,
            DBUS_MULTITOUCH_IFACE,
            "SendEvent",
            "utdd",
            &[
                DBusVal::Uint32(kind.as_u32()),
                DBusVal::Uint64(slot),
                DBusVal::Double(gx),
                DBusVal::Double(gy),
            ],
        )
        .await
    }

    /// Releases every active touch contact via `TouchKind::End` so no phantom
    /// finger remains pressed on QEMU (`ui/input.c` cleanly clears `tracking_id`
    /// on `End`).
    async fn release_dbus_touches(&mut self) {
        self.ptr_touch_down.clear();
        let slots: Vec<((u32, u64), (f64, f64))> = std::mem::take(&mut self.active_touch_slots)
            .into_iter()
            .collect();
        if slots.is_empty() {
            return;
        }
        let mut c = self.client.lock().await;
        for ((console_idx, slot), (gx, gy)) in slots {
            let obj = dbus_console_path(console_idx);
            let _ = c
                .call_no_reply(
                    &obj,
                    DBUS_MULTITOUCH_IFACE,
                    "SendEvent",
                    "utdd",
                    &[
                        DBusVal::Uint32(TouchKind::End.as_u32()),
                        DBusVal::Uint64(slot),
                        DBusVal::Double(gx),
                        DBusVal::Double(gy),
                    ],
                )
                .await;
        }
    }

    /// Releases every key, button, and touch slot held on the legacy D-Bus path.
    async fn release_dbus_all(&mut self) {
        self.release_dbus_keys().await;
        self.release_dbus_buttons().await;
        self.release_dbus_touches().await;
    }

    /// Returns the earliest pending `viogpudo` resize-nudge deadline, if any.
    pub fn next_resize_nudge_deadline(&self) -> Option<tokio::time::Instant> {
        self.pending_resize_nudges
            .values()
            .map(|n| n.deadline)
            .min()
    }

    /// Emits every pending `viogpudo` resize nudge whose `1.5 s` deadline has
    /// elapsed (firing strictly once per resize burst) and returns `true` if
    /// any nudge was sent.
    pub async fn flush_due_resize_nudges(&mut self) -> bool {
        self.flush_due_resize_nudges_at(tokio::time::Instant::now())
            .await
    }

    async fn flush_due_resize_nudges_at(&mut self, now: tokio::time::Instant) -> bool {
        let due_ids: Vec<u32> = self
            .pending_resize_nudges
            .iter()
            .filter(|(_, n)| n.deadline <= now)
            .map(|(&idx, _)| idx)
            .collect();
        if due_ids.is_empty() {
            return false;
        }
        let mut fired = false;
        for console_idx in due_ids {
            let Some(nudge) = self.pending_resize_nudges.remove(&console_idx) else {
                continue;
            };
            if self
                .consoles
                .get(&console_idx)
                .is_some_and(|st| st.disabled)
            {
                continue;
            }
            let xoff = self.xoff_for(console_idx);
            let mut c = self.client.lock().await;
            send_console_ui_info(
                &mut c,
                console_idx,
                nudge.has_ui_info,
                nudge.width_mm,
                nudge.height_mm,
                xoff,
                nudge.phys_w,
                nudge.phys_h,
                nudge.refresh_mhz,
            )
            .await;
            fired = true;
        }
        fired
    }

    /// Releases every tracked input on disconnect or focus loss, on both paths.
    pub async fn release_all(&mut self) {
        self.pending_resize_nudges.clear();
        self.release_dbus_all().await;
        if let Some(input) = &self.usb_input {
            input.release_all();
        }
        self.using_usb_keyboard = false;
        self.using_usb_tablet = false;
        self.using_usb_mouse = false;
        for st in self.consoles.values_mut() {
            st.usb_relative = false;
            st.last_abs_sent = None;
        }
    }

    /// Releases both Meta/Super keys regardless of tracked state on connect.
    pub async fn release_meta(&mut self) {
        let mut c = self.client.lock().await;
        for k in [QEMU_KEY_META_LEFT, QEMU_KEY_META_RIGHT] {
            let _ = c
                .call_no_reply(
                    DBUS_CONSOLE_OBJ,
                    DBUS_KEYBOARD_IFACE,
                    "Release",
                    "u",
                    &[DBusVal::Uint32(k)],
                )
                .await;
        }
    }

    /// Emits a benign 1 px pointer round-trip (`+1 -> -1`) on `Console_0` so
    /// the guest display/lockscreen stays awake without pressing any key or
    /// moving the cursor off its resting pixel.
    pub async fn send_idle_keepalive_nudge(&mut self) -> Result<(), String> {
        let obj = dbus_console_path(0);
        if self.mouse_is_absolute {
            let (x, y, w) = {
                let st = self.console_mut(0);
                let gw = st.guest_w.load(Ordering::Relaxed).max(2);
                let gh = st.guest_h.load(Ordering::Relaxed).max(2);
                let (lx, ly) = if st.has_abs_anchor {
                    st.last_abs
                } else {
                    (gw / 2, gh / 2)
                };
                (lx.min(gw - 1), ly.min(gh - 1), gw)
            };
            let nudged_x = if x + 1 < w {
                x + 1
            } else {
                x.saturating_sub(1)
            };
            let mut c = self.client.lock().await;
            c.call_no_reply(
                &obj,
                DBUS_MOUSE_IFACE,
                "SetAbsPosition",
                "uu",
                &[DBusVal::Uint32(nudged_x), DBusVal::Uint32(y)],
            )
            .await?;
            c.call_no_reply(
                &obj,
                DBUS_MOUSE_IFACE,
                "SetAbsPosition",
                "uu",
                &[DBusVal::Uint32(x), DBusVal::Uint32(y)],
            )
            .await?;
            drop(c);
            self.console_mut(0).last_abs_sent = Some((x, y));
            Ok(())
        } else {
            let mut c = self.client.lock().await;
            c.call_no_reply(
                &obj,
                DBUS_MOUSE_IFACE,
                "RelMotion",
                "ii",
                &[DBusVal::Int32(1), DBusVal::Int32(0)],
            )
            .await?;
            c.call_no_reply(
                &obj,
                DBUS_MOUSE_IFACE,
                "RelMotion",
                "ii",
                &[DBusVal::Int32(-1), DBusVal::Int32(0)],
            )
            .await?;
            Ok(())
        }
    }
}

/// Adaptive post-screendump BQL breathing gap controller.
///
/// Starts at the configured ceiling (`QEMU_REFRESH_BREATHING_GAP_MS`, default
/// `60 ms`), steps smoothly down toward `16 ms` while trailing `screendump`
/// completions stay fast (`< 12 ms` = low BQL contention), and backs off
/// immediately to `configured.max(elapsed * 3).min(250 ms)` whenever a
/// `screendump` exceeds `20 ms` so `usb-audio` and guest responsiveness never
/// starve under load.
#[derive(Debug, Clone)]
pub(crate) struct AdaptiveBreathingGap {
    configured: Duration,
    floor: Duration,
    current: Duration,
    fast_streak: u32,
}

const ADAPTIVE_GAP_FLOOR: Duration = Duration::from_millis(16);
const ADAPTIVE_GAP_FAST_DUMP: Duration = Duration::from_millis(12);
const ADAPTIVE_GAP_SLOW_DUMP: Duration = Duration::from_millis(20);
const ADAPTIVE_GAP_MAX_BACKOFF: Duration = Duration::from_millis(250);
const ADAPTIVE_GAP_STEP: Duration = Duration::from_millis(4);
const ADAPTIVE_GAP_FAST_STREAK_STEP: u32 = 4;

impl AdaptiveBreathingGap {
    pub(crate) fn new(configured: Duration) -> Self {
        let floor = configured.min(ADAPTIVE_GAP_FLOOR);
        Self {
            configured,
            floor,
            current: configured,
            fast_streak: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn current(&self) -> Duration {
        self.current
    }

    pub(crate) fn observe(&mut self, dump_elapsed: Duration) -> Duration {
        let safety_min = dump_elapsed.saturating_mul(3).min(ADAPTIVE_GAP_MAX_BACKOFF);
        if dump_elapsed > ADAPTIVE_GAP_SLOW_DUMP {
            self.fast_streak = 0;
            self.current = self
                .configured
                .max(safety_min)
                .min(ADAPTIVE_GAP_MAX_BACKOFF);
            return self.current;
        }
        if dump_elapsed < ADAPTIVE_GAP_FAST_DUMP {
            self.fast_streak = self.fast_streak.saturating_add(1);
            if self.fast_streak >= ADAPTIVE_GAP_FAST_STREAK_STEP {
                self.fast_streak = 0;
                self.current = self
                    .current
                    .saturating_sub(ADAPTIVE_GAP_STEP)
                    .max(self.floor);
            }
        } else {
            self.fast_streak = 0;
        }
        self.current.max(safety_min)
    }
}

/// Audio-safe sync in-flight-1 screendump pump with adaptive BQL breathing gap.
async fn run_adaptive_audio_safe_pump(
    qmp: Arc<QmpClient>,
    pump_file: String,
    fps: u32,
    configured_breathing_gap: Duration,
    viewers: ViewerCountFn,
    gate: Arc<RefreshPumpGate>,
    mut shutdown: watch::Receiver<bool>,
) {
    let target_period = Duration::from_secs_f64(1.0 / (fps.clamp(1, 240) as f64));
    let idle_poll = Duration::from_millis(25);
    let mut adaptive = AdaptiveBreathingGap::new(configured_breathing_gap);

    loop {
        if *shutdown.borrow() {
            return;
        }

        if viewers() == 0 || !gate.is_active() || gate.is_native_push_active() {
            tokio::select! {
                _ = sleep(idle_poll) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
            continue;
        }

        let started = Instant::now();
        let res = timeout(Duration::from_secs(2), qmp.screendump_sync(&pump_file)).await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                debug!(err = %e, "qmp sync screendump failed — stopping adaptive pump");
                return;
            }
            Err(_) => {
                warn!("qmp sync screendump timed out (>2s) — backing off");
                let _ = adaptive.observe(Duration::from_secs(2));
                tokio::select! {
                    _ = sleep(ADAPTIVE_GAP_MAX_BACKOFF) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        }

        let elapsed = started.elapsed();
        let breathing = adaptive.observe(elapsed);
        let wait_for = target_period.saturating_sub(elapsed).max(breathing);

        tokio::select! {
            _ = sleep(wait_for) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
        }
    }
}

/// Drains immediately queued [`InputEvent`]s (up to `max_extra`) and coalesces
/// consecutive pointer-motion events on the same console (`PointerMotionAbs`
/// keeps latest `(x, y)`; `PointerMotionRel` sums `(dx, dy)`) while preserving
/// every discrete event (`Key`, `PointerButton`, `PointerAxis`, `Touch`,
/// `Resize`, `OutputDisable`, `ReleaseAll`) in exact chronological order.
#[cfg(test)]
pub(crate) fn coalesce_input_batch(
    first: InputEvent,
    rx: &mut mpsc::Receiver<InputEvent>,
    max_extra: usize,
) -> Vec<InputEvent> {
    let mut batch = Vec::with_capacity(4);
    coalesce_input_batch_into(first, rx, max_extra, &mut batch);
    batch
}

fn coalesce_input_batch_into(
    first: InputEvent,
    rx: &mut mpsc::Receiver<InputEvent>,
    max_extra: usize,
    batch: &mut Vec<InputEvent>,
) {
    batch.clear();
    push_coalesced_input(batch, first);
    for _ in 0..max_extra {
        match rx.try_recv() {
            Ok(ev) => push_coalesced_input(batch, ev),
            Err(_) => break,
        }
    }
}

fn push_coalesced_input(batch: &mut Vec<InputEvent>, ev: InputEvent) {
    match (batch.last_mut(), ev) {
        (
            Some(InputEvent::PointerMotionAbs {
                console_idx: prev_c,
                x: px,
                y: py,
                surface_w: pw,
                surface_h: ph,
                delta: pdelta,
            }),
            InputEvent::PointerMotionAbs {
                console_idx,
                x,
                y,
                surface_w,
                surface_h,
                delta,
            },
        ) if *prev_c == console_idx => {
            *px = x;
            *py = y;
            *pw = surface_w;
            *ph = surface_h;
            *pdelta = match (*pdelta, delta) {
                (Some((ax, ay)), Some((bx, by))) => Some((ax + bx, ay + by)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
        (
            Some(InputEvent::PointerMotionRel {
                console_idx: prev_c,
                dx: pdx,
                dy: pdy,
            }),
            InputEvent::PointerMotionRel {
                console_idx,
                dx,
                dy,
            },
        ) if *prev_c == console_idx => {
            *pdx += dx;
            *pdy += dy;
        }
        (_, ev) => batch.push(ev),
    }
}

async fn wait_for_key_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
        None => std::future::pending().await,
    }
}

async fn wait_for_tokio_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Dedicated async input forwarding loop decoupled from the D-Bus frame-reader
/// task so `HID_KEY_GAP` pacing and `display_tx` backpressure never stall video
/// frames or head-of-line block mouse/keyboard input.
#[allow(clippy::too_many_arguments)]
async fn run_dbus_input_loop(
    mut input_state: DBusInputState,
    mut input_rx: mpsc::Receiver<InputEvent>,
    unified_clip_tx: mpsc::Sender<(ClipboardEvent, oneshot::Sender<()>)>,
    gate: Arc<RefreshPumpGate>,
    viewers: ViewerCountFn,
    idle_keepalive: Option<Duration>,
    mut mouse_abs_rx: watch::Receiver<bool>,
    mut stop: watch::Receiver<bool>,
    err_tx: oneshot::Sender<Result<(), String>>,
) -> mpsc::Receiver<InputEvent> {
    let mut err_tx = Some(err_tx);
    let mut batch = Vec::with_capacity(8);
    let mut pending_keys: VecDeque<(u32, bool)> = VecDeque::new();
    let mut next_key_at: Option<Instant> = None;
    let mut last_user_input = tokio::time::Instant::now();
    loop {
        let keepalive_deadline = idle_keepalive.map(|d| last_user_input + d);
        tokio::select! {
            biased;
            _ = stop.changed() => {
                if *stop.borrow() {
                    break;
                }
            }
            Ok(()) = mouse_abs_rx.changed() => {
                let is_abs = *mouse_abs_rx.borrow_and_update();
                input_state.set_mouse_is_absolute(is_abs).await;
            }
            maybe_input = input_rx.recv() => {
                let Some(first) = maybe_input else {
                    if let Some(tx) = err_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                    break;
                };
                last_user_input = tokio::time::Instant::now();
                coalesce_input_batch_into(first, &mut input_rx, 64, &mut batch);
                let mut kick_pump = false;
                let mut fatal = None;
                for ev in batch.drain(..) {
                    if let InputEvent::Clipboard(clip_ev) = ev {
                        // Drain any paced keys queued before this copy so they
                        // never reorder after the clipboard update.
                        while !pending_keys.is_empty() {
                            if let Some(at) = next_key_at {
                                tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await;
                            }
                            match input_state.flush_one_pending_key(&mut pending_keys).await {
                                Ok((kicked, wake_at)) => {
                                    kick_pump |= kicked;
                                    next_key_at = wake_at;
                                }
                                Err(err) => {
                                    fatal = Some(format!("dbus input: {err}"));
                                    break;
                                }
                            }
                        }
                        if fatal.is_some() {
                            break;
                        }
                        let (ack_tx, ack_rx) = oneshot::channel();
                        tokio::select! {
                            biased;
                            _ = stop.changed() => {
                                if *stop.borrow() {
                                    break;
                                }
                            }
                            send_res = timeout(
                                Duration::from_secs(2),
                                unified_clip_tx.send((clip_ev, ack_tx)),
                            ) => {
                                if let Ok(Ok(())) = send_res {
                                    let _ = timeout(Duration::from_millis(250), ack_rx).await;
                                }
                            }
                        }
                        continue;
                    }
                    match input_state.handle_event_nonblocking(ev, &mut pending_keys).await {
                        Ok((kicked, wake_at)) => {
                            kick_pump |= kicked;
                            if pending_keys.is_empty() {
                                next_key_at = None;
                            } else if let Some(at) = wake_at {
                                next_key_at = Some(at);
                            }
                        }
                        Err(err) => {
                            fatal = Some(format!("dbus input: {err}"));
                            break;
                        }
                    }
                }
                if kick_pump {
                    gate.notify_input();
                }
                if let Some(err) = fatal {
                    if let Some(tx) = err_tx.take() {
                        let _ = tx.send(Err(err));
                    }
                    break;
                }
            }
            _ = wait_for_key_deadline(next_key_at) => {
                match input_state.flush_one_pending_key(&mut pending_keys).await {
                    Ok((kicked, wake_at)) => {
                        next_key_at = wake_at;
                        if kicked {
                            gate.notify_input();
                        }
                    }
                    Err(err) => {
                        if let Some(tx) = err_tx.take() {
                            let _ = tx.send(Err(format!("dbus input: {err}")));
                        }
                        break;
                    }
                }
            }
            _ = wait_for_tokio_deadline(input_state.next_resize_nudge_deadline()) => {
                if input_state.flush_due_resize_nudges().await {
                    gate.notify_input();
                }
            }
            _ = wait_for_tokio_deadline(keepalive_deadline) => {
                last_user_input = tokio::time::Instant::now();
                if viewers() > 0
                    && let Err(err) = input_state.send_idle_keepalive_nudge().await
                {
                    debug!(err = %err, "idle keepalive 1px nudge failed");
                }
            }
        }
    }
    input_state.release_all().await;
    input_rx
}

// ---------------------------------------------------------------------------
// FastFrame <-> QEMU D-Bus frame arbitration
// ---------------------------------------------------------------------------

/// How long after the last `FastFrame` frame or transport keepalive QEMU D-Bus
/// frames stay suppressed for that console.
pub const FASTFRAME_FRESH_WINDOW: Duration = Duration::from_millis(1500);
/// Cadence at which an idle D-Bus session re-checks whether it must reclaim a
/// console from a stalled `FastFrame` guest.
pub const FASTFRAME_RECLAIM_TICK: Duration = Duration::from_millis(250);
/// Consoles arbitrated between `FastFrame` and QEMU D-Bus (`Console_0/1`).
const ARBITRATED_CONSOLES: usize = 2;

/// Lock-free per-console record of `FastFrame` display activity, shared by the
/// display forwarder, transport hooks, and QEMU D-Bus listener.
#[derive(Debug)]
pub struct FastFrameActivity {
    epoch: Instant,
    window_ms: u64,
    /// Monotonic ms since `epoch` (+1) of the last frame or keepalive; 0 = released/never.
    last_ms: [AtomicU64; ARBITRATED_CONSOLES],
    /// Number of `FastFrame` frame events seen.
    frames: [AtomicU64; ARBITRATED_CONSOLES],
    /// Set once QEMU D-Bus has (re)attached its own scanout to the surface, so
    /// the `FastFrame` forwarder replays its own scanout before the next update.
    dbus_claimed: [AtomicBool; ARBITRATED_CONSOLES],
    /// Bitmask of consoles (`1 << slot`) with a fresh FastFrame feed.
    fastframe_active_mask: Arc<AtomicU32>,
}

impl FastFrameActivity {
    /// Tracker using the default [`FASTFRAME_FRESH_WINDOW`].
    pub fn new() -> Arc<Self> {
        Self::with_window(FASTFRAME_FRESH_WINDOW)
    }

    /// Tracker with a custom freshness window.
    pub fn with_window(window: Duration) -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            window_ms: u64::try_from(window.as_millis()).unwrap_or(u64::MAX),
            last_ms: [AtomicU64::new(0), AtomicU64::new(0)],
            frames: [AtomicU64::new(0), AtomicU64::new(0)],
            dbus_claimed: [AtomicBool::new(false), AtomicBool::new(false)],
            fastframe_active_mask: Arc::new(AtomicU32::new(0)),
        })
    }

    fn slot(console_idx: u32) -> Option<usize> {
        let i = usize::try_from(console_idx).ok()?;
        (i < ARBITRATED_CONSOLES).then_some(i)
    }

    fn stamp(&self, now: Instant) -> u64 {
        let ms = u64::try_from(now.saturating_duration_since(self.epoch).as_millis())
            .unwrap_or(u64::MAX - 1);
        ms.saturating_add(1)
    }

    fn slot_is_fresh_at(&self, slot: usize, now: Instant) -> bool {
        let last = self.last_ms[slot].load(Ordering::Acquire);
        last != 0 && self.stamp(now).saturating_sub(last) <= self.window_ms
    }

    fn sync_active_flag_at(&self, now: Instant) {
        let mut mask = 0u32;
        for slot in 0..ARBITRATED_CONSOLES {
            if self.slot_is_fresh_at(slot, now) {
                mask |= 1u32 << slot;
            }
        }
        self.fastframe_active_mask.store(mask, Ordering::Release);
    }

    /// Shared per-console cursor-suppression bitmask (`1 << console_idx`) for
    /// the Wayland frontend.
    pub fn active_mask(&self) -> Arc<AtomicU32> {
        Arc::clone(&self.fastframe_active_mask)
    }

    /// Records a `FastFrame` display event on `console_idx` now.
    pub fn mark_frame(&self, console_idx: u32) {
        self.mark_frame_at(console_idx, Instant::now());
    }

    /// Records a `FastFrame` display event on `console_idx` at `now`.
    pub fn mark_frame_at(&self, console_idx: u32, now: Instant) {
        if let Some(i) = Self::slot(console_idx) {
            self.last_ms[i].store(self.stamp(now), Ordering::Release);
            self.frames[i].fetch_add(1, Ordering::AcqRel);
        }
        self.sync_active_flag_at(now);
    }

    /// Refreshes an established `FastFrame` console without counting a new frame.
    pub fn touch_alive(&self, console_idx: u32) {
        self.touch_alive_at(console_idx, Instant::now());
    }

    /// [`Self::touch_alive`] evaluated at `now`.
    pub fn touch_alive_at(&self, console_idx: u32, now: Instant) {
        if let Some(i) = Self::slot(console_idx) {
            let stamp = self.stamp(now);
            let mut last = self.last_ms[i].load(Ordering::Acquire);
            while last != 0 {
                match self.last_ms[i].compare_exchange_weak(
                    last,
                    stamp,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(current) => last = current,
                }
            }
        }
        self.sync_active_flag_at(now);
    }

    /// Immediately ends freshness so the next D-Bus reclaim tick can resume QEMU.
    pub fn release(&self, console_idx: u32) {
        if let Some(i) = Self::slot(console_idx) {
            self.last_ms[i].store(0, Ordering::Release);
        }
        self.sync_active_flag_at(Instant::now());
    }

    /// True while `FastFrame` frame or keepalive activity is within the window.
    pub fn is_fresh(&self, console_idx: u32) -> bool {
        self.is_fresh_at(console_idx, Instant::now())
    }

    /// [`Self::is_fresh`] evaluated at `now`.
    pub fn is_fresh_at(&self, console_idx: u32, now: Instant) -> bool {
        self.sync_active_flag_at(now);
        Self::slot(console_idx).is_some_and(|slot| self.slot_is_fresh_at(slot, now))
    }

    /// Total `FastFrame` frame events seen on `console_idx`.
    pub fn frame_count(&self, console_idx: u32) -> u64 {
        Self::slot(console_idx).map_or(0, |i| self.frames[i].load(Ordering::Acquire))
    }

    /// Notes that QEMU D-Bus attached its own scanout on `console_idx`.
    pub fn note_dbus_claim(&self, console_idx: u32) {
        if let Some(i) = Self::slot(console_idx) {
            self.dbus_claimed[i].store(true, Ordering::Release);
        }
    }

    /// Consumes the "QEMU D-Bus attached its scanout" flag for `console_idx`.
    pub fn take_dbus_claim(&self, console_idx: u32) -> bool {
        Self::slot(console_idx).is_some_and(|i| self.dbus_claimed[i].swap(false, Ordering::AcqRel))
    }
}

/// `FastFrame` hooks handed to [`run_dbus_display_loop`] when
/// `FASTFRAME_LISTEN` / `FASTFRAME_SHM_PATH` is set.
#[derive(Debug, Clone)]
pub struct FastFrameLink {
    /// Shared activity tracker driving D-Bus frame suppression.
    pub activity: Arc<FastFrameActivity>,
    /// `(console_idx, width, height)` mirror of `InputEvent::Resize` to the
    /// `FastFrame` guest (`ResizeCmd`); D-Bus `SetUIInfo` still runs too.
    pub resize_tx: Option<mpsc::Sender<(u32, u32, u32)>>,
}

/// Console index of a frame-carrying [`DisplayEvent`] (`None` for cursor events).
pub fn frame_event_console(ev: &DisplayEvent) -> Option<u32> {
    match ev {
        DisplayEvent::ScanoutMap { console_idx, .. }
        | DisplayEvent::UpdateMap { console_idx, .. }
        | DisplayEvent::ScanoutInline { console_idx, .. }
        | DisplayEvent::UpdateInline { console_idx, .. }
        | DisplayEvent::ScanoutDmabuf { console_idx, .. }
        | DisplayEvent::UpdateDmabuf { console_idx, .. }
        | DisplayEvent::Disable { console_idx } => Some(*console_idx),
        DisplayEvent::CursorDefine { .. } | DisplayEvent::CursorPos { .. } => None,
    }
}

/// True for events that replace a console's active surface buffer.
pub fn is_scanout_event(ev: &DisplayEvent) -> bool {
    matches!(
        ev,
        DisplayEvent::ScanoutMap { .. }
            | DisplayEvent::ScanoutInline { .. }
            | DisplayEvent::ScanoutDmabuf { .. }
            | DisplayEvent::Disable { .. }
    )
}

#[derive(Debug)]
enum CachedScanout {
    Map {
        fd: OwnedFd,
        backing_id: (u64, u64),
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
    },
    Inline {
        width: u32,
        height: u32,
        stride: u32,
        pixman_format: u32,
        data: Vec<u8>,
    },
    Dmabuf {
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
    Disabled,
}

/// Remembers the latest scanout of one console so it can be re-attached after
/// the other frame source owned the surface. Shared-memory / DMA-BUF scanouts
/// are cached as duplicated fds (live pixels, no copy); inline scanouts keep a
/// shadow buffer that inline updates are applied to.
#[derive(Debug)]
pub struct FrameReplayCache {
    console_idx: u32,
    scanout: Option<CachedScanout>,
}

impl FrameReplayCache {
    pub fn new(console_idx: u32) -> Self {
        Self {
            console_idx,
            scanout: None,
        }
    }

    /// True when nothing can be replayed.
    pub fn is_empty(&self) -> bool {
        self.scanout.is_none()
    }

    /// Records an event that is being forwarded (duplicates fds / copies
    /// inline pixels into the reused shadow buffer).
    pub fn observe(&mut self, ev: &DisplayEvent) {
        match ev {
            DisplayEvent::ScanoutMap {
                fd,
                backing_id,
                offset,
                width,
                height,
                stride,
                pixman_format,
                ..
            } => {
                self.scanout = fd.try_clone().ok().map(|fd| CachedScanout::Map {
                    fd,
                    backing_id: *backing_id,
                    offset: *offset,
                    width: *width,
                    height: *height,
                    stride: *stride,
                    pixman_format: *pixman_format,
                });
            }
            DisplayEvent::ScanoutInline {
                width,
                height,
                stride,
                pixman_format,
                data,
                ..
            } => {
                let mut buf = match self.scanout.take() {
                    Some(CachedScanout::Inline { data: old, .. }) => old,
                    _ => Vec::new(),
                };
                buf.clear();
                buf.resize(data.len(), 0);
                buf.copy_from_slice(data);
                self.scanout = Some(CachedScanout::Inline {
                    width: *width,
                    height: *height,
                    stride: *stride,
                    pixman_format: *pixman_format,
                    data: buf,
                });
            }
            DisplayEvent::ScanoutDmabuf {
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
                ..
            } => {
                self.scanout = fds
                    .iter()
                    .map(OwnedFd::try_clone)
                    .collect::<std::io::Result<Vec<_>>>()
                    .ok()
                    .map(|fds| CachedScanout::Dmabuf {
                        fds,
                        offsets: offsets.clone(),
                        strides: strides.clone(),
                        x: *x,
                        y: *y,
                        width: *width,
                        height: *height,
                        backing_width: *backing_width,
                        backing_height: *backing_height,
                        fourcc: *fourcc,
                        modifier: *modifier,
                        y0_top: *y0_top,
                    });
            }
            DisplayEvent::UpdateInline {
                x,
                y,
                width,
                height,
                stride,
                pixman_format,
                data,
                ..
            } => self.apply_inline_update(*x, *y, *width, *height, *stride, *pixman_format, data),
            DisplayEvent::Disable { .. } => self.scanout = Some(CachedScanout::Disabled),
            DisplayEvent::UpdateMap { .. }
            | DisplayEvent::UpdateDmabuf { .. }
            | DisplayEvent::CursorDefine { .. }
            | DisplayEvent::CursorPos { .. } => {}
        }
    }

    /// Records a suppressed (not forwarded) event by value, without copies.
    pub fn absorb(&mut self, ev: DisplayEvent) {
        match ev {
            DisplayEvent::ScanoutMap {
                fd,
                backing_id,
                offset,
                width,
                height,
                stride,
                pixman_format,
                ..
            } => {
                self.scanout = Some(CachedScanout::Map {
                    fd,
                    backing_id,
                    offset,
                    width,
                    height,
                    stride,
                    pixman_format,
                });
            }
            DisplayEvent::ScanoutInline {
                width,
                height,
                stride,
                pixman_format,
                data,
                ..
            } => {
                self.scanout = Some(CachedScanout::Inline {
                    width,
                    height,
                    stride,
                    pixman_format,
                    data,
                });
            }
            DisplayEvent::ScanoutDmabuf {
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
                ..
            } => {
                self.scanout = Some(CachedScanout::Dmabuf {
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
                });
            }
            other => self.observe(&other),
        }
    }

    /// Re-creates the cached scanout as a fresh [`DisplayEvent`].
    pub fn replay(&self) -> Option<DisplayEvent> {
        let console_idx = self.console_idx;
        Some(match self.scanout.as_ref()? {
            CachedScanout::Map {
                fd,
                backing_id,
                offset,
                width,
                height,
                stride,
                pixman_format,
            } => DisplayEvent::ScanoutMap {
                console_idx,
                fd: fd.try_clone().ok()?,
                backing_id: *backing_id,
                offset: *offset,
                width: *width,
                height: *height,
                stride: *stride,
                pixman_format: *pixman_format,
                damage: None,
                lease: None,
            },
            CachedScanout::Inline {
                width,
                height,
                stride,
                pixman_format,
                data,
            } => DisplayEvent::ScanoutInline {
                console_idx,
                width: *width,
                height: *height,
                stride: *stride,
                pixman_format: *pixman_format,
                data: data.clone(),
            },
            CachedScanout::Dmabuf {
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
            } => DisplayEvent::ScanoutDmabuf {
                console_idx,
                fds: fds
                    .iter()
                    .map(OwnedFd::try_clone)
                    .collect::<std::io::Result<Vec<_>>>()
                    .ok()?,
                offsets: offsets.clone(),
                strides: strides.clone(),
                x: *x,
                y: *y,
                width: *width,
                height: *height,
                backing_width: *backing_width,
                backing_height: *backing_height,
                fourcc: *fourcc,
                modifier: *modifier,
                y0_top: *y0_top,
            },
            CachedScanout::Disabled => DisplayEvent::Disable { console_idx },
        })
    }

    /// Blits an inline dirty rectangle (4 bytes/pixel) into the shadow
    /// buffer; a format mismatch invalidates the shadow instead.
    #[allow(clippy::too_many_arguments)]
    fn apply_inline_update(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        src_stride: u32,
        fmt: u32,
        src: &[u8],
    ) {
        let Some(CachedScanout::Inline {
            width,
            height,
            stride,
            pixman_format,
            data,
        }) = self.scanout.as_mut()
        else {
            return;
        };
        if *pixman_format != fmt {
            self.scanout = None;
            return;
        }
        let (x, y) = (i64::from(x), i64::from(y));
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + i64::from(w)).min(i64::from(*width));
        let y1 = (y + i64::from(h)).min(i64::from(*height));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        // Use checked arithmetic so malformed QEMU geometry/strides can never
        // overflow usize in debug or wrap in release.
        let Some(row_bytes) = usize::try_from(x1 - x0).ok().and_then(|n| n.checked_mul(4)) else {
            return;
        };
        let src_stride = src_stride as usize;
        let dst_stride = *stride as usize;
        let Some(src_y_off) = usize::try_from(y0 - y)
            .ok()
            .and_then(|dy| dy.checked_mul(src_stride))
        else {
            return;
        };
        let Some(src_x_off) = usize::try_from(x0 - x)
            .ok()
            .and_then(|dx| dx.checked_mul(4))
        else {
            return;
        };
        let Some(src_base) = src_y_off.checked_add(src_x_off) else {
            return;
        };
        let Some(dst_x_off) = usize::try_from(x0).ok().and_then(|dx| dx.checked_mul(4)) else {
            return;
        };
        let Ok(rows) = usize::try_from(y1 - y0) else {
            return;
        };
        for row in 0..rows {
            let Some(s) = row
                .checked_mul(src_stride)
                .and_then(|off| src_base.checked_add(off))
            else {
                break;
            };
            let Some(s_end) = s.checked_add(row_bytes) else {
                break;
            };
            let Some(d) = (y0 as usize)
                .checked_add(row)
                .and_then(|ry| ry.checked_mul(dst_stride))
                .and_then(|off| off.checked_add(dst_x_off))
            else {
                break;
            };
            let Some(d_end) = d.checked_add(row_bytes) else {
                break;
            };
            let (Some(src_row), Some(dst_row)) = (src.get(s..s_end), data.get_mut(d..d_end)) else {
                break;
            };
            dst_row.copy_from_slice(src_row);
        }
    }
}

/// Events to emit after routing one D-Bus frame event through
/// [`DbusFrameArbiter::route_at`].
#[derive(Debug, Default)]
pub struct ArbiterRoute {
    /// Cached D-Bus scanout to re-attach first (surface reclaimed from `FastFrame`).
    pub replay: Option<DisplayEvent>,
    /// The original event, unless suppressed.
    pub forward: Option<DisplayEvent>,
    /// D-Bus attached its own scanout (notify the `FastFrame` forwarder).
    pub claim: bool,
    /// D-Bus just resumed after a suppression period.
    pub resumed: bool,
}

/// Per-console QEMU D-Bus side of the `FastFrame` arbitration: suppresses
/// D-Bus scanouts/updates while `FastFrame` is fresh (caching the latest
/// scanout), and re-attaches that scanout once `FastFrame` goes stale.
#[derive(Debug)]
pub struct DbusFrameArbiter {
    console_idx: u32,
    activity: Arc<FastFrameActivity>,
    cache: FrameReplayCache,
    /// `FastFrame` frame count when D-Bus last attached its scanout; any newer
    /// `FastFrame` frame means `FastFrame` owns the surface.
    claimed_frames: u64,
    suppressing: bool,
}

impl DbusFrameArbiter {
    pub fn new(console_idx: u32, activity: Arc<FastFrameActivity>) -> Self {
        let claimed_frames = activity.frame_count(console_idx);
        Self {
            console_idx,
            activity,
            cache: FrameReplayCache::new(console_idx),
            claimed_frames,
            suppressing: false,
        }
    }

    /// True while this arbiter is holding back D-Bus frames.
    pub fn is_suppressing(&self) -> bool {
        self.suppressing
    }

    fn set_suppressing(&mut self, on: bool) -> bool {
        if self.suppressing == on {
            return false;
        }
        self.suppressing = on;
        if on {
            info!(
                console_idx = self.console_idx,
                "FastFrame guest frames active; suppressing QEMU D-Bus frames"
            );
        } else {
            info!(
                console_idx = self.console_idx,
                "FastFrame idle; resuming QEMU D-Bus frames"
            );
        }
        true
    }

    /// Routes one D-Bus frame event at `now`.
    pub fn route_at(&mut self, ev: DisplayEvent, now: Instant) -> ArbiterRoute {
        // Read the frame count BEFORE the freshness check so a racing
        // FastFrame frame always reads as "FastFrame owns the surface".
        let frames = self.activity.frame_count(self.console_idx);
        if self.activity.is_fresh_at(self.console_idx, now) {
            self.set_suppressing(true);
            self.cache.absorb(ev);
            return ArbiterRoute::default();
        }
        let resumed = self.set_suppressing(false);
        let fastframe_owns = frames != self.claimed_frames;
        let scanout = is_scanout_event(&ev);
        let replay = if fastframe_owns && !scanout {
            self.cache.replay()
        } else {
            None
        };
        let claim = scanout || replay.is_some();
        if claim {
            self.claimed_frames = frames;
        } else if fastframe_owns {
            // Nothing to re-attach: an update would land on FastFrame's buffer.
            self.cache.observe(&ev);
            return ArbiterRoute {
                resumed,
                ..ArbiterRoute::default()
            };
        }
        self.cache.observe(&ev);
        ArbiterRoute {
            replay,
            forward: Some(ev),
            claim,
            resumed,
        }
    }

    /// Re-attaches the cached D-Bus scanout once `FastFrame` has gone stale on
    /// a console it still owns (QEMU may be idle and send nothing new).
    pub fn reclaim_at(&mut self, now: Instant) -> Option<DisplayEvent> {
        let frames = self.activity.frame_count(self.console_idx);
        if frames == self.claimed_frames || self.activity.is_fresh_at(self.console_idx, now) {
            return None;
        }
        let ev = self.cache.replay()?;
        self.claimed_frames = frames;
        self.set_suppressing(false);
        Some(ev)
    }

    async fn emit(&self, display_tx: &DisplaySender, gate: &RefreshPumpGate, route: ArbiterRoute) {
        if route.resumed {
            // Ask QEMU for fresh pixels now that its frames are visible again.
            gate.notify_dirty();
        }
        if let Some(ev) = route.replay {
            let _ = display_tx.send(ev).await;
        }
        if let Some(ev) = route.forward {
            let _ = display_tx.send(ev).await;
        }
        // Flag AFTER enqueueing so the FastFrame forwarder's next update is
        // always ordered behind our scanout and re-attaches its own first.
        if route.claim {
            self.activity.note_dbus_claim(self.console_idx);
        }
    }

    async fn reclaim_and_emit(
        &mut self,
        display_tx: &DisplaySender,
        gate: &RefreshPumpGate,
        automation: Option<&mut DisplayAutomationTap>,
    ) {
        if let Some(ev) = self.reclaim_at(Instant::now()) {
            if let Some(tap) = automation {
                tap.observe(&ev);
            }
            self.emit(
                display_tx,
                gate,
                ArbiterRoute {
                    forward: Some(ev),
                    claim: true,
                    resumed: true,
                    ..ArbiterRoute::default()
                },
            )
            .await;
        }
    }
}

/// Sends a D-Bus frame event, through the `FastFrame` arbiter when enabled.
async fn emit_frame(
    display_tx: &DisplaySender,
    arbiter: &mut Option<&mut DbusFrameArbiter>,
    automation: &mut Option<&mut DisplayAutomationTap>,
    gate: &RefreshPumpGate,
    ev: DisplayEvent,
) {
    match arbiter.as_deref_mut() {
        None => {
            if let Some(tap) = automation.as_deref_mut() {
                tap.observe(&ev);
            }
            let _ = display_tx.send(ev).await;
        }
        Some(arb) => {
            let route = arb.route_at(ev, Instant::now());
            if let Some(tap) = automation.as_deref_mut() {
                if let Some(ev) = route.replay.as_ref() {
                    tap.observe(ev);
                }
                if let Some(ev) = route.forward.as_ref() {
                    tap.observe(ev);
                }
            }
            arb.emit(display_tx, gate, route).await;
        }
    }
}

/// Forwards `FastFrame` display events to the Wayland surface, stamping
/// [`FastFrameActivity`] and re-attaching the last `FastFrame` scanout before
/// an update whenever QEMU D-Bus re-attached its own scanout in between (the
/// surface ignores inline updates on a non-inline buffer). Returns when the
/// `FastFrame` side closes or the surface consumer is gone.
pub async fn run_fastframe_display_forwarder(
    mut from_fastframe: mpsc::Receiver<DisplayEvent>,
    display_tx: impl Into<DisplaySender>,
    activity: Arc<FastFrameActivity>,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
) {
    let display_tx = display_tx.into();
    let mut caches = [FrameReplayCache::new(0), FrameReplayCache::new(1)];
    let mut automation = automation_hub.map(|hub| DisplayAutomationTap::new_demand_driven(hub, 0));
    while let Some(ev) = from_fastframe.recv().await {
        if let Some(console_idx) = frame_event_console(&ev)
            && let Some(cache) = usize::try_from(console_idx)
                .ok()
                .and_then(|i| caches.get_mut(i))
        {
            activity.mark_frame(console_idx);
            if activity.take_dbus_claim(console_idx)
                && !is_scanout_event(&ev)
                && let Some(replay) = cache.replay()
            {
                if let Some(tap) = automation.as_mut() {
                    tap.observe(&replay);
                }
                if display_tx.send(replay).await.is_err() {
                    return;
                }
            }
            cache.observe(&ev);
        }
        if let Some(tap) = automation.as_mut() {
            tap.observe(&ev);
        }
        if display_tx.send(ev).await.is_err() {
            return;
        }
    }
}

/// Runs the resilient QEMU D-Bus display capture + input loop until `shutdown`.
#[allow(clippy::too_many_arguments)]
pub async fn run_dbus_display_loop(
    cfg: Config,
    display_tx: impl Into<DisplaySender>,
    mut input_rx: mpsc::Receiver<InputEvent>,
    audio_queue: Option<Arc<PcmDropOldestQueue>>,
    mic_ring: Option<Arc<MicRingBuffer>>,
    mut clipboard: Option<DbusClipboardChannels>,
    viewers: ViewerCountFn,
    usb_mouse: Option<UsbRedirMouseHandle>,
    usb_input: Option<Arc<UsbRedirInput>>,
    fastframe: Option<FastFrameLink>,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    serial_manager: Option<Arc<SerialConsoleManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    shared_qmp: Option<Arc<SharedQmp>>,
    dmabuf_available: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let display_tx = display_tx.into();
    let mut backoff = Duration::from_secs(1);
    while !*shutdown.borrow() {
        let started = Instant::now();
        let (outcome, returned_rx) = run_dbus_session(
            &cfg,
            &display_tx,
            input_rx,
            audio_queue.as_ref(),
            mic_ring.as_ref(),
            clipboard.as_mut(),
            Arc::clone(&viewers),
            usb_mouse.clone(),
            usb_input.clone(),
            fastframe.as_ref(),
            automation_hub.clone(),
            serial_manager.clone(),
            checkpoints.clone(),
            shared_qmp.clone(),
            &dmabuf_available,
            shutdown.clone(),
        )
        .await;
        if let Some(ckpt) = checkpoints.as_ref() {
            ckpt.set_qmp(None).await;
        }
        if let Some(sq) = shared_qmp.as_ref() {
            sq.set(None).await;
        }
        input_rx = returned_rx;
        match outcome {
            Ok(()) => return,
            Err(err) => {
                if *shutdown.borrow() {
                    return;
                }
                if started.elapsed() > Duration::from_secs(10) {
                    backoff = Duration::from_secs(1);
                }
                warn!(
                    err = %err,
                    retry_in_secs = backoff.as_secs(),
                    "dbus display session ended — reconnecting"
                );
                tokio::select! {
                    _ = sleep(backoff) => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return;
                        }
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }
}

const SECONDARY_CONSOLE_RETRY_MAX: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct SecondaryConsoleRecovery {
    next_delay: Duration,
}

impl Default for SecondaryConsoleRecovery {
    fn default() -> Self {
        Self {
            next_delay: Duration::from_secs(1),
        }
    }
}

impl SecondaryConsoleRecovery {
    fn connected(&mut self) {
        self.next_delay = Duration::from_secs(1);
    }

    fn disconnected(&mut self) -> Duration {
        let delay = self.next_delay;
        self.next_delay = (self.next_delay * 2).min(SECONDARY_CONSOLE_RETRY_MAX);
        delay
    }
}

async fn disable_secondary_console(display_tx: &DisplaySender) -> Result<(), String> {
    display_tx
        .send(DisplayEvent::Disable { console_idx: 1 })
        .await
        .map_err(|_| "display consumer closed during Console_1 disable".to_string())
}

fn spawn_secondary_console_registration(
    client: Arc<Mutex<DBusWriter>>,
    keyring_dir: String,
    bg_tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) -> oneshot::Receiver<Option<DBusConn>> {
    let (tx, rx) = oneshot::channel();
    bg_tasks.retain(|task| !task.is_finished());
    bg_tasks.push(tokio::spawn(async move {
        let conn = register_secondary_console_async(client, keyring_dir).await;
        let _ = tx.send(conn);
    }));
    rx
}

#[allow(clippy::too_many_arguments)]
async fn run_dbus_session(
    cfg: &Config,
    display_tx: &DisplaySender,
    input_rx: mpsc::Receiver<InputEvent>,
    audio_queue: Option<&Arc<PcmDropOldestQueue>>,
    mic_ring: Option<&Arc<MicRingBuffer>>,
    mut clipboard: Option<&mut DbusClipboardChannels>,
    viewers: ViewerCountFn,
    usb_mouse: Option<UsbRedirMouseHandle>,
    usb_input: Option<Arc<UsbRedirInput>>,
    fastframe: Option<&FastFrameLink>,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    serial_manager: Option<Arc<SerialConsoleManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    shared_qmp: Option<Arc<SharedQmp>>,
    dmabuf_available: &Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) -> (Result<(), String>, mpsc::Receiver<InputEvent>) {
    let qmp = match QmpClient::connect(&cfg.qmp_socket).await {
        Ok(q) => Arc::new(q),
        Err(e) => return (Err(e), input_rx),
    };
    if let Some(ckpt) = checkpoints.as_ref() {
        ckpt.set_qmp(Some(Arc::clone(&qmp))).await;
    }
    if let Some(sq) = shared_qmp.as_ref() {
        sq.set(Some(Arc::clone(&qmp))).await;
    }

    // 1. Hand over display p2p socketpair via QMP getfd + add_client @dbus-display.
    let (our_display, qemu_display) = match unix_socketpair_handover() {
        Ok(pair) => pair,
        Err(e) => return (Err(e), input_rx),
    };
    if let Err(e) = qmp.getfd("display", qemu_display.as_fd()).await {
        return (Err(e), input_rx);
    }
    drop(qemu_display);
    if let Err(e) = qmp.add_dbus_display("display").await {
        return (Err(e), input_rx);
    }

    let mut client = match DBusConn::connect(our_display, true, &cfg.dbus_keyring_dir).await {
        Ok(c) => c,
        Err(e) => return (Err(e), input_rx),
    };

    // 2. Optional xHCI USB tablet heal + fast FD-free D-Bus probes + native
    // `org.qemu.usbredir` D-Bus chardev attachment BEFORE `Console_0.RegisterListener`!
    // Once `RegisterListener` runs, QEMU's main loop synchronously blocks on
    // `listener.Properties.GetAll` until our `tokio::select!` loop begins
    // servicing `listener`, so probing/registering first while QEMU's main loop
    // is idle avoids any 1-second deadlock.
    if cfg.heal_xhci_tablet {
        qmp.ensure_xhci_tablet().await;
    }
    let mouse_is_absolute = probe_mouse_is_absolute(&mut client).await;
    let multitouch_max_slots = probe_multitouch_max_slots(&mut client).await;
    if let Some(hub) = automation_hub.as_ref() {
        hub.set_multitouch_max_slots(multitouch_max_slots);
    }
    let extra_console_ids = if cfg.enable_second_screen {
        let vm_ids = probe_vm_console_ids(&mut client).await;
        let fallback_c1 = if vm_ids.is_none() {
            probe_console_exists(&mut client, DBUS_CONSOLE_1_OBJ).await
        } else {
            false
        };
        let ids = resolve_extra_console_ids(true, vm_ids, fallback_c1);
        if ids.is_empty() {
            warn!(
                "ENABLE_SECOND_SCREEN=1 but QEMU did not export any secondary consoles (start QEMU with max_outputs>=2)"
            );
        }
        ids
    } else {
        Vec::new()
    };
    let has_console_1 = extra_console_ids.contains(&1);

    let static_specs =
        parse_socket_specs(&cfg.usbredir_socket, cfg.usbredir_device).unwrap_or_default();
    let static_has_composite = cfg.usbredir_input_socket.is_some();
    let (session_stop_tx, session_stop_rx) = watch::channel(false);
    let mut dbus_usb_rt = UsbRedirRuntime {
        mouse: usb_mouse.clone(),
        input: usb_input.clone(),
        hid_keyboard: static_has_composite || static_specs.iter().any(|s| s.device.has_keyboard()),
        hid_tablet: static_has_composite || static_specs.iter().any(|s| s.device.has_tablet()),
        hid_mouse: static_has_composite
            || static_specs
                .iter()
                .any(|s| s.device.has_hid_input() && s.device.has_mouse()),
        ..UsbRedirRuntime::default()
    };
    // Channel for post-split `org.qemu.Display1.Chardev.Register(h)` reconnects
    // (used when `com.redhat.spice.0` hits EOF during guest reboot / vdagent restart).
    type ChardevRegReq = (
        String,
        oneshot::Sender<Result<tokio::net::UnixStream, String>>,
    );
    let (chardev_reg_tx, mut chardev_reg_rx) = mpsc::channel::<ChardevRegReq>(4);
    let mut pending_chardev_regs: HashMap<
        u32,
        (
            tokio::net::UnixStream,
            oneshot::Sender<Result<tokio::net::UnixStream, String>>,
        ),
    > = HashMap::new();
    type ChardevBreakReq = (String, oneshot::Sender<Result<(), String>>);
    let (chardev_break_tx, mut chardev_break_rx) = mpsc::channel::<ChardevBreakReq>(4);
    let mut pending_chardev_breaks: HashMap<u32, oneshot::Sender<Result<(), String>>> =
        HashMap::new();
    let mut vdagent_fallback_rx: Option<oneshot::Receiver<()>> = None;

    let mut dbus_usb_attached = 0usize;
    let mut vdagent_clip_tx: Option<mpsc::Sender<ClipboardEvent>> = None;
    let mut vdagent_mon_tx: Option<watch::Sender<Vec<VdAgentMonitorConfig>>> = None;
    match discover_managed_chardevs(&mut client, Duration::from_millis(500)).await {
        Ok(chardevs) if !chardevs.is_empty() => {
            let static_has_gamepad = static_specs.iter().any(|s| s.device.has_gamepad());
            let static_has_webcam = static_specs.iter().any(|s| s.device.has_webcam());
            let eligible: Vec<_> = chardevs
                .iter()
                .filter(|info| is_usbredir_chardev(&info.name))
                .filter(|info| {
                    let dev = infer_usbredir_device(info, cfg.usbredir_device);
                    !(dev.has_gamepad() && static_has_gamepad
                        || dev.has_webcam() && static_has_webcam)
                })
                .cloned()
                .collect();
            dbus_usb_attached = attach_usbredir_chardevs_into(
                &eligible,
                &mut client,
                Duration::from_secs(1),
                cfg.usbredir_device,
                &cfg.usbredir_profile,
                None,
                session_stop_rx.clone(),
                &mut dbus_usb_rt,
            )
            .await;
            if dbus_usb_attached > 0 {
                spawn_webcam_feeder_from_config(cfg, &mut dbus_usb_rt, session_stop_rx.clone());
                spawn_gamepad_and_rumble_feeders_from_config(
                    cfg,
                    &mut dbus_usb_rt,
                    session_stop_rx.clone(),
                );
            }
            let want_vdagent = cfg.vdagent_file_xfer_dir.is_some()
                || (cfg.qemu_dbus_clipboard && clipboard.is_some())
                || cfg.qemu_dbus_resize
                || automation_hub.is_some();
            if want_vdagent
                && let Some(spice_info) = chardevs
                    .iter()
                    .find(|info| info.name == DBUS_SPICE_VDAGENT_NAME && info.owner.is_empty())
            {
                match register_chardev_stream(
                    &mut client,
                    &spice_info.object_path,
                    Duration::from_secs(1),
                )
                .await
                {
                    Ok(stream) => {
                        let vd_clip = if (cfg.qemu_dbus_clipboard && clipboard.is_some())
                            || automation_hub.is_some()
                        {
                            let (tx, rx) = mpsc::channel(16);
                            if let Some(hub) = automation_hub.as_ref() {
                                hub.set_clipboard_tx(Some(tx.clone()));
                            }
                            vdagent_clip_tx = Some(tx);
                            let (to_wayland, sync_gate) = match clipboard.as_ref() {
                                Some(ch) => (ch.to_wayland.clone(), ch.sync_gate.clone()),
                                None => (mpsc::channel(1).0, None),
                            };
                            Some(VdAgentClipboardChannels {
                                from_wayland: rx,
                                to_wayland,
                                sync_gate,
                            })
                        } else {
                            None
                        };
                        let vd_mon_rx = if cfg.qemu_dbus_resize {
                            let (tx, rx) = watch::channel(Vec::new());
                            vdagent_mon_tx = Some(tx);
                            Some(rx)
                        } else {
                            None
                        };
                        let mut vd_cfg = VdAgentSessionConfig {
                            upload_dir: cfg
                                .vdagent_file_xfer_dir
                                .as_ref()
                                .map(std::path::PathBuf::from),
                            clipboard: vd_clip,
                            monitors_rx: vd_mon_rx,
                            automation_hub: automation_hub.clone(),
                        };
                        let mut sd = session_stop_rx.clone();
                        let clear_hub = automation_hub.clone();
                        let spice_obj_path = spice_info.object_path.clone();
                        let reg_tx = chardev_reg_tx.clone();
                        let (fb_tx, fb_rx) = oneshot::channel::<()>();
                        vdagent_fallback_rx = Some(fb_rx);
                        dbus_usb_rt.tasks.push(tokio::spawn(async move {
                            let mut cur_stream = Some(stream);
                            let mut clip_state = VdAgentClipboardState::default();
                            let mut backoff = Duration::from_millis(250);
                            while let Some(active_stream) = cur_stream.take() {
                                let res = run_vdagent_session_reusable(
                                    active_stream,
                                    &mut vd_cfg,
                                    &mut clip_state,
                                    CAPS_REANNOUNCE_INTERVAL,
                                    &mut sd,
                                )
                                .await;
                                if *sd.borrow() {
                                    break;
                                }
                                warn!(
                                    object_path = %spice_obj_path,
                                    result = ?res,
                                    backoff_ms = backoff.as_millis(),
                                    "com.redhat.spice.0 vdagent stream closed — reconnecting"
                                );
                                loop {
                                    tokio::select! {
                                        _ = sleep(backoff) => {}
                                        _ = sd.changed() => {
                                            if *sd.borrow() {
                                                break;
                                            }
                                        }
                                    }
                                    if *sd.borrow() {
                                        break;
                                    }
                                    let (reply_tx, reply_rx) = oneshot::channel();
                                    if reg_tx.send((spice_obj_path.clone(), reply_tx)).await.is_err()
                                    {
                                        let _ = fb_tx.send(());
                                        if let Some(hub) = clear_hub {
                                            hub.set_clipboard_tx(None);
                                        }
                                        return;
                                    }
                                    let reg_res = tokio::select! {
                                        r = timeout(Duration::from_secs(5), reply_rx) => match r {
                                            Ok(Ok(inner)) => inner,
                                            Ok(Err(_)) => Err("chardev register responder dropped".into()),
                                            Err(_) => Err("chardev register timed out".into()),
                                        },
                                        _ = sd.changed() => {
                                            if *sd.borrow() {
                                                break;
                                            }
                                            continue;
                                        }
                                    };
                                    match reg_res {
                                        Ok(next_stream) => {
                                            info!(
                                                object_path = %spice_obj_path,
                                                "com.redhat.spice.0 vdagent stream reconnected"
                                            );
                                            cur_stream = Some(next_stream);
                                            backoff = Duration::from_millis(250);
                                            break;
                                        }
                                        Err(err)
                                            if err.contains("UnknownObject")
                                                || err.contains("UnknownMethod") =>
                                        {
                                            warn!(
                                                object_path = %spice_obj_path,
                                                err = %err,
                                                "com.redhat.spice.0 chardev disappeared — signaling DBusClipboard fallback"
                                            );
                                            let _ = fb_tx.send(());
                                            if let Some(hub) = clear_hub {
                                                hub.set_clipboard_tx(None);
                                            }
                                            return;
                                        }
                                        Err(err) => {
                                            warn!(
                                                object_path = %spice_obj_path,
                                                err = %err,
                                                backoff_ms = backoff.as_millis(),
                                                "com.redhat.spice.0 reconnect failed — retrying"
                                            );
                                            backoff = (backoff * 2).min(Duration::from_secs(5));
                                        }
                                    }
                                }
                                if *sd.borrow() {
                                    break;
                                }
                            }
                            if let Some(hub) = clear_hub {
                                hub.set_clipboard_tx(None);
                            }
                        }));
                    }
                    Err(err) => {
                        warn!(
                            object_path = %spice_info.object_path,
                            err = %err,
                            "failed to register com.redhat.spice.0 D-Bus chardev"
                        );
                    }
                }
            }
            if let Some(serial_mgr) = serial_manager.as_ref()
                && let Some(serial_info) = select_serial_console_chardev(&chardevs)
            {
                match register_chardev_stream(
                    &mut client,
                    &serial_info.object_path,
                    Duration::from_secs(1),
                )
                .await
                {
                    Ok(stream) => {
                        let serial_mgr = Arc::clone(serial_mgr);
                        let serial_obj_path = serial_info.object_path.clone();
                        let serial_name = serial_info.name.clone();
                        let reg_tx = chardev_reg_tx.clone();
                        let raw_break_tx = chardev_break_tx.clone();
                        let mut sd = session_stop_rx.clone();
                        dbus_usb_rt.tasks.push(tokio::spawn(async move {
                            let (break_tx, mut break_rx): (
                                BreakSender,
                                mpsc::Receiver<oneshot::Sender<Result<(), String>>>,
                            ) = mpsc::channel(4);
                            let break_obj = serial_obj_path.clone();
                            let break_fwd = tokio::spawn(async move {
                                while let Some(reply_tx) = break_rx.recv().await {
                                    if raw_break_tx.send((break_obj.clone(), reply_tx)).await.is_err()
                                    {
                                        break;
                                    }
                                }
                            });
                            let mut cur_stream = Some(stream);
                            let mut backoff = Duration::from_millis(250);
                            while let Some(active_stream) = cur_stream.take() {
                                let res = serial_mgr
                                    .run_session(
                                        serial_name.clone(),
                                        active_stream,
                                        Some(break_tx.clone()),
                                        &mut sd,
                                    )
                                    .await;
                                if *sd.borrow() {
                                    break;
                                }
                                warn!(
                                    object_path = %serial_obj_path,
                                    name = %serial_name,
                                    result = ?res,
                                    backoff_ms = backoff.as_millis(),
                                    "D-Bus serial console stream closed — reconnecting"
                                );
                                loop {
                                    tokio::select! {
                                        _ = sleep(backoff) => {}
                                        _ = sd.changed() => {
                                            if *sd.borrow() {
                                                break;
                                            }
                                        }
                                    }
                                    if *sd.borrow() {
                                        break;
                                    }
                                    let (reply_tx, reply_rx) = oneshot::channel();
                                    if reg_tx.send((serial_obj_path.clone(), reply_tx)).await.is_err()
                                    {
                                        break_fwd.abort();
                                        return;
                                    }
                                    let reg_res = tokio::select! {
                                        r = timeout(Duration::from_secs(5), reply_rx) => match r {
                                            Ok(Ok(inner)) => inner,
                                            Ok(Err(_)) => Err("chardev register responder dropped".into()),
                                            Err(_) => Err("chardev register timed out".into()),
                                        },
                                        _ = sd.changed() => {
                                            if *sd.borrow() {
                                                break;
                                            }
                                            continue;
                                        }
                                    };
                                    match reg_res {
                                        Ok(next_stream) => {
                                            info!(
                                                object_path = %serial_obj_path,
                                                name = %serial_name,
                                                "D-Bus serial console stream reconnected"
                                            );
                                            cur_stream = Some(next_stream);
                                            backoff = Duration::from_millis(250);
                                            break;
                                        }
                                        Err(err)
                                            if err.contains("UnknownObject")
                                                || err.contains("UnknownMethod") =>
                                        {
                                            warn!(
                                                object_path = %serial_obj_path,
                                                err = %err,
                                                "D-Bus serial chardev disappeared"
                                            );
                                            break_fwd.abort();
                                            return;
                                        }
                                        Err(err) => {
                                            warn!(
                                                object_path = %serial_obj_path,
                                                err = %err,
                                                backoff_ms = backoff.as_millis(),
                                                "D-Bus serial reconnect failed — retrying"
                                            );
                                            backoff = (backoff * 2).min(Duration::from_secs(5));
                                        }
                                    }
                                }
                                if *sd.borrow() {
                                    break;
                                }
                            }
                            break_fwd.abort();
                        }));
                    }
                    Err(err) => {
                        warn!(
                            object_path = %serial_info.object_path,
                            name = %serial_info.name,
                            err = %err,
                            "failed to register QEMU D-Bus serial console chardev"
                        );
                    }
                }
            }
        }
        Ok(_) => {}
        Err(err) => {
            debug!(err = %err, "D-Bus ObjectManager.GetManagedObjects probe skipped");
        }
    }
    let dbus_usb_gamepad = dbus_usb_rt.gamepad.is_some();
    let effective_usb_mouse = dbus_usb_rt.mouse.clone().or(usb_mouse);
    let effective_usb_input = dbus_usb_rt.input.clone().or(usb_input);

    // 3. Register primary display listener (`Console_0`) via SCM_RIGHTS. Keep
    // `qemu_listener` alive until `DBusConn::connect` succeeds (proving QEMU
    // already `recvmsg`'d it) so an in-flight FD is never collected early.
    let (our_listener, qemu_listener) = match unix_socketpair_handover() {
        Ok(pair) => pair,
        Err(e) => {
            let _ = session_stop_tx.send(true);
            for t in dbus_usb_rt.tasks {
                t.abort();
            }
            return (Err(e), input_rx);
        }
    };
    if let Err(e) = client
        .call(
            DBUS_CONSOLE_OBJ,
            DBUS_CONSOLE_IFACE,
            "RegisterListener",
            "h",
            &[DBusVal::UnixFd(0)],
            Some(qemu_listener.as_fd()),
        )
        .await
    {
        let _ = session_stop_tx.send(true);
        for t in dbus_usb_rt.tasks {
            t.abort();
        }
        return (Err(e), input_rx);
    }

    let mut listener = match DBusConn::connect(our_listener, true, &cfg.dbus_keyring_dir).await {
        Ok(l) => l,
        Err(e) => {
            let _ = session_stop_tx.send(true);
            for t in dbus_usb_rt.tasks {
                t.abort();
            }
            return (Err(e), input_rx);
        }
    };
    drop(qemu_listener);

    let console_0_ui_info = probe_console_ui_info(&mut client, 0, Duration::from_millis(250)).await;
    let console_1_ui_info = if has_console_1 {
        probe_console_ui_info(&mut client, 1, Duration::from_millis(250)).await
    } else {
        false
    };

    let (mut client_reader, client_writer) = client.into_split();
    let client = Arc::new(Mutex::new(client_writer));

    info!(
        qmp = %cfg.qmp_socket,
        mouse_is_absolute,
        multitouch_max_slots,
        pointer_to_touch = cfg.pointer_to_touch || (cfg.enable_multitouch && !mouse_is_absolute && multitouch_max_slots > 0),
        second_console = has_console_1,
        console_0_ui_info,
        console_1_ui_info,
        dbus_usbredir = dbus_usb_attached,
        "dbus capture connected"
    );

    // 4. Optional secondary display listener (`Console_1` for `ENABLE_SECOND_SCREEN=1`),
    //    native QEMU D-Bus audio listeners (-audiodev dbus), multi-VM-safe gamepad
    //    bridge (ENABLE_GAMEPAD=1), and opt-in raw pointer relative mouse bridge.
    // `Console_1` registers asynchronously so the main `tokio::select!` loop is
    // already servicing `Console_0`'s initial `Properties.GetAll` / `ScanoutMap`.
    let mut uinput_tasks = if dbus_usb_gamepad {
        Vec::new()
    } else {
        spawn_gamepad_bridges(cfg, Arc::clone(&qmp), session_stop_rx.clone())
    };
    let rel_mouse = if let Some((handle, task)) =
        spawn_relative_mouse_bridge(cfg, Arc::clone(&qmp), session_stop_rx.clone())
    {
        uinput_tasks.push(task);
        Some(handle)
    } else {
        None
    };
    let mut bg_tasks = Vec::new();
    let mut listener_1: Option<DBusConn> = None;
    let mut listener_1_rx = has_console_1.then(|| {
        spawn_secondary_console_registration(
            Arc::clone(&client),
            cfg.dbus_keyring_dir.clone(),
            &mut bg_tasks,
        )
    });
    let mut listener_1_retry: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;
    let mut secondary_recovery = SecondaryConsoleRecovery::default();
    if let Some(q) = audio_queue
        && matches!(
            cfg.qemu_audio_mode,
            QemuAudioMode::Auto | QemuAudioMode::Dbus
        )
    {
        let client_a = Arc::clone(&client);
        let keyring_a = cfg.dbus_keyring_dir.clone();
        let q_a = Arc::clone(q);
        let mode_a = cfg.qemu_audio_mode;
        let stop_a = session_stop_rx.clone();
        let probe_timeout = if mode_a == QemuAudioMode::Auto {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        };
        bg_tasks.push(tokio::spawn(async move {
            match try_register_dbus_audio(client_a, keyring_a, q_a, probe_timeout, stop_a).await {
                Ok(inner) => {
                    let _ = inner.await;
                }
                Err(err) => {
                    if mode_a == QemuAudioMode::Dbus {
                        warn!(err = %err, "dbus audio listener registration failed");
                    } else {
                        debug!(err = %err, "qemu -audiodev dbus not exported; falling back to AUDIO_SOCKET");
                    }
                }
            }
        }));
    }

    if cfg.enable_microphone
        && let Some(ring) = mic_ring
        && matches!(
            cfg.qemu_audio_mode,
            QemuAudioMode::Auto | QemuAudioMode::Dbus
        )
    {
        let client_m = Arc::clone(&client);
        let keyring_m = cfg.dbus_keyring_dir.clone();
        let ring_m = Arc::clone(ring);
        let mode_m = cfg.qemu_audio_mode;
        let stop_m = session_stop_rx.clone();
        let probe_timeout = if mode_m == QemuAudioMode::Auto {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(5)
        };
        bg_tasks.push(tokio::spawn(async move {
            match try_register_dbus_audio_in(client_m, keyring_m, ring_m, probe_timeout, stop_m)
                .await
            {
                Ok(inner) => {
                    let _ = inner.await;
                }
                Err(err) => {
                    debug!(err = %err, "qemu -audiodev dbus AudioInListener not exported");
                }
            }
        }));
    }

    // Optional QEMU D-Bus clipboard state machine (skipped when unified
    // `vdagent.rs` owns `com.redhat.spice.0` directly).
    let mut auto_clip_rx: Option<mpsc::Receiver<ClipboardEvent>> = None;
    let mut dbus_registered_auto_clip = false;
    let mut clip_state = if cfg.qemu_dbus_clipboard
        && vdagent_clip_tx.is_none()
        && let Some(ch) = clipboard.as_ref()
    {
        let mut st = DBusClipboard::new(Arc::clone(&client), ch.to_wayland.clone())
            .with_automation_hub(automation_hub.clone());
        match st.register().await {
            Ok(()) => {
                if let Some(hub) = automation_hub.as_ref() {
                    let (tx, rx) = mpsc::channel::<ClipboardEvent>(16);
                    hub.set_clipboard_tx(Some(tx));
                    auto_clip_rx = Some(rx);
                    dbus_registered_auto_clip = true;
                }
                Some(st)
            }
            Err(err) => {
                warn!(err = %err, "qemu dbus clipboard register failed");
                None
            }
        }
    } else {
        None
    };

    let guest_w0 = Arc::new(AtomicU32::new(cfg.display_width));
    let guest_h0 = Arc::new(AtomicU32::new(cfg.display_height));
    let guest_w1 = Arc::new(AtomicU32::new(0));
    let guest_h1 = Arc::new(AtomicU32::new(0));
    let mut input_state = DBusInputState::new_multi(
        Arc::clone(&client),
        [Arc::clone(&guest_w0), Arc::clone(&guest_w1)],
        [Arc::clone(&guest_h0), Arc::clone(&guest_h1)],
        mouse_is_absolute,
        rel_mouse,
    );
    input_state.set_console_ui_info(0, console_0_ui_info);
    input_state.set_console_ui_info(1, console_1_ui_info);
    input_state.set_usb_mouse(effective_usb_mouse);
    input_state.set_usb_input(effective_usb_input);
    input_state.set_input_pacing(cfg.qemu_input_pacing);
    let auto_pointer_to_touch =
        !cfg.pointer_to_touch && cfg.enable_multitouch && multitouch_max_slots > 0;
    input_state.set_auto_pointer_to_touch(auto_pointer_to_touch);
    input_state.set_pointer_to_touch(
        cfg.pointer_to_touch || (auto_pointer_to_touch && !mouse_is_absolute),
    );
    input_state.set_fastframe_resize(fastframe.and_then(|l| l.resize_tx.clone()));
    input_state.set_vdagent_monitors(vdagent_mon_tx);
    input_state.release_meta().await;

    // Register any extra discovered consoles (`Console_2..Console_7`) in
    // `DBusInputState` so input/resize routing works immediately.
    let extra_console_dims: Vec<(u32, Arc<AtomicU32>, Arc<AtomicU32>)> = extra_console_ids
        .iter()
        .copied()
        .filter(|&id| id >= 2)
        .map(|console_idx| {
            let gw = Arc::new(AtomicU32::new(0));
            let gh = Arc::new(AtomicU32::new(0));
            input_state.register_console(console_idx, Arc::clone(&gw), Arc::clone(&gh));
            (console_idx, gw, gh)
        })
        .collect();

    let mut automation_tap = automation_hub
        .as_ref()
        .map(|hub| DisplayAutomationTap::new_demand_driven(Arc::clone(hub), 0));

    // Opt-in FastFrame arbitration (`None` = unchanged D-Bus frame path).
    let mut arbiters = fastframe.map(|l| {
        [
            DbusFrameArbiter::new(0, Arc::clone(&l.activity)),
            DbusFrameArbiter::new(1, Arc::clone(&l.activity)),
        ]
    });
    let mut reclaim_tick = arbiters.as_ref().map(|_| {
        let mut t = tokio::time::interval(FASTFRAME_RECLAIM_TICK);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        t
    });

    // 5. Launch audio-safe sync in-flight-1 screendump pump (unless disabled by
    //    `QEMU_REFRESH_PUMP=off`; in `auto` mode, fast native pushes suppress it).
    let auto_suppress_native = cfg.refresh_pump_mode == RefreshPumpMode::Auto;
    let gate = RefreshPumpGate::with_native_auto_suppress(
        DEFAULT_ACTIVITY_WINDOW,
        DEFAULT_BOOST_DEDUP,
        auto_suppress_native,
    );
    // Arm initial window on connect so initial frame flushes promptly.
    gate.notify_dirty();
    for (console_idx, gw, gh) in extra_console_dims {
        spawn_extra_console_listener(
            console_idx,
            cfg.clone(),
            Arc::clone(&client),
            display_tx.clone(),
            gw,
            gh,
            Arc::clone(&gate),
            Arc::clone(dmabuf_available),
            session_stop_rx.clone(),
            &mut bg_tasks,
        );
    }
    let pump_task = (cfg.refresh_pump_mode != RefreshPumpMode::Off).then(|| {
        if cfg.refresh_breathing_adaptive {
            tokio::spawn(run_adaptive_audio_safe_pump(
                Arc::clone(&qmp),
                cfg.pump_file.clone(),
                cfg.fps,
                Duration::from_millis(cfg.refresh_breathing_gap_ms),
                Arc::clone(&viewers),
                Arc::clone(&gate),
                session_stop_rx.clone(),
            ))
        } else {
            tokio::spawn(run_audio_safe_pump(
                Arc::clone(&qmp),
                cfg.pump_file.clone(),
                cfg.fps,
                Duration::from_millis(cfg.refresh_breathing_gap_ms),
                Arc::clone(&viewers),
                Arc::clone(&gate),
                session_stop_rx.clone(),
            ))
        }
    });

    // 6. Spawn dedicated input task so mouse/keyboard events never block behind
    //    `display_tx.send().await` or stall D-Bus frame reception on `HID_KEY_GAP`.
    let (unified_clip_tx, mut unified_clip_rx) =
        mpsc::channel::<(ClipboardEvent, oneshot::Sender<()>)>(16);
    let (mouse_abs_tx, mouse_abs_rx) = watch::channel(mouse_is_absolute);
    let (input_err_tx, mut input_err_rx) = oneshot::channel::<Result<(), String>>();
    let idle_keepalive =
        (cfg.idle_keepalive_secs > 0).then(|| Duration::from_secs(cfg.idle_keepalive_secs));
    let input_task = tokio::spawn(run_dbus_input_loop(
        input_state,
        input_rx,
        unified_clip_tx,
        Arc::clone(&gate),
        Arc::clone(&viewers),
        idle_keepalive,
        mouse_abs_rx,
        session_stop_rx.clone(),
        input_err_tx,
    ));

    let mut msg0 = DBusMessage::default();
    let res = loop {
        tokio::select! {
            msg_res = listener.read_message_into(&mut msg0) => {
                match msg_res {
                    Ok(()) => {
                        if let Err(err) = dispatch_listener_msg_inner(
                            cfg,
                            0,
                            &mut listener,
                            &mut msg0,
                            display_tx,
                            &guest_w0,
                            &guest_h0,
                            &gate,
                            dmabuf_available,
                            arbiters.as_mut().map(|a| &mut a[0]),
                            automation_tap.as_mut(),
                        ).await {
                            break Err(err);
                        }
                    }
                    Err(err) => break Err(err),
                }
            }
            l1_ready = async {
                match listener_1_rx.as_mut() {
                    Some(rx) => rx.await.ok().flatten(),
                    None => std::future::pending().await,
                }
            }, if listener_1_rx.is_some() => {
                listener_1_rx = None;
                if let Some(conn) = l1_ready {
                    secondary_recovery.connected();
                    listener_1 = Some(conn);
                } else {
                    let delay = secondary_recovery.disconnected();
                    warn!(retry_in_ms = delay.as_millis(), "secondary Console_1 registration failed; retrying");
                    listener_1_retry = Some(Box::pin(sleep(delay)));
                }
            }
            _ = async {
                match listener_1_retry.as_mut() {
                    Some(retry) => retry.await,
                    None => std::future::pending().await,
                }
            }, if listener_1_retry.is_some() => {
                listener_1_retry = None;
                listener_1_rx = Some(spawn_secondary_console_registration(
                    Arc::clone(&client),
                    cfg.dbus_keyring_dir.clone(),
                    &mut bg_tasks,
                ));
            }
            msg1_res = async {
                match listener_1.as_mut() {
                    Some(l1) => l1.read_message().await,
                    None => std::future::pending().await,
                }
            }, if listener_1.is_some() => {
                let outcome = match msg1_res {
                    Ok(mut msg) => match listener_1.as_mut() {
                        Some(l1) => dispatch_listener_msg_inner(
                            cfg,
                            1,
                            l1,
                            &mut msg,
                            display_tx,
                            &guest_w1,
                            &guest_h1,
                            &gate,
                            dmabuf_available,
                            arbiters.as_mut().map(|a| &mut a[1]),
                            None,
                        )
                        .await,
                        None => Ok(()),
                    },
                    Err(err) => Err(err),
                };
                if let Err(err) = outcome {
                    listener_1 = None;
                    if let Err(disable_err) = disable_secondary_console(display_tx).await {
                        break Err(disable_err);
                    }
                    let delay = secondary_recovery.disconnected();
                    warn!(err = %err, retry_in_ms = delay.as_millis(), "secondary Console_1 listener disconnected; primary continues");
                    listener_1_retry = Some(Box::pin(sleep(delay)));
                }
            }
            input_outcome = &mut input_err_rx => {
                match input_outcome {
                    Ok(Ok(())) => break Ok(()),
                    Ok(Err(err)) => break Err(err),
                    Err(_) => break Err("dbus input task exited unexpectedly".to_string()),
                }
            }
            client_msg = client_reader.read_message() => {
                match client_msg {
                    Ok(msg) => {
                        if let Some(is_abs) = parse_mouse_is_absolute_changed(&msg) {
                            mouse_abs_tx.send_if_modified(|cur| {
                                if *cur != is_abs {
                                    *cur = is_abs;
                                    true
                                } else {
                                    false
                                }
                            });
                            continue;
                        }
                        if matches!(msg.msg_type, DBUS_TYPE_METHOD_RETURN | DBUS_TYPE_ERROR)
                            && let Some((local_stream, reply_tx)) =
                                pending_chardev_regs.remove(&msg.reply_serial)
                        {
                            if msg.msg_type == DBUS_TYPE_METHOD_RETURN {
                                let _ = reply_tx.send(Ok(local_stream));
                            } else {
                                let detail = parse_dbus_string(&msg.body, 0)
                                    .map(|(s, _)| s)
                                    .unwrap_or_default();
                                warn!(
                                    reply_serial = msg.reply_serial,
                                    error_name = %msg.error_name,
                                    message = %detail,
                                    "qemu dbus chardev reconnect Register rejected"
                                );
                                let _ = reply_tx
                                    .send(Err(format!("{}: {}", msg.error_name, detail)));
                            }
                            continue;
                        }
                        if matches!(msg.msg_type, DBUS_TYPE_METHOD_RETURN | DBUS_TYPE_ERROR)
                            && let Some(reply_tx) =
                                pending_chardev_breaks.remove(&msg.reply_serial)
                        {
                            if msg.msg_type == DBUS_TYPE_METHOD_RETURN {
                                let _ = reply_tx.send(Ok(()));
                            } else {
                                let detail = parse_dbus_string(&msg.body, 0)
                                    .map(|(s, _)| s)
                                    .unwrap_or_default();
                                let _ = reply_tx
                                    .send(Err(format!("{}: {}", msg.error_name, detail)));
                            }
                            continue;
                        }
                        if let Some(ref mut st) = clip_state {
                            if let Err(err) = st.handle_dbus_message(msg).await {
                                warn!(err = %err, "dbus clipboard dispatch failed");
                            } else if st.registration_failed() {
                                warn!("dropping dbus clipboard bridge after Register rejection");
                                clip_state = None;
                                if dbus_registered_auto_clip
                                    && let Some(hub) = automation_hub.as_ref()
                                {
                                    hub.set_clipboard_tx(None);
                                    auto_clip_rx = None;
                                    dbus_registered_auto_clip = false;
                                }
                            }
                        } else if msg.msg_type == DBUS_TYPE_ERROR {
                            let detail = parse_dbus_string(&msg.body, 0)
                                .map(|(s, _)| s)
                                .unwrap_or_default();
                            warn!(
                                error_name = %msg.error_name,
                                reply_serial = msg.reply_serial,
                                message = %detail,
                                "qemu dbus client received error reply"
                            );
                        }
                    }
                    Err(err) => break Err(format!("dbus client read: {err}")),
                }
            }
            Some((obj_path, reply_tx)) = chardev_reg_rx.recv() => {
                match unix_socketpair_handover() {
                    Ok((local_stream, peer_fd)) => {
                        let call_res = {
                            let mut w = client.lock().await;
                            w.call(
                                &obj_path,
                                DBUS_CHARDEV_IFACE,
                                "Register",
                                "h",
                                &[DBusVal::UnixFd(0)],
                                Some(peer_fd.as_fd()),
                            )
                            .await
                        };
                        drop(peer_fd);
                        match call_res {
                            Ok(serial) => {
                                pending_chardev_regs.insert(serial, (local_stream, reply_tx));
                            }
                            Err(err) => {
                                let _ = reply_tx.send(Err(err));
                            }
                        }
                    }
                    Err(err) => {
                        let _ = reply_tx.send(Err(err));
                    }
                }
            }
            Some((obj_path, reply_tx)) = chardev_break_rx.recv() => {
                let call_res = {
                    let mut w = client.lock().await;
                    w.call(&obj_path, DBUS_CHARDEV_IFACE, "SendBreak", "", &[], None)
                        .await
                };
                match call_res {
                    Ok(serial) => {
                        pending_chardev_breaks.insert(serial, reply_tx);
                    }
                    Err(err) => {
                        let _ = reply_tx.send(Err(err));
                    }
                }
            }
            _ = async {
                match vdagent_fallback_rx.as_mut() {
                    Some(rx) => {
                        let _ = rx.await;
                    }
                    None => std::future::pending().await,
                }
            }, if vdagent_fallback_rx.is_some() => {
                vdagent_fallback_rx = None;
                vdagent_clip_tx = None;
                if cfg.qemu_dbus_clipboard
                    && clip_state.is_none()
                    && let Some(ch) = clipboard.as_ref()
                {
                    let mut st = DBusClipboard::new(Arc::clone(&client), ch.to_wayland.clone())
                        .with_automation_hub(automation_hub.clone());
                    match st.register().await {
                        Ok(()) => {
                            info!("falling back from com.redhat.spice.0 to org.qemu.Display1.Clipboard");
                            if let Some(hub) = automation_hub.as_ref() {
                                let (tx, rx) = mpsc::channel::<ClipboardEvent>(16);
                                hub.set_clipboard_tx(Some(tx));
                                auto_clip_rx = Some(rx);
                                dbus_registered_auto_clip = true;
                            }
                            clip_state = Some(st);
                        }
                        Err(err) => {
                            warn!(err = %err, "fallback dbus clipboard register failed");
                        }
                    }
                }
            }
            unified_clip = unified_clip_rx.recv() => {
                if let Some((ev, ack)) = unified_clip {
                    if let Some(sm) = serial_manager.as_ref() {
                        sm.notify_host_clipboard(&ev);
                    }
                    let is_grab = matches!(
                        ev,
                        ClipboardEvent::Grab { .. } | ClipboardEvent::GrabPng { .. }
                    );
                    if let Some(ref mut st) = clip_state {
                        if let Err(err) = st.handle_wayland_event(ev).await {
                            warn!(err = %err, "dbus clipboard wayland->qemu failed");
                        }
                    } else if let Some(ref tx) = vdagent_clip_tx {
                        match tx.try_send(ev) {
                            Ok(()) => {
                                if is_grab {
                                    sleep(crate::dbus::clipboard::GUEST_CLIPBOARD_SETTLE).await;
                                }
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                debug!("vdagent clipboard queue full; dropping stale event");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                vdagent_clip_tx = None;
                            }
                        }
                    }
                    let _ = ack.send(());
                }
            }
            wl_clip = async {
                match clipboard.as_mut() {
                    Some(ch) => ch.from_wayland.recv().await,
                    None => std::future::pending().await,
                }
            }, if clip_state.is_some() || vdagent_clip_tx.is_some() || serial_manager.is_some() => {
                if let Some(ev) = wl_clip {
                    if let Some(sm) = serial_manager.as_ref() {
                        sm.notify_host_clipboard(&ev);
                    }
                    let sync_gate = clipboard.as_ref().and_then(|c| c.sync_gate.clone());
                    if let Some(ref mut st) = clip_state {
                        if let Err(err) = st.handle_wayland_event(ev).await {
                            warn!(err = %err, "dbus clipboard wayland->qemu failed");
                        }
                        if let Some(gate) = sync_gate.as_ref() {
                            gate.note_grab_flushed();
                        }
                    } else if let Some(ref tx) = vdagent_clip_tx {
                        match tx.try_send(ev) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                debug!("vdagent clipboard queue full; dropping stale event");
                                if let Some(gate) = sync_gate.as_ref() {
                                    gate.note_grab_flushed();
                                }
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                vdagent_clip_tx = None;
                                if let Some(gate) = sync_gate.as_ref() {
                                    gate.note_grab_flushed();
                                }
                            }
                        }
                    } else if let Some(gate) = sync_gate.as_ref() {
                        gate.note_grab_flushed();
                    }
                }
            }
            auto_clip = async {
                match auto_clip_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            }, if (clip_state.is_some() || serial_manager.is_some()) && auto_clip_rx.is_some() => {
                match auto_clip {
                    Some(ev) => {
                        if let Some(sm) = serial_manager.as_ref() {
                            sm.notify_host_clipboard(&ev);
                        }
                        if let Some(ref mut st) = clip_state
                            && let Err(err) = st.handle_wayland_event(ev).await
                        {
                            debug!(err = %err, "dbus clipboard automation->qemu failed");
                        }
                    }
                    None => {
                        auto_clip_rx = None;
                    }
                }
            }
            _ = async {
                match reclaim_tick.as_mut() {
                    Some(t) => {
                        t.tick().await;
                    }
                    None => std::future::pending().await,
                }
            }, if reclaim_tick.is_some() => {
                if let Some(arbs) = arbiters.as_mut() {
                    for (index, arb) in arbs.iter_mut().enumerate() {
                        let tap = (index == 0)
                            .then_some(automation_tap.as_mut())
                            .flatten();
                        arb.reclaim_and_emit(display_tx, &gate, tap).await;
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break Ok(());
                }
            }
        }
    };

    if dbus_registered_auto_clip && let Some(hub) = automation_hub.as_ref() {
        hub.set_clipboard_tx(None);
    }
    gate.stop();
    let _ = session_stop_tx.send(true);
    if !dbus_usb_rt.tasks.is_empty() {
        dbus_usb_rt.shutdown(Duration::from_millis(500)).await;
    }
    let returned_rx = match input_task.await {
        Ok(rx) => rx,
        Err(_) => {
            let (_tx, rx) = mpsc::channel(1);
            rx
        }
    };
    if let Some(pump) = pump_task {
        pump.abort();
    }
    for h in bg_tasks {
        h.abort();
    }
    // Give uinput devices (gamepads + optional raw pointer mouse) a brief grace
    // window to run QMP `device_del` and `UI_DEV_DESTROY` cleanly before aborting.
    for mut h in uinput_tasks {
        if tokio::time::timeout(Duration::from_secs(2), &mut h)
            .await
            .is_err()
        {
            h.abort();
        }
    }
    (res, returned_rx)
}

/// Probes whether a QEMU D-Bus console object (e.g. `/org/qemu/Display1/Console_1`)
/// is exported using a pure FD-free `Properties.Get(Console, "Label")` RPC so
/// `try_register_secondary_console` never deadlocks with QEMU's synchronous
/// `g_dbus_connection_new_sync` inside `RegisterListener`.
async fn probe_console_exists(client: &mut DBusConn, obj_path: &str) -> bool {
    let Ok(serial) = client
        .call(
            obj_path,
            "org.freedesktop.DBus.Properties",
            "Get",
            "ss",
            &[DBusVal::Str(DBUS_CONSOLE_IFACE), DBusVal::Str("Label")],
            None,
        )
        .await
    else {
        return false;
    };

    let wait_res = timeout(Duration::from_secs(1), async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<DBusMessage, String>(msg);
            }
        }
    })
    .await;

    matches!(wait_res, Ok(Ok(reply)) if reply.msg_type == DBUS_TYPE_METHOD_RETURN)
}

/// Parses a D-Bus variant (`v`) containing an array of console IDs (`au`) as
/// returned by `Properties.Get("/org/qemu/Display1/VM", "org.qemu.Display1.VM", "ConsoleIDs")`.
pub fn parse_vm_console_ids_variant(body: &[u8]) -> Result<Vec<u32>, String> {
    if body.len() < 4 {
        return Err("VM.ConsoleIDs variant body too short".into());
    }
    let sig_len = body[0] as usize;
    let sig_end = 1 + sig_len;
    if sig_end >= body.len() || body[sig_end] != 0 {
        return Err("VM.ConsoleIDs variant missing signature NUL".into());
    }
    if &body[1..sig_end] != b"au" {
        return Err(format!(
            "VM.ConsoleIDs unexpected variant signature: {:?}",
            String::from_utf8_lossy(&body[1..sig_end])
        ));
    }
    let mut pos = align(sig_end + 1, 4);
    if pos + 4 > body.len() {
        return Err("VM.ConsoleIDs array length truncated".into());
    }
    let byte_len = u32::from_le_bytes(body[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    if !byte_len.is_multiple_of(4) || pos.saturating_add(byte_len) > body.len() {
        return Err("VM.ConsoleIDs array payload invalid or truncated".into());
    }
    let count = byte_len / 4;
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let off = pos + i * 4;
        ids.push(u32::from_le_bytes(body[off..off + 4].try_into().unwrap()));
    }
    Ok(ids)
}

/// Queries `/org/qemu/Display1/VM` (`org.qemu.Display1.VM.ConsoleIDs`) via an
/// FD-free `Properties.Get` RPC to discover all QEMU consoles dynamically.
pub async fn probe_vm_console_ids(client: &mut DBusConn) -> Option<Vec<u32>> {
    let Ok(serial) = client
        .call(
            DBUS_VM_OBJ,
            "org.freedesktop.DBus.Properties",
            "Get",
            "ss",
            &[DBusVal::Str(DBUS_VM_IFACE), DBusVal::Str("ConsoleIDs")],
            None,
        )
        .await
    else {
        return None;
    };

    let wait_res = timeout(Duration::from_secs(1), async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<DBusMessage, String>(msg);
            }
        }
    })
    .await;

    match wait_res {
        Ok(Ok(reply)) if reply.msg_type == DBUS_TYPE_METHOD_RETURN => {
            parse_vm_console_ids_variant(&reply.body).ok()
        }
        _ => None,
    }
}

/// Resolves the sorted, deduplicated list of secondary/extra console IDs
/// (`1..MAX_CONSOLES`) to register when multi-console mode is enabled.
pub fn resolve_extra_console_ids(
    enable_multi_console: bool,
    probed_ids: Option<Vec<u32>>,
    fallback_console_1: bool,
) -> Vec<u32> {
    if !enable_multi_console {
        return Vec::new();
    }
    if let Some(ids) = probed_ids {
        let mut extra: Vec<u32> = ids
            .into_iter()
            .filter(|&id| id > 0 && (id as usize) < MAX_CONSOLES)
            .collect();
        extra.sort_unstable();
        extra.dedup();
        return extra;
    }
    if fallback_console_1 {
        vec![1]
    } else {
        Vec::new()
    }
}

async fn register_console_listener_async(
    console_idx: u32,
    client: Arc<Mutex<DBusWriter>>,
    keyring_dir: String,
) -> Option<DBusConn> {
    let obj_path = dbus_console_path(console_idx);
    let (our_conn, qemu_fd) = match unix_socketpair_handover() {
        Ok(pair) => pair,
        Err(err) => {
            warn!(console_idx, err = %err, "failed to create console listener socketpair");
            return None;
        }
    };
    {
        let mut c = client.lock().await;
        if let Err(err) = c
            .call(
                &obj_path,
                DBUS_CONSOLE_IFACE,
                "RegisterListener",
                "h",
                &[DBusVal::UnixFd(0)],
                Some(qemu_fd.as_fd()),
            )
            .await
        {
            warn!(console_idx, err = %err, "failed to call RegisterListener");
            return None;
        }
    }

    // Run SASL/DBus handshake immediately while `run_dbus_session` is actively
    // servicing `Console_0` (so QEMU's main loop is never blocked on Console_0's
    // initial `Properties.GetAll`).
    match DBusConn::connect(our_conn, true, &keyring_dir).await {
        Ok(conn) => {
            drop(qemu_fd);
            info!(console_idx, path = %obj_path, "dbus console listener connected");
            Some(conn)
        }
        Err(err) => {
            warn!(console_idx, err = %err, "console listener D-Bus auth failed");
            None
        }
    }
}

async fn register_secondary_console_async(
    client: Arc<Mutex<DBusWriter>>,
    keyring_dir: String,
) -> Option<DBusConn> {
    register_console_listener_async(1, client, keyring_dir).await
}

/// Spawns a supervised background D-Bus listener task for an extra console
/// (`console_idx >= 2`) discovered via `VM.ConsoleIDs`.
#[allow(clippy::too_many_arguments)]
fn spawn_extra_console_listener(
    console_idx: u32,
    cfg: Config,
    client: Arc<Mutex<DBusWriter>>,
    display_tx: DisplaySender,
    guest_w: Arc<AtomicU32>,
    guest_h: Arc<AtomicU32>,
    gate: Arc<RefreshPumpGate>,
    dmabuf_available: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
    bg_tasks: &mut Vec<tokio::task::JoinHandle<()>>,
) {
    bg_tasks.push(tokio::spawn(async move {
        let mut recovery = SecondaryConsoleRecovery::default();
        while !*shutdown.borrow() {
            let conn = tokio::select! {
                res = register_console_listener_async(
                    console_idx,
                    Arc::clone(&client),
                    cfg.dbus_keyring_dir.clone(),
                ) => res,
                _ = shutdown.changed() => return,
            };
            let Some(mut conn) = conn else {
                let delay = recovery.disconnected();
                warn!(console_idx, retry_in_ms = delay.as_millis(), "extra console registration failed; retrying");
                tokio::select! {
                    () = sleep(delay) => continue,
                    _ = shutdown.changed() => return,
                }
            };
            recovery.connected();
            loop {
                let msg_res = tokio::select! {
                    res = conn.read_message() => res,
                    _ = shutdown.changed() => return,
                };
                let outcome = match msg_res {
                    Ok(mut msg) => {
                        dispatch_listener_msg_inner(
                            &cfg,
                            console_idx,
                            &mut conn,
                            &mut msg,
                            &display_tx,
                            &guest_w,
                            &guest_h,
                            &gate,
                            &dmabuf_available,
                            None,
                            None,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                };
                if let Err(err) = outcome {
                    let _ = display_tx
                        .send(DisplayEvent::Disable { console_idx })
                        .await;
                    let delay = recovery.disconnected();
                    warn!(console_idx, err = %err, retry_in_ms = delay.as_millis(), "extra console listener disconnected; retrying");
                    tokio::select! {
                        () = sleep(delay) => break,
                        _ = shutdown.changed() => return,
                    }
                }
            }
        }
    }));
}

async fn probe_mouse_is_absolute(client: &mut DBusConn) -> bool {
    let Ok(serial) = client
        .call(
            DBUS_CONSOLE_OBJ,
            "org.freedesktop.DBus.Properties",
            "Get",
            "ss",
            &[DBusVal::Str(DBUS_MOUSE_IFACE), DBusVal::Str("IsAbsolute")],
            None,
        )
        .await
    else {
        return true;
    };

    let wait_res = timeout(Duration::from_secs(1), async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<DBusMessage, String>(msg);
            }
        }
    })
    .await;

    match wait_res {
        Ok(Ok(reply)) if reply.msg_type == DBUS_TYPE_METHOD_RETURN => {
            parse_dbus_variant_bool(&reply.body).unwrap_or(true)
        }
        _ => true,
    }
}

async fn probe_multitouch_max_slots(client: &mut DBusConn) -> u32 {
    let Ok(serial) = client
        .call(
            DBUS_CONSOLE_OBJ,
            "org.freedesktop.DBus.Properties",
            "Get",
            "ss",
            &[
                DBusVal::Str(DBUS_MULTITOUCH_IFACE),
                DBusVal::Str("MaxSlots"),
            ],
            None,
        )
        .await
    else {
        return 0;
    };

    let wait_res = timeout(Duration::from_secs(1), async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<DBusMessage, String>(msg);
            }
        }
    })
    .await;

    match wait_res {
        Ok(Ok(reply)) if reply.msg_type == DBUS_TYPE_METHOD_RETURN => {
            parse_dbus_variant_i32(&reply.body)
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0)
        }
        _ => 0,
    }
}

/// Advertised extension interfaces for `org.qemu.Display1.Listener`.
pub fn advertised_listener_interfaces(cfg: &Config, dmabuf_available: bool) -> Vec<&'static str> {
    let mut out = Vec::new();
    if cfg.dbus_shared_map {
        out.push(DBUS_LISTENER_UNIX_MAP_IFACE);
    }
    if cfg.dbus_dmabuf && dmabuf_available {
        out.push(DBUS_LISTENER_DMABUF2_IFACE);
    }
    out
}

/// Dispatches one incoming `org.qemu.Display1.Listener` (or extension) message
/// for `console_idx` (`0` = primary `Console_0`, `1` = secondary `Console_1`).
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_listener_msg(
    cfg: &Config,
    console_idx: u32,
    listener: &mut DBusConn,
    msg: DBusMessage,
    display_tx: &mpsc::Sender<DisplayEvent>,
    guest_w: &AtomicU32,
    guest_h: &AtomicU32,
    gate: &RefreshPumpGate,
) -> Result<(), String> {
    let dmabuf_available = AtomicBool::new(true);
    dispatch_listener_msg_arbitrated(
        cfg,
        console_idx,
        listener,
        msg,
        display_tx,
        guest_w,
        guest_h,
        gate,
        &dmabuf_available,
        None,
    )
    .await
}

/// [`dispatch_listener_msg`] with optional `FastFrame` arbitration: while a
/// `FastFrame` guest is fresh, scanouts/updates are cached instead of sent
/// (replies to QEMU, cursor and geometry tracking are unaffected).
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_listener_msg_arbitrated(
    cfg: &Config,
    console_idx: u32,
    listener: &mut DBusConn,
    mut msg: DBusMessage,
    display_tx: &mpsc::Sender<DisplayEvent>,
    guest_w: &AtomicU32,
    guest_h: &AtomicU32,
    gate: &RefreshPumpGate,
    dmabuf_available: &AtomicBool,
    arbiter: Option<&mut DbusFrameArbiter>,
) -> Result<(), String> {
    let sender = DisplaySender::direct(display_tx.clone());
    dispatch_listener_msg_inner(
        cfg,
        console_idx,
        listener,
        &mut msg,
        &sender,
        guest_w,
        guest_h,
        gate,
        dmabuf_available,
        arbiter,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_listener_msg_inner(
    cfg: &Config,
    console_idx: u32,
    listener: &mut DBusConn,
    msg: &mut DBusMessage,
    display_tx: &DisplaySender,
    guest_w: &AtomicU32,
    guest_h: &AtomicU32,
    gate: &RefreshPumpGate,
    dmabuf_available: &AtomicBool,
    mut arbiter: Option<&mut DbusFrameArbiter>,
    mut automation: Option<&mut DisplayAutomationTap>,
) -> Result<(), String> {
    if msg.msg_type == DBUS_TYPE_ERROR {
        warn!(
            console_idx,
            error_name = %msg.error_name,
            body = %String::from_utf8_lossy(&msg.body),
            "dbus error from qemu"
        );
        return Ok(());
    }
    if msg.msg_type != DBUS_TYPE_METHOD_CALL {
        return Ok(());
    }

    match msg.member.as_str() {
        "GetAll" => {
            let iface = parse_dbus_string(&msg.body, 0)
                .map(|(s, _)| s)
                .unwrap_or_default();
            let ifaces = if iface.is_empty() || iface == DBUS_LISTENER_IFACE {
                advertised_listener_interfaces(cfg, dmabuf_available.load(Ordering::Acquire))
            } else {
                Vec::new()
            };
            listener
                .reply_method_return(
                    msg.serial,
                    "a{sv}",
                    &encode_get_all_interfaces_reply(&ifaces),
                )
                .await?;
        }
        "Get" => {
            if let Some((iface, next)) = parse_dbus_string(&msg.body, 0)
                && let Some((prop, _)) = parse_dbus_string(&msg.body, next)
                && iface == DBUS_LISTENER_IFACE
                && prop == "Interfaces"
            {
                let ifaces =
                    advertised_listener_interfaces(cfg, dmabuf_available.load(Ordering::Acquire));
                listener
                    .reply_method_return(msg.serial, "v", &encode_variant_string_array(&ifaces))
                    .await?;
                return Ok(());
            }
            listener
                .reply_error(
                    msg.serial,
                    "org.freedesktop.DBus.Error.UnknownProperty",
                    "unknown property",
                )
                .await?;
        }
        "ScanoutMap" => match parse_and_validate_scanout_map(msg, console_idx) {
            Ok(ev) => {
                if let DisplayEvent::ScanoutMap {
                    width,
                    height,
                    stride,
                    offset,
                    pixman_format,
                    ..
                } = &ev
                {
                    guest_w.store(*width, Ordering::Relaxed);
                    guest_h.store(*height, Ordering::Relaxed);
                    info!(
                        console_idx,
                        width = *width,
                        height = *height,
                        stride = *stride,
                        offset = *offset,
                        format = %format!("0x{pixman_format:x}"),
                        "dbus capture scanout_map"
                    );
                }
                gate.notify_dirty();
                emit_frame(display_tx, &mut arbiter, &mut automation, gate, ev).await;
                // QEMU invokes ScanoutMap synchronously (`call_scanout_map_sync`).
                listener.reply_method_return(msg.serial, "", &[]).await?;
            }
            Err(err) => {
                warn!(console_idx, err = %err, "dbus capture scanout_map rejected — falling back to inline");
                listener
                    .reply_error(msg.serial, "org.qemu.Display1.Error.Failed", &err)
                    .await?;
            }
        },
        "UpdateMap" => {
            if msg.body.len() >= 16 {
                let x = i32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                let y = i32::from_le_bytes(msg.body[4..8].try_into().unwrap());
                let width = i32::from_le_bytes(msg.body[8..12].try_into().unwrap());
                let height = i32::from_le_bytes(msg.body[12..16].try_into().unwrap());
                // Do NOT re-arm `gate` on dirty rects: screendump itself (and
                // cursor blinks) emit UpdateMap, which would keep the pump
                // spinning forever and starve QEMU usb-audio BQL slices.
                // Observe cadence so `QEMU_REFRESH_PUMP=auto` auto-suppresses
                // `screendump` when native pushes arrive faster than 30 ms.
                gate.observe_display_update();
                emit_frame(
                    display_tx,
                    &mut arbiter,
                    &mut automation,
                    gate,
                    DisplayEvent::UpdateMap {
                        console_idx,
                        x,
                        y,
                        width,
                        height,
                    },
                )
                .await;
            }
        }
        "Scanout" => {
            if let Some(ev) = parse_scanout_inline(std::mem::take(&mut msg.body), console_idx) {
                if let DisplayEvent::ScanoutInline { width, height, .. } = &ev {
                    guest_w.store(*width, Ordering::Relaxed);
                    guest_h.store(*height, Ordering::Relaxed);
                }
                gate.notify_dirty();
                emit_frame(display_tx, &mut arbiter, &mut automation, gate, ev).await;
            }
        }
        "Update" => {
            if let Some(ev) = parse_update_inline(std::mem::take(&mut msg.body), console_idx) {
                gate.observe_display_update();
                emit_frame(display_tx, &mut arbiter, &mut automation, gate, ev).await;
            }
        }
        "ScanoutDMABUF2" => match parse_scanout_dmabuf2(msg, console_idx) {
            Ok(ev) => {
                if let DisplayEvent::ScanoutDmabuf { width, height, .. } = &ev {
                    guest_w.store(*width, Ordering::Relaxed);
                    guest_h.store(*height, Ordering::Relaxed);
                }
                gate.notify_dirty();
                emit_frame(display_tx, &mut arbiter, &mut automation, gate, ev).await;
                if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                    listener.reply_method_return(msg.serial, "", &[]).await?;
                }
            }
            Err(err) => {
                warn!(console_idx, err = %err, "dbus scanout_dmabuf2 rejected");
                if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                    listener
                        .reply_error(msg.serial, "org.qemu.Display1.Error.Failed", &err)
                        .await?;
                }
            }
        },
        "ScanoutDMABUF" => match parse_scanout_dmabuf_v1(msg, console_idx) {
            Ok(ev) => {
                if let DisplayEvent::ScanoutDmabuf { width, height, .. } = &ev {
                    guest_w.store(*width, Ordering::Relaxed);
                    guest_h.store(*height, Ordering::Relaxed);
                }
                gate.notify_dirty();
                emit_frame(display_tx, &mut arbiter, &mut automation, gate, ev).await;
                if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                    listener.reply_method_return(msg.serial, "", &[]).await?;
                }
            }
            Err(err) => {
                warn!(console_idx, err = %err, "dbus scanout_dmabuf rejected");
                if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                    listener
                        .reply_error(msg.serial, "org.qemu.Display1.Error.Failed", &err)
                        .await?;
                }
            }
        },
        "UpdateDMABUF" => {
            if msg.body.len() >= 16 {
                let x = i32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                let y = i32::from_le_bytes(msg.body[4..8].try_into().unwrap());
                let width = i32::from_le_bytes(msg.body[8..12].try_into().unwrap());
                let height = i32::from_le_bytes(msg.body[12..16].try_into().unwrap());
                gate.observe_display_update();
                let reply_expected = msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0;
                let (ack, ack_rx) = if reply_expected {
                    let (tx, rx) = oneshot::channel();
                    (Some(tx), Some(rx))
                } else {
                    (None, None)
                };
                let deadline = tokio::time::Instant::now() + DMABUF_UPDATE_ACK_TIMEOUT;
                let emit_fut = emit_frame(
                    display_tx,
                    &mut arbiter,
                    &mut automation,
                    gate,
                    DisplayEvent::UpdateDmabuf {
                        console_idx,
                        x,
                        y,
                        width,
                        height,
                        ack,
                    },
                );
                if let Some(ack_rx) = ack_rx {
                    let acked = matches!(
                        tokio::time::timeout_at(deadline, async {
                            emit_fut.await;
                            ack_rx.await
                        })
                        .await,
                        Ok(Ok(()))
                    );
                    if !acked {
                        warn!(
                            console_idx,
                            "Wayland DMA-BUF update flush acknowledgement timed out"
                        );
                    }
                    listener.reply_method_return(msg.serial, "", &[]).await?;
                } else {
                    emit_fut.await;
                }
            }
        }
        "CursorDefine" => {
            if let Some(ev) = parse_cursor_define(std::mem::take(&mut msg.body)) {
                let _ = display_tx.send(ev).await;
            }
        }
        "MouseSet" => {
            if msg.body.len() >= 12 {
                let x = i32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                let y = i32::from_le_bytes(msg.body[4..8].try_into().unwrap());
                let on = i32::from_le_bytes(msg.body[8..12].try_into().unwrap()) != 0;
                let _ = display_tx.send(DisplayEvent::CursorPos { x, y, on }).await;
            }
        }
        "Disable" => {
            emit_frame(
                display_tx,
                &mut arbiter,
                &mut automation,
                gate,
                DisplayEvent::Disable { console_idx },
            )
            .await;
        }
        other => {
            debug!(
                console_idx,
                member = other,
                "ignoring unhandled dbus listener method"
            );
        }
    }
    Ok(())
}

/// Validates `ScanoutMap(handle: h, offset: u, width: u, height: u, stride: u,
/// pixman_format: u)` against strict integer-overflow and `fstat` backing-file
/// bounds before transferring ownership of `OwnedFd` zero-copy.
pub fn parse_and_validate_scanout_map(
    msg: &mut DBusMessage,
    console_idx: u32,
) -> Result<DisplayEvent, String> {
    if msg.body.len() < 24 {
        return Err(format!("short ScanoutMap body ({} bytes)", msg.body.len()));
    }
    let handle_idx = u32::from_le_bytes(msg.body[0..4].try_into().unwrap()) as usize;
    let offset = u32::from_le_bytes(msg.body[4..8].try_into().unwrap());
    let width = u32::from_le_bytes(msg.body[8..12].try_into().unwrap());
    let height = u32::from_le_bytes(msg.body[12..16].try_into().unwrap());
    let stride = u32::from_le_bytes(msg.body[16..20].try_into().unwrap());
    let pixman_format = u32::from_le_bytes(msg.body[20..24].try_into().unwrap());

    if !is_native_xrgb_pixman(pixman_format) {
        return Err(format!("unsupported pixman format 0x{pixman_format:x}"));
    }
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(format!("invalid dimensions {width}x{height}"));
    }
    let min_stride = u64::from(width) * 4;
    if u64::from(stride) < min_stride {
        return Err(format!(
            "stride {stride} smaller than row width {min_stride}"
        ));
    }
    if handle_idx >= msg.fds.len() {
        return Err(format!(
            "missing SCM_RIGHTS fd for handle {handle_idx} (have {})",
            msg.fds.len()
        ));
    }

    let file = std::fs::File::from(msg.fds.swap_remove(handle_idx));
    let st = file
        .metadata()
        .map_err(|e| format!("fstat scanout map fd: {e}"))?;
    if st.len() == 0 {
        return Err("empty scanout map backing file (size=0)".to_string());
    }

    // A console may occupy part of a wider shared framebuffer (e.g. Xorg placing
    // two side-by-side screens in one backing buffer, where Console_1 starts at
    // `offset = left_w * 4` within row 0), or a packed image (`width * 4 == stride`)
    // may start after a byte header prefix (e.g. `offset = 4096`). Validate that
    // each row stays within `stride` and that the backing file covers the prefix
    // plus all displayed rows; refusing valid layouts causes QEMU 10.x `ddl_scanout`
    // inline fallback to over-read past the end of the framebuffer and segfault.
    let left = crate::types::scanout_left_bytes(offset, width, stride);
    if !offset.is_multiple_of(4)
        || (left != 0 && !stride.is_multiple_of(4))
        || u64::from(left) + u64::from(width) * 4 > u64::from(stride)
    {
        return Err(format!(
            "scanout map row overflow: offset={offset} width={width} stride={stride}"
        ));
    }
    let end = u64::from(height)
        .checked_mul(u64::from(stride))
        .and_then(|rows| rows.checked_add(u64::from(offset - left)))
        .ok_or_else(|| "scanout map offset+size overflow".to_string())?;
    let file_size = st.len();
    if end > file_size || end > i32::MAX as u64 {
        return Err(format!(
            "scanout map bounds overflow: offset={offset} end={end} file={file_size}"
        ));
    }

    Ok(DisplayEvent::ScanoutMap {
        console_idx,
        fd: file.into(),
        backing_id: (st.dev(), st.ino()),
        offset,
        width,
        height,
        stride,
        pixman_format,
        damage: None,
        lease: None,
    })
}

/// Extracts `body[start..end]` as an owned payload by shifting it to the front
/// of the already-owned message body (one in-place `memmove`, zero heap
/// allocations) instead of copying an 8 MiB inline frame into a fresh `Vec`.
fn take_payload(mut body: Vec<u8>, start: usize, end: usize) -> Vec<u8> {
    body.truncate(end);
    body.drain(..start);
    body
}

fn parse_scanout_inline(body: Vec<u8>, console_idx: u32) -> Option<DisplayEvent> {
    if body.len() < 20 {
        return None;
    }
    let width = u32::from_le_bytes(body[0..4].try_into().ok()?);
    let height = u32::from_le_bytes(body[4..8].try_into().ok()?);
    let stride = u32::from_le_bytes(body[8..12].try_into().ok()?);
    let pixman_format = u32::from_le_bytes(body[12..16].try_into().ok()?);
    let len = u32::from_le_bytes(body[16..20].try_into().ok()?) as usize;
    if !is_native_xrgb_pixman(pixman_format)
        || width == 0
        || height == 0
        || width > 16384
        || height > 16384
        || u64::from(stride) < u64::from(width) * 4
    {
        return None;
    }
    let end = 20usize.checked_add(len)?;
    if end > body.len() {
        return None;
    }
    Some(DisplayEvent::ScanoutInline {
        console_idx,
        width,
        height,
        stride,
        pixman_format,
        data: take_payload(body, 20, end),
    })
}

fn parse_update_inline(body: Vec<u8>, console_idx: u32) -> Option<DisplayEvent> {
    if body.len() < 28 {
        return None;
    }
    let x = i32::from_le_bytes(body[0..4].try_into().ok()?);
    let y = i32::from_le_bytes(body[4..8].try_into().ok()?);
    let width = i32::from_le_bytes(body[8..12].try_into().ok()?);
    let height = i32::from_le_bytes(body[12..16].try_into().ok()?);
    let stride = u32::from_le_bytes(body[16..20].try_into().ok()?);
    let pixman_format = u32::from_le_bytes(body[20..24].try_into().ok()?);
    let len = u32::from_le_bytes(body[24..28].try_into().ok()?) as usize;
    if !is_native_xrgb_pixman(pixman_format)
        || width <= 0
        || height <= 0
        || u64::from(stride) < u64::from(width as u32) * 4
    {
        return None;
    }
    let end = 28usize.checked_add(len)?;
    if end > body.len() {
        return None;
    }
    Some(DisplayEvent::UpdateInline {
        console_idx,
        x,
        y,
        width,
        height,
        stride,
        pixman_format,
        data: take_payload(body, 28, end),
    })
}

/// Parses `org.qemu.Display1.Listener.CursorDefine(i, i, i, i, ay)`.
pub fn parse_cursor_define(body: Vec<u8>) -> Option<DisplayEvent> {
    if body.len() < 20 {
        return None;
    }
    let width = i32::from_le_bytes(body[0..4].try_into().ok()?);
    let height = i32::from_le_bytes(body[4..8].try_into().ok()?);
    let hot_x = i32::from_le_bytes(body[8..12].try_into().ok()?);
    let hot_y = i32::from_le_bytes(body[12..16].try_into().ok()?);
    let len = u32::from_le_bytes(body[16..20].try_into().ok()?) as usize;
    let end = 20usize.checked_add(len)?;
    if width < 0 || height < 0 || width > 1024 || height > 1024 || end > body.len() {
        return None;
    }
    Some(DisplayEvent::CursorDefine {
        width,
        height,
        hot_x,
        hot_y,
        data: take_payload(body, 20, end),
    })
}

/// Parses `org.qemu.Display1.Listener.ScanoutDMABUF(h, u, u, u, u, t, b)`.
pub fn parse_scanout_dmabuf_v1(
    msg: &mut DBusMessage,
    console_idx: u32,
) -> Result<DisplayEvent, String> {
    // Offsets: h(0), w(4), h(8), stride(12), fourcc(16), pad(20..24), modifier(24..32), y0_top(32..36)
    if msg.body.len() < 36 {
        return Err(format!(
            "short ScanoutDMABUF body ({} bytes)",
            msg.body.len()
        ));
    }
    let handle_idx = u32::from_le_bytes(msg.body[0..4].try_into().unwrap()) as usize;
    let width = u32::from_le_bytes(msg.body[4..8].try_into().unwrap());
    let height = u32::from_le_bytes(msg.body[8..12].try_into().unwrap());
    let stride = u32::from_le_bytes(msg.body[12..16].try_into().unwrap());
    let fourcc = u32::from_le_bytes(msg.body[16..20].try_into().unwrap());
    let modifier = u64::from_le_bytes(msg.body[24..32].try_into().unwrap());
    let y0_top = u32::from_le_bytes(msg.body[32..36].try_into().unwrap()) != 0;

    if width == 0 || height == 0 || width > 16384 || height > 16384 || stride == 0 {
        return Err(format!(
            "invalid DMABUF dimensions {width}x{height} stride={stride}"
        ));
    }
    if handle_idx >= msg.fds.len() {
        return Err(format!(
            "missing SCM_RIGHTS fd for DMABUF handle {handle_idx}"
        ));
    }
    let fd = msg.fds.swap_remove(handle_idx);
    Ok(DisplayEvent::ScanoutDmabuf {
        console_idx,
        fds: vec![fd],
        offsets: vec![0],
        strides: vec![stride],
        x: 0,
        y: 0,
        width,
        height,
        backing_width: width,
        backing_height: height,
        fourcc,
        modifier,
        y0_top,
    })
}

/// Parses `org.qemu.Display1.Listener.Unix.ScanoutDMABUF2(ah, u, u, u, u, au, au, u, u, u, u, t, b)`.
pub fn parse_scanout_dmabuf2(
    msg: &mut DBusMessage,
    console_idx: u32,
) -> Result<DisplayEvent, String> {
    let body = &msg.body;
    let read_u32 = |off: &mut usize| -> Result<u32, String> {
        *off = align(*off, 4);
        if *off + 4 > body.len() {
            return Err("truncated ScanoutDMABUF2 u32".to_string());
        }
        let v = u32::from_le_bytes(body[*off..*off + 4].try_into().unwrap());
        *off += 4;
        Ok(v)
    };
    let read_u32_array = |off: &mut usize| -> Result<Vec<u32>, String> {
        let byte_len = read_u32(off)? as usize;
        if !byte_len.is_multiple_of(4) || *off + byte_len > body.len() {
            return Err("truncated ScanoutDMABUF2 u32 array".to_string());
        }
        let count = byte_len / 4;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(read_u32(off)?);
        }
        Ok(out)
    };

    let mut off = 0usize;
    let handle_indices = read_u32_array(&mut off)?;
    let x = read_u32(&mut off)?;
    let y = read_u32(&mut off)?;
    let width = read_u32(&mut off)?;
    let height = read_u32(&mut off)?;
    let offsets = read_u32_array(&mut off)?;
    let strides = read_u32_array(&mut off)?;
    let num_planes = read_u32(&mut off)? as usize;
    let fourcc = read_u32(&mut off)?;
    let backing_width = read_u32(&mut off)?;
    let backing_height = read_u32(&mut off)?;

    off = align(off, 8);
    if off + 12 > body.len() {
        return Err("truncated ScanoutDMABUF2 modifier/y0_top".to_string());
    }
    let modifier = u64::from_le_bytes(body[off..off + 8].try_into().unwrap());
    let y0_top = u32::from_le_bytes(body[off + 8..off + 12].try_into().unwrap()) != 0;

    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(format!("invalid DMABUF2 dimensions {width}x{height}"));
    }
    if backing_width == 0
        || backing_height == 0
        || backing_width > 16384
        || backing_height > 16384
        || x.checked_add(width)
            .is_none_or(|right| right > backing_width)
        || y.checked_add(height)
            .is_none_or(|bottom| bottom > backing_height)
    {
        return Err(format!(
            "DMABUF2 source {x},{y} {width}x{height} exceeds backing {backing_width}x{backing_height}"
        ));
    }
    if num_planes == 0
        || num_planes > 4
        || handle_indices.len() != num_planes
        || offsets.len() != num_planes
        || strides.len() != num_planes
        || strides.contains(&0)
    {
        return Err(format!(
            "invalid DMABUF2 planes={num_planes} handles={} offsets={} strides={}",
            handle_indices.len(),
            offsets.len(),
            strides.len()
        ));
    }

    let mut fds = Vec::with_capacity(num_planes);
    let mut pool: Vec<Option<std::os::fd::OwnedFd>> = msg.fds.drain(..).map(Some).collect();
    for &idx in handle_indices.iter().take(num_planes) {
        let idx = idx as usize;
        let slot = pool
            .get_mut(idx)
            .ok_or_else(|| format!("missing SCM_RIGHTS fd for DMABUF2 handle {idx}"))?;
        let fd = slot
            .take()
            .ok_or_else(|| format!("duplicate DMABUF2 handle index {idx}"))?;
        fds.push(fd);
    }

    Ok(DisplayEvent::ScanoutDmabuf {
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::wire::{DBUS_TYPE_METHOD_RETURN, enc_basic, unix_socketpair};
    use crate::types::PIXMAN_X8R8G8B8;
    use std::io::Write;

    fn test_config() -> Config {
        Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/tmp/qmp.sock".to_string()),
                _ => None,
            },
            |_| Ok(vec![]),
        )
        .unwrap()
    }

    #[test]
    fn ui_info_geometry_scales_physical_pixels_and_edid() {
        assert_eq!(
            compute_ui_info_geometry(1920, 1080, 120),
            (1920, 1080, 508, 286)
        );
        assert_eq!(
            compute_ui_info_geometry(1920, 1080, 180),
            (2880, 1620, 508, 286)
        );
        assert_eq!(
            compute_ui_info_geometry(1920, 1080, 240),
            (3840, 2160, 508, 286)
        );
        assert_eq!(
            compute_ui_info_geometry(1920, 1080, 0),
            compute_ui_info_geometry(1920, 1080, 120)
        );
    }

    #[test]
    fn ui_info_geometry_aligns_and_clamps_safely() {
        let (w, h, width_mm, height_mm) = compute_ui_info_geometry(1279, 721, 120);
        assert_eq!((w, h), (1280, 722));
        assert_eq!((width_mm, height_mm), (339, 191));

        let (w, h, width_mm, height_mm) = compute_ui_info_geometry(1285, 719, 120);
        assert_eq!((w, h), (1288, 720));
        assert_eq!((width_mm, height_mm), (341, 191));

        assert_eq!(compute_ui_info_geometry(1, 1, 480), (64, 64, 10, 10));
        assert_eq!(
            compute_ui_info_geometry(100, 100, 1),
            compute_ui_info_geometry(100, 100, 120)
        );
        let (w, h, width_mm, _) = compute_ui_info_geometry(16384, 1, 120);
        assert_eq!((w, h), (16384, 64));
        assert_eq!(width_mm, 4095);
        assert_eq!(compute_ui_info_geometry(16384, 16384, 480).0, 16384);
    }

    #[tokio::test]
    async fn scanout_map_validates_bounds_and_replies_synchronously() {
        let (a, b) = unix_socketpair().unwrap();
        let mut peer = DBusConn::from_authenticated_stream(a);
        let mut listener = DBusConn::from_authenticated_stream(b);

        // Create a real backing file with enough bytes for 16x16x4 = 1024 bytes + 64 offset.
        let path = std::env::temp_dir().join(format!(
            "sq-scanout-map-test-{}",
            rustix::process::getpid().as_raw_nonzero()
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.write_all(&vec![0xABu8; 4096]).unwrap();

        let (tx, mut rx) = mpsc::channel(8);
        let gw = AtomicU32::new(0);
        let gh = AtomicU32::new(0);
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);
        let cfg = test_config();

        // Send valid ScanoutMap(handle=0, offset=64, w=16, h=16, stride=64, x8r8g8b8)
        peer.call(
            "/org/qemu/Display1/Listener",
            DBUS_LISTENER_UNIX_MAP_IFACE,
            "ScanoutMap",
            "huuuuu",
            &[
                DBusVal::UnixFd(0),
                DBusVal::Uint32(64),
                DBusVal::Uint32(16),
                DBusVal::Uint32(16),
                DBusVal::Uint32(64),
                DBusVal::Uint32(PIXMAN_X8R8G8B8),
            ],
            Some(f.as_fd()),
        )
        .await
        .unwrap();

        let msg = listener.read_message().await.unwrap();
        dispatch_listener_msg(&cfg, 0, &mut listener, msg, &tx, &gw, &gh, &gate)
            .await
            .unwrap();

        // Peer must immediately receive synchronous METHOD_RETURN!
        let reply = peer.read_message().await.unwrap();
        assert_eq!(reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(gw.load(Ordering::Relaxed), 16);
        assert_eq!(gh.load(Ordering::Relaxed), 16);

        let ev = rx.recv().await.unwrap();
        match ev {
            DisplayEvent::ScanoutMap {
                console_idx,
                backing_id,
                offset,
                width,
                height,
                stride,
                pixman_format,
                damage,
                ..
            } => {
                assert_eq!(
                    (console_idx, offset, width, height, stride, pixman_format),
                    (0, 64, 16, 16, 64, PIXMAN_X8R8G8B8)
                );
                let metadata = f.metadata().unwrap();
                assert_eq!(backing_id, (metadata.dev(), metadata.ino()));
                assert_eq!(damage, None);
            }
            other => panic!("expected ScanoutMap, got {other:?}"),
        }

        // Now send an out-of-bounds ScanoutMap -> must receive D-Bus ERROR for inline fallback!
        peer.call(
            "/org/qemu/Display1/Listener",
            DBUS_LISTENER_UNIX_MAP_IFACE,
            "ScanoutMap",
            "huuuuu",
            &[
                DBusVal::UnixFd(0),
                DBusVal::Uint32(4000),
                DBusVal::Uint32(16),
                DBusVal::Uint32(16),
                DBusVal::Uint32(64),
                DBusVal::Uint32(PIXMAN_X8R8G8B8),
            ],
            Some(f.as_fd()),
        )
        .await
        .unwrap();
        let bad = listener.read_message().await.unwrap();
        dispatch_listener_msg(&cfg, 0, &mut listener, bad, &tx, &gw, &gh, &gate)
            .await
            .unwrap();
        let err_reply = peer.read_message().await.unwrap();
        assert_eq!(err_reply.msg_type, DBUS_TYPE_ERROR);
        assert_eq!(err_reply.error_name, "org.qemu.Display1.Error.Failed");

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn properties_get_all_advertises_unix_map_and_dmabuf2() {
        let (a, b) = unix_socketpair().unwrap();
        let mut peer = DBusConn::from_authenticated_stream(a);
        let mut listener = DBusConn::from_authenticated_stream(b);
        let (tx, _rx) = mpsc::channel(4);
        let gw = AtomicU32::new(0);
        let gh = AtomicU32::new(0);
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);
        let cfg = test_config();

        peer.call(
            "/org/qemu/Display1/Listener",
            "org.freedesktop.DBus.Properties",
            "GetAll",
            "s",
            &[DBusVal::Str(DBUS_LISTENER_IFACE)],
            None,
        )
        .await
        .unwrap();

        let msg = listener.read_message().await.unwrap();
        dispatch_listener_msg(&cfg, 0, &mut listener, msg, &tx, &gw, &gh, &gate)
            .await
            .unwrap();
        let reply = peer.read_message().await.unwrap();
        assert_eq!(reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(reply.signature, "a{sv}");
        let body_str = String::from_utf8_lossy(&reply.body);
        assert!(body_str.contains(DBUS_LISTENER_UNIX_MAP_IFACE));
        assert!(body_str.contains(DBUS_LISTENER_DMABUF2_IFACE));
    }

    #[test]
    fn automation_uses_cpu_readable_dbus_capture() {
        let mut cfg = test_config();
        cfg.automation_socket = Some(std::path::PathBuf::from("/run/automation.sock"));
        // Compositor without ext-image-copy-capture sets dmabuf_available=false -> ScanoutMap.
        let without_screencopy = advertised_listener_interfaces(&cfg, false);
        assert!(without_screencopy.contains(&DBUS_LISTENER_UNIX_MAP_IFACE));
        assert!(!without_screencopy.contains(&DBUS_LISTENER_DMABUF2_IFACE));
        // Compositor with ext-image-copy-capture sets dmabuf_available=true -> ScanoutDMABUF2.
        let with_screencopy = advertised_listener_interfaces(&cfg, true);
        assert!(with_screencopy.contains(&DBUS_LISTENER_DMABUF2_IFACE));
    }

    #[test]
    fn dmabuf2_advertisement_requires_compositor_support_and_config() {
        let mut cfg = test_config();
        assert!(
            advertised_listener_interfaces(&cfg, false).contains(&DBUS_LISTENER_UNIX_MAP_IFACE)
        );
        assert!(
            !advertised_listener_interfaces(&cfg, false).contains(&DBUS_LISTENER_DMABUF2_IFACE)
        );
        assert!(advertised_listener_interfaces(&cfg, true).contains(&DBUS_LISTENER_DMABUF2_IFACE));
        cfg.dbus_dmabuf = false;
        assert!(!advertised_listener_interfaces(&cfg, true).contains(&DBUS_LISTENER_DMABUF2_IFACE));
    }

    #[tokio::test]
    async fn update_map_does_not_rearm_idle_pump_gate() {
        let (a, b) = unix_socketpair().unwrap();
        let mut peer = DBusConn::from_authenticated_stream(a);
        let mut listener = DBusConn::from_authenticated_stream(b);
        let (tx, mut rx) = mpsc::channel(4);
        let gw = AtomicU32::new(1920);
        let gh = AtomicU32::new(1080);
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);
        let cfg = test_config();

        assert!(!gate.is_active());
        peer.call_no_reply(
            "/org/qemu/Display1/Listener",
            DBUS_LISTENER_UNIX_MAP_IFACE,
            "UpdateMap",
            "iiii",
            &[
                DBusVal::Int32(0),
                DBusVal::Int32(0),
                DBusVal::Int32(32),
                DBusVal::Int32(32),
            ],
        )
        .await
        .unwrap();
        let msg = listener.read_message().await.unwrap();
        dispatch_listener_msg(&cfg, 1, &mut listener, msg, &tx, &gw, &gh, &gate)
            .await
            .unwrap();
        assert!(
            !gate.is_active(),
            "UpdateMap must NOT re-arm pump gate (prevents BQL self-rearming loop)"
        );
        assert!(matches!(
            rx.recv().await.unwrap(),
            DisplayEvent::UpdateMap {
                console_idx: 1,
                x: 0,
                y: 0,
                width: 32,
                height: 32
            }
        ));
    }

    #[tokio::test]
    async fn update_dmabuf_replies_only_after_wayland_ack() {
        let (a, b) = unix_socketpair().unwrap();
        let mut peer = DBusConn::from_authenticated_stream(a);
        let mut listener = DBusConn::from_authenticated_stream(b);
        let (tx, mut rx) = mpsc::channel(4);
        let gw = AtomicU32::new(1920);
        let gh = AtomicU32::new(1080);
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);
        let cfg = test_config();

        peer.call(
            "/org/qemu/Display1/Listener",
            DBUS_LISTENER_DMABUF2_IFACE,
            "UpdateDMABUF",
            "iiii",
            &[
                DBusVal::Int32(4),
                DBusVal::Int32(8),
                DBusVal::Int32(32),
                DBusVal::Int32(16),
            ],
            None,
        )
        .await
        .unwrap();
        let msg = listener.read_message().await.unwrap();
        let dispatch = tokio::spawn(async move {
            dispatch_listener_msg(&cfg, 0, &mut listener, msg, &tx, &gw, &gh, &gate).await
        });

        let event = timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let ack = match event {
            DisplayEvent::UpdateDmabuf {
                console_idx,
                x,
                y,
                width,
                height,
                ack,
            } => {
                assert_eq!((console_idx, x, y, width, height), (0, 4, 8, 32, 16));
                ack.expect("reply-carrying update must include ack")
            }
            other => panic!("expected UpdateDmabuf, got {other:?}"),
        };
        assert!(
            timeout(Duration::from_millis(20), peer.read_message())
                .await
                .is_err(),
            "QEMU must not receive a reply before the Wayland flush"
        );
        ack.send(()).unwrap();
        dispatch.await.unwrap().unwrap();
        let reply = peer.read_message().await.unwrap();
        assert_eq!(reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(DMABUF_UPDATE_ACK_TIMEOUT, Duration::from_millis(100));
    }

    #[tokio::test]
    async fn input_state_handles_key_wheel_touch_resize_and_release_all() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let client = Arc::new(Mutex::new(writer));
        let mut qemu = DBusConn::from_authenticated_stream(b);

        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let mut state = DBusInputState::new(client, gw, gh);
        state.key_pacer = HidKeyPacer::new(Duration::ZERO, HID_KEY_BURST);

        // Key down (evdev 30 = KeyA -> 0x1E)
        assert!(
            state
                .handle_event(InputEvent::Key {
                    evdev_code: 30,
                    pressed: true
                })
                .await
                .unwrap()
        );
        let m = qemu.read_message().await.unwrap();
        assert_eq!(m.iface, DBUS_KEYBOARD_IFACE);
        assert_eq!(m.member, "Press");
        assert_eq!(m.flags, DBUS_FLAG_NO_REPLY_EXPECTED);
        assert_eq!(u32::from_le_bytes(m.body[0..4].try_into().unwrap()), 0x1E);

        // Wheel up 2 detents -> 2 Presses of button 3 (NO Release!)
        assert!(
            state
                .handle_event(InputEvent::PointerAxis {
                    console_idx: 0,
                    vertical_steps: 2,
                    horizontal_steps: 0
                })
                .await
                .unwrap()
        );
        for _ in 0..2 {
            let m = qemu.read_message().await.unwrap();
            assert_eq!(m.iface, DBUS_MOUSE_IFACE);
            assert_eq!(m.member, "Press");
            assert_eq!(
                u32::from_le_bytes(m.body[0..4].try_into().unwrap()),
                QEMU_BTN_WHEEL_UP
            );
        }

        // Touch Begin at half-size surface -> scaled to 1920x1080 guest pixels!
        assert!(
            state
                .handle_event(InputEvent::Touch {
                    console_idx: 0,
                    kind: TouchKind::Begin,
                    slot: 3,
                    x: 480.0,
                    y: 270.0,
                    surface_w: 960,
                    surface_h: 540,
                })
                .await
                .unwrap()
        );
        let mt = qemu.read_message().await.unwrap();
        assert_eq!(mt.iface, DBUS_MULTITOUCH_IFACE);
        assert_eq!(mt.member, "SendEvent");
        assert_eq!(mt.signature, "utdd");
        // u32 kind at [0..4], 4-byte align pad [4..8], u64 slot [8..16], f64 x [16..24], f64 y [24..32]
        assert_eq!(mt.body.len(), 32);
        assert_eq!(u32::from_le_bytes(mt.body[0..4].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(mt.body[8..16].try_into().unwrap()), 3);
        assert_eq!(
            f64::from_le_bytes(mt.body[16..24].try_into().unwrap()),
            960.0
        );
        assert_eq!(
            f64::from_le_bytes(mt.body[24..32].try_into().unwrap()),
            540.0
        );

        // Resize -> one physical-pixel SetUIInfo call with EDID dimensions.
        assert!(
            state
                .handle_event(InputEvent::Resize {
                    console_idx: 0,
                    width: 1600,
                    height: 900,
                    scale_120: 180,
                    width_mm: 0,
                    height_mm: 0,
                    refresh_mhz: 0,
                })
                .await
                .unwrap()
        );
        let m1 = qemu.read_message().await.unwrap();
        assert_eq!(m1.iface, DBUS_CONSOLE_IFACE);
        assert_eq!(m1.member, "SetUIInfo");
        assert_eq!(u16::from_le_bytes(m1.body[0..2].try_into().unwrap()), 423);
        assert_eq!(u16::from_le_bytes(m1.body[2..4].try_into().unwrap()), 238);
        assert_eq!(
            u32::from_le_bytes(m1.body[12..16].try_into().unwrap()),
            2400
        );
        assert_eq!(
            u32::from_le_bytes(m1.body[16..20].try_into().unwrap()),
            1350
        );

        // ReleaseAll lifts held KeyA!
        assert!(!state.handle_event(InputEvent::ReleaseAll).await.unwrap());
        let rel = qemu.read_message().await.unwrap();
        assert_eq!(rel.iface, DBUS_KEYBOARD_IFACE);
        assert_eq!(rel.member, "Release");
        assert_eq!(u32::from_le_bytes(rel.body[0..4].try_into().unwrap()), 0x1E);
    }

    #[tokio::test]
    async fn usbredir_input_preboot_handoff_pointer_routing_and_disconnect_fallback() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let client = Arc::new(Mutex::new(writer));
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let input = UsbRedirInput::new_for_test(false);
        let mut state = DBusInputState::new(
            client,
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );
        state.key_pacer = HidKeyPacer::new(Duration::ZERO, HID_KEY_BURST);
        state.set_usb_input(Some(input.clone()));

        state
            .handle_event(InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            })
            .await
            .unwrap();
        let message = qemu.read_message().await.unwrap();
        assert_eq!(
            (message.iface.as_str(), message.member.as_str()),
            (DBUS_KEYBOARD_IFACE, "Press")
        );
        state
            .handle_event(InputEvent::PointerButton {
                console_idx: 0,
                linux_button: 0x110,
                pressed: true,
            })
            .await
            .unwrap();
        let message = qemu.read_message().await.unwrap();
        assert_eq!(
            (message.iface.as_str(), message.member.as_str()),
            (DBUS_MOUSE_IFACE, "Press")
        );

        input.set_ready_for_test(true);
        assert!(
            state
                .handle_event(InputEvent::Key {
                    evdev_code: 46,
                    pressed: true,
                })
                .await
                .unwrap()
        );
        assert!(state.using_any_usb());
        for (iface, member) in [
            (DBUS_KEYBOARD_IFACE, "Release"),
            (DBUS_MOUSE_IFACE, "Release"),
        ] {
            let message = qemu.read_message().await.unwrap();
            assert_eq!(
                (message.iface.as_str(), message.member.as_str()),
                (iface, member)
            );
        }
        assert_eq!(
            input.take_keyboard_reports_for_test(),
            vec![[0, 0, 6, 0, 0, 0, 0, 0]]
        );

        assert!(
            state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 1919.0,
                    y: 1079.0,
                    surface_w: 1920,
                    surface_h: 1080,
                    delta: None,
                })
                .await
                .unwrap()
        );
        state
            .handle_event(InputEvent::PointerButton {
                console_idx: 0,
                linux_button: 0x110,
                pressed: true,
            })
            .await
            .unwrap();
        state
            .handle_event(InputEvent::PointerButton {
                console_idx: 0,
                linux_button: 0x110,
                pressed: false,
            })
            .await
            .unwrap();
        state
            .handle_event(InputEvent::PointerAxis {
                console_idx: 0,
                vertical_steps: 2,
                horizontal_steps: -1,
            })
            .await
            .unwrap();
        let tablet = input.take_tablet_reports_for_test();
        assert_eq!(tablet.len(), 3);
        assert_eq!(tablet[0], [1, 0xFF, 0x7F, 0xFF, 0x7F, 0, 0]);
        assert_eq!(tablet[1][0], 0);
        assert_eq!((tablet[2][5] as i8, tablet[2][6] as i8), (2, -1));

        state
            .handle_event(InputEvent::PointerMotionRel {
                console_idx: 0,
                dx: 5.0,
                dy: -3.0,
            })
            .await
            .unwrap();
        for pressed in [true, false] {
            state
                .handle_event(InputEvent::PointerButton {
                    console_idx: 0,
                    linux_button: 0x111,
                    pressed,
                })
                .await
                .unwrap();
        }
        state
            .handle_event(InputEvent::PointerAxis {
                console_idx: 0,
                vertical_steps: -2,
                horizontal_steps: 1,
            })
            .await
            .unwrap();
        let relative = input.take_relative_reports_for_test();
        assert_eq!(relative.len(), 3);
        assert_eq!(relative[0][0], 2);
        assert_eq!(relative[1][0], 0);
        assert_eq!(i16::from_le_bytes([relative[2][1], relative[2][2]]), 5);
        assert_eq!(i16::from_le_bytes([relative[2][3], relative[2][4]]), -3);
        assert_eq!((relative[2][5] as i8, relative[2][6] as i8), (-2, 1));

        state
            .handle_event(InputEvent::Touch {
                console_idx: 0,
                kind: TouchKind::Begin,
                slot: 1,
                x: 10.0,
                y: 20.0,
                surface_w: 1920,
                surface_h: 1080,
            })
            .await
            .unwrap();
        assert_eq!(
            qemu.read_message().await.unwrap().iface,
            DBUS_MULTITOUCH_IFACE
        );
        state
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1280,
                height: 720,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        assert_eq!(qemu.read_message().await.unwrap().member, "SetUIInfo");

        input.set_ready_for_test(false);
        state
            .handle_event(InputEvent::Key {
                evdev_code: 32,
                pressed: true,
            })
            .await
            .unwrap();
        assert!(!state.using_any_usb());
        assert_eq!(input.take_keyboard_reports_for_test(), vec![[0; 8]]);
        let message = qemu.read_message().await.unwrap();
        assert_eq!(
            (message.iface.as_str(), message.member.as_str()),
            (DBUS_KEYBOARD_IFACE, "Press")
        );
        state.handle_event(InputEvent::ReleaseAll).await.unwrap();
        assert_eq!(qemu.read_message().await.unwrap().member, "Release");

        assert_eq!(normalize_hid_axis(0, 1920), 0);
        assert_eq!(normalize_hid_axis(960, 1920), 16392);
        assert_eq!(normalize_hid_axis(1919, 1920), 32767);
        assert_eq!(normalize_hid_axis(5000, 1920), 32767);
        assert_eq!(normalize_hid_axis(0, 0), 0);
    }

    #[tokio::test]
    async fn usbredir_release_all_bypasses_dbus_and_clears_every_interface() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let input = UsbRedirInput::new_for_test(true);
        let mut state = DBusInputState::new(
            Arc::new(Mutex::new(writer)),
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );
        state.set_usb_input(Some(input.clone()));
        for (evdev_code, pressed) in [(125, true), (46, true)] {
            state
                .handle_event(InputEvent::Key {
                    evdev_code,
                    pressed,
                })
                .await
                .unwrap();
        }
        state
            .handle_event(InputEvent::PointerButton {
                console_idx: 0,
                linux_button: 0x110,
                pressed: true,
            })
            .await
            .unwrap();
        input.take_keyboard_reports_for_test();
        input.take_tablet_reports_for_test();

        state.handle_event(InputEvent::ReleaseAll).await.unwrap();
        assert!(!state.using_any_usb());
        assert_eq!(input.take_keyboard_reports_for_test(), vec![[0; 8]]);
        assert_eq!(input.take_tablet_reports_for_test()[0][0], 0);
        assert!(
            timeout(Duration::from_millis(20), qemu.read_message())
                .await
                .is_err(),
            "USB ReleaseAll must not emit D-Bus Keyboard/Mouse calls"
        );
    }

    #[tokio::test]
    async fn relative_pointer_routes_cleanly_for_non_abs_uinput_and_abs_fallback() {
        // 1. Relative-only QEMU mouse (`mouse_is_absolute = false`) -> Mouse.RelMotion("ii")
        {
            let (a, b) = unix_socketpair().unwrap();
            let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
            let mut qemu = DBusConn::from_authenticated_stream(b);
            let mut state = DBusInputState::new_multi(
                Arc::new(Mutex::new(writer)),
                [Arc::new(AtomicU32::new(1920)), Arc::new(AtomicU32::new(0))],
                [Arc::new(AtomicU32::new(1080)), Arc::new(AtomicU32::new(0))],
                false,
                None,
            );
            // Sub-pixel deltas accumulate without dropping movement.
            assert!(
                !state
                    .handle_event(InputEvent::PointerMotionRel {
                        console_idx: 0,
                        dx: 0.6,
                        dy: -0.4,
                    })
                    .await
                    .unwrap()
            );
            assert!(
                state
                    .handle_event(InputEvent::PointerMotionRel {
                        console_idx: 0,
                        dx: 0.6,
                        dy: -0.8,
                    })
                    .await
                    .unwrap()
            );
            let msg = qemu.read_message().await.unwrap();
            assert_eq!(msg.path, DBUS_CONSOLE_OBJ);
            assert_eq!(msg.iface, DBUS_MOUSE_IFACE);
            assert_eq!(msg.member, "RelMotion");
            assert_eq!(msg.signature, "ii");
            assert_eq!(i32::from_le_bytes(msg.body[0..4].try_into().unwrap()), 1);
            assert_eq!(i32::from_le_bytes(msg.body[4..8].try_into().unwrap()), -1);
        }

        // 2. Tablet attached (`mouse_is_absolute = true`) + ready uinput relative mouse -> EV_REL channel
        {
            let (a, _b) = unix_socketpair().unwrap();
            let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
            let (rel_tx, mut rel_rx) = mpsc::channel(8);
            let rel_handle = RelativeMouseHandle::new_for_test(rel_tx, true);
            let mut state = DBusInputState::new_multi(
                Arc::new(Mutex::new(writer)),
                [Arc::new(AtomicU32::new(1920)), Arc::new(AtomicU32::new(0))],
                [Arc::new(AtomicU32::new(1080)), Arc::new(AtomicU32::new(0))],
                true,
                Some(rel_handle),
            );
            assert!(
                state
                    .handle_event(InputEvent::PointerMotionRel {
                        console_idx: 0,
                        dx: 12.0,
                        dy: -7.0,
                    })
                    .await
                    .unwrap()
            );
            assert_eq!(rel_rx.try_recv().unwrap(), (12, -7));
        }

        // 3. Tablet attached (`mouse_is_absolute = true`) + no uinput -> clamped SetAbsPosition fallback
        {
            let (a, b) = unix_socketpair().unwrap();
            let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
            let mut qemu = DBusConn::from_authenticated_stream(b);
            let mut state = DBusInputState::new_multi(
                Arc::new(Mutex::new(writer)),
                [Arc::new(AtomicU32::new(100)), Arc::new(AtomicU32::new(0))],
                [Arc::new(AtomicU32::new(50)), Arc::new(AtomicU32::new(0))],
                true,
                None,
            );
            // Seed abs position at (90, 5), then push (+20, -10) -> clamped to (99, 0)
            state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 90.0,
                    y: 5.0,
                    surface_w: 100,
                    surface_h: 50,
                    delta: None,
                })
                .await
                .unwrap();
            let _seed = qemu.read_message().await.unwrap();

            state
                .handle_event(InputEvent::PointerMotionRel {
                    console_idx: 0,
                    dx: 20.0,
                    dy: -10.0,
                })
                .await
                .unwrap();
            let msg = qemu.read_message().await.unwrap();
            assert_eq!(msg.iface, DBUS_MOUSE_IFACE);
            assert_eq!(msg.member, "SetAbsPosition");
            assert_eq!(u32::from_le_bytes(msg.body[0..4].try_into().unwrap()), 99);
            assert_eq!(u32::from_le_bytes(msg.body[4..8].try_into().unwrap()), 0);
        }
    }

    #[tokio::test]
    async fn secondary_console_routes_pointer_resize_and_disable_to_console_1() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let gw0 = Arc::new(AtomicU32::new(1920));
        let gh0 = Arc::new(AtomicU32::new(1080));
        let gw1 = Arc::new(AtomicU32::new(1280));
        let gh1 = Arc::new(AtomicU32::new(720));
        let mut state = DBusInputState::new_multi(
            Arc::new(Mutex::new(writer)),
            [gw0, Arc::clone(&gw1)],
            [gh0, Arc::clone(&gh1)],
            true,
            None,
        );

        // Resize Console_1 -> SetUIInfo with xoff from the primary fallback width.
        state
            .handle_event(InputEvent::Resize {
                console_idx: 1,
                width: 1280,
                height: 720,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let m1 = qemu.read_message().await.unwrap();
        assert_eq!(m1.path, DBUS_CONSOLE_1_OBJ);
        assert_eq!(m1.member, "SetUIInfo");
        // qq (4 bytes) + xoff i32 at [4..8]
        assert_eq!(i32::from_le_bytes(m1.body[4..8].try_into().unwrap()), 1920);

        // PointerMotionAbs on Console_1 routes to Console_1 scaled against 1280x720
        state
            .handle_event(InputEvent::PointerMotionAbs {
                console_idx: 1,
                x: 640.0,
                y: 360.0,
                surface_w: 1280,
                surface_h: 720,
                delta: None,
            })
            .await
            .unwrap();
        let mp = qemu.read_message().await.unwrap();
        assert_eq!(mp.path, DBUS_CONSOLE_1_OBJ);
        assert_eq!(mp.member, "SetAbsPosition");
        assert_eq!(u32::from_le_bytes(mp.body[0..4].try_into().unwrap()), 640);
        assert_eq!(u32::from_le_bytes(mp.body[4..8].try_into().unwrap()), 360);

        // A same-turn HiDPI primary resize is the xoff source, never stale guest_w0.
        state
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1600,
                height: 900,
                scale_120: 240,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        assert_eq!(qemu.read_message().await.unwrap().member, "SetUIInfo");
        let reemitted_sec = qemu.read_message().await.unwrap();
        assert_eq!(reemitted_sec.path, DBUS_CONSOLE_1_OBJ);
        assert_eq!(reemitted_sec.member, "SetUIInfo");
        assert_eq!(
            i32::from_le_bytes(reemitted_sec.body[4..8].try_into().unwrap()),
            3200
        );
        state
            .handle_event(InputEvent::Resize {
                console_idx: 1,
                width: 1280,
                height: 720,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let secondary = qemu.read_message().await.unwrap();
        assert_eq!(secondary.path, DBUS_CONSOLE_1_OBJ);
        assert_eq!(
            i32::from_le_bytes(secondary.body[4..8].try_into().unwrap()),
            3200
        );

        // OutputDisable on Console_1 sends zero-sized SetUIInfo and zeroes guest_w1/h1
        state
            .handle_event(InputEvent::OutputDisable { console_idx: 1 })
            .await
            .unwrap();
        let md = qemu.read_message().await.unwrap();
        assert_eq!(md.path, DBUS_CONSOLE_1_OBJ);
        assert_eq!(md.member, "SetUIInfo");
        assert_eq!(u32::from_le_bytes(md.body[12..16].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(md.body[16..20].try_into().unwrap()), 0);
        assert_eq!(gw1.load(Ordering::Relaxed), 0);
        assert_eq!(gh1.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn parses_dbus_variant_bool_and_console_paths() {
        assert_eq!(dbus_console_path(0), DBUS_CONSOLE_OBJ);
        assert_eq!(dbus_console_path(1), DBUS_CONSOLE_1_OBJ);
        assert_eq!(dbus_console_path(2), "/org/qemu/Display1/Console_2");
        assert_eq!(
            parse_dbus_variant_bool(&[1, b'b', 0, 0, 1, 0, 0, 0]),
            Some(true)
        );
        assert_eq!(
            parse_dbus_variant_bool(&[1, b'b', 0, 0, 0, 0, 0, 0]),
            Some(false)
        );
        assert_eq!(parse_dbus_variant_bool(&[1, b'u', 0, 0, 1, 0, 0, 0]), None);
        assert_eq!(parse_dbus_variant_bool(&[1, b'b', 0]), None);
        assert_eq!(
            parse_dbus_variant_i32(&[1, b'i', 0, 0, 10, 0, 0, 0]),
            Some(10)
        );
        assert_eq!(
            parse_dbus_variant_i32(&[1, b'u', 0, 0, 5, 0, 0, 0]),
            Some(5)
        );
        assert_eq!(parse_dbus_variant_i32(&[1, b's', 0, 0, 1, 0, 0, 0]), None);
    }

    #[tokio::test]
    async fn pointer_to_touch_routes_left_drag_to_multitouch_and_releases_on_release_all() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut state = DBusInputState::new_multi(
            Arc::new(Mutex::new(writer)),
            [Arc::new(AtomicU32::new(1280)), Arc::new(AtomicU32::new(0))],
            [Arc::new(AtomicU32::new(2856)), Arc::new(AtomicU32::new(0))],
            false,
            None,
        );
        state.set_pointer_to_touch(true);

        // Hover motion without press emits NO D-Bus messages (cursor-free!).
        assert!(
            !state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 400.0,
                    y: 800.0,
                    surface_w: 1280,
                    surface_h: 2856,
                    delta: None,
                })
                .await
                .unwrap()
        );
        // Left press -> MultiTouch.SendEvent(Begin=0, slot=0, 400.0, 800.0)
        assert!(
            state
                .handle_event(InputEvent::PointerButton {
                    console_idx: 0,
                    linux_button: 0x110,
                    pressed: true,
                })
                .await
                .unwrap()
        );
        let m1 = qemu.read_message().await.unwrap();
        assert_eq!(m1.iface, DBUS_MULTITOUCH_IFACE);
        assert_eq!(m1.member, "SendEvent");
        assert_eq!(u32::from_le_bytes(m1.body[0..4].try_into().unwrap()), 0);

        // Motion while held -> MultiTouch.SendEvent(Update=1, slot=0, 450.0, 600.0)
        assert!(
            state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 450.0,
                    y: 600.0,
                    surface_w: 1280,
                    surface_h: 2856,
                    delta: None,
                })
                .await
                .unwrap()
        );
        let m2 = qemu.read_message().await.unwrap();
        assert_eq!(m2.iface, DBUS_MULTITOUCH_IFACE);
        assert_eq!(u32::from_le_bytes(m2.body[0..4].try_into().unwrap()), 1);

        // ReleaseAll cleanly emits MultiTouch.SendEvent(End=2, slot=0, ...)
        state.release_all().await;
        let m3 = qemu.read_message().await.unwrap();
        assert_eq!(m3.iface, DBUS_MULTITOUCH_IFACE);
        assert_eq!(u32::from_le_bytes(m3.body[0..4].try_into().unwrap()), 2);
    }

    #[tokio::test]
    async fn probe_console_exists_handles_present_and_absent_console_1() {
        let (a, b) = unix_socketpair().unwrap();
        let mut client = DBusConn::from_authenticated_stream(a);
        let mut qemu = DBusConn::from_authenticated_stream(b);

        // Simulate Console_1 present, with an earlier Console_0 reply still queued.
        let server_task = tokio::spawn(async move {
            let req = qemu.read_message().await.unwrap();
            assert_eq!(req.path, DBUS_CONSOLE_1_OBJ);
            assert_eq!(req.member, "Get");
            // Send an unrelated earlier reply first, then the matching METHOD_RETURN.
            qemu.reply_method_return(999, "", &[]).await.unwrap();
            qemu.reply_method_return(req.serial, "v", &[1, b's', 0, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();

            // Second probe: simulate single-console QEMU returning UnknownObject error.
            let req2 = qemu.read_message().await.unwrap();
            qemu.reply_error(
                req2.serial,
                "org.freedesktop.DBus.Error.UnknownObject",
                "No such object",
            )
            .await
            .unwrap();
        });

        assert!(probe_console_exists(&mut client, DBUS_CONSOLE_1_OBJ).await);
        assert!(!probe_console_exists(&mut client, DBUS_CONSOLE_1_OBJ).await);
        server_task.await.unwrap();
    }

    #[test]
    fn parses_cursor_define_and_scanout_dmabuf2() {
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Int32(2), 0);
        enc_basic(&mut body, &DBusVal::Int32(2), 0);
        enc_basic(&mut body, &DBusVal::Int32(1), 0);
        enc_basic(&mut body, &DBusVal::Int32(1), 0);
        enc_basic(&mut body, &DBusVal::Uint32(16), 0);
        body.extend_from_slice(&[0xFFu8; 16]);
        let ev = parse_cursor_define(body.clone()).unwrap();
        match ev {
            DisplayEvent::CursorDefine {
                width,
                height,
                hot_x,
                hot_y,
                data,
            } => {
                assert_eq!((width, height, hot_x, hot_y, data.len()), (2, 2, 1, 1, 16));
            }
            _ => panic!("expected CursorDefine"),
        }

        // Build ScanoutDMABUF2 body (1 plane) + dummy OwnedFd from socketpair.
        let (fd_a, _fd_b) = rustix::net::socketpair(
            rustix::net::AddressFamily::UNIX,
            rustix::net::SocketType::STREAM,
            rustix::net::SocketFlags::empty(),
            None,
        )
        .unwrap();
        let mut db = Vec::new();
        // ah: len=4, handle=0
        enc_basic(&mut db, &DBusVal::Uint32(4), 0);
        enc_basic(&mut db, &DBusVal::Uint32(0), 0);
        // x, y, width, height: a sub-rect of the 1920x1080 backing texture.
        enc_basic(&mut db, &DBusVal::Uint32(16), 0);
        enc_basic(&mut db, &DBusVal::Uint32(32), 0);
        enc_basic(&mut db, &DBusVal::Uint32(1024), 0);
        enc_basic(&mut db, &DBusVal::Uint32(768), 0);
        // offsets au: [0]
        enc_basic(&mut db, &DBusVal::Uint32(4), 0);
        enc_basic(&mut db, &DBusVal::Uint32(0), 0);
        // strides au: [7680]
        enc_basic(&mut db, &DBusVal::Uint32(4), 0);
        enc_basic(&mut db, &DBusVal::Uint32(7680), 0);
        // num_planes, fourcc, backing_w, backing_h
        enc_basic(&mut db, &DBusVal::Uint32(1), 0);
        enc_basic(&mut db, &DBusVal::Uint32(0x3432_5258), 0); // XR24
        enc_basic(&mut db, &DBusVal::Uint32(1920), 0);
        enc_basic(&mut db, &DBusVal::Uint32(1080), 0);
        // modifier (u64, 8-byte aligned) + y0_top (bool)
        enc_basic(&mut db, &DBusVal::Uint64(0x0100_0000_0000_0001), 0);
        enc_basic(&mut db, &DBusVal::Bool(true), 0);

        let mut msg = DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: 0,
            serial: 7,
            reply_serial: 0,
            unix_fds: 1,
            path: "/org/qemu/Display1/Listener".to_string(),
            iface: DBUS_LISTENER_DMABUF2_IFACE.to_string(),
            member: "ScanoutDMABUF2".to_string(),
            error_name: String::new(),
            signature: String::new(),
            body: db,
            fds: vec![fd_a],
        };
        let ev = parse_scanout_dmabuf2(&mut msg, 0).unwrap();
        match ev {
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
                assert_eq!(console_idx, 0);
                assert_eq!(fds.len(), 1);
                assert_eq!(offsets, vec![0]);
                assert_eq!(strides, vec![7680]);
                assert_eq!((x, y), (16, 32));
                assert_eq!((backing_width, backing_height), (1920, 1080));
                assert_eq!((width, height, fourcc), (1024, 768, 0x3432_5258));
                assert_eq!(modifier, 0x0100_0000_0000_0001);
                assert!(y0_top);
            }
            _ => panic!("expected ScanoutDmabuf"),
        }
    }

    #[test]
    fn coalesce_input_batch_collapses_motion_and_preserves_discrete_order() {
        let (tx, mut rx) = mpsc::channel(16);
        let first = InputEvent::PointerMotionAbs {
            console_idx: 0,
            x: 10.0,
            y: 20.0,
            surface_w: 1920,
            surface_h: 1080,
            delta: None,
        };
        tx.try_send(InputEvent::PointerMotionAbs {
            console_idx: 0,
            x: 30.0,
            y: 40.0,
            surface_w: 1920,
            surface_h: 1080,
            delta: None,
        })
        .unwrap();
        tx.try_send(InputEvent::PointerButton {
            console_idx: 0,
            linux_button: 0x110,
            pressed: true,
        })
        .unwrap();
        tx.try_send(InputEvent::PointerMotionRel {
            console_idx: 0,
            dx: 5.0,
            dy: -2.0,
        })
        .unwrap();
        tx.try_send(InputEvent::PointerMotionRel {
            console_idx: 0,
            dx: 7.0,
            dy: 4.5,
        })
        .unwrap();
        tx.try_send(InputEvent::Key {
            evdev_code: 17,
            pressed: true,
        })
        .unwrap();

        let batch = coalesce_input_batch(first, &mut rx, 64);
        assert_eq!(batch.len(), 4);
        assert!(matches!(
            batch[0],
            InputEvent::PointerMotionAbs { x, y, .. } if (x - 30.0).abs() < 1e-6 && (y - 40.0).abs() < 1e-6
        ));
        assert!(matches!(
            batch[1],
            InputEvent::PointerButton { pressed: true, .. }
        ));
        assert!(matches!(
            batch[2],
            InputEvent::PointerMotionRel { dx, dy, .. } if (dx - 12.0).abs() < 1e-6 && (dy - 2.5).abs() < 1e-6
        ));
        assert!(matches!(
            batch[3],
            InputEvent::Key {
                evdev_code: 17,
                pressed: true
            }
        ));
    }

    #[test]
    fn hid_key_pacer_grants_zero_delay_bursts_and_paces_sustained_floods() {
        let gap = HID_KEY_GAP;
        let t0 = Instant::now();
        let mut pacer = HidKeyPacer::new(gap, HID_KEY_BURST);

        // A 4-key chord (or two press+release pairs) at the same instant: zero sleep.
        for _ in 0..HID_KEY_BURST {
            assert_eq!(pacer.reserve(t0), Duration::ZERO);
        }
        // Burst credit exhausted: the flood is paced at exactly one event per gap.
        for k in 1..=12u32 {
            assert_eq!(pacer.reserve(t0), gap * k);
        }

        // Any 16-key flood is never denser than `burst + elapsed / gap` events,
        // i.e. long-run throughput is identical to the old fixed 2 ms spacing.
        let mut flood = HidKeyPacer::new(gap, HID_KEY_BURST);
        let send_times: Vec<Duration> = (0..16).map(|_| flood.reserve(t0)).collect();
        for (i, &at) in send_times.iter().enumerate() {
            let allowed_by_then =
                HID_KEY_BURST as usize + (at.as_micros() / gap.as_micros()) as usize;
            assert!(
                i < allowed_by_then,
                "event {i} at {at:?} exceeded burst budget"
            );
        }
        assert_eq!(*send_times.last().unwrap(), gap * 12);

        // Credit refills continuously: after idling `burst * gap`, a fresh
        // press+release pair and 4-key chord again incur zero delay.
        let mut p = HidKeyPacer::new(gap, HID_KEY_BURST);
        for _ in 0..8 {
            p.reserve(t0);
        }
        let later = t0 + gap * (8 + HID_KEY_BURST);
        for _ in 0..HID_KEY_BURST {
            assert_eq!(p.reserve(later), Duration::ZERO);
        }
        assert_eq!(p.reserve(later), gap);

        // Typical typing / gaming cadence (press+release 30 ms apart) never sleeps.
        let mut typing = HidKeyPacer::new(gap, HID_KEY_BURST);
        for i in 0..200u32 {
            let now = t0 + Duration::from_millis(30) * i;
            assert_eq!(typing.reserve(now), Duration::ZERO);
            assert_eq!(typing.reserve(now), Duration::ZERO);
        }

        // Zero gap (tests / disabled pacing) never sleeps.
        let mut off = HidKeyPacer::new(Duration::ZERO, HID_KEY_BURST);
        for _ in 0..64 {
            assert_eq!(off.reserve(t0), Duration::ZERO);
        }
    }

    #[tokio::test]
    async fn key_press_release_pair_and_chord_send_without_artificial_delay() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut state = DBusInputState::new(
            Arc::new(Mutex::new(writer)),
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );
        // Capture `started` before the 4-key chord so scheduling jitter under
        // heavy parallel test load cannot refill burst credit before checking.
        let started = Instant::now();
        // W + D press, then W + D release: 4 events fit the burst credit.
        for (code, pressed) in [(17, true), (32, true), (17, false), (32, false)] {
            state
                .handle_event(InputEvent::Key {
                    evdev_code: code,
                    pressed,
                })
                .await
                .unwrap();
        }
        // The pacer granted all four from burst credit (no sleep was booked):
        // a fifth key at the same instant would be the first one paced.
        assert!(state.key_pacer.reserve(started) > Duration::ZERO);
        for member in ["Press", "Press", "Release", "Release"] {
            let m = qemu.read_message().await.unwrap();
            assert_eq!(m.iface, DBUS_KEYBOARD_IFACE);
            assert_eq!(m.member, member);
            assert_eq!(m.flags, DBUS_FLAG_NO_REPLY_EXPECTED);
        }
    }

    #[tokio::test]
    async fn virtio_input_pacing_bypasses_hid_key_pacer_on_sustained_flood() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut state = DBusInputState::new(
            Arc::new(Mutex::new(writer)),
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );
        assert_eq!(state.input_pacing(), InputPacing::UsbHid);
        state.set_input_pacing(InputPacing::Virtio);
        assert_eq!(state.input_pacing(), InputPacing::Virtio);

        let started = Instant::now();
        for i in 0..16u32 {
            state
                .handle_event(InputEvent::Key {
                    evdev_code: 17 + (i % 4),
                    pressed: i % 2 == 0,
                })
                .await
                .unwrap();
        }
        // `HidKeyPacer` was never touched, so burst credit is completely untouched.
        assert_eq!(state.key_pacer.reserve(started), Duration::ZERO);
        for i in 0..16u32 {
            let m = qemu.read_message().await.unwrap();
            assert_eq!(m.iface, DBUS_KEYBOARD_IFACE);
            assert_eq!(m.member, if i % 2 == 0 { "Press" } else { "Release" });
            assert_eq!(m.flags, DBUS_FLAG_NO_REPLY_EXPECTED);
        }
    }

    #[test]
    fn input_pacing_parse_accepts_usbhid_and_virtio_variants() {
        for raw in ["", "usbhid", "USB-HID", "hid", "auto"] {
            assert_eq!(InputPacing::parse(raw).unwrap(), InputPacing::UsbHid);
        }
        for raw in ["virtio", "VIRTIO", "none", "off", "0", "false"] {
            assert_eq!(InputPacing::parse(raw).unwrap(), InputPacing::Virtio);
        }
        assert!(InputPacing::parse("ps2").is_err());
    }

    #[test]
    fn inline_scanout_and_update_payloads_reuse_owned_message_body() {
        // Scanout(u width, u height, u stride, u format, ay data)
        let mut body = Vec::new();
        for v in [2u32, 2, 8, PIXMAN_X8R8G8B8, 16] {
            enc_basic(&mut body, &DBusVal::Uint32(v), 0);
        }
        body.extend((0u8..16).collect::<Vec<_>>());
        body.extend_from_slice(&[0xEE; 3]); // trailing bytes beyond `ay` are excluded
        let ptr = body.as_ptr();
        match parse_scanout_inline(body, 1).unwrap() {
            DisplayEvent::ScanoutInline {
                console_idx,
                width,
                height,
                stride,
                data,
                ..
            } => {
                assert_eq!((console_idx, width, height, stride), (1, 2, 2, 8));
                assert_eq!(data, (0u8..16).collect::<Vec<_>>());
                assert_eq!(
                    data.as_ptr(),
                    ptr,
                    "payload must reuse the message allocation"
                );
            }
            other => panic!("expected ScanoutInline, got {other:?}"),
        }

        // Update(i x, i y, i w, i h, u stride, u format, ay data)
        let mut body = Vec::new();
        for v in [1i32, 2, 1, 1] {
            enc_basic(&mut body, &DBusVal::Int32(v), 0);
        }
        for v in [4u32, PIXMAN_X8R8G8B8, 4] {
            enc_basic(&mut body, &DBusVal::Uint32(v), 0);
        }
        body.extend_from_slice(&[9, 8, 7, 6]);
        let ptr = body.as_ptr();
        match parse_update_inline(body, 0).unwrap() {
            DisplayEvent::UpdateInline { x, y, data, .. } => {
                assert_eq!((x, y), (1, 2));
                assert_eq!(data, vec![9, 8, 7, 6]);
                assert_eq!(data.as_ptr(), ptr);
            }
            other => panic!("expected UpdateInline, got {other:?}"),
        }

        // Truncated payloads are still rejected.
        let mut short = Vec::new();
        for v in [2u32, 2, 8, PIXMAN_X8R8G8B8, 64] {
            enc_basic(&mut short, &DBusVal::Uint32(v), 0);
        }
        short.extend_from_slice(&[0; 8]);
        assert!(parse_scanout_inline(short, 0).is_none());
    }

    fn inline_scanout(console_idx: u32, fill: u8) -> DisplayEvent {
        DisplayEvent::ScanoutInline {
            console_idx,
            width: 4,
            height: 2,
            stride: 16,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            data: vec![fill; 32],
        }
    }

    fn inline_update(console_idx: u32, fill: u8) -> DisplayEvent {
        // 2x1 rect at (1, 1).
        DisplayEvent::UpdateInline {
            console_idx,
            x: 1,
            y: 1,
            width: 2,
            height: 1,
            stride: 8,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            data: vec![fill; 8],
        }
    }

    fn inline_data(ev: &DisplayEvent) -> &[u8] {
        match ev {
            DisplayEvent::ScanoutInline { data, .. } => data,
            other => panic!("expected ScanoutInline, got {other:?}"),
        }
    }

    #[test]
    fn fastframe_activity_freshness_window_and_claim_flag() {
        let act = FastFrameActivity::with_window(Duration::from_millis(1500));
        let active_mask = act.active_mask();
        let t0 = Instant::now();
        assert!(!act.is_fresh_at(0, t0));
        assert_eq!(active_mask.load(Ordering::Acquire), 0);
        assert_eq!(act.frame_count(0), 0);

        act.mark_frame_at(0, t0);
        assert_eq!(active_mask.load(Ordering::Acquire), 1 << 0);
        assert_eq!(act.frame_count(0), 1);
        assert!(act.is_fresh_at(0, t0 + Duration::from_millis(1400)));
        assert!(!act.is_fresh_at(0, t0 + Duration::from_millis(1600)));
        assert_eq!(active_mask.load(Ordering::Acquire), 0);
        // Per-console: console 1 untouched; out-of-range consoles are ignored.
        assert!(!act.is_fresh_at(1, t0));
        act.mark_frame_at(7, t0);
        assert!(!act.is_fresh_at(7, t0));
        assert_eq!(act.frame_count(7), 0);

        assert!(!act.take_dbus_claim(0));
        act.note_dbus_claim(0);
        assert!(act.take_dbus_claim(0));
        assert!(!act.take_dbus_claim(0));
    }

    #[test]
    fn fastframe_keepalive_pins_static_desktop_and_release_reclaims() {
        let act = FastFrameActivity::with_window(Duration::from_millis(1500));
        let mut arb = DbusFrameArbiter::new(0, Arc::clone(&act));
        let t0 = Instant::now();
        assert!(arb.route_at(inline_scanout(0, 0x11), t0).forward.is_some());
        act.mark_frame_at(0, t0);
        assert!(
            arb.route_at(inline_scanout(0, 0x22), t0 + Duration::from_millis(10))
                .forward
                .is_none()
        );

        for elapsed_ms in [250, 500, 750, 1000, 1250, 1500, 1750, 2000, 2250] {
            let now = t0 + Duration::from_millis(elapsed_ms);
            act.touch_alive_at(0, now);
            assert!(act.is_fresh_at(0, now), "stale at {elapsed_ms} ms");
        }
        assert_eq!(act.frame_count(0), 1, "keepalives are not frames");
        assert!(arb.reclaim_at(t0 + Duration::from_millis(2250)).is_none());

        act.release(0);
        let now = t0 + Duration::from_millis(2250);
        assert!(!act.is_fresh_at(0, now));
        let replay = arb.reclaim_at(now).expect("immediate D-Bus reclaim");
        assert_eq!(inline_data(&replay)[0], 0x22);
        act.touch_alive_at(0, now + Duration::from_millis(250));
        assert!(!act.is_fresh_at(0, now + Duration::from_millis(250)));
    }

    #[test]
    fn dbus_arbiter_suppresses_while_fastframe_fresh_and_falls_back() {
        let act = FastFrameActivity::with_window(Duration::from_millis(1500));
        let mut arb = DbusFrameArbiter::new(0, Arc::clone(&act));
        let t0 = Instant::now();

        // No FastFrame yet: D-Bus frames pass through and claim the surface.
        let r = arb.route_at(inline_scanout(0, 0x11), t0);
        assert!(r.replay.is_none() && r.claim && !r.resumed);
        assert_eq!(inline_data(r.forward.as_ref().unwrap())[0], 0x11);

        // FastFrame delivers a frame: D-Bus scanout + update are suppressed but cached.
        act.mark_frame_at(0, t0);
        let r = arb.route_at(inline_scanout(0, 0x22), t0 + Duration::from_millis(10));
        assert!(r.forward.is_none() && r.replay.is_none() && !r.claim);
        assert!(arb.is_suppressing());
        let r = arb.route_at(inline_update(0, 0x33), t0 + Duration::from_millis(20));
        assert!(r.forward.is_none());
        // Other consoles are not affected by console-0 FastFrame activity.
        let mut arb1 = DbusFrameArbiter::new(1, Arc::clone(&act));
        assert!(arb1.route_at(inline_scanout(1, 0x44), t0).forward.is_some());
        // Still fresh at 1.4 s: nothing to reclaim.
        assert!(arb.reclaim_at(t0 + Duration::from_millis(1400)).is_none());

        // FastFrame goes stale: the next D-Bus update first re-attaches the
        // cached scanout (with the suppressed update applied).
        let stale = t0 + Duration::from_millis(1600);
        let r = arb.route_at(inline_update(0, 0x55), stale);
        assert!(r.resumed && r.claim && !arb.is_suppressing());
        let replay = r.replay.expect("cached scanout replayed");
        let px = inline_data(&replay);
        assert_eq!(px[0], 0x22);
        assert_eq!(&px[16 + 4..16 + 12], &[0x33; 8]);
        assert_eq!(px[16], 0x22);
        assert!(matches!(r.forward, Some(DisplayEvent::UpdateInline { .. })));

        // D-Bus owns the surface again: plain pass-through, no replay.
        let r = arb.route_at(inline_update(0, 0x66), stale);
        assert!(r.replay.is_none() && !r.claim && r.forward.is_some());
        assert!(arb.reclaim_at(stale).is_none());

        // A later FastFrame burst then silence: idle QEMU is reclaimed by the tick.
        let t1 = stale + Duration::from_millis(100);
        act.mark_frame_at(0, t1);
        assert!(arb.reclaim_at(t1 + Duration::from_millis(500)).is_none());
        let ev = arb
            .reclaim_at(t1 + Duration::from_millis(1600))
            .expect("reclaim after FastFrame stalls");
        let px = inline_data(&ev);
        assert_eq!(&px[16 + 4..16 + 12], &[0x66; 8]);
        assert!(arb.reclaim_at(t1 + Duration::from_millis(1700)).is_none());
    }

    #[test]
    fn fastframe_replay_cache_reuses_its_inline_buffer_across_500_scanouts() {
        let mut cache = FrameReplayCache::new(0);
        let mut initial = None;
        for frame in 0..500u16 {
            let fill = frame as u8;
            cache.observe(&inline_scanout(0, fill));
            let Some(CachedScanout::Inline { data, .. }) = &cache.scanout else {
                panic!("expected inline replay cache");
            };
            assert!(data.iter().all(|&px| px == fill));
            if let Some((ptr, capacity)) = initial {
                assert_eq!((data.as_ptr(), data.capacity()), (ptr, capacity));
            } else {
                initial = Some((data.as_ptr(), data.capacity()));
            }
        }
    }

    #[test]
    fn replayed_scanout_map_always_uses_full_damage() {
        let mut cache = FrameReplayCache::new(0);
        let fd = std::fs::File::open("/dev/null").expect("open null fd");
        cache.observe(&DisplayEvent::ScanoutMap {
            console_idx: 0,
            fd: fd.into(),
            backing_id: (0, 0),
            offset: 4096,
            width: 64,
            height: 32,
            stride: 256,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            damage: Some((1, 2, 3, 4)),
            lease: None,
        });
        assert!(matches!(
            cache.replay(),
            Some(DisplayEvent::ScanoutMap { damage: None, .. })
        ));
    }

    #[tokio::test]
    async fn fastframe_forwarder_stamps_activity_and_reattaches_after_dbus_claim() {
        let act = FastFrameActivity::new();
        let (ff_tx, ff_rx) = mpsc::channel(8);
        let (out_tx, mut out_rx) = mpsc::channel(8);
        let fwd = tokio::spawn(run_fastframe_display_forwarder(
            ff_rx,
            out_tx,
            Arc::clone(&act),
            None,
        ));

        ff_tx.send(inline_scanout(0, 0x10)).await.unwrap();
        assert_eq!(inline_data(&out_rx.recv().await.unwrap())[0], 0x10);
        assert!(act.is_fresh(0));
        assert_eq!(act.frame_count(0), 1);

        ff_tx.send(inline_update(0, 0x20)).await.unwrap();
        assert!(matches!(
            out_rx.recv().await.unwrap(),
            DisplayEvent::UpdateInline { .. }
        ));

        // QEMU D-Bus re-attached its scanout: the next FastFrame update is
        // preceded by FastFrame's own (shadowed) scanout.
        act.note_dbus_claim(0);
        ff_tx.send(inline_update(0, 0x30)).await.unwrap();
        let replay = out_rx.recv().await.unwrap();
        let px = inline_data(&replay);
        assert_eq!(px[0], 0x10);
        assert_eq!(&px[16 + 4..16 + 12], &[0x20; 8]);
        assert!(matches!(
            out_rx.recv().await.unwrap(),
            DisplayEvent::UpdateInline { .. }
        ));
        assert!(!act.take_dbus_claim(0));

        // Cursor events pass through without stamping activity.
        ff_tx
            .send(DisplayEvent::CursorPos {
                x: 1,
                y: 2,
                on: true,
            })
            .await
            .unwrap();
        assert!(matches!(
            out_rx.recv().await.unwrap(),
            DisplayEvent::CursorPos { .. }
        ));
        assert_eq!(act.frame_count(0), 3);

        drop(ff_tx);
        fwd.await.unwrap();
    }

    #[tokio::test]
    async fn fastframe_forwarder_and_dbus_reclaim_advance_automation_hub() {
        let act = FastFrameActivity::new();
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut arb = DbusFrameArbiter::new(0, Arc::clone(&act));
        let (ff_tx, ff_rx) = mpsc::channel(8);
        let (out_tx, mut out_rx) = mpsc::channel(16);
        let fwd = tokio::spawn(run_fastframe_display_forwarder(
            ff_rx,
            out_tx.clone(),
            Arc::clone(&act),
            Some(Arc::clone(&hub)),
        ));

        // 1. FastFrame ScanoutInline + UpdateInline advance FrameSnapshotHub directly.
        ff_tx.send(inline_scanout(0, 0x11)).await.unwrap();
        let _ = out_rx.recv().await.unwrap();
        let seq1 = hub.frame_seq();
        assert!(
            seq1 >= 1,
            "FastFrame scanout must populate FrameSnapshotHub"
        );
        assert_eq!(hub.snapshot().unwrap().pixels[0], 0x11);

        ff_tx.send(inline_update(0, 0x22)).await.unwrap();
        let _ = out_rx.recv().await.unwrap();
        let seq2 = hub.frame_seq();
        assert!(seq2 > seq1, "FastFrame update must advance frame_seq");

        // 2. D-Bus reclaim after FastFrame goes stale updates both DisplayAutomationTap & FrameSnapshotHub.
        let mut dbus_tap = DisplayAutomationTap::new(Arc::clone(&hub), 0);
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);

        // Cache a QEMU D-Bus ScanoutMap while FastFrame is fresh (suppressed).
        let mut tmp = tempfile_shm_pixels(4, 4, 0x55);
        let fd = tmp.try_clone().unwrap().into();
        let suppressed = arb.route_at(
            DisplayEvent::ScanoutMap {
                console_idx: 0,
                fd,
                backing_id: (1, 1),
                offset: 0,
                width: 4,
                height: 4,
                stride: 16,
                pixman_format: crate::types::PIXMAN_X8R8G8B8,
                damage: None,
                lease: None,
            },
            Instant::now(),
        );
        assert!(suppressed.forward.is_none());

        // FastFrame releases -> DbusFrameArbiter reclaims and populates dbus_tap.map & hub!
        let out_sender = DisplaySender::direct(out_tx.clone());
        act.release(0);
        arb.reclaim_and_emit(&out_sender, &gate, Some(&mut dbus_tap))
            .await;
        let _ = out_rx.recv().await.unwrap();
        let seq3 = hub.frame_seq();
        assert!(seq3 > seq2, "D-Bus reclaim must advance FrameSnapshotHub");
        assert_eq!(hub.snapshot().unwrap().pixels[0], 0x55);

        // Subsequent D-Bus UpdateMap reads updated pixels through dbus_tap.map!
        use std::io::{Seek, SeekFrom, Write};
        tmp.seek(SeekFrom::Start(0)).unwrap();
        tmp.write_all(&[0x77; 16 * 4]).unwrap();
        let mut arb_opt = Some(&mut arb);
        let mut tap_opt = Some(&mut dbus_tap);
        emit_frame(
            &out_sender,
            &mut arb_opt,
            &mut tap_opt,
            &gate,
            DisplayEvent::UpdateMap {
                console_idx: 0,
                x: 0,
                y: 0,
                width: 4,
                height: 4,
            },
        )
        .await;
        let _ = out_rx.recv().await.unwrap();
        let seq4 = hub.frame_seq();
        assert!(seq4 > seq3, "post-reclaim UpdateMap must advance frame_seq");
        assert_eq!(hub.snapshot().unwrap().pixels[0], 0x77);

        drop(ff_tx);
        fwd.await.unwrap();
    }

    fn tempfile_shm_pixels(w: u32, h: u32, fill: u8) -> std::fs::File {
        use std::io::Write;
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "selkies-dbus-reclaim-test-{}-{id}",
            std::process::id()
        ));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _ = std::fs::remove_file(&path);
        f.write_all(&vec![fill; (w * h * 4) as usize]).unwrap();
        f
    }

    #[tokio::test]
    async fn secondary_console_disconnect_disables_and_bounds_retry_backoff() {
        let (display_tx, mut display_rx) = mpsc::channel(1);
        let sender = DisplaySender::direct(display_tx);
        disable_secondary_console(&sender).await.unwrap();
        assert!(matches!(
            display_rx.recv().await,
            Some(DisplayEvent::Disable { console_idx: 1 })
        ));

        let mut recovery = SecondaryConsoleRecovery::default();
        for expected in [1, 2, 4, 8, 10, 10] {
            assert_eq!(
                recovery.disconnected(),
                Duration::from_secs(expected),
                "retry delay"
            );
        }
        recovery.connected();
        assert_eq!(recovery.disconnected(), Duration::from_secs(1));
    }

    #[tokio::test]
    async fn primary_resize_reemits_secondary_ui_info_with_updated_xoff() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut input = DBusInputState::new(
            Arc::new(Mutex::new(writer)),
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );

        // Configure primary (1920x1080) then secondary (1280x720 -> xoff 1920).
        input
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1920,
                height: 1080,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let m0 = qemu.read_message().await.unwrap();
        assert_eq!(m0.path, dbus_console_path(0));

        input
            .handle_event(InputEvent::Resize {
                console_idx: 1,
                width: 1280,
                height: 720,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let m1 = qemu.read_message().await.unwrap();
        assert_eq!(m1.path, dbus_console_path(1));
        assert_eq!(i32::from_le_bytes(m1.body[4..8].try_into().unwrap()), 1920);

        // Resizing primary alone to 2560x1440 must re-emit Console_1 with xoff=2560.
        input
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 2560,
                height: 1440,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let m2 = qemu.read_message().await.unwrap();
        assert_eq!(m2.path, dbus_console_path(0));
        let m3 = qemu.read_message().await.unwrap();
        assert_eq!(m3.path, dbus_console_path(1));
        assert_eq!(m3.member, "SetUIInfo");
        assert_eq!(i32::from_le_bytes(m3.body[4..8].try_into().unwrap()), 2560);
    }

    #[test]
    fn parse_scanout_dmabuf2_rejects_mismatched_planes_and_zero_stride() {
        let make_msg = |handles: &[u32], offsets: &[u32], strides: &[u32], num_planes: u32| {
            let mut db = Vec::new();
            let push_u32_arr = |buf: &mut Vec<u8>, vals: &[u32]| {
                enc_basic(buf, &DBusVal::Uint32((vals.len() * 4) as u32), 0);
                for &v in vals {
                    enc_basic(buf, &DBusVal::Uint32(v), 0);
                }
            };
            push_u32_arr(&mut db, handles);
            for v in [0u32, 0, 1280, 720] {
                enc_basic(&mut db, &DBusVal::Uint32(v), 0);
            }
            push_u32_arr(&mut db, offsets);
            push_u32_arr(&mut db, strides);
            for v in [num_planes, 0x3432_5258, 1280, 720] {
                enc_basic(&mut db, &DBusVal::Uint32(v), 0);
            }
            enc_basic(&mut db, &DBusVal::Uint64(0), 0);
            enc_basic(&mut db, &DBusVal::Bool(true), 0);

            let mut fds = Vec::new();
            for _ in 0..handles.len() {
                let (a, _b) = rustix::net::socketpair(
                    rustix::net::AddressFamily::UNIX,
                    rustix::net::SocketType::STREAM,
                    rustix::net::SocketFlags::empty(),
                    None,
                )
                .unwrap();
                fds.push(a);
            }
            DBusMessage {
                msg_type: DBUS_TYPE_METHOD_CALL,
                flags: 0,
                serial: 9,
                reply_serial: 0,
                unix_fds: fds.len() as u32,
                path: "/org/qemu/Display1/Listener".to_string(),
                iface: DBUS_LISTENER_DMABUF2_IFACE.to_string(),
                member: "ScanoutDMABUF2".to_string(),
                error_name: String::new(),
                signature: String::new(),
                body: db,
                fds,
            }
        };

        // Zero stride rejected.
        let mut zero_stride = make_msg(&[0], &[0], &[0], 1);
        assert!(parse_scanout_dmabuf2(&mut zero_stride, 0).is_err());

        // Mismatched offsets length rejected.
        let mut short_offsets = make_msg(&[0, 1], &[0], &[5120, 5120], 2);
        assert!(parse_scanout_dmabuf2(&mut short_offsets, 0).is_err());

        // Mismatched strides length rejected.
        let mut short_strides = make_msg(&[0, 1], &[0, 4096], &[5120], 2);
        assert!(parse_scanout_dmabuf2(&mut short_strides, 0).is_err());

        // Valid 2-plane DMABUF2 accepted cleanly.
        let mut ok_2plane = make_msg(&[0, 1], &[0, 4096], &[5120, 2560], 2);
        assert!(parse_scanout_dmabuf2(&mut ok_2plane, 0).is_ok());
    }

    #[tokio::test]
    async fn dynamic_three_console_map_cascades_xoff_and_routes_input() {
        let (a, b) = unix_socketpair().unwrap();
        let client = DBusConn::from_authenticated_stream(a);
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (_, writer) = client.into_split();
        let writer = Arc::new(Mutex::new(writer));

        let gw0 = Arc::new(AtomicU32::new(1920));
        let gh0 = Arc::new(AtomicU32::new(1080));
        let gw1 = Arc::new(AtomicU32::new(1280));
        let gh1 = Arc::new(AtomicU32::new(720));
        let gw2 = Arc::new(AtomicU32::new(1600));
        let gh2 = Arc::new(AtomicU32::new(900));

        let mut input = DBusInputState::new_with_consoles(
            Arc::clone(&writer),
            [
                (0, Arc::clone(&gw0), Arc::clone(&gh0)),
                (1, Arc::clone(&gw1), Arc::clone(&gh1)),
            ],
            true,
            None,
        );
        input.register_console(2, Arc::clone(&gw2), Arc::clone(&gh2));
        assert_eq!(input.console_ids(), vec![0, 1, 2]);
        assert_eq!(input.xoff_for(0), 0);
        assert_eq!(input.xoff_for(1), 1920);
        assert_eq!(input.xoff_for(2), 3200);

        // 1. Resize Console_0 -> Console_1 -> Console_2 and verify cumulative xoff.
        input
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1920,
                height: 1080,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let r0 = qemu.read_message().await.unwrap();
        assert_eq!(r0.path, dbus_console_path(0));
        assert_eq!(i32::from_le_bytes(r0.body[4..8].try_into().unwrap()), 0);

        input
            .handle_event(InputEvent::Resize {
                console_idx: 1,
                width: 1280,
                height: 720,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let r1 = qemu.read_message().await.unwrap();
        assert_eq!(r1.path, dbus_console_path(1));
        assert_eq!(i32::from_le_bytes(r1.body[4..8].try_into().unwrap()), 1920);

        input
            .handle_event(InputEvent::Resize {
                console_idx: 2,
                width: 1600,
                height: 900,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let r2 = qemu.read_message().await.unwrap();
        assert_eq!(r2.path, dbus_console_path(2));
        assert_eq!(i32::from_le_bytes(r2.body[4..8].try_into().unwrap()), 3200);

        // 2. Resize Console_0 to 2560x1440 -> cascades updated xoff to Console_1 (2560)
        //    and Console_2 (3840).
        input
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 2560,
                height: 1440,
                scale_120: 120,
                width_mm: 0,
                height_mm: 0,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let c0 = qemu.read_message().await.unwrap();
        assert_eq!(c0.path, dbus_console_path(0));
        assert_eq!(i32::from_le_bytes(c0.body[4..8].try_into().unwrap()), 0);

        let c1 = qemu.read_message().await.unwrap();
        assert_eq!(c1.path, dbus_console_path(1));
        assert_eq!(c1.member, "SetUIInfo");
        assert_eq!(i32::from_le_bytes(c1.body[4..8].try_into().unwrap()), 2560);

        let c2 = qemu.read_message().await.unwrap();
        assert_eq!(c2.path, dbus_console_path(2));
        assert_eq!(c2.member, "SetUIInfo");
        assert_eq!(i32::from_le_bytes(c2.body[4..8].try_into().unwrap()), 3840);

        // 3. Pointer scaling & clamped relative motion on Console_2 use Console_2's own state.
        input
            .handle_event(InputEvent::PointerMotionAbs {
                console_idx: 2,
                x: 400.0,
                y: 225.0,
                surface_w: 800,
                surface_h: 450,
                delta: None,
            })
            .await
            .unwrap();
        let abs2 = qemu.read_message().await.unwrap();
        assert_eq!(abs2.path, dbus_console_path(2));
        assert_eq!(abs2.member, "SetAbsPosition");
        assert_eq!(u32::from_le_bytes(abs2.body[0..4].try_into().unwrap()), 800);
        assert_eq!(u32::from_le_bytes(abs2.body[4..8].try_into().unwrap()), 450);

        input
            .handle_event(InputEvent::PointerMotionRel {
                console_idx: 2,
                dx: 25.0,
                dy: -10.0,
            })
            .await
            .unwrap();
        let rel2 = qemu.read_message().await.unwrap();
        assert_eq!(rel2.path, dbus_console_path(2));
        assert_eq!(rel2.member, "SetAbsPosition");
        assert_eq!(u32::from_le_bytes(rel2.body[0..4].try_into().unwrap()), 825);
        assert_eq!(u32::from_le_bytes(rel2.body[4..8].try_into().unwrap()), 440);

        // 4. Disabling Console_1 sends zero SetUIInfo to Console_1 AND shifts Console_2
        //    left to xoff=2560.
        input
            .handle_event(InputEvent::OutputDisable { console_idx: 1 })
            .await
            .unwrap();
        let d1 = qemu.read_message().await.unwrap();
        assert_eq!(d1.path, dbus_console_path(1));
        assert_eq!(d1.member, "SetUIInfo");
        assert_eq!(u32::from_le_bytes(d1.body[12..16].try_into().unwrap()), 0);
        assert_eq!(gw1.load(Ordering::Relaxed), 0);

        let d2 = qemu.read_message().await.unwrap();
        assert_eq!(d2.path, dbus_console_path(2));
        assert_eq!(d2.member, "SetUIInfo");
        assert_eq!(i32::from_le_bytes(d2.body[4..8].try_into().unwrap()), 2560);

        // Late scanout on disabled Console_1 must not re-inflate Console_2's xoff.
        gw1.store(1280, Ordering::Relaxed);
        assert_eq!(input.xoff_for(2), 2560);

        // 5. Dynamic unregister & reconnect of Console_2.
        assert!(input.unregister_console(2).is_some());
        assert_eq!(input.console_ids(), vec![0, 1]);
        input.register_console(
            2,
            Arc::new(AtomicU32::new(1024)),
            Arc::new(AtomicU32::new(768)),
        );
        assert_eq!(input.console_ids(), vec![0, 1, 2]);
        assert_eq!(input.xoff_for(2), 2560);
    }

    #[tokio::test]
    async fn probe_vm_console_ids_parses_variant_and_handles_error() {
        let (a, b) = unix_socketpair().unwrap();
        let mut client = DBusConn::from_authenticated_stream(a);
        let mut qemu = DBusConn::from_authenticated_stream(b);

        let server = tokio::spawn(async move {
            // 1. Valid reply with ConsoleIDs = [0, 1, 2].
            let req = qemu.read_message().await.unwrap();
            assert_eq!(req.path, DBUS_VM_OBJ);
            assert_eq!(req.member, "Get");
            let mut body = Vec::new();
            body.push(2);
            body.extend_from_slice(b"au\0");
            body.extend_from_slice(&12u32.to_le_bytes());
            for id in [0u32, 1, 2] {
                body.extend_from_slice(&id.to_le_bytes());
            }
            qemu.reply_method_return(req.serial, "v", &body)
                .await
                .unwrap();

            // 2. Error reply when VM object is unavailable.
            let req2 = qemu.read_message().await.unwrap();
            qemu.reply_error(
                req2.serial,
                "org.freedesktop.DBus.Error.UnknownObject",
                "No such object",
            )
            .await
            .unwrap();
        });

        assert_eq!(probe_vm_console_ids(&mut client).await, Some(vec![0, 1, 2]));
        assert_eq!(probe_vm_console_ids(&mut client).await, None);
        server.await.unwrap();

        // Malformed variant signature is rejected cleanly.
        assert!(parse_vm_console_ids_variant(&[1, b'b', 0, 0, 1, 0, 0, 0]).is_err());
    }

    #[test]
    fn resolve_extra_console_ids_discovers_n_consoles_and_respects_bounds() {
        assert!(resolve_extra_console_ids(false, Some(vec![0, 1, 2]), true).is_empty());
        assert_eq!(
            resolve_extra_console_ids(true, Some(vec![2, 0, 1, 2, 3, MAX_CONSOLES as u32]), false),
            vec![1, 2, 3]
        );
        assert_eq!(resolve_extra_console_ids(true, None, true), vec![1]);
        assert!(resolve_extra_console_ids(true, None, false).is_empty());
    }

    #[tokio::test]
    async fn split_hid_per_function_readiness_routes_only_active_functions_to_usbredir() {
        let (a, b) = unix_socketpair().unwrap();
        let client = DBusConn::from_authenticated_stream(a);
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (_rd, wr) = client.into_split();

        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let mut state = DBusInputState::new(Arc::new(Mutex::new(wr)), gw, gh);

        // 1. Keyboard-only USB ready: Key routes to usbredir, PointerMotionAbs falls back to D-Bus.
        let kb_only = UsbRedirInput::new_with_readiness_for_test(true, false, false);
        state.set_usb_input(Some(Arc::clone(&kb_only)));
        state
            .handle_event(InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            })
            .await
            .unwrap();
        assert_eq!(kb_only.take_keyboard_reports_for_test().len(), 1);

        state
            .handle_event(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 100.0,
                y: 200.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: None,
            })
            .await
            .unwrap();
        let msg = timeout(Duration::from_secs(1), qemu.read_message())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.iface, DBUS_MOUSE_IFACE);
        assert_eq!(msg.member, "SetAbsPosition");

        // 2. Tablet-only USB ready: PointerMotionAbs routes to usbredir, Key falls back to D-Bus.
        let tab_only = UsbRedirInput::new_with_readiness_for_test(false, true, false);
        state.set_usb_input(Some(Arc::clone(&tab_only)));
        state
            .handle_event(InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            })
            .await
            .unwrap();
        let msg = timeout(Duration::from_secs(1), qemu.read_message())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.iface, DBUS_KEYBOARD_IFACE);
        assert_eq!(msg.member, "Press");

        // 3. Per-function transition: while tablet is already ready, pressing a key over D-Bus
        // and then bringing keyboard online must flush the held D-Bus key (no stuck key).
        tab_only.set_ready_for_test(true);
        state
            .handle_event(InputEvent::Key {
                evdev_code: 30,
                pressed: false,
            })
            .await
            .unwrap();
        let release_msg = timeout(Duration::from_secs(1), qemu.read_message())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(release_msg.iface, DBUS_KEYBOARD_IFACE);
        assert_eq!(release_msg.member, "Release");

        // 4. Explicit split-HID sockets (`keyboard` + `tablet`) parse cleanly.
        let split = parse_socket_specs(
            "keyboard=/tmp/kbd.sock,tablet=/tmp/tab.sock",
            crate::config::UsbRedirDevice::Gamepad,
        )
        .expect("split keyboard+tablet specs should be allowed");
        assert_eq!(split.len(), 2);
    }

    #[tokio::test]
    async fn dbus_demand_driven_tap_is_zero_copy_when_idle_and_refreshes_on_demand() {
        use std::io::{Seek, SeekFrom, Write};

        let hub = Arc::new(FrameSnapshotHub::new());
        let mut tap = DisplayAutomationTap::new_demand_driven(Arc::clone(&hub), 0);
        let mut tmp = tempfile_shm_pixels(4, 4, 0x33);

        // 1. ScanoutMap + UpdateMap while :9090 is idle must NOT copy/materialize pixels.
        let fd = tmp.try_clone().unwrap().into();
        tap.observe(&DisplayEvent::ScanoutMap {
            console_idx: 0,
            fd,
            backing_id: (9, 9),
            offset: 0,
            width: 4,
            height: 4,
            stride: 16,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            damage: None,
            lease: None,
        });
        assert_eq!(
            hub.frame_seq(),
            0,
            "idle demand-driven tap must not copy on ScanoutMap"
        );
        assert!(hub.damage_gen() >= 1);

        // 2. On-demand :9090 refresh materializes fresh pixels cleanly.
        hub.request_refresh(Duration::from_millis(50)).await;
        assert_eq!(hub.frame_seq(), 1);
        assert_eq!(hub.snapshot().unwrap().pixels[0], 0x33);

        // 3. Subsequent UpdateMap while idle bumps damage_gen with 0 copies; next refresh picks up 0x88.
        tmp.seek(SeekFrom::Start(0)).unwrap();
        tmp.write_all(&[0x88; 16 * 4]).unwrap();
        tap.observe(&DisplayEvent::UpdateMap {
            console_idx: 0,
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        });
        assert_eq!(
            hub.frame_seq(),
            1,
            "idle demand-driven tap must not copy on UpdateMap"
        );
        hub.request_refresh(Duration::from_millis(50)).await;
        assert_eq!(hub.frame_seq(), 2);
        assert_eq!(hub.snapshot().unwrap().pixels[0], 0x88);

        // 4. While an active waiter (`wait_change`) is attached, UpdateMap
        // refreshes eagerly so subscribers wake immediately.
        let waiter_hub = Arc::clone(&hub);
        let waiter = tokio::spawn(async move { waiter_hub.wait_change(None, 1000, 1, 1).await });
        for _ in 0..50 {
            if hub.active_waiters() > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(hub.active_waiters() > 0);
        tmp.seek(SeekFrom::Start(0)).unwrap();
        tmp.write_all(&[0xAA; 16 * 4]).unwrap();
        tap.observe(&DisplayEvent::UpdateMap {
            console_idx: 0,
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        });
        assert!(waiter.await.unwrap().unwrap().changed);
        assert_eq!(hub.frame_seq(), 3);
        assert_eq!(hub.snapshot().unwrap().pixels[0], 0xAA);
    }

    #[tokio::test]
    async fn pointer_motion_preempts_hid_key_gap_and_dedups_identical_abs_coords() {
        let (client_sock, server_sock) = crate::dbus::wire::unix_socketpair().unwrap();
        let (_, writer) = DBusConn::from_authenticated_stream(client_sock).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(server_sock);

        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let mut state = DBusInputState::new(Arc::new(Mutex::new(writer)), gw, gh);
        state.set_input_pacing(InputPacing::UsbHid);

        // Duplicate identical PointerMotionAbs only emits ONE SetAbsPosition over D-Bus.
        assert!(
            state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 100.1,
                    y: 200.2,
                    surface_w: 1920,
                    surface_h: 1080,
                    delta: None,
                })
                .await
                .unwrap()
        );
        assert!(
            !state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 100.4,
                    y: 199.8,
                    surface_w: 1920,
                    surface_h: 1080,
                    delta: None,
                })
                .await
                .unwrap(),
            "sub-pixel jitter rounding to the same guest pixel should be deduped"
        );
        let first_abs = timeout(Duration::from_secs(1), qemu.read_message())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_abs.member, "SetAbsPosition");

        // Now run the decoupled input loop: send a burst of keys exceeding HID_KEY_BURST
        // followed immediately by a PointerMotionAbs — the pointer move must arrive BEFORE
        // the paced trailing keys without waiting on HID_KEY_GAP!
        let (input_tx, input_rx) = mpsc::channel(32);
        let (unified_clip_tx, _unified_clip_rx) = mpsc::channel(4);
        let (_mouse_abs_tx, mouse_abs_rx) = watch::channel(true);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (err_tx, _err_rx) = oneshot::channel();
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);
        let loop_task = tokio::spawn(run_dbus_input_loop(
            state,
            input_rx,
            unified_clip_tx,
            gate,
            Arc::new(|| 0),
            None,
            mouse_abs_rx,
            stop_rx,
            err_tx,
        ));

        for i in 0..(HID_KEY_BURST + 3) {
            input_tx
                .send(InputEvent::Key {
                    evdev_code: 30,
                    pressed: i % 2 == 0,
                })
                .await
                .unwrap();
        }
        input_tx
            .send(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 500.0,
                y: 600.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: None,
            })
            .await
            .unwrap();

        let mut members = Vec::new();
        for _ in 0..(HID_KEY_BURST as usize + 4) {
            let m = timeout(Duration::from_secs(1), qemu.read_message())
                .await
                .unwrap()
                .unwrap();
            members.push(m.member);
        }
        let abs_pos = members
            .iter()
            .position(|m| m == "SetAbsPosition")
            .expect("SetAbsPosition must arrive");
        assert!(
            abs_pos <= HID_KEY_BURST as usize,
            "pointer motion must preempt paced HID keys (got order: {members:?})"
        );

        let _ = stop_tx.send(true);
        let _ = loop_task.await.unwrap();
    }

    #[test]
    fn scanout_map_accepts_right_half_of_shared_dual_screen_framebuffer() {
        let mk_msg = |offset: u32, width: u32, height: u32, stride: u32, file_len: u64| {
            let path = std::env::temp_dir().join(format!(
                "selkies-scanout-shared-{}-{offset}-{width}.bin",
                std::process::id()
            ));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            file.set_len(file_len).unwrap();
            let _ = std::fs::remove_file(&path);
            let mut body = Vec::new();
            for v in [0u32, offset, width, height, stride, PIXMAN_X8R8G8B8] {
                body.extend_from_slice(&v.to_le_bytes());
            }
            DBusMessage {
                msg_type: DBUS_TYPE_METHOD_CALL,
                flags: 0,
                serial: 1,
                reply_serial: 0,
                unix_fds: 1,
                path: "/org/qemu/Display1/Listener".into(),
                iface: DBUS_LISTENER_UNIX_MAP_IFACE.into(),
                member: "ScanoutMap".into(),
                error_name: "".into(),
                signature: "huuuuu".into(),
                body,
                fds: vec![file.into()],
            }
        };

        let fb_len = 2560u64 * 4 * 720;
        let stride = 2560 * 4;
        assert!(
            parse_and_validate_scanout_map(&mut mk_msg(0, 1280, 720, stride, fb_len), 0).is_ok()
        );
        assert!(
            parse_and_validate_scanout_map(&mut mk_msg(1280 * 4, 1280, 720, stride, fb_len), 1)
                .is_ok(),
            "right half of shared dual-screen framebuffer must be accepted"
        );
        assert!(
            parse_and_validate_scanout_map(&mut mk_msg(1280 * 4, 1281, 720, stride, fb_len), 1)
                .is_err(),
            "rows overflowing stride must be rejected"
        );
        assert!(
            parse_and_validate_scanout_map(&mut mk_msg(stride, 1280, 720, stride, fb_len), 1)
                .is_err(),
            "row past end of framebuffer must be rejected"
        );
        assert!(
            parse_and_validate_scanout_map(&mut mk_msg(2, 1280, 720, stride, fb_len), 1).is_err(),
            "unaligned pixel offset must be rejected"
        );

        // Packed 1920x1080 image following a 4096-byte header prefix:
        // offset is a byte prefix (not a horizontal crop), exact fit succeeds,
        // 1-byte truncation and unaligned prefix fail.
        let packed_stride = 1920 * 4;
        let packed_end = 4096u64 + u64::from(packed_stride) * 1080;
        assert!(
            parse_and_validate_scanout_map(
                &mut mk_msg(4096, 1920, 1080, packed_stride, packed_end),
                0
            )
            .is_ok(),
            "packed scanout with 4-byte-aligned header prefix must be accepted"
        );
        assert!(
            parse_and_validate_scanout_map(
                &mut mk_msg(4096, 1920, 1080, packed_stride, packed_end - 1),
                0
            )
            .is_err(),
            "packed scanout truncated by 1 byte must be rejected"
        );
        assert!(
            parse_and_validate_scanout_map(
                &mut mk_msg(4095, 1920, 1080, packed_stride, packed_end),
                0
            )
            .is_err(),
            "unaligned packed scanout prefix must be rejected"
        );
    }

    #[tokio::test]
    async fn relative_only_guest_routes_pointer_motion_abs_delta_to_rel_motion() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let mut state = DBusInputState::new_with_consoles(
            Arc::new(Mutex::new(writer)),
            [(0, gw, gh)],
            false,
            None,
        );

        // 1. Paired relative delta in PointerMotionAbs routes directly to Mouse.RelMotion.
        assert!(
            state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 400.0,
                    y: 300.0,
                    surface_w: 1920,
                    surface_h: 1080,
                    delta: Some((14.0, -9.0)),
                })
                .await
                .unwrap()
        );
        let m1 = qemu.read_message().await.unwrap();
        assert_eq!(m1.member, "RelMotion");
        assert_eq!(m1.signature, "ii");
        assert_eq!(i32::from_le_bytes(m1.body[0..4].try_into().unwrap()), 14);
        assert_eq!(i32::from_le_bytes(m1.body[4..8].try_into().unwrap()), -9);

        // 2. Subsequent PointerMotionAbs without delta derives diff from anchored last_abs.
        assert!(
            state
                .handle_event(InputEvent::PointerMotionAbs {
                    console_idx: 0,
                    x: 410.0,
                    y: 295.0,
                    surface_w: 1920,
                    surface_h: 1080,
                    delta: None,
                })
                .await
                .unwrap()
        );
        let m2 = qemu.read_message().await.unwrap();
        assert_eq!(m2.member, "RelMotion");
        assert_eq!(i32::from_le_bytes(m2.body[0..4].try_into().unwrap()), 10);
        assert_eq!(i32::from_le_bytes(m2.body[4..8].try_into().unwrap()), -5);
    }

    #[tokio::test]
    async fn unified_clipboard_barrier_blocks_following_key_until_ack() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let state = DBusInputState::new_with_consoles(
            Arc::new(Mutex::new(writer)),
            [(0, gw, gh)],
            true,
            None,
        );

        let (input_tx, input_rx) = mpsc::channel(16);
        let (unified_clip_tx, mut unified_clip_rx) = mpsc::channel(4);
        let (_mouse_abs_tx, mouse_abs_rx) = watch::channel(true);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (err_tx, _err_rx) = oneshot::channel();
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);
        let loop_task = tokio::spawn(run_dbus_input_loop(
            state,
            input_rx,
            unified_clip_tx,
            gate,
            Arc::new(|| 0),
            None,
            mouse_abs_rx,
            stop_rx,
            err_tx,
        ));

        input_tx
            .send(InputEvent::Clipboard(ClipboardEvent::Grab {
                selection: 0,
                text: "fresh".into(),
            }))
            .await
            .unwrap();
        input_tx
            .send(InputEvent::Key {
                evdev_code: 47, // KEY_V
                pressed: true,
            })
            .await
            .unwrap();

        let (clip_ev, ack) = timeout(Duration::from_secs(1), unified_clip_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            clip_ev,
            ClipboardEvent::Grab {
                selection: 0,
                text: "fresh".into(),
            }
        );

        // KEY_V must NOT reach QEMU while the clipboard grab/settle ack is pending.
        assert!(
            timeout(Duration::from_millis(30), qemu.read_message())
                .await
                .is_err(),
            "key must wait until clipboard grab + guest settle ack completes"
        );

        let _ = ack.send(());
        let msg = timeout(Duration::from_secs(1), qemu.read_message())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(msg.member, "Press");

        let _ = stop_tx.send(true);
        let _ = loop_task.await;
    }

    #[test]
    fn parse_scanout_inline_rejects_undersized_stride_and_apply_update_handles_overflow() {
        // Undersized stride (< width * 4) must be rejected in parse_scanout_inline.
        let mut body = Vec::new();
        body.extend_from_slice(&100u32.to_le_bytes()); // width
        body.extend_from_slice(&10u32.to_le_bytes()); // height
        body.extend_from_slice(&16u32.to_le_bytes()); // stride < 400
        body.extend_from_slice(&crate::types::PIXMAN_X8R8G8B8.to_le_bytes());
        body.extend_from_slice(&160u32.to_le_bytes());
        body.resize(20 + 160, 0);
        assert!(parse_scanout_inline(body, 0).is_none());

        // Extreme negative y + u32::MAX src_stride must not panic or overflow in apply_inline_update.
        let mut cache = FrameReplayCache::new(0);
        cache.observe(&DisplayEvent::ScanoutInline {
            console_idx: 0,
            width: 4,
            height: 4,
            stride: 16,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            data: vec![0xAA; 64],
        });
        cache.apply_inline_update(
            0,
            i32::MIN,
            4,
            i32::MAX,
            u32::MAX,
            crate::types::PIXMAN_X8R8G8B8,
            &[0xBB; 64],
        );
    }

    #[tokio::test]
    async fn resize_propagates_physical_mm_and_uses_ui_info_apply_when_supported() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (_, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);

        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let mut state = DBusInputState::new(Arc::new(Mutex::new(writer)), gw, gh);

        // 1. QEMU <= 11.1 (`has_ui_info = false`): uses SetUIInfo with explicit physical mm.
        state
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1920,
                height: 1080,
                scale_120: 120,
                width_mm: 254,
                height_mm: 143,
                refresh_mhz: 144_000,
            })
            .await
            .unwrap();
        let m1 = qemu.read_message().await.unwrap();
        assert_eq!(m1.iface, DBUS_CONSOLE_IFACE);
        assert_eq!(m1.member, "SetUIInfo");
        assert_eq!(u16::from_le_bytes(m1.body[0..2].try_into().unwrap()), 254);
        assert_eq!(u16::from_le_bytes(m1.body[2..4].try_into().unwrap()), 143);

        // 2. QEMU 11.2+ (`has_ui_info = true`) with refresh_mhz > 0: uses UIInfo.Apply(a{sv}).
        state.set_console_ui_info(0, true);
        state
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1920,
                height: 1080,
                scale_120: 120,
                width_mm: 254,
                height_mm: 143,
                refresh_mhz: 144_000,
            })
            .await
            .unwrap();
        let m2 = qemu.read_message().await.unwrap();
        assert_eq!(m2.iface, DBUS_UI_INFO_IFACE);
        assert_eq!(m2.member, "Apply");
        assert_eq!(m2.signature, "a{sv}");
        assert_eq!(
            m2.body,
            encode_ui_info_apply_body(254, 143, 0, 0, 1920, 1080, 144_000)
        );
        // Verify dictionary contains refresh_rate key and 144_000 value.
        assert!(m2.body.windows(12).any(|w| w == b"refresh_rate"));
        assert!(m2.body.windows(4).any(|w| w == 144_000u32.to_le_bytes()));

        // 3. QEMU 11.2+ (`has_ui_info = true`) with refresh_mhz == 0: falls back to SetUIInfo.
        state
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1920,
                height: 1080,
                scale_120: 120,
                width_mm: 254,
                height_mm: 143,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let m3 = qemu.read_message().await.unwrap();
        assert_eq!(m3.iface, DBUS_CONSOLE_IFACE);
        assert_eq!(m3.member, "SetUIInfo");
    }

    #[tokio::test]
    async fn probe_console_ui_info_detects_interface_and_falls_back_gracefully() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let mut client = DBusConn::from_authenticated_stream(a);
        let mut qemu = DBusConn::from_authenticated_stream(b);

        let server = tokio::spawn(async move {
            // Reply 1: QEMU 11.2+ XML exporting org.qemu.Display1.UIInfo.
            let req1 = qemu.read_message().await.unwrap();
            assert_eq!(req1.member, "Introspect");
            let xml1 = "<node><interface name=\"org.qemu.Display1.UIInfo\"/></node>";
            let mut body1 = Vec::new();
            crate::dbus::wire::enc_basic(&mut body1, &DBusVal::Str(xml1), 0);
            qemu.reply_method_return(req1.serial, "s", &body1)
                .await
                .unwrap();

            // Reply 2: QEMU <= 11.1 XML without UIInfo.
            let req2 = qemu.read_message().await.unwrap();
            let xml2 = "<node><interface name=\"org.qemu.Display1.Console\"/></node>";
            let mut body2 = Vec::new();
            crate::dbus::wire::enc_basic(&mut body2, &DBusVal::Str(xml2), 0);
            qemu.reply_method_return(req2.serial, "s", &body2)
                .await
                .unwrap();
        });

        assert!(probe_console_ui_info(&mut client, 0, Duration::from_secs(1)).await);
        assert!(!probe_console_ui_info(&mut client, 0, Duration::from_secs(1)).await);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn resize_nudge_fires_once_after_1500ms_and_debounces_bursts() {
        assert_eq!(nudge_width_mm(0), 1);
        assert_eq!(nudge_width_mm(254), 255);
        assert_eq!(nudge_width_mm(u16::MAX), u16::MAX - 1);

        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut state = DBusInputState::new(
            Arc::new(Mutex::new(writer)),
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );

        // 1. Single resize -> initial SetUIInfo(w=1280, h=720, width_mm=254)
        state
            .handle_event(InputEvent::Resize {
                console_idx: 0,
                width: 1280,
                height: 720,
                scale_120: 120,
                width_mm: 254,
                height_mm: 143,
                refresh_mhz: 0,
            })
            .await
            .unwrap();
        let init = qemu.read_message().await.unwrap();
        assert_eq!(init.member, "SetUIInfo");
        assert_eq!(u16::from_le_bytes(init.body[0..2].try_into().unwrap()), 254);
        assert_eq!(
            u32::from_le_bytes(init.body[12..16].try_into().unwrap()),
            1280
        );

        let d1 = state.next_resize_nudge_deadline().unwrap();
        // Before 1.5 s: nudge must NOT fire early.
        assert!(
            !state
                .flush_due_resize_nudges_at(d1 - Duration::from_millis(1))
                .await
        );

        // At 1.5 s: exactly ONE follow-up fires with width_mm + 1 = 255.
        assert!(state.flush_due_resize_nudges_at(d1).await);
        let nudge = qemu.read_message().await.unwrap();
        assert_eq!(nudge.member, "SetUIInfo");
        assert_eq!(
            u16::from_le_bytes(nudge.body[0..2].try_into().unwrap()),
            255
        );
        assert_eq!(
            u32::from_le_bytes(nudge.body[12..16].try_into().unwrap()),
            1280
        );
        assert_eq!(
            u32::from_le_bytes(nudge.body[16..20].try_into().unwrap()),
            720
        );

        // No 3rd call even 5 s later.
        assert!(state.next_resize_nudge_deadline().is_none());
        assert!(
            !state
                .flush_due_resize_nudges_at(d1 + Duration::from_secs(5))
                .await
        );

        // 2. Burst of 3 resizes within < 1.5 s -> cancels earlier nudges and emits
        //    ONLY 1 follow-up 1.5 s after the 3rd resize with the 3rd dimensions.
        let mut first_deadline = None;
        for (i, (w, h, mm)) in [(1024, 768, 200u16), (1600, 900, 300), (1920, 1080, 400)]
            .into_iter()
            .enumerate()
        {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            state
                .handle_event(InputEvent::Resize {
                    console_idx: 0,
                    width: w,
                    height: h,
                    scale_120: 120,
                    width_mm: mm,
                    height_mm: 225,
                    refresh_mhz: 0,
                })
                .await
                .unwrap();
            let _ = qemu.read_message().await.unwrap();
            if first_deadline.is_none() {
                first_deadline = state.next_resize_nudge_deadline();
            }
        }
        let first_d = first_deadline.unwrap();
        let third_d = state.next_resize_nudge_deadline().unwrap();
        assert!(
            third_d > first_d,
            "later resize must push out and supersede earlier nudge deadline"
        );
        // At 1st resize's deadline: earlier nudge was cancelled, so nothing fires.
        assert!(!state.flush_due_resize_nudges_at(first_d).await);

        // At 3rd resize's 1.5 s deadline: single nudge with 3rd resize (1920x1080, mm=401).
        assert!(state.flush_due_resize_nudges_at(third_d).await);
        let burst_nudge = qemu.read_message().await.unwrap();
        assert_eq!(burst_nudge.member, "SetUIInfo");
        assert_eq!(
            u16::from_le_bytes(burst_nudge.body[0..2].try_into().unwrap()),
            401
        );
        assert_eq!(
            u32::from_le_bytes(burst_nudge.body[12..16].try_into().unwrap()),
            1920
        );
        assert_eq!(
            u32::from_le_bytes(burst_nudge.body[16..20].try_into().unwrap()),
            1080
        );
        assert!(state.next_resize_nudge_deadline().is_none());
    }

    #[tokio::test]
    async fn properties_changed_flips_mouse_is_absolute_and_switches_rel_vs_abs() {
        fn build_mouse_props_changed(path: &str, iface: &str, is_abs: bool) -> DBusMessage {
            use crate::dbus::wire::enc_basic;
            let mut body = Vec::new();
            enc_basic(&mut body, &DBusVal::Str(iface), 0);
            // a{sv}: align to 4 for length, then align to 8 for first dict entry.
            while !body.len().is_multiple_of(4) {
                body.push(0);
            }
            let len_pos = body.len();
            body.extend_from_slice(&0u32.to_le_bytes());
            while !body.len().is_multiple_of(8) {
                body.push(0);
            }
            let entries_start = body.len();
            // Dummy preceding property ("Other": u32 = 42) to verify dict skipping.
            enc_basic(&mut body, &DBusVal::Str("Other"), 0);
            body.extend_from_slice(&[1, b'u', 0]);
            while !body.len().is_multiple_of(4) {
                body.push(0);
            }
            body.extend_from_slice(&42u32.to_le_bytes());
            // Target property ("IsAbsolute": bool)
            while !body.len().is_multiple_of(8) {
                body.push(0);
            }
            enc_basic(&mut body, &DBusVal::Str("IsAbsolute"), 0);
            body.extend_from_slice(&[1, b'b', 0]);
            while !body.len().is_multiple_of(4) {
                body.push(0);
            }
            body.extend_from_slice(&(u32::from(is_abs)).to_le_bytes());
            let arr_len = (body.len() - entries_start) as u32;
            body[len_pos..len_pos + 4].copy_from_slice(&arr_len.to_le_bytes());
            // invalidated_properties: empty as
            while !body.len().is_multiple_of(4) {
                body.push(0);
            }
            body.extend_from_slice(&0u32.to_le_bytes());
            DBusMessage {
                msg_type: DBUS_TYPE_SIGNAL,
                path: path.to_string(),
                iface: DBUS_PROPERTIES_IFACE.to_string(),
                member: "PropertiesChanged".to_string(),
                body,
                ..DBusMessage::default()
            }
        }

        // 1. Parser accepts Console_0/Console_1 Mouse.IsAbsolute signals and ignores others.
        let sig_true = build_mouse_props_changed(DBUS_CONSOLE_OBJ, DBUS_MOUSE_IFACE, true);
        let sig_false = build_mouse_props_changed(DBUS_CONSOLE_1_OBJ, DBUS_MOUSE_IFACE, false);
        let sig_other = build_mouse_props_changed(DBUS_CONSOLE_OBJ, DBUS_CONSOLE_IFACE, true);
        assert_eq!(parse_mouse_is_absolute_changed(&sig_true), Some(true));
        assert_eq!(parse_mouse_is_absolute_changed(&sig_false), Some(false));
        assert_eq!(parse_mouse_is_absolute_changed(&sig_other), None);

        // 2. Runtime flip false -> true -> false seamlessly switches RelMotion <-> SetAbsPosition
        //    and auto-toggles pointer_to_touch when enabled.
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut state = DBusInputState::new_multi(
            Arc::new(Mutex::new(writer)),
            [Arc::new(AtomicU32::new(1920)), Arc::new(AtomicU32::new(0))],
            [Arc::new(AtomicU32::new(1080)), Arc::new(AtomicU32::new(0))],
            false,
            None,
        );
        state.set_auto_pointer_to_touch(true);
        state.set_pointer_to_touch(true);

        // Initially mouse_is_absolute=false + pointer_to_touch=true.
        assert!(!state.mouse_is_absolute());
        assert!(state.pointer_to_touch());

        // Flip to true (macOS enumerated usb-tablet) -> auto pointer_to_touch turns off,
        // PointerMotionAbs now emits Mouse.SetAbsPosition!
        state
            .set_mouse_is_absolute(parse_mouse_is_absolute_changed(&sig_true).unwrap())
            .await;
        assert!(state.mouse_is_absolute());
        assert!(!state.pointer_to_touch());
        state
            .handle_event(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 500.0,
                y: 300.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: Some((15.0, -5.0)),
            })
            .await
            .unwrap();
        let m_abs = qemu.read_message().await.unwrap();
        assert_eq!(m_abs.iface, DBUS_MOUSE_IFACE);
        assert_eq!(m_abs.member, "SetAbsPosition");

        // Flip back to false (with auto_pointer_to_touch off) -> PointerMotionAbs emits RelMotion!
        state.set_auto_pointer_to_touch(false);
        state
            .set_mouse_is_absolute(parse_mouse_is_absolute_changed(&sig_false).unwrap())
            .await;
        assert!(!state.mouse_is_absolute());
        state
            .handle_event(InputEvent::PointerMotionAbs {
                console_idx: 0,
                x: 520.0,
                y: 310.0,
                surface_w: 1920,
                surface_h: 1080,
                delta: Some((20.0, 10.0)),
            })
            .await
            .unwrap();
        let m_rel = qemu.read_message().await.unwrap();
        assert_eq!(m_rel.iface, DBUS_MOUSE_IFACE);
        assert_eq!(m_rel.member, "RelMotion");
    }

    #[test]
    fn adaptive_breathing_gap_steps_down_and_backs_off_instantly() {
        let mut gap = AdaptiveBreathingGap::new(Duration::from_millis(60));
        assert_eq!(gap.current(), Duration::from_millis(60));

        // Sustained fast screendumps (< 12 ms) walk gap smoothly down to 16 ms floor.
        for _ in 0..80 {
            let _ = gap.observe(Duration::from_millis(3));
        }
        assert_eq!(gap.current(), Duration::from_millis(16));

        // Any single slow screendump (> 20 ms) backs off immediately to configured.max(3x) capped 250 ms.
        let slow = gap.observe(Duration::from_millis(35));
        assert_eq!(slow, Duration::from_millis(105));
        assert_eq!(gap.current(), Duration::from_millis(105));

        let extreme = gap.observe(Duration::from_millis(200));
        assert_eq!(extreme, Duration::from_millis(250));
    }

    #[tokio::test]
    async fn idle_keepalive_nudge_fires_only_when_viewers_positive() {
        use std::sync::atomic::AtomicUsize;

        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let gw = Arc::new(AtomicU32::new(1920));
        let gh = Arc::new(AtomicU32::new(1080));
        let state = DBusInputState::new_with_consoles(
            Arc::new(Mutex::new(writer)),
            [(0, gw, gh)],
            true,
            None,
        );

        let viewer_count = Arc::new(AtomicUsize::new(0));
        let viewers: ViewerCountFn = {
            let vc = Arc::clone(&viewer_count);
            Arc::new(move || vc.load(Ordering::Relaxed))
        };
        let (_input_tx, input_rx) = mpsc::channel(8);
        let (unified_clip_tx, _unified_clip_rx) = mpsc::channel(4);
        let (_mouse_abs_tx, mouse_abs_rx) = watch::channel(true);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (err_tx, _err_rx) = oneshot::channel();
        let gate = RefreshPumpGate::new(DEFAULT_ACTIVITY_WINDOW, DEFAULT_BOOST_DEDUP);

        let loop_task = tokio::spawn(run_dbus_input_loop(
            state,
            input_rx,
            unified_clip_tx,
            gate,
            viewers,
            Some(Duration::from_millis(40)),
            mouse_abs_rx,
            stop_rx,
            err_tx,
        ));

        // With viewers == 0, keepalive must emit ZERO D-Bus mouse messages.
        assert!(
            timeout(Duration::from_millis(110), qemu.read_message())
                .await
                .is_err(),
            "expected zero keepalive messages while viewers == 0"
        );

        // Once a viewer attaches, keepalive emits a benign 1px round-trip SetAbsPosition pair.
        viewer_count.store(1, Ordering::Relaxed);
        let m1 = timeout(Duration::from_millis(250), qemu.read_message())
            .await
            .expect("first keepalive nudge")
            .unwrap();
        let m2 = timeout(Duration::from_millis(250), qemu.read_message())
            .await
            .expect("return keepalive nudge")
            .unwrap();
        assert_eq!(m1.iface, DBUS_MOUSE_IFACE);
        assert_eq!(m1.member, "SetAbsPosition");
        assert_eq!(m2.iface, DBUS_MOUSE_IFACE);
        assert_eq!(m2.member, "SetAbsPosition");
        assert_ne!(m1.body, m2.body, "round-trip must move 1px and return");

        let _ = stop_tx.send(true);
        let _ = loop_task.await;
    }

    #[tokio::test]
    async fn held_and_repeated_backspace_forwards_presses_and_releases_cleanly() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let client = Arc::new(Mutex::new(writer));
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let mut state = DBusInputState::new(
            client,
            Arc::new(AtomicU32::new(1920)),
            Arc::new(AtomicU32::new(1080)),
        );
        state.key_pacer = HidKeyPacer::new(Duration::ZERO, HID_KEY_BURST);

        // Repeated Backspace (evdev 14 -> QEMU AT set-1 0x0E) down events must NOT be dropped
        // and must NOT emit spurious intermediate Release messages.
        for _ in 0..3 {
            assert!(
                state
                    .handle_event(InputEvent::Key {
                        evdev_code: 14,
                        pressed: true,
                    })
                    .await
                    .unwrap()
            );
            let msg = qemu.read_message().await.unwrap();
            assert_eq!(msg.iface, DBUS_KEYBOARD_IFACE);
            assert_eq!(msg.member, "Press");
            assert_eq!(u32::from_le_bytes(msg.body[0..4].try_into().unwrap()), 0x0E);
        }

        // Explicit keyup emits Release(0x0E).
        assert!(
            !state
                .handle_event(InputEvent::Key {
                    evdev_code: 14,
                    pressed: false,
                })
                .await
                .unwrap()
        );
        let up = qemu.read_message().await.unwrap();
        assert_eq!(up.iface, DBUS_KEYBOARD_IFACE);
        assert_eq!(up.member, "Release");
        assert_eq!(u32::from_le_bytes(up.body[0..4].try_into().unwrap()), 0x0E);

        // Held Backspace followed by blur/disconnect ReleaseAll releases cleanly.
        assert!(
            state
                .handle_event(InputEvent::Key {
                    evdev_code: 14,
                    pressed: true,
                })
                .await
                .unwrap()
        );
        let _ = qemu.read_message().await.unwrap();
        assert!(!state.handle_event(InputEvent::ReleaseAll).await.unwrap());
        let rel = qemu.read_message().await.unwrap();
        assert_eq!(rel.iface, DBUS_KEYBOARD_IFACE);
        assert_eq!(rel.member, "Release");
        assert_eq!(u32::from_le_bytes(rel.body[0..4].try_into().unwrap()), 0x0E);
    }
}
