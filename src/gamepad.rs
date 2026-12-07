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
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::watch;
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
pub const EV_ABS: u16 = 0x03;
pub const SYN_REPORT: u16 = 0x00;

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

pub const WIN_JOY_VENDOR: u16 = 0x1d6b;
pub const WIN_JOY_PRODUCT: u16 = 0x0104;
pub const WIN_JOY_VERSION: u16 = 0x0100;
pub const WIN_JOY_PAD_NAME: &str = "Selkies Virtual Gamepad";

/// Returns Selkies' evdev interposer Unix socket path for zero-based `slot` (`0..4`).
pub fn evdev_socket_path(runtime_dir: &str, slot: u8) -> PathBuf {
    Path::new(runtime_dir).join(format!("selkies_event{}.sock", 1000 + u16::from(slot)))
}

/// Returns the per-VM unique `UI_SET_PHYS` string for `slot`, avoiding collisions
/// when multiple `selkies-qemu` containers share a Linux host kernel.
pub fn gamepad_phys_path(pid: u32, slot: u8) -> String {
    format!("selkies-qemu/{pid}/pad{slot}")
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
    // If a stale `sq-padN` remains from an earlier sidecar restart, unplug and retry once.
    if let Err(err) = qmp.hotplug_virtio_input(qmp_id, &evdev_path, bus).await {
        if err.to_ascii_lowercase().contains("duplicate") {
            let _ = qmp.unplug_device(qmp_id).await;
            sleep(Duration::from_millis(300)).await;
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
        BTN_JOYSTICK, BUS_USB, EV_ABS, EV_KEY, EV_SYN, WIN_JOY_AXES, WIN_JOY_BUTTON_COUNT,
        WIN_JOY_PAD_NAME, WIN_JOY_PRODUCT, WIN_JOY_VENDOR, WIN_JOY_VERSION, XBOX_AXES,
        XBOX_BUTTONS, XBOX_PAD_NAME, XBOX_PRODUCT, XBOX_VENDOR, XBOX_VERSION,
        encode_evdev_event_64, resolve_sysfs_event_node,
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
        assert_eq!(gamepad_phys_path(42, 0), "selkies-qemu/42/pad0");
        assert_eq!(gamepad_qmp_id(0), "sq-pad0");
        assert_eq!(gamepad_bus_for_slot("sq-rp0", 0), "sq-rp0");
        assert_eq!(gamepad_bus_for_slot("sq-rp0", 2), "sq-rp2");
        assert_eq!(gamepad_bus_for_slot("", 1), "");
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
}
