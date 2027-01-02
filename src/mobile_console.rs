// SPDX-License-Identifier: MPL-2.0
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![forbid(unsafe_code)]

//! Cross-platform built-in HTTP console & mobile bezel UI (`UI_MODE=builtin`
//! or `/sq/mobile*` under `ui_proxy`).
//!
//! Streams frames as change-driven `multipart/x-mixed-replace` MJPEG directly
//! from [`FrameSnapshotHub::subscribe_changes`] (`watch::Receiver<u64>`, zero
//! polling when idle!), exposes PNG/JPEG snapshots, touch/key/type/clipboard
//! endpoints, and tracks an atomic subscriber count so non-Linux hosts
//! never rely on Linux-only `/proc/net/tcp{,6}`.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use crate::automation::{FrameSnapshotHub, encode_jpeg, encode_png};
use crate::checkpoints::CheckpointManager;
use crate::config::{Backend, Config, UiToolsAuthMode};
use crate::dbus::audio::{MicRingBuffer, PcmDropOldestQueue, PcmFormat};
use crate::dbus::serial::SerialConsoleManager;
use crate::files_api::TransferManager;
use crate::types::{CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent, InputEvent, TouchKind};
use crate::ui_proxy::{
    BasicAuthRole, CHECKPOINTS_HTML, DRAWER_CSS, DRAWER_JS, FILES_HTML, ParsedHead, SERIAL_HTML,
    SqToolAuth, classify_basic_auth, handle_checkpoints_route, handle_files_route,
    handle_serial_ws_route, paste_ascii_to_evdev, percent_decode, write_asset_response_inner,
};
use crate::usbredir::{Ds4State, UsbRedirGamepadHandle, UsbRedirWebcamHandle};

pub const MOBILE_HTML: &str = include_str!("../ui/mobile.html");
pub const MOBILE_CSS: &str = include_str!("../ui/mobile.css");
pub const MOBILE_JS: &str = include_str!("../ui/mobile.js");

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_AUDIO_IN_BYTES: usize = 128 * 1024;
const MAX_WEBCAM_FRAME_BYTES: usize = 2 * 1024 * 1024;
const AUDIO_BROADCAST_CAPACITY: usize = 32;
const MAX_CONNECTIONS: usize = 128;
const MJPEG_BOUNDARY: &str = "sqframe";
const DEFAULT_JPEG_QUALITY: u8 = 80;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_LEFTCTRL: u32 = 29;
const KEY_V: u32 = 47;

/// UI runtime mode (`UI_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiMode {
    /// Use external `selkies` bundle when present; otherwise fall back cleanly
    /// to the built-in pure-Rust console without respawning missing binaries.
    #[default]
    Auto,
    /// Always run the external `selkies` / PulseAudio / Xvfb supervisor stack.
    Selkies,
    /// Always run the built-in pure-Rust HTTP/MJPEG console (zero external binaries).
    Builtin,
}

impl UiMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "selkies" => Ok(Self::Selkies),
            "builtin" => Ok(Self::Builtin),
            other => Err(format!(
                "UI_MODE {other:?} must be \"auto\", \"selkies\", or \"builtin\""
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Selkies => "selkies",
            Self::Builtin => "builtin",
        }
    }
}

impl fmt::Display for UiMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Console layout preset (`UI_LAYOUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiLayout {
    #[default]
    Desktop,
    Mobile,
}

impl UiLayout {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "desktop" => Ok(Self::Desktop),
            "mobile" => Ok(Self::Mobile),
            other => Err(format!(
                "UI_LAYOUT {other:?} must be \"desktop\" or \"mobile\""
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
        }
    }
}

impl fmt::Display for UiLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Generic mobile device bezel form factor (`DEVICE_FORM_FACTOR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceFormFactor {
    #[default]
    Phone,
    Tablet,
    Watch,
}

impl DeviceFormFactor {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "phone" => Ok(Self::Phone),
            "tablet" => Ok(Self::Tablet),
            "watch" => Ok(Self::Watch),
            other => Err(format!(
                "DEVICE_FORM_FACTOR {other:?} must be \"phone\", \"tablet\", or \"watch\""
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Tablet => "tablet",
            Self::Watch => "watch",
        }
    }
}

impl fmt::Display for DeviceFormFactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Resolves the effective [`UiMode`] given whether external `selkies` and
/// `pulseaudio` binaries are available.
pub const fn resolve_ui_mode(mode: UiMode, has_selkies: bool, has_pulse: bool) -> UiMode {
    match mode {
        UiMode::Selkies => UiMode::Selkies,
        UiMode::Builtin => UiMode::Builtin,
        UiMode::Auto => {
            if has_selkies && has_pulse {
                UiMode::Selkies
            } else {
                UiMode::Builtin
            }
        }
    }
}

/// Checks whether an executable binary exists on `PATH` (or at an absolute path).
pub fn binary_exists(name: &str) -> bool {
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return is_executable_file(candidate);
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(name);
        if is_executable_file(&full) {
            return true;
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111 != 0))
}

/// Resolves [`UiMode`] against the live host environment.
pub fn effective_ui_mode(mode: UiMode) -> UiMode {
    if mode != UiMode::Auto {
        return mode;
    }
    let has_selkies =
        binary_exists(crate::selkies::DEFAULT_SELKIES_BIN) || binary_exists("selkies");
    let has_pulse = binary_exists("pulseaudio");
    resolve_ui_mode(mode, has_selkies, has_pulse)
}

/// True when the built-in pure-Rust console should bind `SELKIES_PORT` instead
/// of spawning the external `selkies` binary stack.
pub fn should_use_builtin_console(cfg: &Config) -> bool {
    effective_ui_mode(cfg.ui_mode) == UiMode::Builtin
}

/// Configuration for the built-in mobile console HTTP server.
#[derive(Clone)]
pub struct MobileConsoleConfig {
    pub listen_addr: String,
    pub layout: UiLayout,
    pub form_factor: DeviceFormFactor,
    pub display_width: u32,
    pub display_height: u32,
    pub fps: u32,
    pub jpeg_quality: u8,
    pub basic_auth: Option<(String, String)>,
    pub viewonly_password: Option<String>,
    pub token: Option<String>,
    pub auth_mode: UiToolsAuthMode,
    pub ui_tools_enabled: bool,
    pub serial_enabled: bool,
    pub guest_os: Option<String>,
}

impl MobileConsoleConfig {
    pub fn from_config(cfg: &Config) -> Self {
        let host = if cfg.selkies_bind_host.trim().is_empty() {
            "0.0.0.0"
        } else {
            cfg.selkies_bind_host.trim()
        };
        let listen_addr = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", cfg.selkies_port)
        } else {
            format!("{host}:{}", cfg.selkies_port)
        };
        let basic_auth = cfg.auth_enabled().then(|| {
            (
                cfg.selkies_auth_user.clone(),
                cfg.selkies_auth_password.clone(),
            )
        });
        let viewonly_password =
            (!cfg.viewonly_password.is_empty()).then(|| cfg.viewonly_password.clone());
        Self {
            listen_addr,
            layout: cfg.ui_layout,
            form_factor: cfg.device_form_factor,
            display_width: cfg.display_width,
            display_height: cfg.display_height,
            fps: cfg.fps,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            basic_auth,
            viewonly_password,
            token: cfg.automation_token.clone(),
            auth_mode: cfg.ui_tools_auth,
            ui_tools_enabled: cfg.enable_ui_tools,
            serial_enabled: cfg.backend == Backend::DBus && cfg.automation_enable_serial,
            guest_os: cfg.guest_os.clone(),
        }
    }

    pub fn min_frame_interval(&self) -> Duration {
        let fps = self.fps.clamp(5, 60);
        Duration::from_millis(1000 / u64::from(fps))
    }
}

/// Broadcast hub fanning out guest PCM playback chunks from
/// [`PcmDropOldestQueue`] to zero or more HTTP audio listeners in
/// `UI_MODE=builtin` (zero PulseAudio dependency on macOS and Linux).
pub struct BuiltinAudioHub {
    tx: broadcast::Sender<Arc<Vec<u8>>>,
    format_rx: watch::Receiver<PcmFormat>,
}

impl BuiltinAudioHub {
    pub fn new(format_rx: watch::Receiver<PcmFormat>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(AUDIO_BROADCAST_CAPACITY);
        Arc::new(Self { tx, format_rx })
    }

    pub fn format(&self) -> PcmFormat {
        *self.format_rx.borrow()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Arc<Vec<u8>>> {
        self.tx.subscribe()
    }

    pub fn publish(&self, chunk: Vec<u8>) {
        if !chunk.is_empty() && self.tx.receiver_count() > 0 {
            let _ = self.tx.send(Arc::new(chunk));
        }
    }
}

/// Drains `queue` and fans out guest PCM chunks into a [`BuiltinAudioHub`].
/// Continues draining when zero listeners are connected so QEMU audio never
/// accumulates standing drops or backpressure.
pub fn spawn_builtin_audio_fanout(
    queue: Arc<PcmDropOldestQueue>,
    mut shutdown: watch::Receiver<bool>,
) -> (Arc<BuiltinAudioHub>, tokio::task::JoinHandle<()>) {
    let hub = BuiltinAudioHub::new(queue.subscribe_format());
    let hub_task = Arc::clone(&hub);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                chunk = queue.pop() => {
                    let Some(pcm) = chunk else {
                        break;
                    };
                    hub_task.publish(pcm);
                }
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
        }
    });
    (hub, task)
}

/// Optional live media & peripheral handles wired into the built-in console
/// (`audio` playback/mic over D-Bus audio, `webcam` UVC MJPEG and `gamepad`
/// DS4 HID over `usbredir`).
#[derive(Clone, Default)]
pub struct MobileMediaHandles {
    pub audio_out: Option<Arc<BuiltinAudioHub>>,
    pub mic_ring: Option<Arc<MicRingBuffer>>,
    pub webcam: Option<UsbRedirWebcamHandle>,
    pub gamepad: Option<UsbRedirGamepadHandle>,
}

/// Shared runtime state passed into mobile route handlers.
#[derive(Clone)]
pub struct MobileConsoleState {
    pub layout: UiLayout,
    pub form_factor: DeviceFormFactor,
    pub display_width: u32,
    pub display_height: u32,
    pub fps: u32,
    pub jpeg_quality: u8,
    pub min_frame_interval: Duration,
    pub hub: Option<Arc<FrameSnapshotHub>>,
    pub input_tx: Option<mpsc::Sender<InputEvent>>,
    pub serial: Option<Arc<SerialConsoleManager>>,
    pub transfers: Option<Arc<TransferManager>>,
    pub checkpoints: Option<Arc<CheckpointManager>>,
    pub subscriber_count: Arc<AtomicUsize>,
    pub mode_label: &'static str,
    pub media: MobileMediaHandles,
}

/// RAII guard incrementing `subscriber_count` while an MJPEG client is connected.
struct SubscriberGuard {
    counter: Arc<AtomicUsize>,
}

impl SubscriberGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self { counter }
    }
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Maps generic mobile & navigation key names (plus W3C DOM `KeyboardEvent.code`
/// names such as `"Backspace"`, `"KeyA"`, `"ArrowLeft"`, `"F5"`) to Linux `evdev`
/// keycodes.
pub fn parse_mobile_key_name(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().replace('-', "_").as_str() {
        "home" | "homepage" => Some(172),
        "nav_home" | "key_home" => Some(102),
        "back" => Some(158),
        "recents" | "app_switcher" | "switcher" => Some(580),
        "menu" => Some(139),
        "power" | "lock" | "sleep" => Some(116),
        "wake" | "wakeup" => Some(143),
        "volup" | "volumeup" | "volume_up" => Some(115),
        "voldown" | "volumedown" | "volume_down" => Some(114),
        "mute" => Some(113),
        "play_pause" | "playpause" => Some(164),
        "enter" | "return" => Some(28),
        "backspace" | "del" => Some(14),
        "delete" => Some(111),
        "insert" => Some(110),
        "end" => Some(107),
        "pageup" | "page_up" => Some(104),
        "pagedown" | "page_down" => Some(109),
        "tab" => Some(15),
        "escape" | "esc" => Some(1),
        "space" => Some(57),
        "up" | "arrowup" => Some(103),
        "down" | "arrowdown" => Some(108),
        "left" | "arrowleft" => Some(105),
        "right" | "arrowright" => Some(106),
        _ => crate::keymap::dom_code_to_evdev(trimmed),
    }
}

/// Runs the standalone built-in HTTP console on `config.listen_addr`.
pub async fn run_mobile_console(
    config: MobileConsoleConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    subscriber_count: Arc<AtomicUsize>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_mobile_console_with_tools(
        config,
        hub,
        input_tx,
        None,
        None,
        subscriber_count,
        shutdown,
    )
    .await
}

/// Runs the standalone built-in HTTP console with optional shared
/// [`TransferManager`] (`/sq/mobile/files/*`) and [`CheckpointManager`]
/// (`/sq/mobile/checkpoints*`). Fails closed whenever either capability is
/// omitted or disabled.
pub async fn run_mobile_console_with_tools(
    config: MobileConsoleConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    transfers: Option<Arc<TransferManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    subscriber_count: Arc<AtomicUsize>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_mobile_console_full(
        config,
        hub,
        input_tx,
        transfers,
        checkpoints,
        MobileMediaHandles::default(),
        subscriber_count,
        shutdown,
    )
    .await
}

/// Runs the standalone built-in HTTP console with full tools + media parity
/// (files, checkpoints, audio out/in, virtual UVC webcam, virtual DS4 gamepad).
#[allow(clippy::too_many_arguments)]
pub async fn run_mobile_console_full(
    config: MobileConsoleConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    transfers: Option<Arc<TransferManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    media: MobileMediaHandles,
    subscriber_count: Arc<AtomicUsize>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_mobile_console_with_serial(
        config,
        hub,
        input_tx,
        None,
        transfers,
        checkpoints,
        media,
        subscriber_count,
        shutdown,
    )
    .await
}

/// Runs the standalone built-in HTTP console with full tools + serial + media
/// parity (`/sq/serial`, `/sq/serial/ws`, `/sq/drawer.*`, `/sq/meta`, files,
/// checkpoints, audio out/in, virtual UVC webcam, virtual DS4 gamepad).
#[allow(clippy::too_many_arguments)]
pub async fn run_mobile_console_with_serial(
    config: MobileConsoleConfig,
    hub: Arc<FrameSnapshotHub>,
    input_tx: mpsc::Sender<InputEvent>,
    serial: Option<Arc<SerialConsoleManager>>,
    transfers: Option<Arc<TransferManager>>,
    checkpoints: Option<Arc<CheckpointManager>>,
    media: MobileMediaHandles,
    subscriber_count: Arc<AtomicUsize>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(&config.listen_addr)
        .await
        .map_err(|e| format!("bind builtin mobile console {}: {e}", config.listen_addr))?;
    info!(
        target: "mobile_console",
        listen = %config.listen_addr,
        layout = config.layout.as_str(),
        form_factor = config.form_factor.as_str(),
        fps = config.fps,
        ui_tools_enabled = config.ui_tools_enabled,
        serial_enabled = config.ui_tools_enabled && config.serial_enabled,
        files_enabled = transfers.as_ref().is_some_and(|t| t.jail().is_enabled()),
        checkpoints_enabled = checkpoints.as_ref().is_some_and(|c| c.is_enabled()),
        audio_enabled = media.audio_out.is_some(),
        mic_enabled = media.mic_ring.is_some(),
        webcam_enabled = media.webcam.is_some(),
        gamepad_enabled = media.gamepad.is_some(),
        "built-in console listening"
    );

    let state = MobileConsoleState {
        layout: config.layout,
        form_factor: config.form_factor,
        display_width: config.display_width,
        display_height: config.display_height,
        fps: config.fps,
        jpeg_quality: config.jpeg_quality,
        min_frame_interval: config.min_frame_interval(),
        hub: Some(hub),
        input_tx: Some(input_tx),
        serial,
        transfers,
        checkpoints,
        subscriber_count,
        mode_label: "builtin",
        media,
    };

    let sem = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((mut stream, _)) => {
                        let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                            let _ = write_json(&mut stream, 503, json!({"error": "too many connections"})).await;
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let st = state.clone();
                        let cfg = config.clone();
                        let sd = shutdown.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(err) = handle_standalone_conn(stream, cfg, st, sd).await {
                                debug!(target: "mobile_console", err = %err, "console conn closed");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(target: "mobile_console", err = %err, "accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

async fn handle_standalone_conn(
    mut stream: TcpStream,
    cfg: MobileConsoleConfig,
    state: MobileConsoleState,
    shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let Some(req) = tokio::time::timeout(Duration::from_secs(15), read_head(&mut stream))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "header timeout"))??
    else {
        return Ok(());
    };

    let is_files_route = req.path.starts_with("/sq/mobile/files/")
        || (cfg.ui_tools_enabled && req.path.starts_with("/sq/files/"));
    let is_ckpt_route = req.path == "/sq/mobile/checkpoints"
        || req.path.starts_with("/sq/mobile/checkpoints/")
        || (cfg.ui_tools_enabled
            && (req.path == "/sq/checkpoints" || req.path.starts_with("/sq/checkpoints/")));
    let is_sq_ui_route = cfg.ui_tools_enabled
        && matches!(
            req.path.as_str(),
            "/sq/drawer.css"
                | "/sq/drawer.js"
                | "/sq/meta"
                | "/sq/serial"
                | "/sq/serial/ws"
                | "/sq/files"
        );
    let is_tool_route = is_files_route || is_ckpt_route || is_sq_ui_route;
    let is_ticket_download = matches!(req.method.as_str(), "GET" | "HEAD")
        && (req.path == "/sq/mobile/files/download"
            || (cfg.ui_tools_enabled && req.path == "/sq/files/download"))
        && req.query.contains_key("ticket");

    let basic_role = classify_basic_auth(
        &req.headers,
        cfg.basic_auth.as_ref(),
        cfg.viewonly_password.as_deref(),
    );

    // View-only sessions are strictly denied from tool routes (even GET/HEAD)
    // and from all mutating requests.
    if basic_role == BasicAuthRole::ViewOnly
        && (is_tool_route || (req.method != "GET" && req.method != "HEAD"))
    {
        return write_json(&mut stream, 403, json!({"error": "view-only session"})).await;
    }

    // Enforce Basic auth (or Bearer token) whenever configured (except opaque
    // single-use `?ticket=` downloads which carry their own capability token).
    if !is_ticket_download && cfg.basic_auth.is_some() {
        let auth_hdr = req.headers.get("authorization").map(String::as_str);
        let bearer_ok = cfg
            .token
            .as_deref()
            .filter(|t| !t.is_empty())
            .is_some_and(|tok| check_bearer_header(auth_hdr, tok));
        if basic_role != BasicAuthRole::ReadWrite && !bearer_ok {
            let extra = [("WWW-Authenticate", "Basic realm=\"selkies-mobile\"")];
            return write_response(
                &mut stream,
                401,
                "application/json",
                &extra,
                br#"{"error":"authentication required"}"#,
                false,
            )
            .await;
        }
    }

    // Mutating requests require CSRF header or Authorization and same-origin.
    if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        if !same_origin_ok(&req.headers) {
            return write_json(&mut stream, 403, json!({"error": "cross-origin rejected"})).await;
        }
        let has_csrf = req
            .headers
            .get("x-selkies-csrf")
            .is_some_and(|v| v.trim() == "1");
        let has_auth = req.headers.contains_key("authorization");
        if !has_csrf && !has_auth {
            return write_json(
                &mut stream,
                403,
                json!({"error": "missing X-Selkies-CSRF: 1 or Authorization header"}),
            )
            .await;
        }
    }

    // Delegate `/sq/serial*`, `/sq/drawer.*`, `/sq/meta`, `/sq/{mobile/}files*`,
    // and `/sq/{mobile/}checkpoints*` directly to `ui_proxy`'s shared handlers
    // without buffering bodies (preserves zero-OOM streaming, Range downloads,
    // resumable uploads, WebSocket serial upgrade, and identical auth/caps).
    if is_tool_route {
        let auth = SqToolAuth {
            basic_auth: cfg.basic_auth,
            token: cfg.token,
            auth_mode: cfg.auth_mode,
        };
        if is_sq_ui_route {
            return match (req.method.as_str(), req.path.as_str()) {
                ("GET" | "HEAD", "/sq/drawer.css") => {
                    write_asset_response_inner(
                        &mut stream,
                        "text/css; charset=utf-8",
                        DRAWER_CSS.as_bytes(),
                        req.method == "HEAD",
                    )
                    .await
                }
                ("GET" | "HEAD", "/sq/drawer.js") => {
                    write_asset_response_inner(
                        &mut stream,
                        "application/javascript; charset=utf-8",
                        DRAWER_JS.as_bytes(),
                        req.method == "HEAD",
                    )
                    .await
                }
                ("GET" | "HEAD", "/sq/serial") => {
                    if !cfg.serial_enabled {
                        return write_json(
                            &mut stream,
                            404,
                            json!({"error": "serial console disabled (AUTOMATION_ENABLE_SERIAL=false)"}),
                        )
                        .await;
                    }
                    write_asset_response_inner(
                        &mut stream,
                        "text/html; charset=utf-8",
                        SERIAL_HTML.as_bytes(),
                        req.method == "HEAD",
                    )
                    .await
                }
                ("GET", "/sq/serial/ws") => {
                    let mapped = ParsedHead::from_parts(
                        req.method,
                        req.path,
                        req.query,
                        req.headers,
                        req.leftover,
                    );
                    handle_serial_ws_route(
                        stream,
                        mapped,
                        cfg.serial_enabled,
                        state.serial,
                        state.hub,
                        state.input_tx,
                        &auth,
                        basic_role,
                        shutdown,
                    )
                    .await
                }
                ("GET" | "HEAD", "/sq/files") => {
                    write_asset_response_inner(
                        &mut stream,
                        "text/html; charset=utf-8",
                        FILES_HTML.as_bytes(),
                        req.method == "HEAD",
                    )
                    .await
                }
                ("GET" | "HEAD", "/sq/meta") => {
                    let serial_attached =
                        state.serial.as_ref().is_some_and(|s| s.status().attached);
                    let effective_basic = auth.effective_basic_ui_auth();
                    let has_token = auth.token.as_deref().is_some_and(|t| !t.is_empty());
                    let basic_misconfigured =
                        auth.auth_mode == UiToolsAuthMode::Basic && !effective_basic;
                    let auth_mode = if effective_basic { "basic" } else { "bearer" };
                    let token_required = !effective_basic && (has_token || basic_misconfigured);
                    let files_enabled = state
                        .transfers
                        .as_ref()
                        .is_some_and(|t| t.jail().is_enabled());
                    let files_mode = state
                        .transfers
                        .as_ref()
                        .map_or("none", |t| t.jail().mode_name());
                    let files_chunk_bytes = state
                        .transfers
                        .as_ref()
                        .map_or(0, |t| t.config().chunk_bytes);
                    let files_auth_required =
                        has_token || auth.basic_auth.is_some() || basic_misconfigured;
                    let checkpoints_enabled =
                        state.checkpoints.as_ref().is_some_and(|c| c.is_enabled());
                    let detected_os = match cfg
                        .guest_os
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("windows") => "windows",
                        Some("macos") => "macos",
                        Some("linux") => "linux",
                        _ => "unknown",
                    };
                    let payload = json!({
                        "ui_tools": true,
                        "auth_mode": auth_mode,
                        "token_required": token_required,
                        "detected_os": detected_os,
                        "serial_enabled": cfg.serial_enabled,
                        "serial_attached": serial_attached,
                        "serial_auth_required": !effective_basic,
                        "files_enabled": files_enabled,
                        "files_mode": files_mode,
                        "files_auth_required": files_auth_required,
                        "files_token_required": token_required,
                        "files_streaming": true,
                        "files_chunk_bytes": files_chunk_bytes,
                        "checkpoints_enabled": checkpoints_enabled,
                        "checkpoints_auth_required": !effective_basic,
                        "cad_available": false,
                        "paste_type_available": false,
                        "power_controls_available": false,
                    });
                    let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
                    write_response(
                        &mut stream,
                        200,
                        "application/json",
                        &[("Cache-Control", "no-store")],
                        &bytes,
                        req.method == "HEAD",
                    )
                    .await
                }
                _ => write_json(&mut stream, 404, json!({"error": "endpoint not found"})).await,
            };
        }
        if is_files_route {
            let mapped_path = if let Some(rest) = req.path.strip_prefix("/sq/mobile/files/") {
                format!("/sq/files/{rest}")
            } else {
                req.path
            };
            let mapped = ParsedHead::from_parts(
                req.method,
                mapped_path,
                req.query,
                req.headers,
                req.leftover,
            );
            return handle_files_route(stream, mapped, state.transfers, &auth, basic_role).await;
        }
        if req.method == "GET"
            && req.path == "/sq/checkpoints"
            && state.checkpoints.as_ref().is_some_and(|c| c.is_enabled())
            && !req
                .headers
                .get("authorization")
                .is_some_and(|v| v.trim_start().starts_with("Bearer "))
            && req
                .headers
                .get("accept")
                .is_some_and(|a| a.contains("text/html"))
        {
            return write_asset_response_inner(
                &mut stream,
                "text/html; charset=utf-8",
                CHECKPOINTS_HTML.as_bytes(),
                false,
            )
            .await;
        }
        let mapped_path = if let Some(rest) = req.path.strip_prefix("/sq/mobile/checkpoints") {
            format!("/sq/checkpoints{rest}")
        } else {
            req.path
        };
        let mapped = ParsedHead::from_parts(
            req.method,
            mapped_path,
            req.query,
            req.headers,
            req.leftover,
        );
        return handle_checkpoints_route(stream, mapped, state.checkpoints, &auth, basic_role)
            .await;
    }

    // Serve mobile HTML at root `/` when built-in mode is active.
    if matches!(req.method.as_str(), "GET" | "HEAD") && req.path == "/" {
        let html = rewrite_root_html_paths(MOBILE_HTML);
        return write_html(&mut stream, html.as_bytes(), req.method == "HEAD").await;
    }

    let body_limit = match req.path.as_str() {
        "/sq/mobile/webcam" => MAX_WEBCAM_FRAME_BYTES,
        "/sq/mobile/audio/in" => MAX_AUDIO_IN_BYTES,
        _ => MAX_BODY_BYTES,
    };

    let body = if matches!(req.method.as_str(), "POST" | "PUT") {
        match read_body(&mut stream, &req.headers, &req.leftover, body_limit).await {
            Ok(b) => b,
            Err(msg) => return write_json(&mut stream, 400, json!({"error": msg})).await,
        }
    } else {
        Vec::new()
    };

    handle_mobile_route(
        stream,
        &req.method,
        &req.path,
        &req.query,
        &body,
        state,
        shutdown,
    )
    .await
}

/// Rewrites `./mobile.{css,js}` asset references for root `/` responses so
/// relative paths keep working behind subpath reverse proxies.
pub fn rewrite_root_html_paths(html: &str) -> String {
    html.replace("./mobile.css", "./sq/mobile.css")
        .replace("./mobile.js", "./sq/mobile.js")
}

/// Shared router serving `/sq/mobile*` both from `run_mobile_console` and from
/// `src/ui_proxy.rs`.
pub async fn handle_mobile_route(
    mut stream: TcpStream,
    method: &str,
    path: &str,
    query: &HashMap<String, String>,
    body: &[u8],
    state: MobileConsoleState,
    shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    match (method, path) {
        ("GET" | "HEAD", "/sq/mobile" | "/sq/mobile/") => {
            // `/sq/mobile` resolves relative `./mobile.{css,js}` against `/sq/`;
            // `/sq/mobile/` resolves relative `../mobile.{css,js}` against `/sq/`.
            let html = if path == "/sq/mobile/" {
                MOBILE_HTML
                    .replace("./mobile.css", "../mobile.css")
                    .replace("./mobile.js", "../mobile.js")
            } else {
                MOBILE_HTML.to_string()
            };
            write_html(&mut stream, html.as_bytes(), method == "HEAD").await
        }
        ("GET" | "HEAD", "/sq/mobile.css") => {
            write_response(
                &mut stream,
                200,
                "text/css; charset=utf-8",
                &[("Cache-Control", "no-cache")],
                MOBILE_CSS.as_bytes(),
                method == "HEAD",
            )
            .await
        }
        ("GET" | "HEAD", "/sq/mobile.js") => {
            write_response(
                &mut stream,
                200,
                "application/javascript; charset=utf-8",
                &[("Cache-Control", "no-cache")],
                MOBILE_JS.as_bytes(),
                method == "HEAD",
            )
            .await
        }
        ("GET" | "HEAD", "/sq/mobile/meta") => {
            let (width, height, frame_seq) = state
                .hub
                .as_ref()
                .and_then(|h| h.dimensions_and_seq())
                .unwrap_or((state.display_width, state.display_height, 0));
            let clip_avail = state.hub.as_ref().is_some_and(|h| h.has_clipboard());
            let audio_fmt = state
                .media
                .audio_out
                .as_ref()
                .map(|a| a.format())
                .unwrap_or_default();
            let mic_fmt = state
                .media
                .mic_ring
                .as_ref()
                .map(|m| m.format())
                .unwrap_or_default();
            let webcam_res = state
                .media
                .webcam
                .as_ref()
                .and_then(|w| w.negotiated_resolution())
                .map(|(w, h)| json!([w, h]));
            let payload = json!({
                "mode": state.mode_label,
                "layout": state.layout.as_str(),
                "form_factor": state.form_factor.as_str(),
                "width": width,
                "height": height,
                "fps": state.fps,
                "frame_seq": frame_seq,
                "subscribers": state.subscriber_count.load(Ordering::Acquire),
                "input_available": state.input_tx.is_some(),
                "clipboard_available": clip_avail,
                "power_controls_available": state.input_tx.is_some(),
                "files_enabled": state.transfers.as_ref().is_some_and(|t| t.jail().is_enabled()),
                "checkpoints_enabled": state.checkpoints.as_ref().is_some_and(|c| c.is_enabled()),
                "serial_attached": state.serial.as_ref().is_some_and(|s| s.status().attached),
                "audio_available": state.media.audio_out.is_some(),
                "audio_rate": audio_fmt.rate,
                "audio_channels": audio_fmt.channels,
                "mic_available": state.media.mic_ring.is_some(),
                "mic_rate": mic_fmt.rate,
                "mic_channels": mic_fmt.channels,
                "webcam_available": state.media.webcam.is_some(),
                "webcam_streaming": state.media.webcam.as_ref().is_some_and(|w| w.is_streaming()),
                "webcam_resolution": webcam_res,
                "gamepad_available": state.media.gamepad.is_some(),
                "gamepad_ready": state.media.gamepad.as_ref().is_some_and(|g| g.is_ready()),
            });
            let bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
            write_response(
                &mut stream,
                200,
                "application/json",
                &[("Cache-Control", "no-store")],
                &bytes,
                method == "HEAD",
            )
            .await
        }
        ("GET", "/sq/mobile/frame") => handle_frame(&mut stream, query, &state).await,
        ("GET", "/sq/mobile/stream") => handle_mjpeg_stream(&mut stream, &state, shutdown).await,
        ("GET", "/sq/mobile/audio") => {
            handle_audio_stream(&mut stream, query, &state, shutdown).await
        }
        ("POST", "/sq/mobile/audio/in") => handle_audio_in(&mut stream, query, body, &state).await,
        ("POST", "/sq/mobile/webcam") => handle_webcam_frame(&mut stream, body, &state).await,
        ("POST", "/sq/mobile/gamepad") => handle_gamepad_state(&mut stream, body, &state).await,
        ("POST", "/sq/mobile/touch") => handle_touch(&mut stream, body, &state).await,
        ("POST", "/sq/mobile/key") => handle_key(&mut stream, body, &state).await,
        ("POST", "/sq/mobile/type") => handle_type(&mut stream, body, &state).await,
        ("GET", "/sq/mobile/clipboard") => handle_get_clipboard(&mut stream, &state).await,
        ("POST", "/sq/mobile/clipboard") => handle_set_clipboard(&mut stream, body, &state).await,
        _ => {
            write_json(
                &mut stream,
                404,
                json!({"error": "mobile endpoint not found"}),
            )
            .await
        }
    }
}

async fn handle_frame(
    stream: &mut TcpStream,
    query: &HashMap<String, String>,
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(hub) = state.hub.as_ref() else {
        return write_json(stream, 503, json!({"error": "frame hub unavailable"})).await;
    };
    hub.request_refresh(Duration::from_millis(250)).await;
    let Some(snap) = hub.snapshot() else {
        return write_json(stream, 503, json!({"error": "no frame available yet"})).await;
    };
    let format = query
        .get("format")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "jpeg".to_string());
    let scale = query
        .get("scale")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|s| matches!(s, 1 | 2 | 4))
        .unwrap_or(1);
    let quality = query
        .get("quality")
        .and_then(|v| v.parse::<u8>().ok())
        .map(|q| q.clamp(20, 98))
        .unwrap_or(state.jpeg_quality);

    let seq_str = snap.frame_seq.to_string();
    let encoded = tokio::task::spawn_blocking(move || match format.as_str() {
        "png" => {
            encode_png(snap.width, snap.height, &snap.pixels, None, scale).map(|b| ("image/png", b))
        }
        _ => encode_jpeg(snap.width, snap.height, &snap.pixels, None, scale, quality)
            .map(|b| ("image/jpeg", b)),
    })
    .await
    .map_err(io::Error::other)?;

    match encoded {
        Ok((ct, bytes)) => {
            write_response(
                stream,
                200,
                ct,
                &[
                    ("Cache-Control", "no-store"),
                    ("X-Frame-Seq", seq_str.as_str()),
                ],
                &bytes,
                false,
            )
            .await
        }
        Err(err) => write_json(stream, 500, json!({"error": err})).await,
    }
}

/// Change-driven `multipart/x-mixed-replace` MJPEG stream backed by
/// [`FrameSnapshotHub::subscribe_changes`] (`watch::Receiver<u64>`).
/// Sends zero bytes and burns zero CPU when the framebuffer is idle.
async fn handle_mjpeg_stream(
    stream: &mut TcpStream,
    state: &MobileConsoleState,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let Some(hub) = state.hub.as_ref() else {
        return write_json(stream, 503, json!({"error": "frame hub unavailable"})).await;
    };

    let _sub_guard = SubscriberGuard::new(Arc::clone(&state.subscriber_count));
    let _waiter_guard = hub.acquire_waiter();
    let mut changes = hub.subscribe_changes();

    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary={MJPEG_BOUNDARY}\r\nCache-Control: no-store, no-cache, must-revalidate\r\nPragma: no-cache\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    // Trigger a single initial refresh for on-demand backends.
    hub.request_refresh(Duration::from_millis(250)).await;
    let mut last_seq = 0u64;
    let mut last_sent = Instant::now() - state.min_frame_interval;
    let mut sent_frames = 0u64;
    let mut last_jpeg: Option<Vec<u8>> = None;

    loop {
        let mut emitted = false;
        if let Some(snap) = hub.snapshot()
            && snap.frame_seq != last_seq
        {
            let elapsed = last_sent.elapsed();
            if elapsed < state.min_frame_interval {
                let wait = state.min_frame_interval - elapsed;
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = shutdown.changed() => break,
                }
                continue;
            }
            let seq = snap.frame_seq;
            let quality = state.jpeg_quality;
            let jpeg = tokio::task::spawn_blocking(move || {
                encode_jpeg(snap.width, snap.height, &snap.pixels, None, 1, quality)
            })
            .await
            .map_err(io::Error::other)?;
            let Ok(bytes) = jpeg else {
                break;
            };
            let part_hdr = format!(
                "--{MJPEG_BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nX-Frame-Seq: {seq}\r\n\r\n",
                bytes.len()
            );
            if stream.write_all(part_hdr.as_bytes()).await.is_err()
                || stream.write_all(&bytes).await.is_err()
                || stream.write_all(b"\r\n").await.is_err()
                || stream.flush().await.is_err()
            {
                break;
            }
            last_seq = seq;
            last_sent = Instant::now();
            sent_frames = sent_frames.saturating_add(1);
            last_jpeg = Some(bytes);
            emitted = true;
        }

        // Wait on frame changes, client EOF, shutdown, or a bounded idle tick:
        // - Before the first frame (sent_frames == 0): re-trigger refresh every 500ms while guest boots.
        // - After the first frame (sent_frames == 1): re-emit once at 120ms so Chromium's
        //   multipart/x-mixed-replace <img> decoder receives the boundary delimiter and paints
        //   static desktops immediately.
        // - Steady idle (sent_frames >= 2): lightweight 3s keepalive so proxies never time out.
        let idle_wait = if sent_frames == 0 {
            Duration::from_millis(500)
        } else if sent_frames == 1 {
            Duration::from_millis(120)
        } else {
            Duration::from_secs(3)
        };
        let mut eof_buf = [0u8; 1];
        let mut timed_out = false;
        tokio::select! {
            res = changes.changed() => {
                if res.is_err() {
                    break;
                }
            }
            _ = tokio::time::sleep(idle_wait) => {
                timed_out = true;
            }
            res = stream.readable() => {
                if res.is_err() {
                    break;
                }
                match stream.try_read(&mut eof_buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
        if timed_out && !emitted {
            if sent_frames == 0 {
                hub.request_refresh(Duration::from_millis(250)).await;
            } else if let Some(ref bytes) = last_jpeg {
                let part_hdr = format!(
                    "--{MJPEG_BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\nX-Frame-Seq: {last_seq}\r\n\r\n",
                    bytes.len()
                );
                if stream.write_all(part_hdr.as_bytes()).await.is_err()
                    || stream.write_all(bytes).await.is_err()
                    || stream.write_all(b"\r\n").await.is_err()
                    || stream.flush().await.is_err()
                {
                    break;
                }
                last_sent = Instant::now();
                sent_frames = sent_frames.saturating_add(1);
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct TouchReq {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    slot: u64,
    x: f64,
    y: f64,
    #[serde(default)]
    x2: Option<f64>,
    #[serde(default)]
    y2: Option<f64>,
    #[serde(default)]
    normalized: bool,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    surface_w: Option<u32>,
    #[serde(default)]
    surface_h: Option<u32>,
}

async fn handle_touch(
    stream: &mut TcpStream,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(tx) = state.input_tx.as_ref() else {
        return write_json(stream, 503, json!({"error": "input unavailable"})).await;
    };
    let req: TouchReq = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return write_json(stream, 400, json!({"error": format!("invalid JSON: {e}")})).await;
        }
    };
    let (hub_w, hub_h) = state
        .hub
        .as_ref()
        .and_then(|h| h.dimensions())
        .unwrap_or((state.display_width, state.display_height));
    let sw = req.surface_w.filter(|&w| w > 0).unwrap_or(hub_w).max(1);
    let sh = req.surface_h.filter(|&h| h > 0).unwrap_or(hub_h).max(1);

    let to_px = |x: f64, y: f64| -> (f64, f64) {
        if req.normalized {
            (
                x.clamp(0.0, 1.0) * (sw as f64),
                y.clamp(0.0, 1.0) * (sh as f64),
            )
        } else {
            (x.clamp(0.0, sw as f64), y.clamp(0.0, sh as f64))
        }
    };

    let (px, py) = to_px(req.x, req.y);
    let send_one = |kind: TouchKind, x: f64, y: f64| {
        tx.send(InputEvent::Touch {
            console_idx: 0,
            kind,
            slot: req.slot,
            x,
            y,
            surface_w: sw,
            surface_h: sh,
        })
    };

    match req.kind.trim().to_ascii_lowercase().as_str() {
        "down" | "begin" => {
            let _ = send_one(TouchKind::Begin, px, py).await;
        }
        "move" | "update" => {
            let _ = send_one(TouchKind::Update, px, py).await;
        }
        "up" | "end" => {
            let _ = send_one(TouchKind::End, px, py).await;
        }
        "cancel" => {
            let _ = send_one(TouchKind::Cancel, px, py).await;
        }
        "tap" => {
            let hold = Duration::from_millis(req.duration_ms.unwrap_or(40).clamp(10, 2000));
            let _ = send_one(TouchKind::Begin, px, py).await;
            tokio::time::sleep(hold).await;
            let _ = send_one(TouchKind::End, px, py).await;
        }
        "swipe" => {
            let (Some(x2), Some(y2)) = (req.x2, req.y2) else {
                return write_json(stream, 400, json!({"error": "swipe requires x2 and y2"})).await;
            };
            let (px2, py2) = to_px(x2, y2);
            let total_ms = req.duration_ms.unwrap_or(240).clamp(40, 2000);
            let steps = 12u32;
            let step_dur = Duration::from_millis((total_ms / u64::from(steps)).max(8));
            let _ = send_one(TouchKind::Begin, px, py).await;
            for i in 1..=steps {
                let t = (i as f64) / (steps as f64);
                let _ = send_one(TouchKind::Update, px + (px2 - px) * t, py + (py2 - py) * t).await;
                tokio::time::sleep(step_dur).await;
            }
            let _ = send_one(TouchKind::End, px2, py2).await;
        }
        other => {
            return write_json(
                stream,
                400,
                json!({"error": format!("unsupported touch kind {other:?}")}),
            )
            .await;
        }
    }

    write_json(stream, 200, json!({"ok": true})).await
}

#[derive(Deserialize)]
struct KeyReq {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    evdev_code: Option<u32>,
    #[serde(default)]
    action: Option<String>,
}

async fn handle_key(
    stream: &mut TcpStream,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(tx) = state.input_tx.as_ref() else {
        return write_json(stream, 503, json!({"error": "input unavailable"})).await;
    };
    let req: KeyReq = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return write_json(stream, 400, json!({"error": format!("invalid JSON: {e}")})).await;
        }
    };
    let action = req
        .action
        .as_deref()
        .unwrap_or("tap")
        .trim()
        .to_ascii_lowercase();
    if matches!(action.as_str(), "release_all" | "release-all") {
        let _ = tx.send(InputEvent::ReleaseAll).await;
        return write_json(stream, 200, json!({"ok": true, "released_all": true})).await;
    }
    let code = match (req.evdev_code, req.key.as_deref()) {
        (Some(c), _) => c,
        (None, Some(name)) => match parse_mobile_key_name(name) {
            Some(c) => c,
            None => {
                return write_json(
                    stream,
                    400,
                    json!({"error": format!("unknown key {name:?}")}),
                )
                .await;
            }
        },
        (None, None) => {
            return write_json(stream, 400, json!({"error": "key or evdev_code required"})).await;
        }
    };
    match action.as_str() {
        "down" => {
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: code,
                    pressed: true,
                })
                .await;
        }
        "up" => {
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: code,
                    pressed: false,
                })
                .await;
        }
        "tap" | "" => {
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: code,
                    pressed: true,
                })
                .await;
            tokio::time::sleep(Duration::from_millis(35)).await;
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: code,
                    pressed: false,
                })
                .await;
        }
        other => {
            return write_json(
                stream,
                400,
                json!({"error": format!("unsupported key action {other:?}")}),
            )
            .await;
        }
    }
    write_json(stream, 200, json!({"ok": true, "evdev_code": code})).await
}

#[derive(Deserialize)]
struct TypeReq {
    text: String,
    #[serde(default)]
    paste: bool,
}

async fn handle_type(
    stream: &mut TcpStream,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let req: TypeReq = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return write_json(stream, 400, json!({"error": format!("invalid JSON: {e}")})).await;
        }
    };
    let normalized = req.text.replace("\r\n", "\n");
    if normalized.is_empty() || normalized.len() > 4096 {
        return write_json(stream, 400, json!({"error": "text must be 1..=4096 bytes"})).await;
    }

    let all_ascii = normalized
        .chars()
        .all(|c| paste_ascii_to_evdev(c).is_some());
    if req.paste || !all_ascii {
        let Some(hub) = state.hub.as_ref() else {
            return write_json(stream, 503, json!({"error": "clipboard hub unavailable"})).await;
        };
        if let Err(err) = hub
            .send_clipboard(ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: normalized.clone(),
            })
            .await
        {
            return write_json(stream, 503, json!({"error": err})).await;
        }
        if let Some(tx) = state.input_tx.as_ref() {
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: KEY_LEFTCTRL,
                    pressed: true,
                })
                .await;
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: KEY_V,
                    pressed: true,
                })
                .await;
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: KEY_V,
                    pressed: false,
                })
                .await;
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: KEY_LEFTCTRL,
                    pressed: false,
                })
                .await;
        }
        return write_json(
            stream,
            200,
            json!({"ok": true, "method": "clipboard", "length": normalized.len()}),
        )
        .await;
    }

    let Some(tx) = state.input_tx.as_ref() else {
        return write_json(stream, 503, json!({"error": "input unavailable"})).await;
    };
    for ch in normalized.chars() {
        let Some((code, shift)) = paste_ascii_to_evdev(ch) else {
            continue;
        };
        if shift {
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: KEY_LEFTSHIFT,
                    pressed: true,
                })
                .await;
        }
        let _ = tx
            .send(InputEvent::Key {
                evdev_code: code,
                pressed: true,
            })
            .await;
        tokio::time::sleep(Duration::from_millis(12)).await;
        let _ = tx
            .send(InputEvent::Key {
                evdev_code: code,
                pressed: false,
            })
            .await;
        if shift {
            let _ = tx
                .send(InputEvent::Key {
                    evdev_code: KEY_LEFTSHIFT,
                    pressed: false,
                })
                .await;
        }
    }
    write_json(
        stream,
        200,
        json!({"ok": true, "method": "keys", "length": normalized.len()}),
    )
    .await
}

async fn handle_get_clipboard(
    stream: &mut TcpStream,
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(hub) = state.hub.as_ref() else {
        return write_json(stream, 503, json!({"error": "clipboard hub unavailable"})).await;
    };
    let snap = hub.clipboard_snapshot();
    write_json(
        stream,
        200,
        json!({
            "available": hub.has_clipboard(),
            "text": snap.text,
            "has_png": snap.png.is_some(),
            "seq": snap.seq,
        }),
    )
    .await
}

#[derive(Deserialize)]
struct ClipReq {
    text: String,
}

async fn handle_set_clipboard(
    stream: &mut TcpStream,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(hub) = state.hub.as_ref() else {
        return write_json(stream, 503, json!({"error": "clipboard hub unavailable"})).await;
    };
    let req: ClipReq = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return write_json(stream, 400, json!({"error": format!("invalid JSON: {e}")})).await;
        }
    };
    match hub
        .send_clipboard(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: req.text,
        })
        .await
    {
        Ok(seq) => write_json(stream, 200, json!({"ok": true, "seq": seq})).await,
        Err(err) => write_json(stream, 503, json!({"error": err})).await,
    }
}

fn build_streaming_wav_header(rate: u32, channels: u16) -> [u8; 44] {
    let ch = channels.max(1);
    let bits: u16 = 16;
    let block_align = ch.saturating_mul(bits / 8);
    let byte_rate = rate.saturating_mul(u32::from(block_align));
    let mut hdr = [0u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&ch.to_le_bytes());
    hdr[24..28].copy_from_slice(&rate.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&bits.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    hdr
}

async fn write_http_chunk(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let prefix = format!("{:x}\r\n", data.len());
    stream.write_all(prefix.as_bytes()).await?;
    stream.write_all(data).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await
}

/// Streams live guest PCM audio over chunked HTTP for WebAudio playback
/// (`Content-Type: application/octet-stream` by default, or `audio/wav` with
/// `?format=wav`). Automatically skips lagged chunks so slow browsers never
/// accumulate standing audio latency.
async fn handle_audio_stream(
    stream: &mut TcpStream,
    query: &HashMap<String, String>,
    state: &MobileConsoleState,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let Some(audio_hub) = state.media.audio_out.as_ref() else {
        return write_json(stream, 503, json!({"error": "audio output unavailable"})).await;
    };
    let fmt = audio_hub.format();
    let wav = query
        .get("format")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("wav"));
    let content_type = if wav {
        "audio/wav"
    } else {
        "application/octet-stream"
    };
    let mut rx = audio_hub.subscribe();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\nCache-Control: no-store, no-cache, must-revalidate\r\nX-Content-Type-Options: nosniff\r\nX-Audio-Rate: {}\r\nX-Audio-Channels: {}\r\nX-Audio-Format: {}\r\nConnection: close\r\n\r\n",
        fmt.rate, fmt.channels, fmt.pacat_format
    );
    stream.write_all(head.as_bytes()).await?;
    if wav {
        let wav_hdr = build_streaming_wav_header(fmt.rate, fmt.channels.clamp(1, 8) as u16);
        write_http_chunk(stream, &wav_hdr).await?;
    } else {
        stream.flush().await?;
    }

    let mut eof_buf = [0u8; 1];
    loop {
        tokio::select! {
            res = rx.recv() => {
                match res {
                    Ok(chunk) => {
                        if write_http_chunk(stream, &chunk).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            res = stream.readable() => {
                if res.is_err() {
                    break;
                }
                match stream.try_read(&mut eof_buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(_) => break,
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    let _ = stream.write_all(b"0\r\n\r\n").await;
    let _ = stream.flush().await;
    Ok(())
}

/// Converts `s16le` PCM between mono/stereo and sample rates using linear
/// interpolation so browser `AudioContext` capture rates (44.1 / 48 kHz mono)
/// match QEMU's negotiated `AudioInListener` format cleanly.
fn convert_s16le_pcm(
    input: &[u8],
    in_rate: u32,
    in_channels: u32,
    out_rate: u32,
    out_channels: u32,
) -> Vec<u8> {
    let in_ch = in_channels.clamp(1, 2) as usize;
    let out_ch = out_channels.clamp(1, 2) as usize;
    let in_frame = in_ch * 2;
    let whole_bytes = (input.len() / in_frame) * in_frame;
    let trimmed = &input[..whole_bytes];
    if trimmed.is_empty() {
        return Vec::new();
    }
    let ir = in_rate.clamp(8_000, 192_000);
    let or = out_rate.clamp(8_000, 192_000);
    if ir == or && in_ch == out_ch {
        return trimmed.to_vec();
    }
    let in_frames = trimmed.len() / in_frame;
    let read_sample = |frame_idx: usize, ch: usize| -> i16 {
        let idx = frame_idx.min(in_frames - 1) * in_frame + ch.min(in_ch - 1) * 2;
        i16::from_le_bytes([trimmed[idx], trimmed[idx + 1]])
    };
    let out_frames =
        ((in_frames as u64).saturating_mul(u64::from(or)) / u64::from(ir)).max(1) as usize;
    let mut out = Vec::with_capacity(out_frames * out_ch * 2);
    let ratio = f64::from(ir) / f64::from(or);
    for i in 0..out_frames {
        let pos = (i as f64) * ratio;
        let idx0 = (pos.floor() as usize).min(in_frames - 1);
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = pos - (idx0 as f64);
        let sample_ch = |ch: usize| -> i16 {
            let s0 = f64::from(read_sample(idx0, ch));
            let s1 = f64::from(read_sample(idx1, ch));
            (s0 + (s1 - s0) * frac)
                .round()
                .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
        };
        if out_ch == 1 {
            let v = if in_ch == 1 {
                sample_ch(0)
            } else {
                ((i32::from(sample_ch(0)) + i32::from(sample_ch(1))) / 2) as i16
            };
            out.extend_from_slice(&v.to_le_bytes());
        } else {
            let left = sample_ch(0);
            let right = if in_ch == 1 { left } else { sample_ch(1) };
            out.extend_from_slice(&left.to_le_bytes());
            out.extend_from_slice(&right.to_le_bytes());
        }
    }
    out
}

async fn handle_audio_in(
    stream: &mut TcpStream,
    query: &HashMap<String, String>,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(mic_ring) = state.media.mic_ring.as_ref() else {
        return write_json(stream, 503, json!({"error": "microphone unavailable"})).await;
    };
    if body.is_empty() {
        return write_json(stream, 400, json!({"error": "empty audio payload"})).await;
    }
    let fmt = mic_ring.format();
    let in_rate = query
        .get("rate")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&r| (8_000..=192_000).contains(&r))
        .unwrap_or(fmt.rate);
    let in_channels = query
        .get("channels")
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&c| matches!(c, 1 | 2))
        .unwrap_or(fmt.channels);
    let pcm = if fmt.pacat_format == "s16le" && matches!(fmt.channels, 1 | 2) {
        convert_s16le_pcm(body, in_rate, in_channels, fmt.rate, fmt.channels)
    } else {
        let fb = fmt.frame_bytes.max(1);
        let aligned = (body.len() / fb) * fb;
        body[..aligned].to_vec()
    };
    let pushed = pcm.len();
    if pushed == 0 {
        return write_json(
            stream,
            400,
            json!({"error": "audio chunk shorter than one frame"}),
        )
        .await;
    }
    mic_ring.push(&pcm);
    write_json(
        stream,
        200,
        json!({
            "ok": true,
            "bytes": pushed,
            "rate": fmt.rate,
            "channels": fmt.channels,
        }),
    )
    .await
}

async fn handle_webcam_frame(
    stream: &mut TcpStream,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(webcam) = state.media.webcam.as_ref() else {
        return write_json(stream, 503, json!({"error": "virtual webcam unavailable"})).await;
    };
    if body.len() < 4 || body[0] != 0xFF || body[1] != 0xD8 {
        return write_json(
            stream,
            400,
            json!({"error": "expected JPEG image body (missing SOI 0xFFD8)"}),
        )
        .await;
    }
    let bytes = body.len();
    webcam.push_mjpeg_frame(body.to_vec());
    let resolution = webcam.negotiated_resolution().map(|(w, h)| json!([w, h]));
    write_json(
        stream,
        200,
        json!({
            "ok": true,
            "bytes": bytes,
            "streaming": webcam.is_streaming(),
            "resolution": resolution,
        }),
    )
    .await
}

#[derive(Deserialize, Default)]
struct GamepadReq {
    #[serde(default)]
    reset: bool,
    #[serde(default)]
    lx: Option<f32>,
    #[serde(default)]
    ly: Option<f32>,
    #[serde(default)]
    rx: Option<f32>,
    #[serde(default)]
    ry: Option<f32>,
    #[serde(default)]
    l2: Option<f32>,
    #[serde(default)]
    r2: Option<f32>,
    #[serde(default)]
    hat: Option<u8>,
    #[serde(default)]
    dpad_up: bool,
    #[serde(default)]
    dpad_down: bool,
    #[serde(default)]
    dpad_left: bool,
    #[serde(default)]
    dpad_right: bool,
    #[serde(default)]
    buttons: Option<u32>,
    #[serde(default)]
    square: bool,
    #[serde(default)]
    cross: bool,
    #[serde(default)]
    circle: bool,
    #[serde(default)]
    triangle: bool,
    #[serde(default)]
    l1: bool,
    #[serde(default)]
    r1: bool,
    #[serde(default)]
    l2_btn: bool,
    #[serde(default)]
    r2_btn: bool,
    #[serde(default)]
    share: bool,
    #[serde(default)]
    options: bool,
    #[serde(default)]
    l3: bool,
    #[serde(default)]
    r3: bool,
    #[serde(default)]
    ps: bool,
    #[serde(default)]
    touchpad: bool,
}

fn axis_f32_to_u8(v: f32) -> u8 {
    let clamped = v.clamp(-1.0, 1.0);
    let scaled = if clamped < 0.0 {
        128.0 + clamped * 128.0
    } else {
        128.0 + clamped * 127.0
    };
    scaled.round().clamp(0.0, 255.0) as u8
}

fn trigger_f32_to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round().clamp(0.0, 255.0) as u8
}

fn dpad_to_ds4_hat(up: bool, down: bool, left: bool, right: bool) -> u8 {
    let u = up && !down;
    let d = down && !up;
    let l = left && !right;
    let r = right && !left;
    match (u, r, d, l) {
        (true, false, false, false) => 0,
        (true, true, false, false) => 1,
        (false, true, false, false) => 2,
        (false, true, true, false) => 3,
        (false, false, true, false) => 4,
        (false, false, true, true) => 5,
        (false, false, false, true) => 6,
        (true, false, false, true) => 7,
        _ => 8,
    }
}

async fn handle_gamepad_state(
    stream: &mut TcpStream,
    body: &[u8],
    state: &MobileConsoleState,
) -> io::Result<()> {
    let Some(gamepad) = state.media.gamepad.as_ref() else {
        return write_json(stream, 503, json!({"error": "virtual gamepad unavailable"})).await;
    };
    let req: GamepadReq = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            return write_json(stream, 400, json!({"error": format!("invalid JSON: {e}")})).await;
        }
    };
    let ds4 = if req.reset {
        Ds4State::default()
    } else {
        let mut buttons = req.buttons.unwrap_or(0) & 0x0003_FFF0;
        let l2 = req.l2.map(trigger_f32_to_u8).unwrap_or(0);
        let r2 = req.r2.map(trigger_f32_to_u8).unwrap_or(0);
        if req.square {
            buttons |= Ds4State::SQUARE;
        }
        if req.cross {
            buttons |= Ds4State::CROSS;
        }
        if req.circle {
            buttons |= Ds4State::CIRCLE;
        }
        if req.triangle {
            buttons |= Ds4State::TRIANGLE;
        }
        if req.l1 {
            buttons |= Ds4State::L1;
        }
        if req.r1 {
            buttons |= Ds4State::R1;
        }
        if req.l2_btn || l2 > 20 {
            buttons |= Ds4State::L2;
        }
        if req.r2_btn || r2 > 20 {
            buttons |= Ds4State::R2;
        }
        if req.share {
            buttons |= Ds4State::SHARE;
        }
        if req.options {
            buttons |= Ds4State::OPTIONS;
        }
        if req.l3 {
            buttons |= Ds4State::L3;
        }
        if req.r3 {
            buttons |= Ds4State::R3;
        }
        if req.ps {
            buttons |= Ds4State::PS;
        }
        if req.touchpad {
            buttons |= Ds4State::TOUCHPAD;
        }
        let hat = req.hat.map(|h| h.min(8)).unwrap_or_else(|| {
            dpad_to_ds4_hat(req.dpad_up, req.dpad_down, req.dpad_left, req.dpad_right)
        });
        Ds4State {
            lx: req.lx.map(axis_f32_to_u8).unwrap_or(128),
            ly: req.ly.map(axis_f32_to_u8).unwrap_or(128),
            rx: req.rx.map(axis_f32_to_u8).unwrap_or(128),
            ry: req.ry.map(axis_f32_to_u8).unwrap_or(128),
            l2,
            r2,
            hat,
            buttons,
            ..Ds4State::default()
        }
    };
    gamepad.set_state(ds4);
    write_json(
        stream,
        200,
        json!({
            "ok": true,
            "ready": gamepad.is_ready(),
        }),
    )
    .await
}

// ---------------------------------------------------------------------------
// Minimal standalone HTTP helpers (no external HTTP framework dependency)
// ---------------------------------------------------------------------------

struct ParsedReq {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    leftover: Vec<u8>,
}

async fn read_head<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<ParsedReq>> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers exceed limit",
            ));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return if buf.is_empty() {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof"))
            };
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = std::str::from_utf8(&buf[..end - 4])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-utf8 headers"))?;
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let (Some(method), Some(target), Some(_ver)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed request line",
        ));
    };
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let (path, qs) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_qs(q)),
        None => (target.to_string(), HashMap::new()),
    };
    Ok(Some(ParsedReq {
        method: method.to_string(),
        path,
        query: qs,
        headers,
        leftover: buf[end..].to_vec(),
    }))
}

fn parse_qs(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

async fn read_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    headers: &HashMap<String, String>,
    leftover: &[u8],
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let len = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if len > max_bytes {
        return Err(format!("request body exceeds {max_bytes} bytes"));
    }
    let mut out = Vec::with_capacity(len);
    let take = len.min(leftover.len());
    out.extend_from_slice(&leftover[..take]);
    let mut tmp = [0u8; 4096];
    while out.len() < len {
        let want = (len - out.len()).min(tmp.len());
        let n = stream
            .read(&mut tmp[..want])
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&tmp[..n]);
    }
    Ok(out)
}

fn check_bearer_header(header: Option<&str>, token: &str) -> bool {
    let Some(raw) = header else {
        return false;
    };
    let Some(got) = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
    else {
        return false;
    };
    constant_time_eq(got.trim().as_bytes(), token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

fn same_origin_ok(headers: &HashMap<String, String>) -> bool {
    let Some(origin) = headers.get("origin") else {
        return true;
    };
    let Some(host) = headers.get("host") else {
        return false;
    };
    let origin_host = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .unwrap_or(origin);
    origin_host.eq_ignore_ascii_case(host)
}

async fn write_html(stream: &mut TcpStream, body: &[u8], head_only: bool) -> io::Result<()> {
    let extra = [
        (
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' blob: data:; connect-src 'self'; base-uri 'none'; object-src 'none'; frame-ancestors 'self'",
        ),
        ("Cache-Control", "no-cache"),
    ];
    write_response(
        stream,
        200,
        "text/html; charset=utf-8",
        &extra,
        body,
        head_only,
    )
    .await
}

async fn write_json(stream: &mut TcpStream, status: u16, value: Value) -> io::Result<()> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    write_response(stream, status, "application/json", &[], &body, false).await
}

async fn write_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    extra: &[(&str, &str)],
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Response",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !head_only {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_ui_mode_cleanly() {
        assert_eq!(
            resolve_ui_mode(UiMode::Builtin, true, true),
            UiMode::Builtin
        );
        assert_eq!(
            resolve_ui_mode(UiMode::Selkies, false, false),
            UiMode::Selkies
        );
        assert_eq!(resolve_ui_mode(UiMode::Auto, true, true), UiMode::Selkies);
        assert_eq!(resolve_ui_mode(UiMode::Auto, true, false), UiMode::Builtin);
        assert_eq!(resolve_ui_mode(UiMode::Auto, false, true), UiMode::Builtin);
        assert_eq!(resolve_ui_mode(UiMode::Auto, false, false), UiMode::Builtin);
    }

    #[test]
    fn parses_mode_layout_and_form_factor() {
        assert_eq!(UiMode::parse("").unwrap(), UiMode::Auto);
        assert_eq!(UiMode::parse("builtin").unwrap(), UiMode::Builtin);
        assert_eq!(UiMode::parse("SELKIES").unwrap(), UiMode::Selkies);
        assert!(UiMode::parse("vnc").is_err());

        assert_eq!(UiLayout::parse("").unwrap(), UiLayout::Desktop);
        assert_eq!(UiLayout::parse("mobile").unwrap(), UiLayout::Mobile);
        assert!(UiLayout::parse("tv").is_err());

        assert_eq!(
            DeviceFormFactor::parse("").unwrap(),
            DeviceFormFactor::Phone
        );
        assert_eq!(
            DeviceFormFactor::parse("tablet").unwrap(),
            DeviceFormFactor::Tablet
        );
        assert_eq!(
            DeviceFormFactor::parse("watch").unwrap(),
            DeviceFormFactor::Watch
        );
        assert!(DeviceFormFactor::parse("fridge").is_err());
    }

    #[test]
    fn embedded_mobile_assets_are_zero_cdn_and_generic() {
        for asset in [MOBILE_HTML, MOBILE_CSS, MOBILE_JS] {
            let lower = asset.to_ascii_lowercase();
            assert!(!lower.contains("http://"), "unexpected http:// URL");
            assert!(!lower.contains("https://"), "unexpected https:// URL");
            assert!(!lower.contains("jsdelivr"), "unexpected CDN reference");
            assert!(!lower.contains("unpkg"), "unexpected CDN reference");
            assert!(!lower.contains("googleapis"), "unexpected CDN reference");
            assert!(!lower.contains("android"), "must stay vendor-neutral");
            assert!(!lower.contains("ios"), "must stay vendor-neutral");
        }
        assert!(rewrite_root_html_paths(MOBILE_HTML).contains("./sq/mobile.css"));
        assert!(rewrite_root_html_paths(MOBILE_HTML).contains("./sq/mobile.js"));
    }

    #[test]
    fn mobile_key_name_mapping_covers_quick_actions() {
        assert_eq!(parse_mobile_key_name("home"), Some(172));
        assert_eq!(parse_mobile_key_name("back"), Some(158));
        assert_eq!(parse_mobile_key_name("recents"), Some(580));
        assert_eq!(parse_mobile_key_name("app-switcher"), Some(580));
        assert_eq!(parse_mobile_key_name("power"), Some(116));
        assert_eq!(parse_mobile_key_name("lock"), Some(116));
        assert_eq!(parse_mobile_key_name("volup"), Some(115));
        assert_eq!(parse_mobile_key_name("voldown"), Some(114));
        assert_eq!(parse_mobile_key_name("mute"), Some(113));
        assert_eq!(parse_mobile_key_name("unknown_xyz"), None);
    }

    #[tokio::test]
    async fn mobile_console_serves_meta_frame_mjpeg_and_dispatches_input() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        hub.update_full_bgra_owned(4, 4, vec![0x40u8; 4 * 4 * 4])
            .unwrap();
        let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(16);
        let subs = Arc::new(AtomicUsize::new(0));
        let (sd_tx, sd_rx) = watch::channel(false);

        let cfg = MobileConsoleConfig {
            listen_addr: format!("127.0.0.1:{port}"),
            layout: UiLayout::Mobile,
            form_factor: DeviceFormFactor::Phone,
            display_width: 1080,
            display_height: 2400,
            fps: 30,
            jpeg_quality: 80,
            basic_auth: None,
            viewonly_password: None,
            token: None,
            auth_mode: UiToolsAuthMode::Bearer,
            ui_tools_enabled: true,
            serial_enabled: false,
            guest_os: None,
        };
        let task = tokio::spawn(run_mobile_console(
            cfg,
            Arc::clone(&hub),
            input_tx,
            Arc::clone(&subs),
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        // GET / serves mobile HTML with rewritten ./sq/mobile.{css,js} paths.
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 200"));
        assert!(text.contains("./sq/mobile.css"));

        // GET /sq/mobile/meta returns JSON metadata.
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /sq/mobile/meta HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        buf.clear();
        s.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.contains("\"mode\":\"builtin\""));
        assert!(text.contains("\"form_factor\":\"phone\""));
        assert!(text.contains("\"width\":4"));

        // GET /sq/mobile/frame?format=png returns a PNG snapshot.
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /sq/mobile/frame?format=png HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        buf.clear();
        s.read_to_end(&mut buf).await.unwrap();
        assert!(buf.windows(8).any(|w| w == b"\x89PNG\r\n\x1a\n"));

        // GET /sq/mobile/stream increments atomic subscriber_count and pushes MJPEG.
        let mut stream_conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream_conn
            .write_all(b"GET /sq/mobile/stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut chunk = vec![0u8; 2048];
        let n = stream_conn.read(&mut chunk).await.unwrap();
        let head = String::from_utf8_lossy(&chunk[..n]);
        assert!(head.contains("multipart/x-mixed-replace; boundary=sqframe"));
        assert_eq!(subs.load(Ordering::Acquire), 1);

        // Closing the stream decrements subscriber_count back to 0 even with NO new frame!
        drop(stream_conn);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(subs.load(Ordering::Acquire), 0);

        // POST /sq/mobile/touch requires CSRF header.
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let body = br#"{"kind":"down","normalized":true,"x":0.5,"y":0.5}"#;
        let req = format!(
            "POST /sq/mobile/touch HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let _ = s.write_all(body).await;
        buf.clear();
        if let Err(err) = s.read_to_end(&mut buf).await {
            assert_eq!(err.kind(), std::io::ErrorKind::ConnectionReset, "{err}");
        }
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 403"));

        // POST /sq/mobile/touch with CSRF dispatches InputEvent::Touch.
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "POST /sq/mobile/touch HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        buf.clear();
        s.read_to_end(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"));
        assert!(matches!(
            input_rx.try_recv().unwrap(),
            InputEvent::Touch {
                kind: TouchKind::Begin,
                ..
            }
        ));

        // POST /sq/mobile/key dispatches InputEvent::Key (down + up).
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let kbody = br#"{"key":"home","action":"down"}"#;
        let req = format!(
            "POST /sq/mobile/key HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n",
            kbody.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        s.write_all(kbody).await.unwrap();
        buf.clear();
        s.read_to_end(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200"));
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 172,
                pressed: true
            }
        );

        // Fail-closed: standalone without tools rejects /sq/mobile/files/* (403) and /sq/mobile/checkpoints* (404).
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /sq/mobile/files/list HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        buf.clear();
        s.read_to_end(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 403"));

        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(b"GET /sq/mobile/checkpoints HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        buf.clear();
        s.read_to_end(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 404"));

        let _ = sd_tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn mobile_console_exposes_files_and_checkpoints_with_shared_auth_and_fail_closed_gates() {
        use crate::checkpoints::{CheckpointConfig, CheckpointManager};
        use crate::config::FileTransferMode;
        use crate::files_api::{JailedFiles, TransferConfig, TransferManager};

        let tmp = std::env::temp_dir().join(format!("sq-mobile-tools-test-{}", std::process::id()));
        let files_dir = tmp.join("files");
        let ckpt_dir = tmp.join("ckpt");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&files_dir).unwrap();
        std::fs::create_dir_all(&ckpt_dir).unwrap();

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, _input_rx) = mpsc::channel::<InputEvent>(8);
        let transfers = Arc::new(TransferManager::new(
            JailedFiles::new(files_dir.clone(), FileTransferMode::Both),
            TransferConfig::default(),
        ));
        let checkpoints = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: ckpt_dir,
                max_unpinned: 4,
                max_pinned: 2,
                min_free_bytes: 1024,
                auto_prune: true,
            },
            None,
            None,
        ));
        let subs = Arc::new(AtomicUsize::new(0));
        let (sd_tx, sd_rx) = watch::channel(false);

        let token = "test-mobile-token-0123456789";
        let cfg = MobileConsoleConfig {
            listen_addr: format!("127.0.0.1:{port}"),
            layout: UiLayout::Mobile,
            form_factor: DeviceFormFactor::Phone,
            display_width: 1080,
            display_height: 2400,
            fps: 30,
            jpeg_quality: 80,
            basic_auth: Some(("admin".to_string(), "rw-pass".to_string())),
            viewonly_password: Some("ro-pass".to_string()),
            token: Some(token.to_string()),
            auth_mode: UiToolsAuthMode::Bearer,
            ui_tools_enabled: true,
            serial_enabled: false,
            guest_os: None,
        };
        let task = tokio::spawn(run_mobile_console_with_tools(
            cfg,
            hub,
            input_tx,
            Some(transfers),
            Some(checkpoints),
            subs,
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        async fn send_req(port: u16, req: &[u8]) -> Vec<u8> {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            buf
        }

        // Basic auth headers (admin:rw-pass and viewer:ro-pass).
        let rw_hdr = "Basic YWRtaW46cnctcGFzcw==";
        let ro_hdr = "Basic dmlld2VyOnJvLXBhc3M=";
        let bearer_hdr = format!("Bearer {token}");

        // 1. Unauthenticated /sq/mobile/files/list and /sq/mobile/checkpoints -> 401.
        let r = send_req(
            port,
            b"GET /sq/mobile/files/list HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 401"));
        let r = send_req(
            port,
            b"GET /sq/mobile/checkpoints HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 401"));

        // 2. View-only Basic auth denied even on GET for tool routes -> 403.
        let r = send_req(
            port,
            format!("GET /sq/mobile/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {ro_hdr}\r\n\r\n").as_bytes(),
        ).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 403"));
        let r = send_req(
            port,
            format!("GET /sq/mobile/checkpoints HTTP/1.1\r\nHost: localhost\r\nAuthorization: {ro_hdr}\r\n\r\n").as_bytes(),
        ).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 403"));

        // 3. Bearer mode rejects read-write Basic-only request on privileged routes -> 401.
        let r = send_req(
            port,
            format!("GET /sq/mobile/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n").as_bytes(),
        ).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 401"));

        // 4. /sq/mobile/meta reports both tools enabled.
        let r = send_req(
            port,
            format!("GET /sq/mobile/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n").as_bytes(),
        ).await;
        let text = String::from_utf8_lossy(&r);
        assert!(text.contains("\"files_enabled\":true"), "meta: {text}");
        assert!(
            text.contains("\"checkpoints_enabled\":true"),
            "meta: {text}"
        );

        // 5. Checkpoints list + capabilities succeed with Bearer token.
        let r = send_req(
            port,
            format!("GET /sq/mobile/checkpoints HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n").as_bytes(),
        ).await;
        let text = String::from_utf8_lossy(&r);
        assert!(
            text.starts_with("HTTP/1.1 200") && text.contains("\"checkpoints\":[]"),
            "ckpt: {text}"
        );

        let r = send_req(
            port,
            format!("GET /sq/mobile/checkpoints/capabilities HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n").as_bytes(),
        ).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 200"));

        // 6. Files mkdir, streaming PUT upload, list, download-ticket, and unauthenticated ticket download.
        let mk_body = br#"{"path":"sub"}"#;
        let r = send_req(
            port,
            format!(
                "POST /sq/mobile/files/mkdir HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                mk_body.len()
            )
            .into_bytes()
            .into_iter()
            .chain(mk_body.iter().copied())
            .collect::<Vec<_>>()
            .as_slice(),
        ).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 200"));

        let payload = b"hello-mobile-stream";
        let r = send_req(
            port,
            format!(
                "PUT /sq/mobile/files/upload?path=sub HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\nX-Selkies-CSRF: 1\r\nX-Filename: greet.txt\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            )
            .into_bytes()
            .into_iter()
            .chain(payload.iter().copied())
            .collect::<Vec<_>>()
            .as_slice(),
        ).await;
        let text = String::from_utf8_lossy(&r);
        assert!(
            text.starts_with("HTTP/1.1 200") && text.contains("greet.txt"),
            "upload: {text}"
        );

        let r = send_req(
            port,
            format!("GET /sq/mobile/files/list?path=sub HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n").as_bytes(),
        ).await;
        let text = String::from_utf8_lossy(&r);
        assert!(
            text.starts_with("HTTP/1.1 200") && text.contains("greet.txt"),
            "list: {text}"
        );

        let tkt_body = br#"{"path":"sub/greet.txt"}"#;
        let r = send_req(
            port,
            format!(
                "POST /sq/mobile/files/download-ticket HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                tkt_body.len()
            )
            .into_bytes()
            .into_iter()
            .chain(tkt_body.iter().copied())
            .collect::<Vec<_>>()
            .as_slice(),
        ).await;
        let text = String::from_utf8_lossy(&r);
        assert!(text.starts_with("HTTP/1.1 200"), "ticket: {text}");
        let body_json: Value =
            serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
        let ticket = body_json["ticket"].as_str().unwrap();

        // Ticket download works WITHOUT Basic/Bearer auth.
        let r = send_req(
            port,
            format!(
                "GET /sq/mobile/files/download?ticket={ticket} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        let dl_text = String::from_utf8_lossy(&r);
        assert!(
            dl_text.starts_with("HTTP/1.1 200") && dl_text.ends_with("hello-mobile-stream"),
            "ticket dl: {dl_text}"
        );

        let _ = sd_tx.send(true);
        let _ = task.await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn builtin_media_parity_audio_mic_webcam_gamepad() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, _input_rx) = mpsc::channel(16);
        let subs = Arc::new(AtomicUsize::new(0));
        let (sd_tx, sd_rx) = watch::channel(false);

        let audio_q = PcmDropOldestQueue::new(16);
        let (audio_out, audio_task) =
            spawn_builtin_audio_fanout(Arc::clone(&audio_q), sd_rx.clone());
        let mic_ring = MicRingBuffer::new(48_000 * 4 / 2);
        let webcam = UsbRedirWebcamHandle::new_for_test();
        webcam.set_test_streaming(640, 480);
        let gamepad = UsbRedirGamepadHandle::new_for_test();

        let media = MobileMediaHandles {
            audio_out: Some(Arc::clone(&audio_out)),
            mic_ring: Some(Arc::clone(&mic_ring)),
            webcam: Some(webcam.clone()),
            gamepad: Some(gamepad.clone()),
        };

        let cfg = MobileConsoleConfig {
            listen_addr: format!("127.0.0.1:{port}"),
            layout: UiLayout::Mobile,
            form_factor: DeviceFormFactor::Phone,
            display_width: 390,
            display_height: 844,
            fps: 30,
            jpeg_quality: 80,
            basic_auth: Some(("admin".to_string(), "pw".to_string())),
            viewonly_password: Some("ro".to_string()),
            token: Some("tok".to_string()),
            auth_mode: UiToolsAuthMode::Basic,
            ui_tools_enabled: true,
            serial_enabled: false,
            guest_os: None,
        };
        let task = tokio::spawn(run_mobile_console_full(
            cfg,
            Arc::clone(&hub),
            input_tx,
            None,
            None,
            media,
            subs,
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(60)).await;

        async fn send_req(port: u16, req: &[u8]) -> Vec<u8> {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            buf
        }

        let rw_auth = "Authorization: Bearer tok";
        let vo_b64 = base64_encode("admin:ro");

        // 1. /sq/mobile/meta advertises all 4 media capabilities.
        let r = send_req(
            port,
            format!("GET /sq/mobile/meta HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\n\r\n")
                .as_bytes(),
        )
        .await;
        let text = String::from_utf8_lossy(&r);
        assert!(text.starts_with("HTTP/1.1 200"), "meta: {text}");
        let meta: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(meta["audio_available"], true);
        assert_eq!(meta["mic_available"], true);
        assert_eq!(meta["webcam_available"], true);
        assert_eq!(meta["webcam_streaming"], true);
        assert_eq!(meta["webcam_resolution"], json!([640, 480]));
        assert_eq!(meta["gamepad_available"], true);
        assert_eq!(meta["gamepad_ready"], true);

        // 2. ViewOnly session is blocked from mutating media endpoints.
        for path in [
            "/sq/mobile/audio/in",
            "/sq/mobile/webcam",
            "/sq/mobile/gamepad",
        ] {
            let r = send_req(
                port,
                format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {vo_b64}\r\nX-Selkies-CSRF: 1\r\nContent-Length: 2\r\n\r\n{{}}"
                )
                .as_bytes(),
            )
            .await;
            assert!(
                String::from_utf8_lossy(&r).starts_with("HTTP/1.1 403"),
                "viewonly must be denied on {path}"
            );
        }

        // 3. Audio output stream delivers WAV header + live guest PCM chunk.
        let mut audio_conn = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        audio_conn
            .write_all(
                format!(
                    "GET /sq/mobile/audio?format=wav HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        audio_q.push(vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);
        let mut buf = vec![0u8; 4096];
        let mut total = Vec::new();
        for _ in 0..8 {
            let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(250), audio_conn.read(&mut buf)).await
            else {
                break;
            };
            if n == 0 {
                break;
            }
            total.extend_from_slice(&buf[..n]);
            if total.windows(4).any(|w| w == [0x11, 0x22, 0x33, 0x44]) {
                break;
            }
        }
        drop(audio_conn);
        assert!(
            total.windows(4).any(|w| w == b"RIFF"),
            "missing WAV header in audio stream"
        );
        assert!(
            total.windows(4).any(|w| w == [0x11, 0x22, 0x33, 0x44]),
            "missing pushed PCM bytes in audio stream"
        );

        // 4. Mic input converts 48kHz mono s16le -> stereo into MicRingBuffer.
        let mono_pcm: Vec<u8> = [1000i16, -1000i16, 2000i16, -2000i16]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        let mut mic_req = format!(
            "POST /sq/mobile/audio/in?rate=48000&channels=1 HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n",
            mono_pcm.len()
        )
        .into_bytes();
        mic_req.extend_from_slice(&mono_pcm);
        let r = send_req(port, &mic_req).await;
        let text = String::from_utf8_lossy(&r);
        assert!(
            text.starts_with("HTTP/1.1 200") && text.contains("\"bytes\":16"),
            "mic: {text}"
        );
        let drained = mic_ring.drain_up_to(64);
        assert_eq!(drained.len(), 16);
        assert_eq!(&drained[0..4], &[0xe8, 0x03, 0xe8, 0x03]); // mono 1000 duplicated L+R

        // 5. Webcam accepts valid JPEG SOI and rejects non-JPEG payload.
        let bad_cam = b"not-a-jpeg";
        let mut req = format!(
            "POST /sq/mobile/webcam HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n",
            bad_cam.len()
        )
        .into_bytes();
        req.extend_from_slice(bad_cam);
        let r = send_req(port, &req).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 400"));

        let fake_jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02, 0xFF, 0xD9];
        let mut req = format!(
            "POST /sq/mobile/webcam HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\nX-Selkies-CSRF: 1\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
            fake_jpeg.len()
        )
        .into_bytes();
        req.extend_from_slice(&fake_jpeg);
        let r = send_req(port, &req).await;
        let text = String::from_utf8_lossy(&r);
        assert!(
            text.starts_with("HTTP/1.1 200") && text.contains("\"streaming\":true"),
            "cam: {text}"
        );
        assert_eq!(
            webcam.latest_mjpeg_frame().as_deref().map(Vec::as_slice),
            Some(fake_jpeg.as_slice())
        );

        // 6. Gamepad maps axes, triggers, dpad, buttons, and reset into Ds4State.
        let pad_body = br#"{"lx":-1.0,"ly":1.0,"rx":0.0,"r2":1.0,"dpad_up":true,"dpad_right":true,"cross":true,"l1":true}"#;
        let mut req = format!(
            "POST /sq/mobile/gamepad HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            pad_body.len()
        )
        .into_bytes();
        req.extend_from_slice(pad_body);
        let r = send_req(port, &req).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 200"));
        let st = gamepad.state();
        assert_eq!(st.lx, 0);
        assert_eq!(st.ly, 255);
        assert_eq!(st.rx, 128);
        assert_eq!(st.r2, 255);
        assert_eq!(st.hat, 1); // NE
        assert_ne!(st.buttons & Ds4State::CROSS, 0);
        assert_ne!(st.buttons & Ds4State::L1, 0);
        assert_ne!(st.buttons & Ds4State::R2, 0);

        let reset_body = br#"{"reset":true}"#;
        let mut req = format!(
            "POST /sq/mobile/gamepad HTTP/1.1\r\nHost: localhost\r\n{rw_auth}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            reset_body.len()
        )
        .into_bytes();
        req.extend_from_slice(reset_body);
        let r = send_req(port, &req).await;
        assert!(String::from_utf8_lossy(&r).starts_with("HTTP/1.1 200"));
        assert_eq!(gamepad.state(), Ds4State::default());

        let _ = sd_tx.send(true);
        let _ = task.await;
        let _ = audio_task.await;
    }

    #[tokio::test]
    async fn mobile_console_key_hold_repeat_up_and_release_all_for_backspace_and_chars() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(32);
        let subs = Arc::new(AtomicUsize::new(0));
        let (sd_tx, sd_rx) = watch::channel(false);
        let task = tokio::spawn(run_mobile_console(
            MobileConsoleConfig {
                listen_addr: format!("127.0.0.1:{port}"),
                layout: UiLayout::Desktop,
                form_factor: DeviceFormFactor::Phone,
                display_width: 1920,
                display_height: 1080,
                fps: 30,
                jpeg_quality: 80,
                basic_auth: None,
                viewonly_password: None,
                token: None,
                auth_mode: UiToolsAuthMode::Bearer,
                ui_tools_enabled: true,
                serial_enabled: false,
                guest_os: None,
            },
            Arc::clone(&hub),
            input_tx,
            subs,
            sd_rx,
        ));

        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let post_key = |body: &'static [u8]| async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let req = format!(
                "POST /sq/mobile/key HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            s.write_all(req.as_bytes()).await.unwrap();
            s.write_all(body).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        };

        // 1. Holding Backspace sends pressed=true without a spurious release,
        //    and repeated "down" forwards cleanly until explicit "up".
        assert!(
            post_key(br#"{"key":"Backspace","action":"down"}"#)
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert!(
            post_key(br#"{"key":"Backspace","action":"down"}"#)
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert!(
            post_key(br#"{"key":"Backspace","action":"up"}"#)
                .await
                .starts_with("HTTP/1.1 200")
        );

        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 14,
                pressed: true,
            }
        );
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 14,
                pressed: true,
            }
        );
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 14,
                pressed: false,
            }
        );
        assert!(input_rx.try_recv().is_err());

        // 2. W3C DOM KeyboardEvent.code char keys & arrows work with down/up + blur release_all.
        assert!(
            post_key(br#"{"key":"KeyA","action":"down"}"#)
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert!(
            post_key(br#"{"key":"ArrowLeft","action":"down"}"#)
                .await
                .starts_with("HTTP/1.1 200")
        );
        assert!(
            post_key(br#"{"action":"release_all"}"#)
                .await
                .starts_with("HTTP/1.1 200")
        );

        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 30,
                pressed: true,
            }
        );
        assert_eq!(
            input_rx.try_recv().unwrap(),
            InputEvent::Key {
                evdev_code: 105,
                pressed: true,
            }
        );
        assert_eq!(input_rx.try_recv().unwrap(), InputEvent::ReleaseAll);

        // 3. Built-in JS console must hold physical keys via down/up + keyup/blur release_all
        //    (never one-shot "tap" on physical keydown).
        assert!(MOBILE_JS.contains("addEventListener(\"keyup\""));
        assert!(MOBILE_JS.contains("action: \"down\""));
        assert!(MOBILE_JS.contains("action: \"up\""));
        assert!(MOBILE_JS.contains("action: \"release_all\""));
        assert!(MOBILE_JS.contains("addEventListener(\"blur\""));

        let _ = sd_tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn mobile_console_serves_sq_serial_html_meta_and_ws_and_404_when_disabled() {
        use crate::checkpoints::{CheckpointConfig, CheckpointManager};
        use crate::config::FileTransferMode;
        use crate::files_api::{JailedFiles, TransferConfig, TransferManager};

        async fn send_req(port: u16, req: &[u8]) -> Vec<u8> {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            s.write_all(req).await.unwrap();
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            buf
        }

        fn encode_client_ws_text(text: &str) -> Vec<u8> {
            let payload = text.as_bytes();
            let mask = [0x12u8, 0x34, 0x56, 0x78];
            let mut frame = Vec::with_capacity(14 + payload.len());
            frame.push(0x81);
            if payload.len() < 126 {
                frame.push(0x80 | (payload.len() as u8));
            } else {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            }
            frame.extend_from_slice(&mask);
            for (i, &b) in payload.iter().enumerate() {
                frame.push(b ^ mask[i & 3]);
            }
            frame
        }

        let tmp =
            std::env::temp_dir().join(format!("sq-mobile-serial-test-{}", std::process::id()));
        let files_dir = tmp.join("files");
        let ckpt_dir = tmp.join("ckpt");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&files_dir).unwrap();
        std::fs::create_dir_all(&ckpt_dir).unwrap();

        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let hub = Arc::new(FrameSnapshotHub::new());
        let (input_tx, _input_rx) = mpsc::channel::<InputEvent>(8);
        let serial = Arc::new(SerialConsoleManager::new(true));
        let transfers = Arc::new(TransferManager::new(
            JailedFiles::new(files_dir, FileTransferMode::Both),
            TransferConfig::default(),
        ));
        let checkpoints = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: ckpt_dir,
                max_unpinned: 3,
                max_pinned: 2,
                min_free_bytes: 0,
                auto_prune: true,
            },
            None,
            Some(Arc::clone(&serial)),
        ));
        let subs = Arc::new(AtomicUsize::new(0));
        let (sd_tx, sd_rx) = watch::channel(false);
        let token = "mobile-serial-secret-token";

        let cfg = MobileConsoleConfig {
            listen_addr: format!("127.0.0.1:{port}"),
            layout: UiLayout::Desktop,
            form_factor: DeviceFormFactor::Phone,
            display_width: 1920,
            display_height: 1200,
            fps: 30,
            jpeg_quality: 80,
            basic_auth: Some(("admin".to_string(), "rw-pass".to_string())),
            viewonly_password: Some("ro-pass".to_string()),
            token: Some(token.to_string()),
            auth_mode: UiToolsAuthMode::Bearer,
            ui_tools_enabled: true,
            serial_enabled: true,
            guest_os: Some("linux".to_string()),
        };
        let task = tokio::spawn(run_mobile_console_with_serial(
            cfg,
            Arc::clone(&hub),
            input_tx,
            Some(Arc::clone(&serial)),
            Some(Arc::clone(&transfers)),
            Some(Arc::clone(&checkpoints)),
            MobileMediaHandles::default(),
            Arc::clone(&subs),
            sd_rx,
        ));
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let bearer_hdr = format!("Bearer {token}");
        let ro_b64 = base64_encode("viewer:ro-pass");

        // 1. GET /sq/serial returns 200 text/html with CSP allowing ws:/wss:.
        let resp = send_req(
            port,
            format!(
                "GET /sq/serial HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "serial html: {text}");
        assert!(text.contains("Content-Type: text/html; charset=utf-8"));
        assert!(text.contains("connect-src 'self' ws: wss:"));
        assert!(text.contains("Selkies-QEMU Serial Console"));

        // 2. /sq/drawer.css, /sq/drawer.js, /sq/meta, /sq/files, /sq/checkpoints (HTML & JSON) work.
        let css = send_req(
            port,
            format!("GET /sq/drawer.css HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n")
                .as_bytes(),
        )
        .await;
        assert!(String::from_utf8_lossy(&css).starts_with("HTTP/1.1 200 OK"));
        let js = send_req(
            port,
            format!("GET /sq/drawer.js HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n")
                .as_bytes(),
        )
        .await;
        assert!(String::from_utf8_lossy(&js).starts_with("HTTP/1.1 200 OK"));

        let meta_raw = send_req(
            port,
            format!(
                "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        let meta_str = String::from_utf8_lossy(&meta_raw);
        assert!(meta_str.starts_with("HTTP/1.1 200 OK"), "meta: {meta_str}");
        let meta: Value = serde_json::from_str(meta_str.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(meta["ui_tools"], true);
        assert_eq!(meta["serial_enabled"], true);
        assert_eq!(meta["files_enabled"], true);
        assert_eq!(meta["checkpoints_enabled"], true);
        assert_eq!(meta["detected_os"], "linux");

        let ckpt_json = send_req(
            port,
            format!("GET /sq/checkpoints HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n")
                .as_bytes(),
        )
        .await;
        let ckpt_str = String::from_utf8_lossy(&ckpt_json);
        assert!(ckpt_str.starts_with("HTTP/1.1 200 OK") && ckpt_str.contains("\"checkpoints\":[]"));

        let files_list = send_req(
            port,
            format!("GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n")
                .as_bytes(),
        )
        .await;
        assert!(String::from_utf8_lossy(&files_list).starts_with("HTTP/1.1 200 OK"));

        // 3. View-only Basic auth is strictly rejected with 403 on /sq/serial and /sq/meta.
        let vo_serial = send_req(
            port,
            format!("GET /sq/serial HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {ro_b64}\r\n\r\n")
                .as_bytes(),
        )
        .await;
        assert!(String::from_utf8_lossy(&vo_serial).starts_with("HTTP/1.1 403"));
        let vo_meta = send_req(
            port,
            format!(
                "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {ro_b64}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await;
        assert!(String::from_utf8_lossy(&vo_meta).starts_with("HTTP/1.1 403"));

        // 4. GET /sq/serial/ws performs RFC 6455 upgrade + first-frame JSON auth -> auth_ok!
        let mut ws = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        ws.write_all(
            format!(
                "GET /sq/serial/ws HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut hdr_buf = [0u8; 512];
        let n = ws.read(&mut hdr_buf).await.unwrap();
        assert!(
            String::from_utf8_lossy(&hdr_buf[..n]).starts_with("HTTP/1.1 101 Switching Protocols"),
            "ws upgrade: {}",
            String::from_utf8_lossy(&hdr_buf[..n])
        );
        let auth_frame =
            encode_client_ws_text(&json!({"type":"auth","token":token,"owner":"test"}).to_string());
        ws.write_all(&auth_frame).await.unwrap();
        let mut frame_buf = [0u8; 1024];
        let fn_bytes = tokio::time::timeout(Duration::from_secs(2), ws.read(&mut frame_buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&frame_buf[..fn_bytes]).contains("\"type\":\"auth_ok\""),
            "expected auth_ok frame, got: {:?}",
            String::from_utf8_lossy(&frame_buf[..fn_bytes])
        );
        drop(ws);

        let _ = sd_tx.send(true);
        let _ = task.await;

        // 5. When serial_enabled == false, GET /sq/serial and /sq/serial/ws MUST return 404.
        let probe2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port2 = probe2.local_addr().unwrap().port();
        drop(probe2);
        let (input_tx2, _input_rx2) = mpsc::channel::<InputEvent>(8);
        let (sd_tx2, sd_rx2) = watch::channel(false);
        let cfg_disabled = MobileConsoleConfig {
            listen_addr: format!("127.0.0.1:{port2}"),
            layout: UiLayout::Desktop,
            form_factor: DeviceFormFactor::Phone,
            display_width: 1920,
            display_height: 1200,
            fps: 30,
            jpeg_quality: 80,
            basic_auth: None,
            viewonly_password: None,
            token: Some(token.to_string()),
            auth_mode: UiToolsAuthMode::Bearer,
            ui_tools_enabled: true,
            serial_enabled: false,
            guest_os: None,
        };
        let task2 = tokio::spawn(run_mobile_console_with_serial(
            cfg_disabled,
            Arc::clone(&hub),
            input_tx2,
            None,
            None,
            None,
            MobileMediaHandles::default(),
            Arc::clone(&subs),
            sd_rx2,
        ));
        for _ in 0..50 {
            if TcpStream::connect(("127.0.0.1", port2)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let disabled_html =
            send_req(port2, b"GET /sq/serial HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(
            String::from_utf8_lossy(&disabled_html).starts_with("HTTP/1.1 404"),
            "expected 404 when serial disabled, got: {}",
            String::from_utf8_lossy(&disabled_html)
        );
        let disabled_ws = send_req(
            port2,
            b"GET /sq/serial/ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await;
        assert!(String::from_utf8_lossy(&disabled_ws).starts_with("HTTP/1.1 404"));

        let _ = sd_tx2.send(true);
        let _ = task2.await;
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn base64_encode(input: &str) -> String {
        const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let bytes = input.as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b0 = chunk[0];
            let b1 = *chunk.get(1).unwrap_or(&0);
            let b2 = *chunk.get(2).unwrap_or(&0);
            out.push(LUT[(b0 >> 2) as usize] as char);
            out.push(LUT[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            out.push(if chunk.len() > 1 {
                LUT[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                LUT[(b2 & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }
}
