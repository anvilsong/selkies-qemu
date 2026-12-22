//! Multi-VM-safe virtual gamepad bridge from Selkies `selkies_event{1000..1003}.sock`
//! to per-VM Linux `/dev/uinput` devices hotplugged into QEMU via QMP
//! `virtio-input-host-pci`.
//!
//! Why `selkies-qemu` owns `/dev/uinput` instead of letting Selkies create it:
//! 1. **Multi-VM isolation**: Selkies `2.3.0` hardcodes host-global
//!    `EVIOCGPHYS = "virtual/input/selkies_ev{slot}/phys"` across containers.
//!    Running Selkies with `SELKIES_UINPUT_GAMEPAD=false` and creating the
//!    `uinput` node here with `UI_SET_PHYS = "selkies-qemu/<pid>/pad<slot>"`
//!    eliminates cross-container collisions and resolves `/dev/input/eventN`
//!    deterministically via `UI_GET_SYSNAME` + `/sys/devices/virtual/input/`.
//! 2. **Windows `vioinput` compatibility (`GamepadProfile::WindowsJoystick`)**:
//!    `virtio-win/kvm-guest-drivers-windows` `vioinput/sys/HidJoystick.c:153`
//!    strictly requires button codes in `BTN_JOYSTICK..BTN_GAMEPAD`
//!    (`0x120..0x12F`) and ignores `BTN_GAMEPAD` (`0x130..0x13E`) and
//!    `ABS_HAT0X/Y`. Remapping the 11 Xbox buttons + 4 D-pad directions into
//!    `0x120..0x12E` alongside the 6 analog axes (`ABS_X/Y/Z/RX/RY/RZ`) lets
//!    stock Windows `vioinput` enumerate a real 15-button, 6-axis HID Game
//!    Controller with zero guest driver installs.
//! 3. **Linux native compatibility (`GamepadProfile::Xbox360`)**:
//!    Preserves the full `Microsoft X-Box 360 pad` (`0x045e:0x028e`) layout
//!    (`BTN_A..BTN_THUMBR` + all 8 axes including `ABS_HAT0X/Y`) for Linux
//!    `virtio-input.ko` guests.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
#[cfg(target_os = "linux")]
use tracing::info;
use tracing::{debug, warn};

use crate::config::{Config, GamepadProfile};
use crate::qmp::QmpClient;

/// Exact byte length of Selkies' `js_config_t` handshake header sent on every
/// `selkies_event{1000..1003}.sock` connection (`crates/selkies/src/gamepad/mapper.rs:244`).
pub const INTERPOSER_CONFIG_SIZE: usize = 1360;
/// Size of a 64-bit Linux `struct input_event` (`sec: i64, usec: i64, type: u16, code: u16, value: i32`).
pub const INPUT_EVENT_64_SIZE: usize = 24;

// Linux evdev event types (`linux/input-event-codes.h`).
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0x00;

// Linux relative mouse axes & buttons (for `ENABLE_RAW_POINTER=1` uinput mouse).
pub const REL_X: u16 = 0x00;
pub const REL_Y: u16 = 0x01;
pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

pub const REL_MOUSE_QMP_ID: &str = "sq-relmouse";
pub const REL_MOUSE_VENDOR: u16 = 0x413c;
pub const REL_MOUSE_PRODUCT: u16 = 0x301a;
pub const REL_MOUSE_VERSION: u16 = 0x0100;
pub const REL_MOUSE_NAME: &str = "Dell MS116 USB Optical Mouse";

// Linux joystick button range (`0x120..0x12F`) required by Windows `vioinput` (`HidJoystick.c:153`).
pub const BTN_JOYSTICK: u16 = 0x120;

// Linux Xbox 360 gamepad buttons (`0x130..0x13E`, `mapper.rs:29-32`).
pub const BTN_A: u16 = 0x130;
pub const BTN_B: u16 = 0x131;
pub const BTN_X: u16 = 0x133;
pub const BTN_Y: u16 = 0x134;
pub const BTN_TL: u16 = 0x136;
pub const BTN_TR: u16 = 0x137;
pub const BTN_SELECT: u16 = 0x13a;
pub const BTN_START: u16 = 0x13b;
pub const BTN_MODE: u16 = 0x13c;
pub const BTN_THUMBL: u16 = 0x13d;
pub const BTN_THUMBR: u16 = 0x13e;

pub const XBOX_BUTTONS: [u16; 11] = [
    BTN_A, BTN_B, BTN_X, BTN_Y, BTN_TL, BTN_TR, BTN_SELECT, BTN_START, BTN_MODE, BTN_THUMBL,
    BTN_THUMBR,
];

/// Windows `vioinput` joystick button codes: 11 mapped Xbox buttons (`0x120..0x12A`)
/// plus 4 D-pad directions Up/Down/Left/Right (`0x12B..0x12E`), strictly `< BTN_GAMEPAD (0x130)`.
pub const WIN_JOY_BTN_DPAD_UP: u16 = BTN_JOYSTICK + 11;
pub const WIN_JOY_BTN_DPAD_DOWN: u16 = BTN_JOYSTICK + 12;
pub const WIN_JOY_BTN_DPAD_LEFT: u16 = BTN_JOYSTICK + 13;
pub const WIN_JOY_BTN_DPAD_RIGHT: u16 = BTN_JOYSTICK + 14;
pub const WIN_JOY_BUTTON_COUNT: u16 = 15;

// Linux absolute axes (`mapper.rs:36-38`).
pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;
pub const ABS_Z: u16 = 0x02;
pub const ABS_RX: u16 = 0x03;
pub const ABS_RY: u16 = 0x04;
pub const ABS_RZ: u16 = 0x05;
pub const ABS_HAT0X: u16 = 0x10;
pub const ABS_HAT0Y: u16 = 0x11;

pub const XBOX_AXES: [u16; 8] = [
    ABS_X, ABS_Y, ABS_Z, ABS_RX, ABS_RY, ABS_RZ, ABS_HAT0X, ABS_HAT0Y,
];
pub const WIN_JOY_AXES: [u16; 6] = [ABS_X, ABS_Y, ABS_Z, ABS_RX, ABS_RY, ABS_RZ];

pub const ABS_MIN_VAL: i32 = -32767;
pub const ABS_MAX_VAL: i32 = 32767;
pub const ABS_HAT_MIN_VAL: i32 = -1;
pub const ABS_HAT_MAX_VAL: i32 = 1;

pub const BUS_USB: u16 = 0x03;
pub const XBOX_VENDOR: u16 = 0x045e;
pub const XBOX_PRODUCT: u16 = 0x028e;
pub const XBOX_VERSION: u16 = 0x0114;
pub const XBOX_PAD_NAME: &str = "Microsoft X-Box 360 pad";

pub const WIN_JOY_VENDOR: u16 = 0x0079;
pub const WIN_JOY_PRODUCT: u16 = 0x0006;
pub const WIN_JOY_VERSION: u16 = 0x0100;
pub const WIN_JOY_PAD_NAME: &str = "Generic USB Joystick";

/// Returns Selkies' evdev interposer Unix socket path for zero-based `slot` (`0..4`).
pub fn evdev_socket_path(runtime_dir: &str, slot: u8) -> PathBuf {
    Path::new(runtime_dir).join(format!("selkies_event{}.sock", 1000 + u16::from(slot)))
}

/// Returns the per-VM unique neutral `UI_SET_PHYS` string for `slot`, avoiding
/// collisions when multiple containers share a Linux host kernel while exposing
/// no virtualization/project markers to the guest.
pub fn gamepad_phys_path(pid: u32, slot: u8) -> String {
    format!("usb-0000:00:14.0-{pid}/input{slot}")
}

/// Returns the deterministic QMP device ID for gamepad `slot`.
pub fn gamepad_qmp_id(slot: u8) -> String {
    format!("sq-pad{slot}")
}

/// Resolves the QMP PCIe bus name for `slot` from `base_bus` (e.g. `"sq-rp0"` ->
/// `"sq-rp0"` for slot 0, `"sq-rp1"` for slot 1; empty string passes through empty).
pub fn gamepad_bus_for_slot(base_bus: &str, slot: u8) -> String {
    let trimmed = base_bus.trim();
    if trimmed.is_empty() || slot == 0 {
        return trimmed.to_string();
    }
    if let Some(prefix) = trimmed.strip_suffix('0') {
        return format!("{prefix}{slot}");
    }
    trimmed.to_string()
}

/// Decodes one 24-byte 64-bit `struct input_event` into `(ev_type, code, value)`.
pub fn parse_evdev_event_64(buf: &[u8; INPUT_EVENT_64_SIZE]) -> (u16, u16, i32) {
    let ev_type = u16::from_ne_bytes([buf[16], buf[17]]);
    let code = u16::from_ne_bytes([buf[18], buf[19]]);
    let value = i32::from_ne_bytes([buf[20], buf[21], buf[22], buf[23]]);
    (ev_type, code, value)
}

/// Encodes `(ev_type, code, value)` as a 24-byte 64-bit `struct input_event`
/// (zero timestamp; kernel fills timestamp on `/dev/uinput` injection).
pub fn encode_evdev_event_64(ev_type: u16, code: u16, value: i32) -> [u8; INPUT_EVENT_64_SIZE] {
    let mut out = [0u8; INPUT_EVENT_64_SIZE];
    out[16..18].copy_from_slice(&ev_type.to_ne_bytes());
    out[18..20].copy_from_slice(&code.to_ne_bytes());
    out[20..24].copy_from_slice(&value.to_ne_bytes());
    out
}

/// Maps a standard Xbox 360 `BTN_GAMEPAD` code (`0x130..0x13E`) to its Windows
/// `vioinput` `BTN_JOYSTICK` slot (`0x120..0x12A`).
pub fn xbox_button_to_win_joystick(code: u16) -> Option<u16> {
    XBOX_BUTTONS
        .iter()
        .position(|&c| c == code)
        .map(|idx| BTN_JOYSTICK + idx as u16)
}

/// Stateful per-slot evdev event translator supporting both native Linux
/// (`Xbox360`) and Windows `vioinput` (`WindowsJoystick`) profiles.
#[derive(Debug, Clone)]
pub struct GamepadTranslator {
    profile: GamepadProfile,
    hat_x: i32,
    hat_y: i32,
}

impl GamepadTranslator {
    pub fn new(profile: GamepadProfile) -> Self {
        Self {
            profile,
            hat_x: 0,
            hat_y: 0,
        }
    }

    /// Translates one incoming `(ev_type, code, value)` from Selkies' evdev
    /// interposer socket into zero or more output evdev tuples for `/dev/uinput`.
    pub fn translate(&mut self, ev_type: u16, code: u16, value: i32) -> Vec<(u16, u16, i32)> {
        match self.profile {
            GamepadProfile::Xbox360 => match ev_type {
                EV_SYN if code == SYN_REPORT => vec![(EV_SYN, SYN_REPORT, 0)],
                EV_KEY if XBOX_BUTTONS.contains(&code) => {
                    vec![(EV_KEY, code, i32::from(value != 0))]
                }
                EV_ABS if XBOX_AXES.contains(&code) => {
                    let clamped = if code == ABS_HAT0X || code == ABS_HAT0Y {
                        value.clamp(ABS_HAT_MIN_VAL, ABS_HAT_MAX_VAL)
                    } else {
                        value.clamp(ABS_MIN_VAL, ABS_MAX_VAL)
                    };
                    vec![(EV_ABS, code, clamped)]
                }
                _ => Vec::new(),
            },
            GamepadProfile::WindowsJoystick => match ev_type {
                EV_SYN if code == SYN_REPORT => vec![(EV_SYN, SYN_REPORT, 0)],
                EV_KEY => xbox_button_to_win_joystick(code)
                    .map(|mapped| vec![(EV_KEY, mapped, i32::from(value != 0))])
                    .unwrap_or_default(),
                EV_ABS if WIN_JOY_AXES.contains(&code) => {
                    vec![(EV_ABS, code, value.clamp(ABS_MIN_VAL, ABS_MAX_VAL))]
                }
                EV_ABS if code == ABS_HAT0X => {
                    let next = value.clamp(-1, 1);
                    let prev = self.hat_x;
                    self.hat_x = next;
                    hat_axis_to_buttons(prev, next, WIN_JOY_BTN_DPAD_LEFT, WIN_JOY_BTN_DPAD_RIGHT)
                }
                EV_ABS if code == ABS_HAT0Y => {
                    let next = value.clamp(-1, 1);
                    let prev = self.hat_y;
                    self.hat_y = next;
                    hat_axis_to_buttons(prev, next, WIN_JOY_BTN_DPAD_UP, WIN_JOY_BTN_DPAD_DOWN)
                }
                _ => Vec::new(),
            },
        }
    }
}

fn hat_axis_to_buttons(prev: i32, next: i32, neg_btn: u16, pos_btn: u16) -> Vec<(u16, u16, i32)> {
    let mut out = Vec::with_capacity(2);
    if prev < 0 && next >= 0 {
        out.push((EV_KEY, neg_btn, 0));
    }
    if prev > 0 && next <= 0 {
        out.push((EV_KEY, pos_btn, 0));
    }
    if next < 0 && prev >= 0 {
        out.push((EV_KEY, neg_btn, 1));
    }
    if next > 0 && prev <= 0 {
        out.push((EV_KEY, pos_btn, 1));
    }
    out
}

/// Resolves `/dev/input/eventN` inside `sysfs_base/<sysname>/`.
pub fn resolve_sysfs_event_node(sysfs_base: &Path, sysname: &str) -> Option<String> {
    let entries = std::fs::read_dir(sysfs_base.join(sysname)).ok()?;
    let mut nodes: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("event"))
        .map(|n| format!("/dev/input/{n}"))
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// Returns the per-VM unique `UI_SET_PHYS` string for the relative pointer mouse
/// (`ENABLE_RAW_POINTER=1`), avoiding cross-container collisions.
pub fn rel_mouse_phys_path(pid: u32) -> String {
    format!("usb-0000:00:14.0-{pid}/input0")
}

/// Resolves the QMP PCIe bus name for the opt-in relative mouse device:
/// honors `QEMU_RAW_POINTER_BUS` if non-empty, otherwise picks the next root
/// port after `GAMEPAD_SLOTS` when `ENABLE_GAMEPAD=1` (e.g. `sq-rp1`), or
/// `QEMU_GAMEPAD_BUS` directly (e.g. `sq-rp0`) when gamepads are disabled.
pub fn rel_mouse_bus(cfg: &Config) -> String {
    let explicit = cfg.raw_pointer_pci_bus.trim();
    if !explicit.is_empty() {
        return explicit.to_string();
    }
    if cfg.enable_gamepad {
        gamepad_bus_for_slot(&cfg.gamepad_pci_bus, cfg.gamepad_slots.clamp(1, 4))
    } else {
        cfg.gamepad_pci_bus.trim().to_string()
    }
}

/// Encodes a non-zero `(dx, dy)` relative mouse delta plus `SYN_REPORT` into a
/// contiguous stack buffer (48 or 72 bytes) for a single atomic `/dev/uinput`
/// `write()` syscall. Returns `(buf, byte_len)`.
pub fn encode_rel_mouse_batch(dx: i32, dy: i32) -> ([u8; INPUT_EVENT_64_SIZE * 3], usize) {
    let mut out = [0u8; INPUT_EVENT_64_SIZE * 3];
    if dx == 0 && dy == 0 {
        return (out, 0);
    }
    let mut off = 0usize;
    if dx != 0 {
        out[off..off + INPUT_EVENT_64_SIZE]
            .copy_from_slice(&encode_evdev_event_64(EV_REL, REL_X, dx));
        off += INPUT_EVENT_64_SIZE;
    }
    if dy != 0 {
        out[off..off + INPUT_EVENT_64_SIZE]
            .copy_from_slice(&encode_evdev_event_64(EV_REL, REL_Y, dy));
        off += INPUT_EVENT_64_SIZE;
    }
    out[off..off + INPUT_EVENT_64_SIZE]
        .copy_from_slice(&encode_evdev_event_64(EV_SYN, SYN_REPORT, 0));
    off += INPUT_EVENT_64_SIZE;
    (out, off)
}

/// Sums any immediately queued relative mouse `(dx, dy)` deltas via `try_recv`
/// (up to 64 samples) so rapid high-polling bursts emit one coalesced atomic
/// `SYN_REPORT` packet instead of queueing stale syscalls.
pub fn drain_coalesced_rel_deltas(
    first: (i32, i32),
    rx: &mut mpsc::Receiver<(i32, i32)>,
) -> (i32, i32) {
    let (mut dx, mut dy) = first;
    for _ in 0..64 {
        match rx.try_recv() {
            Ok((nx, ny)) => {
                dx = dx.saturating_add(nx);
                dy = dy.saturating_add(ny);
            }
            Err(_) => break,
        }
    }
    (dx, dy)
}

/// Non-blocking handle for sending raw relative mouse `(dx, dy)` counts to the
/// hotplugged `/dev/uinput` -> QEMU `virtio-input-host-pci` relative mouse.
#[derive(Clone)]
pub struct RelativeMouseHandle {
    tx: mpsc::Sender<(i32, i32)>,
    ready: Arc<AtomicBool>,
}

impl RelativeMouseHandle {
    /// Returns `true` once `/dev/uinput` is created and hotplugged into QEMU.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Queues a non-zero `(dx, dy)` relative delta for immediate evdev injection.
    /// Returns `false` if the device is not ready (allowing callers to fall back
    /// cleanly to clamped absolute pointer integration).
    pub fn send_delta(&self, dx: i32, dy: i32) -> bool {
        if !self.is_ready() {
            return false;
        }
        if dx == 0 && dy == 0 {
            return true;
        }
        match self.tx.try_send((dx, dy)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Device is active; drop oldest/burst without falling back to abs.
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(tx: mpsc::Sender<(i32, i32)>, ready: bool) -> Self {
        Self {
            tx,
            ready: Arc::new(AtomicBool::new(ready)),
        }
    }
}

/// Spawns the opt-in per-VM `/dev/uinput` relative mouse bridge when
/// `ENABLE_RAW_POINTER=1`, allowing 3D/FPS/CAD apps inside a VM with an
/// absolute tablet (`usb-tablet`/`virtio-tablet-pci`) to receive genuine
/// unbounded hardware `EV_REL` deltas via `virtio-input-host-pci`.
pub fn spawn_relative_mouse_bridge(
    cfg: &Config,
    qmp: Arc<QmpClient>,
    shutdown: watch::Receiver<bool>,
) -> Option<(RelativeMouseHandle, JoinHandle<()>)> {
    if !cfg.enable_raw_pointer {
        return None;
    }
    let (tx, rx) = mpsc::channel::<(i32, i32)>(256);
    let ready = Arc::new(AtomicBool::new(false));
    let handle = RelativeMouseHandle {
        tx,
        ready: Arc::clone(&ready),
    };
    let bus = rel_mouse_bus(cfg);
    let task = tokio::spawn(async move {
        run_relative_mouse_loop(bus, qmp, rx, ready, shutdown).await;
    });
    Some((handle, task))
}

/// Returns `true` for permanent `/dev/uinput` or QEMU `/dev/input/event*`
/// open failures (`ENOENT`, `EACCES`, `EPERM`) where retrying QMP `device_add`
/// would spin fruitlessly and stall QEMU's main loop.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_non_retryable_uinput_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    let is_device_open = low.contains("open /dev/uinput:")
        || low.contains("could not open '/dev/input/event")
        || low.contains("open /dev/input/event");
    is_device_open
        && (low.contains("no such file")
            || low.contains("not found")
            || low.contains("permission denied")
            || low.contains("operation not permitted"))
}

async fn run_relative_mouse_loop(
    bus: String,
    qmp: Arc<QmpClient>,
    mut rx: mpsc::Receiver<(i32, i32)>,
    ready: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) {
    #[cfg(target_os = "linux")]
    {
        let mut backoff = Duration::from_secs(1);
        while !*shutdown.borrow() {
            let started = std::time::Instant::now();
            match run_linux_rel_mouse_session(&bus, &qmp, &mut rx, &ready, &mut shutdown).await {
                Ok(()) => break,
                Err(err) => {
                    ready.store(false, Ordering::Release);
                    if *shutdown.borrow() {
                        break;
                    }
                    if is_non_retryable_uinput_error(&err) {
                        warn!(
                            bus = %bus,
                            qmp_id = REL_MOUSE_QMP_ID,
                            err = %err,
                            "raw pointer uinput bridge unavailable — falling back to clamped absolute integration"
                        );
                        break;
                    }
                    if started.elapsed() > Duration::from_secs(10) {
                        backoff = Duration::from_secs(1);
                    }
                    warn!(
                        bus = %bus,
                        qmp_id = REL_MOUSE_QMP_ID,
                        retry_in_secs = backoff.as_secs(),
                        err = %err,
                        "raw pointer uinput bridge failed — retrying"
                    );
                    tokio::select! {
                        _ = sleep(backoff) => {}
                        _ = shutdown.changed() => break,
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                }
            }
        }
        ready.store(false, Ordering::Release);
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = (&bus, &qmp, &mut rx, &ready);
        warn!("ENABLE_RAW_POINTER requires Linux /dev/uinput — bridge inactive on non-Linux host");
        let _ = shutdown.changed().await;
    }
}

#[cfg(target_os = "linux")]
async fn run_linux_rel_mouse_session(
    bus: &str,
    qmp: &QmpClient,
    rx: &mut mpsc::Receiver<(i32, i32)>,
    ready: &Arc<AtomicBool>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let phys = rel_mouse_phys_path(std::process::id());
    let dev = linux_uinput::UInputDevice::create_relative_mouse(&phys)?;
    let evdev_path = dev.wait_event_node(Duration::from_secs(2)).await?;

    let mut attached_bus = bus.to_string();
    let mut hotplug_res = qmp
        .hotplug_virtio_input(REL_MOUSE_QMP_ID, &evdev_path, &attached_bus)
        .await;
    if let Err(ref err) = hotplug_res {
        let low = err.to_ascii_lowercase();
        if low.contains("duplicate") {
            let _ = qmp
                .unplug_and_wait(REL_MOUSE_QMP_ID, Duration::from_secs(2))
                .await;
            hotplug_res = qmp
                .hotplug_virtio_input(REL_MOUSE_QMP_ID, &evdev_path, &attached_bus)
                .await;
        } else if !attached_bus.is_empty() && (low.contains("not found") || low.contains("no free"))
        {
            // Retry on QEMU's default PCI bus when the derived root port doesn't exist.
            debug!(
                bus = %attached_bus,
                err = %err,
                "raw pointer bus unavailable — retrying on default QEMU bus"
            );
            attached_bus.clear();
            hotplug_res = qmp
                .hotplug_virtio_input(REL_MOUSE_QMP_ID, &evdev_path, "")
                .await;
        }
    }
    hotplug_res.map_err(|err| format!("qmp hotplug_virtio_input ({REL_MOUSE_QMP_ID}): {err}"))?;

    ready.store(true, Ordering::Release);
    info!(
        qmp_id = REL_MOUSE_QMP_ID,
        bus = %attached_bus,
        phys = %phys,
        evdev = %evdev_path,
        "raw pointer relative mouse bridge active (uinput EV_REL -> virtio-input-host-pci)"
    );

    let loop_res: Result<(), String> = loop {
        tokio::select! {
            maybe = rx.recv() => {
                match maybe {
                    Some(first) => {
                        let (dx, dy) = drain_coalesced_rel_deltas(first, rx);
                        let (buf, len) = encode_rel_mouse_batch(dx, dy);
                        if len > 0
                            && let Err(err) = dev.emit_raw(&buf[..len])
                        {
                            break Err(format!("uinput emit rel mouse batch: {err}"));
                        }
                    }
                    None => break Ok(()),
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break Ok(());
                }
            }
        }
    };

    ready.store(false, Ordering::Release);
    if let Err(err) = qmp.unplug_device(REL_MOUSE_QMP_ID).await {
        debug!(
            qmp_id = REL_MOUSE_QMP_ID,
            err = %err,
            "qmp unplug_device during raw pointer teardown"
        );
    }
    drop(dev);
    loop_res
}

/// Spawns per-slot gamepad bridges for `0..cfg.gamepad_slots` sharing `qmp`.
pub fn spawn_gamepad_bridges(
    cfg: &Config,
    qmp: Arc<QmpClient>,
    shutdown: watch::Receiver<bool>,
) -> Vec<JoinHandle<()>> {
    let mut handles = Vec::new();
    if !cfg.enable_gamepad {
        return handles;
    }
    let slots = cfg.gamepad_slots.clamp(1, 4);
    for slot in 0..slots {
        let runtime_dir = cfg.wayland_runtime_dir.clone();
        let profile = cfg.gamepad_profile;
        let bus = gamepad_bus_for_slot(&cfg.gamepad_pci_bus, slot);
        let qmp_c = Arc::clone(&qmp);
        let sd = shutdown.clone();
        handles.push(tokio::spawn(async move {
            run_gamepad_slot(slot, runtime_dir, profile, bus, qmp_c, sd).await;
        }));
    }
    handles
}

async fn run_gamepad_slot(
    slot: u8,
    runtime_dir: String,
    profile: GamepadProfile,
    bus: String,
    qmp: Arc<QmpClient>,
    mut shutdown: watch::Receiver<bool>,
) {
    let sock_path = evdev_socket_path(&runtime_dir, slot);
    let qmp_id = gamepad_qmp_id(slot);

    while !*shutdown.borrow() {
        if !sock_path.exists() {
            tokio::select! {
                _ = sleep(Duration::from_millis(250)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        let mut stream = match UnixStream::connect(&sock_path).await {
            Ok(s) => s,
            Err(err) => {
                debug!(
                    slot,
                    socket = %sock_path.display(),
                    err = %err,
                    "gamepad evdev socket connect failed — retrying"
                );
                tokio::select! {
                    _ = sleep(Duration::from_secs(1)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        };

        // Selkies evdev interposer handshake:
        // 1. Server immediately sends 1,360-byte `js_config_t`.
        // 2. Client writes 1-byte word size (`8u8` = 64-bit -> 24-byte `struct input_event`).
        let mut cfg_hdr = vec![0u8; INTERPOSER_CONFIG_SIZE];
        let handshake = async {
            stream.read_exact(&mut cfg_hdr).await?;
            stream.write_all(&[8u8]).await?;
            Ok::<(), std::io::Error>(())
        };
        let hs_res = tokio::select! {
            r = handshake => Some(r),
            _ = shutdown.changed() => None,
        };
        match hs_res {
            None => return,
            Some(Err(err)) => {
                warn!(slot, err = %err, "gamepad interposer handshake failed — retrying");
                tokio::select! {
                    _ = sleep(Duration::from_secs(1)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
            Some(Ok(())) => {}
        }

        #[cfg(target_os = "linux")]
        {
            if let Err(err) =
                run_linux_slot_session(slot, profile, &bus, &qmp_id, &qmp, stream, &mut shutdown)
                    .await
            {
                if *shutdown.borrow() {
                    return;
                }
                warn!(slot, qmp_id = %qmp_id, err = %err, "gamepad slot ended — retrying");
            }
            tokio::select! {
                _ = sleep(Duration::from_secs(1)) => {}
                _ = shutdown.changed() => return,
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let _ = (&profile, &bus, &qmp_id, &qmp, stream);
            warn!(
                slot,
                "ENABLE_GAMEPAD requires Linux /dev/uinput — bridge inactive on non-Linux host"
            );
            let _ = shutdown.changed().await;
            return;
        }
    }
}

#[cfg(target_os = "linux")]
async fn run_linux_slot_session(
    slot: u8,
    profile: GamepadProfile,
    bus: &str,
    qmp_id: &str,
    qmp: &QmpClient,
    mut stream: UnixStream,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let phys = gamepad_phys_path(std::process::id(), slot);
    let dev = linux_uinput::UInputDevice::create(profile, &phys)?;
    let evdev_path = dev.wait_event_node(Duration::from_secs(2)).await?;

    // Hotplug into QEMU via QMP `device_add driver=virtio-input-host-pci`.
    // If a stale `sq-padN` remains from an earlier sidecar restart, unplug and
    // wait for QEMU's async PCIe hot-unplug to complete before re-adding.
    if let Err(err) = qmp.hotplug_virtio_input(qmp_id, &evdev_path, bus).await {
        if err.to_ascii_lowercase().contains("duplicate") {
            let _ = qmp.unplug_and_wait(qmp_id, Duration::from_secs(2)).await;
            qmp.hotplug_virtio_input(qmp_id, &evdev_path, bus).await?;
        } else {
            return Err(format!("qmp hotplug_virtio_input ({qmp_id}): {err}"));
        }
    }

    info!(
        slot,
        profile = profile.as_str(),
        qmp_id,
        bus,
        phys = %phys,
        evdev = %evdev_path,
        "gamepad bridge active (uinput -> virtio-input-host-pci)"
    );

    let mut translator = GamepadTranslator::new(profile);
    let mut raw = [0u8; INPUT_EVENT_64_SIZE];
    let loop_res: Result<(), String> = 'ev_loop: loop {
        tokio::select! {
            res = stream.read_exact(&mut raw) => {
                match res {
                    Ok(_) => {
                        let (ev_type, code, value) = parse_evdev_event_64(&raw);
                        for (t, c, v) in translator.translate(ev_type, code, value) {
                            if let Err(err) = dev.emit(t, c, v) {
                                break 'ev_loop Err(format!("uinput emit: {err}"));
                            }
                        }
                    }
                    Err(err) => break 'ev_loop Err(format!("gamepad evdev socket read: {err}")),
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break 'ev_loop Ok(());
                }
            }
        }
    };

    // Unplug from QEMU BEFORE destroying `/dev/uinput` so QEMU releases `EVIOCGRAB` cleanly.
    if let Err(err) = qmp.unplug_device(qmp_id).await {
        debug!(qmp_id, err = %err, "qmp unplug_device during gamepad teardown");
    }
    drop(dev);
    loop_res
}

#[cfg(target_os = "linux")]
mod linux_uinput {
    use std::ffi::{CString, c_int, c_ulong};
    use std::fs::{File, OpenOptions};
    use std::io::{self, Write};
    use std::mem::size_of;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use tokio::time::sleep;

    use super::{
        ABS_HAT_MAX_VAL, ABS_HAT_MIN_VAL, ABS_HAT0X, ABS_HAT0Y, ABS_MAX_VAL, ABS_MIN_VAL,
        BTN_JOYSTICK, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BUS_USB, EV_ABS, EV_KEY, EV_REL, EV_SYN,
        REL_MOUSE_NAME, REL_MOUSE_PRODUCT, REL_MOUSE_VENDOR, REL_MOUSE_VERSION, REL_X, REL_Y,
        WIN_JOY_AXES, WIN_JOY_BUTTON_COUNT, WIN_JOY_PAD_NAME, WIN_JOY_PRODUCT, WIN_JOY_VENDOR,
        WIN_JOY_VERSION, XBOX_AXES, XBOX_BUTTONS, XBOX_PAD_NAME, XBOX_PRODUCT, XBOX_VENDOR,
        XBOX_VERSION, encode_evdev_event_64, resolve_sysfs_event_node,
    };
    use crate::config::GamepadProfile;

    const UINPUT_PATH: &str = "/dev/uinput";
    const UINPUT_SYSFS_BASE: &str = "/sys/devices/virtual/input";
    const UINPUT_MAX_NAME_SIZE: usize = 80;
    const UINPUT_SYSNAME_LEN: usize = 64;
    const UINPUT_SETUP_SIZE: usize = 8 + UINPUT_MAX_NAME_SIZE + 4;
    const UINPUT_ABS_SETUP_SIZE: usize = 4 + 6 * 4;

    const IOC_WRITE: u64 = 1;
    const IOC_READ: u64 = 2;
    const IOC_TYPESHIFT: u64 = 8;
    const IOC_SIZESHIFT: u64 = 16;
    const IOC_DIRSHIFT: u64 = 30;

    const fn uinput_ioc(dir: u64, nr: u64, size: usize) -> c_ulong {
        ((dir << IOC_DIRSHIFT)
            | ((b'U' as u64) << IOC_TYPESHIFT)
            | nr
            | ((size as u64) << IOC_SIZESHIFT)) as c_ulong
    }

    const UI_DEV_CREATE: c_ulong = uinput_ioc(0, 1, 0);
    const UI_DEV_DESTROY: c_ulong = uinput_ioc(0, 2, 0);
    const UI_DEV_SETUP: c_ulong = uinput_ioc(IOC_WRITE, 3, UINPUT_SETUP_SIZE);
    const UI_ABS_SETUP: c_ulong = uinput_ioc(IOC_WRITE, 4, UINPUT_ABS_SETUP_SIZE);
    const UI_SET_EVBIT: c_ulong = uinput_ioc(IOC_WRITE, 100, 4);
    const UI_SET_KEYBIT: c_ulong = uinput_ioc(IOC_WRITE, 101, 4);
    const UI_SET_RELBIT: c_ulong = uinput_ioc(IOC_WRITE, 102, 4);
    const UI_SET_ABSBIT: c_ulong = uinput_ioc(IOC_WRITE, 103, 4);
    const UI_SET_PHYS: c_ulong = uinput_ioc(IOC_WRITE, 108, size_of::<usize>());
    const UI_GET_SYSNAME: c_ulong = uinput_ioc(IOC_READ, 44, UINPUT_SYSNAME_LEN);

    unsafe extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    fn ioctl_int(fd: c_int, req: c_ulong, val: c_int) -> io::Result<()> {
        // SAFETY: `fd` is an open `/dev/uinput` descriptor and `req` takes an integer arg.
        let rc = unsafe { ioctl(fd, req, val) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn ioctl_buf(fd: c_int, req: c_ulong, buf: &mut [u8]) -> io::Result<()> {
        // SAFETY: `fd` is an open `/dev/uinput` descriptor and `buf` matches `req`'s exact struct size.
        let rc = unsafe { ioctl(fd, req, buf.as_mut_ptr()) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn pack_uinput_setup(
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
        name: &str,
    ) -> [u8; UINPUT_SETUP_SIZE] {
        let mut out = [0u8; UINPUT_SETUP_SIZE];
        out[0..2].copy_from_slice(&bustype.to_ne_bytes());
        out[2..4].copy_from_slice(&vendor.to_ne_bytes());
        out[4..6].copy_from_slice(&product.to_ne_bytes());
        out[6..8].copy_from_slice(&version.to_ne_bytes());
        let bytes = name.as_bytes();
        let n = bytes.len().min(UINPUT_MAX_NAME_SIZE - 1);
        out[8..8 + n].copy_from_slice(&bytes[..n]);
        out
    }

    fn pack_uinput_abs_setup(code: u16, min: i32, max: i32, fuzz: i32, flat: i32) -> [u8; 28] {
        let mut out = [0u8; UINPUT_ABS_SETUP_SIZE];
        out[0..2].copy_from_slice(&code.to_ne_bytes());
        let fields = [0i32, min, max, fuzz, flat, 1i32];
        for (i, v) in fields.iter().enumerate() {
            let at = 4 + 4 * i;
            out[at..at + 4].copy_from_slice(&v.to_ne_bytes());
        }
        out
    }

    pub struct UInputDevice {
        file: File,
        sysname: String,
    }

    impl UInputDevice {
        pub fn create(profile: GamepadProfile, phys: &str) -> Result<Self, String> {
            let file = OpenOptions::new()
                .write(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as c_int)
                .open(UINPUT_PATH)
                .map_err(|e| format!("open {UINPUT_PATH}: {e}"))?;
            let fd = file.as_raw_fd();

            for ev in [EV_SYN, EV_KEY, EV_ABS] {
                ioctl_int(fd, UI_SET_EVBIT, c_int::from(ev))
                    .map_err(|e| format!("UI_SET_EVBIT({ev}): {e}"))?;
            }

            let (name, vendor, product, version) = match profile {
                GamepadProfile::Xbox360 => {
                    for code in XBOX_BUTTONS {
                        ioctl_int(fd, UI_SET_KEYBIT, c_int::from(code))
                            .map_err(|e| format!("UI_SET_KEYBIT({code:#x}): {e}"))?;
                    }
                    for code in XBOX_AXES {
                        ioctl_int(fd, UI_SET_ABSBIT, c_int::from(code))
                            .map_err(|e| format!("UI_SET_ABSBIT({code:#x}): {e}"))?;
                        let mut abs = if code == ABS_HAT0X || code == ABS_HAT0Y {
                            pack_uinput_abs_setup(code, ABS_HAT_MIN_VAL, ABS_HAT_MAX_VAL, 0, 0)
                        } else {
                            pack_uinput_abs_setup(code, ABS_MIN_VAL, ABS_MAX_VAL, 16, 128)
                        };
                        ioctl_buf(fd, UI_ABS_SETUP, &mut abs)
                            .map_err(|e| format!("UI_ABS_SETUP({code:#x}): {e}"))?;
                    }
                    (XBOX_PAD_NAME, XBOX_VENDOR, XBOX_PRODUCT, XBOX_VERSION)
                }
                GamepadProfile::WindowsJoystick => {
                    for offset in 0..WIN_JOY_BUTTON_COUNT {
                        let code = BTN_JOYSTICK + offset;
                        ioctl_int(fd, UI_SET_KEYBIT, c_int::from(code))
                            .map_err(|e| format!("UI_SET_KEYBIT({code:#x}): {e}"))?;
                    }
                    for code in WIN_JOY_AXES {
                        ioctl_int(fd, UI_SET_ABSBIT, c_int::from(code))
                            .map_err(|e| format!("UI_SET_ABSBIT({code:#x}): {e}"))?;
                        let mut abs =
                            pack_uinput_abs_setup(code, ABS_MIN_VAL, ABS_MAX_VAL, 16, 128);
                        ioctl_buf(fd, UI_ABS_SETUP, &mut abs)
                            .map_err(|e| format!("UI_ABS_SETUP({code:#x}): {e}"))?;
                    }
                    (
                        WIN_JOY_PAD_NAME,
                        WIN_JOY_VENDOR,
                        WIN_JOY_PRODUCT,
                        WIN_JOY_VERSION,
                    )
                }
            };

            let phys_c =
                CString::new(phys).map_err(|_| "invalid NUL byte in uinput phys".to_string())?;
            // SAFETY: `fd` is valid and `phys_c` is a NUL-terminated C string.
            let rc = unsafe { ioctl(fd, UI_SET_PHYS, phys_c.as_ptr()) };
            if rc < 0 {
                return Err(format!(
                    "UI_SET_PHYS({phys}): {}",
                    io::Error::last_os_error()
                ));
            }

            let mut setup = pack_uinput_setup(BUS_USB, vendor, product, version, name);
            ioctl_buf(fd, UI_DEV_SETUP, &mut setup).map_err(|e| format!("UI_DEV_SETUP: {e}"))?;
            ioctl_int(fd, UI_DEV_CREATE, 0).map_err(|e| format!("UI_DEV_CREATE: {e}"))?;

            let mut sys_buf = [0u8; UINPUT_SYSNAME_LEN];
            ioctl_buf(fd, UI_GET_SYSNAME, &mut sys_buf)
                .map_err(|e| format!("UI_GET_SYSNAME: {e}"))?;
            let end = sys_buf
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(sys_buf.len());
            let sysname = String::from_utf8_lossy(&sys_buf[..end]).into_owned();
            if sysname.is_empty() {
                return Err("UI_GET_SYSNAME returned empty sysname".to_string());
            }

            Ok(Self { file, sysname })
        }

        pub fn create_relative_mouse(phys: &str) -> Result<Self, String> {
            let file = OpenOptions::new()
                .write(true)
                .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as c_int)
                .open(UINPUT_PATH)
                .map_err(|e| format!("open {UINPUT_PATH}: {e}"))?;
            let fd = file.as_raw_fd();

            for ev in [EV_SYN, EV_KEY, EV_REL] {
                ioctl_int(fd, UI_SET_EVBIT, c_int::from(ev))
                    .map_err(|e| format!("UI_SET_EVBIT({ev}): {e}"))?;
            }
            for rel in [REL_X, REL_Y] {
                ioctl_int(fd, UI_SET_RELBIT, c_int::from(rel))
                    .map_err(|e| format!("UI_SET_RELBIT({rel}): {e}"))?;
            }
            // Advertising standard mouse buttons ensures Linux libinput and Windows
            // vioinput HidMouse.c classify this virtio-input node as a relative mouse.
            for btn in [BTN_LEFT, BTN_RIGHT, BTN_MIDDLE] {
                ioctl_int(fd, UI_SET_KEYBIT, c_int::from(btn))
                    .map_err(|e| format!("UI_SET_KEYBIT({btn:#x}): {e}"))?;
            }

            let phys_c =
                CString::new(phys).map_err(|_| "invalid NUL byte in uinput phys".to_string())?;
            // SAFETY: `fd` is valid and `phys_c` is a NUL-terminated C string.
            let rc = unsafe { ioctl(fd, UI_SET_PHYS, phys_c.as_ptr()) };
            if rc < 0 {
                return Err(format!(
                    "UI_SET_PHYS({phys}): {}",
                    io::Error::last_os_error()
                ));
            }

            let mut setup = pack_uinput_setup(
                BUS_USB,
                REL_MOUSE_VENDOR,
                REL_MOUSE_PRODUCT,
                REL_MOUSE_VERSION,
                REL_MOUSE_NAME,
            );
            ioctl_buf(fd, UI_DEV_SETUP, &mut setup).map_err(|e| format!("UI_DEV_SETUP: {e}"))?;
            ioctl_int(fd, UI_DEV_CREATE, 0).map_err(|e| format!("UI_DEV_CREATE: {e}"))?;

            let mut sys_buf = [0u8; UINPUT_SYSNAME_LEN];
            ioctl_buf(fd, UI_GET_SYSNAME, &mut sys_buf)
                .map_err(|e| format!("UI_GET_SYSNAME: {e}"))?;
            let end = sys_buf
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(sys_buf.len());
            let sysname = String::from_utf8_lossy(&sys_buf[..end]).into_owned();
            if sysname.is_empty() {
                return Err("UI_GET_SYSNAME returned empty sysname".to_string());
            }

            Ok(Self { file, sysname })
        }

        pub async fn wait_event_node(&self, timeout: Duration) -> Result<String, String> {
            let deadline = Instant::now() + timeout;
            let base = Path::new(UINPUT_SYSFS_BASE);
            loop {
                if let Some(node) = resolve_sysfs_event_node(base, &self.sysname) {
                    return Ok(node);
                }
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out waiting for event* under {UINPUT_SYSFS_BASE}/{}",
                        self.sysname
                    ));
                }
                sleep(Duration::from_millis(25)).await;
            }
        }

        pub fn emit(&self, ev_type: u16, code: u16, value: i32) -> io::Result<()> {
            let buf = encode_evdev_event_64(ev_type, code, value);
            (&self.file).write_all(&buf)
        }

        pub fn emit_raw(&self, buf: &[u8]) -> io::Result<()> {
            (&self.file).write_all(buf)
        }
    }

    impl Drop for UInputDevice {
        fn drop(&mut self) {
            let _ = ioctl_int(self.file.as_raw_fd(), UI_DEV_DESTROY, 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_paths_ids_and_buses_deterministically() {
        assert_eq!(
            evdev_socket_path("/tmp/selkies-runtime", 0),
            PathBuf::from("/tmp/selkies-runtime/selkies_event1000.sock")
        );
        assert_eq!(
            evdev_socket_path("/tmp/selkies-runtime", 3),
            PathBuf::from("/tmp/selkies-runtime/selkies_event1003.sock")
        );
        assert_eq!(gamepad_phys_path(42, 0), "usb-0000:00:14.0-42/input0");
        assert_eq!(rel_mouse_phys_path(42), "usb-0000:00:14.0-42/input0");
    }

    #[test]
    fn stealth_descriptors_contain_zero_selkies_or_1d6b_markers() {
        for name in [XBOX_PAD_NAME, WIN_JOY_PAD_NAME, REL_MOUSE_NAME] {
            let lower = name.to_ascii_lowercase();
            assert!(!lower.contains("selkies"), "leaked marker in {name}");
            assert!(!lower.contains("qemu"), "leaked marker in {name}");
        }
        for vid in [XBOX_VENDOR, WIN_JOY_VENDOR, REL_MOUSE_VENDOR] {
            assert_ne!(vid, 0x1d6b, "Linux Foundation 0x1D6B leaked");
        }
        for phys in [gamepad_phys_path(1234, 0), rel_mouse_phys_path(1234)] {
            let lower = phys.to_ascii_lowercase();
            assert!(!lower.contains("selkies"), "leaked marker in {phys}");
            assert!(!lower.contains("qemu"), "leaked marker in {phys}");
        }
        assert_eq!(gamepad_qmp_id(0), "sq-pad0");
        assert_eq!(gamepad_bus_for_slot("sq-rp0", 0), "sq-rp0");
        assert_eq!(gamepad_bus_for_slot("sq-rp0", 2), "sq-rp2");
        assert_eq!(gamepad_bus_for_slot("", 1), "");
    }

    #[test]
    fn resolves_rel_mouse_bus_and_handle_readiness() {
        let cfg_only_raw = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/tmp/qmp.sock".into()),
                "ENABLE_RAW_POINTER" => Some("1".into()),
                _ => None,
            },
            |_| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(rel_mouse_bus(&cfg_only_raw), "sq-rp0");

        let cfg_with_pad = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/tmp/qmp.sock".into()),
                "ENABLE_GAMEPAD" => Some("1".into()),
                "GAMEPAD_SLOTS" => Some("1".into()),
                "ENABLE_RAW_POINTER" => Some("1".into()),
                _ => None,
            },
            |_| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(rel_mouse_bus(&cfg_with_pad), "sq-rp1");

        let cfg_explicit = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/tmp/qmp.sock".into()),
                "ENABLE_GAMEPAD" => Some("1".into()),
                "QEMU_RAW_POINTER_BUS" => Some("pcie.0".into()),
                _ => None,
            },
            |_| Ok(vec![]),
        )
        .unwrap();
        assert_eq!(rel_mouse_bus(&cfg_explicit), "pcie.0");

        let (tx, mut rx) = mpsc::channel(4);
        let not_ready = RelativeMouseHandle::new_for_test(tx.clone(), false);
        assert!(!not_ready.send_delta(5, -3));
        assert!(rx.try_recv().is_err());

        let ready = RelativeMouseHandle::new_for_test(tx, true);
        assert!(ready.send_delta(5, -3));
        assert_eq!(rx.try_recv().unwrap(), (5, -3));
    }

    #[test]
    fn classifies_non_retryable_uinput_open_errors() {
        assert!(is_non_retryable_uinput_error(
            "open /dev/uinput: No such file or directory (os error 2)"
        ));
        assert!(is_non_retryable_uinput_error(
            "open /dev/uinput: Permission denied (os error 13)"
        ));
        assert!(is_non_retryable_uinput_error(
            "open /dev/uinput: Operation not permitted (os error 1)"
        ));
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Could not open '/dev/input/event5': Operation not permitted"
        ));
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Could not open '/dev/input/event5': Permission denied"
        ));
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Could not open '/dev/input/event5': No such file or directory"
        ));
        assert!(!is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Duplicate ID 'sq-relmouse'"
        ));
        assert!(!is_non_retryable_uinput_error(
            "timed out waiting for event* under /sys/devices/virtual/input/input9"
        ));
    }

    #[test]
    fn classifies_non_retryable_qemu_evdev_open_errors() {
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Could not open '/dev/input/event5': Operation not permitted"
        ));
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Could not open '/dev/input/event5': Permission denied"
        ));
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Could not open '/dev/input/event5': No such file or directory"
        ));
        assert!(is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): open /dev/input/event5: not found"
        ));
        assert!(!is_non_retryable_uinput_error(
            "qmp hotplug_virtio_input (sq-relmouse): Device or resource busy"
        ));
    }

    #[test]
    fn evdev_64bit_event_roundtrips() {
        let raw = encode_evdev_event_64(EV_KEY, BTN_A, 1);
        assert_eq!(parse_evdev_event_64(&raw), (EV_KEY, BTN_A, 1));
        let abs = encode_evdev_event_64(EV_ABS, ABS_X, -16384);
        assert_eq!(parse_evdev_event_64(&abs), (EV_ABS, ABS_X, -16384));
    }

    #[test]
    fn windows_joystick_profile_maps_all_xbox_buttons_and_dpad_into_btn_joystick_range() {
        let mut tr = GamepadTranslator::new(GamepadProfile::WindowsJoystick);

        // Every Xbox button MUST map strictly into BTN_JOYSTICK..BTN_GAMEPAD (0x120..0x12F).
        for (idx, &btn) in XBOX_BUTTONS.iter().enumerate() {
            let evs = tr.translate(EV_KEY, btn, 1);
            assert_eq!(evs, vec![(EV_KEY, BTN_JOYSTICK + idx as u16, 1)]);
            assert!(evs[0].1 >= BTN_JOYSTICK && evs[0].1 < BTN_A);
        }

        // D-pad ABS_HAT0Y: -1 (Up) -> +1 (Down releases Up & presses Down) -> 0 (releases Down).
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0Y, -1),
            vec![(EV_KEY, WIN_JOY_BTN_DPAD_UP, 1)]
        );
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0Y, 1),
            vec![
                (EV_KEY, WIN_JOY_BTN_DPAD_UP, 0),
                (EV_KEY, WIN_JOY_BTN_DPAD_DOWN, 1),
            ]
        );
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0Y, 0),
            vec![(EV_KEY, WIN_JOY_BTN_DPAD_DOWN, 0)]
        );

        // D-pad ABS_HAT0X: -1 (Left) -> 0 -> +1 (Right).
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0X, -1),
            vec![(EV_KEY, WIN_JOY_BTN_DPAD_LEFT, 1)]
        );
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0X, 0),
            vec![(EV_KEY, WIN_JOY_BTN_DPAD_LEFT, 0)]
        );
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0X, 1),
            vec![(EV_KEY, WIN_JOY_BTN_DPAD_RIGHT, 1)]
        );

        // All 6 analog axes pass through clamped to -32767..32767.
        assert_eq!(
            tr.translate(EV_ABS, ABS_RX, 40_000),
            vec![(EV_ABS, ABS_RX, ABS_MAX_VAL)]
        );
        assert_eq!(
            tr.translate(EV_SYN, SYN_REPORT, 0),
            vec![(EV_SYN, SYN_REPORT, 0)]
        );
    }

    #[test]
    fn xbox360_profile_preserves_native_linux_buttons_and_hat_axes() {
        let mut tr = GamepadTranslator::new(GamepadProfile::Xbox360);
        assert_eq!(tr.translate(EV_KEY, BTN_A, 1), vec![(EV_KEY, BTN_A, 1)]);
        assert_eq!(
            tr.translate(EV_ABS, ABS_HAT0X, -1),
            vec![(EV_ABS, ABS_HAT0X, -1)]
        );
        assert_eq!(
            tr.translate(EV_ABS, ABS_Z, -32767),
            vec![(EV_ABS, ABS_Z, -32767)]
        );
    }

    #[test]
    fn resolves_sysfs_event_node_from_virtual_input_dir() {
        let tmp = std::env::temp_dir().join(format!("sq-uinput-sysfs-{}", std::process::id()));
        let dev_dir = tmp.join("input42");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(dev_dir.join("event9")).unwrap();
        std::fs::create_dir_all(dev_dir.join("js2")).unwrap();

        assert_eq!(
            resolve_sysfs_event_node(&tmp, "input42"),
            Some("/dev/input/event9".to_string())
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn selkies_interposer_handshake_reads_1360b_config_writes_64bit_word_and_parses_events() {
        let (mut server, mut client) = UnixStream::pair().expect("unix stream pair");
        let srv = tokio::spawn(async move {
            // Send exact 1,360-byte js_config_t header (selkies mapper.rs:244).
            let mut hdr = vec![0u8; INTERPOSER_CONFIG_SIZE];
            hdr[..23].copy_from_slice(b"Microsoft X-Box 360 pad");
            server.write_all(&hdr).await.unwrap();

            // Expect 1-byte word size == 8 (64-bit struct input_event).
            let mut word_size = [0u8; 1];
            server.read_exact(&mut word_size).await.unwrap();
            assert_eq!(word_size[0], 8);

            // Emit BTN_A press + SYN_REPORT.
            server
                .write_all(&encode_evdev_event_64(EV_KEY, BTN_A, 1))
                .await
                .unwrap();
            server
                .write_all(&encode_evdev_event_64(EV_SYN, SYN_REPORT, 0))
                .await
                .unwrap();
        });

        let mut cfg_hdr = vec![0u8; INTERPOSER_CONFIG_SIZE];
        client.read_exact(&mut cfg_hdr).await.unwrap();
        client.write_all(&[8u8]).await.unwrap();

        let mut tr = GamepadTranslator::new(GamepadProfile::WindowsJoystick);
        let mut raw = [0u8; INPUT_EVENT_64_SIZE];
        client.read_exact(&mut raw).await.unwrap();
        let (t1, c1, v1) = parse_evdev_event_64(&raw);
        assert_eq!(tr.translate(t1, c1, v1), vec![(EV_KEY, BTN_JOYSTICK, 1)]);

        client.read_exact(&mut raw).await.unwrap();
        let (t2, c2, v2) = parse_evdev_event_64(&raw);
        assert_eq!(tr.translate(t2, c2, v2), vec![(EV_SYN, SYN_REPORT, 0)]);

        srv.await.unwrap();
    }

    #[test]
    fn rel_mouse_batch_coalesces_deltas_and_packs_atomic_evdev_buffer() {
        let (tx, mut rx) = mpsc::channel(16);
        tx.try_send((4, -3)).unwrap();
        tx.try_send((-1, 10)).unwrap();
        let (dx, dy) = drain_coalesced_rel_deltas((2, 1), &mut rx);
        assert_eq!((dx, dy), (5, 8));

        let (buf, len) = encode_rel_mouse_batch(dx, dy);
        assert_eq!(len, INPUT_EVENT_64_SIZE * 3);
        let e0: [u8; INPUT_EVENT_64_SIZE] = buf[0..24].try_into().unwrap();
        let e1: [u8; INPUT_EVENT_64_SIZE] = buf[24..48].try_into().unwrap();
        let e2: [u8; INPUT_EVENT_64_SIZE] = buf[48..72].try_into().unwrap();
        assert_eq!(parse_evdev_event_64(&e0), (EV_REL, REL_X, 5));
        assert_eq!(parse_evdev_event_64(&e1), (EV_REL, REL_Y, 8));
        assert_eq!(parse_evdev_event_64(&e2), (EV_SYN, SYN_REPORT, 0));

        let (_, len_x_only) = encode_rel_mouse_batch(-7, 0);
        assert_eq!(len_x_only, INPUT_EVENT_64_SIZE * 2);
        let (_, len_zero) = encode_rel_mouse_batch(0, 0);
        assert_eq!(len_zero, 0);
    }
}
