//! `selkies-qemu` CLI entrypoint and backend supervisor.
//!
//! Preserves 100% CLI flag, `--healthcheck`, `--version`, and `SIGTERM`/`SIGINT`
//! parity with `cmd/selkies-qemu/main.go`.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::time::Duration;

use selkies_qemu::automation::{AutomationServerConfig, FrameSnapshotHub};
use selkies_qemu::checkpoints::{CheckpointConfig, CheckpointManager};
use selkies_qemu::config::{Backend, Config, DbusDisplayServer, QemuAudioMode, RdpDisplayServer};
use selkies_qemu::dbus::audio::{
    FrameAligner, MIC_RING_CAPACITY, MicRingBuffer, PCM_QUEUE_CAPACITY, PcmDropOldestQueue,
    PulseAudioTuning, run_audio_telemetry, run_pacat_sink_with_tuning,
    run_parec_mic_source_with_tuning, run_socket_audio_feeder_gated,
};
use selkies_qemu::dbus::display::{
    DbusClipboardChannels, FastFrameActivity, FastFrameLink, run_dbus_display_loop,
    run_fastframe_display_forwarder,
};
use selkies_qemu::dbus::serial::SerialConsoleManager;
use selkies_qemu::fastframe::{
    FastFrameChannels, FastFrameConfig, FastFrameError, FastFrameHooks, run_fastframe,
    run_ivshmem_poller_with_hooks_and_automation,
};
use selkies_qemu::files_api::{JailedFiles, TransferConfig, TransferManager};
use selkies_qemu::rdp::run_rdp_loop;
use selkies_qemu::selkies::{active_viewers_fn, atomic_viewers_fn, run_selkies_stack};
use selkies_qemu::types::{
    ClipboardEndpoints, ClipboardEvent, ClipboardSyncGate, DisplayEvent, DisplayMailbox,
    DisplaySender, InputEvent, ViewerCountFn,
};
use selkies_qemu::usbredir::{
    UsbRedirGamepadHandle, UsbRedirInput, UsbRedirMouseHandle, UsbRedirRuntime,
    UsbRedirWebcamHandle, spawn_from_config, spawn_webcam_feeder_from_config,
};
use selkies_qemu::wayland::run_wayland_client;
use selkies_qemu::x11_resize::{run_x11_automation_bridge, run_x11_clipboard_sink};
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, error, info, warn};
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
            "enable-ui-tools" => {
                let b = parse_bool_flag(inline_val)?;
                out.overrides.insert("ENABLE_UI_TOOLS", b.to_string());
            }
            "backend" => {
                out.overrides
                    .insert("BACKEND", next_val(inline_val, &mut iter, name)?);
            }
            "qmp-socket" => {
                out.overrides
                    .insert("QMP_SOCKET", next_val(inline_val, &mut iter, name)?);
            }
            "qga-socket" => {
                out.overrides
                    .insert("QGA_SOCKET", next_val(inline_val, &mut iter, name)?);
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
                    "usage: selkies-qemu [--healthcheck] [--version] [--backend dbus|rdp|x11] [--qmp-socket PATH] [--port N] ..."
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
/// Capped at 4 instead of `num_cpus` so high-vCPU virtualization hosts do not
/// spawn dozens of idle Tokio worker threads and 64 MiB glibc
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

    // Opt-in host-side `usbredir` virtual USB devices (`USBREDIR_SOCKET`);
    // `None` (zero tasks, zero behavior change) when the socket is unset.
    let mut usbredir: Option<UsbRedirRuntime> = match spawn_from_config(&cfg, shutdown_rx.clone()) {
        Ok(rt) => rt,
        Err(err) => {
            error!(err = %err, "usbredir configuration invalid");
            return ExitCode::from(2);
        }
    };
    if let Some(runtime) = usbredir.as_mut() {
        spawn_webcam_feeder_from_config(&cfg, runtime, shutdown_rx.clone());
    }
    let usb_mouse = usbredir.as_ref().and_then(|rt| rt.mouse.clone());
    let usb_input = usbredir.as_ref().and_then(|rt| rt.input.clone());
    let usb_gamepad_handle = usbredir.as_ref().and_then(|rt| rt.gamepad.clone());
    let usb_webcam = usbredir.as_ref().and_then(|rt| rt.webcam.clone());

    let result = match cfg.backend {
        Backend::DBus => {
            run_dbus_backend(
                cfg,
                shutdown_tx.clone(),
                shutdown_rx,
                usb_mouse,
                usb_input,
                usb_gamepad_handle,
                usb_webcam,
            )
            .await
        }
        Backend::Rdp => run_rdp_backend(cfg, shutdown_tx.clone(), shutdown_rx, usb_input).await,
        Backend::X11 => run_x11_backend(cfg, shutdown_tx.clone(), shutdown_rx, usb_input).await,
    };

    let _ = shutdown_tx.send(true);
    if let Some(rt) = usbredir {
        // Let devices send `device_disconnect` and await QEMU's ack.
        rt.shutdown(Duration::from_millis(1500)).await;
    }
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
    usb_mouse: Option<UsbRedirMouseHandle>,
    usb_input: Option<Arc<UsbRedirInput>>,
    usb_gamepad_handle: Option<UsbRedirGamepadHandle>,
    usb_webcam: Option<UsbRedirWebcamHandle>,
) -> Result<(), String> {
    let usb_gamepad = usb_gamepad_handle.is_some();
    if cfg.dbus_display_server == DbusDisplayServer::X11 {
        warn!(
            "DBUS_DISPLAY_SERVER=x11 requested; pure-Rust Wayland Smithay frontend is the default"
        );
    }

    let (ctrl_display_tx, display_rx) = mpsc::channel::<DisplayEvent>(64);
    let display_mailbox = DisplayMailbox::new();
    let display_tx = DisplaySender::new(ctrl_display_tx, Arc::clone(&display_mailbox));
    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
    let dmabuf_available = Arc::new(AtomicBool::new(false));
    let use_builtin = selkies_qemu::mobile_console::should_use_builtin_console(&cfg);
    let builtin_subscribers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (automation_hub, automation_refresh) = if cfg.automation_enabled() || use_builtin {
        let refresh = Arc::new(tokio::sync::Notify::new());
        let hub = Arc::new(FrameSnapshotHub::with_on_demand_refresh(Arc::clone(
            &refresh,
        )));
        (Some(hub), Some(refresh))
    } else {
        (None, None)
    };

    let base_viewers = if use_builtin {
        atomic_viewers_fn(Arc::clone(&builtin_subscribers))
    } else {
        active_viewers_fn(cfg.selkies_port)
    };
    let viewers: ViewerCountFn = if automation_hub.is_some() {
        Arc::new(move || base_viewers().max(1))
    } else {
        base_viewers
    };

    // Optional audio pipeline (shared drop-oldest PCM queue fed by D-Bus Audio
    // and/or AUDIO_SOCKET, drained by pacat into PulseAudio sq_audio).
    let audio_tuning = cfg.pulse_audio_tuning();
    let need_audio = cfg.qemu_audio_mode != QemuAudioMode::Socket || !cfg.audio_socket.is_empty();
    let audio_queue = if need_audio {
        Some(PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY))
    } else {
        None
    };

    let mut handles = Vec::new();

    let builtin_audio_out = if use_builtin {
        audio_queue.as_ref().map(|q| {
            let (hub, task) = selkies_qemu::mobile_console::spawn_builtin_audio_fanout(
                Arc::clone(q),
                shutdown_rx.clone(),
            );
            handles.push(task);
            hub
        })
    } else {
        None
    };

    let mic_ring = if cfg.enable_microphone && cfg.qemu_audio_mode != QemuAudioMode::Socket {
        let ring = MicRingBuffer::new(MIC_RING_CAPACITY);
        if !use_builtin {
            let mic_r = Arc::clone(&ring);
            let mic_sd = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                run_parec_mic_source_with_tuning(mic_r, audio_tuning, mic_sd).await;
            }));
        }
        Some(ring)
    } else {
        None
    };

    let serial_manager =
        if (cfg.automation_enabled() || cfg.enable_ui_tools) && cfg.automation_enable_serial {
            Some(Arc::new(SerialConsoleManager::new(true)))
        } else {
            None
        };
    let transfer_manager = Arc::new(TransferManager::new(
        JailedFiles::new(
            std::path::PathBuf::from(&cfg.file_transfer_dir),
            cfg.file_transfers,
        ),
        TransferConfig::from_config(&cfg),
    ));
    let shared_qmp = selkies_qemu::qmp::SharedQmp::new();
    let checkpoint_manager = if cfg.checkpoints_enabled {
        Some(Arc::new(
            CheckpointManager::new(
                CheckpointConfig::from_config(&cfg),
                Some(input_tx.clone()),
                serial_manager.clone(),
            )
            .with_qga_socket(cfg.qga_socket.clone()),
        ))
    } else {
        None
    };

    if use_builtin {
        if let Some(hub) = automation_hub.as_ref() {
            let console_cfg = selkies_qemu::mobile_console::MobileConsoleConfig::from_config(&cfg);
            let console_hub = Arc::clone(hub);
            let console_input = input_tx.clone();
            let console_serial = serial_manager.clone();
            let console_transfers = Some(Arc::clone(&transfer_manager));
            let console_checkpoints = checkpoint_manager.clone();
            let console_media = selkies_qemu::mobile_console::MobileMediaHandles {
                audio_out: builtin_audio_out.clone(),
                mic_ring: mic_ring.clone(),
                webcam: usb_webcam,
                gamepad: usb_gamepad_handle,
            };
            let console_subs = Arc::clone(&builtin_subscribers);
            let console_sd = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                if let Err(err) = selkies_qemu::mobile_console::run_mobile_console_with_serial(
                    console_cfg,
                    console_hub,
                    console_input,
                    console_serial,
                    console_transfers,
                    console_checkpoints,
                    console_media,
                    console_subs,
                    console_sd,
                )
                .await
                {
                    error!(err = %err, "built-in console stopped");
                }
            }));
        }
    } else if cfg.enable_ui_tools {
        let proxy_cfg = selkies_qemu::ui_proxy::UiProxyConfig::from_config(&cfg);
        let proxy_serial = serial_manager.clone();
        let proxy_transfers = Arc::clone(&transfer_manager);
        let proxy_checkpoints = checkpoint_manager.clone();
        let proxy_hub = automation_hub.clone();
        let proxy_input = Some(input_tx.clone());
        let proxy_qmp = Some(Arc::clone(&shared_qmp));
        let proxy_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            if let Err(err) = selkies_qemu::ui_proxy::run_ui_proxy_with_qmp(
                proxy_cfg,
                proxy_serial,
                proxy_transfers,
                proxy_checkpoints,
                proxy_hub,
                proxy_input,
                proxy_qmp,
                proxy_sd,
            )
            .await
            {
                error!(err = %err, "UI tools proxy stopped");
            }
        }));
    }

    if let Some(hub) = automation_hub.as_ref() {
        let server_cfg = AutomationServerConfig::from_config(&cfg);
        let server_hub = Arc::clone(hub);
        let server_input = input_tx.clone();
        let server_usb = usb_input.clone();
        let server_serial = serial_manager.clone();
        let server_transfers = Some(Arc::clone(&transfer_manager));
        let server_checkpoints = checkpoint_manager.clone();
        let server_qmp = Some(Arc::clone(&shared_qmp));
        let server_shutdown = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            if let Err(err) = selkies_qemu::automation::run_server_with_qmp(
                server_cfg,
                server_hub,
                server_input,
                server_usb,
                server_serial,
                server_transfers,
                server_checkpoints,
                server_qmp,
                server_shutdown,
            )
            .await
            {
                error!(err = %err, "automation server stopped");
            }
        }));
    }

    if let Some(q) = audio_queue.as_ref() {
        if !use_builtin {
            let pacat_q = Arc::clone(q);
            let pacat_sd = shutdown_rx.clone();
            handles.push(tokio::spawn(async move {
                run_pacat_sink_with_tuning(pacat_q, audio_tuning, pacat_sd).await;
            }));
        }

        if !cfg.audio_socket.is_empty()
            && matches!(
                cfg.qemu_audio_mode,
                QemuAudioMode::Auto | QemuAudioMode::Socket
            )
        {
            let sock = cfg.audio_socket.clone();
            let sock_q = Arc::clone(q);
            let sock_sd = shutdown_rx.clone();
            let gate_on_dbus = cfg.qemu_audio_mode == QemuAudioMode::Auto;
            handles.push(tokio::spawn(async move {
                run_socket_audio_feeder_gated(sock, sock_q, gate_on_dbus, sock_sd).await;
            }));
        }
    }

    if audio_queue.is_some() || mic_ring.is_some() {
        handles.push(tokio::spawn(run_audio_telemetry(
            audio_queue.clone(),
            mic_ring.clone(),
            shutdown_rx.clone(),
        )));
    }

    // Opt-in FastFrame guest-agent fast path (`None` = zero tasks/overhead).
    let ff_tcp = !cfg.fastframe_listen.is_empty();
    let mut fastframe = cfg.fastframe_enabled().then(|| {
        FastFrameSetup::new(
            &cfg,
            display_tx.clone(),
            automation_hub.clone(),
            &mut handles,
        )
    });

    let (dbus_clip, wl_clip) = if cfg.qemu_dbus_clipboard || ff_tcp {
        let (to_guest_tx, from_wl_rx) = mpsc::channel::<ClipboardEvent>(16);
        let (to_wl_tx, from_guest_rx) = mpsc::channel::<ClipboardEvent>(16);
        if let Some(sm) = serial_manager.as_ref() {
            sm.set_clipboard_to_wayland(Some(to_wl_tx.clone()));
            sm.set_automation_hub(automation_hub.clone());
        }
        let ff = fastframe.as_mut().filter(|_| ff_tcp);
        let dbus_from_wl = match ff {
            None => Some(from_wl_rx),
            Some(ff) => {
                // Guest `ClipboardText` -> Wayland (same path as D-Bus grabs).
                ff.channels.clipboard_text_tx = Some(to_wl_tx.clone());
                let (ff_clip_tx, ff_clip_rx) = mpsc::channel::<ClipboardEvent>(16);
                ff.channels.clipboard_text_rx = Some(ff_clip_rx);
                if cfg.qemu_dbus_clipboard {
                    // Tee Wayland -> {FastFrame guest, QEMU D-Bus clipboard}.
                    let (dbus_tx, dbus_rx) = mpsc::channel::<ClipboardEvent>(16);
                    handles.push(tokio::spawn(tee_clipboard(from_wl_rx, ff_clip_tx, dbus_tx)));
                    Some(dbus_rx)
                } else {
                    handles.push(tokio::spawn(tee_clipboard_ff_only(from_wl_rx, ff_clip_tx)));
                    None
                }
            }
        };
        let sync_gate = cfg.qemu_dbus_clipboard.then(ClipboardSyncGate::new);
        (
            cfg.qemu_dbus_clipboard
                .then_some(dbus_from_wl)
                .flatten()
                .map(|from_wayland| DbusClipboardChannels {
                    from_wayland,
                    to_wayland: to_wl_tx,
                    sync_gate: sync_gate.clone(),
                }),
            Some(ClipboardEndpoints {
                to_guest: to_guest_tx,
                from_guest: from_guest_rx,
                sync_gate,
            }),
        )
    } else {
        (None, None)
    };

    let fastframe_link = fastframe.map(|ff| ff.spawn(&cfg, shutdown_rx.clone(), &mut handles));
    let fastframe_active_mask = fastframe_link
        .as_ref()
        .map(|link| link.activity.active_mask())
        .unwrap_or_else(|| Arc::new(AtomicU32::new(0)));
    let (wl_ready_tx, mut wl_ready_rx) = watch::channel(false);

    let mut cfg_dbus = cfg.clone();
    if usb_gamepad {
        // The usbredir DS4 consumes Selkies' `selkies_event1000.sock`; skip the
        // competing per-session uinput gamepad bridge (Selkies keeps its
        // gamepad enabled via its own `cfg` clone).
        cfg_dbus.enable_gamepad = false;
    }
    let sd_dbus = shutdown_rx.clone();
    let audio_q_dbus = audio_queue.clone();
    let automation_dbus = automation_hub.clone();
    let dmabuf_dbus = Arc::clone(&dmabuf_available);
    let dbus_task = tokio::spawn(async move {
        // Give the Wayland client a bounded window to complete its initial
        // globals roundtrip before registering the QEMU D-Bus listener so
        // `dmabuf_available` reflects `zwp_linux_dmabuf_v1` (and
        // `ext_image_copy_capture_manager_v1` when automation is enabled) on
        // first `GetAll`.
        if cfg_dbus.dbus_dmabuf && !*wl_ready_rx.borrow() {
            let mut sd_wait = sd_dbus.clone();
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                tokio::select! {
                    _ = wl_ready_rx.wait_for(|&ready| ready) => {}
                    _ = sd_wait.changed() => {}
                }
            })
            .await;
        }
        run_dbus_display_loop(
            cfg_dbus,
            display_tx,
            input_rx,
            audio_q_dbus,
            mic_ring,
            dbus_clip,
            viewers,
            usb_mouse,
            usb_input,
            fastframe_link,
            automation_dbus,
            serial_manager,
            checkpoint_manager,
            Some(shared_qmp),
            dmabuf_dbus,
            sd_dbus,
        )
        .await;
    });

    let cfg_wl = cfg.clone();
    let sd_wl = shutdown_rx.clone();
    let wl_automation_hub = automation_hub.clone();
    let wl_task = tokio::spawn(async move {
        run_wayland_client(
            &cfg_wl,
            display_rx,
            display_mailbox,
            input_tx,
            wl_clip,
            dmabuf_available,
            fastframe_active_mask,
            wl_automation_hub,
            automation_refresh,
            wl_ready_tx,
            sd_wl,
        )
        .await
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

/// Wiring for the opt-in `FastFrame` guest-agent fast path
/// (`FASTFRAME_LISTEN` / `FASTFRAME_SHM_PATH`).
struct FastFrameSetup {
    channels: FastFrameChannels,
    activity: Arc<FastFrameActivity>,
    resize_tx: Option<mpsc::Sender<(u32, u32, u32)>>,
}

/// `AudioInPcm48k` chunk: 20 ms of 48 kHz stereo `s16le`.
const FASTFRAME_MIC_CHUNK_BYTES: usize = 3840;
/// Mic feeder cadence (one chunk period).
const FASTFRAME_MIC_TICK: Duration = Duration::from_millis(20);
/// Max chunks forwarded per tick (bounds catch-up after a stall).
const FASTFRAME_MIC_MAX_CHUNKS_PER_TICK: usize = 4;

impl FastFrameSetup {
    /// Creates the display forwarder (FastFrame -> activity stamp -> Wayland)
    /// plus TCP-only audio and resize channels.
    fn new(
        cfg: &Config,
        display_tx: DisplaySender,
        automation_hub: Option<Arc<FrameSnapshotHub>>,
        handles: &mut Vec<tokio::task::JoinHandle<()>>,
    ) -> Self {
        let activity = FastFrameActivity::new();
        let (ff_display_tx, ff_display_rx) = mpsc::channel::<DisplayEvent>(64);
        let fwd_activity = Arc::clone(&activity);
        handles.push(tokio::spawn(run_fastframe_display_forwarder(
            ff_display_rx,
            display_tx,
            fwd_activity,
            automation_hub,
        )));
        let mut channels = FastFrameChannels::new(ff_display_tx);
        let keepalive_activity = Arc::clone(&activity);
        channels.hooks.on_keepalive = Some(Arc::new(move |console_idx| {
            keepalive_activity.touch_alive(console_idx);
        }));
        let release_activity = Arc::clone(&activity);
        channels.hooks.on_release = Some(Arc::new(move |console_idx| {
            release_activity.release(console_idx);
        }));
        let mut resize_tx = None;
        if !cfg.fastframe_listen.is_empty() {
            let (tx, rx) = mpsc::channel::<(u32, u32, u32)>(8);
            channels.resize_rx = Some(rx);
            resize_tx = Some(tx);
        }
        Self {
            channels,
            activity,
            resize_tx,
        }
    }

    /// Spawns audio feeders and the supervised `FastFrame` transports.
    fn spawn(
        mut self,
        cfg: &Config,
        shutdown: watch::Receiver<bool>,
        handles: &mut Vec<tokio::task::JoinHandle<()>>,
    ) -> FastFrameLink {
        let ff_cfg = cfg.fastframe_config();
        let audio_tuning = cfg.pulse_audio_tuning();
        if ff_cfg.listen_addr.is_some() {
            // Guest `AudioOutPcm48k` -> dedicated `pacat` stream into `sq_audio`
            // (PulseAudio mixes it with QEMU's own stream).
            let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>(16);
            self.channels.audio_out_tx = Some(out_tx);
            handles.push(tokio::spawn(run_fastframe_audio_out(
                out_rx,
                audio_tuning,
                shutdown.clone(),
            )));
            if cfg.enable_microphone {
                // Browser mic -> dedicated `parec` ring -> guest `AudioInPcm48k`.
                let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(16);
                self.channels.audio_in_rx = Some(in_rx);
                let ring = MicRingBuffer::new(MIC_RING_CAPACITY);
                let parec_ring = Arc::clone(&ring);
                let parec_sd = shutdown.clone();
                handles.push(tokio::spawn(async move {
                    run_parec_mic_source_with_tuning(parec_ring, audio_tuning, parec_sd).await;
                }));
                handles.push(tokio::spawn(run_audio_telemetry(
                    None,
                    Some(Arc::clone(&ring)),
                    shutdown.clone(),
                )));
                handles.push(tokio::spawn(run_fastframe_mic_feeder(
                    ring,
                    in_tx,
                    shutdown.clone(),
                )));
            }
        }

        let FastFrameConfig {
            listen_addr,
            shm_path,
            max_frame_bytes,
            shm_poll_interval,
        } = ff_cfg;
        if let Some(path) = shm_path {
            let tx = self.channels.display_tx.clone();
            let hooks = self.channels.hooks.clone();
            let automation = self.channels.automation_hub.clone();
            handles.push(tokio::spawn(supervise_ivshmem_poller(
                path,
                tx,
                shm_poll_interval,
                hooks,
                automation,
                shutdown.clone(),
            )));
        }
        if let Some(addr) = listen_addr {
            let tcp_cfg = FastFrameConfig {
                listen_addr: Some(addr.clone()),
                shm_path: None,
                max_frame_bytes,
                shm_poll_interval,
            };
            let channels = self.channels;
            let sd = shutdown;
            handles.push(tokio::spawn(async move {
                match run_fastframe(tcp_cfg, channels, sd).await {
                    Ok(()) => info!(addr = %addr, "FastFrame SQFF server stopped"),
                    Err(err) => error!(addr = %addr, err = %err, "FastFrame SQFF server failed"),
                }
            }));
        }
        info!(
            listen = %cfg.fastframe_listen,
            shm = %cfg.fastframe_shm_path,
            "FastFrame guest-agent fast path enabled"
        );
        FastFrameLink {
            activity: self.activity,
            resize_tx: self.resize_tx,
        }
    }
}

/// Runs the `SQSH` ivshmem poller, retrying with backoff while the backing
/// file is missing (e.g. QEMU not started yet) until shutdown.
async fn supervise_ivshmem_poller(
    path: std::path::PathBuf,
    display_tx: mpsc::Sender<DisplayEvent>,
    poll_interval: Duration,
    hooks: FastFrameHooks,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(1);
    loop {
        match run_ivshmem_poller_with_hooks_and_automation(
            path.clone(),
            display_tx.clone(),
            poll_interval,
            hooks.clone(),
            automation_hub.clone(),
            shutdown.clone(),
        )
        .await
        {
            Ok(()) => {
                info!(path = %path.display(), "FastFrame SQSH poller stopped");
                return;
            }
            Err(err @ FastFrameError::ChannelClosed(_)) => {
                info!(path = %path.display(), err = %err, "FastFrame SQSH poller stopped");
                return;
            }
            Err(err) => warn!(
                path = %path.display(),
                err = %err,
                retry_in_secs = backoff.as_secs(),
                "FastFrame SQSH poller failed; retrying"
            ),
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

/// Feeds guest `AudioOutPcm48k` chunks into a lazily started dedicated
/// Drains guest `AudioOutPcm48k` chunks into a pre-spawned `pacat` stream so
/// cold-start FD counts stay flat and first-packet audio has zero spawn lag.
async fn run_fastframe_audio_out(
    mut rx: mpsc::Receiver<Vec<u8>>,
    tuning: PulseAudioTuning,
    mut shutdown: watch::Receiver<bool>,
) {
    debug!("FastFrame audio out: pre-spawning pacat stream");
    let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
    let task = tokio::spawn(run_pacat_sink_with_tuning(
        Arc::clone(&queue),
        tuning,
        shutdown.clone(),
    ));
    let telemetry = tokio::spawn(run_audio_telemetry(
        Some(Arc::clone(&queue)),
        None,
        shutdown.clone(),
    ));
    let mut aligner = FrameAligner::default();
    loop {
        let chunk = tokio::select! {
            c = rx.recv() => c,
            _ = shutdown.wait_for(|v| *v) => None,
        };
        let Some(chunk) = chunk else { break };
        let Some(aligned) = aligner.push_owned(chunk) else {
            continue;
        };
        queue.push(aligned);
    }
    queue.close();
    task.abort();
    telemetry.abort();
}

/// Drains 20 ms / 3840-byte chunks from the dedicated FastFrame mic ring into
/// `audio_in_tx` (dropping when no guest is attached and the channel is full).
async fn run_fastframe_mic_feeder(
    ring: Arc<MicRingBuffer>,
    tx: mpsc::Sender<Vec<u8>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(FASTFRAME_MIC_TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.wait_for(|v| *v) => return,
        }
        for _ in 0..FASTFRAME_MIC_MAX_CHUNKS_PER_TICK {
            if ring.len() < FASTFRAME_MIC_CHUNK_BYTES {
                break;
            }
            let chunk = ring.drain_up_to(FASTFRAME_MIC_CHUNK_BYTES);
            if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(chunk) {
                return;
            }
        }
    }
}

/// Wayland clipboard -> {FastFrame guest (non-blocking), QEMU D-Bus}.
async fn tee_clipboard(
    mut from_wl: mpsc::Receiver<ClipboardEvent>,
    to_fastframe: mpsc::Sender<ClipboardEvent>,
    to_dbus: mpsc::Sender<ClipboardEvent>,
) {
    while let Some(ev) = from_wl.recv().await {
        let _ = to_fastframe.try_send(ev.clone());
        if to_dbus.send(ev).await.is_err() {
            break;
        }
    }
}

/// Wayland clipboard -> FastFrame guest only (`QEMU_DBUS_CLIPBOARD` off).
async fn tee_clipboard_ff_only(
    mut from_wl: mpsc::Receiver<ClipboardEvent>,
    to_fastframe: mpsc::Sender<ClipboardEvent>,
) {
    while let Some(ev) = from_wl.recv().await {
        if let Err(mpsc::error::TrySendError::Closed(_)) = to_fastframe.try_send(ev) {
            break;
        }
    }
}

async fn run_rdp_backend(
    cfg: Config,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    usb_input: Option<Arc<UsbRedirInput>>,
) -> Result<(), String> {
    let mut aux_handles = Vec::new();
    let transfer_manager = Arc::new(TransferManager::new(
        JailedFiles::new(
            std::path::PathBuf::from(&cfg.file_transfer_dir),
            cfg.file_transfers,
        ),
        TransferConfig::from_config(&cfg),
    ));
    let mut ui_hub: Option<Arc<FrameSnapshotHub>> = None;
    let mut ui_input_tx: Option<mpsc::Sender<InputEvent>> = None;

    if cfg.automation_enabled() && cfg.rdp_display_server == RdpDisplayServer::X11 {
        let refresh_notify = Arc::new(Notify::new());
        let hub = Arc::new(FrameSnapshotHub::with_on_demand_refresh(Arc::clone(
            &refresh_notify,
        )));
        let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
        ui_hub = Some(Arc::clone(&hub));
        ui_input_tx = Some(input_tx.clone());
        let display_num = cfg.display_num.clone();
        let bridge_hub = Arc::clone(&hub);
        let bridge_usb = usb_input.clone();
        let bridge_sd = shutdown_rx.clone();
        aux_handles.push(tokio::spawn(async move {
            run_x11_automation_bridge(
                display_num,
                bridge_hub,
                refresh_notify,
                input_rx,
                bridge_usb,
                bridge_sd,
            )
            .await;
        }));
        let server_cfg = AutomationServerConfig::from_config(&cfg);
        let server_transfers = Some(Arc::clone(&transfer_manager));
        let server_sd = shutdown_rx.clone();
        aux_handles.push(tokio::spawn(async move {
            if let Err(err) = selkies_qemu::automation::run_server_full(
                server_cfg,
                hub,
                input_tx,
                usb_input,
                None,
                server_transfers,
                None,
                server_sd,
            )
            .await
            {
                error!(err = %err, "automation server stopped");
            }
        }));
    }

    if let Some(h) = spawn_rdp_ui_proxy_if_enabled(
        &cfg,
        Arc::clone(&transfer_manager),
        ui_hub,
        ui_input_tx,
        shutdown_rx.clone(),
    ) {
        aux_handles.push(h);
    }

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
    for h in aux_handles {
        h.abort();
    }
    outcome
}

/// Attaches directly to an existing X11/Xvfb display (`/tmp/.X11-unix/X<display>`)
/// with zero QEMU and zero FreeRDP, serving the full `/api/v1/*` automation plane
/// and built-in (or external Selkies) browser console.
async fn run_x11_backend(
    cfg: Config,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
    usb_input: Option<Arc<UsbRedirInput>>,
) -> Result<(), String> {
    let mut handles = Vec::new();
    let refresh_notify = Arc::new(Notify::new());
    let hub = Arc::new(FrameSnapshotHub::with_on_demand_refresh(Arc::clone(
        &refresh_notify,
    )));
    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);

    let (clip_tx, clip_rx) = mpsc::channel::<ClipboardEvent>(16);
    hub.set_clipboard_tx(Some(clip_tx));
    {
        let clip_display = cfg.display_num.clone();
        let clip_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            run_x11_clipboard_sink(clip_display, clip_rx, clip_sd).await;
        }));
    }

    let transfer_manager = Arc::new(TransferManager::new(
        JailedFiles::new(
            std::path::PathBuf::from(&cfg.file_transfer_dir),
            cfg.file_transfers,
        ),
        TransferConfig::from_config(&cfg),
    ));

    {
        let display_num = cfg.display_num.clone();
        let bridge_hub = Arc::clone(&hub);
        let bridge_usb = usb_input.clone();
        let bridge_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            run_x11_automation_bridge(
                display_num,
                bridge_hub,
                refresh_notify,
                input_rx,
                bridge_usb,
                bridge_sd,
            )
            .await;
        }));
    }

    if cfg.automation_enabled() {
        let server_cfg = AutomationServerConfig::from_config(&cfg);
        let server_hub = Arc::clone(&hub);
        let server_input = input_tx.clone();
        let server_transfers = Some(Arc::clone(&transfer_manager));
        let server_sd = shutdown_rx.clone();
        handles.push(tokio::spawn(async move {
            if let Err(err) = selkies_qemu::automation::run_server_full(
                server_cfg,
                server_hub,
                server_input,
                usb_input,
                None,
                server_transfers,
                None,
                server_sd,
            )
            .await
            {
                error!(err = %err, "automation server stopped");
            }
        }));
    }

    let use_builtin = selkies_qemu::mobile_console::should_use_builtin_console(&cfg);
    let outcome: Result<(), String> = if use_builtin {
        let console_cfg = selkies_qemu::mobile_console::MobileConsoleConfig::from_config(&cfg);
        let console_hub = Arc::clone(&hub);
        let console_input = input_tx.clone();
        let console_transfers = Some(Arc::clone(&transfer_manager));
        let console_subs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let console_sd = shutdown_rx.clone();
        let console_task = tokio::spawn(async move {
            selkies_qemu::mobile_console::run_mobile_console_with_serial(
                console_cfg,
                console_hub,
                console_input,
                None,
                console_transfers,
                None,
                selkies_qemu::mobile_console::MobileMediaHandles::default(),
                console_subs,
                console_sd,
            )
            .await
        });
        let mut sd_wait = shutdown_rx.clone();
        tokio::select! {
            res = console_task => match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("built-in console panicked: {e}")),
            },
            _ = sd_wait.changed() => Ok(()),
        }
    } else {
        if let Some(h) = spawn_rdp_ui_proxy_if_enabled(
            &cfg,
            Arc::clone(&transfer_manager),
            Some(Arc::clone(&hub)),
            Some(input_tx),
            shutdown_rx.clone(),
        ) {
            handles.push(h);
        }
        let cfg_selkies = cfg.clone();
        let sd_selkies = shutdown_rx.clone();
        let selkies_task =
            tokio::spawn(async move { run_selkies_stack(&cfg_selkies, sd_selkies).await });
        let mut sd_wait = shutdown_rx.clone();
        tokio::select! {
            res = selkies_task => match res {
                Ok(inner) => inner,
                Err(e) => Err(format!("selkies supervisor panicked: {e}")),
            },
            _ = sd_wait.changed() => Ok(()),
        }
    };

    let _ = shutdown_tx.send(true);
    for h in handles {
        h.abort();
    }
    outcome
}

fn spawn_rdp_ui_proxy_if_enabled(
    cfg: &Config,
    transfer_manager: Arc<TransferManager>,
    ui_hub: Option<Arc<FrameSnapshotHub>>,
    ui_input_tx: Option<mpsc::Sender<InputEvent>>,
    shutdown: watch::Receiver<bool>,
) -> Option<tokio::task::JoinHandle<()>> {
    if !cfg.enable_ui_tools {
        return None;
    }
    let proxy_cfg = selkies_qemu::ui_proxy::UiProxyConfig::from_config(cfg);
    Some(tokio::spawn(async move {
        if let Err(err) = selkies_qemu::ui_proxy::run_ui_proxy_full(
            proxy_cfg,
            None,
            transfer_manager,
            None,
            ui_hub,
            ui_input_tx,
            shutdown,
        )
        .await
        {
            error!(err = %err, "UI tools proxy stopped");
        }
    }))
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

    #[tokio::test]
    async fn rdp_backend_spawns_ui_proxy_when_enabled_and_skips_when_disabled() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let probe = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let tmp_dir = std::env::temp_dir().join("selkies-main-rdp-ui-proxy-test");
        let _ = std::fs::create_dir_all(&tmp_dir);

        let load_rdp = |enable_ui: &str| {
            let map: HashMap<String, String> = [
                ("BACKEND", "rdp"),
                ("RDP_HOST", "127.0.0.1"),
                ("SELKIES_BIND_HOST", "127.0.0.1"),
                ("SELKIES_PORT", &port.to_string()),
                ("ENABLE_UI_TOOLS", enable_ui),
                ("FILE_TRANSFER_DIR", tmp_dir.to_str().unwrap()),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            Config::load_with_reader(|k| map.get(k).cloned(), |_| Ok(Vec::new())).unwrap()
        };

        let (sd_tx, sd_rx) = watch::channel(false);

        // Disabled -> returns None (selkies binds directly on SELKIES_PORT).
        let disabled_cfg = load_rdp("false");
        let disabled_tm = Arc::new(TransferManager::new(
            JailedFiles::new(tmp_dir.clone(), disabled_cfg.file_transfers),
            TransferConfig::from_config(&disabled_cfg),
        ));
        assert!(
            spawn_rdp_ui_proxy_if_enabled(&disabled_cfg, disabled_tm, None, None, sd_rx.clone())
                .is_none()
        );

        // Enabled -> spawns ui_proxy listening on SELKIES_PORT and answering /sq/meta cleanly.
        let enabled_cfg = load_rdp("true");
        let enabled_tm = Arc::new(TransferManager::new(
            JailedFiles::new(tmp_dir.clone(), enabled_cfg.file_transfers),
            TransferConfig::from_config(&enabled_cfg),
        ));
        let handle =
            spawn_rdp_ui_proxy_if_enabled(&enabled_cfg, enabled_tm, None, None, sd_rx.clone())
                .expect("expected ui_proxy handle for Backend::Rdp");
        tokio::time::sleep(Duration::from_millis(40)).await;

        let mut conn = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("ui_proxy must listen on SELKIES_PORT for Backend::Rdp");
        conn.write_all(b"GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 200"));
        assert!(resp_str.contains("\"serial_enabled\":false"));
        assert!(resp_str.contains("\"checkpoints_enabled\":false"));
        assert!(resp_str.contains("\"files_enabled\":true"));

        let _ = sd_tx.send(true);
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cli_parses_backend_x11_and_display_override() {
        let cli = parse_cli(["--backend", "x11", "--display", ":5"]).expect("valid x11 cli flags");
        assert_eq!(
            cli.overrides.get("BACKEND").map(String::as_str),
            Some("x11")
        );
        assert_eq!(
            cli.overrides.get("DISPLAY_NUM").map(String::as_str),
            Some(":5")
        );
    }
}
