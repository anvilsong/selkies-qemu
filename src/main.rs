//! `selkies-qemu` CLI entrypoint and backend supervisor.
//!
//! Preserves 100% CLI flag, `--healthcheck`, `--version`, and `SIGTERM`/`SIGINT`
//! parity with `cmd/selkies-qemu/main.go`.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use selkies_qemu::config::{Backend, Config, DbusDisplayServer, QemuAudioMode};
use selkies_qemu::dbus::audio::{
    MIC_RING_CAPACITY, MicRingBuffer, PCM_QUEUE_CAPACITY, PcmDropOldestQueue, run_pacat_sink,
    run_parec_mic_source, run_socket_audio_feeder,
};
use selkies_qemu::dbus::display::{DbusClipboardChannels, run_dbus_display_loop};
use selkies_qemu::rdp::run_rdp_loop;
use selkies_qemu::selkies::{active_viewers_fn, run_selkies_stack};
use selkies_qemu::types::{ClipboardEndpoints, ClipboardEvent, DisplayEvent, InputEvent};
use selkies_qemu::wayland::run_wayland_client;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Default)]
struct CliArgs {
    healthcheck: bool,
    show_version: bool,
    overrides: HashMap<&'static str, String>,
}

fn parse_cli<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = CliArgs::default();
    let mut iter = args.into_iter().map(|s| s.as_ref().to_string()).peekable();

    while let Some(arg) = iter.next() {
        let stripped = arg
            .strip_prefix("--")
            .or_else(|| arg.strip_prefix('-'))
            .ok_or_else(|| format!("unexpected positional argument: {arg:?}"))?;

        let (name, inline_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v.to_string())),
            None => (stripped, None),
        };

        let next_val = |inline: Option<String>,
                        it: &mut std::iter::Peekable<_>,
                        flag: &str|
         -> Result<String, String> {
            if let Some(v) = inline {
                return Ok(v);
            }
            it.next()
                .ok_or_else(|| format!("flag --{flag} requires a value"))
        };

        let parse_bool_flag = |inline: Option<String>| -> Result<bool, String> {
            match inline {
                None => Ok(true),
                Some(v) => match v.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" => Ok(true),
                    "0" | "false" | "no" => Ok(false),
                    _ => Err(format!("invalid boolean value {v:?} for --{name}")),
                },
            }
        };

        match name {
            "healthcheck" => out.healthcheck = parse_bool_flag(inline_val)?,
            "version" => out.show_version = parse_bool_flag(inline_val)?,
            "heal-xhci-tablet" => {
                let b = parse_bool_flag(inline_val)?;
                out.overrides.insert("QEMU_HEAL_XHCI_TABLET", b.to_string());
            }
            "backend" => {
                out.overrides
                    .insert("BACKEND", next_val(inline_val, &mut iter, name)?);
            }
            "qmp-socket" => {
                out.overrides
                    .insert("QMP_SOCKET", next_val(inline_val, &mut iter, name)?);
            }
            "audio-socket" => {
                out.overrides
                    .insert("AUDIO_SOCKET", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-host" => {
                out.overrides
                    .insert("RDP_HOST", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-port" => {
                out.overrides
                    .insert("RDP_PORT", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-user" => {
                out.overrides
                    .insert("RDP_USER", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-password-file" => {
                out.overrides
                    .insert("RDP_PASSWORD_FILE", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-gfx-mode" => {
                out.overrides
                    .insert("RDP_GFX_MODE", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-display-server" => {
                out.overrides
                    .insert("RDP_DISPLAY_SERVER", next_val(inline_val, &mut iter, name)?);
            }
            "rdp-cert-mode" => {
                out.overrides
                    .insert("RDP_CERT_MODE", next_val(inline_val, &mut iter, name)?);
            }
            "display" => {
                out.overrides
                    .insert("DISPLAY_NUM", next_val(inline_val, &mut iter, name)?);
            }
            "width" => {
                out.overrides
                    .insert("DISPLAY_WIDTH", next_val(inline_val, &mut iter, name)?);
            }
            "height" => {
                out.overrides
                    .insert("DISPLAY_HEIGHT", next_val(inline_val, &mut iter, name)?);
            }
            "fps" => {
                out.overrides
                    .insert("FPS", next_val(inline_val, &mut iter, name)?);
            }
            "port" => {
                out.overrides
                    .insert("SELKIES_PORT", next_val(inline_val, &mut iter, name)?);
            }
            "bind-host" => {
                out.overrides
                    .insert("SELKIES_BIND_HOST", next_val(inline_val, &mut iter, name)?);
            }
            "encoder" => {
                out.overrides
                    .insert("SELKIES_ENCODER", next_val(inline_val, &mut iter, name)?);
            }
            "bitrate" => {
                out.overrides
                    .insert("SELKIES_BITRATE", next_val(inline_val, &mut iter, name)?);
            }
            "log-level" => {
                out.overrides
                    .insert("LOG_LEVEL", next_val(inline_val, &mut iter, name)?);
            }
            "help" | "h" => {
                return Err(
                    "usage: selkies-qemu [--healthcheck] [--version] [--backend dbus|rdp] [--qmp-socket PATH] [--port N] ..."
                        .to_string(),
                );
            }
            other => return Err(format!("unknown flag: --{other}")),
        }
    }

    Ok(out)
}

fn run_healthcheck<F>(getenv: F, cli: &CliArgs) -> u8
where
    F: Fn(&str) -> Option<String>,
{
    let port_raw = cli
        .overrides
        .get("SELKIES_PORT")
        .cloned()
        .or_else(|| getenv("SELKIES_PORT"))
        .unwrap_or_else(|| "8080".to_string());
    let port: u16 = port_raw
        .trim()
        .parse()
        .ok()
        .filter(|&p| p > 0)
        .unwrap_or(8080);

    let bind = cli
        .overrides
        .get("SELKIES_BIND_HOST")
        .cloned()
        .or_else(|| getenv("SELKIES_BIND_HOST"))
        .unwrap_or_default();
    let bind = bind.trim();
    let host = if bind.is_empty() || bind == "0.0.0.0" || bind == "::" {
        "127.0.0.1"
    } else {
        bind
    };

    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return 1;
    };
    let addrs: Vec<SocketAddr> = addrs.collect();
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok() {
            return 0;
        }
    }
    1
}

/// Default Tokio worker thread count for the `selkies-qemu` supervisor.
///
/// Capped at 4 instead of `num_cpus` so high-vCPU hosts (e.g., 56-vCPU Proxmox
/// nodes) do not spawn dozens of idle Tokio worker threads and 64 MiB glibc
/// per-thread malloc arenas. Overridable via `TOKIO_WORKER_THREADS` (2..=64).
const DEFAULT_TOKIO_WORKER_THREADS: usize = 4;

fn resolve_tokio_worker_threads<F>(getenv: F) -> usize
where
    F: Fn(&str) -> Option<String>,
{
    getenv("TOKIO_WORKER_THREADS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .map(|n| n.clamp(2, 64))
        .unwrap_or(DEFAULT_TOKIO_WORKER_THREADS)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli(&args) {
        Ok(c) => c,
        Err(msg) => {
            let _ = writeln!(std::io::stderr(), "selkies-qemu: {msg}");
            return ExitCode::from(2);
        }
    };

    if cli.show_version {
        println!("selkies-qemu {VERSION}");
        return ExitCode::SUCCESS;
    }

    if cli.healthcheck {
        let code = run_healthcheck(|k| std::env::var(k).ok(), &cli);
        return ExitCode::from(code);
    }

    let workers = resolve_tokio_worker_threads(|k| std::env::var(k).ok());
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "selkies-qemu: failed to initialize tokio runtime: {err}"
            );
            return ExitCode::from(1);
        }
    };

    rt.block_on(async_main(cli))
}

async fn async_main(cli: CliArgs) -> ExitCode {
    let cfg = match Config::load(|key| {
        if let Some(v) = cli.overrides.get(key) {
            return Some(v.clone());
        }
        std::env::var(key).ok()
    }) {
        Ok(c) => c,
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "selkies-qemu: configuration error: {err}"
            );
            return ExitCode::from(2);
        }
    };

    let filter = EnvFilter::new(cfg.log_level.as_str());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();

    info!(
        version = VERSION,
        backend = %cfg.backend,
        display = %cfg.display_num,
        wayland = cfg.uses_wayland(),
        size = %cfg.size(),
        fps = cfg.fps,
        selkies_bind = %cfg.selkies_bind_host,
        selkies_port = cfg.selkies_port,
        basic_auth = cfg.auth_enabled(),
        encoder = %cfg.selkies_encoder,
        "selkies-qemu starting"
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let signal_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        info!("shutdown signal received");
        let _ = signal_tx.send(true);
    });

    let result = match cfg.backend {
        Backend::DBus => run_dbus_backend(cfg, shutdown_tx.clone(), shutdown_rx).await,
        Backend::Rdp => run_rdp_backend(cfg, shutdown_tx.clone(), shutdown_rx).await,
    };

    let _ = shutdown_tx.send(true);
    match result {
        Ok(()) => {
            info!("selkies-qemu stopped");
            ExitCode::SUCCESS
        }
        Err(err) => {
            error!(err = %err, "selkies-qemu failed");
            ExitCode::from(1)
        }
    }
}

async fn run_dbus_backend(
    cfg: Config,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    if cfg.dbus_display_server == DbusDisplayServer::X11 {
        warn!(
            "DBUS_DISPLAY_SERVER=x11 requested; pure-Rust Wayland Smithay frontend is the default"
        );
    }

    let (display_tx, display_rx) = mpsc::channel::<DisplayEvent>(64);
    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);

    let viewers = active_viewers_fn(cfg.selkies_port);

    // Optional audio pipeline (shared drop-oldest PCM queue fed by D-Bus Audio
    // and/or AUDIO_SOCKET, drained by pacat into PulseAudio sq_audio).
    let need_audio = cfg.qemu_audio_mode != QemuAudioMode::Socket || !cfg.audio_socket.is_empty();
    let audio_queue = if need_audio {
        Some(PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY))
    } else {
        None
    };

    let mut handles = Vec::new();

    if let Some(q) = audio_queue.as_ref() {
        let pacat_q = Arc::clone(q);
        let pacat_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            run_pacat_sink(pacat_q, pacat_sd).await;
        }));

        if !cfg.audio_socket.is_empty()
            && matches!(
                cfg.qemu_audio_mode,
                QemuAudioMode::Auto | QemuAudioMode::Socket
            )
        {
            let sock = cfg.audio_socket.clone();
            let sock_q = Arc::clone(q);
            let sock_sd = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                run_socket_audio_feeder(sock, sock_q, sock_sd).await;
            }));
        }
    }

    let mic_ring = if cfg.enable_microphone && cfg.qemu_audio_mode != QemuAudioMode::Socket {
        let ring = MicRingBuffer::new(MIC_RING_CAPACITY);
        let mic_r = Arc::clone(&ring);
        let mic_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            run_parec_mic_source(mic_r, mic_sd).await;
        }));
        Some(ring)
    } else {
        None
    };

    let (dbus_clip, wl_clip) = if cfg.qemu_dbus_clipboard {
        let (to_guest_tx, from_wl_rx) = mpsc::channel::<ClipboardEvent>(16);
        let (to_wl_tx, from_guest_rx) = mpsc::channel::<ClipboardEvent>(16);
        (
            Some(DbusClipboardChannels {
                from_wayland: from_wl_rx,
                to_wayland: to_wl_tx,
            }),
            Some(ClipboardEndpoints {
                to_guest: to_guest_tx,
                from_guest: from_guest_rx,
            }),
        )
    } else {
        (None, None)
    };

    let cfg_dbus = cfg.clone();
    let sd_dbus = shutdown_rx.clone();
    let audio_q_dbus = audio_queue.clone();
    let dbus_task = tokio::spawn(async move {
        run_dbus_display_loop(
            cfg_dbus,
            display_tx,
            input_rx,
            audio_q_dbus,
            mic_ring,
            dbus_clip,
            viewers,
            sd_dbus,
        )
        .await;
    });

    let cfg_wl = cfg.clone();
    let sd_wl = shutdown_rx.clone();
    let wl_task = tokio::spawn(async move {
        run_wayland_client(&cfg_wl, display_rx, input_tx, wl_clip, sd_wl).await
    });

    let cfg_selkies = cfg.clone();
    let sd_selkies = shutdown_rx.clone();
    let selkies_task =
        tokio::spawn(async move { run_selkies_stack(&cfg_selkies, sd_selkies).await });

    let mut sd_wait = shutdown_rx.clone();
    let outcome: Result<(), String> = tokio::select! {
        res = selkies_task => {
            match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("selkies supervisor panicked: {e}")),
            }
        }
        res = wl_task => {
            match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("wayland client panicked: {e}")),
            }
        }
        _ = sd_wait.changed() => Ok(()),
    };

    let _ = shutdown_tx.send(true);
    if let Some(q) = audio_queue {
        q.close();
    }
    dbus_task.abort();
    for h in handles {
        h.abort();
    }
    outcome
}

async fn run_rdp_backend(
    cfg: Config,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let cfg_selkies = cfg.clone();
    let sd_selkies = shutdown_rx.clone();
    let selkies_task =
        tokio::spawn(async move { run_selkies_stack(&cfg_selkies, sd_selkies).await });

    let cfg_rdp = cfg.clone();
    let sd_rdp = shutdown_rx.clone();
    let rdp_task = tokio::spawn(async move { run_rdp_loop(&cfg_rdp, sd_rdp).await });

    let mut sd_wait = shutdown_rx.clone();
    let outcome: Result<(), String> = tokio::select! {
        res = selkies_task => {
            match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("selkies supervisor panicked: {e}")),
            }
        }
        res = rdp_task => {
            match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("rdp supervisor panicked: {e}")),
            }
        }
        _ = sd_wait.changed() => Ok(()),
    };

    let _ = shutdown_tx.send(true);
    outcome
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn cli_parses_single_and_double_dash_flags() {
        let cli = parse_cli([
            "-backend",
            "rdp",
            "--rdp-host=10.0.0.5",
            "--rdp-gfx-mode",
            "avc444",
            "--port",
            "9090",
            "--heal-xhci-tablet",
        ])
        .expect("valid flags");
        assert_eq!(
            cli.overrides.get("BACKEND").map(String::as_str),
            Some("rdp")
        );
        assert_eq!(
            cli.overrides.get("RDP_HOST").map(String::as_str),
            Some("10.0.0.5")
        );
        assert_eq!(
            cli.overrides.get("RDP_GFX_MODE").map(String::as_str),
            Some("avc444")
        );
        assert_eq!(
            cli.overrides.get("SELKIES_PORT").map(String::as_str),
            Some("9090")
        );
        assert_eq!(
            cli.overrides
                .get("QEMU_HEAL_XHCI_TABLET")
                .map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn healthcheck_succeeds_against_listening_tcp_port() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let cli = parse_cli(["--healthcheck", "--port", &port.to_string()]).unwrap();
        assert_eq!(run_healthcheck(|_| None, &cli), 0);
        drop(listener);
    }

    #[test]
    fn healthcheck_fails_when_port_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let cli = parse_cli(["--healthcheck", "--port", &port.to_string()]).unwrap();
        assert_eq!(run_healthcheck(|_| None, &cli), 1);
    }

    #[test]
    fn tokio_worker_threads_defaults_to_four_and_clamps_overrides() {
        assert_eq!(resolve_tokio_worker_threads(|_| None), 4);
        assert_eq!(resolve_tokio_worker_threads(|_| Some("".into())), 4);
        assert_eq!(resolve_tokio_worker_threads(|_| Some("0".into())), 4);
        assert_eq!(resolve_tokio_worker_threads(|_| Some("1".into())), 2);
        assert_eq!(resolve_tokio_worker_threads(|_| Some("8".into())), 8);
        assert_eq!(resolve_tokio_worker_threads(|_| Some("256".into())), 64);
    }
}
