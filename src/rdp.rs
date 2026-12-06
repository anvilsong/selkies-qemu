//! FreeRDP 3.x backend (`BACKEND=rdp`): supervises `xfreerdp3` (XLibre `Xvfb`,
//! default) or `wlfreerdp3` (`selkies --wayland` Smithay compositor) with
//! `/from-stdin` password piping, dynamic resolution, clipboard, and PulseAudio
//! `rdpsnd` audio forwarding.
//!
//! Security & FreeRDP 3.x invariants:
//! - Passwords are ALWAYS piped over child stdin via `/from-stdin`, NEVER
//!   passed via `/p:` in argv, and the FreeRDP command line is never logged.
//! - FreeRDP 3.x trap switches without `+/-` semantics (`-microphone`, `-usb`,
//!   `-printer`, `-drives`, `-home-drive`) are omitted so those channels remain
//!   disabled.
//! - `+async-update` and `+async-channels` are omitted to avoid FreeRDP 3.x
//!   update-loop deadlocks.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::config::{Config, RdpCertMode, RdpDisplayServer, RdpGfxMode};
use crate::selkies::{
    PULSE_SINK_NAME, PULSE_SOCK, display_unix_socket, read_tail_ring, sleep_or_shutdown,
    wait_pulse_ready, wait_shutdown, wayland_socket_path,
};

/// Supervises `xfreerdp3` or `wlfreerdp3` for the lifetime of `shutdown`,
/// waiting for the display server socket and PulseAudio readiness before the
/// initial spawn, then respawning with a 2 s backoff on exit.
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

    if let Err(e) = wait_pulse_ready(&mut shutdown).await {
        if *shutdown.borrow() {
            return Ok(());
        }
        warn!(
            target: "rdp",
            err = %e,
            "pulseaudio not ready before FreeRDP; sound channel may fail"
        );
    }

    let bin = resolve_freerdp_bin(cfg.rdp_display_server);

    while !*shutdown.borrow() {
        let args = rdp_full_args(cfg);
        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        match cfg.rdp_display_server {
            RdpDisplayServer::X11 => {
                cmd.env("DISPLAY", &cfg.display_num);
            }
            RdpDisplayServer::Wayland => {
                cmd.env_remove("DISPLAY")
                    .env("XDG_RUNTIME_DIR", &cfg.wayland_runtime_dir)
                    .env("WAYLAND_DISPLAY", &cfg.wayland_socket);
            }
        }

        info!(
            target: "rdp",
            bin = %bin,
            display_server = cfg.rdp_display_server.as_str(),
            host = %cfg.rdp_host,
            port = cfg.rdp_port,
            size = %cfg.size(),
            gfx = cfg.rdp_gfx_mode.as_str(),
            cert = cfg.rdp_cert_mode.as_str(),
            "freerdp spawn"
        );

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                warn!(target: "rdp", bin = %bin, err = %e, "freerdp start failed — respawning in 2s");
                if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                    return Ok(());
                }
                continue;
            }
        };

        if let Some(mut stdin) = child.stdin.take() {
            let mut payload = String::with_capacity(cfg.rdp_password.len() + 1);
            payload.push_str(&cfg.rdp_password);
            payload.push('\n');
            if let Err(e) = stdin.write_all(payload.as_bytes()).await {
                warn!(target: "rdp", err = %e, "freerdp stdin password write failed");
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
            return Ok(());
        };
        let tail = tail.trim();
        if tail.is_empty() {
            warn!(target: "rdp", bin = %bin, result = ?res, "freerdp exited — respawning in 2s");
        } else {
            warn!(target: "rdp", bin = %bin, result = ?res, stderr = %tail, "freerdp exited — respawning in 2s");
        }

        if !sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
            return Ok(());
        }
    }

    Ok(())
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

/// Builds the full FreeRDP 3.x argument vector (never contains `/p:` or secrets).
pub(crate) fn rdp_full_args(cfg: &Config) -> Vec<String> {
    let mut args = rdp_base_args(cfg);
    args.extend(rdp_gfx_args(cfg.rdp_gfx_mode));
    args.extend(rdp_sound_args());
    args
}

pub(crate) fn rdp_base_args(cfg: &Config) -> Vec<String> {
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
        format!("/size:{}", cfg.size()),
        "+dynamic-resolution".to_string(),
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

pub(crate) fn rdp_sound_args() -> Vec<String> {
    vec![
        format!("/sound:sys:pulse,dev:{PULSE_SINK_NAME},format:1,quality:high,latency:30"),
        "/log-filters:com.freerdp.channels.rdpsnd:DEBUG".to_string(),
    ]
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

        for forbidden in [
            "/p:",
            "ultra-secret-password",
            "-microphone",
            "-usb",
            "-printer",
            "-drives",
            "-home-drive",
            "+async-update",
            "+async-channels",
        ] {
            assert!(
                !args.iter().any(|a| a.contains(forbidden)),
                "forbidden arg {forbidden:?} found in {args:?}"
            );
        }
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
}
