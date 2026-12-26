//! FreeRDP 3.x backend (`BACKEND=rdp`): supervises `xfreerdp3` (XLibre `Xvfb`,
//! default) or `wlfreerdp3` (`selkies --wayland` Smithay compositor) with
//! `/from-stdin` password piping, dynamic resolution, clipboard, PulseAudio
//! `rdpsnd` audio forwarding, and opt-in Files (`/drive:`), Microphone
//! (`/microphone:`), Webcam (`/dvc:rdpecam` + `selkies_v4l2_interposer.so`),
//! Printing (`/printer:<RDP_PRINTER_NAME>` + bundled CUPS), and Multi-Touch (`+multitouch`).
//!
//! Security & FreeRDP 3.x invariants:
//! - Passwords are ALWAYS piped over child stdin via `/from-stdin`, NEVER
//!   passed via `/p:` in argv, and the FreeRDP command line is never logged.
//! - FreeRDP 3.x trap switches without `+/-` semantics (`-microphone`, `-usb`,
//!   `-printer`, `-drives`, `-home-drive`) are omitted so disabled channels stay
//!   strictly disabled.
//! - `+drives` and `+home-drive` are NEVER passed; file redirection uses only
//!   `/drive:<RDP_DRIVE_NAME>,<file_transfer_dir>` confined to a validated directory.
//! - `+async-update` and `+async-channels` are omitted to avoid FreeRDP 3.x
//!   update-loop deadlocks.

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::{Config, LogLevel, RdpCertMode, RdpDisplayServer, RdpGfxMode};
use crate::selkies::{
    PULSE_MIC_SOURCE_NAME, PULSE_SINK_NAME, PULSE_SOCK, SELKIES_V4L2_INTERPOSER, cups_socket_path,
    display_unix_socket, read_tail_ring, sleep_or_shutdown, wait_pulse_ready, wait_shutdown,
    wayland_socket_path,
};

/// Waits up to `max_wait` for Selkies' bundled `cupsd` Unix socket to actually
/// accept connections (`UnixStream::connect`), eliminating the cold-boot race
/// where `xfreerdp3 /printer:Selkies,...` connects before `cupsd` finishes
/// binding its listening socket.
pub async fn wait_cups_ready(
    cups_sock: &Path,
    max_wait: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    let deadline = Instant::now() + max_wait;
    loop {
        if *shutdown.borrow() {
            return Err("shutdown requested".to_string());
        }
        if UnixStream::connect(cups_sock).await.is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "bundled Selkies CUPS socket {} did not accept connections within {}s",
                cups_sock.display(),
                max_wait.as_secs()
            ));
        }
        if !sleep_or_shutdown(Duration::from_millis(200), shutdown).await {
            return Err("shutdown requested".to_string());
        }
    }
}

const IPP_OP_CUPS_ADD_MODIFY_PRINTER: u16 = 0x4003;
const IPP_TAG_OPERATION: u8 = 0x01;
const IPP_TAG_END: u8 = 0x03;
const IPP_TAG_PRINTER: u8 = 0x04;
const IPP_TAG_BOOLEAN: u8 = 0x22;
const IPP_TAG_ENUM: u8 = 0x23;
const IPP_TAG_TEXT: u8 = 0x41;
const IPP_TAG_NAME: u8 = 0x42;
const IPP_TAG_URI: u8 = 0x45;
const IPP_TAG_CHARSET: u8 = 0x47;
const IPP_TAG_LANGUAGE: u8 = 0x48;
const IPP_PSTATE_IDLE: u32 = 3;
const DEFAULT_SELKIES_DEVICE_URI: &str = "selkies:/tmp/selkies-print";

const MAX_CUPS_IPP_RESPONSE_BYTES: u64 = 64 * 1024;

fn push_ipp_attr(buf: &mut Vec<u8>, tag: u8, name: &str, value: &[u8]) -> Result<(), String> {
    let name_len =
        u16::try_from(name.len()).map_err(|_| format!("IPP attribute name too long: {name}"))?;
    let val_len = u16::try_from(value.len())
        .map_err(|_| format!("IPP attribute value too long for {name}"))?;
    buf.push(tag);
    buf.extend_from_slice(&name_len.to_be_bytes());
    buf.extend_from_slice(name.as_bytes());
    buf.extend_from_slice(&val_len.to_be_bytes());
    buf.extend_from_slice(value);
    Ok(())
}

fn extract_selkies_device_uri(printers_conf: &str) -> Option<String> {
    for line in printers_conf.lines() {
        if let Some(rest) = line.trim().strip_prefix("DeviceURI ") {
            let uri = rest.trim();
            if !uri.is_empty() {
                return Some(uri.to_string());
            }
        }
    }
    None
}

fn encode_cups_add_modify_printer_ipp(
    printer_name: &str,
    device_uri: &str,
    ppd_bytes: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(256 + ppd_bytes.map_or(0, <[u8]>::len));
    buf.extend_from_slice(&[0x01, 0x01]); // IPP 1.1
    buf.extend_from_slice(&IPP_OP_CUPS_ADD_MODIFY_PRINTER.to_be_bytes());
    buf.extend_from_slice(&1u32.to_be_bytes()); // request-id

    buf.push(IPP_TAG_OPERATION);
    push_ipp_attr(&mut buf, IPP_TAG_CHARSET, "attributes-charset", b"utf-8")?;
    push_ipp_attr(
        &mut buf,
        IPP_TAG_LANGUAGE,
        "attributes-natural-language",
        b"en",
    )?;
    let printer_uri = format!("ipp://localhost/printers/{printer_name}");
    push_ipp_attr(&mut buf, IPP_TAG_URI, "printer-uri", printer_uri.as_bytes())?;
    push_ipp_attr(&mut buf, IPP_TAG_NAME, "requesting-user-name", b"root")?;

    buf.push(IPP_TAG_PRINTER);
    push_ipp_attr(&mut buf, IPP_TAG_URI, "device-uri", device_uri.as_bytes())?;
    push_ipp_attr(
        &mut buf,
        IPP_TAG_TEXT,
        "printer-info",
        printer_name.as_bytes(),
    )?;
    push_ipp_attr(&mut buf, IPP_TAG_BOOLEAN, "printer-is-accepting-jobs", &[1])?;
    push_ipp_attr(
        &mut buf,
        IPP_TAG_ENUM,
        "printer-state",
        &IPP_PSTATE_IDLE.to_be_bytes(),
    )?;
    push_ipp_attr(&mut buf, IPP_TAG_BOOLEAN, "printer-is-shared", &[0])?;

    buf.push(IPP_TAG_END);
    if let Some(ppd) = ppd_bytes {
        buf.extend_from_slice(ppd);
    }
    Ok(buf)
}

/// Idempotently registers `printer_name` in Selkies' live bundled `cupsd` via
/// IPP 1.1 `CUPS-Add-Modify-Printer` (`POST /admin/` over `cups.sock`), using
/// the live `DeviceURI` from `printers.conf` and `ppd/Selkies.ppd` if present.
pub(crate) async fn ensure_cups_printer_alias(
    cups_sock: &Path,
    printer_name: &str,
) -> Result<(), String> {
    if printer_name.is_empty() || printer_name == "Selkies" {
        return Ok(());
    }
    let cups_dir = cups_sock
        .parent()
        .ok_or_else(|| format!("CUPS socket {} has no parent dir", cups_sock.display()))?;
    let device_uri = std::fs::read_to_string(cups_dir.join("printers.conf"))
        .ok()
        .and_then(|conf| extract_selkies_device_uri(&conf))
        .unwrap_or_else(|| DEFAULT_SELKIES_DEVICE_URI.to_string());
    let ppd_bytes = std::fs::read(cups_dir.join("ppd").join("Selkies.ppd")).ok();
    let ipp_body =
        encode_cups_add_modify_printer_ipp(printer_name, &device_uri, ppd_bytes.as_deref())?;

    let http_req = format!(
        "POST /admin/ HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/ipp\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        ipp_body.len()
    );

    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = UnixStream::connect(cups_sock)
            .await
            .map_err(|e| format!("connect {}: {e}", cups_sock.display()))?;
        stream
            .write_all(http_req.as_bytes())
            .await
            .map_err(|e| format!("write IPP HTTP headers: {e}"))?;
        stream
            .write_all(&ipp_body)
            .await
            .map_err(|e| format!("write IPP body: {e}"))?;
        stream
            .flush()
            .await
            .map_err(|e| format!("flush IPP request: {e}"))?;

        let mut resp = Vec::new();
        (&mut stream)
            .take(MAX_CUPS_IPP_RESPONSE_BYTES + 1)
            .read_to_end(&mut resp)
            .await
            .map_err(|e| format!("read IPP HTTP response: {e}"))?;
        if resp.len() as u64 > MAX_CUPS_IPP_RESPONSE_BYTES {
            return Err("cupsd HTTP response exceeded 64 KiB cap".to_string());
        }

        // Skip any interim 1xx headers (e.g. `HTTP/1.1 100 Continue`) emitted by cupsd.
        let mut slice = resp.as_slice();
        let (head, body) = loop {
            let sep = slice
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .ok_or_else(|| "malformed HTTP response from cupsd".to_string())?;
            let head = String::from_utf8_lossy(&slice[..sep]);
            let status_line = head.lines().next().unwrap_or("");
            let rest = &slice[sep + 4..];
            if status_line.contains(" 100 ") {
                slice = rest;
                continue;
            }
            break (head.into_owned(), rest);
        };
        let status_line = head.lines().next().unwrap_or("");
        if !status_line.contains(" 200 ") {
            return Err(format!("cupsd HTTP error: {status_line}"));
        }
        if body.len() < 8 {
            return Err(format!("short IPP response ({} bytes)", body.len()));
        }
        let ipp_status = u16::from_be_bytes([body[2], body[3]]);
        if ipp_status >= 0x0100 {
            return Err(format!(
                "IPP CUPS-Add-Modify-Printer failed: {ipp_status:#06x}"
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| "timed out registering CUPS printer alias via IPP".to_string())?
}

/// Supervises `xfreerdp3` or `wlfreerdp3` for the lifetime of `shutdown`,
/// waiting for the display server socket, PulseAudio readiness, and optional
/// bundled CUPS socket before the initial spawn, then respawning with a 2 s
/// backoff on exit.
pub async fn run_rdp_loop(cfg: &Config, mut shutdown: watch::Receiver<bool>) -> Result<(), String> {
    let display_sock = match cfg.rdp_display_server {
        RdpDisplayServer::X11 => display_unix_socket(&cfg.display_num),
        RdpDisplayServer::Wayland => wayland_socket_path(cfg),
    };

    while !display_sock.exists() {
        if !sleep_or_shutdown(Duration::from_millis(200), &mut shutdown).await {
            return Ok(());
        }
    }

    // In X11 mode when dynamic resize is enabled, Selkies resizes Xvfb via
    // RandR with no window manager. Spawn our pure-Rust X11 root-resize
    // watcher so xfreerdp3's top-level window always tracks Xvfb's live
    // geometry (including HiDPI toggles) and triggers FreeRDP
    // `+dynamic-resolution` (`MS-RDPEDISP`).
    let mut x11_watcher =
        (cfg.rdp_display_server == RdpDisplayServer::X11 && cfg.rdp_resize).then(|| {
            tokio::spawn(crate::x11_resize::run_x11_resize_watcher(
                cfg.display_num.clone(),
                shutdown.clone(),
            ))
        });

    let res = run_rdp_supervisor(cfg, &mut shutdown).await;
    if let Some(handle) = x11_watcher.take() {
        if *shutdown.borrow() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        } else {
            handle.abort();
        }
    }
    res
}

async fn run_rdp_supervisor(
    cfg: &Config,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    if let Err(e) = wait_pulse_ready(shutdown).await {
        if *shutdown.borrow() {
            return Ok(());
        }
        warn!(
            target: "rdp",
            err = %e,
            "pulseaudio not ready before FreeRDP; sound/mic channels may fail"
        );
    }

    let bin = resolve_freerdp_bin(cfg.rdp_display_server);
    let interposer_exists = cfg.enable_webcam && Path::new(SELKIES_V4L2_INTERPOSER).is_file();
    if cfg.enable_webcam && !interposer_exists {
        warn!(
            target: "rdp",
            path = SELKIES_V4L2_INTERPOSER,
            "ENABLE_WEBCAM set but selkies_v4l2_interposer.so not found; skipping LD_PRELOAD"
        );
    }

    while !*shutdown.borrow() {
        if cfg.enable_printing {
            let cups_sock = cups_socket_path(cfg);
            if let Err(e) = wait_cups_ready(&cups_sock, Duration::from_secs(5), shutdown).await {
                if *shutdown.borrow() {
                    return Ok(());
                }
                warn!(
                    target: "rdp",
                    sock = %cups_sock.display(),
                    err = %e,
                    "bundled Selkies CUPS socket not accepting before FreeRDP respawn"
                );
            } else if cfg.rdp_printer_name != "Selkies"
                && let Err(e) = ensure_cups_printer_alias(&cups_sock, &cfg.rdp_printer_name).await
            {
                warn!(
                    target: "rdp",
                    printer = %cfg.rdp_printer_name,
                    err = %e,
                    "failed to register CUPS printer alias via IPP"
                );
            }
        }
        let live_size = if cfg.rdp_display_server == RdpDisplayServer::X11 && cfg.rdp_resize {
            crate::x11_resize::current_root_size(&cfg.display_num).await
        } else {
            None
        };
        let effective_size = effective_rdp_size(cfg, live_size);
        let args = rdp_full_args_with_size(cfg, live_size);
        let existing_preload = std::env::var("LD_PRELOAD").ok();
        let extra_env = rdp_extra_env(cfg, existing_preload.as_deref(), interposer_exists);

        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if cfg.rdp_display_server == RdpDisplayServer::Wayland {
            cmd.env_remove("DISPLAY");
        }
        for (k, v) in &extra_env {
            cmd.env(k, v);
        }

        info!(
            target: "rdp",
            bin = %bin,
            display_server = cfg.rdp_display_server.as_str(),
            host = %cfg.rdp_host,
            port = cfg.rdp_port,
            size = %effective_size,
            resize = cfg.rdp_resize,
            gfx = cfg.rdp_gfx_mode.as_str(),
            cert = cfg.rdp_cert_mode.as_str(),
            files = cfg.file_transfers.is_enabled(),
            mic = cfg.enable_microphone,
            webcam = cfg.enable_webcam,
            v4l2_preload = interposer_exists,
            printing = cfg.enable_printing,
            multitouch = cfg.enable_multitouch,
            "freerdp spawn"
        );

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(target: "rdp", bin = %bin, err = %e, "freerdp start failed — respawning in 2s");
                if !sleep_or_shutdown(Duration::from_secs(2), shutdown).await {
                    return Ok(());
                }
                continue;
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            if cfg.rdp_password.contains(['\r', '\n', '\0']) {
                warn!(
                    target: "rdp",
                    "refusing to pipe RDP password containing CR/LF/NUL into /from-stdin"
                );
            } else {
                let mut payload = Vec::with_capacity(cfg.rdp_password.len() + 1);
                payload.extend_from_slice(cfg.rdp_password.as_bytes());
                payload.push(b'\n');
                if let Err(e) = stdin.write_all(&payload).await {
                    warn!(target: "rdp", err = %e, "freerdp stdin password write failed");
                }
                payload.fill(0);
            }
            let _ = stdin.shutdown().await;
            drop(stdin);
        }

        let stderr_ring = child
            .stderr
            .take()
            .map(|r| tokio::spawn(read_tail_ring(r, 4096)));

        let exited = tokio::select! {
            res = child.wait() => Some(res),
            _ = wait_shutdown(shutdown) => {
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
            return Ok(());
        };
        let tail = tail.trim();
        if tail.is_empty() {
            warn!(target: "rdp", bin = %bin, result = ?res, "freerdp exited — respawning in 2s");
        } else {
            warn!(target: "rdp", bin = %bin, result = ?res, stderr = %tail, "freerdp exited — respawning in 2s");
        }

        if !sleep_or_shutdown(Duration::from_secs(2), shutdown).await {
            return Ok(());
        }
    }

    Ok(())
}

/// Builds the additional environment variables applied to the FreeRDP child.
pub(crate) fn rdp_extra_env(
    cfg: &Config,
    existing_ld_preload: Option<&str>,
    interposer_exists: bool,
) -> Vec<(String, String)> {
    let mut env = vec![
        ("PULSE_SERVER".to_string(), format!("unix:{PULSE_SOCK}")),
        ("MALLOC_ARENA_MAX".to_string(), "2".to_string()),
        ("MALLOC_TRIM_THRESHOLD_".to_string(), "131072".to_string()),
    ];

    match cfg.rdp_display_server {
        RdpDisplayServer::X11 => {
            env.push(("DISPLAY".to_string(), cfg.display_num.clone()));
            if cfg.enable_printing || cfg.enable_webcam {
                env.push((
                    "XDG_RUNTIME_DIR".to_string(),
                    cfg.wayland_runtime_dir.clone(),
                ));
            }
        }
        RdpDisplayServer::Wayland => {
            env.push((
                "XDG_RUNTIME_DIR".to_string(),
                cfg.wayland_runtime_dir.clone(),
            ));
            env.push(("WAYLAND_DISPLAY".to_string(), cfg.wayland_socket.clone()));
        }
    }

    if cfg.enable_printing {
        env.push((
            "CUPS_SERVER".to_string(),
            cups_socket_path(cfg).to_string_lossy().into_owned(),
        ));
    }

    if cfg.enable_webcam && interposer_exists {
        let preload = match existing_ld_preload.map(str::trim) {
            Some(existing) if !existing.is_empty() => {
                if existing.split(':').any(|p| p == SELKIES_V4L2_INTERPOSER) {
                    existing.to_string()
                } else {
                    format!("{SELKIES_V4L2_INTERPOSER}:{existing}")
                }
            }
            _ => SELKIES_V4L2_INTERPOSER.to_string(),
        };
        env.push(("LD_PRELOAD".to_string(), preload));
    }

    env
}

pub(crate) fn resolve_freerdp_bin(display_server: RdpDisplayServer) -> String {
    let candidates: &[&str] = match display_server {
        RdpDisplayServer::X11 => &["xfreerdp3", "xfreerdp"],
        RdpDisplayServer::Wayland => &["wlfreerdp3", "wlfreerdp"],
    };
    for name in candidates {
        if find_in_path(name) {
            return (*name).to_string();
        }
    }
    candidates[0].to_string()
}

fn find_in_path(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let full = dir.join(bin);
        Path::new(&full).is_file()
    })
}

fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn effective_rdp_size(cfg: &Config, live_size: Option<(u32, u32)>) -> String {
    if !cfg.rdp_resize {
        return cfg.size();
    }
    match live_size {
        Some((w, h)) if w >= 64 && h >= 64 => format!("{w}x{h}"),
        _ => cfg.size(),
    }
}

/// Builds the full FreeRDP 3.x argument vector (never contains `/p:` or secrets).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn rdp_full_args(cfg: &Config) -> Vec<String> {
    rdp_full_args_with_size(cfg, None)
}

/// Builds the full FreeRDP 3.x argument vector, optionally overriding `/size:`
/// with the live Xvfb root geometry so cold-start/respawn connects directly at
/// the current HiDPI/viewport resolution.
pub(crate) fn rdp_full_args_with_size(cfg: &Config, live_size: Option<(u32, u32)>) -> Vec<String> {
    let mut args = rdp_base_args(cfg, live_size);
    args.extend(rdp_gfx_args(cfg.rdp_gfx_mode));
    args.extend(rdp_sound_args(cfg.log_level));
    args.extend(rdp_feature_args(cfg));
    args
}

pub(crate) fn rdp_base_args(cfg: &Config, live_size: Option<(u32, u32)>) -> Vec<String> {
    let mut args = vec![format!(
        "/v:{}",
        join_host_port(&cfg.rdp_host, cfg.rdp_port)
    )];
    if !cfg.rdp_user.is_empty() {
        args.push(format!("/u:{}", cfg.rdp_user));
    }
    let cert_arg = match cfg.rdp_cert_mode {
        RdpCertMode::Tofu => "/cert:tofu",
        RdpCertMode::Ignore => "/cert:ignore",
    };
    args.extend([
        "/from-stdin".to_string(),
        "/d:.".to_string(),
        format!("/client-hostname:{}", cfg.rdp_client_hostname),
        format!("/size:{}", effective_rdp_size(cfg, live_size)),
    ]);
    if cfg.rdp_resize {
        args.push("+dynamic-resolution".to_string());
    }
    args.extend([
        cert_arg.to_string(),
        "/network:lan".to_string(),
        "/bpp:32".to_string(),
        "-decorations".to_string(),
        "/clipboard:direction-to:all,files-to:off".to_string(),
    ]);
    args
}

pub(crate) fn rdp_gfx_args(mode: RdpGfxMode) -> Vec<String> {
    match mode {
        RdpGfxMode::Avc444 => vec!["/gfx:AVC444".to_string()],
        RdpGfxMode::Avc420 => vec!["/gfx:AVC420".to_string()],
        RdpGfxMode::Progressive => vec!["/gfx:progressive".to_string()],
        RdpGfxMode::Rfx => vec!["+rfx".to_string(), "/rfx-mode:image".to_string()],
    }
}

pub(crate) fn rdp_sound_args(log_level: LogLevel) -> Vec<String> {
    let mut args = vec![format!(
        "/sound:sys:pulse,dev:{PULSE_SINK_NAME},format:1,quality:high,latency:30"
    )];
    if log_level == LogLevel::Debug {
        args.push("/log-filters:com.freerdp.channels.rdpsnd:DEBUG".to_string());
    }
    args
}

pub(crate) fn rdp_feature_args(cfg: &Config) -> Vec<String> {
    let mut args = Vec::new();
    if cfg.file_transfers.is_enabled() {
        args.push(format!(
            "/drive:{},{}",
            cfg.rdp_drive_name, cfg.file_transfer_dir
        ));
    }
    if cfg.enable_microphone {
        args.push(format!(
            "/microphone:sys:pulse,dev:{PULSE_MIC_SOURCE_NAME},format:1,rate:24000,channel:1"
        ));
    }
    if cfg.enable_webcam {
        args.push("/dvc:rdpecam".to_string());
    }
    if cfg.enable_printing {
        // Use Windows' in-box "Microsoft IPP Class Driver" so Windows emits
        // native application/pdf over RDP directly into Selkies' bundled CUPS
        // PDF queue with zero Save-As prompt and zero extra PostScript filters.
        args.push(format!(
            "/printer:{},Microsoft IPP Class Driver",
            cfg.rdp_printer_name
        ));
    }
    if cfg.enable_multitouch {
        args.push("+multitouch".to_string());
    }
    args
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
            .expect("valid rdp test config")
    }

    #[test]
    fn rdp_args_never_contain_password_or_trap_flags() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "10.0.0.5"),
            ("RDP_PORT", "3389"),
            ("RDP_USER", "selkies"),
            ("RDP_PASSWORD", "ultra-secret-password"),
            ("RDP_GFX_MODE", "avc444"),
            ("RDP_CERT_MODE", "tofu"),
        ]);
        let args = rdp_full_args(&cfg);

        assert!(args.iter().any(|a| a == "/v:10.0.0.5:3389"));
        assert!(args.iter().any(|a| a == "/u:selkies"));
        assert!(args.iter().any(|a| a == "/from-stdin"));
        assert!(args.iter().any(|a| a == "+dynamic-resolution"));
        assert!(args.iter().any(|a| a == "/cert:tofu"));
        assert!(args.iter().any(|a| a == "/gfx:AVC444"));
        assert!(
            args.iter()
                .any(|a| a == "/clipboard:direction-to:all,files-to:off")
        );
        assert!(
            args.iter()
                .any(|a| a == "/sound:sys:pulse,dev:sq_audio,format:1,quality:high,latency:30")
        );

        // Verify default zero-config RDP enables jailed shared drive + mic,
        // while explicit opt-out removes them and trap/password flags never appear.
        assert!(args.iter().any(|a| a == "/drive:Shared,/transfer"));
        assert!(args.iter().any(|a| a.starts_with("/microphone:")));

        let opted_out = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "10.0.0.5"),
            ("RDP_PASSWORD", "ultra-secret-password"),
            ("ENABLE_FILE_TRANSFERS", "none"),
            ("ENABLE_MICROPHONE", "false"),
        ]);
        let opted_out_args = rdp_full_args(&opted_out);

        for forbidden in [
            "/p:",
            "ultra-secret-password",
            "-microphone",
            "-usb",
            "-printer",
            "-drives",
            "-home-drive",
            "+drives",
            "+home-drive",
            "+async-update",
            "+async-channels",
            "/drive:",
            "/microphone:",
            "/dvc:rdpecam",
            "/printer:",
            "+multitouch",
        ] {
            assert!(
                !opted_out_args.iter().any(|a| a.contains(forbidden)),
                "forbidden arg {forbidden:?} found in {opted_out_args:?}"
            );
        }
    }

    #[test]
    fn rdp_opt_in_features_and_env_wiring() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("RDP_PASSWORD", "hidden-secret"),
            ("ENABLE_FILE_TRANSFERS", "upload,download"),
            ("FILE_TRANSFER_DIR", "/transfer"),
            ("ENABLE_MICROPHONE", "1"),
            ("ENABLE_WEBCAM", "1"),
            ("ENABLE_PRINTING", "1"),
            ("ENABLE_MULTITOUCH", "1"),
        ]);
        let args = rdp_full_args(&cfg);
        assert!(args.iter().any(|a| a == "/drive:Shared,/transfer"));
        assert!(args.iter().any(|a| a == "/client-hostname:WORKSTATION"));
        assert!(args.iter().any(|a| {
            a == "/microphone:sys:pulse,dev:SelkiesVirtualMic,format:1,rate:24000,channel:1"
        }));
        assert!(args.iter().any(|a| a == "/dvc:rdpecam"));
        assert!(
            args.iter()
                .any(|a| a == "/printer:HP_LaserJet_Pro_M404n,Microsoft IPP Class Driver")
        );
        for arg in &args {
            if arg.starts_with("/printer:")
                || arg.starts_with("/drive:")
                || arg.starts_with("/client-hostname:")
            {
                assert!(
                    !arg.to_ascii_lowercase().contains("selkies"),
                    "guest-visible RDP arg leaked branding: {arg}"
                );
            }
        }
        assert!(args.iter().any(|a| a == "+multitouch"));
        assert!(!args.iter().any(|a| a.contains("/p:")));
        assert!(!args.iter().any(|a| a.contains("hidden-secret")));
        assert!(!args.iter().any(|a| a == "+drives" || a == "+home-drive"));

        // When interposer exists and LD_PRELOAD already has another library, prepend cleanly.
        let env_with: HashMap<String, String> = rdp_extra_env(&cfg, Some("/lib/other.so"), true)
            .into_iter()
            .collect();
        assert_eq!(
            env_with.get("CUPS_SERVER").map(String::as_str),
            Some("/tmp/selkies-runtime/selkies-cups/cups.sock")
        );
        assert_eq!(
            env_with.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/tmp/selkies-runtime")
        );
        assert_eq!(
            env_with.get("LD_PRELOAD").map(String::as_str),
            Some("/opt/selkies/lib/selkies/preload/selkies_v4l2_interposer.so:/lib/other.so")
        );

        // When interposer is missing, LD_PRELOAD must NOT be set.
        let env_without: HashMap<String, String> =
            rdp_extra_env(&cfg, None, false).into_iter().collect();
        assert!(!env_without.contains_key("LD_PRELOAD"));
    }

    #[test]
    fn rdp_cert_ignore_ipv6_and_rfx_default() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "fd00::1"),
            ("RDP_CERT_MODE", "ignore"),
        ]);
        let args = rdp_full_args(&cfg);
        assert!(args.iter().any(|a| a == "/v:[fd00::1]:3389"));
        assert!(args.iter().any(|a| a == "/cert:ignore"));
        assert!(args.iter().any(|a| a == "+rfx"));
        assert!(args.iter().any(|a| a == "/rfx-mode:image"));
    }

    #[test]
    fn rdp_live_size_override_and_fallback() {
        let cfg = load_cfg(&[("BACKEND", "rdp"), ("RDP_HOST", "vm-win")]);
        let hidpi = rdp_full_args_with_size(&cfg, Some((3240, 2016)));
        assert!(hidpi.iter().any(|a| a == "/size:3240x2016"));
        assert!(!hidpi.iter().any(|a| a == "/size:1920x1080"));

        let fallback_none = rdp_full_args_with_size(&cfg, None);
        assert!(fallback_none.iter().any(|a| a == "/size:1920x1080"));

        let fallback_invalid = rdp_full_args_with_size(&cfg, Some((0, 0)));
        assert!(fallback_invalid.iter().any(|a| a == "/size:1920x1080"));
    }

    #[test]
    fn rdp_gates_rdpsnd_debug_log_and_bounds_malloc_arenas() {
        let info_cfg = load_cfg(&[("BACKEND", "rdp"), ("RDP_HOST", "vm-win")]);
        let info_args = rdp_full_args(&info_cfg);
        assert!(
            !info_args.iter().any(|a| a.contains("rdpsnd:DEBUG")),
            "rdpsnd:DEBUG must be omitted at default info log level"
        );

        let dbg_cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("LOG_LEVEL", "debug"),
        ]);
        let dbg_args = rdp_full_args(&dbg_cfg);
        assert!(
            dbg_args
                .iter()
                .any(|a| a == "/log-filters:com.freerdp.channels.rdpsnd:DEBUG")
        );

        let env: HashMap<String, String> =
            rdp_extra_env(&info_cfg, None, false).into_iter().collect();
        assert_eq!(env.get("MALLOC_ARENA_MAX").map(String::as_str), Some("2"));
        assert_eq!(
            env.get("MALLOC_TRIM_THRESHOLD_").map(String::as_str),
            Some("131072")
        );
    }

    #[tokio::test]
    async fn wait_cups_ready_verifies_listening_unix_socket_and_times_out_cleanly() {
        let sock_path =
            std::env::temp_dir().join(format!("sq-cups-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock_path);

        let (_sd_tx, mut sd_rx) = watch::channel(false);
        // Non-existent socket -> bounded timeout returns Err cleanly.
        assert!(
            wait_cups_ready(&sock_path, Duration::from_millis(120), &mut sd_rx)
                .await
                .is_err()
        );

        // Bind a real listening Unix socket -> wait_cups_ready returns Ok immediately!
        let listener = tokio::net::UnixListener::bind(&sock_path).expect("bind mock cups.sock");
        assert!(
            wait_cups_ready(&sock_path, Duration::from_secs(1), &mut sd_rx)
                .await
                .is_ok()
        );
        drop(listener);
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn rdp_custom_stealth_names_override_defaults() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("ENABLE_FILE_TRANSFERS", "both"),
            ("FILE_TRANSFER_DIR", "/transfer"),
            ("ENABLE_PRINTING", "1"),
            ("RDP_PRINTER_NAME", "Brother_HL-L2350DW"),
            ("RDP_DRIVE_NAME", "Docs"),
            ("RDP_CLIENT_HOSTNAME", "DESKTOP-99"),
        ]);
        let args = rdp_full_args(&cfg);
        assert!(
            args.iter()
                .any(|a| a == "/printer:Brother_HL-L2350DW,Microsoft IPP Class Driver")
        );
        assert!(args.iter().any(|a| a == "/drive:Docs,/transfer"));
        assert!(args.iter().any(|a| a == "/client-hostname:DESKTOP-99"));
    }

    #[tokio::test]
    async fn ensure_cups_printer_alias_registers_via_ipp_over_unix_socket() {
        let base = std::env::temp_dir().join(format!("sq-cups-ipp-{}", std::process::id()));
        let ppd_dir = base.join("ppd");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&ppd_dir).unwrap();
        std::fs::write(
            base.join("printers.conf"),
            "<DefaultPrinter Selkies>\nDeviceURI selkies:/tmp/selkies-print\n</DefaultPrinter>\n",
        )
        .unwrap();
        let ppd_content = b"*PPD-Adobe: \"4.3\"\n*ModelName: \"Generic PDF\"\n";
        std::fs::write(ppd_dir.join("Selkies.ppd"), ppd_content).unwrap();

        let sock_path = base.join("cups.sock");
        let listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut req = Vec::new();
            let mut chunk = [0u8; 4096];
            let sep = loop {
                let n = conn.read(&mut chunk).await.unwrap();
                assert!(n > 0, "unexpected EOF before HTTP header end");
                req.extend_from_slice(&chunk[..n]);
                if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
            };
            let head = std::str::from_utf8(&req[..sep]).unwrap();
            let content_len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length:"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let total = sep + 4 + content_len;
            while req.len() < total {
                let n = conn.read(&mut chunk).await.unwrap();
                assert!(n > 0, "unexpected EOF before IPP body end");
                req.extend_from_slice(&chunk[..n]);
            }
            // Reply with interim 100 Continue + HTTP 200 + IPP 1.1 successful-ok (0x0000).
            let ipp_ok: [u8; 9] = [0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x03];
            let resp = format!(
                "HTTP/1.1 100 Continue\r\n\r\n\
                 HTTP/1.1 200 OK\r\nContent-Type: application/ipp\r\nContent-Length: {}\r\n\r\n",
                ipp_ok.len()
            );
            conn.write_all(resp.as_bytes()).await.unwrap();
            conn.write_all(&ipp_ok).await.unwrap();
            req
        });

        ensure_cups_printer_alias(&sock_path, "HP_LaserJet_Pro_M404n")
            .await
            .unwrap();
        let req = server.await.unwrap();
        let sep = req.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = std::str::from_utf8(&req[..sep]).unwrap();
        assert!(head.starts_with("POST /admin/ HTTP/1.1\r\n"));
        assert!(head.contains("Content-Type: application/ipp\r\n"));

        let body = &req[sep + 4..];
        assert_eq!(&body[0..4], &[0x01, 0x01, 0x40, 0x03]); // IPP 1.1 CUPS-Add-Modify-Printer
        let body_lossy = String::from_utf8_lossy(body);
        assert!(body_lossy.contains("ipp://localhost/printers/HP_LaserJet_Pro_M404n"));
        assert!(body_lossy.contains("selkies:/tmp/selkies-print"));
        assert!(body.ends_with(ppd_content));

        // "Selkies" itself is a no-op without touching the socket.
        ensure_cups_printer_alias(&sock_path, "Selkies")
            .await
            .unwrap();

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn push_ipp_attr_rejects_lengths_over_u16_max() {
        let mut buf = Vec::new();
        let huge = vec![b'a'; usize::from(u16::MAX) + 1];
        assert!(push_ipp_attr(&mut buf, IPP_TAG_URI, "device-uri", &huge).is_err());
        assert!(buf.is_empty());
    }

    #[test]
    fn rdp_resize_zero_omits_dynamic_resolution_and_ignores_live_size() {
        let cfg = load_cfg(&[
            ("BACKEND", "rdp"),
            ("RDP_HOST", "vm-win"),
            ("DISPLAY_WIDTH", "1440"),
            ("DISPLAY_HEIGHT", "900"),
            ("RDP_RESIZE", "0"),
        ]);
        let args = rdp_full_args_with_size(&cfg, Some((3240, 2016)));
        assert!(
            !args.iter().any(|a| a == "+dynamic-resolution"),
            "RDP_RESIZE=0 must omit +dynamic-resolution: {args:?}"
        );
        assert!(args.iter().any(|a| a == "/size:1440x900"));
        assert!(!args.iter().any(|a| a == "/size:3240x2016"));
    }
}
