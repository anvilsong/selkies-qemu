//! Supervision for PulseAudio, Selkies 2.3.1 (embedded Smithay Wayland or X11),
//! optional XLibre `Xvfb`, and the `/proc/net/tcp{,6}` active viewer counter.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{Level, debug, error, info, warn};

use crate::config::{Backend, Config, DEFAULT_SELKIES_ENCODER, normalize_selkies_encoder};
use crate::dbus::audio::{PULSE_PRIME_SILENCE_BYTES, pacat_args};
use crate::types::ViewerCountFn;

pub const DEFAULT_SELKIES_BIN: &str = "/usr/local/bin/selkies";
/// Default `SELKIES_RATE_CONTROL_MODE` matching `bp-linux-webtop`: starts in
/// CRF (unlocking Video CRF & Paint-Overs immediately) while allowing CBR too.
pub const DEFAULT_SELKIES_RATE_CONTROL_MODE: &str = "crf,cbr";
/// Default `SELKIES_AUDIO_FRAME_DURATION_MS` (`5` ms Opus frames — halves
/// packetization latency from `10 ms` while preserving clean integer WebRTC
/// `a=ptime:5` and avoiding `2.5 ms`'s integer truncation).
pub const DEFAULT_SELKIES_AUDIO_FRAME_DURATION_MS: &str = "5";
pub const PULSE_SOCK: &str = "/tmp/pulse-native";
pub const PULSE_SINK_NAME: &str = "sq_audio";
pub const PULSE_MIC_SINK_NAME: &str = "input";
pub const PULSE_MIC_SOURCE_NAME: &str = "SelkiesVirtualMic";
pub const PRINT_SPOOL_DIR: &str = "/tmp/selkies-print";
pub const SELKIES_V4L2_INTERPOSER: &str =
    "/opt/selkies/lib/selkies/preload/selkies_v4l2_interposer.so";

/// Xlib-valid 1x1 transparent cursor bitmap installed on the Xvfb root window
/// in X11 fallback mode so no static X cursor overlays the guest pointer.
const EMPTY_CURSOR_XBM: &str = "#define e_width 1\n\
#define e_height 1\n\
#define e_x_hot 0\n\
#define e_y_hot 0\n\
static unsigned char e_bits[] = {\n\
   0x00 };\n";

/// Returns a cached active-viewer counter reading `/proc/net/tcp` and
/// `/proc/net/tcp6` (500 ms TTL) to count `ESTABLISHED` connections on `port`.
pub fn active_viewers_fn(port: u16) -> ViewerCountFn {
    let counter = Arc::new(Mutex::new(TcpPeerCounter::new(port)));
    Arc::new(move || counter.lock().map(|mut c| c.count()).unwrap_or_default())
}

/// Returns a cross-platform viewer counter backed by an atomic subscriber count
/// (used in `UI_MODE=builtin` where Linux `/proc/net/tcp` is absent).
pub fn atomic_viewers_fn(subscriber_count: Arc<std::sync::atomic::AtomicUsize>) -> ViewerCountFn {
    Arc::new(move || subscriber_count.load(std::sync::atomic::Ordering::Acquire))
}

struct TcpPeerCounter {
    port: u16,
    ttl: Duration,
    last_checked: Option<Instant>,
    cached: usize,
}

impl TcpPeerCounter {
    fn new(port: u16) -> Self {
        Self {
            port,
            ttl: Duration::from_millis(500),
            last_checked: None,
            cached: 0,
        }
    }

    fn count(&mut self) -> usize {
        let now = Instant::now();
        if let Some(at) = self.last_checked
            && now.duration_since(at) < self.ttl
        {
            return self.cached;
        }
        let mut total = 0usize;
        for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
            if let Ok(content) = fs::read_to_string(path) {
                total += count_established(&content, self.port);
            }
        }
        self.last_checked = Some(now);
        self.cached = total;
        total
    }
}

/// Parses a Linux `/proc/net/tcp{,6}` table and counts entries whose local port
/// matches `port` and whose TCP state is `01` (`TCP_ESTABLISHED`).
pub(crate) fn count_established(table: &str, port: u16) -> usize {
    let want = format!("{port:04X}");
    let mut n = 0usize;
    for line in table.lines() {
        let mut fields = line.split_whitespace();
        let Some(_sl) = fields.next() else { continue };
        let Some(local) = fields.next() else { continue };
        let Some(_rem) = fields.next() else { continue };
        let Some(state) = fields.next() else { continue };
        if state != "01" {
            continue;
        }
        if let Some((_, hex_port)) = local.split_once(':')
            && hex_port.eq_ignore_ascii_case(&want)
        {
            n += 1;
        }
    }
    n
}

/// Blocks until the anonymous PulseAudio Unix socket answers `pactl info` (up
/// to 10 s), or until `shutdown` triggers.
pub async fn wait_pulse_ready(shutdown: &mut watch::Receiver<bool>) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if *shutdown.borrow() {
            return Err("shutdown requested".to_string());
        }
        let ok = Command::new("pactl")
            .args(["-s", &format!("unix:{PULSE_SOCK}"), "info"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("pulseaudio did not become ready at {PULSE_SOCK}"));
        }
        if !sleep_or_shutdown(Duration::from_millis(200), shutdown).await {
            return Err("shutdown requested".to_string());
        }
    }
}

/// Supervises PulseAudio, optional XLibre `Xvfb` (only when `!cfg.uses_wayland()`),
/// and Selkies 2.3.1 until `shutdown` becomes `true`.
pub async fn run_selkies_stack(
    cfg: &Config,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    if crate::mobile_console::should_use_builtin_console(cfg) {
        info!(
            ui_mode = %cfg.ui_mode,
            "skipping external selkies/pulseaudio/Xvfb stack (built-in console active)"
        );
        wait_shutdown(&mut shutdown).await;
        return Ok(());
    }
    if cfg.uses_wayland() || cfg.enable_printing || cfg.enable_webcam || cfg.enable_gamepad {
        // Bundled cupsd drops privileges to user `lp` to execute
        // `$XDG_RUNTIME_DIR/selkies-cups/bin/backend/selkies`, requiring
        // traverse (+x, 0711) on XDG_RUNTIME_DIR when printing is enabled.
        let mode = if cfg.enable_printing { 0o711 } else { 0o700 };
        ensure_runtime_dir(&cfg.wayland_runtime_dir, mode)?;
    }
    if cfg.enable_printing {
        ensure_print_spool_dir(Path::new(PRINT_SPOOL_DIR))?;
    }
    if cfg.file_transfers.is_enabled() {
        fs::create_dir_all(&cfg.file_transfer_dir)
            .map_err(|e| format!("create FILE_TRANSFER_DIR {:?}: {e}", cfg.file_transfer_dir))?;
    }

    let enable_mic = cfg.enable_microphone;
    let pulse_shutdown = shutdown.clone();
    let pulse_task = tokio::spawn(async move {
        supervise_pulseaudio(enable_mic, pulse_shutdown).await;
    });

    // On Backend::DBus, `run_pacat_sink` keeps `sq_audio` eagerly primed at 4 ms
    // configured latency. On Backend::Rdp (where `xfreerdp3` opens/closes audio
    // streams dynamically), keep a zero-CPU idle `pacat` pinner attached to
    // `sq_audio` so `module-null-sink` never falls back to IDLE's 2-second
    // virtual-clock lookahead trap.
    let pinner_task = if cfg.backend == Backend::Rdp {
        let pinner_shutdown = shutdown.clone();
        Some(tokio::spawn(async move {
            supervise_pulse_sink_pinner(pinner_shutdown).await;
        }))
    } else {
        None
    };

    let xvfb_task = if !cfg.uses_wayland() && cfg.backend != Backend::X11 {
        let xvfb_cfg = cfg.clone();
        let xvfb_shutdown = shutdown.clone();
        Some(tokio::spawn(async move {
            supervise_xvfb(&xvfb_cfg, true, xvfb_shutdown).await;
        }))
    } else {
        None
    };

    supervise_selkies(cfg, shutdown).await;

    let _ = pulse_task.await;
    if let Some(t) = pinner_task {
        let _ = t.await;
    }
    if let Some(t) = xvfb_task {
        let _ = t.await;
    }
    Ok(())
}

fn ensure_runtime_dir(dir: &str, mode: u32) -> Result<(), String> {
    let path = Path::new(dir);
    fs::create_dir_all(path).map_err(|e| format!("create XDG_RUNTIME_DIR {dir:?}: {e}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {mode:04o} XDG_RUNTIME_DIR {dir:?}: {e}"))?;
    Ok(())
}

/// Safely creates and sets sticky `0o1777` permissions on the print spool
/// directory, refusing symlinks or non-directories at the target path.
pub(crate) fn ensure_print_spool_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "PRINT_SPOOL_DIR {path:?} must not be a symbolic link"
                ));
            }
            if !meta.file_type().is_dir() {
                return Err(format!("PRINT_SPOOL_DIR {path:?} must be a directory"));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .map_err(|e| format!("create PRINT_SPOOL_DIR {path:?}: {e}"))?;
        }
        Err(e) => {
            return Err(format!("stat PRINT_SPOOL_DIR {path:?}: {e}"));
        }
    }
    // Re-check immediately before chmod to narrow any race.
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("stat PRINT_SPOOL_DIR {path:?}: {e}"))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(format!("PRINT_SPOOL_DIR {path:?} must be a real directory"));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o1777))
        .map_err(|e| format!("chmod 1777 PRINT_SPOOL_DIR {path:?}: {e}"))?;
    Ok(())
}

pub(crate) fn display_unix_socket(display: &str) -> PathBuf {
    let num = display.strip_prefix(':').unwrap_or(display);
    let num = num.split('.').next().unwrap_or(num);
    PathBuf::from(format!("/tmp/.X11-unix/X{num}"))
}

pub(crate) fn wayland_socket_path(cfg: &Config) -> PathBuf {
    Path::new(&cfg.wayland_runtime_dir).join(&cfg.wayland_socket)
}

pub(crate) fn cups_socket_path(cfg: &Config) -> PathBuf {
    Path::new(&cfg.wayland_runtime_dir)
        .join("selkies-cups")
        .join("cups.sock")
}

pub(crate) fn wayland_socket_index(socket_name: &str) -> String {
    if let Some(rest) = socket_name.strip_prefix("wayland-")
        && !rest.is_empty()
        && rest.chars().all(|c| c.is_ascii_digit())
    {
        return rest.to_string();
    }
    "0".to_string()
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1"
    )
}

/// Builds CLI arguments for Selkies 2.3.1.
pub(crate) fn selkies_args(cfg: &Config) -> Vec<String> {
    let mut args = Vec::with_capacity(4);
    if cfg.uses_wayland() {
        args.push("--wayland".to_string());
    }
    if !cfg.enable_ui_tools && !is_loopback_host(&cfg.selkies_bind_host) {
        args.push("--public".to_string());
    }
    args.push("--port".to_string());
    let port = if cfg.enable_ui_tools {
        cfg.effective_selkies_internal_port()
    } else {
        cfg.selkies_port
    };
    args.push(port.to_string());
    args
}

fn opt_in_bool_env(enabled: bool) -> String {
    if enabled {
        "true".to_string()
    } else {
        "false|locked".to_string()
    }
}

/// Constructs the sanitized environment for the supervised Selkies 2.3.1 child.
///
/// Any inherited key owned here, plus all auth-bypass keys (`SELKIES_MASTER_TOKEN`,
/// `SELKIES_BASIC_AUTH_*`) and dynamic-resize manual dimension keys
/// (`SELKIES_MANUAL_WIDTH`, `SELKIES_MANUAL_HEIGHT`), are stripped from `base`
/// so inherited environment variables cannot weaken security lockdown or break
/// dynamic resize. Caller-supplied `SELKIES_WEBRTC_*`, `SELKIES_STUN_*`,
/// `SELKIES_TURN_*`, and `SELKIES_ENABLE_CLOUDFLARE_TURN` pass through cleanly.
pub(crate) fn selkies_env(cfg: &Config, base: &[(String, String)]) -> Vec<(String, String)> {
    let w = if cfg.display_width == 0 {
        1920
    } else {
        cfg.display_width
    };
    let h = if cfg.display_height == 0 {
        1080
    } else {
        cfg.display_height
    };
    let fps = if cfg.fps == 0 { 60 } else { cfg.fps };
    let encoder = if cfg.selkies_encoder.is_empty() {
        DEFAULT_SELKIES_ENCODER.to_string()
    } else {
        normalize_selkies_encoder(&cfg.selkies_encoder)
    };
    let bind_host = if cfg.enable_ui_tools {
        "127.0.0.1"
    } else if cfg.selkies_bind_host.is_empty() {
        "0.0.0.0"
    } else {
        cfg.selkies_bind_host.as_str()
    };

    let mut set: Vec<(String, String)> = vec![
        ("PULSE_SERVER".into(), format!("unix:{PULSE_SOCK}")),
        (
            "SELKIES_FILE_TRANSFERS".into(),
            cfg.file_transfers.as_str().into(),
        ),
        ("SELKIES_MODE".into(), cfg.selkies_mode.as_str().into()),
        (
            "SELKIES_ENABLE_DUAL_MODE".into(),
            opt_in_bool_env(cfg.enable_dual_mode),
        ),
        (
            "SELKIES_ENABLE_SHARED".into(),
            opt_in_bool_env(cfg.enable_shared),
        ),
        (
            "SELKIES_ENABLE_COLLAB".into(),
            opt_in_bool_env(cfg.enable_collab),
        ),
        // Shell command execution remains strictly locked off.
        ("SELKIES_COMMAND_ENABLED".into(), "false|locked".into()),
        (
            "SELKIES_MICROPHONE_ENABLED".into(),
            opt_in_bool_env(cfg.enable_microphone),
        ),
        (
            "SELKIES_WEBCAM_ENABLED".into(),
            opt_in_bool_env(cfg.enable_webcam),
        ),
        (
            "SELKIES_PRINTING_ENABLED".into(),
            opt_in_bool_env(cfg.enable_printing),
        ),
        (
            "SELKIES_AUDIO_DEVICE_NAME".into(),
            format!("{PULSE_SINK_NAME}.monitor"),
        ),
        ("SELKIES_ENCODER".into(), encoder),
        ("SELKIES_BIND_HOST".into(), bind_host.into()),
    ];

    // Unlock CRF + CBR rate control by default (starting in CRF so Video CRF and
    // Paint-Overs controls appear immediately), while honoring caller overrides.
    if !has_non_empty_env(base, "SELKIES_RATE_CONTROL_MODE") {
        set.push((
            "SELKIES_RATE_CONTROL_MODE".into(),
            DEFAULT_SELKIES_RATE_CONTROL_MODE.into(),
        ));
    }

    // Default to 5 ms Opus frames unless caller overrides explicitly.
    if !has_non_empty_env(base, "SELKIES_AUDIO_FRAME_DURATION_MS") {
        set.push((
            "SELKIES_AUDIO_FRAME_DURATION_MS".into(),
            DEFAULT_SELKIES_AUDIO_FRAME_DURATION_MS.into(),
        ));
    }

    // Pass bare initial framerate (`"60"`) when caller hasn't supplied a custom
    // `SELKIES_FRAMERATE` range (e.g. `"60,8-120"`), keeping Selkies 2.3.0's full
    // `[8, 240]` FPS slider unlocked with `default = cfg.fps`.
    if !has_non_empty_env(base, "SELKIES_FRAMERATE") {
        set.push(("SELKIES_FRAMERATE".into(), fps.to_string()));
    }

    // Real multi-VM-safe gamepad support is available only on BACKEND=dbus
    // (MS-RDP has no gamepad virtual channel). When opted in, Selkies runs with
    // SELKIES_UINPUT_GAMEPAD=false so selkies-qemu owns the per-VM /dev/uinput
    // node (avoiding host-global `virtual/input/selkies_ev*` collisions) and
    // QMP-hotplugs `virtio-input-host-pci`.
    if cfg.enable_gamepad && cfg.backend == Backend::DBus {
        set.push(("SELKIES_GAMEPAD_ENABLED".into(), "true".into()));
        set.push(("SELKIES_GAMEPAD_ON_START".into(), "true".into()));
        set.push(("SELKIES_UINPUT_GAMEPAD".into(), "false".into()));
        set.push((
            "SELKIES_JS_SOCKET_PATH".into(),
            cfg.wayland_runtime_dir.clone(),
        ));
        set.push(("SELKIES_UI_SIDEBAR_SHOW_GAMEPADS".into(), "true".into()));
    } else {
        set.push(("SELKIES_GAMEPAD_ENABLED".into(), "false|locked".into()));
        set.push((
            "SELKIES_UI_SIDEBAR_SHOW_GAMEPADS".into(),
            "false|locked".into(),
        ));
    }
    // Browser WebMIDI devices cannot reach inside a QEMU guest; lock MIDI off
    // so Selkies 2.3.x does not expose a dead sidebar control.
    set.push(("SELKIES_MIDI_ENABLED".into(), "false|locked".into()));

    // In BACKEND=dbus, Selkies 2.3.0 exports browser camera frames over a
    // `SKWC` shared-memory socket (`selkies_webcam0.sock`) defaulting to I420.
    // Request MJPEG + place the socket in `wayland_runtime_dir` + surface the
    // sidebar webcam button so the virtual UVC 1.1 camera works out of the box.
    if cfg.enable_webcam && cfg.backend == Backend::DBus {
        if !has_non_empty_env(base, "SELKIES_WEBCAM_PIXEL_FORMAT") {
            set.push(("SELKIES_WEBCAM_PIXEL_FORMAT".into(), "MJPEG".into()));
        }
        if !has_non_empty_env(base, "SELKIES_WEBCAM_SOCKET_PATH") {
            set.push((
                "SELKIES_WEBCAM_SOCKET_PATH".into(),
                cfg.wayland_runtime_dir.clone(),
            ));
        }
        if !has_non_empty_env(base, "SELKIES_UI_SIDEBAR_SHOW_WEBCAM") {
            set.push(("SELKIES_UI_SIDEBAR_SHOW_WEBCAM".into(), "true".into()));
        }
    }

    // Selkies 2.3.0 defaults `enable_player{2,3,4}` to `True`, which allows
    // `?role=viewer&slot=2..4` connections even when gamepads are disabled or
    // single-slot. Lock every unused player slot explicitly.
    for (slot_min, key) in [
        (2u8, "SELKIES_ENABLE_PLAYER2"),
        (3u8, "SELKIES_ENABLE_PLAYER3"),
        (4u8, "SELKIES_ENABLE_PLAYER4"),
    ] {
        set.push((
            key.into(),
            opt_in_bool_env(
                cfg.enable_gamepad && cfg.backend == Backend::DBus && cfg.gamepad_slots >= slot_min,
            ),
        ));
    }

    // Preserve Windows CRLF line endings for clipboard text by default unless
    // caller explicitly overrides (e.g. `SELKIES_CLIPBOARD_CRLF=false` for Linux
    // guests; upstream b55cd1fccd).
    if !has_non_empty_env(base, "SELKIES_CLIPBOARD_CRLF") {
        set.push(("SELKIES_CLIPBOARD_CRLF".into(), "true".into()));
    }

    // PNG is enabled only for the native D-Bus clipboard transport. FreeRDP's
    // bundled X11 build has no PNG encoder, so its binary clipboard stays locked.
    set.push((
        "SELKIES_ENABLE_BINARY_CLIPBOARD".into(),
        opt_in_bool_env(cfg.backend == Backend::DBus && cfg.qemu_dbus_clipboard),
    ));

    // Lock `Add Screen +` (`second_screen`) off unless native QEMU dual-console
    // (`ENABLE_SECOND_SCREEN=1` on `BACKEND=dbus`) is opted in so single-console
    // and RDP sessions never spawn a blank secondary output.
    set.push((
        "SELKIES_SECOND_SCREEN".into(),
        opt_in_bool_env(cfg.backend == Backend::DBus && cfg.enable_second_screen),
    ));

    // Container-local `.desktop` Apps launcher is inert inside a QEMU VM sidecar.
    if !has_non_empty_env(base, "SELKIES_UI_SIDEBAR_SHOW_APPS") {
        set.push(("SELKIES_UI_SIDEBAR_SHOW_APPS".into(), "false|locked".into()));
    }

    // Leave host/container MPRIS media players out of the guest page (upstream 756e131e9f).
    if !has_non_empty_env(base, "SELKIES_MEDIA_PLAYER") {
        set.push(("SELKIES_MEDIA_PLAYER".into(), "false".into()));
    }

    // Standalone sidecar cannot forward Selkies' in-process VM control buttons;
    // `selkies-qemu` exposes Ctrl+Alt+Del via the :8080 drawer (`POST /sq/vm/cad`)
    // instead (matching upstream standalone-bridge behavior in 185223c146).
    if !has_non_empty_env(base, "SELKIES_VM_CONTROLS") {
        set.push(("SELKIES_VM_CONTROLS".into(), "false".into()));
    }

    if cfg.file_transfers.is_enabled() {
        set.push((
            "SELKIES_FILE_MANAGER_PATH".into(),
            cfg.file_transfer_dir.clone(),
        ));
        // When the :8080 inline Files drawer (`ENABLE_UI_TOOLS=true`) is active,
        // hide Selkies' stock popup-based Files sidebar item to avoid duplicate UI.
        if cfg.enable_ui_tools && !has_non_empty_env(base, "SELKIES_UI_SIDEBAR_SHOW_FILES") {
            set.push((
                "SELKIES_UI_SIDEBAR_SHOW_FILES".into(),
                "false|locked".into(),
            ));
        }
    }

    if cfg.enable_printing && !has_non_empty_env(base, "SELKIES_PRINT_SPOOL_PATH") {
        set.push((
            "SELKIES_PRINT_SPOOL_PATH".into(),
            PRINT_SPOOL_DIR.to_string(),
        ));
    }

    // Bound glibc per-thread malloc arenas and thread pools on high-vCPU hosts
    // so repeated client reconnects return heap pages to the OS while scaling
    // Rayon's pixel CSC/encode pool smoothly across available cores (4..=16).
    let rayon_default = default_rayon_threads().to_string();
    for (k, v) in [
        ("MALLOC_ARENA_MAX", "2"),
        ("MALLOC_TRIM_THRESHOLD_", "131072"),
        ("TOKIO_WORKER_THREADS", "4"),
        ("RAYON_NUM_THREADS", rayon_default.as_str()),
    ] {
        if !has_non_empty_env(base, k) {
            set.push((k.into(), v.into()));
        }
    }

    // On multi-core hosts (>= 8 vCPUs), unlock Selkies' multi-threaded CPU
    // encoder by default unless the caller explicitly overrides it.
    if default_cpu_encode_threading() && !has_non_empty_env(base, "SELKIES_CPU_ENCODE_THREADING") {
        set.push(("SELKIES_CPU_ENCODE_THREADING".into(), "true".into()));
    }

    if cfg.uses_wayland() {
        set.push(("XDG_RUNTIME_DIR".into(), cfg.wayland_runtime_dir.clone()));
        set.push(("SELKIES_WAYLAND".into(), "true".into()));
        set.push((
            "SELKIES_WAYLAND_SOCKET_INDEX".into(),
            wayland_socket_index(&cfg.wayland_socket),
        ));
        set.push(("WAYLAND_DISPLAY".into(), cfg.wayland_socket.clone()));
    } else {
        set.push(("DISPLAY".into(), cfg.display_num.clone()));
        if cfg.enable_printing || cfg.enable_webcam {
            set.push(("XDG_RUNTIME_DIR".into(), cfg.wayland_runtime_dir.clone()));
        }
    }

    if !cfg.selkies_bitrate.is_empty() {
        set.push(("SELKIES_VIDEO_BITRATE".into(), cfg.selkies_bitrate.clone()));
    }

    let dynamic_resize = match cfg.backend {
        Backend::Rdp => cfg.rdp_resize,
        Backend::DBus => cfg.qemu_dbus_resize,
        Backend::X11 => false,
    };

    if dynamic_resize {
        // Omit AND strip SELKIES_MANUAL_{WIDTH,HEIGHT} because Selkies 2.3.0 treats
        // any non-zero manual dimension as an override that locks resize off.
        set.push(("SELKIES_ENABLE_RESIZE".into(), "true".into()));
        set.push(("SELKIES_MANUAL_RESOLUTION".into(), "false".into()));
    } else {
        set.push(("SELKIES_ENABLE_RESIZE".into(), "false|locked".into()));
        set.push(("SELKIES_MANUAL_RESOLUTION".into(), "true|locked".into()));
        set.push(("SELKIES_MANUAL_WIDTH".into(), w.to_string()));
        set.push(("SELKIES_MANUAL_HEIGHT".into(), h.to_string()));
    }

    if cfg.backend == Backend::DBus {
        // Keep the browser's input method out of the way of the guest's own IME:
        // QEMU D-Bus takes physical keys, not composed characters (upstream 0263f7100b).
        set.push(("SELKIES_KEYBOARD_KEYS_ONLY".into(), "true|locked".into()));
        if cfg.qemu_dbus_clipboard {
            set.push(("SELKIES_ENABLE_CLIPBOARD".into(), "true".into()));
            set.push(("SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD".into(), "true".into()));
        } else {
            set.push(("SELKIES_ENABLE_CLIPBOARD".into(), "false".into()));
            set.push((
                "SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD".into(),
                "false|locked".into(),
            ));
        }
        if !has_non_empty_env(base, "CAPTURE_CURSOR") || !cfg.enable_hw_cursor() {
            // Keep CAPTURE_CURSOR=0 by default in D-Bus mode: in pixelflux,
            // CAPTURE_CURSOR=1 enables software framebuffer cursor compositing,
            // which disables zero-copy scanout_shm() direct encode and triggers
            // x264 reconfigurations. Browser CSS cursors work via
            // SELKIES_USE_BROWSER_CURSORS + wl_pointer::set_cursor with CAPTURE_CURSOR=0.
            set.push(("CAPTURE_CURSOR".into(), "0".into()));
        }
        if !cfg.enable_hw_cursor() {
            // Cursor is baked into the guest scanout; CSS browser cursors are inert.
            set.push(("SELKIES_USE_BROWSER_CURSORS".into(), "false|locked".into()));
        }
        if cfg.heal_xhci_tablet {
            set.push(("SELKIES_MAC_CMD_AS_CTRL".into(), "false|locked".into()));
        }
    }

    let mut strip: HashSet<String> = [
        "AUTOMATION_TOKEN",
        "RDP_PASSWORD",
        "RDP_PASSWORD_FILE",
        "SELKIES_AUTH_USER",
        "SELKIES_AUTH_PASSWORD",
        "SELKIES_BASIC_AUTH_USER",
        "SELKIES_BASIC_AUTH_PASSWORD",
        "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD",
        "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE",
        "SELKIES_MASTER_TOKEN",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    if !cfg.file_transfers.is_enabled() {
        strip.insert("SELKIES_FILE_MANAGER_PATH".to_string());
    }

    if cfg.uses_wayland() {
        strip.insert("DISPLAY".to_string());
    } else {
        strip.insert("SELKIES_WAYLAND".to_string());
        strip.insert("SELKIES_WAYLAND_SOCKET_INDEX".to_string());
        strip.insert("WAYLAND_DISPLAY".to_string());
    }

    if dynamic_resize {
        strip.insert("SELKIES_MANUAL_WIDTH".to_string());
        strip.insert("SELKIES_MANUAL_HEIGHT".to_string());
    }

    if cfg.auth_enabled() {
        set.push(("SELKIES_ENABLE_BASIC_AUTH".into(), "true|locked".into()));
        set.push((
            "SELKIES_BASIC_AUTH_USER".into(),
            cfg.selkies_auth_user.clone(),
        ));
        set.push((
            "SELKIES_BASIC_AUTH_PASSWORD".into(),
            cfg.selkies_auth_password.clone(),
        ));
        // Pin view-only password to the validated Config value (empty "" when unset)
        // and keep SELKIES_MASTER_TOKEN strictly empty so inherited env cannot bypass auth.
        set.push((
            "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD".into(),
            cfg.viewonly_password.clone(),
        ));
        set.push(("SELKIES_MASTER_TOKEN".into(), String::new()));
    } else {
        set.push(("SELKIES_ENABLE_BASIC_AUTH".into(), "false|locked".into()));
    }

    for (k, _) in &set {
        strip.insert(k.clone());
    }

    let mut out = Vec::with_capacity(base.len() + set.len());
    for (k, v) in base {
        if !strip.contains(k) {
            out.push((k.clone(), v.clone()));
        }
    }
    out.extend(set);
    out
}

fn has_non_empty_env(env: &[(String, String)], key: &str) -> bool {
    env.iter().any(|(k, v)| k == key && !v.trim().is_empty())
}

pub(crate) fn default_rayon_threads() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(4)
        .clamp(4, 16)
}

pub(crate) fn default_cpu_encode_threading() -> bool {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1)
        >= 8
}

pub(crate) fn pulse_args_for_uid(euid: u32, enable_mic: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(14);
    if euid == 0 {
        args.push("--system".to_string());
    }
    args.extend([
        "--disallow-exit".to_string(),
        "--disable-shm".to_string(),
        "--exit-idle-time=-1".to_string(),
        "--log-target=stderr".to_string(),
        "-L".to_string(),
        format!(
            "module-null-sink sink_name={PULSE_SINK_NAME} rate=48000 channels=2 format=s16le sink_properties=device.description={PULSE_SINK_NAME}"
        ),
        "-L".to_string(),
        format!("module-native-protocol-unix socket={PULSE_SOCK} auth-anonymous=1"),
    ]);
    if enable_mic {
        // Pre-load Selkies' virtual microphone sink + virtual source so
        // `pulseaudio --system` (which blocks runtime module loading) works
        // seamlessly with Selkies `MicrophoneUplink` and FreeRDP `audin` / QEMU `AudioIn`.
        args.extend([
            "-L".to_string(),
            format!(
                "module-null-sink sink_name={PULSE_MIC_SINK_NAME} sink_properties=device.description=SelkiesMicInput"
            ),
            "-L".to_string(),
            format!(
                "module-virtual-source source_name={PULSE_MIC_SOURCE_NAME} master={PULSE_MIC_SINK_NAME}.monitor source_properties=device.description={PULSE_MIC_SOURCE_NAME}"
            ),
        ]);
    }
    args
}

fn resolve_selkies_bin() -> String {
    if Path::new(DEFAULT_SELKIES_BIN).exists() {
        return DEFAULT_SELKIES_BIN.to_string();
    }
    "selkies".to_string()
}

pub(crate) fn selkies_line_level(line: &str) -> Level {
    if line.contains("CRITICAL")
        || line.contains("ERROR")
        || line.contains("Traceback (most recent call last)")
    {
        Level::ERROR
    } else if line.contains("WARNING") {
        Level::WARN
    } else if line.contains("DEBUG") {
        Level::DEBUG
    } else {
        Level::INFO
    }
}

async fn stream_selkies_output<R: AsyncRead + Unpin>(reader: R) {
    let mut br = BufReader::with_capacity(64 * 1024, reader);
    let mut buf = Vec::with_capacity(1024);
    const MAX_LINE_BYTES: usize = 1024 * 1024;

    loop {
        buf.clear();
        match br.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.len() > MAX_LINE_BYTES {
                    buf.truncate(MAX_LINE_BYTES);
                }
                let line = String::from_utf8_lossy(&buf);
                let line = line.trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    continue;
                }
                match selkies_line_level(line) {
                    Level::ERROR => error!(target: "selkies", "{line}"),
                    Level::WARN => warn!(target: "selkies", "{line}"),
                    Level::DEBUG => debug!(target: "selkies", "{line}"),
                    _ => info!(target: "selkies", "{line}"),
                }
            }
            Err(e) => {
                warn!(target: "selkies", err = %e, "selkies output stream ended early");
                break;
            }
        }
    }
}

async fn supervise_selkies(cfg: &Config, mut shutdown: watch::Receiver<bool>) {
    let bin = resolve_selkies_bin();
    let x11_sock = display_unix_socket(&cfg.display_num);

    while !*shutdown.borrow() {
        if !cfg.uses_wayland() {
            while !x11_sock.exists() {
                if !sleep_or_shutdown(Duration::from_millis(200), &mut shutdown).await {
                    return;
                }
            }
        }

        let base_env: Vec<(String, String)> = std::env::vars().collect();
        let child_env = selkies_env(cfg, &base_env);
        let args = selkies_args(cfg);

        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .env_clear()
            .envs(child_env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if cfg.uses_wayland() {
            info!(
                port = cfg.selkies_port,
                bind = %cfg.selkies_bind_host,
                mode = "wayland",
                socket = %cfg.wayland_socket,
                transport = cfg.selkies_mode.as_str(),
                dual_mode = cfg.enable_dual_mode,
                "selkies spawn"
            );
        } else {
            info!(
                port = cfg.selkies_port,
                bind = %cfg.selkies_bind_host,
                mode = "x11",
                display = %cfg.display_num,
                transport = cfg.selkies_mode.as_str(),
                dual_mode = cfg.enable_dual_mode,
                "selkies spawn"
            );
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(err = %e, "selkies start failed — respawning in 2s");
                if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                    return;
                }
                continue;
            }
        };

        // In X11 D-Bus fallback mode, re-apply the transparent 1x1 root cursor
        // after Selkies initializes its default X-shaped root cursor.
        if !cfg.uses_wayland() && cfg.backend == Backend::DBus {
            let display_num = cfg.display_num.clone();
            let mut cursor_shutdown = shutdown.clone();
            tokio::spawn(async move {
                if sleep_or_shutdown(Duration::from_millis(1500), &mut cursor_shutdown).await {
                    blank_root_cursor(&display_num).await;
                }
            });
        }

        let stdout_task = child
            .stdout
            .take()
            .map(|r| tokio::spawn(stream_selkies_output(r)));
        let stderr_task = child
            .stderr
            .take()
            .map(|r| tokio::spawn(stream_selkies_output(r)));

        let exit_res = tokio::select! {
            res = child.wait() => Some(res),
            _ = wait_shutdown(&mut shutdown) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            }
        };

        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        if let Some(t) = stderr_task {
            let _ = t.await;
        }

        let Some(res) = exit_res else {
            return;
        };
        match res {
            Ok(status) => warn!(%status, "selkies exited — respawning in 2s"),
            Err(e) => warn!(err = %e, "selkies wait error — respawning in 2s"),
        }
        if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
            return;
        }
    }
}

async fn blank_root_cursor(display: &str) {
    let xbm_path = std::env::temp_dir().join("sq-empty-cursor.xbm");
    if let Err(e) = fs::write(&xbm_path, EMPTY_CURSOR_XBM) {
        warn!(err = %e, "cursor blank: xbm write failed");
        return;
    }
    let Some(xbm_str) = xbm_path.to_str() else {
        return;
    };
    let fut = Command::new("xsetroot")
        .args(["-cursor", xbm_str, xbm_str])
        .env("DISPLAY", display)
        .stdin(Stdio::null())
        .output();
    match tokio::time::timeout(Duration::from_secs(5), fut).await {
        Ok(Ok(out)) if out.status.success() => {}
        Ok(Ok(out)) => {
            let msg = String::from_utf8_lossy(&out.stderr);
            warn!(status = %out.status, out = %msg.trim(), "cursor blank: xsetroot failed");
        }
        Ok(Err(e)) => warn!(err = %e, "cursor blank: xsetroot failed"),
        Err(_) => warn!("cursor blank: xsetroot timed out"),
    }
}

async fn supervise_xvfb(cfg: &Config, blank_cursor: bool, mut shutdown: watch::Receiver<bool>) {
    let sock = display_unix_socket(&cfg.display_num);

    while !*shutdown.borrow() {
        let mut child = match Command::new("Xvfb")
            .args([
                &cfg.display_num,
                "-screen",
                "0",
                &format!("{}x24", cfg.size()),
            ])
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                warn!(target: "xvfb", err = %e, "Xvfb startup failed — retrying in 2s");
                if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                    return;
                }
                continue;
            }
        };

        let stderr_ring = child
            .stderr
            .take()
            .map(|r| tokio::spawn(read_tail_ring(r, 4096)));

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut ready = false;
        while Instant::now() < deadline {
            if sock.exists() {
                ready = true;
                break;
            }
            if let Ok(Some(_)) = child.try_wait() {
                break;
            }
            if !sleep_or_shutdown(Duration::from_millis(100), &mut shutdown).await {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return;
            }
        }

        if !ready {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let tail = match stderr_ring {
                Some(t) => t.await.unwrap_or_default(),
                None => String::new(),
            };
            warn!(
                target: "xvfb",
                sock = %sock.display(),
                stderr = %tail.trim(),
                "Xvfb socket never appeared — retrying in 2s"
            );
            if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                return;
            }
            continue;
        }

        info!(target: "xvfb", display = %cfg.display_num, size = %cfg.size(), "Xvfb up");
        if blank_cursor {
            blank_root_cursor(&cfg.display_num).await;
        }

        let exited = tokio::select! {
            res = child.wait() => Some(res),
            _ = wait_shutdown(&mut shutdown) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            }
        };
        let tail = match stderr_ring {
            Some(t) => t.await.unwrap_or_default(),
            None => String::new(),
        };
        let Some(res) = exited else {
            return;
        };
        match res {
            Ok(status) => {
                warn!(target: "xvfb", %status, stderr = %tail.trim(), "Xvfb died — restarting in 2s")
            }
            Err(e) => {
                warn!(target: "xvfb", err = %e, stderr = %tail.trim(), "Xvfb wait error — restarting in 2s")
            }
        }
        if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
            return;
        }
    }
}

async fn supervise_pulseaudio(enable_mic: bool, mut shutdown: watch::Receiver<bool>) {
    let euid = rustix::process::geteuid().as_raw();
    let args = pulse_args_for_uid(euid, enable_mic);

    while !*shutdown.borrow() {
        let mut cmd = Command::new("pulseaudio");
        cmd.args(&args)
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if euid == 0 {
            cmd.env("XDG_RUNTIME_DIR", "/var/run/pulse");
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(target: "pulse", err = %e, "pulseaudio start failed — respawning in 2s");
                if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                    return;
                }
                continue;
            }
        };

        let stderr_ring = child
            .stderr
            .take()
            .map(|r| tokio::spawn(read_tail_ring(r, 4096)));

        let exited = tokio::select! {
            res = child.wait() => Some(res),
            _ = wait_shutdown(&mut shutdown) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                None
            }
        };
        let tail = match stderr_ring {
            Some(t) => t.await.unwrap_or_default(),
            None => String::new(),
        };
        let Some(res) = exited else {
            return;
        };
        let tail = tail.trim();
        if tail.is_empty() {
            warn!(target: "pulse", result = ?res, "pulseaudio exited — respawning in 2s");
        } else {
            warn!(target: "pulse", result = ?res, stderr = %tail, "pulseaudio exited — respawning in 2s");
        }
        if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
            return;
        }
    }
}

/// Keeps PulseAudio's `sq_audio` null-sink pinned at low latency (`4 ms`) for
/// `BACKEND=rdp`, preventing `module-null-sink` from entering `IDLE` (`2,000 ms`
/// virtual-clock lookahead) between `xfreerdp3` `rdpsnd` playback streams.
async fn supervise_pulse_sink_pinner(mut shutdown: watch::Receiver<bool>) {
    let prime_silence = [0u8; PULSE_PRIME_SILENCE_BYTES];

    while !*shutdown.borrow() {
        if !Path::new(PULSE_SOCK).exists() {
            if !sleep_or_shutdown(Duration::from_millis(200), &mut shutdown).await {
                return;
            }
            continue;
        }

        let mut args = pacat_args();
        // Identify the idle pinner distinctly in `pactl list sink-inputs`.
        for arg in &mut args {
            if arg == "--client-name=sq-audio" {
                *arg = "--client-name=sq-audio-pinner".to_string();
            } else if arg == "--stream-name=guest" {
                *arg = "--stream-name=latency-pinner".to_string();
            }
        }

        let mut child = match Command::new("pacat")
            .args(&args)
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                debug!(target: "pulse", err = %e, "audio latency pinner spawn failed — retrying");
                if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                    return;
                }
                continue;
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill().await;
            let _ = child.wait().await;
            continue;
        };

        if stdin.write_all(&prime_silence).await.is_ok() {
            tokio::select! {
                _ = child.wait() => {}
                _ = wait_shutdown(&mut shutdown) => {
                    let _ = stdin.shutdown().await;
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return;
                }
            }
        } else {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }

        drop(stdin);
        if !sleep_or_shutdown(Duration::from_secs(1), &mut shutdown).await {
            return;
        }
    }
}

pub(crate) async fn read_tail_ring<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > max_bytes {
                    let drop_n = buf.len() - max_bytes;
                    buf.drain(..drop_n);
                }
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

pub(crate) async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

pub(crate) async fn sleep_or_shutdown(dur: Duration, shutdown: &mut watch::Receiver<bool>) -> bool {
    if *shutdown.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(dur) => !*shutdown.borrow(),
        _ = wait_shutdown(shutdown) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load_cfg(pairs: &[(&str, &str)]) -> Config {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        Config::load_with_reader(|k| map.get(k).cloned(), |_| Ok(Vec::new()))
            .expect("valid test config")
    }

    fn env_map(env: &[(String, String)]) -> HashMap<String, String> {
        env.iter().cloned().collect()
    }

    #[test]
    fn dbus_wayland_env_and_args_default_fail_closed() {
        let cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("QEMU_HEAL_XHCI_TABLET", "1"),
            ("SELKIES_AUTH_USER", "alice"),
            ("SELKIES_AUTH_PASSWORD", "secret-pw"),
        ]);
        // Default zero-config D-Bus mode enables UI tools (:8080 proxy fronting
        // loopback selkies on :8081), mic, webcam, and jailed file transfers.
        assert_eq!(selkies_args(&cfg), vec!["--wayland", "--port", "8081"]);

        let base = vec![
            ("DISPLAY".into(), ":99".into()),
            ("SELKIES_MASTER_TOKEN".into(), "leaked-token".into()),
            (
                "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD".into(),
                "inherited-view-pw".into(),
            ),
            ("SELKIES_FILE_MANAGER_PATH".into(), "/".into()),
        ];
        let env = env_map(&selkies_env(&cfg, &base));
        assert!(!env.contains_key("DISPLAY"));
        assert_eq!(
            env.get("SELKIES_FILE_MANAGER_PATH").map(String::as_str),
            Some("/transfer")
        );
        assert_eq!(
            env.get("SELKIES_UI_SIDEBAR_SHOW_APPS").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_UI_SIDEBAR_SHOW_FILES").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/tmp/selkies-runtime")
        );
        assert_eq!(env.get("SELKIES_WAYLAND").map(String::as_str), Some("true"));
        assert_eq!(
            env.get("SELKIES_WAYLAND_SOCKET_INDEX").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            env.get("WAYLAND_DISPLAY").map(String::as_str),
            Some("wayland-0")
        );
        assert_eq!(
            env.get("SELKIES_MODE").map(String::as_str),
            Some("websockets")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_DUAL_MODE").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_SHARED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_COLLAB").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_FILE_TRANSFERS").map(String::as_str),
            Some("upload,download")
        );
        assert_eq!(
            env.get("SELKIES_MICROPHONE_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_WEBCAM_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_PRINTING_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_GAMEPAD_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_MIDI_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_COMMAND_ENABLED").map(String::as_str),
            Some("false|locked")
        );

        // Explicit opt-out restores direct selkies binding and locks peripherals off.
        let opted_out = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("ENABLE_UI_TOOLS", "false"),
            ("ENABLE_MICROPHONE", "false"),
            ("ENABLE_WEBCAM", "false"),
            ("ENABLE_FILE_TRANSFERS", "none"),
        ]);
        assert_eq!(
            selkies_args(&opted_out),
            vec!["--wayland", "--public", "--port", "8080"]
        );
        let out_env = env_map(&selkies_env(&opted_out, &base));
        assert!(!out_env.contains_key("SELKIES_FILE_MANAGER_PATH"));
        assert_eq!(
            out_env.get("SELKIES_FILE_TRANSFERS").map(String::as_str),
            Some("none")
        );
        assert_eq!(
            out_env
                .get("SELKIES_MICROPHONE_ENABLED")
                .map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            out_env.get("SELKIES_WEBCAM_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_RESIZE").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_MANUAL_RESOLUTION").map(String::as_str),
            Some("true|locked")
        );
        assert_eq!(
            env.get("SELKIES_MANUAL_WIDTH").map(String::as_str),
            Some("1920")
        );
        assert_eq!(
            env.get("SELKIES_MANUAL_HEIGHT").map(String::as_str),
            Some("1080")
        );
        assert_eq!(env.get("CAPTURE_CURSOR").map(String::as_str), Some("0"));
        assert!(!env.contains_key("SELKIES_USE_BROWSER_CURSORS"));
        assert_eq!(
            env.get("SELKIES_MAC_CMD_AS_CTRL").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_BASIC_AUTH").map(String::as_str),
            Some("true|locked")
        );
        assert_eq!(
            env.get("SELKIES_BASIC_AUTH_USER").map(String::as_str),
            Some("alice")
        );
        assert_eq!(
            env.get("SELKIES_BASIC_AUTH_PASSWORD").map(String::as_str),
            Some("secret-pw")
        );
        assert_eq!(
            env.get("SELKIES_MASTER_TOKEN").map(String::as_str),
            Some("")
        );
        assert_eq!(
            env.get("SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD")
                .map(String::as_str),
            Some("")
        );
    }

    #[test]
    fn opt_in_features_webrtc_sharing_and_x11_runtime_dir() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("SELKIES_AUTH_USER", "alice"),
            ("SELKIES_AUTH_PASSWORD", "secret-pw"),
            ("SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD", "watch-only"),
            ("SELKIES_MODE", "webrtc"),
            ("SELKIES_ENABLE_DUAL_MODE", "1"),
            ("SELKIES_ENABLE_SHARED", "1"),
            ("SELKIES_ENABLE_COLLAB", "1"),
            ("ENABLE_FILE_TRANSFERS", "upload,download"),
            ("FILE_TRANSFER_DIR", "/transfer"),
            ("ENABLE_MICROPHONE", "1"),
            ("ENABLE_WEBCAM", "1"),
            ("ENABLE_PRINTING", "1"),
        ]);

        let base = vec![
            ("SELKIES_WEBRTC_PUBLIC_IP".into(), "203.0.113.10".into()),
            ("SELKIES_TURN_HOST".into(), "turn.example.com".into()),
            ("SELKIES_STUN_HOST".into(), "stun.example.com".into()),
            ("SELKIES_ENABLE_CLOUDFLARE_TURN".into(), "true".into()),
        ];
        let env = env_map(&selkies_env(&cfg, &base));

        assert_eq!(env.get("DISPLAY").map(String::as_str), Some(":99"));
        // XDG_RUNTIME_DIR MUST be passed in X11 mode when printing or webcam is enabled.
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/tmp/selkies-runtime")
        );
        assert_eq!(env.get("SELKIES_MODE").map(String::as_str), Some("webrtc"));
        assert_eq!(
            env.get("SELKIES_ENABLE_DUAL_MODE").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_SHARED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_COLLAB").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD")
                .map(String::as_str),
            Some("watch-only")
        );
        assert_eq!(
            env.get("SELKIES_MASTER_TOKEN").map(String::as_str),
            Some("")
        );
        assert_eq!(
            env.get("SELKIES_FILE_TRANSFERS").map(String::as_str),
            Some("upload,download")
        );
        assert_eq!(
            env.get("SELKIES_FILE_MANAGER_PATH").map(String::as_str),
            Some("/transfer")
        );
        assert_eq!(
            env.get("SELKIES_MICROPHONE_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_WEBCAM_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_PRINTING_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_PRINT_SPOOL_PATH").map(String::as_str),
            Some("/tmp/selkies-print")
        );
        assert_eq!(
            env.get("SELKIES_GAMEPAD_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            env.get("SELKIES_MIDI_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        // Caller WebRTC / STUN / TURN variables pass through untouched.
        assert_eq!(
            env.get("SELKIES_WEBRTC_PUBLIC_IP").map(String::as_str),
            Some("203.0.113.10")
        );
        assert_eq!(
            env.get("SELKIES_TURN_HOST").map(String::as_str),
            Some("turn.example.com")
        );
        assert_eq!(
            env.get("SELKIES_STUN_HOST").map(String::as_str),
            Some("stun.example.com")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_CLOUDFLARE_TURN")
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn dbus_resize_and_clipboard_opt_ins_unlock_cleanly() {
        let cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("QEMU_DBUS_RESIZE", "1"),
            ("QEMU_DBUS_CLIPBOARD", "1"),
        ]);
        let base = vec![
            ("SELKIES_MANUAL_WIDTH".into(), "1920".into()),
            ("SELKIES_MANUAL_HEIGHT".into(), "1080".into()),
        ];
        let env = env_map(&selkies_env(&cfg, &base));
        assert_eq!(
            env.get("SELKIES_ENABLE_RESIZE").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_MANUAL_RESOLUTION").map(String::as_str),
            Some("false")
        );
        assert!(!env.contains_key("SELKIES_MANUAL_WIDTH"));
        assert!(!env.contains_key("SELKIES_MANUAL_HEIGHT"));
        assert_eq!(
            env.get("SELKIES_ENABLE_CLIPBOARD").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_UI_SIDEBAR_SHOW_CLIPBOARD")
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_ENABLE_BINARY_CLIPBOARD")
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn rdp_strips_manual_dimensions_and_auth_when_disabled() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("SELKIES_BIND_HOST", "127.0.0.1"),
            ("SELKIES_PORT", "18080"),
        ]);
        assert_eq!(selkies_args(&cfg), vec!["--port", "18081"]);

        let base = vec![
            ("SELKIES_MANUAL_WIDTH".into(), "1920".into()),
            ("SELKIES_MANUAL_HEIGHT".into(), "1080".into()),
            ("SELKIES_MASTER_TOKEN".into(), "bad-token".into()),
            ("SELKIES_BASIC_AUTH_PASSWORD".into(), "old-pw".into()),
            ("WAYLAND_DISPLAY".into(), "wayland-0".into()),
        ];
        let env = env_map(&selkies_env(&cfg, &base));
        assert_eq!(env.get("DISPLAY").map(String::as_str), Some(":99"));
        assert!(!env.contains_key("WAYLAND_DISPLAY"));
        assert_eq!(
            env.get("SELKIES_ENABLE_RESIZE").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_MANUAL_RESOLUTION").map(String::as_str),
            Some("false")
        );
        assert!(!env.contains_key("SELKIES_MANUAL_WIDTH"));
        assert!(!env.contains_key("SELKIES_MANUAL_HEIGHT"));
        assert!(!env.contains_key("SELKIES_MASTER_TOKEN"));
        assert!(!env.contains_key("SELKIES_BASIC_AUTH_PASSWORD"));
        assert_eq!(
            env.get("SELKIES_ENABLE_BASIC_AUTH").map(String::as_str),
            Some("false|locked")
        );
    }

    #[test]
    fn respects_caller_capture_cursor_override() {
        let cfg = load_cfg(&[("QMP_SOCKET", "/run/shm/qmp.sock")]);
        let base = vec![("CAPTURE_CURSOR".into(), "1".into())];
        let env = env_map(&selkies_env(&cfg, &base));
        assert_eq!(env.get("CAPTURE_CURSOR").map(String::as_str), Some("1"));

        // QEMU_HW_CURSOR=1 keeps CAPTURE_CURSOR=0 by default so pixelflux stays on
        // zero-copy scanout_shm() direct encode while browser CSS cursors remain unlocked.
        let hw_cfg = load_cfg(&[("QMP_SOCKET", "/run/shm/qmp.sock"), ("QEMU_HW_CURSOR", "1")]);
        let hw_env = env_map(&selkies_env(&hw_cfg, &[]));
        assert_eq!(hw_env.get("CAPTURE_CURSOR").map(String::as_str), Some("0"));
        assert!(!hw_env.contains_key("SELKIES_USE_BROWSER_CURSORS"));
        // Windows (QEMU_HEAL_XHCI_TABLET=0) must NOT lock SELKIES_MAC_CMD_AS_CTRL.
        assert!(!hw_env.contains_key("SELKIES_MAC_CMD_AS_CTRL"));
    }

    #[test]
    fn explicit_cursor_off_locks_css_and_overrides_inherited_capture() {
        let cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("QEMU_HW_CURSOR", "off"),
        ]);
        let env = env_map(&selkies_env(
            &cfg,
            &[
                ("CAPTURE_CURSOR".into(), "1".into()),
                ("SELKIES_USE_BROWSER_CURSORS".into(), "true".into()),
            ],
        ));
        assert_eq!(env.get("CAPTURE_CURSOR").map(String::as_str), Some("0"));
        assert_eq!(
            env.get("SELKIES_USE_BROWSER_CURSORS").map(String::as_str),
            Some("false|locked")
        );
    }

    #[test]
    fn sets_malloc_arena_and_thread_pool_bounds_with_caller_override_support() {
        let cfg = load_cfg(&[("QMP_SOCKET", "/run/shm/qmp.sock")]);
        let env = env_map(&selkies_env(&cfg, &[]));
        assert_eq!(env.get("MALLOC_ARENA_MAX").map(String::as_str), Some("2"));
        assert_eq!(
            env.get("MALLOC_TRIM_THRESHOLD_").map(String::as_str),
            Some("131072")
        );
        assert_eq!(
            env.get("TOKIO_WORKER_THREADS").map(String::as_str),
            Some("4")
        );
        let expected_rayon = default_rayon_threads().to_string();
        assert_eq!(
            env.get("RAYON_NUM_THREADS").map(String::as_str),
            Some(expected_rayon.as_str())
        );

        let custom = vec![
            ("MALLOC_ARENA_MAX".into(), "4".into()),
            ("TOKIO_WORKER_THREADS".into(), "8".into()),
            ("RAYON_NUM_THREADS".into(), "12".into()),
            ("SELKIES_CONGESTION_CONTROL".into(), "false".into()),
        ];
        let env_custom = env_map(&selkies_env(&cfg, &custom));
        assert_eq!(
            env_custom.get("MALLOC_ARENA_MAX").map(String::as_str),
            Some("4")
        );
        assert_eq!(
            env_custom.get("TOKIO_WORKER_THREADS").map(String::as_str),
            Some("8")
        );
        assert_eq!(
            env_custom.get("RAYON_NUM_THREADS").map(String::as_str),
            Some("12")
        );
        assert_eq!(
            env_custom
                .get("SELKIES_CONGESTION_CONTROL")
                .map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env_custom.get("MALLOC_TRIM_THRESHOLD_").map(String::as_str),
            Some("131072")
        );

        let expected_cpu_threading = default_cpu_encode_threading().then_some("true");
        assert_eq!(
            env.get("SELKIES_CPU_ENCODE_THREADING").map(String::as_str),
            expected_cpu_threading
        );
        let override_off = vec![("SELKIES_CPU_ENCODE_THREADING".into(), "false".into())];
        let env_off = env_map(&selkies_env(&cfg, &override_off));
        assert_eq!(
            env_off
                .get("SELKIES_CPU_ENCODE_THREADING")
                .map(String::as_str),
            Some("false")
        );
    }

    #[test]
    fn gamepad_env_unlocks_on_dbus_with_uinput_disabled_and_stays_locked_on_rdp() {
        let dbus_cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("ENABLE_GAMEPAD", "1"),
            ("GAMEPAD_PROFILE", "windows-joystick"),
            ("GAMEPAD_SLOTS", "3"),
        ]);
        let dbus_env = env_map(&selkies_env(&dbus_cfg, &[]));
        assert_eq!(
            dbus_env.get("SELKIES_GAMEPAD_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            dbus_env.get("SELKIES_GAMEPAD_ON_START").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            dbus_env.get("SELKIES_UINPUT_GAMEPAD").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            dbus_env.get("SELKIES_JS_SOCKET_PATH").map(String::as_str),
            Some("/tmp/selkies-runtime")
        );
        assert_eq!(
            dbus_env
                .get("SELKIES_UI_SIDEBAR_SHOW_GAMEPADS")
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(
            dbus_env.get("SELKIES_ENABLE_PLAYER2").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            dbus_env.get("SELKIES_ENABLE_PLAYER3").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            dbus_env.get("SELKIES_ENABLE_PLAYER4").map(String::as_str),
            Some("false|locked")
        );

        // Single-slot gamepad MUST lock player 2..4 off so `?role=viewer&slot=2` is rejected.
        let single_slot = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("ENABLE_GAMEPAD", "1"),
            ("GAMEPAD_SLOTS", "1"),
        ]);
        let single_env = env_map(&selkies_env(&single_slot, &[]));
        for key in [
            "SELKIES_ENABLE_PLAYER2",
            "SELKIES_ENABLE_PLAYER3",
            "SELKIES_ENABLE_PLAYER4",
        ] {
            assert_eq!(
                single_env.get(key).map(String::as_str),
                Some("false|locked")
            );
        }

        // On BACKEND=rdp, gamepad AND player2..4 MUST stay locked off even if ENABLE_GAMEPAD=1.
        let rdp_cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("ENABLE_GAMEPAD", "1"),
            ("GAMEPAD_SLOTS", "4"),
        ]);
        let rdp_env = env_map(&selkies_env(&rdp_cfg, &[]));
        assert_eq!(
            rdp_env.get("SELKIES_GAMEPAD_ENABLED").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            rdp_env
                .get("SELKIES_UI_SIDEBAR_SHOW_GAMEPADS")
                .map(String::as_str),
            Some("false|locked")
        );
        for key in [
            "SELKIES_ENABLE_PLAYER2",
            "SELKIES_ENABLE_PLAYER3",
            "SELKIES_ENABLE_PLAYER4",
        ] {
            assert_eq!(rdp_env.get(key).map(String::as_str), Some("false|locked"));
        }
    }

    #[test]
    fn p0_p1_truth_and_security_locks_on_dbus_and_rdp() {
        // Default D-Bus (e.g. macOS vmware_vga: single console, no hw cursor, no gamepad).
        let mac_cfg = load_cfg(&[("QMP_SOCKET", "/run/shm/qmp.sock")]);
        let mac_env = env_map(&selkies_env(&mac_cfg, &[]));
        assert_eq!(
            mac_env.get("SELKIES_SECOND_SCREEN").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            mac_env
                .get("SELKIES_ENABLE_BINARY_CLIPBOARD")
                .map(String::as_str),
            Some("false|locked")
        );
        assert!(!mac_env.contains_key("SELKIES_USE_BROWSER_CURSORS"));
        assert_eq!(mac_env.get("CAPTURE_CURSOR").map(String::as_str), Some("0"));
        for key in [
            "SELKIES_ENABLE_PLAYER2",
            "SELKIES_ENABLE_PLAYER3",
            "SELKIES_ENABLE_PLAYER4",
        ] {
            assert_eq!(mac_env.get(key).map(String::as_str), Some("false|locked"));
        }

        // Hardware cursor + second screen unlock independently of the opt-in clipboard.
        let dual_cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("QEMU_HW_CURSOR", "1"),
            ("ENABLE_SECOND_SCREEN", "1"),
        ]);
        let dual_env = env_map(&selkies_env(&dual_cfg, &[]));
        assert_eq!(
            dual_env.get("SELKIES_SECOND_SCREEN").map(String::as_str),
            Some("true")
        );
        assert!(!dual_env.contains_key("SELKIES_USE_BROWSER_CURSORS"));
        assert_eq!(
            dual_env
                .get("SELKIES_ENABLE_BINARY_CLIPBOARD")
                .map(String::as_str),
            Some("false|locked")
        );

        // RDP locks second_screen (even if ENABLE_SECOND_SCREEN=1) and locks binary
        // clipboard (Debian freerdp3-x11 skips image/png), while keeping CSS cursors unlocked.
        let rdp_cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("ENABLE_SECOND_SCREEN", "1"),
        ]);
        let rdp_env = env_map(&selkies_env(&rdp_cfg, &[]));
        assert_eq!(
            rdp_env.get("SELKIES_SECOND_SCREEN").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            rdp_env
                .get("SELKIES_ENABLE_BINARY_CLIPBOARD")
                .map(String::as_str),
            Some("false|locked")
        );
        assert!(!rdp_env.contains_key("SELKIES_USE_BROWSER_CURSORS"));
    }

    #[test]
    fn video_settings_defaults_unlock_all_codecs_crf_cbr_and_respect_overrides() {
        let cfg = load_cfg(&[("QMP_SOCKET", "/run/shm/qmp.sock")]);
        let env = env_map(&selkies_env(&cfg, &[]));
        assert_eq!(
            env.get("SELKIES_ENCODER").map(String::as_str),
            Some("h264enc,h265enc,vp8enc,vp9enc,av1enc,jpeg")
        );
        assert_eq!(
            env.get("SELKIES_RATE_CONTROL_MODE").map(String::as_str),
            Some("crf,cbr")
        );
        assert_eq!(env.get("SELKIES_FRAMERATE").map(String::as_str), Some("60"));
        assert!(!env.contains_key("SELKIES_VIDEO_BITRATE"));
        assert!(!env.contains_key("SELKIES_VIDEO_STREAMING_MODE"));
        assert!(!env.contains_key("SELKIES_VIDEO_FULLCOLOR"));
        assert!(!env.contains_key("SELKIES_VIDEO_10BIT"));

        // Single-codec legacy override & caller VIDEO SETTINGS pass-through.
        let single = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("SELKIES_ENCODER", "x264enc"),
            ("SELKIES_BITRATE", "6000"),
        ]);
        let base = vec![
            ("SELKIES_RATE_CONTROL_MODE".into(), "cbr,crf".into()),
            ("SELKIES_FRAMERATE".into(), "60,8-120".into()),
            ("SELKIES_VIDEO_CRF".into(), "22".into()),
            ("SELKIES_VIDEO_FULLCOLOR".into(), "true".into()),
            ("SELKIES_VIDEO_10BIT".into(), "true".into()),
            ("SELKIES_VIDEO_STREAMING_MODE".into(), "true".into()),
            ("SELKIES_USE_PAINT_OVER_QUALITY".into(), "true".into()),
            ("SELKIES_CPU_ENCODE_THREADING".into(), "true".into()),
            ("SELKIES_WEBCAM_ENCODER".into(), "vp9".into()),
        ];
        let env2 = env_map(&selkies_env(&single, &base));
        assert_eq!(
            env2.get("SELKIES_ENCODER").map(String::as_str),
            Some("h264enc")
        );
        assert_eq!(
            env2.get("SELKIES_VIDEO_BITRATE").map(String::as_str),
            Some("6000")
        );
        assert_eq!(
            env2.get("SELKIES_RATE_CONTROL_MODE").map(String::as_str),
            Some("cbr,crf")
        );
        assert_eq!(
            env2.get("SELKIES_FRAMERATE").map(String::as_str),
            Some("60,8-120")
        );
        assert_eq!(
            env2.get("SELKIES_VIDEO_CRF").map(String::as_str),
            Some("22")
        );
        assert_eq!(
            env2.get("SELKIES_VIDEO_FULLCOLOR").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env2.get("SELKIES_VIDEO_10BIT").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env2.get("SELKIES_VIDEO_STREAMING_MODE").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env2.get("SELKIES_USE_PAINT_OVER_QUALITY")
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env2.get("SELKIES_CPU_ENCODE_THREADING").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env2.get("SELKIES_WEBCAM_ENCODER").map(String::as_str),
            Some("vp9")
        );
    }

    #[test]
    fn counts_established_tcp_peers_on_target_port() {
        let table = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12345
   1: 0100007F:1F90 0100007F:C001 01 00000000:00000000 00:00000000 00000000     0        0 12346
   2: 0100007F:1f90 0100007F:C002 01 00000000:00000000 00:00000000 00000000     0        0 12347
   3: 0100007F:1F90 0100007F:C003 06 00000000:00000000 00:00000000 00000000     0        0 12348
   4: 0100007F:0050 0100007F:C004 01 00000000:00000000 00:00000000 00000000     0        0 12349
";
        assert_eq!(count_established(table, 8080), 2);
        assert_eq!(count_established(table, 80), 1);
        assert_eq!(count_established(table, 443), 0);
    }

    #[test]
    fn pulse_args_include_system_for_root_and_mic_modules_when_enabled() {
        let root_no_mic = pulse_args_for_uid(0, false);
        assert_eq!(root_no_mic.first().map(String::as_str), Some("--system"));
        assert!(!root_no_mic.iter().any(|a| a.contains("SelkiesVirtualMic")));
        assert!(root_no_mic.iter().any(|a| {
            a.contains("module-null-sink sink_name=sq_audio rate=48000 channels=2 format=s16le")
        }));

        let root_mic = pulse_args_for_uid(0, true);
        assert_eq!(root_mic.first().map(String::as_str), Some("--system"));
        assert!(
            root_mic
                .iter()
                .any(|a| a.contains("module-null-sink sink_name=input"))
        );
        assert!(root_mic.iter().any(|a| {
            a.contains("module-virtual-source source_name=SelkiesVirtualMic master=input.monitor")
        }));

        let user_mic = pulse_args_for_uid(1000, true);
        assert_ne!(user_mic.first().map(String::as_str), Some("--system"));
        assert!(user_mic.iter().any(|a| a.contains("SelkiesVirtualMic")));
    }

    #[test]
    fn audio_frame_duration_and_rate_control_passthrough_work_cleanly() {
        let cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("SELKIES_BITRATE", "40000,10000-50000"),
        ]);
        let defaults = env_map(&selkies_env(&cfg, &[]));
        assert_eq!(
            defaults
                .get("SELKIES_AUDIO_FRAME_DURATION_MS")
                .map(String::as_str),
            Some("5")
        );
        assert_eq!(
            defaults.get("SELKIES_VIDEO_BITRATE").map(String::as_str),
            Some("40000,10000-50000")
        );

        let base = vec![
            ("SELKIES_AUDIO_FRAME_DURATION_MS".into(), "10".into()),
            ("SELKIES_RATE_CONTROL_MODE".into(), "cbr,crf".into()),
            ("SELKIES_VIDEO_MIN_QP".into(), "0".into()),
            ("SELKIES_VIDEO_FULLCOLOR".into(), "true".into()),
        ];
        let custom = env_map(&selkies_env(&cfg, &base));
        assert_eq!(
            custom
                .get("SELKIES_AUDIO_FRAME_DURATION_MS")
                .map(String::as_str),
            Some("10")
        );
        assert_eq!(
            custom.get("SELKIES_RATE_CONTROL_MODE").map(String::as_str),
            Some("cbr,crf")
        );
        assert_eq!(
            custom.get("SELKIES_VIDEO_MIN_QP").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            custom.get("SELKIES_VIDEO_FULLCOLOR").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            custom.get("SELKIES_VIDEO_BITRATE").map(String::as_str),
            Some("40000,10000-50000")
        );
    }

    #[test]
    fn parses_wayland_socket_index() {
        assert_eq!(wayland_socket_index("wayland-0"), "0");
        assert_eq!(wayland_socket_index("wayland-2"), "2");
        assert_eq!(wayland_socket_index("custom"), "0");
    }

    #[test]
    fn low_latency_gaming_env_passes_through_unclobbered() {
        // 240 FPS WebRTC gaming profile on BACKEND=dbus.
        let cfg = load_cfg(&[
            ("QMP_SOCKET", "/run/shm/qmp.sock"),
            ("SELKIES_MODE", "WebRTC"),
            ("FPS", "240"),
        ]);
        let base = vec![
            ("SELKIES_CONGESTION_CONTROL".into(), "false".into()),
            ("SELKIES_VIDEO_STREAMING_MODE".into(), "true".into()),
            ("SELKIES_USE_PAINT_OVER_QUALITY".into(), "false".into()),
            ("SELKIES_CPU_ENCODE_THREADING".into(), "false".into()),
            ("SELKIES_AUDIO_SILENCE_GATE".into(), "false".into()),
            ("SELKIES_MODE".into(), "WebRTC".into()),
        ];
        let out = selkies_env(&cfg, &base);
        let env = env_map(&out);
        for (k, v) in [
            ("SELKIES_CONGESTION_CONTROL", "false"),
            ("SELKIES_VIDEO_STREAMING_MODE", "true"),
            ("SELKIES_USE_PAINT_OVER_QUALITY", "false"),
            ("SELKIES_CPU_ENCODE_THREADING", "false"),
            ("SELKIES_AUDIO_SILENCE_GATE", "false"),
            // Canonicalized from validated Config, never the raw inherited value.
            ("SELKIES_MODE", "webrtc"),
            // FPS up to 240 flows into the initial framerate.
            ("SELKIES_FRAMERATE", "240"),
        ] {
            assert_eq!(env.get(k).map(String::as_str), Some(v), "{k}");
        }
        // No key is emitted twice (inherited copy stripped when we own it).
        for k in [
            "SELKIES_MODE",
            "SELKIES_FRAMERATE",
            "SELKIES_CPU_ENCODE_THREADING",
        ] {
            assert_eq!(out.iter().filter(|(key, _)| key == k).count(), 1, "{k}");
        }

        // Caller-supplied framerate range is preserved verbatim alongside FPS=240.
        let ranged = env_map(&selkies_env(
            &cfg,
            &[("SELKIES_FRAMERATE".into(), "240,8-240".into())],
        ));
        assert_eq!(
            ranged.get("SELKIES_FRAMERATE").map(String::as_str),
            Some("240,8-240")
        );

        // FPS above 240 is rejected at config load.
        let too_fast = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/run/shm/qmp.sock".to_string()),
                "FPS" => Some("241".to_string()),
                _ => None,
            },
            |_| Ok(Vec::new()),
        );
        assert!(too_fast.is_err());
    }

    #[test]
    fn selkies_env_passes_through_nvenc_drinode_and_gpu_flags() {
        let cfg = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/run/shm/qmp.sock".to_string()),
                "SELKIES_ENCODER" => Some("nvh264enc,nvhevcenc,h264enc".to_string()),
                _ => None,
            },
            |_| Ok(Vec::new()),
        )
        .unwrap();
        let base = vec![
            ("DRINODE".into(), "/dev/dri/renderD128".into()),
            ("SELKIES_USE_CPU".into(), "false".into()),
            ("NVIDIA_DRIVER_CAPABILITIES".into(), "all".into()),
            ("NVIDIA_VISIBLE_DEVICES".into(), "all".into()),
        ];
        let env = env_map(&selkies_env(&cfg, &base));
        assert_eq!(
            env.get("SELKIES_ENCODER").map(String::as_str),
            Some("nvh264enc,nvhevcenc,h264enc")
        );
        assert_eq!(
            env.get("DRINODE").map(String::as_str),
            Some("/dev/dri/renderD128")
        );
        assert_eq!(
            env.get("SELKIES_USE_CPU").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            env.get("NVIDIA_DRIVER_CAPABILITIES").map(String::as_str),
            Some("all")
        );
        assert_eq!(
            env.get("NVIDIA_VISIBLE_DEVICES").map(String::as_str),
            Some("all")
        );
    }

    #[test]
    fn selkies_env_wires_dbus_webcam_mjpeg_socket_and_sidebar_button() {
        let cfg = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/run/shm/qmp.sock".to_string()),
                "ENABLE_WEBCAM" => Some("1".to_string()),
                "XDG_RUNTIME_DIR" => Some("/run/selkies".to_string()),
                _ => None,
            },
            |_| Ok(Vec::new()),
        )
        .unwrap();
        let env = env_map(&selkies_env(&cfg, &[]));
        assert_eq!(
            env.get("SELKIES_WEBCAM_ENABLED").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            env.get("SELKIES_WEBCAM_PIXEL_FORMAT").map(String::as_str),
            Some("MJPEG")
        );
        assert_eq!(
            env.get("SELKIES_WEBCAM_SOCKET_PATH").map(String::as_str),
            Some("/run/selkies")
        );
        assert_eq!(
            env.get("SELKIES_UI_SIDEBAR_SHOW_WEBCAM")
                .map(String::as_str),
            Some("true")
        );

        // Explicit caller overrides are honored.
        let base = vec![
            ("SELKIES_WEBCAM_PIXEL_FORMAT".into(), "YUYV".into()),
            ("SELKIES_WEBCAM_SOCKET_PATH".into(), "/custom/cam".into()),
        ];
        let env_override = env_map(&selkies_env(&cfg, &base));
        assert_eq!(
            env_override
                .get("SELKIES_WEBCAM_PIXEL_FORMAT")
                .map(String::as_str),
            Some("YUYV")
        );
        assert_eq!(
            env_override
                .get("SELKIES_WEBCAM_SOCKET_PATH")
                .map(String::as_str),
            Some("/custom/cam")
        );
    }

    #[test]
    fn selkies_env_strips_sensitive_host_secrets_and_print_spool_rejects_symlink() {
        let cfg = Config::load_with_reader(
            |k| match k {
                "QMP_SOCKET" => Some("/run/shm/qmp.sock".to_string()),
                _ => None,
            },
            |_| Ok(Vec::new()),
        )
        .unwrap();
        let base = vec![
            ("AUTOMATION_TOKEN".into(), "super-secret-token".into()),
            ("RDP_PASSWORD".into(), "rdp-secret".into()),
            ("RDP_PASSWORD_FILE".into(), "/run/secrets/rdp".into()),
            ("SELKIES_AUTH_USER".into(), "admin".into()),
            ("SELKIES_AUTH_PASSWORD".into(), "basic-secret".into()),
            (
                "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE".into(),
                "/run/secrets/vo".into(),
            ),
        ];
        let env = env_map(&selkies_env(&cfg, &base));
        for stripped in [
            "AUTOMATION_TOKEN",
            "RDP_PASSWORD",
            "RDP_PASSWORD_FILE",
            "SELKIES_AUTH_USER",
            "SELKIES_AUTH_PASSWORD",
            "SELKIES_BASIC_AUTH_VIEWONLY_PASSWORD_FILE",
        ] {
            assert!(
                !env.contains_key(stripped),
                "expected {stripped} to be stripped from selkies child env"
            );
        }

        let tmp = std::env::temp_dir().join("selkies-print-spool-symlink-test");
        let target = std::env::temp_dir().join("selkies-print-spool-target");
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir_all(&tmp);
        let _ = fs::create_dir_all(&target);
        std::os::unix::fs::symlink(&target, &tmp).unwrap();
        assert!(ensure_print_spool_dir(&tmp).is_err());
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir_all(&target);
    }

    #[test]
    fn selkies_231_profile_sets_keys_only_media_player_and_vm_controls() {
        let dbus_cfg = load_cfg(&[("QMP_SOCKET", "/run/shm/qmp.sock")]);
        let dbus_env = env_map(&selkies_env(&dbus_cfg, &[]));
        assert_eq!(
            dbus_env
                .get("SELKIES_KEYBOARD_KEYS_ONLY")
                .map(String::as_str),
            Some("true|locked")
        );
        assert_eq!(
            dbus_env.get("SELKIES_MEDIA_PLAYER").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            dbus_env.get("SELKIES_VM_CONTROLS").map(String::as_str),
            Some("false")
        );

        let rdp_cfg = load_cfg(&[("BACKEND", "rdp"), ("RDP_HOST", "vm-win")]);
        let rdp_env = env_map(&selkies_env(&rdp_cfg, &[]));
        assert!(!rdp_env.contains_key("SELKIES_KEYBOARD_KEYS_ONLY"));
        assert_eq!(
            rdp_env.get("SELKIES_MEDIA_PLAYER").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            rdp_env.get("SELKIES_VM_CONTROLS").map(String::as_str),
            Some("false")
        );
        assert_eq!(
            dbus_env.get("SELKIES_CLIPBOARD_CRLF").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            rdp_env.get("SELKIES_CLIPBOARD_CRLF").map(String::as_str),
            Some("true")
        );

        // Explicit caller override for SELKIES_CLIPBOARD_CRLF (e.g. Linux guests) wins.
        let override_env = env_map(&selkies_env(
            &dbus_cfg,
            &[("SELKIES_CLIPBOARD_CRLF".into(), "false".into())],
        ));
        assert_eq!(
            override_env
                .get("SELKIES_CLIPBOARD_CRLF")
                .map(String::as_str),
            Some("false")
        );
    }

    #[test]
    fn rdp_resize_zero_locks_manual_resolution_and_ui_tools_toggle_controls_port() {
        // RDP_RESIZE=0 locks Selkies resolution to DISPLAY_WIDTH x DISPLAY_HEIGHT.
        let locked = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("DISPLAY_WIDTH", "1600"),
            ("DISPLAY_HEIGHT", "900"),
            ("RDP_RESIZE", "0"),
        ]);
        let locked_env = env_map(&selkies_env(&locked, &[]));
        assert_eq!(
            locked_env.get("SELKIES_ENABLE_RESIZE").map(String::as_str),
            Some("false|locked")
        );
        assert_eq!(
            locked_env
                .get("SELKIES_MANUAL_RESOLUTION")
                .map(String::as_str),
            Some("true|locked")
        );
        assert_eq!(
            locked_env.get("SELKIES_MANUAL_WIDTH").map(String::as_str),
            Some("1600")
        );
        assert_eq!(
            locked_env.get("SELKIES_MANUAL_HEIGHT").map(String::as_str),
            Some("900")
        );
        // ENABLE_UI_TOOLS=true (default) moves selkies to loopback 127.0.0.1:8081.
        assert_eq!(selkies_args(&locked), vec!["--port", "8081"]);
        assert_eq!(
            locked_env.get("SELKIES_BIND_HOST").map(String::as_str),
            Some("127.0.0.1")
        );

        // ENABLE_UI_TOOLS=false restores direct selkies binding on :8080 with --public.
        let direct = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("ENABLE_UI_TOOLS", "false"),
        ]);
        assert_eq!(selkies_args(&direct), vec!["--public", "--port", "8080"]);
        let direct_env = env_map(&selkies_env(&direct, &[]));
        assert_eq!(
            direct_env.get("SELKIES_BIND_HOST").map(String::as_str),
            Some("0.0.0.0")
        );
    }
}
