//! Runtime configuration for `selkies-qemu`.
//!
//! Preserves 100% environment-variable and validation parity with the Go
//! `internal/bridge/config.go` implementation while adding Wayland/X11 display
//! server, RDP certificate mode, QEMU audio mode, and hardware-cursor toggles.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tracing::Level;

/// Default generic Windows RDPDR printer queue name (`RDP_PRINTER_NAME`).
pub const DEFAULT_RDP_PRINTER_NAME: &str = "HP_LaserJet_Pro_M404n";
/// Default generic Windows RDPDR shared drive name (`RDP_DRIVE_NAME`).
pub const DEFAULT_RDP_DRIVE_NAME: &str = "Shared";
/// Default generic RDP client hostname (`RDP_CLIENT_HOSTNAME`, max 15 chars).
pub const DEFAULT_RDP_CLIENT_HOSTNAME: &str = "WORKSTATION";

/// Default multi-codec encoder menu passed to `selkies 2.3.0` (`SELKIES_ENCODER`),
/// selecting `h264enc` initially while unlocking all 6 software/hardware codecs in
/// the sidebar `VIDEO SETTINGS` dropdown (matching `bp-linux-webtop`).
pub const DEFAULT_SELKIES_ENCODER: &str = "h264enc,h265enc,vp8enc,vp9enc,av1enc,jpeg";

/// Normalizes a comma-separated `SELKIES_ENCODER` list, mapping legacy `x264enc`
/// entries to Selkies 2.3.0's canonical `h264enc` while preserving order and
/// multi-codec menus. Returns [`DEFAULT_SELKIES_ENCODER`] when empty.
pub fn normalize_selkies_encoder(raw: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for item in raw.split(',') {
        let tok = item.trim();
        if tok.is_empty() {
            continue;
        }
        let canon = if tok.eq_ignore_ascii_case("x264enc") {
            "h264enc"
        } else {
            tok
        };
        if !out.contains(&canon) {
            out.push(canon);
        }
    }
    if out.is_empty() {
        DEFAULT_SELKIES_ENCODER.to_string()
    } else {
        out.join(",")
    }
}

/// Default post-`screendump` BQL breathing gap in ms (mirrors
/// [`crate::qmp::DEFAULT_BQL_BREATHING_GAP`]).
pub const DEFAULT_REFRESH_BREATHING_GAP_MS: u64 = 60;
/// Minimum accepted `QEMU_REFRESH_BREATHING_GAP_MS`.
pub const MIN_REFRESH_BREATHING_GAP_MS: u64 = 4;
/// Maximum accepted `QEMU_REFRESH_BREATHING_GAP_MS`.
pub const MAX_REFRESH_BREATHING_GAP_MS: u64 = 250;

/// Default active `SQSH` poll cadence (`FASTFRAME_SHM_POLL_MS`).
pub const FASTFRAME_SHM_POLL_MS_DEFAULT: u64 = 1;
/// `FASTFRAME_SHM_POLL_MS` lower clamp.
pub const FASTFRAME_SHM_POLL_MS_MIN: u64 = 1;
/// `FASTFRAME_SHM_POLL_MS` upper clamp.
pub const FASTFRAME_SHM_POLL_MS_MAX: u64 = 100;
/// Minimum accepted `FASTFRAME_MAX_FRAME_BYTES` (1 MiB).
pub const FASTFRAME_MAX_FRAME_BYTES_MIN: usize = 1024 * 1024;
/// Maximum (and default) `FASTFRAME_MAX_FRAME_BYTES` (64 MiB).
pub const FASTFRAME_MAX_FRAME_BYTES_MAX: usize = crate::fastframe::MAX_FRAME_BYTES;

pub use crate::mobile_console::{DeviceFormFactor, UiLayout, UiMode};

/// Display/input backend mode (`BACKEND`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    DBus,
    Rdp,
    X11,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DBus => "dbus",
            Self::Rdp => "rdp",
            Self::X11 => "x11",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// QEMU hardware-cursor policy (`QEMU_HW_CURSOR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HwCursorMode {
    /// Capture guest cursors once QEMU supplies a non-empty sprite.
    #[default]
    Auto,
    /// Always enable the guest hardware-cursor plane.
    On,
    /// Keep the Wayland cursor hidden and lock browser CSS cursors off.
    Off,
}

impl HwCursorMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "1" | "true" | "yes" | "on" => Ok(Self::On),
            "0" | "false" | "no" | "off" => Ok(Self::Off),
            other => Err(format!("QEMU_HW_CURSOR {other:?} must be auto, on, or off")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

impl fmt::Display for HwCursorMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// FreeRDP 3.x graphics pipeline mode (`RDP_GFX_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdpGfxMode {
    Rfx,
    Avc444,
    Avc420,
    Progressive,
}

impl RdpGfxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rfx => "rfx",
            Self::Avc444 => "avc444",
            Self::Avc420 => "avc420",
            Self::Progressive => "progressive",
        }
    }
}

impl fmt::Display for RdpGfxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Display server used by the FreeRDP backend (`RDP_DISPLAY_SERVER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdpDisplayServer {
    /// `xfreerdp3` on XLibre `Xvfb` (`SELKIES-FRAMEBUFFER`, default).
    X11,
    /// `wlfreerdp3` directly into `selkies --wayland` Smithay compositor.
    Wayland,
}

impl RdpDisplayServer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::Wayland => "wayland",
        }
    }
}

/// FreeRDP TLS certificate verification policy (`RDP_CERT_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdpCertMode {
    /// Trust-on-first-use (`/cert:tofu`, default).
    Tofu,
    /// Accept any certificate (`/cert:ignore`, useful across Windows OOBE renames).
    Ignore,
}

impl RdpCertMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tofu => "tofu",
            Self::Ignore => "ignore",
        }
    }
}

/// QMP `screendump /dev/null` refresh pump mode (`QEMU_REFRESH_PUMP`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshPumpMode {
    /// Suppress `screendump` automatically while native guest display pushes
    /// (e.g. `virtio-gpu` `RESOURCE_FLUSH` or patched `-display dbus,refresh-rate`)
    /// arrive faster than stock QEMU's 30 ms poll interval; keep audio-safe
    /// pumping for polling-only devices like `vmware_vga` (default).
    Auto,
    /// Always run the audio-safe `screendump` pump when a viewer is connected.
    On,
    /// Disable the QMP `screendump` pump completely (0% BQL overhead).
    Off,
}

impl RefreshPumpMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// Guest audio ingestion mode for `BACKEND=dbus` (`QEMU_AUDIO_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QemuAudioMode {
    /// Auto-detect: use `org.qemu.Display1.Audio` if exported by QEMU, otherwise
    /// fall back to `AUDIO_SOCKET` (`/run/shm/audio.sock`).
    Auto,
    /// Only read raw 48 kHz s16le stereo PCM from `AUDIO_SOCKET`.
    Socket,
    /// Only register `org.qemu.Display1.Audio` (`-audiodev dbus`).
    Dbus,
}

impl QemuAudioMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Socket => "socket",
            Self::Dbus => "dbus",
        }
    }
}

/// Display server used by the QEMU D-Bus backend (`DBUS_DISPLAY_SERVER`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbusDisplayServer {
    /// Embedded `selkies --wayland` Smithay compositor (zero-copy `ScanoutMap` -> `wl_shm`, default).
    Wayland,
    /// Legacy XLibre `Xvfb` fallback.
    X11,
}

impl DbusDisplayServer {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Wayland => "wayland",
            Self::X11 => "x11",
        }
    }
}

/// Structured log verbosity (`LOG_LEVEL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    pub fn tracing_level(self) -> Level {
        match self {
            Self::Debug => Level::DEBUG,
            Self::Info => Level::INFO,
            Self::Warn => Level::WARN,
            Self::Error => Level::ERROR,
        }
    }
}

/// Selkies streaming transport mode (`SELKIES_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelkiesMode {
    WebSockets,
    WebRtc,
}

impl SelkiesMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WebSockets => "websockets",
            Self::WebRtc => "webrtc",
        }
    }
}

/// Browser <-> guest file transfer direction (`ENABLE_FILE_TRANSFERS` / `SELKIES_FILE_TRANSFERS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTransferMode {
    None,
    Upload,
    Download,
    Both,
}

/// Authentication policy for `:8080` `/sq/*` UI tools endpoints (`UI_TOOLS_AUTH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiToolsAuthMode {
    /// Require `AUTOMATION_TOKEN` Bearer auth (in addition to outer Basic auth
    /// when configured) on privileged `/sq/*` endpoints (default).
    #[default]
    Bearer,
    /// Accept read-write Basic auth (`SELKIES_AUTH_USER` + `SELKIES_AUTH_PASSWORD`)
    /// at the outer `:8080` proxy gate for `/sq/meta`, `/sq/files/*`,
    /// `/sq/checkpoints*`, `/sq/vm/cad`, and `/sq/serial/ws` without requiring
    /// `AUTOMATION_TOKEN` in the browser. View-only Basic auth is always rejected
    /// with `403 Forbidden`, and `:9090` remains strictly `AUTOMATION_TOKEN`-only.
    Basic,
}

impl UiToolsAuthMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "bearer" => Ok(Self::Bearer),
            "basic" => Ok(Self::Basic),
            other => Err(format!("UI_TOOLS_AUTH {other:?} must be bearer or basic")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bearer => "bearer",
            Self::Basic => "basic",
        }
    }
}

impl fmt::Display for UiToolsAuthMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FileTransferMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Upload => "upload",
            Self::Download => "download",
            Self::Both => "upload,download",
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::None
    }

    pub fn allows_upload(self) -> bool {
        matches!(self, Self::Upload | Self::Both)
    }
}

/// Virtual gamepad hardware profile exposed over QEMU `virtio-input-host-pci`
/// (`GAMEPAD_PROFILE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadProfile {
    /// Standard Linux Xbox 360 evdev layout (`BTN_A..BTN_THUMBR` `0x130..0x13E` +
    /// 8 `EV_ABS` axes including `ABS_HAT0X/Y`, `VID=0x045e PID=0x028e`).
    Xbox360,
    /// Windows `virtio-win` `vioinput` (`HidJoystick.c:153`) compatible joystick
    /// layout remapping `BTN_A..BTN_THUMBR` -> `BTN_JOYSTICK+0..10` (`0x120..0x12A`)
    /// and D-pad `ABS_HAT0X/Y` -> `BTN_JOYSTICK+11..14` (`0x12B..0x12E`) + 6 analog
    /// axes (`ABS_X/Y/Z/RX/RY/RZ`), enumerated natively as a Windows HID Game Controller.
    WindowsJoystick,
}

impl GamepadProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Xbox360 => "xbox360",
            Self::WindowsJoystick => "windows-joystick",
        }
    }
}

impl fmt::Display for GamepadProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Virtual USB device personality exposed by the opt-in host-side `usbredir`
/// engine (`USBREDIR_DEVICE`, see [`crate::usbredir`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum UsbRedirDevice {
    /// Sony DualShock 4 v2 USB HID gamepad (`054C:09CC`).
    #[default]
    Gamepad,
    /// 5-button 16-bit relative HID mouse with vertical + horizontal wheel
    /// (`413C:301A`).
    Mouse,
    /// UVC 1.1 MJPEG webcam (`04F2:B604`, `640x480` / `1280x720` @ 30 fps).
    Webcam,
    /// High-speed composite device (`04F2:B605`): relative mouse + DS4-layout
    /// generic HID gamepad + UVC webcam on a single `usb-redir` chardev.
    All,
    /// Boot-compatible USB HID keyboard (`413C:2113`).
    Keyboard,
    /// Absolute five-button USB HID tablet (`413C:2114`).
    Tablet,
    /// High-speed 1000 Hz keyboard + absolute tablet + relative mouse
    /// (`413C:2113`) on a single `usb-redir` chardev.
    HidComposite,
}

/// Optional USB device identity overrides (VID/PID and USB string descriptors).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbIdentityOverride {
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
}

impl UsbIdentityOverride {
    /// Returns a merged override where `higher`'s `Some` fields take precedence.
    pub fn overlay(&self, higher: &Self) -> Self {
        Self {
            vendor_id: higher.vendor_id.or(self.vendor_id),
            product_id: higher.product_id.or(self.product_id),
            manufacturer: higher
                .manufacturer
                .clone()
                .or_else(|| self.manufacturer.clone()),
            product: higher.product.clone().or_else(|| self.product.clone()),
            serial: higher.serial.clone().or_else(|| self.serial.clone()),
        }
    }
}

/// Resolved USB identity override layers (precedence: `env_override` >
/// `per_device[kind]` > `file_default` > generic model default).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbProfileOverrides {
    pub file_default: UsbIdentityOverride,
    pub per_device: HashMap<UsbRedirDevice, UsbIdentityOverride>,
    pub env_override: UsbIdentityOverride,
}

impl UsbProfileOverrides {
    /// Resolves the effective identity override for `device`.
    pub fn resolve(&self, device: UsbRedirDevice) -> UsbIdentityOverride {
        let base = match self.per_device.get(&device) {
            Some(dev) => self.file_default.overlay(dev),
            None => self.file_default.clone(),
        };
        base.overlay(&self.env_override)
    }
}

impl UsbRedirDevice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gamepad => "gamepad",
            Self::Mouse => "mouse",
            Self::Webcam => "webcam",
            Self::All => "all",
            Self::Keyboard => "keyboard",
            Self::Tablet => "tablet",
            Self::HidComposite => "hid-composite",
        }
    }

    /// Parses a case-insensitive `USBREDIR_DEVICE` value (empty = `gamepad`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "gamepad" | "ds4" => Ok(Self::Gamepad),
            "mouse" => Ok(Self::Mouse),
            "webcam" | "uvc" => Ok(Self::Webcam),
            "all" | "composite" => Ok(Self::All),
            "keyboard" => Ok(Self::Keyboard),
            "tablet" => Ok(Self::Tablet),
            "hid" | "hid-composite" => Ok(Self::HidComposite),
            other => Err(format!(
                "USBREDIR_DEVICE {other:?} must be gamepad, mouse, webcam, all, keyboard, tablet or hid-composite"
            )),
        }
    }

    /// Reports whether this personality includes the relative HID mouse.
    pub fn has_mouse(self) -> bool {
        matches!(self, Self::Mouse | Self::All | Self::HidComposite)
    }

    /// Reports whether this personality uses the legacy relative-mouse handle.
    pub fn has_legacy_mouse(self) -> bool {
        matches!(self, Self::Mouse | Self::All)
    }

    /// Reports whether this personality includes the boot keyboard.
    pub fn has_keyboard(self) -> bool {
        matches!(self, Self::Keyboard | Self::HidComposite)
    }

    /// Reports whether this personality includes the absolute tablet.
    pub fn has_tablet(self) -> bool {
        matches!(self, Self::Tablet | Self::HidComposite)
    }

    /// Reports whether this personality uses the composite input handle.
    pub fn has_hid_input(self) -> bool {
        self.has_keyboard() || self.has_tablet()
    }

    /// Reports whether this personality includes the DS4 gamepad.
    pub fn has_gamepad(self) -> bool {
        matches!(self, Self::Gamepad | Self::All)
    }

    /// Reports whether this personality includes the UVC webcam.
    pub fn has_webcam(self) -> bool {
        matches!(self, Self::Webcam | Self::All)
    }
}

impl fmt::Display for UsbRedirDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validated runtime configuration for `selkies-qemu`.
///
/// `Debug` intentionally redacts `rdp_password`, `selkies_auth_password`,
/// `viewonly_password`, and `automation_token`.
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    pub backend: Backend,

    // QEMU D-Bus backend settings.
    pub qmp_socket: String,
    pub audio_socket: String,
    pub heal_xhci_tablet: bool,
    pub dbus_shared_map: bool,
    pub dbus_dmabuf: bool,
    pub dbus_keyring_dir: String,
    pub pump_file: String,
    pub refresh_pump_mode: RefreshPumpMode,
    /// Minimum BQL breathing gap (ms) after each QMP `screendump`
    /// (`QEMU_REFRESH_BREATHING_GAP_MS`, `4..=250`, default `60`).
    pub refresh_breathing_gap_ms: u64,
    /// Enable adaptive BQL breathing gap scaling (`60 -> 16 ms` under low BQL
    /// contention with instant backoff on slow dumps). Set
    /// `QEMU_REFRESH_BREATHING_ADAPTIVE=0` to revert to fixed breathing gap.
    pub refresh_breathing_adaptive: bool,
    pub qemu_audio_mode: QemuAudioMode,
    pub qemu_audio_latency_msec: u32,
    pub qemu_audio_process_time_msec: u32,
    pub dbus_display_server: DbusDisplayServer,
    pub hw_cursor: HwCursorMode,
    pub qemu_input_pacing: crate::dbus::display::InputPacing,
    pub qemu_dbus_resize: bool,
    pub qemu_dbus_clipboard: bool,

    // FreeRDP backend settings.
    pub rdp_host: String,
    pub rdp_port: u16,
    pub rdp_user: String,
    pub rdp_password: String,
    pub rdp_password_file: String,
    pub rdp_gfx_mode: RdpGfxMode,
    pub rdp_display_server: RdpDisplayServer,
    pub rdp_cert_mode: RdpCertMode,
    /// Generic Windows RDPDR printer queue name (`RDP_PRINTER_NAME`).
    pub rdp_printer_name: String,
    /// Generic Windows RDPDR shared drive name (`RDP_DRIVE_NAME`).
    pub rdp_drive_name: String,
    /// Generic RDP client hostname (`RDP_CLIENT_HOSTNAME`, max 15 chars).
    pub rdp_client_hostname: String,
    /// Allow dynamic browser-driven resolution changes on `BACKEND=rdp`
    /// (`RDP_RESIZE`, default `true`; set `0`/`false` to lock fixed resolution).
    pub rdp_resize: bool,

    // Virtual display & Wayland settings.
    pub display_num: String,
    pub display_width: u32,
    pub display_height: u32,
    pub fps: u32,
    pub wayland_runtime_dir: String,
    pub wayland_socket: String,

    // Selkies 2.3.0 server, transport & sharing settings.
    pub selkies_port: u16,
    pub selkies_bind_host: String,
    pub selkies_auth_user: String,
    pub selkies_auth_password: String,
    pub selkies_encoder: String,
    pub selkies_bitrate: String,
    pub selkies_mode: SelkiesMode,
    pub enable_dual_mode: bool,
    pub enable_shared: bool,
    pub enable_collab: bool,
    pub viewonly_password: String,
    pub viewonly_password_file: String,

    // Opt-in feature toggles (all default to safe locked-down values).
    pub file_transfers: FileTransferMode,
    pub file_transfer_dir: String,
    /// Optional explicit allowlist of host directories permitted for QMP
    /// removable media insertion (`MEDIA_DIR`, single path or `:`-separated).
    pub media_dirs: Vec<PathBuf>,
    pub vdagent_file_xfer_dir: Option<String>,
    pub enable_microphone: bool,
    pub enable_webcam: bool,
    pub enable_printing: bool,
    pub enable_multitouch: bool,
    /// Route pointer events (`wl_pointer` / `/api/v1/mouse/*`) to QEMU
    /// `org.qemu.Display1.MultiTouch` slot 0 for cursor-free mobile touch
    /// (`POINTER_TO_TOUCH=1`, or auto-enabled when `ENABLE_MULTITOUCH=1` and
    /// no absolute mouse/tablet device is attached).
    pub pointer_to_touch: bool,
    pub enable_gamepad: bool,
    pub gamepad_profile: GamepadProfile,
    pub gamepad_pci_bus: String,
    pub gamepad_slots: u8,
    pub enable_second_screen: bool,
    pub enable_raw_pointer: bool,
    pub raw_pointer_pci_bus: String,

    // Opt-in host-side `usbredir` virtual USB devices (empty socket = disabled).
    /// QEMU `usb-redir` chardev Unix socket(s) (`USBREDIR_SOCKET`). Either a
    /// single path (device from `USBREDIR_DEVICE`) or comma-separated
    /// `kind=path` specs, e.g. `gamepad=/run/a.sock,mouse=/run/b.sock`.
    pub usbredir_socket: String,
    /// Default device personality for `USBREDIR_SOCKET` (`USBREDIR_DEVICE`).
    pub usbredir_device: UsbRedirDevice,
    /// Dedicated single-chardev 1000 Hz composite HID input socket.
    pub usbredir_input_socket: Option<PathBuf>,
    /// Raw MJPEG Unix socket, FIFO, or file feeding the virtual UVC webcam.
    /// Empty disables the feeder unless `ENABLE_WEBCAM=1` selects Selkies'
    /// default `selkies_webcam0.sock` discovery path.
    pub usbredir_webcam_source: String,
    /// Optional Unix-stream sink for newline-delimited DS4 rumble/lightbar JSON.
    pub usbredir_rumble_socket: String,
    /// Optional JSON profile path for USB identity overrides (`USBREDIR_PROFILE_FILE`).
    pub usbredir_profile_file: String,
    /// Resolved USB identity overrides from `USBREDIR_PROFILE_FILE` + `USBREDIR_*` env vars.
    pub usbredir_profile: UsbProfileOverrides,

    // Opt-in `FastFrame` guest-agent fast path (both empty = disabled).
    /// `SQFF` TCP listen address (`FASTFRAME_LISTEN`), e.g. `0.0.0.0:9001`.
    pub fastframe_listen: String,
    /// `SQSH` `ivshmem-plain` backing file (`FASTFRAME_SHM_PATH`), e.g.
    /// `/dev/shm/looking-glass`.
    pub fastframe_shm_path: String,
    /// Base `SQSH` poll cadence in ms (`FASTFRAME_SHM_POLL_MS`, `1..=100`).
    /// The default uses 250 us hot / 1 ms warm / 6 ms idle adaptive tiers;
    /// values above 1 ms use the explicit cadence and a 4x idle cadence.
    pub fastframe_shm_poll_ms: u64,
    /// Per-message `SQFF` frame payload cap (`FASTFRAME_MAX_FRAME_BYTES`).
    pub fastframe_max_frame_bytes: usize,

    /// Jailed file transfer max single-file bytes (`FILE_TRANSFER_MAX_BYTES`; `0` = unlimited).
    pub file_transfer_max_bytes: u64,
    /// Resumable chunked upload chunk size (`FILE_TRANSFER_CHUNK_BYTES`, default 16 MiB).
    pub file_transfer_chunk_bytes: usize,
    /// Maximum concurrent streaming file transfers (`FILE_TRANSFER_MAX_CONCURRENT`, default 4).
    pub file_transfer_max_concurrent: usize,
    /// Minimum free bytes preserved on `FILE_TRANSFER_DIR` filesystem before returning `507`
    /// (`FILE_TRANSFER_MIN_FREE_BYTES`, default 1 GiB).
    pub file_transfer_min_free_bytes: u64,

    // Opt-in Tier 1 QEMU VM Checkpoints / Time Machine (default disabled; fail-closed).
    /// Explicitly enables QMP `snapshot-save`/`snapshot-load`/`snapshot-delete` checkpoints
    /// (`CHECKPOINTS_ENABLED`, default `false`; requires non-empty `AUTOMATION_TOKEN`).
    pub checkpoints_enabled: bool,
    /// Durable checkpoint manifest directory (`CHECKPOINT_STATE_DIR`, default
    /// `<wayland_runtime_dir>/checkpoints`).
    pub checkpoint_state_dir: PathBuf,
    /// Maximum unpinned checkpoints retained before auto-pruning (`CHECKPOINT_MAX_UNPINNED`).
    pub checkpoint_max_unpinned: usize,
    /// Maximum pinned checkpoints allowed (`CHECKPOINT_MAX_PINNED`).
    pub checkpoint_max_pinned: usize,
    /// Minimum free bytes required on checkpoint storage (`CHECKPOINT_MIN_FREE_BYTES`, default 2 GiB).
    pub checkpoint_min_free_bytes: u64,
    /// Auto-prune oldest unpinned checkpoint after successful save (`CHECKPOINT_AUTO_PRUNE`).
    pub checkpoint_auto_prune: bool,
    /// Optional QEMU Guest Agent Unix socket for post-restore guest clock sync
    /// (`QGA_SOCKET`, default `None`).
    pub qga_socket: Option<PathBuf>,
    /// Optional explicit guest OS hint (`GUEST_OS=windows|macos|linux|auto`,
    /// default `None` for automatic QMP/backend detection).
    pub guest_os: Option<String>,
    /// Optional viewer-gated idle keepalive interval in seconds
    /// (`IDLE_KEEPALIVE_SECS`, `0` = disabled; non-zero clamped to `30..=3600`).
    /// Only fires while at least one viewer is connected.
    pub idle_keepalive_secs: u64,

    /// Transparent `:8080` UI proxy injecting the unified Shell Drawer +
    /// inline Files UI (`/sq/*`, default `true`).
    pub enable_ui_tools: bool,
    /// Authentication mode for `:8080` `/sq/*` UI tools endpoints
    /// (`UI_TOOLS_AUTH=bearer|basic`, default `bearer`).
    pub ui_tools_auth: UiToolsAuthMode,
    /// Optional loopback port for supervised `selkies` when `enable_ui_tools`
    /// is enabled (`SELKIES_INTERNAL_PORT`, default `selkies_port + 1`).
    pub selkies_internal_port: Option<u16>,
    /// Opt-in zero-guest-agent automation API (both empty = disabled).
    /// Unix HTTP socket protected by mode `0600` (`AUTOMATION_SOCKET`).
    pub automation_socket: Option<PathBuf>,
    /// TCP HTTP listen address (`AUTOMATION_LISTEN`, loopback-only by default).
    pub automation_listen: Option<String>,
    /// Bearer token required by TCP automation requests (`AUTOMATION_TOKEN`).
    pub automation_token: Option<String>,
    /// Explicitly permits a non-loopback automation TCP bind.
    pub automation_allow_remote: bool,
    /// Explicitly opts into the native QEMU D-Bus serial console & zero-install
    /// shell plane (`/v1/serial/*`, default `false`; fail-closed without
    /// non-empty `AUTOMATION_TOKEN`).
    pub automation_enable_serial: bool,
    /// Optional directory containing pinned OCR model weights + `SHA256SUMS`
    /// (`AUTOMATION_OCR_MODEL_DIR`, lazy-loaded only when `--features automation-ocr` is built).
    pub automation_ocr_model_dir: Option<PathBuf>,
    /// Default input execution style for `/api/v1/input/*` and `/api/v1/plan`
    /// (`AUTOMATION_INPUT_STYLE=deterministic|human`, default `deterministic`).
    pub automation_input_style: crate::human_input::InputStyle,

    /// Built-in vs external Selkies UI runtime mode (`UI_MODE`).
    pub ui_mode: UiMode,
    /// Console layout preset (`UI_LAYOUT`).
    pub ui_layout: UiLayout,
    /// Generic mobile bezel form factor (`DEVICE_FORM_FACTOR`).
    pub device_form_factor: DeviceFormFactor,

    // Logging.
    pub log_level: LogLevel,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("backend", &self.backend)
            .field("qmp_socket", &self.qmp_socket)
            .field("audio_socket", &self.audio_socket)
            .field("heal_xhci_tablet", &self.heal_xhci_tablet)
            .field("dbus_shared_map", &self.dbus_shared_map)
            .field("dbus_dmabuf", &self.dbus_dmabuf)
            .field("dbus_keyring_dir", &self.dbus_keyring_dir)
            .field("pump_file", &self.pump_file)
            .field("refresh_pump_mode", &self.refresh_pump_mode)
            .field("refresh_breathing_gap_ms", &self.refresh_breathing_gap_ms)
            .field(
                "refresh_breathing_adaptive",
                &self.refresh_breathing_adaptive,
            )
            .field("qemu_audio_mode", &self.qemu_audio_mode)
            .field("qemu_audio_latency_msec", &self.qemu_audio_latency_msec)
            .field(
                "qemu_audio_process_time_msec",
                &self.qemu_audio_process_time_msec,
            )
            .field("dbus_display_server", &self.dbus_display_server)
            .field("hw_cursor", &self.hw_cursor)
            .field("qemu_input_pacing", &self.qemu_input_pacing)
            .field("qemu_dbus_resize", &self.qemu_dbus_resize)
            .field("qemu_dbus_clipboard", &self.qemu_dbus_clipboard)
            .field("rdp_host", &self.rdp_host)
            .field("rdp_port", &self.rdp_port)
            .field("rdp_user", &self.rdp_user)
            .field(
                "rdp_password",
                &if self.rdp_password.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("rdp_password_file", &self.rdp_password_file)
            .field("rdp_gfx_mode", &self.rdp_gfx_mode)
            .field("rdp_display_server", &self.rdp_display_server)
            .field("rdp_cert_mode", &self.rdp_cert_mode)
            .field("rdp_printer_name", &self.rdp_printer_name)
            .field("rdp_drive_name", &self.rdp_drive_name)
            .field("rdp_client_hostname", &self.rdp_client_hostname)
            .field("rdp_resize", &self.rdp_resize)
            .field("display_num", &self.display_num)
            .field("display_width", &self.display_width)
            .field("display_height", &self.display_height)
            .field("fps", &self.fps)
            .field("wayland_runtime_dir", &self.wayland_runtime_dir)
            .field("wayland_socket", &self.wayland_socket)
            .field("selkies_port", &self.selkies_port)
            .field("selkies_bind_host", &self.selkies_bind_host)
            .field("selkies_auth_user", &self.selkies_auth_user)
            .field(
                "selkies_auth_password",
                &if self.selkies_auth_password.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("selkies_encoder", &self.selkies_encoder)
            .field("selkies_bitrate", &self.selkies_bitrate)
            .field("selkies_mode", &self.selkies_mode)
            .field("enable_dual_mode", &self.enable_dual_mode)
            .field("enable_shared", &self.enable_shared)
            .field("enable_collab", &self.enable_collab)
            .field(
                "viewonly_password",
                &if self.viewonly_password.is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("viewonly_password_file", &self.viewonly_password_file)
            .field("file_transfers", &self.file_transfers)
            .field("file_transfer_dir", &self.file_transfer_dir)
            .field("media_dirs", &self.media_dirs)
            .field("vdagent_file_xfer_dir", &self.vdagent_file_xfer_dir)
            .field("enable_microphone", &self.enable_microphone)
            .field("enable_webcam", &self.enable_webcam)
            .field("enable_printing", &self.enable_printing)
            .field("enable_multitouch", &self.enable_multitouch)
            .field("pointer_to_touch", &self.pointer_to_touch)
            .field("enable_gamepad", &self.enable_gamepad)
            .field("gamepad_profile", &self.gamepad_profile)
            .field("gamepad_pci_bus", &self.gamepad_pci_bus)
            .field("gamepad_slots", &self.gamepad_slots)
            .field("enable_second_screen", &self.enable_second_screen)
            .field("enable_raw_pointer", &self.enable_raw_pointer)
            .field("raw_pointer_pci_bus", &self.raw_pointer_pci_bus)
            .field("usbredir_socket", &self.usbredir_socket)
            .field("usbredir_device", &self.usbredir_device)
            .field("usbredir_input_socket", &self.usbredir_input_socket)
            .field("usbredir_webcam_source", &self.usbredir_webcam_source)
            .field("usbredir_rumble_socket", &self.usbredir_rumble_socket)
            .field("usbredir_profile_file", &self.usbredir_profile_file)
            .field("usbredir_profile", &self.usbredir_profile)
            .field("fastframe_listen", &self.fastframe_listen)
            .field("fastframe_shm_path", &self.fastframe_shm_path)
            .field("fastframe_shm_poll_ms", &self.fastframe_shm_poll_ms)
            .field("fastframe_max_frame_bytes", &self.fastframe_max_frame_bytes)
            .field("file_transfer_max_bytes", &self.file_transfer_max_bytes)
            .field("file_transfer_chunk_bytes", &self.file_transfer_chunk_bytes)
            .field(
                "file_transfer_max_concurrent",
                &self.file_transfer_max_concurrent,
            )
            .field(
                "file_transfer_min_free_bytes",
                &self.file_transfer_min_free_bytes,
            )
            .field("checkpoints_enabled", &self.checkpoints_enabled)
            .field("checkpoint_state_dir", &self.checkpoint_state_dir)
            .field("checkpoint_max_unpinned", &self.checkpoint_max_unpinned)
            .field("checkpoint_max_pinned", &self.checkpoint_max_pinned)
            .field("checkpoint_min_free_bytes", &self.checkpoint_min_free_bytes)
            .field("checkpoint_auto_prune", &self.checkpoint_auto_prune)
            .field("qga_socket", &self.qga_socket)
            .field("guest_os", &self.guest_os)
            .field("idle_keepalive_secs", &self.idle_keepalive_secs)
            .field("enable_ui_tools", &self.enable_ui_tools)
            .field("ui_tools_auth", &self.ui_tools_auth)
            .field("selkies_internal_port", &self.selkies_internal_port)
            .field("automation_socket", &self.automation_socket)
            .field("automation_listen", &self.automation_listen)
            .field(
                "automation_token",
                &self.automation_token.as_ref().map(|_| "<redacted>"),
            )
            .field("automation_allow_remote", &self.automation_allow_remote)
            .field("automation_enable_serial", &self.automation_enable_serial)
            .field("automation_ocr_model_dir", &self.automation_ocr_model_dir)
            .field("automation_input_style", &self.automation_input_style)
            .field("ui_mode", &self.ui_mode)
            .field("ui_layout", &self.ui_layout)
            .field("device_form_factor", &self.device_form_factor)
            .field("log_level", &self.log_level)
            .finish()
    }
}

impl Config {
    /// Returns the display geometry formatted as `"<width>x<height>"`.
    pub fn size(&self) -> String {
        format!("{}x{}", self.display_width, self.display_height)
    }

    /// True when QEMU cursor sprites may be attached to the Wayland cursor plane.
    pub fn enable_hw_cursor(&self) -> bool {
        self.hw_cursor != HwCursorMode::Off
    }

    pub fn pulse_audio_tuning(&self) -> crate::dbus::audio::PulseAudioTuning {
        crate::dbus::audio::PulseAudioTuning {
            latency_msec: self.qemu_audio_latency_msec,
            process_time_msec: self.qemu_audio_process_time_msec,
        }
    }

    /// Reports whether Basic authentication is configured for Selkies.
    pub fn auth_enabled(&self) -> bool {
        !self.selkies_auth_user.is_empty() && !self.selkies_auth_password.is_empty()
    }

    /// Reports whether Selkies should run in embedded Smithay Wayland mode
    /// (zero `Xvfb`) for the current backend configuration.
    pub fn uses_wayland(&self) -> bool {
        match self.backend {
            Backend::DBus => self.dbus_display_server == DbusDisplayServer::Wayland,
            Backend::Rdp => self.rdp_display_server == RdpDisplayServer::Wayland,
            Backend::X11 => false,
        }
    }

    /// Parses configuration from `getenv` using `std::fs::read` for secret files.
    pub fn load<F>(getenv: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::load_with_reader(getenv, |p| fs::read(Path::new(p)))
    }

    /// Parses configuration from `getenv` with an injectable file reader for tests.
    pub fn load_with_reader<F, R>(getenv: F, read_file: R) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
        R: Fn(&str) -> std::io::Result<Vec<u8>>,
    {
        let get = |k: &str| getenv(k).unwrap_or_default();

        let backend_raw = env_or(&get, "BACKEND", "dbus").trim().to_ascii_lowercase();
        let backend = match backend_raw.as_str() {
            "dbus" => Backend::DBus,
            "rdp" => Backend::Rdp,
            "x11" => Backend::X11,
            other => {
                return Err(format!(
                    "BACKEND {other:?} must be \"dbus\", \"rdp\", or \"x11\""
                ));
            }
        };

        let rdp_gfx_raw = env_or(&get, "RDP_GFX_MODE", "rfx")
            .trim()
            .to_ascii_lowercase();
        let rdp_gfx_mode = match rdp_gfx_raw.as_str() {
            "" | "rfx" => RdpGfxMode::Rfx,
            "avc444" => RdpGfxMode::Avc444,
            "avc420" => RdpGfxMode::Avc420,
            "progressive" => RdpGfxMode::Progressive,
            other => {
                return Err(format!(
                    "RDP_GFX_MODE {other:?} must be rfx, avc444, avc420, or progressive"
                ));
            }
        };

        let rdp_ds_raw = env_or(&get, "RDP_DISPLAY_SERVER", "x11")
            .trim()
            .to_ascii_lowercase();
        let rdp_display_server = match rdp_ds_raw.as_str() {
            "" | "x11" => RdpDisplayServer::X11,
            "wayland" => RdpDisplayServer::Wayland,
            other => {
                return Err(format!(
                    "RDP_DISPLAY_SERVER {other:?} must be x11 or wayland"
                ));
            }
        };

        let rdp_cert_raw = env_or(&get, "RDP_CERT_MODE", "tofu")
            .trim()
            .to_ascii_lowercase();
        let rdp_cert_mode = match rdp_cert_raw.as_str() {
            "" | "tofu" => RdpCertMode::Tofu,
            "ignore" => RdpCertMode::Ignore,
            other => return Err(format!("RDP_CERT_MODE {other:?} must be tofu or ignore")),
        };

        let audio_mode_raw = env_or(&get, "QEMU_AUDIO_MODE", "auto")
            .trim()
            .to_ascii_lowercase();
        let qemu_audio_mode = match audio_mode_raw.as_str() {
            "" | "auto" => QemuAudioMode::Auto,
            "socket" => QemuAudioMode::Socket,
            "dbus" => QemuAudioMode::Dbus,
            other => {
                return Err(format!(
                    "QEMU_AUDIO_MODE {other:?} must be auto, socket, or dbus"
                ));
            }
        };

        let pump_mode_raw = env_or(&get, "QEMU_REFRESH_PUMP", "auto")
            .trim()
            .to_ascii_lowercase();
        let refresh_pump_mode = match pump_mode_raw.as_str() {
            "" | "auto" => RefreshPumpMode::Auto,
            "on" | "1" | "true" | "yes" => RefreshPumpMode::On,
            "off" | "0" | "false" | "no" => RefreshPumpMode::Off,
            other => {
                return Err(format!(
                    "QEMU_REFRESH_PUMP {other:?} must be auto, on, or off"
                ));
            }
        };

        let refresh_breathing_gap_ms = parse_ranged_u64_env(
            "QEMU_REFRESH_BREATHING_GAP_MS",
            &get("QEMU_REFRESH_BREATHING_GAP_MS"),
            DEFAULT_REFRESH_BREATHING_GAP_MS,
            MIN_REFRESH_BREATHING_GAP_MS,
            MAX_REFRESH_BREATHING_GAP_MS,
        )?;
        let refresh_breathing_adaptive = parse_bool_env(
            "QEMU_REFRESH_BREATHING_ADAPTIVE",
            &get("QEMU_REFRESH_BREATHING_ADAPTIVE"),
            true,
        )?;

        let dbus_ds_raw = env_or(&get, "DBUS_DISPLAY_SERVER", "wayland")
            .trim()
            .to_ascii_lowercase();
        let dbus_display_server = match dbus_ds_raw.as_str() {
            "" | "wayland" => DbusDisplayServer::Wayland,
            "x11" => DbusDisplayServer::X11,
            other => {
                return Err(format!(
                    "DBUS_DISPLAY_SERVER {other:?} must be wayland or x11"
                ));
            }
        };

        let selkies_mode_raw = env_or(&get, "SELKIES_MODE", "websockets")
            .trim()
            .to_ascii_lowercase();
        let selkies_mode = match selkies_mode_raw.as_str() {
            "" | "websockets" => SelkiesMode::WebSockets,
            "webrtc" => SelkiesMode::WebRtc,
            other => {
                return Err(format!(
                    "SELKIES_MODE {other:?} must be websockets or webrtc"
                ));
            }
        };

        let ft_raw = {
            let primary = get("ENABLE_FILE_TRANSFERS");
            if !primary.trim().is_empty() {
                primary
            } else {
                get("SELKIES_FILE_TRANSFERS")
            }
        };
        let file_transfers = parse_file_transfer_mode(&ft_raw)?;

        let gamepad_profile_raw = env_or(&get, "GAMEPAD_PROFILE", "xbox360")
            .trim()
            .to_ascii_lowercase();
        let gamepad_profile = match gamepad_profile_raw.as_str() {
            "" | "xbox360" => GamepadProfile::Xbox360,
            "windows-joystick" => GamepadProfile::WindowsJoystick,
            other => {
                return Err(format!(
                    "GAMEPAD_PROFILE {other:?} must be xbox360 or windows-joystick"
                ));
            }
        };

        let gamepad_slots =
            parse_positive_u32_env("GAMEPAD_SLOTS", &env_or(&get, "GAMEPAD_SLOTS", "1"), 4)? as u8;

        let gamepad_pci_bus = match getenv("QEMU_GAMEPAD_BUS") {
            Some(v) => v.trim().to_string(),
            None => "sq-rp0".to_string(),
        };

        let log_level_raw = env_or(&get, "LOG_LEVEL", "info")
            .trim()
            .to_ascii_lowercase();
        let log_level = match log_level_raw.as_str() {
            "" | "info" => LogLevel::Info,
            "debug" => LogLevel::Debug,
            "warn" | "warning" => LogLevel::Warn,
            "error" => LogLevel::Error,
            other => {
                return Err(format!(
                    "LOG_LEVEL {other:?} must be debug, info, warn, or error"
                ));
            }
        };

        let mut cfg = Self {
            backend,
            qmp_socket: get("QMP_SOCKET").trim().to_string(),
            audio_socket: get("AUDIO_SOCKET").trim().to_string(),
            heal_xhci_tablet: parse_bool_env(
                "QEMU_HEAL_XHCI_TABLET",
                &get("QEMU_HEAL_XHCI_TABLET"),
                false,
            )?,
            dbus_shared_map: parse_bool_env(
                "QEMU_DBUS_SHARED_MAP",
                &get("QEMU_DBUS_SHARED_MAP"),
                true,
            )?,
            dbus_dmabuf: parse_bool_env("QEMU_DBUS_DMABUF", &get("QEMU_DBUS_DMABUF"), true)?,
            dbus_keyring_dir: get("G_DBUS_COOKIE_SHA1_KEYRING_DIR").trim().to_string(),
            pump_file: "/dev/null".to_string(),
            refresh_pump_mode,
            refresh_breathing_gap_ms,
            refresh_breathing_adaptive,
            qemu_audio_mode,
            qemu_audio_latency_msec: parse_clamped_u64_env(
                "QEMU_AUDIO_LATENCY_MSEC",
                &get("QEMU_AUDIO_LATENCY_MSEC"),
                u64::from(crate::dbus::audio::PULSE_LATENCY_MSEC),
                4,
                200,
            )? as u32,
            qemu_audio_process_time_msec: parse_clamped_u64_env(
                "QEMU_AUDIO_PROCESS_TIME_MSEC",
                &get("QEMU_AUDIO_PROCESS_TIME_MSEC"),
                u64::from(crate::dbus::audio::PULSE_PROCESS_TIME_MSEC),
                2,
                50,
            )? as u32,
            dbus_display_server,
            hw_cursor: HwCursorMode::parse(&get("QEMU_HW_CURSOR"))?,
            qemu_input_pacing: crate::dbus::display::InputPacing::parse(&get("QEMU_INPUT_PACING"))?,
            qemu_dbus_resize: parse_bool_env("QEMU_DBUS_RESIZE", &get("QEMU_DBUS_RESIZE"), false)?,
            qemu_dbus_clipboard: parse_bool_env(
                "QEMU_DBUS_CLIPBOARD",
                &get("QEMU_DBUS_CLIPBOARD"),
                false,
            )?,

            rdp_host: env_or(&get, "RDP_HOST", "127.0.0.1").trim().to_string(),
            rdp_port: parse_port_env("RDP_PORT", &env_or(&get, "RDP_PORT", "3389"))?,
            rdp_user: get("RDP_USER"),
            rdp_password: get("RDP_PASSWORD"),
            rdp_password_file: get("RDP_PASSWORD_FILE").trim().to_string(),
            rdp_gfx_mode,
            rdp_display_server,
            rdp_cert_mode,
            rdp_printer_name: env_or(&get, "RDP_PRINTER_NAME", DEFAULT_RDP_PRINTER_NAME)
                .trim()
                .to_string(),
            rdp_drive_name: env_or(&get, "RDP_DRIVE_NAME", DEFAULT_RDP_DRIVE_NAME)
                .trim()
                .to_string(),
            rdp_client_hostname: env_or(&get, "RDP_CLIENT_HOSTNAME", DEFAULT_RDP_CLIENT_HOSTNAME)
                .trim()
                .to_string(),
            rdp_resize: parse_bool_env("RDP_RESIZE", &get("RDP_RESIZE"), true)?,

            display_num: if backend == Backend::X11 {
                let explicit = get("DISPLAY_NUM");
                let explicit = explicit.trim();
                if !explicit.is_empty() {
                    explicit.to_string()
                } else {
                    env_or(&get, "DISPLAY", ":1").trim().to_string()
                }
            } else {
                env_or(&get, "DISPLAY_NUM", ":99").trim().to_string()
            },
            display_width: parse_positive_u32_env(
                "DISPLAY_WIDTH",
                &env_or(&get, "DISPLAY_WIDTH", "1920"),
                16384,
            )?,
            display_height: parse_positive_u32_env(
                "DISPLAY_HEIGHT",
                &env_or(&get, "DISPLAY_HEIGHT", "1080"),
                16384,
            )?,
            fps: parse_positive_u32_env("FPS", &env_or(&get, "FPS", "60"), 240)?,
            wayland_runtime_dir: env_or(&get, "XDG_RUNTIME_DIR", "/tmp/selkies-runtime")
                .trim()
                .to_string(),
            wayland_socket: env_or(&get, "WAYLAND_DISPLAY", "wayland-0")
                .trim()
                .to_string(),

            selkies_port: parse_port_env("SELKIES_PORT", &env_or(&get, "SELKIES_PORT", "8080"))?,
            selkies_bind_host: env_or(&get, "SELKIES_BIND_HOST", "0.0.0.0")
                .trim()
                .to_string(),
            selkies_auth_user: get("SELKIES_AUTH_USER"),
            selkies_auth_password: get("SELKIES_AUTH_PASSWORD"),
            selkies_encoder: normalize_selkies_encoder(&env_or(
                &get,
                "SELKIES_ENCODER",
                DEFAULT_SELKIES_ENCODER,
            )),
            selkies_bitrate: get("SELKIES_BITRATE").trim().to_string(),
            selkies_mode,
            enable_dual_mode: parse_bool_env(
                "SELKIES_ENABLE_DUAL_MODE",
                &get("SELKIES_ENABLE_DUAL_MODE"),
                false,
            )?,
            enable_shared: parse_bool_env(
                "SELKIES_ENABLE_SHARED",
                &get("SELKIES_ENABLE_SHARED"),
                false,
            )?,
            enable_collab: parse_bool_env(
                "SELKIES_ENABLE_COLLAB",
                &get("SELKIES_ENABLE_COLLAB"),
                false,
            )?,
            viewonly_password: get("SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD"),
            viewonly_password_file: get("SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE")
                .trim()
                .to_string(),

            file_transfers,
            file_transfer_dir: env_or(&get, "FILE_TRANSFER_DIR", "/transfer")
                .trim()
                .to_string(),
            media_dirs: parse_media_dirs_env(getenv("MEDIA_DIR"))?,
            vdagent_file_xfer_dir: if file_transfers.allows_upload() {
                let explicit = get("VDAGENT_FILE_XFER_DIR").trim().to_string();
                if !explicit.is_empty() {
                    Some(explicit)
                } else {
                    Some(
                        env_or(&get, "FILE_TRANSFER_DIR", "/transfer")
                            .trim()
                            .to_string(),
                    )
                }
            } else {
                None
            },
            enable_microphone: parse_bool_env(
                "ENABLE_MICROPHONE",
                &get("ENABLE_MICROPHONE"),
                true,
            )?,
            enable_webcam: parse_bool_env(
                "ENABLE_WEBCAM",
                &get("ENABLE_WEBCAM"),
                backend == Backend::DBus,
            )?,
            enable_printing: parse_bool_env("ENABLE_PRINTING", &get("ENABLE_PRINTING"), false)?,
            enable_multitouch: parse_bool_env(
                "ENABLE_MULTITOUCH",
                &get("ENABLE_MULTITOUCH"),
                false,
            )?,
            pointer_to_touch: parse_bool_env("POINTER_TO_TOUCH", &get("POINTER_TO_TOUCH"), false)?,
            enable_gamepad: parse_bool_env("ENABLE_GAMEPAD", &get("ENABLE_GAMEPAD"), false)?,
            gamepad_profile,
            gamepad_pci_bus,
            gamepad_slots,
            enable_second_screen: parse_bool_env(
                "ENABLE_SECOND_SCREEN",
                &get("ENABLE_SECOND_SCREEN"),
                false,
            )?,
            enable_raw_pointer: parse_bool_env(
                "ENABLE_RAW_POINTER",
                &get("ENABLE_RAW_POINTER"),
                false,
            )?,
            raw_pointer_pci_bus: get("QEMU_RAW_POINTER_BUS").trim().to_string(),
            usbredir_socket: get("USBREDIR_SOCKET").trim().to_string(),
            usbredir_device: UsbRedirDevice::parse(&get("USBREDIR_DEVICE"))?,
            usbredir_input_socket: parse_usbredir_input_socket(getenv("USBREDIR_INPUT_SOCKET"))?,
            usbredir_webcam_source: get("USBREDIR_WEBCAM_SOURCE").trim().to_string(),
            usbredir_rumble_socket: get("USBREDIR_RUMBLE_SOCKET").trim().to_string(),
            usbredir_profile_file: get("USBREDIR_PROFILE_FILE").trim().to_string(),
            usbredir_profile: UsbProfileOverrides {
                file_default: UsbIdentityOverride::default(),
                per_device: HashMap::new(),
                env_override: UsbIdentityOverride {
                    vendor_id: parse_usb_id_env(
                        "USBREDIR_VENDOR_ID",
                        getenv("USBREDIR_VENDOR_ID"),
                    )?,
                    product_id: parse_usb_id_env(
                        "USBREDIR_PRODUCT_ID",
                        getenv("USBREDIR_PRODUCT_ID"),
                    )?,
                    manufacturer: parse_usb_string_env(
                        "USBREDIR_MANUFACTURER",
                        getenv("USBREDIR_MANUFACTURER"),
                    )?,
                    product: parse_usb_string_env("USBREDIR_PRODUCT", getenv("USBREDIR_PRODUCT"))?,
                    serial: parse_usb_serial_env(getenv("USBREDIR_SERIAL"))?,
                },
            },
            fastframe_listen: get("FASTFRAME_LISTEN").trim().to_string(),
            fastframe_shm_path: get("FASTFRAME_SHM_PATH").trim().to_string(),
            fastframe_shm_poll_ms: parse_clamped_u64_env(
                "FASTFRAME_SHM_POLL_MS",
                &get("FASTFRAME_SHM_POLL_MS"),
                FASTFRAME_SHM_POLL_MS_DEFAULT,
                FASTFRAME_SHM_POLL_MS_MIN,
                FASTFRAME_SHM_POLL_MS_MAX,
            )?,
            fastframe_max_frame_bytes: parse_ranged_u64_env(
                "FASTFRAME_MAX_FRAME_BYTES",
                &get("FASTFRAME_MAX_FRAME_BYTES"),
                FASTFRAME_MAX_FRAME_BYTES_MAX as u64,
                FASTFRAME_MAX_FRAME_BYTES_MIN as u64,
                FASTFRAME_MAX_FRAME_BYTES_MAX as u64,
            )? as usize,
            file_transfer_max_bytes: parse_u64_env(
                "FILE_TRANSFER_MAX_BYTES",
                &get("FILE_TRANSFER_MAX_BYTES"),
                0,
                0,
                u64::MAX,
            )?,
            file_transfer_chunk_bytes: parse_u64_env(
                "FILE_TRANSFER_CHUNK_BYTES",
                &get("FILE_TRANSFER_CHUNK_BYTES"),
                16 * 1024 * 1024,
                1024 * 1024,
                64 * 1024 * 1024,
            )? as usize,
            file_transfer_max_concurrent: parse_u64_env(
                "FILE_TRANSFER_MAX_CONCURRENT",
                &get("FILE_TRANSFER_MAX_CONCURRENT"),
                4,
                1,
                32,
            )? as usize,
            file_transfer_min_free_bytes: parse_u64_env(
                "FILE_TRANSFER_MIN_FREE_BYTES",
                &get("FILE_TRANSFER_MIN_FREE_BYTES"),
                1024 * 1024 * 1024,
                0,
                u64::MAX,
            )?,
            checkpoints_enabled: parse_bool_env(
                "CHECKPOINTS_ENABLED",
                &get("CHECKPOINTS_ENABLED"),
                false,
            )?,
            checkpoint_state_dir: match getenv("CHECKPOINT_STATE_DIR")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            {
                Some(raw) => PathBuf::from(raw),
                None => {
                    let rt_dir = env_or(&get, "XDG_RUNTIME_DIR", "/tmp/selkies-runtime");
                    PathBuf::from(rt_dir.trim()).join("checkpoints")
                }
            },
            checkpoint_max_unpinned: parse_u64_env(
                "CHECKPOINT_MAX_UNPINNED",
                &get("CHECKPOINT_MAX_UNPINNED"),
                3,
                1,
                32,
            )? as usize,
            checkpoint_max_pinned: parse_u64_env(
                "CHECKPOINT_MAX_PINNED",
                &get("CHECKPOINT_MAX_PINNED"),
                5,
                0,
                32,
            )? as usize,
            checkpoint_min_free_bytes: parse_u64_env(
                "CHECKPOINT_MIN_FREE_BYTES",
                &get("CHECKPOINT_MIN_FREE_BYTES"),
                2 * 1024 * 1024 * 1024,
                0,
                u64::MAX,
            )?,
            checkpoint_auto_prune: parse_bool_env(
                "CHECKPOINT_AUTO_PRUNE",
                &get("CHECKPOINT_AUTO_PRUNE"),
                true,
            )?,
            qga_socket: parse_optional_socket_env("QGA_SOCKET", getenv("QGA_SOCKET"))?,
            guest_os: parse_guest_os_env(getenv("GUEST_OS"))?,
            idle_keepalive_secs: match parse_u64_env(
                "IDLE_KEEPALIVE_SECS",
                &get("IDLE_KEEPALIVE_SECS"),
                0,
                0,
                u64::MAX,
            )? {
                0 => 0,
                n => n.clamp(30, 3600),
            },
            enable_ui_tools: parse_bool_env("ENABLE_UI_TOOLS", &get("ENABLE_UI_TOOLS"), true)?,
            ui_tools_auth: UiToolsAuthMode::parse(&get("UI_TOOLS_AUTH"))?,
            selkies_internal_port: match getenv("SELKIES_INTERNAL_PORT")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
            {
                Some(raw) => Some(parse_port_env("SELKIES_INTERNAL_PORT", &raw)?),
                None => None,
            },
            automation_socket: parse_automation_socket(getenv("AUTOMATION_SOCKET"))?,
            automation_listen: getenv("AUTOMATION_LISTEN")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            automation_token: getenv("AUTOMATION_TOKEN")
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty()),
            automation_allow_remote: parse_bool_env(
                "AUTOMATION_ALLOW_REMOTE",
                &get("AUTOMATION_ALLOW_REMOTE"),
                false,
            )?,
            automation_enable_serial: parse_bool_env(
                "AUTOMATION_ENABLE_SERIAL",
                &get("AUTOMATION_ENABLE_SERIAL"),
                false,
            )?,
            automation_ocr_model_dir: parse_optional_abs_path(
                "AUTOMATION_OCR_MODEL_DIR",
                getenv("AUTOMATION_OCR_MODEL_DIR"),
            )?,
            automation_input_style: crate::human_input::InputStyle::parse(&get(
                "AUTOMATION_INPUT_STYLE",
            ))?,
            ui_mode: UiMode::parse(&get("UI_MODE"))?,
            ui_layout: UiLayout::parse(&get("UI_LAYOUT"))?,
            device_form_factor: DeviceFormFactor::parse(&get("DEVICE_FORM_FACTOR"))?,
            log_level,
        };

        if cfg.usbredir_webcam_source.is_empty() && cfg.enable_webcam {
            let socket_dir = get("SELKIES_WEBCAM_SOCKET_PATH");
            let socket_dir = socket_dir.trim();
            let socket_dir = if socket_dir.is_empty() {
                &cfg.wayland_runtime_dir
            } else {
                socket_dir
            };
            cfg.usbredir_webcam_source = Path::new(socket_dir)
                .join("selkies_webcam0.sock")
                .to_string_lossy()
                .into_owned();
        }

        cfg.resolve_secrets(&read_file)?;
        cfg.load_usb_profile_with_reader(&read_file)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Loads `USBREDIR_PROFILE_FILE` from disk if configured.
    pub fn load_usb_profile(&mut self) -> Result<(), String> {
        self.load_usb_profile_with_reader(|p| fs::read(p))
    }

    /// Loads `USBREDIR_PROFILE_FILE` using `read_file` if configured.
    pub fn load_usb_profile_with_reader<R>(&mut self, read_file: R) -> Result<(), String>
    where
        R: Fn(&str) -> std::io::Result<Vec<u8>>,
    {
        if self.usbredir_profile_file.is_empty() {
            return Ok(());
        }
        let raw = read_file(&self.usbredir_profile_file).map_err(|e| {
            format!(
                "read USBREDIR_PROFILE_FILE {:?}: {e}",
                self.usbredir_profile_file
            )
        })?;
        let text = String::from_utf8(raw).map_err(|e| {
            format!(
                "USBREDIR_PROFILE_FILE {:?} is not valid UTF-8: {e}",
                self.usbredir_profile_file
            )
        })?;
        let parsed = parse_usb_profile_json(&text).map_err(|e| {
            format!(
                "USBREDIR_PROFILE_FILE {:?}: {e}",
                self.usbredir_profile_file
            )
        })?;
        self.usbredir_profile.file_default = parsed.file_default;
        self.usbredir_profile.per_device = parsed.per_device;
        Ok(())
    }

    /// Reads secret files referenced by `Config` (`RDP_PASSWORD_FILE` and
    /// `SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE`).
    pub fn resolve_secrets<R>(&mut self, read_file: R) -> Result<(), String>
    where
        R: Fn(&str) -> std::io::Result<Vec<u8>>,
    {
        if !self.rdp_password_file.is_empty() {
            let raw = read_file(&self.rdp_password_file)
                .map_err(|e| format!("read RDP_PASSWORD_FILE {:?}: {e}", self.rdp_password_file))?;
            let text = String::from_utf8(raw).map_err(|e| {
                format!(
                    "RDP_PASSWORD_FILE {:?} is not valid UTF-8: {e}",
                    self.rdp_password_file
                )
            })?;
            self.rdp_password = text.trim_end_matches(['\r', '\n']).to_string();
        }
        if !self.viewonly_password_file.is_empty() {
            let raw = read_file(&self.viewonly_password_file).map_err(|e| {
                format!(
                    "read SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE {:?}: {e}",
                    self.viewonly_password_file
                )
            })?;
            let text = String::from_utf8(raw).map_err(|e| {
                format!(
                    "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE {:?} is not valid UTF-8: {e}",
                    self.viewonly_password_file
                )
            })?;
            self.viewonly_password = text.trim_end_matches(['\r', '\n']).to_string();
        }
        Ok(())
    }

    /// Validates cross-field invariants and normalizes empty defaults.
    pub fn validate(&mut self) -> Result<(), String> {
        match self.backend {
            Backend::DBus => {
                if self.qmp_socket.is_empty() {
                    return Err("QMP_SOCKET is required when BACKEND=dbus".to_string());
                }
            }
            Backend::Rdp => {
                if self.rdp_host.is_empty() {
                    return Err("RDP_HOST is required when BACKEND=rdp".to_string());
                }
                if self.rdp_port == 0 {
                    return Err("RDP_PORT must be between 1 and 65535".to_string());
                }
            }
            Backend::X11 => {}
        }

        validate_display_num(&self.display_num)?;
        if self.display_width == 0 || self.display_width > 16384 {
            return Err(format!(
                "DISPLAY_WIDTH {} must be between 1 and 16384",
                self.display_width
            ));
        }
        if self.display_height == 0 || self.display_height > 16384 {
            return Err(format!(
                "DISPLAY_HEIGHT {} must be between 1 and 16384",
                self.display_height
            ));
        }
        if self.fps == 0 || self.fps > 240 {
            return Err(format!("FPS {} must be between 1 and 240", self.fps));
        }
        if self.selkies_port == 0 {
            return Err("SELKIES_PORT must be between 1 and 65535".to_string());
        }
        if self.selkies_bind_host.is_empty() {
            self.selkies_bind_host = "0.0.0.0".to_string();
        }
        if self.selkies_auth_user.is_empty() != self.selkies_auth_password.is_empty() {
            return Err(
                "SELKIES_AUTH_USER and SELKIES_AUTH_PASSWORD must both be set or both be empty"
                    .to_string(),
            );
        }
        if !self.selkies_auth_user.is_empty()
            && (self.selkies_auth_user.contains(':')
                || self.selkies_auth_user.contains('\r')
                || self.selkies_auth_user.contains('\n')
                || self.selkies_auth_user.contains('\0'))
        {
            return Err(
                "SELKIES_AUTH_USER must not contain ':', CR, LF, or NUL characters".to_string(),
            );
        }
        if !self.selkies_auth_password.is_empty()
            && (self.selkies_auth_password.contains('\r')
                || self.selkies_auth_password.contains('\n')
                || self.selkies_auth_password.contains('\0'))
        {
            return Err(
                "SELKIES_AUTH_PASSWORD must not contain CR, LF, or NUL characters".to_string(),
            );
        }
        if !self.rdp_password.is_empty()
            && (self.rdp_password.contains('\r')
                || self.rdp_password.contains('\n')
                || self.rdp_password.contains('\0'))
        {
            return Err("RDP_PASSWORD must not contain CR, LF, or NUL characters".to_string());
        }
        if !self.rdp_host.is_empty()
            && (self.rdp_host.chars().any(char::is_whitespace)
                || self.rdp_host.contains('\0')
                || self.rdp_host.contains('/'))
        {
            return Err("RDP_HOST must not contain whitespace, '/', or NUL characters".to_string());
        }
        if !self.rdp_user.is_empty()
            && (self.rdp_user.contains('\r')
                || self.rdp_user.contains('\n')
                || self.rdp_user.contains('\0'))
        {
            return Err("RDP_USER must not contain CR, LF, or NUL characters".to_string());
        }
        if self.selkies_encoder.is_empty() {
            self.selkies_encoder = DEFAULT_SELKIES_ENCODER.to_string();
        } else {
            self.selkies_encoder = normalize_selkies_encoder(&self.selkies_encoder);
        }
        if self.pump_file.is_empty() {
            self.pump_file = "/dev/null".to_string();
        }
        if self.wayland_runtime_dir.is_empty() {
            self.wayland_runtime_dir = "/tmp/selkies-runtime".to_string();
        }
        if self.wayland_socket.is_empty() {
            self.wayland_socket = "wayland-0".to_string();
        }
        validate_rdp_printer_name(&self.rdp_printer_name)?;
        validate_rdp_drive_name(&self.rdp_drive_name)?;
        validate_rdp_client_hostname(&self.rdp_client_hostname)?;
        validate_file_transfer_dir(&self.file_transfer_dir)?;
        if let Some(dir) = &self.vdagent_file_xfer_dir {
            validate_file_transfer_dir(dir)?;
        }
        if !self.usbredir_socket.is_empty() {
            crate::usbredir::parse_socket_specs(&self.usbredir_socket, self.usbredir_device)
                .map_err(|e| format!("USBREDIR_SOCKET: {e}"))?;
        }
        if !self.fastframe_listen.is_empty() {
            validate_listen_addr("FASTFRAME_LISTEN", &self.fastframe_listen)?;
        }
        if self.automation_enabled() {
            match self.backend {
                Backend::DBus | Backend::X11 => {}
                Backend::Rdp if self.rdp_display_server == RdpDisplayServer::X11 => {}
                Backend::Rdp => {
                    return Err(
                        "AUTOMATION_SOCKET/AUTOMATION_LISTEN with BACKEND=rdp require RDP_DISPLAY_SERVER=x11"
                            .to_string(),
                    );
                }
            }
        }
        if let Some(path) = &self.automation_socket
            && (path.as_os_str().is_empty() || path.as_os_str().as_encoded_bytes().contains(&0))
        {
            return Err("AUTOMATION_SOCKET must be non-empty and contain no NUL bytes".to_string());
        }
        if let Some(listen) = &self.automation_listen {
            let token = self.automation_token.as_deref().unwrap_or("");
            if token.is_empty() {
                return Err("AUTOMATION_LISTEN requires a non-empty AUTOMATION_TOKEN".to_string());
            }
            validate_listen_addr("AUTOMATION_LISTEN", listen)?;
            if !self.automation_allow_remote && !automation_listen_is_loopback(listen) {
                return Err(format!(
                    "AUTOMATION_LISTEN {listen:?} is non-loopback; set AUTOMATION_ALLOW_REMOTE=1 to override"
                ));
            }
            if (self.automation_allow_remote || !automation_listen_is_loopback(listen))
                && token.len() < 16
            {
                return Err(
                    "AUTOMATION_ALLOW_REMOTE=1 requires AUTOMATION_TOKEN with at least 16 bytes"
                        .to_string(),
                );
            }
        }
        if self.enable_ui_tools && self.effective_selkies_internal_port() == self.selkies_port {
            return Err(
                "SELKIES_INTERNAL_PORT must differ from SELKIES_PORT when ENABLE_UI_TOOLS=true"
                    .to_string(),
            );
        }
        let ui_basic_only_auth = self.enable_ui_tools
            && self.ui_tools_auth == UiToolsAuthMode::Basic
            && self.auth_enabled()
            && !self.automation_enabled();
        if self.checkpoints_enabled
            && !ui_basic_only_auth
            && self
                .automation_token
                .as_deref()
                .is_none_or(|token| token.is_empty())
        {
            return Err(
                "CHECKPOINTS_ENABLED=true requires a non-empty AUTOMATION_TOKEN".to_string(),
            );
        }
        if self.automation_enable_serial
            && !ui_basic_only_auth
            && self
                .automation_token
                .as_deref()
                .is_none_or(|token| token.is_empty())
        {
            return Err(
                "AUTOMATION_ENABLE_SERIAL=true requires a non-empty AUTOMATION_TOKEN".to_string(),
            );
        }
        Ok(())
    }

    /// Loopback port where `selkies` listens when `enable_ui_tools` fronts
    /// `selkies_port` with the transparent `/sq/*` proxy.
    pub fn effective_selkies_internal_port(&self) -> u16 {
        if let Some(p) = self.selkies_internal_port {
            return p;
        }
        if self.selkies_port < u16::MAX {
            self.selkies_port + 1
        } else {
            self.selkies_port - 1
        }
    }

    /// True when the host-side automation HTTP API is explicitly enabled.
    pub fn automation_enabled(&self) -> bool {
        self.automation_socket.is_some() || self.automation_listen.is_some()
    }

    /// True when at least one `FastFrame` transport (`FASTFRAME_LISTEN` or
    /// `FASTFRAME_SHM_PATH`) is configured.
    pub fn fastframe_enabled(&self) -> bool {
        !self.fastframe_listen.is_empty() || !self.fastframe_shm_path.is_empty()
    }

    /// Builds the [`crate::fastframe::FastFrameConfig`] from the validated
    /// `FASTFRAME_*` settings (so `std::env` is read exactly once, here).
    pub fn fastframe_config(&self) -> crate::fastframe::FastFrameConfig {
        crate::fastframe::FastFrameConfig {
            listen_addr: (!self.fastframe_listen.is_empty()).then(|| self.fastframe_listen.clone()),
            shm_path: (!self.fastframe_shm_path.is_empty())
                .then(|| std::path::PathBuf::from(&self.fastframe_shm_path)),
            max_frame_bytes: self.fastframe_max_frame_bytes,
            shm_poll_interval: std::time::Duration::from_millis(self.fastframe_shm_poll_ms),
        }
    }
}

fn parse_automation_socket(raw: Option<String>) -> Result<Option<PathBuf>, String> {
    parse_optional_socket_env("AUTOMATION_SOCKET", raw)
}

fn parse_optional_socket_env(name: &str, raw: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = raw.trim();
    if path.is_empty() {
        return Ok(None);
    }
    if path.contains('\0') {
        return Err(format!("{name} must not contain a NUL byte"));
    }
    Ok(Some(PathBuf::from(path)))
}

fn parse_guest_os_env(raw: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let v = raw.trim().to_ascii_lowercase();
    match v.as_str() {
        "" | "auto" => Ok(None),
        "windows" | "macos" | "linux" => Ok(Some(v)),
        other => Err(format!(
            "invalid GUEST_OS={other:?} (expected windows, macos, linux, or auto)"
        )),
    }
}

fn parse_optional_abs_path(name: &str, raw: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = raw.trim();
    if path.is_empty() {
        return Ok(None);
    }
    if path.contains('\0') {
        return Err(format!("{name} must not contain a NUL byte"));
    }
    let pb = PathBuf::from(path);
    if !pb.is_absolute() {
        return Err(format!("{name} must be an absolute path"));
    }
    Ok(Some(pb))
}

fn automation_listen_is_loopback(raw: &str) -> bool {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    if let Ok(addr) = raw.parse::<std::net::SocketAddr>() {
        return addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST)
            || addr.ip() == IpAddr::V6(Ipv6Addr::LOCALHOST);
    }
    raw.rsplit_once(':').is_some_and(|(host, _)| {
        host.trim_matches(['[', ']'])
            .eq_ignore_ascii_case("localhost")
    })
}

fn parse_usbredir_input_socket(raw: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let path = raw.trim();
    if path.is_empty() {
        return Ok(None);
    }
    if path.contains('\0') {
        return Err("USBREDIR_INPUT_SOCKET must not contain a NUL byte".to_string());
    }
    Ok(Some(PathBuf::from(path)))
}

const MAX_USB_STRING_UTF16_UNITS: usize = 126;

fn parse_usb_id_hex(name: &str, raw: &str) -> Result<u16, String> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || hex.len() > 4 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "{name} {raw:?} must be a 16-bit hex ID (e.g. 0x413c)"
        ));
    }
    let val = u16::from_str_radix(hex, 16)
        .map_err(|_| format!("{name} {raw:?} must be a 16-bit hex ID (e.g. 0x413c)"))?;
    validate_usb_id_value(name, val)
}

fn validate_usb_id_value(name: &str, val: u16) -> Result<u16, String> {
    if val == 0x0000 || val == 0xFFFF {
        return Err(format!("{name} {val:#06x} must not be 0x0000 or 0xFFFF"));
    }
    Ok(val)
}

fn parse_usb_id_env(name: &str, raw: Option<String>) -> Result<Option<u16>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    parse_usb_id_hex(name, &raw).map(Some)
}

fn validate_usb_string(name: &str, raw: &str) -> Result<String, String> {
    if raw.contains('\0') {
        return Err(format!("{name} must not contain a NUL byte"));
    }
    if raw.encode_utf16().count() > MAX_USB_STRING_UTF16_UNITS {
        return Err(format!(
            "{name} exceeds USB string descriptor limit ({MAX_USB_STRING_UTF16_UNITS} UTF-16 code units)"
        ));
    }
    Ok(raw.to_string())
}

fn parse_usb_string_env(name: &str, raw: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    validate_usb_string(name, &raw).map(Some)
}

fn parse_usb_serial_value(name: &str, raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(String::new());
    }
    if trimmed.eq_ignore_ascii_case("random") {
        return Ok("random".to_string());
    }
    validate_usb_string(name, raw)
}

fn parse_usb_serial_env(raw: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    parse_usb_serial_value("USBREDIR_SERIAL", &raw).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum JsonUsbId {
    Int(u64),
    Str(String),
}

impl JsonUsbId {
    fn parse(self, name: &str) -> Result<u16, String> {
        match self {
            Self::Int(n) => {
                let val = u16::try_from(n)
                    .map_err(|_| format!("{name} {n} exceeds 16-bit USB ID range"))?;
                validate_usb_id_value(name, val)
            }
            Self::Str(s) => parse_usb_id_hex(name, &s),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonUsbIdentity {
    vendor_id: Option<JsonUsbId>,
    product_id: Option<JsonUsbId>,
    manufacturer: Option<String>,
    product: Option<String>,
    serial: Option<String>,
}

impl JsonUsbIdentity {
    fn into_override(self, scope: &str) -> Result<UsbIdentityOverride, String> {
        Ok(UsbIdentityOverride {
            vendor_id: self
                .vendor_id
                .map(|v| v.parse(&format!("{scope}.vendor_id")))
                .transpose()?,
            product_id: self
                .product_id
                .map(|v| v.parse(&format!("{scope}.product_id")))
                .transpose()?,
            manufacturer: self
                .manufacturer
                .map(|s| validate_usb_string(&format!("{scope}.manufacturer"), &s))
                .transpose()?,
            product: self
                .product
                .map(|s| validate_usb_string(&format!("{scope}.product"), &s))
                .transpose()?,
            serial: self
                .serial
                .map(|s| parse_usb_serial_value(&format!("{scope}.serial"), &s))
                .transpose()?,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonUsbProfileFile {
    vendor_id: Option<JsonUsbId>,
    product_id: Option<JsonUsbId>,
    manufacturer: Option<String>,
    product: Option<String>,
    serial: Option<String>,
    #[serde(rename = "hid-composite")]
    hid_composite: Option<JsonUsbIdentity>,
    keyboard: Option<JsonUsbIdentity>,
    mouse: Option<JsonUsbIdentity>,
    tablet: Option<JsonUsbIdentity>,
    webcam: Option<JsonUsbIdentity>,
    all: Option<JsonUsbIdentity>,
    gamepad: Option<JsonUsbIdentity>,
}

/// Parses a strict `USBREDIR_PROFILE_FILE` JSON document into [`UsbProfileOverrides`].
pub fn parse_usb_profile_json(text: &str) -> Result<UsbProfileOverrides, String> {
    let raw: JsonUsbProfileFile =
        serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let file_default = JsonUsbIdentity {
        vendor_id: raw.vendor_id,
        product_id: raw.product_id,
        manufacturer: raw.manufacturer,
        product: raw.product,
        serial: raw.serial,
    }
    .into_override("default")?;

    let mut per_device = HashMap::new();
    for (kind, entry) in [
        (UsbRedirDevice::HidComposite, raw.hid_composite),
        (UsbRedirDevice::Keyboard, raw.keyboard),
        (UsbRedirDevice::Mouse, raw.mouse),
        (UsbRedirDevice::Tablet, raw.tablet),
        (UsbRedirDevice::Webcam, raw.webcam),
        (UsbRedirDevice::All, raw.all),
        (UsbRedirDevice::Gamepad, raw.gamepad),
    ] {
        if let Some(entry) = entry {
            per_device.insert(kind, entry.into_override(kind.as_str())?);
        }
    }

    Ok(UsbProfileOverrides {
        file_default,
        per_device,
        env_override: UsbIdentityOverride::default(),
    })
}

fn validate_rdp_printer_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 63
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(format!(
            "RDP_PRINTER_NAME {name:?} must match [A-Za-z0-9_.-]{{1,63}}"
        ));
    }
    Ok(())
}

fn validate_rdp_drive_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 31
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(format!(
            "RDP_DRIVE_NAME {name:?} must match [A-Za-z0-9_.-]{{1,31}}"
        ));
    }
    Ok(())
}

fn validate_rdp_client_hostname(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 15
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(format!(
            "RDP_CLIENT_HOSTNAME {name:?} must match [A-Za-z0-9-]{{1,15}}"
        ));
    }
    Ok(())
}

fn parse_file_transfer_mode(raw: &str) -> Result<FileTransferMode, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    match trimmed.as_str() {
        "none" | "0" | "false" | "no" | "off" => Ok(FileTransferMode::None),
        "upload" => Ok(FileTransferMode::Upload),
        "download" => Ok(FileTransferMode::Download),
        "" | "upload,download" | "download,upload" | "both" | "all" | "1" | "true" | "yes" => {
            Ok(FileTransferMode::Both)
        }
        other => Err(format!(
            "ENABLE_FILE_TRANSFERS {other:?} must be none, upload, download, upload,download, or both"
        )),
    }
}

/// Strictly validates `FILE_TRANSFER_DIR` so FreeRDP `/drive:Selkies,...` and
/// Selkies `SELKIES_FILE_MANAGER_PATH` can never expose `/` or escape via `..`.
pub fn validate_file_transfer_dir(dir: &str) -> Result<(), String> {
    if dir.is_empty() {
        return Err("FILE_TRANSFER_DIR must not be empty".to_string());
    }
    if !dir.starts_with('/') {
        return Err(format!(
            "FILE_TRANSFER_DIR {dir:?} must be an absolute path"
        ));
    }
    if dir.contains('\0') || dir.contains(',') {
        return Err(format!(
            "FILE_TRANSFER_DIR {dir:?} contains forbidden characters"
        ));
    }
    let path = Path::new(dir);
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            std::path::Component::RootDir => {}
            std::path::Component::ParentDir => {
                return Err(format!("FILE_TRANSFER_DIR {dir:?} must not contain '..'"));
            }
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::CurDir => {}
            std::path::Component::Prefix(_) => {
                return Err(format!("FILE_TRANSFER_DIR {dir:?} has invalid prefix"));
            }
        }
    }
    if !has_normal {
        return Err("FILE_TRANSFER_DIR must not be root '/'".to_string());
    }
    Ok(())
}

/// Parses optional `MEDIA_DIR` (single absolute directory or `:`-separated list)
/// with strict path validation so `/api/v1/vm/media` can never expose `/` or
/// traverse via `..`.
pub fn parse_media_dirs_env(raw: Option<String>) -> Result<Vec<PathBuf>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.contains('\0') {
        return Err("MEDIA_DIR must not contain NUL bytes".to_string());
    }
    let mut dirs = Vec::new();
    for entry in trimmed.split(':') {
        let dir = entry.trim();
        if dir.is_empty() {
            continue;
        }
        validate_safe_absolute_dir("MEDIA_DIR", dir)?;
        dirs.push(PathBuf::from(dir));
    }
    Ok(dirs)
}

fn validate_safe_absolute_dir(env_name: &str, dir: &str) -> Result<(), String> {
    if dir.is_empty() {
        return Err(format!("{env_name} must not be empty"));
    }
    if !dir.starts_with('/') {
        return Err(format!("{env_name} {dir:?} must be an absolute path"));
    }
    if dir.contains('\0') || dir.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return Err(format!("{env_name} {dir:?} contains forbidden characters"));
    }
    let path = Path::new(dir);
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            std::path::Component::RootDir | std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                return Err(format!("{env_name} {dir:?} must not contain '..'"));
            }
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::Prefix(_) => {
                return Err(format!("{env_name} {dir:?} has invalid prefix"));
            }
        }
    }
    if !has_normal {
        return Err(format!("{env_name} must not be root '/'"));
    }
    Ok(())
}

fn env_or<F: Fn(&str) -> String>(get: &F, key: &str, fallback: &str) -> String {
    let v = get(key);
    if v.is_empty() {
        fallback.to_string()
    } else {
        v
    }
}

fn parse_u64_env(name: &str, raw: &str, fallback: u64, min: u64, max: u64) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(fallback);
    }
    let val = trimmed
        .parse::<u64>()
        .map_err(|_| format!("{name} {raw:?} must be an unsigned integer"))?;
    if val < min || val > max {
        return Err(format!("{name} {val} must be between {min} and {max}"));
    }
    Ok(val)
}

fn parse_bool_env(name: &str, raw: &str, fallback: bool) -> Result<bool, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Ok(fallback);
    }
    match trimmed.as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        other => Err(format!("{name} {other:?} must be 0|1|true|false")),
    }
}

/// Parses an optional integer env var, returning `fallback` when unset/empty
/// and rejecting values outside `min..=max`.
fn parse_ranged_u64_env(
    name: &str,
    raw: &str,
    fallback: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(fallback);
    }
    match trimmed.parse::<u64>() {
        Ok(v) if (min..=max).contains(&v) => Ok(v),
        _ => Err(format!(
            "{name} {raw:?} must be an integer between {min} and {max}"
        )),
    }
}

/// Parses an optional integer env var, returning `fallback` when unset/empty
/// and clamping parsed values into `min..=max` (non-integers are rejected).
fn parse_clamped_u64_env(
    name: &str,
    raw: &str,
    fallback: u64,
    min: u64,
    max: u64,
) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(fallback);
    }
    trimmed
        .parse::<u64>()
        .map(|v| v.clamp(min, max))
        .map_err(|_| format!("{name} {raw:?} must be a non-negative integer"))
}

/// Validates a TCP listen address: a literal `SocketAddr` (`0.0.0.0:9001`,
/// `[::1]:9001`) or `host:port` with a non-empty host and port `1..=65535`.
fn validate_listen_addr(name: &str, raw: &str) -> Result<(), String> {
    if let Ok(addr) = raw.parse::<std::net::SocketAddr>() {
        if addr.port() == 0 {
            return Err(format!(
                "{name} {raw:?} must use a port between 1 and 65535"
            ));
        }
        return Ok(());
    }
    match raw.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains([':', '[', ']', '/'])
                && !host.chars().any(char::is_whitespace)
                && port.parse::<u16>().is_ok_and(|p| p != 0) =>
        {
            Ok(())
        }
        _ => Err(format!(
            "{name} {raw:?} must be host:port (e.g. 0.0.0.0:9001 or 127.0.0.1:9001)"
        )),
    }
}

fn parse_port_env(name: &str, raw: &str) -> Result<u16, String> {
    let v: u32 = raw
        .trim()
        .parse()
        .map_err(|_| format!("{name} {:?} is not a valid TCP port (1-65535)", raw))?;
    if v == 0 || v > 65535 {
        return Err(format!(
            "{name} {:?} is not a valid TCP port (1-65535)",
            raw
        ));
    }
    Ok(v as u16)
}

fn parse_positive_u32_env(name: &str, raw: &str, max_val: u32) -> Result<u32, String> {
    let v: u32 = raw.trim().parse().map_err(|_| {
        format!(
            "{name} {:?} must be an integer between 1 and {max_val}",
            raw
        )
    })?;
    if v == 0 || v > max_val {
        return Err(format!(
            "{name} {:?} must be an integer between 1 and {max_val}",
            raw
        ));
    }
    Ok(v)
}

fn validate_display_num(display: &str) -> Result<(), String> {
    let Some(rest) = display.strip_prefix(':') else {
        return Err(format!(
            "DISPLAY_NUM {display:?} must start with ':' (e.g. :99)"
        ));
    };
    let num = rest.split('.').next().unwrap_or("");
    if num.parse::<u32>().is_err() {
        return Err(format!(
            "DISPLAY_NUM {display:?} has invalid display number"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::Duration;

    fn map_env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn dbus_defaults_and_wayland_mode() {
        let cfg = Config::load_with_reader(
            map_env(&[("QMP_SOCKET", "/run/shm/qmp.sock")]),
            |_| unreachable!(),
        )
        .expect("valid dbus config");
        assert_eq!(cfg.backend, Backend::DBus);
        assert!(cfg.dbus_shared_map);
        assert!(cfg.dbus_dmabuf);
        assert!(!cfg.heal_xhci_tablet);
        assert_eq!(cfg.hw_cursor, HwCursorMode::Auto);
        assert!(cfg.enable_hw_cursor());
        assert_eq!(cfg.dbus_display_server, DbusDisplayServer::Wayland);
        assert_eq!(cfg.qemu_audio_mode, QemuAudioMode::Auto);
        assert!(cfg.uses_wayland());
        assert_eq!(cfg.size(), "1920x1080");
        assert_eq!(cfg.selkies_encoder, DEFAULT_SELKIES_ENCODER);
        assert!(!cfg.auth_enabled());

        // Legacy single-codec x264enc normalizes cleanly to h264enc.
        let legacy = Config::load_with_reader(
            map_env(&[
                ("QMP_SOCKET", "/run/shm/qmp.sock"),
                ("SELKIES_ENCODER", "x264enc"),
            ]),
            |_| unreachable!(),
        )
        .expect("valid legacy encoder config");
        assert_eq!(legacy.selkies_encoder, "h264enc");
    }

    #[test]
    fn parses_hw_cursor_modes_and_audio_latency_clamps() {
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let defaults = load(&[qmp]).unwrap();
        assert_eq!(defaults.hw_cursor, HwCursorMode::Auto);
        assert_eq!(
            defaults.qemu_input_pacing,
            crate::dbus::display::InputPacing::UsbHid
        );
        assert_eq!(defaults.qemu_audio_latency_msec, 4);
        assert_eq!(defaults.qemu_audio_process_time_msec, 2);
        assert_eq!(defaults.pulse_audio_tuning().latency_msec, 4);
        assert_eq!(defaults.pulse_audio_tuning().process_time_msec, 2);
        assert_eq!(
            load(&[qmp, ("QEMU_INPUT_PACING", "virtio")])
                .unwrap()
                .qemu_input_pacing,
            crate::dbus::display::InputPacing::Virtio
        );
        assert!(load(&[qmp, ("QEMU_INPUT_PACING", "bogus")]).is_err());

        for raw in ["auto", "", " AUTO "] {
            assert_eq!(
                load(&[qmp, ("QEMU_HW_CURSOR", raw)]).unwrap().hw_cursor,
                HwCursorMode::Auto
            );
        }
        for raw in ["1", "true", "yes", "on"] {
            assert_eq!(
                load(&[qmp, ("QEMU_HW_CURSOR", raw)]).unwrap().hw_cursor,
                HwCursorMode::On
            );
        }
        for raw in ["0", "false", "no", "off"] {
            assert_eq!(
                load(&[qmp, ("QEMU_HW_CURSOR", raw)]).unwrap().hw_cursor,
                HwCursorMode::Off
            );
        }
        assert!(load(&[qmp, ("QEMU_HW_CURSOR", "sometimes")]).is_err());

        let clamped = load(&[
            qmp,
            ("QEMU_AUDIO_LATENCY_MSEC", "1"),
            ("QEMU_AUDIO_PROCESS_TIME_MSEC", "999"),
        ])
        .unwrap();
        assert_eq!(clamped.qemu_audio_latency_msec, 4);
        assert_eq!(clamped.qemu_audio_process_time_msec, 50);
        let opposite = load(&[
            qmp,
            ("QEMU_AUDIO_LATENCY_MSEC", "999"),
            ("QEMU_AUDIO_PROCESS_TIME_MSEC", "1"),
        ])
        .unwrap();
        assert_eq!(opposite.qemu_audio_latency_msec, 200);
        assert_eq!(opposite.qemu_audio_process_time_msec, 2);
        let custom = load(&[
            qmp,
            ("QEMU_AUDIO_LATENCY_MSEC", "18"),
            ("QEMU_AUDIO_PROCESS_TIME_MSEC", "3"),
        ])
        .unwrap();
        assert_eq!(custom.qemu_audio_latency_msec, 18);
        assert_eq!(custom.qemu_audio_process_time_msec, 3);
        assert!(load(&[qmp, ("QEMU_AUDIO_LATENCY_MSEC", "fast")]).is_err());
        assert!(load(&[qmp, ("QEMU_AUDIO_PROCESS_TIME_MSEC", "-1")]).is_err());
    }

    #[test]
    fn rdp_defaults_gfx_modes_and_password_file_override() {
        for (raw, expected) in [
            ("rfx", RdpGfxMode::Rfx),
            ("avc444", RdpGfxMode::Avc444),
            ("avc420", RdpGfxMode::Avc420),
            ("progressive", RdpGfxMode::Progressive),
        ] {
            let cfg = Config::load_with_reader(
                map_env(&[
                    ("BACKEND", "rdp"),
                    ("RDP_HOST", "vm-win"),
                    ("RDP_GFX_MODE", raw),
                    ("RDP_PASSWORD", "env-pass"),
                    ("RDP_PASSWORD_FILE", "/run/secrets/rdp"),
                    ("RDP_CERT_MODE", "ignore"),
                    ("RDP_DISPLAY_SERVER", "wayland"),
                ]),
                |p| {
                    assert_eq!(p, "/run/secrets/rdp");
                    Ok(b"file-pass\r\n".to_vec())
                },
            )
            .expect("valid rdp config");
            assert_eq!(cfg.rdp_gfx_mode, expected);
            assert_eq!(cfg.rdp_password, "file-pass");
            assert_eq!(cfg.rdp_cert_mode, RdpCertMode::Ignore);
            assert_eq!(cfg.rdp_display_server, RdpDisplayServer::Wayland);
            assert!(cfg.uses_wayland());
            let dbg = format!("{cfg:?}");
            assert!(!dbg.contains("file-pass"), "Debug must redact rdp_password");
        }
    }

    #[test]
    fn rejects_invalid_configs() {
        assert!(Config::load_with_reader(map_env(&[]), |_| Ok(vec![])).is_err());
        assert!(
            Config::load_with_reader(
                map_env(&[("BACKEND", "rdp"), ("RDP_GFX_MODE", "h265")]),
                |_| Ok(vec![]),
            )
            .is_err()
        );
        assert!(
            Config::load_with_reader(
                map_env(&[
                    ("QMP_SOCKET", "/tmp/qmp.sock"),
                    ("SELKIES_AUTH_USER", "only-user"),
                ]),
                |_| Ok(vec![]),
            )
            .is_err()
        );
        assert!(
            Config::load_with_reader(
                map_env(&[("QMP_SOCKET", "/tmp/qmp.sock"), ("DISPLAY_NUM", "99"),]),
                |_| Ok(vec![]),
            )
            .is_err()
        );
        // Retired BACKEND=panel is rejected.
        assert!(
            Config::load_with_reader(map_env(&[("BACKEND", "panel")]), |_| Ok(vec![])).is_err()
        );
    }

    #[test]
    fn parses_mobile_console_options() {
        let cfg = Config::load_with_reader(
            map_env(&[
                ("QMP_SOCKET", "/tmp/qmp.sock"),
                ("UI_MODE", "builtin"),
                ("UI_LAYOUT", "mobile"),
                ("DEVICE_FORM_FACTOR", "tablet"),
            ]),
            |_| Ok(vec![]),
        )
        .expect("valid mobile console config");
        assert_eq!(cfg.backend, Backend::DBus);
        assert_eq!(cfg.ui_mode, UiMode::Builtin);
        assert_eq!(cfg.ui_layout, UiLayout::Mobile);
        assert_eq!(cfg.device_form_factor, DeviceFormFactor::Tablet);
    }

    #[test]
    fn redacts_auth_password_in_debug() {
        let cfg = Config::load_with_reader(
            map_env(&[
                ("QMP_SOCKET", "/tmp/qmp.sock"),
                ("SELKIES_AUTH_USER", "selkies"),
                ("SELKIES_AUTH_PASSWORD", "super-secret-value"),
            ]),
            |_| Ok(vec![]),
        )
        .expect("valid config");
        assert!(cfg.auth_enabled());
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-value"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn stage2_feature_defaults_are_fail_closed_and_opt_ins_validate() {
        let def =
            Config::load_with_reader(map_env(&[("QMP_SOCKET", "/tmp/qmp.sock")]), |_| Ok(vec![]))
                .unwrap();
        assert_eq!(def.selkies_mode, SelkiesMode::WebSockets);
        assert!(!def.enable_dual_mode);
        assert!(!def.enable_shared);
        assert!(!def.enable_collab);
        assert!(def.viewonly_password.is_empty());
        assert_eq!(def.file_transfers, FileTransferMode::Both);
        assert_eq!(def.file_transfer_dir, "/transfer");
        assert!(def.enable_microphone);
        assert!(def.enable_webcam);
        assert!(def.enable_ui_tools);
        assert!(!def.enable_printing);
        assert!(!def.enable_multitouch);
        assert!(!def.enable_gamepad);
        assert_eq!(def.gamepad_profile, GamepadProfile::Xbox360);
        assert_eq!(def.gamepad_pci_bus, "sq-rp0");
        assert_eq!(def.gamepad_slots, 1);
        assert!(!def.enable_second_screen);
        assert!(!def.enable_raw_pointer);
        assert!(def.raw_pointer_pci_bus.is_empty());
        assert!(!def.qemu_dbus_resize);
        assert!(!def.qemu_dbus_clipboard);

        // Explicit opt-out of zero-config UI defaults.
        let opted_out = Config::load_with_reader(
            map_env(&[
                ("QMP_SOCKET", "/tmp/qmp.sock"),
                ("ENABLE_UI_TOOLS", "false"),
                ("ENABLE_MICROPHONE", "false"),
                ("ENABLE_WEBCAM", "false"),
                ("ENABLE_FILE_TRANSFERS", "none"),
            ]),
            |_| Ok(vec![]),
        )
        .unwrap();
        assert!(!opted_out.enable_ui_tools);
        assert!(!opted_out.enable_microphone);
        assert!(!opted_out.enable_webcam);
        assert_eq!(opted_out.file_transfers, FileTransferMode::None);

        // Opt-ins + viewonly password file redaction.
        let enabled = Config::load_with_reader(
            map_env(&[
                ("BACKEND", "rdp"),
                ("RDP_HOST", "vm-win"),
                ("SELKIES_MODE", "webrtc"),
                ("SELKIES_ENABLE_DUAL_MODE", "true"),
                ("SELKIES_ENABLE_SHARED", "1"),
                ("SELKIES_ENABLE_COLLAB", "yes"),
                (
                    "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE",
                    "/run/secrets/vo",
                ),
                ("ENABLE_FILE_TRANSFERS", "upload,download"),
                ("FILE_TRANSFER_DIR", "/transfer/win"),
                ("ENABLE_MICROPHONE", "1"),
                ("ENABLE_WEBCAM", "true"),
                ("ENABLE_PRINTING", "1"),
                ("ENABLE_MULTITOUCH", "1"),
                ("ENABLE_GAMEPAD", "1"),
                ("GAMEPAD_PROFILE", "windows-joystick"),
                ("QEMU_GAMEPAD_BUS", "pcie.0"),
                ("GAMEPAD_SLOTS", "2"),
                ("ENABLE_SECOND_SCREEN", "1"),
                ("ENABLE_RAW_POINTER", "true"),
                ("QEMU_RAW_POINTER_BUS", "sq-rp2"),
                ("QEMU_DBUS_RESIZE", "1"),
                ("QEMU_DBUS_CLIPBOARD", "true"),
            ]),
            |p| {
                assert_eq!(p, "/run/secrets/vo");
                Ok(b"viewonly-secret-pw\n".to_vec())
            },
        )
        .unwrap();
        assert_eq!(enabled.selkies_mode, SelkiesMode::WebRtc);
        assert!(enabled.enable_dual_mode);
        assert!(enabled.enable_shared);
        assert!(enabled.enable_collab);
        assert_eq!(enabled.viewonly_password, "viewonly-secret-pw");
        assert_eq!(enabled.file_transfers, FileTransferMode::Both);
        assert_eq!(enabled.file_transfers.as_str(), "upload,download");
        assert_eq!(enabled.file_transfer_dir, "/transfer/win");
        assert_eq!(
            enabled.vdagent_file_xfer_dir.as_deref(),
            Some("/transfer/win")
        );

        // Explicit VDAGENT_FILE_XFER_DIR must stay disabled when uploads are off.
        let dl_only = Config::load(map_env(&[
            ("QMP_SOCKET", "/run/qmp.sock"),
            ("ENABLE_FILE_TRANSFERS", "download"),
            ("VDAGENT_FILE_XFER_DIR", "/transfer/custom"),
        ]))
        .unwrap();
        assert_eq!(dl_only.vdagent_file_xfer_dir, None);

        let ul_override = Config::load(map_env(&[
            ("QMP_SOCKET", "/run/qmp.sock"),
            ("ENABLE_FILE_TRANSFERS", "upload"),
            ("VDAGENT_FILE_XFER_DIR", "/transfer/custom"),
        ]))
        .unwrap();
        assert_eq!(
            ul_override.vdagent_file_xfer_dir.as_deref(),
            Some("/transfer/custom")
        );
        assert!(enabled.enable_microphone);
        assert!(enabled.enable_webcam);
        assert!(enabled.enable_printing);
        assert!(enabled.enable_multitouch);
        assert!(enabled.enable_gamepad);
        assert_eq!(enabled.gamepad_profile, GamepadProfile::WindowsJoystick);
        assert_eq!(enabled.gamepad_pci_bus, "pcie.0");
        assert_eq!(enabled.gamepad_slots, 2);
        assert!(enabled.enable_second_screen);
        assert!(enabled.enable_raw_pointer);
        assert_eq!(enabled.raw_pointer_pci_bus, "sq-rp2");
        assert!(enabled.qemu_dbus_resize);
        assert!(enabled.qemu_dbus_clipboard);
        let dbg = format!("{enabled:?}");
        assert!(
            !dbg.contains("viewonly-secret-pw"),
            "Debug must redact viewonly_password"
        );
    }

    #[test]
    fn rejects_unsafe_file_transfer_dir() {
        for bad in [
            "/",
            "///",
            "/.",
            "relative/path",
            "/transfer/../etc",
            "/a,b",
        ] {
            assert!(
                validate_file_transfer_dir(bad).is_err(),
                "expected FILE_TRANSFER_DIR {bad:?} to be rejected"
            );
        }
        assert!(validate_file_transfer_dir("/transfer").is_ok());
        assert!(validate_file_transfer_dir("/var/lib/selkies/transfer").is_ok());
    }

    #[test]
    fn parses_qemu_refresh_pump_modes_and_rejects_invalid() {
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));
        let def = load(&[("QMP_SOCKET", "/run/shm/qmp.sock")]).unwrap();
        assert_eq!(def.refresh_pump_mode, RefreshPumpMode::Auto);

        let on = load(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("QEMU_REFRESH_PUMP", "on"),
        ])
        .unwrap();
        assert_eq!(on.refresh_pump_mode, RefreshPumpMode::On);

        let off = load(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("QEMU_REFRESH_PUMP", "off"),
        ])
        .unwrap();
        assert_eq!(off.refresh_pump_mode, RefreshPumpMode::Off);

        assert!(
            load(&[
                ("QMP_SOCKET", "/run/shm/qmp.sock"),
                ("QEMU_REFRESH_PUMP", "turbo"),
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_refresh_breathing_gap_with_default_and_bounds() {
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));
        let def = load(&[("QMP_SOCKET", "/run/shm/qmp.sock")]).unwrap();
        assert_eq!(
            def.refresh_breathing_gap_ms,
            DEFAULT_REFRESH_BREATHING_GAP_MS
        );
        assert_eq!(
            Duration::from_millis(DEFAULT_REFRESH_BREATHING_GAP_MS),
            crate::qmp::DEFAULT_BQL_BREATHING_GAP
        );
        assert_eq!(
            Duration::from_millis(MIN_REFRESH_BREATHING_GAP_MS),
            crate::qmp::MIN_BQL_BREATHING_GAP
        );
        assert_eq!(
            Duration::from_millis(MAX_REFRESH_BREATHING_GAP_MS),
            crate::qmp::MAX_BQL_BREATHING_GAP
        );

        for (raw, want) in [("4", 4), (" 16 ", 16), ("60", 60), ("250", 250), ("", 60)] {
            let cfg = load(&[
                ("QMP_SOCKET", "/run/shm/qmp.sock"),
                ("QEMU_REFRESH_BREATHING_GAP_MS", raw),
            ])
            .unwrap();
            assert_eq!(cfg.refresh_breathing_gap_ms, want, "raw={raw:?}");
        }
        for bad in ["0", "3", "251", "-5", "fast", "16ms"] {
            assert!(
                load(&[
                    ("QMP_SOCKET", "/run/shm/qmp.sock"),
                    ("QEMU_REFRESH_BREATHING_GAP_MS", bad),
                ])
                .is_err(),
                "expected QEMU_REFRESH_BREATHING_GAP_MS={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parses_usbredir_socket_and_device_and_rejects_invalid() {
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));
        let def = load(&[("QMP_SOCKET", "/run/shm/qmp.sock")]).unwrap();
        assert!(def.usbredir_socket.is_empty());
        assert_eq!(def.usbredir_device, UsbRedirDevice::Gamepad);

        for (raw, want) in [
            ("", UsbRedirDevice::Gamepad),
            ("gamepad", UsbRedirDevice::Gamepad),
            ("DS4", UsbRedirDevice::Gamepad),
            (" Mouse ", UsbRedirDevice::Mouse),
            ("webcam", UsbRedirDevice::Webcam),
            ("uvc", UsbRedirDevice::Webcam),
            ("all", UsbRedirDevice::All),
            ("COMPOSITE", UsbRedirDevice::All),
            ("keyboard", UsbRedirDevice::Keyboard),
            (" Tablet ", UsbRedirDevice::Tablet),
            ("hid", UsbRedirDevice::HidComposite),
            ("HID-COMPOSITE", UsbRedirDevice::HidComposite),
        ] {
            let cfg = load(&[
                ("QMP_SOCKET", "/run/shm/qmp.sock"),
                ("USBREDIR_SOCKET", " /run/shm/usbredir.sock "),
                ("USBREDIR_DEVICE", raw),
            ])
            .unwrap();
            assert_eq!(cfg.usbredir_device, want, "raw={raw:?}");
            assert_eq!(cfg.usbredir_socket, "/run/shm/usbredir.sock");
        }

        let multi = load(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("USBREDIR_SOCKET", "gamepad=/run/a.sock,mouse=/run/b.sock"),
        ])
        .unwrap();
        assert_eq!(
            multi.usbredir_socket,
            "gamepad=/run/a.sock,mouse=/run/b.sock"
        );

        for bad in ["joystick", "1", "gamepad,mouse"] {
            assert!(
                load(&[
                    ("QMP_SOCKET", "/run/shm/qmp.sock"),
                    ("USBREDIR_DEVICE", bad),
                ])
                .is_err(),
                "expected USBREDIR_DEVICE={bad:?} to be rejected"
            );
        }
        for bad in [
            "joystick=/run/a.sock",
            "gamepad=",
            "gamepad=/run/a.sock,gamepad=/run/b.sock",
            "all=/run/a.sock,mouse=/run/b.sock",
            "/run/a.sock,,",
        ] {
            assert!(
                load(&[
                    ("QMP_SOCKET", "/run/shm/qmp.sock"),
                    ("USBREDIR_SOCKET", bad),
                ])
                .is_err(),
                "expected USBREDIR_SOCKET={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn usbredir_input_socket_is_optional_trimmed_and_validated() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));

        assert_eq!(load(&[qmp]).unwrap().usbredir_input_socket, None);
        assert_eq!(
            load(&[qmp, ("USBREDIR_INPUT_SOCKET", "  ")])
                .unwrap()
                .usbredir_input_socket,
            None
        );
        assert_eq!(
            load(&[qmp, ("USBREDIR_INPUT_SOCKET", " /run/vmshare/hid.sock ")])
                .unwrap()
                .usbredir_input_socket,
            Some(PathBuf::from("/run/vmshare/hid.sock"))
        );
        assert!(
            load(&[qmp, ("USBREDIR_INPUT_SOCKET", "/bad\0path")]).is_err(),
            "NUL-containing socket paths must be rejected"
        );
    }

    #[test]
    fn parses_usbredir_live_bridge_sources_and_selkies_webcam_discovery() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));

        let defaults = load(&[qmp]).unwrap();
        assert_eq!(
            defaults.usbredir_webcam_source,
            "/tmp/selkies-runtime/selkies_webcam0.sock"
        );
        assert!(defaults.usbredir_rumble_socket.is_empty());

        let opted_out = load(&[qmp, ("ENABLE_WEBCAM", "0")]).unwrap();
        assert!(opted_out.usbredir_webcam_source.is_empty());

        let explicit = load(&[
            qmp,
            ("USBREDIR_SOCKET", "webcam=/run/qemu-webcam.sock"),
            ("USBREDIR_WEBCAM_SOURCE", " /run/live.mjpeg "),
            ("USBREDIR_RUMBLE_SOCKET", " /run/rumble.sock "),
        ])
        .unwrap();
        assert_eq!(explicit.usbredir_webcam_source, "/run/live.mjpeg");
        assert_eq!(explicit.usbredir_rumble_socket, "/run/rumble.sock");

        let discovered = load(&[
            qmp,
            ("ENABLE_WEBCAM", "1"),
            ("XDG_RUNTIME_DIR", "/run/selkies"),
        ])
        .unwrap();
        assert_eq!(
            discovered.usbredir_webcam_source,
            "/run/selkies/selkies_webcam0.sock"
        );

        let custom = load(&[
            qmp,
            ("ENABLE_WEBCAM", "1"),
            ("SELKIES_WEBCAM_SOCKET_PATH", "/run/custom-camera"),
        ])
        .unwrap();
        assert_eq!(
            custom.usbredir_webcam_source,
            "/run/custom-camera/selkies_webcam0.sock"
        );
    }

    #[test]
    fn automation_is_fail_closed_and_redacts_tokens() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));

        let defaults = load(&[qmp]).unwrap();
        assert_eq!(defaults.automation_socket, None);
        assert_eq!(defaults.automation_listen, None);
        assert_eq!(defaults.automation_token, None);
        assert!(!defaults.automation_allow_remote);
        assert!(!defaults.automation_enable_serial);
        assert_eq!(defaults.automation_ocr_model_dir, None);
        assert!(!defaults.automation_enabled());

        // Fail-closed: AUTOMATION_ENABLE_SERIAL=true without AUTOMATION_TOKEN must fail.
        assert!(
            load(&[qmp, ("AUTOMATION_ENABLE_SERIAL", "true")])
                .unwrap_err()
                .contains("AUTOMATION_TOKEN")
        );
        let serial_ok = load(&[
            qmp,
            ("AUTOMATION_ENABLE_SERIAL", "true"),
            ("AUTOMATION_TOKEN", "serial-secret"),
        ])
        .unwrap();
        assert!(serial_ok.automation_enable_serial);

        let with_ocr =
            load(&[qmp, ("AUTOMATION_OCR_MODEL_DIR", "/opt/selkies/models/ocr")]).unwrap();
        assert_eq!(
            with_ocr.automation_ocr_model_dir.as_deref(),
            Some(Path::new("/opt/selkies/models/ocr"))
        );
        assert!(load(&[qmp, ("AUTOMATION_OCR_MODEL_DIR", "relative/ocr")]).is_err());

        for (key, value) in [
            ("AUTOMATION_LISTEN", "127.0.0.1:9090"),
            ("AUTOMATION_LISTEN", "[::1]:9090"),
            ("AUTOMATION_LISTEN", "localhost:9090"),
        ] {
            let cfg = load(&[qmp, (key, value), ("AUTOMATION_TOKEN", "secret-token")]).unwrap();
            assert!(cfg.automation_enabled());
            let debug = format!("{cfg:?}");
            assert!(!debug.contains("secret-token"));
            assert!(debug.contains("automation_token: Some(\"<redacted>\")"));
        }

        let unix = load(&[qmp, ("AUTOMATION_SOCKET", " /run/vmshare/automation.sock ")]).unwrap();
        assert_eq!(
            unix.automation_socket,
            Some(PathBuf::from("/run/vmshare/automation.sock"))
        );
        assert!(
            load(&[qmp, ("AUTOMATION_SOCKET", "")])
                .unwrap()
                .automation_socket
                .is_none()
        );
        assert!(load(&[qmp, ("AUTOMATION_SOCKET", "/bad\0path")]).is_err());

        for pairs in [
            vec![qmp, ("AUTOMATION_LISTEN", "127.0.0.1:9090")],
            vec![
                qmp,
                ("AUTOMATION_LISTEN", "127.0.0.1:9090"),
                ("AUTOMATION_TOKEN", " "),
            ],
            vec![
                qmp,
                ("AUTOMATION_LISTEN", "0.0.0.0:9090"),
                ("AUTOMATION_TOKEN", "token"),
            ],
            vec![
                qmp,
                ("AUTOMATION_LISTEN", "203.0.113.5:9090"),
                ("AUTOMATION_TOKEN", "token"),
            ],
            vec![
                qmp,
                ("AUTOMATION_LISTEN", "example.com:9090"),
                ("AUTOMATION_TOKEN", "token"),
            ],
        ] {
            assert!(load(&pairs).is_err(), "expected {pairs:?} to be rejected");
        }

        assert!(
            load(&[
                qmp,
                ("AUTOMATION_LISTEN", "0.0.0.0:9090"),
                ("AUTOMATION_TOKEN", "short-token"),
                ("AUTOMATION_ALLOW_REMOTE", "1"),
            ])
            .is_err(),
            "remote automation bind must reject tokens shorter than 16 bytes"
        );
        let remote = load(&[
            qmp,
            ("AUTOMATION_LISTEN", "0.0.0.0:9090"),
            ("AUTOMATION_TOKEN", "0123456789abcdef"),
            ("AUTOMATION_ALLOW_REMOTE", "1"),
        ])
        .unwrap();
        assert!(remote.automation_allow_remote);
        // BACKEND=rdp permits automation under RDP_DISPLAY_SERVER=x11 and fails closed on wayland.
        let rdp_x11 = load(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm.example.com"),
            ("RDP_DISPLAY_SERVER", "x11"),
            ("AUTOMATION_SOCKET", "/run/automation.sock"),
        ])
        .unwrap();
        assert!(rdp_x11.automation_enabled());
        assert!(
            load(&[
                ("BACKEND", "rdp"),
                ("RDP_HOST", "vm.example.com"),
                ("RDP_DISPLAY_SERVER", "wayland"),
                ("AUTOMATION_SOCKET", "/run/automation.sock"),
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_fastframe_env_and_rejects_invalid() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let load =
            |pairs: &[(&str, &str)]| Config::load_with_reader(map_env(pairs), |_| Ok(Vec::new()));

        // Defaults: disabled, 1 ms poll, 64 MiB cap.
        let def = load(&[qmp]).unwrap();
        assert!(def.fastframe_listen.is_empty());
        assert!(def.fastframe_shm_path.is_empty());
        assert!(!def.fastframe_enabled());
        assert_eq!(def.fastframe_shm_poll_ms, 1);
        assert_eq!(def.fastframe_max_frame_bytes, 64 * 1024 * 1024);
        assert!(!def.fastframe_config().is_enabled());

        let cfg = load(&[
            qmp,
            ("FASTFRAME_LISTEN", " 0.0.0.0:9001 "),
            ("FASTFRAME_SHM_PATH", " /dev/shm/looking-glass "),
            ("FASTFRAME_SHM_POLL_MS", "4"),
            ("FASTFRAME_MAX_FRAME_BYTES", "1048576"),
        ])
        .unwrap();
        assert_eq!(cfg.fastframe_listen, "0.0.0.0:9001");
        assert_eq!(cfg.fastframe_shm_path, "/dev/shm/looking-glass");
        assert!(cfg.fastframe_enabled());
        let ff = cfg.fastframe_config();
        assert_eq!(ff.listen_addr.as_deref(), Some("0.0.0.0:9001"));
        assert_eq!(
            ff.shm_path.as_deref(),
            Some(std::path::Path::new("/dev/shm/looking-glass"))
        );
        assert_eq!(ff.shm_poll_interval, std::time::Duration::from_millis(4));
        assert_eq!(ff.max_frame_bytes, 1024 * 1024);

        // Either transport alone enables FastFrame.
        assert!(
            load(&[qmp, ("FASTFRAME_SHM_PATH", "/dev/shm/ff")])
                .unwrap()
                .fastframe_enabled()
        );
        for ok in [
            "127.0.0.1:9001",
            "[::1]:9001",
            "localhost:9001",
            "ff-host:65535",
        ] {
            let cfg = load(&[qmp, ("FASTFRAME_LISTEN", ok)]).unwrap();
            assert_eq!(cfg.fastframe_listen, ok);
            assert!(cfg.fastframe_enabled());
        }

        // Poll cadence clamps into 1..=100.
        for (raw, want) in [("0", 1), ("1", 1), ("100", 100), ("5000", 100)] {
            let cfg = load(&[qmp, ("FASTFRAME_SHM_POLL_MS", raw)]).unwrap();
            assert_eq!(cfg.fastframe_shm_poll_ms, want, "raw={raw:?}");
        }

        let rejects: &[(&str, &str)] = &[
            ("FASTFRAME_LISTEN", "9001"),
            ("FASTFRAME_LISTEN", ":9001"),
            ("FASTFRAME_LISTEN", "0.0.0.0:0"),
            ("FASTFRAME_LISTEN", "0.0.0.0:70000"),
            ("FASTFRAME_LISTEN", "0.0.0.0:port"),
            ("FASTFRAME_LISTEN", "::1:9001"),
            ("FASTFRAME_LISTEN", "bad host:9001"),
            ("FASTFRAME_SHM_POLL_MS", "-1"),
            ("FASTFRAME_SHM_POLL_MS", "fast"),
            ("FASTFRAME_MAX_FRAME_BYTES", "1048575"),
            ("FASTFRAME_MAX_FRAME_BYTES", "67108865"),
            ("FASTFRAME_MAX_FRAME_BYTES", "64MiB"),
        ];
        for &(key, bad) in rejects {
            assert!(
                load(&[qmp, (key, bad)]).is_err(),
                "expected {key}={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn parses_rdp_stealth_names_and_usb_profile_precedence() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let profile_json = br#"{
            "vendor_id": "0x046d",
            "product_id": 50475,
            "manufacturer": "Logitech",
            "product": "USB Receiver",
            "serial": "none",
            "hid-composite": {
                "product": "Logitech Unifying",
                "serial": "random"
            }
        }"#;
        let cfg = Config::load_with_reader(
            map_env(&[
                qmp,
                ("USBREDIR_PROFILE_FILE", "/etc/selkies/usb.json"),
                ("USBREDIR_PRODUCT", "Env Override Receiver"),
                ("RDP_PRINTER_NAME", "Brother_HL-L2350DW"),
                ("RDP_DRIVE_NAME", "Docs"),
                ("RDP_CLIENT_HOSTNAME", "DESKTOP-42"),
            ]),
            |path| {
                assert_eq!(path, "/etc/selkies/usb.json");
                Ok(profile_json.to_vec())
            },
        )
        .unwrap();

        assert_eq!(cfg.rdp_printer_name, "Brother_HL-L2350DW");
        assert_eq!(cfg.rdp_drive_name, "Docs");
        assert_eq!(cfg.rdp_client_hostname, "DESKTOP-42");

        // Precedence: env > per-device JSON > top-level JSON.
        let hid = cfg.usbredir_profile.resolve(UsbRedirDevice::HidComposite);
        assert_eq!(hid.vendor_id, Some(0x046d));
        assert_eq!(hid.product_id, Some(0xc52b));
        assert_eq!(hid.manufacturer.as_deref(), Some("Logitech"));
        assert_eq!(hid.product.as_deref(), Some("Env Override Receiver"));
        assert_eq!(hid.serial.as_deref(), Some("random"));

        let mouse = cfg.usbredir_profile.resolve(UsbRedirDevice::Mouse);
        assert_eq!(mouse.vendor_id, Some(0x046d));
        assert_eq!(mouse.serial.as_deref(), Some(""));

        // Strict validation rejects bad USB IDs, unknown JSON fields, and invalid RDP names.
        for &(key, bad) in &[
            ("USBREDIR_VENDOR_ID", "0x0000"),
            ("USBREDIR_VENDOR_ID", "0xFFFF"),
            ("USBREDIR_PRODUCT_ID", "nothex"),
            ("RDP_PRINTER_NAME", "HP LaserJet"),
            ("RDP_PRINTER_NAME", "HP,LaserJet"),
            ("RDP_DRIVE_NAME", "Bad/Drive"),
            ("RDP_CLIENT_HOSTNAME", "WAYTOOLONGHOSTNAME"),
            ("RDP_CLIENT_HOSTNAME", "bad_name"),
        ] {
            assert!(
                Config::load_with_reader(map_env(&[qmp, (key, bad)]), |_| Ok(Vec::new())).is_err(),
                "expected {key}={bad:?} to fail validation"
            );
        }
        assert!(parse_usb_profile_json(r#"{"unknown_field": 1}"#).is_err());
    }

    #[test]
    fn rejects_invalid_auth_and_rdp_credential_characters() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");

        // SELKIES_AUTH_USER rejects ':', CR, LF, NUL.
        for bad_user in ["alice:bob", "alice\rbob", "alice\nbob", "alice\0bob"] {
            assert!(
                Config::load_with_reader(
                    map_env(&[
                        qmp,
                        ("SELKIES_AUTH_USER", bad_user),
                        ("SELKIES_AUTH_PASSWORD", "secret"),
                    ]),
                    |_| Ok(Vec::new()),
                )
                .is_err(),
                "expected SELKIES_AUTH_USER={bad_user:?} to be rejected"
            );
        }
        // SELKIES_AUTH_PASSWORD allows ':' (RFC 7617) but rejects CR/LF/NUL.
        assert!(
            Config::load_with_reader(
                map_env(&[
                    qmp,
                    ("SELKIES_AUTH_USER", "alice"),
                    ("SELKIES_AUTH_PASSWORD", "p:ssword"),
                ]),
                |_| Ok(Vec::new()),
            )
            .is_ok()
        );
        for bad_pass in ["sec\rret", "sec\nret", "sec\0ret"] {
            assert!(
                Config::load_with_reader(
                    map_env(&[
                        qmp,
                        ("SELKIES_AUTH_USER", "alice"),
                        ("SELKIES_AUTH_PASSWORD", bad_pass),
                    ]),
                    |_| Ok(Vec::new()),
                )
                .is_err()
            );
        }

        // RDP_PASSWORD rejects CR/LF/NUL (prevents /from-stdin injection).
        for bad_rdp_pw in ["pw\nYES", "pw\rYES", "pw\0YES"] {
            assert!(
                Config::load_with_reader(
                    map_env(&[("BACKEND", "rdp"), ("RDP_PASSWORD", bad_rdp_pw)]),
                    |_| Ok(Vec::new()),
                )
                .is_err()
            );
        }

        // RDP_HOST rejects whitespace, '/', NUL.
        for bad_host in ["10.0.0.1 /u:evil", "10.0.0.1/path", "10.0.0.1\0"] {
            assert!(
                Config::load_with_reader(
                    map_env(&[("BACKEND", "rdp"), ("RDP_HOST", bad_host)]),
                    |_| Ok(Vec::new()),
                )
                .is_err()
            );
        }

        // RDP_USER rejects CR/LF/NUL.
        for bad_rdp_user in ["admin\n", "admin\r", "admin\0"] {
            assert!(
                Config::load_with_reader(
                    map_env(&[("BACKEND", "rdp"), ("RDP_USER", bad_rdp_user)]),
                    |_| Ok(Vec::new()),
                )
                .is_err()
            );
        }

        // AUTOMATION_INPUT_STYLE defaults to Deterministic, accepts human/DETERMINISTIC, rejects invalid.
        let def = Config::load_with_reader(map_env(&[qmp]), |_| Ok(Vec::new())).unwrap();
        assert_eq!(
            def.automation_input_style,
            crate::human_input::InputStyle::Deterministic
        );
        let human =
            Config::load_with_reader(map_env(&[qmp, ("AUTOMATION_INPUT_STYLE", "HUMAN")]), |_| {
                Ok(Vec::new())
            })
            .unwrap();
        assert_eq!(
            human.automation_input_style,
            crate::human_input::InputStyle::Human
        );
        assert!(
            Config::load_with_reader(
                map_env(&[qmp, ("AUTOMATION_INPUT_STYLE", "turbo")]),
                |_| Ok(Vec::new()),
            )
            .is_err()
        );
    }

    #[test]
    fn ui_tools_auth_and_rdp_resize_parsing_and_validation() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");

        // Defaults: UI_TOOLS_AUTH=bearer, RDP_RESIZE=true, ENABLE_UI_TOOLS=true.
        let def = Config::load_with_reader(map_env(&[qmp]), |_| Ok(Vec::new())).unwrap();
        assert_eq!(def.ui_tools_auth, UiToolsAuthMode::Bearer);
        assert!(def.rdp_resize);
        assert!(def.enable_ui_tools);

        // UI_TOOLS_AUTH=basic parses case-insensitively; invalid values fail.
        let basic = Config::load_with_reader(map_env(&[qmp, ("UI_TOOLS_AUTH", "BASIC")]), |_| {
            Ok(Vec::new())
        })
        .unwrap();
        assert_eq!(basic.ui_tools_auth, UiToolsAuthMode::Basic);
        assert!(
            Config::load_with_reader(map_env(&[qmp, ("UI_TOOLS_AUTH", "cookie")]), |_| Ok(
                Vec::new()
            ),)
            .is_err()
        );

        // RDP_RESIZE=0 / false disables dynamic resize on RDP; invalid fails.
        for off in ["0", "false", "no"] {
            let rdp = Config::load_with_reader(
                map_env(&[
                    ("BACKEND", "rdp"),
                    ("RDP_HOST", "10.0.0.5"),
                    ("RDP_RESIZE", off),
                ]),
                |_| Ok(Vec::new()),
            )
            .unwrap();
            assert!(!rdp.rdp_resize, "RDP_RESIZE={off} should be false");
        }
        assert!(
            Config::load_with_reader(
                map_env(&[("BACKEND", "rdp"), ("RDP_RESIZE", "maybe")]),
                |_| Ok(Vec::new()),
            )
            .is_err()
        );

        // `:9090` automation server STILL requires AUTOMATION_TOKEN even with UI_TOOLS_AUTH=basic.
        assert!(
            Config::load_with_reader(
                map_env(&[
                    qmp,
                    ("UI_TOOLS_AUTH", "basic"),
                    ("SELKIES_AUTH_USER", "admin"),
                    ("SELKIES_AUTH_PASSWORD", "secret"),
                    ("AUTOMATION_LISTEN", "127.0.0.1:9090"),
                ]),
                |_| Ok(Vec::new()),
            )
            .is_err()
        );
        // `:8080`-only Basic auth with UI_TOOLS_AUTH=basic permits checkpoints/serial without exposing AUTOMATION_TOKEN.
        let ui_only = Config::load_with_reader(
            map_env(&[
                qmp,
                ("UI_TOOLS_AUTH", "basic"),
                ("SELKIES_AUTH_USER", "admin"),
                ("SELKIES_AUTH_PASSWORD", "secret"),
                ("AUTOMATION_ENABLE_SERIAL", "true"),
                ("CHECKPOINTS_ENABLED", "true"),
            ]),
            |_| Ok(Vec::new()),
        )
        .unwrap();
        assert!(ui_only.automation_enable_serial);
        assert!(ui_only.checkpoints_enabled);
        // Without Basic auth configured, UI_TOOLS_AUTH=basic remains fail-closed.
        assert!(
            Config::load_with_reader(
                map_env(&[
                    qmp,
                    ("UI_TOOLS_AUTH", "basic"),
                    ("AUTOMATION_ENABLE_SERIAL", "true"),
                ]),
                |_| Ok(Vec::new()),
            )
            .is_err()
        );
    }

    #[test]
    fn qga_socket_env_parsing_accepts_path_ignores_empty_and_rejects_nul() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        let unset = Config::load(map_env(&[qmp])).unwrap();
        assert_eq!(unset.qga_socket, None);

        let empty = Config::load(map_env(&[qmp, ("QGA_SOCKET", "   ")])).unwrap();
        assert_eq!(empty.qga_socket, None);

        let set = Config::load(map_env(&[qmp, ("QGA_SOCKET", "/run/shm/qga.sock")])).unwrap();
        assert_eq!(set.qga_socket, Some(PathBuf::from("/run/shm/qga.sock")));

        assert!(Config::load(map_env(&[qmp, ("QGA_SOCKET", "/run/shm/\0bad.sock")])).is_err());
    }

    #[test]
    fn media_dir_env_parsing_accepts_list_and_rejects_unsafe_paths() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        assert!(Config::load(map_env(&[qmp])).unwrap().media_dirs.is_empty());
        assert!(
            Config::load(map_env(&[qmp, ("MEDIA_DIR", "  ")]))
                .unwrap()
                .media_dirs
                .is_empty()
        );
        let single = Config::load(map_env(&[qmp, ("MEDIA_DIR", "/srv/isos")])).unwrap();
        assert_eq!(single.media_dirs, vec![PathBuf::from("/srv/isos")]);

        let multi = Config::load(map_env(&[
            qmp,
            ("MEDIA_DIR", "/srv/isos:/var/lib/media/cdroms"),
        ]))
        .unwrap();
        assert_eq!(
            multi.media_dirs,
            vec![
                PathBuf::from("/srv/isos"),
                PathBuf::from("/var/lib/media/cdroms"),
            ]
        );

        for bad in ["/", "/srv/../etc", "relative/isos", "/srv/isos\0bad"] {
            assert!(
                Config::load(map_env(&[qmp, ("MEDIA_DIR", bad)])).is_err(),
                "expected MEDIA_DIR {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn guest_os_env_parsing_accepts_known_os_auto_and_rejects_invalid() {
        let qmp = ("QMP_SOCKET", "/run/shm/qmp.sock");
        assert_eq!(Config::load(map_env(&[qmp])).unwrap().guest_os, None);
        assert_eq!(
            Config::load(map_env(&[qmp, ("GUEST_OS", "auto")]))
                .unwrap()
                .guest_os,
            None
        );
        assert_eq!(
            Config::load(map_env(&[qmp, ("GUEST_OS", "Windows")]))
                .unwrap()
                .guest_os
                .as_deref(),
            Some("windows")
        );
        assert_eq!(
            Config::load(map_env(&[qmp, ("GUEST_OS", "macOS")]))
                .unwrap()
                .guest_os
                .as_deref(),
            Some("macos")
        );
        assert_eq!(
            Config::load(map_env(&[qmp, ("GUEST_OS", "linux")]))
                .unwrap()
                .guest_os
                .as_deref(),
            Some("linux")
        );
        assert!(Config::load(map_env(&[qmp, ("GUEST_OS", "solaris")])).is_err());

        // IDLE_KEEPALIVE_SECS: 0 = off, non-zero clamped to 30..=3600.
        assert_eq!(
            Config::load(map_env(&[qmp])).unwrap().idle_keepalive_secs,
            0
        );
        assert_eq!(
            Config::load(map_env(&[qmp, ("IDLE_KEEPALIVE_SECS", "5")]))
                .unwrap()
                .idle_keepalive_secs,
            30
        );
        assert_eq!(
            Config::load(map_env(&[qmp, ("IDLE_KEEPALIVE_SECS", "180")]))
                .unwrap()
                .idle_keepalive_secs,
            180
        );
        assert_eq!(
            Config::load(map_env(&[qmp, ("IDLE_KEEPALIVE_SECS", "99999")]))
                .unwrap()
                .idle_keepalive_secs,
            3600
        );
    }

    #[test]
    fn backend_x11_config_parsing_display_defaults_and_automation() {
        // Default BACKEND=x11 requires neither QMP_SOCKET nor RDP_HOST and defaults DISPLAY to :1.
        let def = Config::load(map_env(&[("BACKEND", "x11")])).expect("default x11 config");
        assert_eq!(def.backend, Backend::X11);
        assert_eq!(def.backend.as_str(), "x11");
        assert_eq!(def.display_num, ":1");
        assert!(!def.uses_wayland());
        assert!(!def.enable_webcam);

        // Reads DISPLAY when DISPLAY_NUM is unset (including screen suffix :7.0).
        let from_display = Config::load(map_env(&[("BACKEND", "x11"), ("DISPLAY", ":42")]))
            .expect("x11 DISPLAY=:42");
        assert_eq!(from_display.display_num, ":42");
        let with_screen = Config::load(map_env(&[("BACKEND", "x11"), ("DISPLAY", ":7.0")]))
            .expect("x11 DISPLAY=:7.0");
        assert_eq!(with_screen.display_num, ":7.0");

        // Explicit DISPLAY_NUM (or --display CLI override) takes precedence over DISPLAY.
        let override_num = Config::load(map_env(&[
            ("BACKEND", "x11"),
            ("DISPLAY", ":42"),
            ("DISPLAY_NUM", ":12"),
        ]))
        .expect("x11 DISPLAY_NUM override");
        assert_eq!(override_num.display_num, ":12");

        // Invalid DISPLAY rejected cleanly.
        assert!(Config::load(map_env(&[("BACKEND", "x11"), ("DISPLAY", "127.0.0.1:0")])).is_err());

        // Automation plane (TCP + UDS) and builtin console enabled cleanly without QEMU/RDP.
        let auto_cfg = Config::load(map_env(&[
            ("BACKEND", "x11"),
            ("DISPLAY", ":1"),
            ("AUTOMATION_LISTEN", "127.0.0.1:9090"),
            ("AUTOMATION_TOKEN", "x11-secret-token"),
            ("AUTOMATION_SOCKET", "/tmp/x11-auto.sock"),
            ("UI_MODE", "builtin"),
        ]))
        .expect("x11 with full automation");
        assert!(auto_cfg.automation_enabled());
        assert_eq!(auto_cfg.ui_mode, UiMode::Builtin);
    }
}
