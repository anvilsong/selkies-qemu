//! Pure-Rust Wayland client connecting directly to `selkies 2.3.0 --wayland`'s
//! embedded Smithay compositor (zero `Xvfb`, zero X11, zero `libwayland-dev`).
//!
//! Bridges `DisplayEvent` (QEMU `ScanoutMap` zero-copy `memfd`, inline fallback,
//! DMA-BUF, hardware cursor) to `wl_surface` / `xdg_toplevel`, and relays
//! `wl_seat` keyboard (raw Linux evdev keycodes, no X11 `+8` offset), pointer,
//! scroll, and resize events back as `InputEvent`.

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
use crate::types::{DisplayEvent, InputEvent};
use crate::wayland::surface::WaylandState;

/// Connects to Selkies' embedded Smithay Wayland socket and runs the
/// bidirectional display/input loop until `shutdown` triggers or `display_rx`
/// closes. Automatically reconnects if the compositor restarts.
pub async fn run_wayland_client(
    cfg: &Config,
    mut display_rx: mpsc::Receiver<DisplayEvent>,
    input_tx: mpsc::Sender<InputEvent>,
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

        match run_session(cfg, conn, &mut display_rx, &input_tx, &mut shutdown).await {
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

async fn run_session(
    cfg: &Config,
    conn: Connection,
    display_rx: &mut mpsc::Receiver<DisplayEvent>,
    input_tx: &mpsc::Sender<InputEvent>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<SessionExit, String> {
    let mut event_queue = conn.new_event_queue::<WaylandState>();
    let qh = event_queue.handle();

    let mut state = WaylandState::new(
        cfg.display_width,
        cfg.display_height,
        cfg.enable_hw_cursor,
        input_tx.clone(),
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

    // If seat was bound on roundtrip 1 and capabilities arrived on roundtrip 2,
    // flush any newly created pointer/keyboard objects cleanly.
    conn.flush()
        .map_err(|e| format!("wayland flush after init: {e}"))?;

    info!(
        target: "wayland",
        socket = %cfg.wayland_socket,
        width = state.surface_width,
        height = state.surface_height,
        configured = state.configured,
        dmabuf = state.has_dmabuf(),
        fractional_scale = state.has_fractional_scale(),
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
            maybe_ev = display_rx.recv() => {
                drop(read_guard);
                match maybe_ev {
                    Some(ev) => {
                        state.handle_display_event(ev, &qh);
                        // Drain queued display updates in one flush batch.
                        let mut batched = 0usize;
                        while batched < 32 {
                            match display_rx.try_recv() {
                                Ok(more) => {
                                    state.handle_display_event(more, &qh);
                                    batched += 1;
                                }
                                Err(_) => break,
                            }
                        }
                        conn.flush().map_err(|e| format!("wayland flush after display event: {e}"))?;
                    }
                    None => {
                        return Ok(SessionExit::ChannelClosed);
                    }
                }
            }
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
        }
    }
}
