//! Pure-Rust Wayland client connecting directly to `selkies 2.3.0 --wayland`'s
//! embedded Smithay compositor (zero `Xvfb`, zero X11, zero `libwayland-dev`).
//!
//! Bridges `DisplayEvent` (QEMU `ScanoutMap` zero-copy `memfd`, inline fallback,
//! DMA-BUF, hardware cursor) to `wl_surface` / `xdg_toplevel`, relays
//! `wl_seat` keyboard (raw Linux evdev keycodes, no X11 `+8` offset), pointer,
//! scroll, multi-touch (`wl_touch`), and resize events back as `InputEvent`,
//! and optionally bridges UTF-8 text and PNG clipboard via `ext_data_control_manager_v1`.

pub mod seat;
pub mod surface;

use std::io::ErrorKind;
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::time::{Duration, Instant};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::{Notify, mpsc, watch};
use tracing::{debug, info, warn};
use wayland_client::Connection;
use wayland_client::backend::WaylandError;

use crate::automation::FrameSnapshotHub;
use crate::config::Config;
use crate::selkies::{sleep_or_shutdown, wayland_socket_path};
use crate::types::{ClipboardEndpoints, ClipboardEvent, DisplayEvent, DisplayMailbox, InputEvent};
use crate::wayland::surface::{WaylandOptions, WaylandState};

/// Connects to Selkies' embedded Smithay Wayland socket and runs the
/// bidirectional display, input, and optional clipboard loop until `shutdown`
/// triggers or `display_rx` closes. Automatically reconnects if the compositor
/// restarts.
#[allow(clippy::too_many_arguments)]
pub async fn run_wayland_client(
    cfg: &Config,
    mut display_rx: mpsc::Receiver<DisplayEvent>,
    display_mailbox: Arc<DisplayMailbox>,
    input_tx: mpsc::Sender<InputEvent>,
    mut clipboard: Option<ClipboardEndpoints>,
    dmabuf_available: Arc<AtomicBool>,
    fastframe_active_mask: Arc<AtomicU32>,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    automation_refresh: Option<Arc<Notify>>,
    wl_ready: watch::Sender<bool>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let sock_path = wayland_socket_path(cfg);
    let options = WaylandOptions {
        hw_cursor: cfg.hw_cursor,
        enable_resize: cfg.qemu_dbus_resize,
        enable_second_screen: cfg.enable_second_screen,
        enable_dmabuf: cfg.dbus_dmabuf,
        dmabuf_available,
        fastframe_active_mask,
        automation_hub: automation_hub.clone(),
    };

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
            &display_mailbox,
            &input_tx,
            &mut clipboard,
            options.clone(),
            automation_hub.as_deref(),
            automation_refresh.as_deref(),
            &wl_ready,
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

async fn poll_clipboard_read(
    reading: &mut Option<(u32, tokio::task::JoinHandle<Option<ClipboardEvent>>)>,
) -> (u32, Option<ClipboardEvent>) {
    match reading {
        Some((sel, handle)) => {
            let selection = *sel;
            let res = handle.await.ok().flatten();
            (selection, res)
        }
        None => std::future::pending().await,
    }
}

fn is_blocking_dmabuf_update(ev: &DisplayEvent) -> bool {
    matches!(ev, DisplayEvent::UpdateDmabuf { ack: Some(_), .. })
}

/// Drains queued control barriers from `display_rx` into `batch`, stopping
/// immediately once an acknowledged `UpdateDmabuf` is queued so `conn.flush()`
/// and `notify_frames_flushed()` release QEMU's `gl_block` with minimal hold
/// time without weakening explicit sync.
fn drain_display_rx_batch(
    first: Option<DisplayEvent>,
    display_rx: &mut mpsc::Receiver<DisplayEvent>,
    display_mailbox: &DisplayMailbox,
    batch: &mut Vec<DisplayEvent>,
) {
    if let Some(ev) = first {
        let stop = is_blocking_dmabuf_update(&ev);
        push_display_event_coalesced(batch, ev);
        display_mailbox.note_barrier_applied();
        if stop {
            return;
        }
    }
    let mut batched = 0usize;
    while batched < 32 {
        match display_rx.try_recv() {
            Ok(more) => {
                let stop = is_blocking_dmabuf_update(&more);
                push_display_event_coalesced(batch, more);
                display_mailbox.note_barrier_applied();
                batched += 1;
                if stop {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}

fn push_display_event_coalesced(batch: &mut Vec<DisplayEvent>, mut ev: DisplayEvent) {
    let supersedes = match (batch.last(), &ev) {
        (
            Some(DisplayEvent::ScanoutMap {
                console_idx: previous,
                ..
            }),
            DisplayEvent::ScanoutMap { console_idx, .. },
        ) => previous == console_idx,
        _ => false,
    };
    if supersedes {
        if let DisplayEvent::ScanoutMap { damage, .. } = &mut ev {
            *damage = None;
        }
        *batch.last_mut().expect("non-empty display batch") = ev;
    } else {
        batch.push(ev);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DamageBatchKind {
    Map,
    Inline,
    Dmabuf,
}

fn damage_batch_key(ev: &DisplayEvent) -> Option<(u32, DamageBatchKind)> {
    match ev {
        DisplayEvent::UpdateMap { console_idx, .. } => Some((*console_idx, DamageBatchKind::Map)),
        DisplayEvent::UpdateInline { console_idx, .. } => {
            Some((*console_idx, DamageBatchKind::Inline))
        }
        DisplayEvent::UpdateDmabuf { console_idx, .. } => {
            Some((*console_idx, DamageBatchKind::Dmabuf))
        }
        _ => None,
    }
}

enum DisplayBatchStep {
    FlushDamage,
    Event(DisplayEvent),
}

fn walk_display_batch(batch: &mut Vec<DisplayEvent>, mut step: impl FnMut(DisplayBatchStep)) {
    let mut active_damage = None;
    for ev in batch.drain(..) {
        let next_damage = damage_batch_key(&ev);
        if next_damage != active_damage {
            if active_damage.is_some() {
                step(DisplayBatchStep::FlushDamage);
            }
            active_damage = next_damage;
        }
        step(DisplayBatchStep::Event(ev));
    }
    if active_damage.is_some() {
        step(DisplayBatchStep::FlushDamage);
    }
}

async fn wait_for_timer(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

async fn wait_for_automation_notify(notify: Option<&Notify>) {
    match notify {
        Some(notify) => notify.notified().await,
        None => std::future::pending().await,
    }
}

/// Flushes outbound Wayland requests without treating transient socket-buffer
/// backpressure (`WouldBlock`) during a compositor stall as a fatal error.
/// Returns `Ok(true)` when flushed, `Ok(false)` when deferred (`WouldBlock`).
fn flush_nonblocking(conn: &Connection, ctx: &str) -> Result<bool, String> {
    match conn.flush() {
        Ok(()) => Ok(true),
        Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(false),
        Err(e) => Err(format!("{ctx}: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session(
    cfg: &Config,
    conn: Connection,
    display_rx: &mut mpsc::Receiver<DisplayEvent>,
    display_mailbox: &DisplayMailbox,
    input_tx: &mpsc::Sender<InputEvent>,
    clipboard: &mut Option<ClipboardEndpoints>,
    options: WaylandOptions,
    automation_hub: Option<&FrameSnapshotHub>,
    automation_refresh: Option<&Notify>,
    wl_ready: &watch::Sender<bool>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<SessionExit, String> {
    let mut event_queue = conn.new_event_queue::<WaylandState>();
    let qh = event_queue.handle();

    let clip_tx = clipboard.as_ref().map(|ep| ep.to_guest.clone());
    let clipboard_sync_gate = clipboard.as_ref().and_then(|ep| ep.sync_gate.clone());
    let mut state = WaylandState::new(
        cfg.display_width,
        cfg.display_height,
        input_tx.clone(),
        clip_tx,
        options,
    );
    state.set_clipboard_sync_gate(clipboard_sync_gate.clone());

    let display = conn.display();
    let _registry = display.get_registry(&qh, ());

    // Roundtrip 1: discover and bind advertised Wayland globals.
    event_queue
        .roundtrip(&mut state)
        .map_err(|e| format!("wayland initial registry roundtrip: {e}"))?;
    let _ = wl_ready.send(true);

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
        image_copy_capture = state.has_image_copy_capture(),
        viewporter = state.has_viewporter(),
        fractional_scale = state.has_fractional_scale(),
        data_control = state.has_data_control(),
        relative_pointer = state.has_relative_pointer(),
        second_screen = cfg.enable_second_screen,
        hw_cursor = %cfg.hw_cursor,
        "wayland smithay connected"
    );

    let dup_fd = conn
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| format!("dup wayland connection fd: {e}"))?;
    // SAFETY: `dup_fd` is an exclusively owned `OwnedFd` that remains open and
    // valid for the entire lifetime of `async_fd`.
    let async_fd =
        unsafe { AsyncFd::register_with_interest(dup_fd, Interest::READABLE | Interest::WRITABLE) }
            .map_err(|e| format!("register wayland AsyncFd: {e}"))?;
    let mut display_batch = Vec::with_capacity(33);
    let mut automation_poll_deadline: Option<Instant> = None;
    let mut needs_flush = false;
    let mut readable_streak: u8 = 0;

    loop {
        if *shutdown.borrow() {
            let _ = input_tx.try_send(InputEvent::ReleaseAll);
            return Ok(SessionExit::Shutdown);
        }

        let dispatched = event_queue
            .dispatch_pending(&mut state)
            .map_err(|e| format!("wayland dispatch_pending: {e}"))?;

        if state.closed {
            return Err("xdg_toplevel closed by compositor".to_string());
        }

        state.sync_fastframe_cursor();
        let now_tick = Instant::now();
        state.flush_due_clipboard_releases(now_tick);
        if dispatched > 0 || needs_flush {
            if flush_nonblocking(&conn, "wayland flush")? {
                state.notify_frames_flushed();
                needs_flush = false;
            } else {
                needs_flush = true;
            }
        }
        state.flush_input();

        // Bound consecutive socket reads during pointer storms so incoming
        // 120 Hz video frames are never starved behind `biased;` input priority.
        if !needs_flush && readable_streak >= 4 {
            readable_streak = 0;
            display_batch.clear();
            drain_display_rx_batch(None, display_rx, display_mailbox, &mut display_batch);
            display_mailbox.take_ready(&mut display_batch);
            if !display_batch.is_empty() {
                walk_display_batch(&mut display_batch, |step| match step {
                    DisplayBatchStep::FlushDamage => state.flush_deferred_commits(),
                    DisplayBatchStep::Event(ev) => {
                        state.handle_display_event_batched(ev, &qh);
                    }
                });
                state.sync_fastframe_cursor();
                if flush_nonblocking(&conn, "wayland flush after interleaved display batch")? {
                    state.notify_frames_flushed();
                } else {
                    needs_flush = true;
                }
            }
        }

        let Some(read_guard) = conn.prepare_read() else {
            continue;
        };
        let timer_deadline = state.next_timer_deadline();
        if automation_refresh.is_some()
            && automation_hub.is_some_and(|h| {
                h.active_waiters() > 0 && h.is_on_demand_active() && h.has_pending_damage()
            })
        {
            automation_poll_deadline
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
        } else {
            automation_poll_deadline = None;
        }

        tokio::select! {
            biased;
            res = shutdown.changed() => {
                drop(read_guard);
                if res.is_err() || *shutdown.borrow() {
                    let _ = input_tx.try_send(InputEvent::ReleaseAll);
                    return Ok(SessionExit::Shutdown);
                }
            }
            // Staged input (channel was full during a mouse burst): forward it
            // promptly as the D-Bus input task frees channel capacity.
            permit = input_tx.reserve(), if !state.input_outbox.is_empty() => {
                drop(read_guard);
                if let Ok(permit) = permit {
                    let tx = state.input_tx.clone();
                    state.input_outbox.flush_with_permit(permit, &tx);
                }
            }
            // Prioritize incoming Wayland socket events (`wl_pointer`, `wl_keyboard`,
            // `wl_buffer.release`) first; `readable_streak >= 4` interleaves pending
            // display batches above so pointer storms cannot starve 120 Hz video.
            readable = async_fd.readable() => {
                let mut ready_guard = readable
                    .map_err(|e| format!("wayland AsyncFd readable: {e}"))?;
                match read_guard.read() {
                    Ok(_) => {
                        readable_streak = readable_streak.saturating_add(1);
                    }
                    Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                        ready_guard.clear_ready();
                        readable_streak = 0;
                    }
                    Err(e) => {
                        return Err(format!("wayland socket read: {e}"));
                    }
                }
            }
            writable = async_fd.writable(), if needs_flush => {
                drop(read_guard);
                readable_streak = 0;
                writable
                    .map_err(|e| format!("wayland AsyncFd writable: {e}"))?
                    .clear_ready();
            }
            maybe_ev = display_rx.recv(), if !needs_flush => {
                drop(read_guard);
                readable_streak = 0;
                match maybe_ev {
                    Some(ev) => {
                        display_batch.clear();
                        drain_display_rx_batch(Some(ev), display_rx, display_mailbox, &mut display_batch);
                        display_mailbox.take_ready(&mut display_batch);
                        walk_display_batch(&mut display_batch, |step| match step {
                            DisplayBatchStep::FlushDamage => state.flush_deferred_commits(),
                            DisplayBatchStep::Event(ev) => {
                                state.handle_display_event_batched(ev, &qh);
                            }
                        });
                        state.sync_fastframe_cursor();
                        if flush_nonblocking(&conn, "wayland flush after display event")? {
                            state.notify_frames_flushed();
                        } else {
                            needs_flush = true;
                        }
                    }
                    None => {
                        return Ok(SessionExit::ChannelClosed);
                    }
                }
            }
            _ = display_mailbox.notified(), if !needs_flush => {
                drop(read_guard);
                readable_streak = 0;
                display_batch.clear();
                // Drain any pending control barriers before mailbox frames so
                // Disable/mode-switch ordering is strictly preserved.
                drain_display_rx_batch(None, display_rx, display_mailbox, &mut display_batch);
                display_mailbox.take_ready(&mut display_batch);
                if !display_batch.is_empty() {
                    walk_display_batch(&mut display_batch, |step| match step {
                        DisplayBatchStep::FlushDamage => state.flush_deferred_commits(),
                        DisplayBatchStep::Event(ev) => {
                            state.handle_display_event_batched(ev, &qh);
                        }
                    });
                    state.sync_fastframe_cursor();
                    if flush_nonblocking(&conn, "wayland flush after mailbox frame")? {
                        state.notify_frames_flushed();
                    } else {
                        needs_flush = true;
                    }
                }
            }
            (selection, clip_ev) = poll_clipboard_read(&mut state.reading_clipboard) => {
                drop(read_guard);
                readable_streak = 0;
                state.finish_clipboard_read(selection, clip_ev);
            }
            _ = wait_for_timer(timer_deadline) => {
                drop(read_guard);
                readable_streak = 0;
                let now = Instant::now();
                state.flush_due_resizes(now);
                state.flush_fixed_mode(now, &qh);
                state.flush_expired_disable(now);
                state.flush_due_clipboard_releases(now);
                state.flush_input();
                needs_flush = true;
            }
            maybe_clip = recv_guest_clipboard(clipboard), if !needs_flush => {
                drop(read_guard);
                readable_streak = 0;
                match maybe_clip {
                    Some(clip_ev) => {
                        state.handle_guest_clipboard_event(clip_ev, &qh);
                        needs_flush = true;
                    }
                    None => {
                        // Guest clipboard sender closed; stop polling it.
                        *clipboard = None;
                    }
                }
            }
            _ = wait_for_automation_notify(automation_refresh) => {
                drop(read_guard);
                readable_streak = 0;
                automation_poll_deadline = None;
                state.request_automation_capture(&qh);
                needs_flush = true;
            }
            _ = wait_for_timer(automation_poll_deadline) => {
                drop(read_guard);
                readable_streak = 0;
                automation_poll_deadline = None;
                state.request_automation_capture(&qh);
                needs_flush = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scanout(
        console_idx: u32,
        offset: u32,
        damage: Option<(i32, i32, i32, i32)>,
    ) -> DisplayEvent {
        DisplayEvent::ScanoutMap {
            console_idx,
            fd: std::fs::File::open("/dev/null").unwrap().into(),
            backing_id: (0, 0),
            offset,
            width: 64,
            height: 32,
            stride: 256,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            damage,
            lease: None,
        }
    }

    #[test]
    fn display_batch_supersedes_consecutive_slot_flips_with_full_damage() {
        let mut batch = Vec::new();
        for frame in 0..500u32 {
            push_display_event_coalesced(
                &mut batch,
                scanout(0, 4096 + (frame & 1) * 8192, Some((1, 2, 3, 4))),
            );
        }
        assert_eq!(batch.len(), 1);
        assert!(matches!(
            &batch[0],
            DisplayEvent::ScanoutMap {
                console_idx: 0,
                offset: 12288,
                damage: None,
                ..
            }
        ));
    }

    #[test]
    fn damage_batches_coalesce_rects_and_flush_before_every_boundary() {
        let map = |console_idx, x| DisplayEvent::UpdateMap {
            console_idx,
            x,
            y: 0,
            width: 8,
            height: 8,
        };
        let inline = |console_idx, x| DisplayEvent::UpdateInline {
            console_idx,
            x,
            y: 0,
            width: 1,
            height: 1,
            stride: 4,
            pixman_format: crate::types::PIXMAN_X8R8G8B8,
            data: vec![0; 4],
        };
        let mut batch = vec![
            map(0, 1),
            map(0, 2),
            inline(0, 3),
            inline(0, 4),
            map(1, 5),
            DisplayEvent::CursorPos {
                x: 0,
                y: 0,
                on: true,
            },
            DisplayEvent::ScanoutInline {
                console_idx: 0,
                width: 64,
                height: 64,
                stride: 256,
                pixman_format: crate::types::PIXMAN_X8R8G8B8,
                data: vec![0; 64 * 64 * 4],
            },
            DisplayEvent::Disable { console_idx: 1 },
            map(0, 6),
        ];
        let mut steps = Vec::new();
        walk_display_batch(&mut batch, |step| {
            steps.push(match step {
                DisplayBatchStep::FlushDamage => "flush".to_string(),
                DisplayBatchStep::Event(DisplayEvent::UpdateMap { console_idx, x, .. }) => {
                    format!("map:{console_idx}:{x}")
                }
                DisplayBatchStep::Event(DisplayEvent::UpdateInline { console_idx, x, .. }) => {
                    format!("inline:{console_idx}:{x}")
                }
                DisplayBatchStep::Event(DisplayEvent::CursorPos { .. }) => "cursor".to_string(),
                DisplayBatchStep::Event(DisplayEvent::ScanoutInline { .. }) => {
                    "scanout".to_string()
                }
                DisplayBatchStep::Event(DisplayEvent::Disable { .. }) => "disable".to_string(),
                DisplayBatchStep::Event(_) => unreachable!(),
            });
        });
        assert_eq!(
            steps,
            [
                "map:0:1",
                "map:0:2",
                "flush",
                "inline:0:3",
                "inline:0:4",
                "flush",
                "map:1:5",
                "flush",
                "cursor",
                "scanout",
                "disable",
                "map:0:6",
                "flush",
            ]
        );
        assert_eq!(steps.iter().filter(|step| *step == "flush").count(), 4);
    }

    #[test]
    fn display_batch_preserves_console_and_update_boundaries() {
        let mut batch = Vec::new();
        push_display_event_coalesced(&mut batch, scanout(0, 4096, None));
        push_display_event_coalesced(&mut batch, scanout(1, 4096, None));
        push_display_event_coalesced(&mut batch, scanout(0, 12288, None));
        batch.push(DisplayEvent::UpdateMap {
            console_idx: 0,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        });
        push_display_event_coalesced(&mut batch, scanout(0, 4096, None));
        push_display_event_coalesced(&mut batch, scanout(0, 12288, Some((0, 0, 1, 1))));
        assert_eq!(batch.len(), 5);
        assert!(matches!(
            &batch[4],
            DisplayEvent::ScanoutMap {
                offset: 12288,
                damage: None,
                ..
            }
        ));
    }

    #[test]
    fn drain_display_rx_batch_stops_immediately_on_acked_dmabuf_update() {
        let (tx, mut rx) = mpsc::channel(16);
        let mailbox = DisplayMailbox::new();

        let (ack_tx1, _ack_rx1) = tokio::sync::oneshot::channel();
        let dmabuf_acked = DisplayEvent::UpdateDmabuf {
            console_idx: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            ack: Some(ack_tx1),
        };
        let cursor1 = DisplayEvent::CursorPos {
            x: 10,
            y: 20,
            on: true,
        };
        let cursor2 = DisplayEvent::CursorPos {
            x: 30,
            y: 40,
            on: true,
        };

        // Case 1: `first` itself is an acked UpdateDmabuf -> stops before touching `rx`.
        tx.try_send(cursor1).unwrap();
        let mut batch = Vec::new();
        drain_display_rx_batch(Some(dmabuf_acked), &mut rx, &mailbox, &mut batch);
        assert_eq!(batch.len(), 1);
        assert!(is_blocking_dmabuf_update(&batch[0]));
        assert!(matches!(
            rx.try_recv(),
            Ok(DisplayEvent::CursorPos { x: 10, y: 20, .. })
        ));

        // Case 2: queued acked UpdateDmabuf stops further try_recv draining.
        let (ack_tx2, _ack_rx2) = tokio::sync::oneshot::channel();
        tx.try_send(DisplayEvent::UpdateDmabuf {
            console_idx: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            ack: Some(ack_tx2),
        })
        .unwrap();
        tx.try_send(cursor2).unwrap();
        batch.clear();
        drain_display_rx_batch(
            Some(DisplayEvent::CursorPos {
                x: 1,
                y: 2,
                on: true,
            }),
            &mut rx,
            &mailbox,
            &mut batch,
        );
        assert_eq!(batch.len(), 2);
        assert!(matches!(
            batch[0],
            DisplayEvent::CursorPos { x: 1, y: 2, .. }
        ));
        assert!(is_blocking_dmabuf_update(&batch[1]));
        // Trailing event remains queued for the next loop iteration.
        assert!(matches!(
            rx.try_recv(),
            Ok(DisplayEvent::CursorPos { x: 30, y: 40, .. })
        ));
    }
}
