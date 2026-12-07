//! Pure-Rust Wayland client connecting directly to `selkies 2.3.0 --wayland`'s
//! embedded Smithay compositor (zero `Xvfb`, zero X11, zero `libwayland-dev`).
//!
//! Bridges `DisplayEvent` (QEMU `ScanoutMap` zero-copy `memfd`, inline fallback,
//! DMA-BUF, hardware cursor) to `wl_surface` / `xdg_toplevel`, relays
//! `wl_seat` keyboard (raw Linux evdev keycodes, no X11 `+8` offset), pointer,
//! scroll, multi-touch (`wl_touch`), and resize events back as `InputEvent`,
//! and optionally bridges UTF-8 text clipboard via `ext_data_control_manager_v1`.

pub mod seat;
pub mod surface;

use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use wayland_client::Connection;
use wayland_client::backend::WaylandError;

use crate::config::Config;
use crate::selkies::{sleep_or_shutdown, wayland_socket_path};
use crate::types::{ClipboardEndpoints, ClipboardEvent, DisplayEvent, InputEvent};
use crate::wayland::surface::WaylandState;

/// Connects to Selkies' embedded Smithay Wayland socket and runs the
/// bidirectional display, input, and optional clipboard loop until `shutdown`
/// triggers or `display_rx` closes. Automatically reconnects if the compositor
/// restarts.
pub async fn run_wayland_client(
    cfg: &Config,
    mut display_rx: mpsc::Receiver<DisplayEvent>,
    input_tx: mpsc::Sender<InputEvent>,
    mut clipboard: Option<ClipboardEndpoints>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let sock_path = wayland_socket_path(cfg);

    while !*shutdown.borrow() {
        let stream = match wait_and_connect(&sock_path, &mut shutdown).await {
            Ok(Some(s)) => s,
            Ok(None) => return Ok(()),
            Err(e) => {
                warn!(
                    target: "wayland",
                    socket = %sock_path.display(),
                    err = %e,
                    "wayland socket connect failed — retrying in 1s"
                );
                if !sleep_or_shutdown(Duration::from_secs(1), &mut shutdown).await {
                    return Ok(());
                }
                continue;
            }
        };

        let conn = Connection::from_socket(stream)
            .map_err(|e| format!("wayland Connection::from_socket: {e}"))?;

        match run_session(
            cfg,
            conn,
            &mut display_rx,
            &input_tx,
            &mut clipboard,
            &mut shutdown,
        )
        .await
        {
            Ok(SessionExit::Shutdown) => return Ok(()),
            Ok(SessionExit::ChannelClosed) => {
                let _ = input_tx.try_send(InputEvent::ReleaseAll);
                return Ok(());
            }
            Err(e) => {
                let _ = input_tx.try_send(InputEvent::ReleaseAll);
                if *shutdown.borrow() {
                    return Ok(());
                }
                warn!(
                    target: "wayland",
                    socket = %sock_path.display(),
                    err = %e,
                    "wayland session disconnected — reconnecting in 1s"
                );
                if !sleep_or_shutdown(Duration::from_secs(1), &mut shutdown).await {
                    return Ok(());
                }
            }
        }
    }

    Ok(())
}

enum SessionExit {
    Shutdown,
    ChannelClosed,
}

async fn wait_and_connect(
    sock_path: &Path,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Option<UnixStream>, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if *shutdown.borrow() {
            return Ok(None);
        }
        if sock_path.exists() {
            match UnixStream::connect(sock_path) {
                Ok(stream) => return Ok(Some(stream)),
                Err(e) if Instant::now() < deadline => {
                    debug!(
                        target: "wayland",
                        socket = %sock_path.display(),
                        err = %e,
                        "waiting for wayland socket to accept connections"
                    );
                }
                Err(e) => {
                    return Err(format!("connect {}: {e}", sock_path.display()));
                }
            }
        } else if Instant::now() >= deadline {
            return Err(format!(
                "wayland socket {} did not appear within 15s",
                sock_path.display()
            ));
        }

        if !sleep_or_shutdown(Duration::from_millis(100), shutdown).await {
            return Ok(None);
        }
    }
}

async fn recv_guest_clipboard(
    clipboard: &mut Option<ClipboardEndpoints>,
) -> Option<ClipboardEvent> {
    match clipboard {
        Some(ep) => ep.from_guest.recv().await,
        None => std::future::pending().await,
    }
}

async fn run_session(
    cfg: &Config,
    conn: Connection,
    display_rx: &mut mpsc::Receiver<DisplayEvent>,
    input_tx: &mpsc::Sender<InputEvent>,
    clipboard: &mut Option<ClipboardEndpoints>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<SessionExit, String> {
    let mut event_queue = conn.new_event_queue::<WaylandState>();
    let qh = event_queue.handle();

    let clip_tx = clipboard.as_ref().map(|ep| ep.to_guest.clone());
    let mut state = WaylandState::new(
        cfg.display_width,
        cfg.display_height,
        cfg.enable_hw_cursor,
        cfg.qemu_dbus_resize,
        cfg.enable_second_screen,
        input_tx.clone(),
        clip_tx,
    );

    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    // Roundtrip 1: discover and bind advertised Wayland globals.
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("wayland initial registry roundtrip: {e}"))?;

    state.init_toplevel(&qh)?;

    // Roundtrip 2: receive initial xdg_surface::configure and wl_seat capabilities.
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("wayland toplevel configure roundtrip: {e}"))?;

    // Ensure relative pointer object is created if both wl_pointer and
    // zwp_relative_pointer_manager_v1 are now bound.
    state.ensure_relative_pointer(&qh);

    // Flush any newly created pointer/keyboard/touch/data-control objects cleanly.
    conn.flush()
        .map_err(|e| format!("wayland flush after init: {e}"))?;

    let (primary_w, primary_h) = state.active_surface_dimensions_for(0);
    info!(
        target: "wayland",
        socket = %cfg.wayland_socket,
        width = primary_w,
        height = primary_h,
        configured = state.is_primary_configured(),
        dmabuf = state.has_dmabuf(),
        fractional_scale = state.has_fractional_scale(),
        data_control = state.has_data_control(),
        relative_pointer = state.has_relative_pointer(),
        second_screen = cfg.enable_second_screen,
        hw_cursor = cfg.enable_hw_cursor,
        "wayland smithay connected"
    );

    let dup_fd = conn
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("dup wayland connection fd: {e}"))?;
    // SAFETY: `dup_fd` is an exclusively owned `OwnedFd` that remains open and
    // valid for the entire lifetime of `async_fd`.
    let async_fd = unsafe { AsyncFd::register_with_interest(dup_fd, Interest::READABLE) }
        .map_err(|e| format!("register wayland AsyncFd: {e}"))?;

    loop {
        if *shutdown.borrow() {
            let _ = input_tx.try_send(InputEvent::ReleaseAll);
            return Ok(SessionExit::Shutdown);
        }

        event_queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("wayland dispatch_pending: {e}"))?;

        if state.closed {
            return Err("xdg_toplevel closed by compositor".to_string());
        }

        conn.flush().map_err(|e| format!("wayland flush: {e}"))?;
        state.flush_input();

        let Some(read_guard) = conn.prepare_read() else {
            continue;
        };

        tokio::select! {
            biased;
            res = shutdown.changed() => {
                drop(read_guard);
                if res.is_err() || *shutdown.borrow() {
                    let _ = input_tx.try_send(InputEvent::ReleaseAll);
                    return Ok(SessionExit::Shutdown);
                }
            }
            // Staged input (channel was full during a mouse burst): forward it as
            // soon as the D-Bus input task frees a slot, ahead of display work.
            permit = input_tx.reserve(), if !state.input_outbox.is_empty() => {
                drop(read_guard);
                if let Ok(permit) = permit {
                    let tx = state.input_tx.clone();
                    state.input_outbox.flush_with_permit(permit, &tx);
                }
            }
            // Prioritize incoming Wayland seat input (mouse/keyboard/touch) over
            // display damage bursts so 60–120 Hz video or window dragging never
            // starves interactive input.
            readable = async_fd.readable() => {
                let mut ready_guard = readable
                    .map_err(|e| format!("wayland AsyncFd readable: {e}"))?;
                match read_guard.read() {
                    Ok(_) => {
                        // Keep edge-triggered readiness armed until WouldBlock drains the socket.
                    }
                    Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                        ready_guard.clear_ready();
                    }
                    Err(e) => {
                        return Err(format!("wayland socket read: {e}"));
                    }
                }
            }
            maybe_ev = display_rx.recv() => {
                drop(read_guard);
                match maybe_ev {
                    Some(ev) => {
                        state.handle_display_event_batched(ev, &qh);
                        // Drain queued display updates in one flush batch, coalescing
                        // consecutive damage rects per console into a single commit.
                        let mut batched = 0usize;
                        while batched < 32 {
                            match display_rx.try_recv() {
                                Ok(more) => {
                                    state.handle_display_event_batched(more, &qh);
                                    batched += 1;
                                }
                                Err(_) => break,
                            }
                        }
                        state.flush_deferred_commits();
                        conn.flush().map_err(|e| format!("wayland flush after display event: {e}"))?;
                    }
                    None => {
                        return Ok(SessionExit::ChannelClosed);
                    }
                }
            }
            maybe_clip = recv_guest_clipboard(clipboard) => {
                drop(read_guard);
                match maybe_clip {
                    Some(clip_ev) => {
                        state.handle_guest_clipboard_event(clip_ev, &qh);
                        conn.flush().map_err(|e| format!("wayland flush after clipboard event: {e}"))?;
                    }
                    None => {
                        // Guest clipboard sender closed; stop polling it.
                        *clipboard = None;
                    }
                }
            }
        }
    }
}
