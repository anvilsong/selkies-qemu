#![forbid(unsafe_code)]

//! Async QEMU Machine Protocol (QMP) client over Unix domain sockets.
//!
//! Implements the exact QMP subset required by the D-Bus display bridge:
//! - Capabilities handshake (`qmp_capabilities`)
//! - `SCM_RIGHTS` FD handover (`getfd` + `add_client` for `@dbus-display`)
//! - Named xHCI USB tablet detection (`/machine/peripheral` only, ignoring
//!   `/machine/peripheral-anon`) and `port=4` hot-add (`ensure_xhci_tablet`)
//! - **Audio-safe synchronous in-flight-1 `screendump /dev/null`** with a
//!   mandatory BQL breathing gap (`>= 8 ms` after return) and activity gate
//!   (`400 ms` idle timeout re-armed on input or dirty-rect updates) so QEMU's
//!   BQL never starves `usb-audio` under multi-VM load.

use std::io::IoSlice;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rustix::net::{
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, Shutdown, sendmsg, shutdown,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, Notify, RwLock, broadcast, oneshot, watch};
use tokio::task::AbortHandle;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::types::ViewerCountFn;

pub const XHCI_TABLET_DEVICE_ID: &str = "sq-tab0";
pub const XHCI_TABLET_BUS: &str = "xhci.0";
pub const XHCI_TABLET_PORT: &str = "4";
pub const MAC_TABLET_DEVICE_ID: &str = "mac-tab0";

/// Default handshake timeout for QMP greeting + `qmp_capabilities`.
pub const QMP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

/// Default per-command QMP read/write timeout so a stalled QEMU monitor never
/// deadlocks `QmpClient::inner` or leaves checkpoint jobs permanently `423 Locked`.
pub const QMP_DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(15);

/// Extended timeout for heavy QMP snapshot operations (`snapshot-save`/`load`/`delete`).
pub const QMP_SNAPSHOT_CMD_TIMEOUT: Duration = Duration::from_secs(60);

/// Minimum BQL breathing gap slept *after* each synchronous `screendump`
/// completes so QEMU's `usb-audio` 10 ms timer always has >75% BQL headroom
/// even when a `1920x1080` PPM dump holds the BQL for 15–20 ms.
pub const DEFAULT_BQL_BREATHING_GAP: Duration = Duration::from_millis(60);

/// Lower bound for `QEMU_REFRESH_BREATHING_GAP_MS` (keeps >= 4 ms of BQL
/// release between back-to-back `screendump` calls even at 240 FPS).
pub const MIN_BQL_BREATHING_GAP: Duration = Duration::from_millis(4);

/// Upper bound for `QEMU_REFRESH_BREATHING_GAP_MS` and for the adaptive gap.
pub const MAX_BQL_BREATHING_GAP: Duration = Duration::from_millis(250);

/// Adaptive post-dump gap multiplier: after a `screendump` that held the BQL
/// for `t`, sleep at least `3 * t`, capping the pump's BQL duty cycle at 25%
/// (the same `>= 75%` `usb-audio` headroom the 60 ms default guarantees for a
/// 20 ms 1080p dump) no matter how low the configured gap is.
pub const BQL_ADAPTIVE_GAP_FACTOR: u32 = 3;

/// Returns the effective post-`screendump` breathing gap:
/// `max(configured, min(dump_elapsed * 3, 250 ms))`.
///
/// Fast dumps (e.g. 2-4 ms on `virtio-vga`/`vmware_vga` at 1080p) run at the
/// low configured gap (enabling 30-120 Hz refresh), while slow dumps under
/// host contention automatically back off to preserve audio headroom.
pub fn adaptive_breathing_gap(configured: Duration, dump_elapsed: Duration) -> Duration {
    let adaptive = dump_elapsed
        .saturating_mul(BQL_ADAPTIVE_GAP_FACTOR)
        .min(MAX_BQL_BREATHING_GAP);
    configured.max(adaptive)
}

/// How long the refresh pump stays active after the most recent input event or
/// dirty-rect update before going idle (0% BQL overhead while idle / audio-only).
pub const DEFAULT_ACTIVITY_WINDOW: Duration = Duration::from_millis(400);

/// Minimum interval between leading-edge boost wakes (dedup).
pub const DEFAULT_BOOST_DEDUP: Duration = Duration::from_millis(3);

/// Inter-frame threshold (ms) below which consecutive `UpdateMap`/`Update`
/// frames prove the guest or QEMU is pushing frames natively faster than stock
/// QEMU's 30 ms `GUI_REFRESH_INTERVAL_DEFAULT` polling timer.
pub const NATIVE_PUSH_INTERVAL_MS: u64 = 25;

/// Consecutive fast native updates required to suppress the QMP `screendump`
/// pump in `QEMU_REFRESH_PUMP=auto` mode.
pub const NATIVE_PUSH_STREAK: u64 = 3;

/// Duration for which `QEMU_REFRESH_PUMP=auto` suppresses `screendump` after
/// detecting active native push frames (re-armed on each fast native frame).
pub const NATIVE_PUSH_SUPPRESS_WINDOW: Duration = Duration::from_secs(2);

/// Maximum single JSON line size read from QMP (`1 MiB`) to prevent OOM.
pub const QMP_MAX_LINE_BYTES: usize = 1024 * 1024;

/// Capacity of the QMP asynchronous event broadcast ring.
pub const QMP_EVENT_CHANNEL_CAPACITY: usize = 128;

/// Asynchronous QMP event emitted by QEMU (e.g. `SHUTDOWN`, `STOP`, `RESUME`).
#[derive(Debug, Clone, PartialEq)]
pub struct QmpEvent {
    pub event: String,
    pub timestamp: Option<Value>,
    pub data: Option<Value>,
}

/// Returns `true` if `event` is one of the VM lifecycle / device events
/// forwarded to `/api/v1/stream` WebSocket clients as `{"type": "vm_event", ...}`.
pub fn is_vm_stream_event(event: &str) -> bool {
    matches!(
        event,
        "SHUTDOWN" | "RESET" | "STOP" | "RESUME" | "BLOCK_IO_ERROR" | "NIC_RX_FILTER_CHANGED"
    )
}

/// Summary returned by QMP `query-status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmStatus {
    pub status: String,
    pub running: bool,
    pub singlestep: bool,
}

/// Aggregated block I/O telemetry returned by QMP `query-blockstats`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockIoStats {
    pub rd_bytes: u64,
    pub wr_bytes: u64,
    pub rd_ops: u64,
    pub wr_ops: u64,
}

/// Target identifier for QMP removable media commands (`eject` / `blockdev-change-medium`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaDeviceTarget {
    /// Legacy block backend name (`"device": "..."`).
    Device(String),
    /// QOM / qdev device ID (`"id": "..."`).
    Id(String),
}

impl MediaDeviceTarget {
    pub fn display_name(&self) -> &str {
        match self {
            Self::Device(s) | Self::Id(s) => s.as_str(),
        }
    }

    fn insert_into(&self, args: &mut Map<String, Value>) {
        match self {
            Self::Device(dev) => {
                args.insert("device".to_string(), Value::String(dev.clone()));
            }
            Self::Id(id) => {
                args.insert("id".to_string(), Value::String(id.clone()));
            }
        }
    }
}

enum QmpReplyError {
    Protocol(String),
    Transport(String),
}

struct PendingReply {
    id: u64,
    allow_untagged: bool,
    tx: oneshot::Sender<Result<Value, QmpReplyError>>,
}

struct QmpInner {
    writer: Option<OwnedWriteHalf>,
    next_id: u64,
}

/// Async QMP client guarding a single-client QEMU QMP Unix socket.
///
/// Uses a dedicated background reader task on the split Unix stream so QEMU
/// asynchronous events (`SHUTDOWN`, `RESET`, `STOP`, `RESUME`, `BLOCK_IO_ERROR`,
/// `NIC_RX_FILTER_CHANGED`) are delivered in real time via [`Self::subscribe_events`]
/// even while no QMP command is in flight, while keeping command execution
/// strictly in-flight-1 via an internal mutex.
pub struct QmpClient {
    inner: Mutex<QmpInner>,
    pending: Arc<StdMutex<Option<PendingReply>>>,
    events_tx: broadcast::Sender<QmpEvent>,
    forward_tx: Arc<StdMutex<Option<broadcast::Sender<QmpEvent>>>>,
    closed: Arc<AtomicBool>,
    closed_notify: Arc<Notify>,
    reader_abort: AbortHandle,
}

impl Drop for QmpClient {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        self.reader_abort.abort();
        if let Some(ref w) = self.inner.get_mut().writer {
            let _ = shutdown(w.as_ref().as_fd(), Shutdown::Both);
        }
        self.closed_notify.notify_waiters();
    }
}

/// Shared handle to the single live [`QmpClient`] connection for QEMU's
/// single-client `-qmp unix:...,server=on,wait=off` socket, plus a persistent
/// broadcast channel for asynchronous QMP VM events across reconnects.
///
/// The D-Bus display supervisor (or standalone QMP event supervisor when
/// `BACKEND != dbus`) installs its live `Arc<QmpClient>` via [`Self::set`] on
/// connect and clears it on disconnect so `ui_proxy`, `checkpoints`, and
/// `/api/v1/vm/*` reuse the single live connection instead of deadlocking in
/// QEMU's single-client listen backlog.
pub struct SharedQmp {
    live: RwLock<Option<Arc<QmpClient>>>,
    events_tx: broadcast::Sender<QmpEvent>,
}

impl Default for SharedQmp {
    fn default() -> Self {
        let (events_tx, _) = broadcast::channel(QMP_EVENT_CHANNEL_CAPACITY);
        Self {
            live: RwLock::new(None),
            events_tx,
        }
    }
}

impl std::fmt::Debug for SharedQmp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedQmp").finish_non_exhaustive()
    }
}

impl SharedQmp {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub async fn set(&self, client: Option<Arc<QmpClient>>) {
        if let Some(ref c) = client {
            c.set_event_forwarder(Some(self.events_tx.clone()));
        }
        let prev = {
            let mut guard = self.live.write().await;
            std::mem::replace(&mut *guard, client)
        };
        if let Some(old) = prev {
            old.set_event_forwarder(None);
        }
    }

    pub async fn get(&self) -> Option<Arc<QmpClient>> {
        let guard = self.live.read().await;
        guard.as_ref().filter(|c| !c.is_closed()).cloned()
    }

    /// Subscribes to asynchronous QEMU QMP events forwarded through this
    /// [`SharedQmp`] across the lifetime of the server (including reconnects).
    pub fn subscribe_events(&self) -> broadcast::Receiver<QmpEvent> {
        self.events_tx.subscribe()
    }

    /// Broadcasts a QMP event directly (primarily used by unit tests).
    pub fn publish_event(&self, event: QmpEvent) {
        let _ = self.events_tx.send(event);
    }
}

/// Maintains a single live [`QmpClient`] connection to `qmp_path` inside
/// `shared_qmp` so `/api/v1/vm/*` commands and `/api/v1/stream` live `vm_event`
/// broadcasts remain active without requiring `BACKEND=dbus`.
pub async fn run_qmp_event_supervisor(
    qmp_path: PathBuf,
    shared_qmp: Arc<SharedQmp>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_millis(200);
    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        // If another caller (e.g. on-demand acquire) already connected a live
        // QmpClient, monitor that connection instead of opening a second one.
        let live = if let Some(existing) = shared_qmp.get().await {
            existing
        } else {
            let conn_fut = QmpClient::connect(&qmp_path);
            let conn_res = tokio::select! {
                res = conn_fut => res,
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
            };
            match conn_res {
                Ok(client) => {
                    let arc = Arc::new(client);
                    shared_qmp.set(Some(Arc::clone(&arc))).await;
                    backoff = Duration::from_millis(200);
                    debug!(path = %qmp_path.display(), "QMP event supervisor connected");
                    arc
                }
                Err(err) => {
                    debug!(
                        path = %qmp_path.display(),
                        err = %err,
                        retry_ms = backoff.as_millis() as u64,
                        "QMP event supervisor connect failed; retrying"
                    );
                    tokio::select! {
                        _ = sleep(backoff) => {}
                        _ = shutdown_rx.changed() => {
                            if *shutdown_rx.borrow() {
                                break;
                            }
                        }
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            }
        };

        tokio::select! {
            _ = live.wait_closed() => {
                debug!(path = %qmp_path.display(), "QMP event supervisor connection closed");
                if let Some(current) = shared_qmp.live.read().await.clone()
                    && Arc::ptr_eq(&current, &live)
                {
                    shared_qmp.set(None).await;
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    shared_qmp.set(None).await;
}

impl QmpClient {
    /// Connects to the QMP Unix socket at `path`, consumes the greeting banner,
    /// and completes `qmp_capabilities` within `QMP_HANDSHAKE_TIMEOUT`.
    pub async fn connect<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path_ref = path.as_ref();
        let stream = timeout(QMP_HANDSHAKE_TIMEOUT, UnixStream::connect(path_ref))
            .await
            .map_err(|_| format!("qmp connect {:?}: timeout", path_ref))?
            .map_err(|e| format!("qmp connect {:?}: {e}", path_ref))?;
        Self::from_stream(stream).await
    }

    /// Runs the QMP greeting + `qmp_capabilities` handshake on an already
    /// connected Unix stream (also used by unit tests over `socketpair`).
    pub async fn from_stream(stream: UnixStream) -> Result<Self, String> {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let (events_tx, _) = broadcast::channel(QMP_EVENT_CHANNEL_CAPACITY);

        timeout(QMP_HANDSHAKE_TIMEOUT, async {
            read_non_event_line(&mut reader, &events_tx)
                .await
                .map_err(|e| format!("qmp greeting: {e}"))?;

            let mut line = serde_json::to_vec(&json!({
                "execute": "qmp_capabilities",
                "id": 1u64,
            }))
            .map_err(|e| format!("qmp encode: {e}"))?;
            line.push(b'\n');
            write_half
                .write_all(&line)
                .await
                .map_err(|e| format!("qmp write qmp_capabilities: {e}"))?;

            loop {
                let msg = read_non_event_line(&mut reader, &events_tx).await?;
                if msg.get("id").and_then(Value::as_u64) != Some(1) {
                    continue;
                }
                if let Some(err_obj) = msg.get("error").and_then(Value::as_object) {
                    let desc = err_obj
                        .get("desc")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    return Err(format!("qmp qmp_capabilities: {desc}"));
                }
                return Ok::<(), String>(());
            }
        })
        .await
        .map_err(|_| "qmp handshake timed out".to_string())??;

        let pending: Arc<StdMutex<Option<PendingReply>>> = Arc::new(StdMutex::new(None));
        let forward_tx: Arc<StdMutex<Option<broadcast::Sender<QmpEvent>>>> =
            Arc::new(StdMutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let closed_notify = Arc::new(Notify::new());

        let reader_handle = tokio::spawn(run_qmp_reader_loop(
            reader,
            Arc::clone(&pending),
            events_tx.clone(),
            Arc::clone(&forward_tx),
            Arc::clone(&closed),
            Arc::clone(&closed_notify),
        ));

        Ok(Self {
            inner: Mutex::new(QmpInner {
                writer: Some(write_half),
                next_id: 1,
            }),
            pending,
            events_tx,
            forward_tx,
            closed,
            closed_notify,
            reader_abort: reader_handle.abort_handle(),
        })
    }

    /// Returns `true` once the underlying QMP socket has closed or timed out.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Resolves when the underlying QMP connection closes.
    pub async fn wait_closed(&self) {
        while !self.closed.load(Ordering::Acquire) {
            let notified = self.closed_notify.notified();
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            notified.await;
        }
    }

    /// Subscribes to asynchronous QMP events received on this connection.
    pub fn subscribe_events(&self) -> broadcast::Receiver<QmpEvent> {
        self.events_tx.subscribe()
    }

    /// Attaches or clears an external broadcast sink (used by [`SharedQmp`]).
    pub fn set_event_forwarder(&self, tx: Option<broadcast::Sender<QmpEvent>>) {
        *self.forward_tx.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    }

    fn close_locked(&self, g: &mut QmpInner) {
        self.closed.store(true, Ordering::Release);
        if let Some(pending) = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = pending.tx.send(Err(QmpReplyError::Transport(
                "qmp socket closed".to_string(),
            )));
        }
        if let Some(w) = g.writer.take() {
            let _ = shutdown(w.as_ref().as_fd(), Shutdown::Both);
        }
        self.reader_abort.abort();
        self.closed_notify.notify_waiters();
    }

    /// Executes one QMP command synchronously (strictly in-flight-1 via mutex)
    /// with the default [`QMP_DEFAULT_CMD_TIMEOUT`] and returns its `"return"` JSON value.
    pub async fn cmd(
        &self,
        execute: &str,
        arguments: Option<Map<String, Value>>,
    ) -> Result<Value, String> {
        self.cmd_with_timeout(execute, arguments, QMP_DEFAULT_CMD_TIMEOUT)
            .await
    }

    /// Executes one QMP command with an explicit per-command timeout. On timeout
    /// or transport I/O error, drops the underlying socket so subsequent callers
    /// fail fast instead of reading desynced replies or deadlocking.
    pub async fn cmd_with_timeout(
        &self,
        execute: &str,
        arguments: Option<Map<String, Value>>,
        cmd_timeout: Duration,
    ) -> Result<Value, String> {
        let mut g = self.inner.lock().await;
        if g.writer.is_none() || self.closed.load(Ordering::Acquire) {
            self.close_locked(&mut g);
            return Err(format!(
                "qmp {execute}: socket closed after prior error/timeout"
            ));
        }
        g.next_id += 1;
        let id = g.next_id;
        let mut req = Map::new();
        req.insert("execute".to_string(), Value::String(execute.to_string()));
        req.insert("id".to_string(), Value::from(id));
        if let Some(args) = arguments {
            req.insert("arguments".to_string(), Value::Object(args));
        }
        let mut line =
            serde_json::to_vec(&Value::Object(req)).map_err(|e| format!("qmp encode: {e}"))?;
        line.push(b'\n');

        let (tx, rx) = oneshot::channel();
        {
            let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(PendingReply {
                id,
                allow_untagged: false,
                tx,
            });
        }
        if self.closed.load(Ordering::Acquire) {
            self.close_locked(&mut g);
            return Err(format!("qmp {execute}: socket closed"));
        }

        let io_res = timeout(cmd_timeout, async {
            let writer = g
                .writer
                .as_mut()
                .ok_or_else(|| QmpReplyError::Transport(format!("qmp {execute}: socket closed")))?;
            writer
                .write_all(&line)
                .await
                .map_err(|e| QmpReplyError::Transport(format!("qmp write {execute}: {e}")))?;
            match rx.await {
                Ok(res) => res,
                Err(_) => Err(QmpReplyError::Transport(format!(
                    "qmp {execute}: socket closed"
                ))),
            }
        })
        .await;

        match io_res {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(QmpReplyError::Protocol(desc))) => Err(format!("qmp {execute}: {desc}")),
            Ok(Err(QmpReplyError::Transport(err))) => {
                self.close_locked(&mut g);
                Err(err)
            }
            Err(_) => {
                self.close_locked(&mut g);
                Err(format!(
                    "qmp {execute}: timed out after {}ms",
                    cmd_timeout.as_millis()
                ))
            }
        }
    }

    /// Transfers one file descriptor to QEMU via `SCM_RIGHTS` (`getfd`) for a
    /// subsequent `add_client` call.
    pub async fn getfd(&self, name: &str, fd: BorrowedFd<'_>) -> Result<(), String> {
        let mut g = self.inner.lock().await;
        if g.writer.is_none() || self.closed.load(Ordering::Acquire) {
            self.close_locked(&mut g);
            return Err("qmp getfd: socket closed after prior error/timeout".to_string());
        }
        g.next_id += 1;
        let id = g.next_id;
        let mut payload = serde_json::to_vec(&json!({
            "execute": "getfd",
            "id": id,
            "arguments": { "fdname": name },
        }))
        .map_err(|e| format!("qmp getfd encode: {e}"))?;
        payload.push(b'\n');

        let (tx, rx) = oneshot::channel();
        {
            let mut slot = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(PendingReply {
                id,
                allow_untagged: true,
                tx,
            });
        }
        if self.closed.load(Ordering::Acquire) {
            self.close_locked(&mut g);
            return Err("qmp getfd: socket closed".to_string());
        }

        let io_res = timeout(QMP_DEFAULT_CMD_TIMEOUT, async {
            let writer = g
                .writer
                .as_ref()
                .ok_or_else(|| QmpReplyError::Transport("qmp getfd: socket closed".to_string()))?;
            send_with_fd(writer.as_ref(), &payload, fd)
                .await
                .map_err(QmpReplyError::Transport)?;
            match rx.await {
                Ok(res) => res.map(|_| ()),
                Err(_) => Err(QmpReplyError::Transport(
                    "qmp getfd: socket closed".to_string(),
                )),
            }
        })
        .await;

        match io_res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(QmpReplyError::Protocol(desc))) => Err(format!("qmp getfd: {desc}")),
            Ok(Err(QmpReplyError::Transport(err))) => {
                self.close_locked(&mut g);
                Err(err)
            }
            Err(_) => {
                self.close_locked(&mut g);
                Err(format!(
                    "qmp getfd: timed out after {}ms",
                    QMP_DEFAULT_CMD_TIMEOUT.as_millis()
                ))
            }
        }
    }

    /// Attaches a previously transferred `getfd` handle as a p2p `@dbus-display`
    /// client connection.
    pub async fn add_dbus_display(&self, fdname: &str) -> Result<(), String> {
        let mut args = Map::new();
        args.insert(
            "protocol".to_string(),
            Value::String("@dbus-display".to_string()),
        );
        args.insert("fdname".to_string(), Value::String(fdname.to_string()));
        self.cmd("add_client", Some(args)).await?;
        Ok(())
    }

    /// Executes a single **synchronous** `screendump` to `filename` (typically
    /// `"/dev/null"`), returning only after QEMU finishes and releases the BQL.
    pub async fn screendump_sync(&self, filename: &str) -> Result<(), String> {
        let mut args = Map::new();
        args.insert("filename".to_string(), Value::String(filename.to_string()));
        self.cmd("screendump", Some(args)).await?;
        Ok(())
    }

    /// Triggers a hard machine reset via QMP `system_reset`.
    pub async fn system_reset(&self) -> Result<(), String> {
        self.cmd("system_reset", None).await?;
        Ok(())
    }

    /// Sends an ACPI power-button press to the guest via QMP `system_powerdown`.
    pub async fn system_powerdown(&self) -> Result<(), String> {
        self.cmd("system_powerdown", None).await?;
        Ok(())
    }

    /// Queries VM runstate via QMP `query-status`.
    pub async fn query_status(&self) -> Result<VmStatus, String> {
        let val = self.cmd("query-status", None).await?;
        let status = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let running = val.get("running").and_then(Value::as_bool).unwrap_or(false);
        let singlestep = val
            .get("singlestep")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(VmStatus {
            status,
            running,
            singlestep,
        })
    }

    /// Queries and aggregates block I/O statistics across all top-level block
    /// devices via QMP `query-blockstats`.
    pub async fn query_blockstats(&self) -> Result<BlockIoStats, String> {
        let val = self.cmd("query-blockstats", None).await?;
        let mut total = BlockIoStats::default();
        if let Some(entries) = val.as_array() {
            for entry in entries {
                let Some(stats) = entry.get("stats").and_then(Value::as_object) else {
                    continue;
                };
                total.rd_bytes = total
                    .rd_bytes
                    .saturating_add(stats.get("rd_bytes").and_then(Value::as_u64).unwrap_or(0));
                total.wr_bytes = total
                    .wr_bytes
                    .saturating_add(stats.get("wr_bytes").and_then(Value::as_u64).unwrap_or(0));
                total.rd_ops = total.rd_ops.saturating_add(
                    stats
                        .get("rd_operations")
                        .or_else(|| stats.get("rd_ops"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
                total.wr_ops = total.wr_ops.saturating_add(
                    stats
                        .get("wr_operations")
                        .or_else(|| stats.get("wr_ops"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
            }
        }
        Ok(total)
    }

    /// Pauses vCPU execution via QMP `stop`.
    pub async fn stop(&self) -> Result<(), String> {
        self.cmd("stop", None).await?;
        Ok(())
    }

    /// Resumes vCPU execution via QMP `cont`.
    pub async fn cont(&self) -> Result<(), String> {
        self.cmd("cont", None).await?;
        Ok(())
    }

    /// Immediately terminates the QEMU process via QMP `quit`.
    pub async fn quit(&self) -> Result<(), String> {
        self.cmd("quit", None).await?;
        Ok(())
    }

    /// Sets the link state (`up: true|false`) of network device `name` via QMP `set_link`.
    pub async fn set_link(&self, name: &str, up: bool) -> Result<(), String> {
        let mut args = Map::new();
        args.insert("name".to_string(), Value::String(name.to_string()));
        args.insert("up".to_string(), Value::Bool(up));
        self.cmd("set_link", Some(args)).await?;
        Ok(())
    }

    /// Auto-discovers the primary named network device ID using QMP `query-pci`
    /// (recursing across PCI bridges) with a fallback to QOM `/machine/peripheral`.
    pub async fn discover_primary_net_device(&self) -> Result<Option<String>, String> {
        if let Ok(Value::Array(buses)) = self.cmd("query-pci", None).await {
            let mut found = Vec::new();
            for bus in &buses {
                if let Some(devs) = bus.get("devices").and_then(Value::as_array) {
                    collect_pci_net_device_ids(devs, &mut found);
                }
            }
            if let Some(best) = pick_primary_net_id(&found) {
                return Ok(Some(best));
            }
        }

        let peripherals = self.qom_list("/machine/peripheral").await?;
        let mut found = Vec::new();
        for (name, ty) in peripherals {
            if !name.is_empty() && is_qom_net_device_type(&ty) {
                found.push(name);
            }
        }
        Ok(pick_primary_net_id(&found))
    }

    /// Auto-discovers the primary removable CD-ROM / media device via QMP `query-block`.
    pub async fn discover_removable_media_device(
        &self,
    ) -> Result<Option<MediaDeviceTarget>, String> {
        let raw = self.cmd("query-block", None).await?;
        let Some(entries) = raw.as_array() else {
            return Ok(None);
        };
        let mut fallback: Option<MediaDeviceTarget> = None;
        for entry in entries {
            if entry.get("removable").and_then(Value::as_bool) != Some(true) {
                continue;
            }
            let dev = entry
                .get("device")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let qdev = entry
                .get("qdev")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(target) = dev
                .map(|d| MediaDeviceTarget::Device(d.to_string()))
                .or_else(|| qdev.map(|q| MediaDeviceTarget::Id(q.to_string())))
            else {
                continue;
            };
            let hint = target.display_name().to_ascii_lowercase();
            if hint.contains("cd") || hint.contains("dvd") || hint.contains("sr") {
                return Ok(Some(target));
            }
            if fallback.is_none() {
                fallback = Some(target);
            }
        }
        Ok(fallback)
    }

    /// Ejects removable media via QMP `eject` (`force: true`).
    pub async fn eject_media(&self, target: &MediaDeviceTarget) -> Result<(), String> {
        let mut args = Map::new();
        target.insert_into(&mut args);
        args.insert("force".to_string(), Value::Bool(true));
        self.cmd("eject", Some(args)).await?;
        Ok(())
    }

    /// Inserts or replaces removable media via QMP `blockdev-change-medium`.
    pub async fn insert_media(
        &self,
        target: &MediaDeviceTarget,
        filename: &str,
    ) -> Result<(), String> {
        let mut args = Map::new();
        target.insert_into(&mut args);
        args.insert("filename".to_string(), Value::String(filename.to_string()));
        self.cmd("blockdev-change-medium", Some(args)).await?;
        Ok(())
    }

    /// Inspects `/machine/peripheral` via QOM (`qom-list` + `qom-get parent_bus`)
    /// to detect whether a named `usb-tablet` (such as `mac-tab0` or `sq-tab0`)
    /// is already attached to `xhci.0`.
    ///
    /// Deliberately ignores `/machine/peripheral-anon` so a dead anonymous
    /// default-bus `usb-tablet` never suppresses healing.
    pub async fn has_xhci_tablet(&self) -> Option<String> {
        let mut list_args = Map::new();
        list_args.insert(
            "path".to_string(),
            Value::String("/machine/peripheral".to_string()),
        );
        let raw = self.cmd("qom-list", Some(list_args)).await.ok()?;
        let items = raw.as_array()?;
        for item in items {
            let Some(entry) = item.as_object() else {
                continue;
            };
            let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
            let typ = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() || typ != "child<usb-tablet>" {
                continue;
            }
            let mut get_args = Map::new();
            get_args.insert(
                "path".to_string(),
                Value::String(format!("/machine/peripheral/{name}")),
            );
            get_args.insert(
                "property".to_string(),
                Value::String("parent_bus".to_string()),
            );
            match self.cmd("qom-get", Some(get_args)).await {
                Ok(Value::String(bus_path)) => {
                    if bus_path == XHCI_TABLET_BUS
                        || bus_path.ends_with(&format!("/{XHCI_TABLET_BUS}"))
                    {
                        return Some(name.to_string());
                    }
                    continue;
                }
                Ok(_) | Err(_) => {
                    if name == MAC_TABLET_DEVICE_ID || name == XHCI_TABLET_DEVICE_ID {
                        return Some(name.to_string());
                    }
                }
            }
        }
        None
    }

    /// Hot-adds a `usb-tablet` pinned to `port=4` on `xhci.0` if no named
    /// `usb-tablet` is already attached to `xhci.0`.
    ///
    /// Pinning `port=4` keeps the HID tablet on a USB2 port even when `AUDIO=Y`
    /// attaches an unpinned `usb-audio` device on port 3.
    pub async fn ensure_xhci_tablet(&self) {
        if let Some(id) = self.has_xhci_tablet().await {
            info!(
                id = %id,
                bus = XHCI_TABLET_BUS,
                "xhci usb-tablet already present — skipping hot-add"
            );
            return;
        }
        let mut last_err = String::new();
        for attempt in 1..=3 {
            let mut args = Map::new();
            args.insert(
                "driver".to_string(),
                Value::String("usb-tablet".to_string()),
            );
            args.insert(
                "bus".to_string(),
                Value::String(XHCI_TABLET_BUS.to_string()),
            );
            args.insert(
                "port".to_string(),
                Value::String(XHCI_TABLET_PORT.to_string()),
            );
            args.insert(
                "id".to_string(),
                Value::String(XHCI_TABLET_DEVICE_ID.to_string()),
            );
            match self.cmd("device_add", Some(args)).await {
                Ok(_) => {
                    info!(
                        id = XHCI_TABLET_DEVICE_ID,
                        bus = XHCI_TABLET_BUS,
                        port = XHCI_TABLET_PORT,
                        "hot-added xhci usb-tablet"
                    );
                    return;
                }
                Err(err) => {
                    if tablet_already_present(&err) {
                        return;
                    }
                    let retryable = err.to_ascii_lowercase().contains("timeout");
                    last_err = err;
                    if attempt < 3 && retryable {
                        sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        warn!(
            err = %last_err,
            "xhci usb-tablet heal failed — pointer input may not bind on this boot"
        );
    }

    /// Hotplugs a Linux `/dev/input/eventN` node into QEMU as a
    /// `virtio-input-host-pci` device via QMP `device_add`.
    ///
    /// When `bus` is non-empty (e.g. `"sq-rp0"` on Q35 machines where `pcie.0`
    /// forbids hotplugging), attaches to that PCIe root port; when empty, omits
    /// `bus` so QEMU selects its default hotpluggable PCI bus.
    pub async fn hotplug_virtio_input(
        &self,
        id: &str,
        evdev_path: &str,
        bus: &str,
    ) -> Result<(), String> {
        let mut args = Map::new();
        args.insert(
            "driver".to_string(),
            Value::String("virtio-input-host-pci".to_string()),
        );
        args.insert("id".to_string(), Value::String(id.to_string()));
        args.insert("evdev".to_string(), Value::String(evdev_path.to_string()));
        let bus = bus.trim();
        if !bus.is_empty() {
            args.insert("bus".to_string(), Value::String(bus.to_string()));
        }
        self.cmd("device_add", Some(args)).await?;
        Ok(())
    }

    /// Removes a previously hotplugged QEMU device via QMP `device_del`.
    pub async fn unplug_device(&self, id: &str) -> Result<(), String> {
        let mut args = Map::new();
        args.insert("id".to_string(), Value::String(id.to_string()));
        self.cmd("device_del", Some(args)).await?;
        Ok(())
    }

    /// Queries live vCPU descriptors via QMP `query-cpus-fast`.
    pub async fn query_cpus_fast(&self) -> Result<Value, String> {
        self.cmd("query-cpus-fast", None).await
    }

    /// Reads a single QOM property via QMP `qom-get`.
    pub async fn qom_get(&self, path: &str, property: &str) -> Result<Value, String> {
        let mut args = Map::new();
        args.insert("path".to_string(), Value::String(path.to_string()));
        args.insert("property".to_string(), Value::String(property.to_string()));
        self.cmd("qom-get", Some(args)).await
    }

    /// Lists child QOM objects at `path` via QMP `qom-list`, returning `(name, type)` pairs.
    pub async fn qom_list(&self, path: &str) -> Result<Vec<(String, String)>, String> {
        let mut args = Map::new();
        args.insert("path".to_string(), Value::String(path.to_string()));
        let raw = self.cmd("qom-list", Some(args)).await?;
        let Some(arr) = raw.as_array() else {
            return Ok(Vec::new());
        };
        Ok(arr
            .iter()
            .filter_map(|item| {
                let name = item.get("name").and_then(Value::as_str)?.to_string();
                let ty = item.get("type").and_then(Value::as_str)?.to_string();
                Some((name, ty))
            })
            .collect())
    }

    /// Returns `true` if a named peripheral device `id` currently exists under
    /// `/machine/peripheral`.
    pub async fn has_peripheral_device(&self, id: &str) -> bool {
        let mut list_args = Map::new();
        list_args.insert(
            "path".to_string(),
            Value::String("/machine/peripheral".to_string()),
        );
        let Ok(raw) = self.cmd("qom-list", Some(list_args)).await else {
            return false;
        };
        let Some(items) = raw.as_array() else {
            return false;
        };
        items.iter().any(|item| {
            item.as_object()
                .and_then(|o| o.get("name"))
                .and_then(Value::as_str)
                == Some(id)
        })
    }

    /// Unplugs `id` via `device_del` and polls `/machine/peripheral` until QEMU
    /// finishes asynchronous PCIe/ACPI hot-unplug (or `max_wait` elapses).
    /// Returns `Ok(true)` once the device is gone, `Ok(false)` if still pending.
    pub async fn unplug_and_wait(&self, id: &str, max_wait: Duration) -> Result<bool, String> {
        if let Err(err) = self.unplug_device(id).await {
            let low = err.to_ascii_lowercase();
            if low.contains("not found") {
                return Ok(true);
            }
            return Err(err);
        }
        let deadline = Instant::now() + max_wait;
        loop {
            if !self.has_peripheral_device(id).await {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}

fn tablet_already_present(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("already exist") || lower.contains("duplicate") || lower.contains("conflict")
}

fn collect_pci_net_device_ids(devices: &[Value], out: &mut Vec<String>) {
    for dev in devices {
        let is_net_class = dev
            .get("class_info")
            .and_then(Value::as_object)
            .is_some_and(|ci| {
                let by_code = ci
                    .get("class")
                    .and_then(Value::as_u64)
                    .is_some_and(|code| (code >> 8) == 0x02);
                let by_desc = ci.get("desc").and_then(Value::as_str).is_some_and(|d| {
                    let low = d.to_ascii_lowercase();
                    low.contains("ethernet") || low.contains("network")
                });
                by_code || by_desc
            });
        if is_net_class
            && let Some(id) = dev
                .get("qdev_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            out.push(id.to_string());
        }
        if let Some(sub_devs) = dev
            .get("pci_bridge")
            .and_then(|b| b.get("devices"))
            .and_then(Value::as_array)
        {
            collect_pci_net_device_ids(sub_devs, out);
        }
    }
}

fn is_qom_net_device_type(ty: &str) -> bool {
    let low = ty.to_ascii_lowercase();
    let inner = low
        .strip_prefix("child<")
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(low.as_str());
    inner.contains("virtio-net")
        || inner.starts_with("e1000")
        || inner.contains("rtl8139")
        || inner.contains("vmxnet3")
        || inner == "igb"
        || inner.starts_with("pcnet")
        || inner.starts_with("ne2k")
        || inner.contains("usb-net")
        || inner.contains("tulip")
        || inner.contains("sungem")
        || inner.contains("spapr-vlan")
        || inner.contains("lan9118")
        || inner.contains("smc91c111")
        || inner.contains("cadence_gem")
}

fn pick_primary_net_id(candidates: &[String]) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    for preferred in ["net0", "nic0", "eth0"] {
        if let Some(found) = candidates
            .iter()
            .find(|c| c.eq_ignore_ascii_case(preferred))
        {
            return Some(found.clone());
        }
    }
    Some(candidates[0].clone())
}

fn parse_qmp_event(val: &Value) -> Option<QmpEvent> {
    let event = val.get("event")?.as_str()?.to_string();
    Some(QmpEvent {
        event,
        timestamp: val.get("timestamp").cloned(),
        data: val.get("data").cloned(),
    })
}

async fn read_bounded_qmp_line(
    reader: &mut BufReader<OwnedReadHalf>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let buf = reader
            .fill_buf()
            .await
            .map_err(|e| format!("qmp read: {e}"))?;
        if buf.is_empty() {
            if out.is_empty() {
                return Ok(None);
            }
            return Ok(Some(out));
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len().saturating_add(pos) > max_bytes {
                return Err(format!("qmp line exceeded {max_bytes} bytes"));
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(Some(out));
        }
        let n = buf.len();
        if out.len().saturating_add(n) > max_bytes {
            return Err(format!("qmp line exceeded {max_bytes} bytes"));
        }
        out.extend_from_slice(buf);
        reader.consume(n);
    }
}

async fn read_non_event_line(
    reader: &mut BufReader<OwnedReadHalf>,
    events_tx: &broadcast::Sender<QmpEvent>,
) -> Result<Value, String> {
    loop {
        let Some(raw) = read_bounded_qmp_line(reader, QMP_MAX_LINE_BYTES).await? else {
            return Err("qmp read: EOF".to_string());
        };
        let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        if let Some(ev) = parse_qmp_event(&val) {
            let _ = events_tx.send(ev);
            continue;
        }
        return Ok(val);
    }
}

async fn run_qmp_reader_loop(
    mut reader: BufReader<OwnedReadHalf>,
    pending: Arc<StdMutex<Option<PendingReply>>>,
    events_tx: broadcast::Sender<QmpEvent>,
    forward_tx: Arc<StdMutex<Option<broadcast::Sender<QmpEvent>>>>,
    closed: Arc<AtomicBool>,
    closed_notify: Arc<Notify>,
) {
    let close_reason = loop {
        match read_bounded_qmp_line(&mut reader, QMP_MAX_LINE_BYTES).await {
            Ok(None) => break "qmp read: EOF".to_string(),
            Err(err) => break err,
            Ok(Some(raw)) => {
                let Ok(val) = serde_json::from_slice::<Value>(&raw) else {
                    continue;
                };
                if let Some(ev) = parse_qmp_event(&val) {
                    let _ = events_tx.send(ev.clone());
                    let fwd = forward_tx.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(tx) = fwd {
                        let _ = tx.send(ev);
                    }
                    continue;
                }
                let matched_tx = {
                    let mut slot = pending.lock().unwrap_or_else(|e| e.into_inner());
                    let resp_id = val.get("id").and_then(Value::as_u64);
                    let matches = slot.as_ref().is_some_and(|p| match resp_id {
                        Some(rid) => rid == p.id,
                        None => p.allow_untagged,
                    });
                    if matches {
                        slot.take().map(|p| p.tx)
                    } else {
                        None
                    }
                };
                if let Some(tx) = matched_tx {
                    let reply = if let Some(err_obj) = val.get("error").and_then(Value::as_object) {
                        let desc = err_obj
                            .get("desc")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown error");
                        Err(QmpReplyError::Protocol(desc.to_string()))
                    } else {
                        Ok(val.get("return").cloned().unwrap_or(Value::Null))
                    };
                    let _ = tx.send(reply);
                }
            }
        }
    };
    closed.store(true, Ordering::Release);
    if let Some(p) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = p.tx.send(Err(QmpReplyError::Transport(close_reason)));
    }
    closed_notify.notify_waiters();
}

async fn send_with_fd(
    stream: &UnixStream,
    payload: &[u8],
    fd: BorrowedFd<'_>,
) -> Result<(), String> {
    let mut sent = 0usize;
    let mut fd_sent = false;
    while sent < payload.len() {
        stream
            .writable()
            .await
            .map_err(|e| format!("qmp getfd writable: {e}"))?;
        let chunk = &payload[sent..];
        let res = stream.try_io(Interest::WRITABLE, || {
            let iov = [IoSlice::new(chunk)];
            if !fd_sent {
                let fds = [fd];
                let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
                let mut anc = SendAncillaryBuffer::new(&mut space);
                let pushed = anc.push(SendAncillaryMessage::ScmRights(&fds));
                debug_assert!(pushed);
                sendmsg(stream.as_fd(), &iov, &mut anc, SendFlags::empty())
                    .map_err(std::io::Error::from)
            } else {
                let mut anc = SendAncillaryBuffer::new(&mut []);
                sendmsg(stream.as_fd(), &iov, &mut anc, SendFlags::empty())
                    .map_err(std::io::Error::from)
            }
        });
        match res {
            Ok(0) => return Err("qmp getfd write: EOF".to_string()),
            Ok(n) => {
                sent += n;
                fd_sent = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(format!("qmp getfd write: {e}")),
        }
    }
    Ok(())
}

/// Coordinates activity-gated, audio-safe synchronous `screendump` refreshes.
///
/// Any input event (`notify_input`) or display dirty-rect (`notify_dirty`)
/// extends the active window (`activity_window`, default `400 ms`). When the
/// window expires, the pump stops issuing `screendump` calls completely (0%
/// QEMU BQL overhead during idle or audio-only playback) and lets QEMU's
/// zero-contention 30 ms `dbus_refresh` timer detect spontaneous animations
/// and re-arm the pump.
pub struct RefreshPumpGate {
    epoch: Instant,
    active_until_ms: AtomicU64,
    last_boost_ms: AtomicU64,
    last_update_ms: AtomicU64,
    fast_update_streak: AtomicU64,
    native_push_until_ms: AtomicU64,
    auto_suppress_native: bool,
    stopped: AtomicBool,
    wake: Notify,
    activity_window: Duration,
    boost_dedup: Duration,
}

impl RefreshPumpGate {
    pub fn new(activity_window: Duration, boost_dedup: Duration) -> Arc<Self> {
        Self::with_native_auto_suppress(activity_window, boost_dedup, true)
    }

    pub fn with_native_auto_suppress(
        activity_window: Duration,
        boost_dedup: Duration,
        auto_suppress_native: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            active_until_ms: AtomicU64::new(0),
            last_boost_ms: AtomicU64::new(0),
            last_update_ms: AtomicU64::new(0),
            fast_update_streak: AtomicU64::new(0),
            native_push_until_ms: AtomicU64::new(0),
            auto_suppress_native,
            stopped: AtomicBool::new(false),
            wake: Notify::new(),
            activity_window,
            boost_dedup,
        })
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Observes an incoming display update (`UpdateMap`/`Update`/`UpdateDmabuf`)
    /// without re-arming the activity window. If consecutive updates arrive
    /// faster than stock QEMU's 30 ms poll interval (`<= 25 ms`), marks native
    /// guest/QEMU frame pushing active so `QEMU_REFRESH_PUMP=auto` suppresses
    /// redundant `screendump` BQL stalls.
    pub fn observe_display_update(&self) {
        if !self.auto_suppress_native {
            return;
        }
        let now = self.now_ms().max(1);
        let prev = self.last_update_ms.swap(now, Ordering::Relaxed);
        let dt = now.saturating_sub(prev);
        if prev > 0 && dt <= NATIVE_PUSH_INTERVAL_MS {
            let streak = self.fast_update_streak.fetch_add(1, Ordering::Relaxed) + 1;
            if streak >= NATIVE_PUSH_STREAK {
                let until = now.saturating_add(NATIVE_PUSH_SUPPRESS_WINDOW.as_millis() as u64);
                self.native_push_until_ms
                    .fetch_max(until, Ordering::Relaxed);
            }
        } else {
            self.fast_update_streak.store(0, Ordering::Relaxed);
        }
    }

    /// Returns `true` when `QEMU_REFRESH_PUMP=auto` has detected active native
    /// display pushing and should skip `screendump` calls.
    pub fn is_native_push_active(&self) -> bool {
        if !self.auto_suppress_native {
            return false;
        }
        let until = self.native_push_until_ms.load(Ordering::Relaxed);
        until > 0 && self.now_ms() < until
    }

    /// Re-arms the activity window on guest display damage (`Update`/`UpdateMap`).
    pub fn notify_dirty(&self) {
        let now = self.now_ms();
        let target = now.saturating_add(self.activity_window.as_millis() as u64);
        self.active_until_ms.fetch_max(target, Ordering::Relaxed);
        self.wake.notify_one();
    }

    /// Re-arms the activity window and triggers a leading-edge boost wake on
    /// user input (with `boost_dedup` minimum spacing).
    pub fn notify_input(&self) {
        let now = self.now_ms();
        let target = now.saturating_add(self.activity_window.as_millis() as u64);
        self.active_until_ms.fetch_max(target, Ordering::Relaxed);
        let prev = self.last_boost_ms.load(Ordering::Relaxed);
        let dedup = self.boost_dedup.as_millis() as u64;
        if now.saturating_sub(prev) >= dedup
            && self
                .last_boost_ms
                .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            self.wake.notify_one();
        }
    }

    /// Returns whether the activity window is currently armed.
    pub fn is_active(&self) -> bool {
        let until = self.active_until_ms.load(Ordering::Relaxed);
        until > 0 && self.now_ms() < until
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.wake.notify_waiters();
    }
}

/// Runs the audio-safe synchronous in-flight-1 `screendump` refresh loop.
///
/// Design invariants (proven against live macOS 15 `usb-audio` BQL contention):
/// 1. Strictly `<= 1` in-flight `screendump` (`cmd` waits for QMP reply).
/// 2. Always sleeps at least `max(breathing_gap, 3 * dump_time)` *after*
///    `screendump` returns ([`adaptive_breathing_gap`]), guaranteeing QEMU BQL
///    slices for `usb-audio` even if a single dump took > 16 ms under heavy
///    multi-VM host load.
/// 3. Activity-gated: when neither input nor dirty rects occurred within
///    `activity_window` (`400 ms`), sleeps until woken — **0% BQL overhead**
///    on idle or audio-only screens.
/// 4. Viewer-gated: skips pumping when `viewers() == 0`.
pub async fn run_audio_safe_pump(
    qmp: Arc<QmpClient>,
    pump_file: String,
    fps: u32,
    breathing_gap: Duration,
    viewers: ViewerCountFn,
    gate: Arc<RefreshPumpGate>,
    mut shutdown: watch::Receiver<bool>,
) {
    let target_period = Duration::from_secs_f64(1.0 / (fps.clamp(1, 240) as f64));
    let idle_poll = Duration::from_millis(250);

    loop {
        if *shutdown.borrow() || gate.stopped.load(Ordering::Relaxed) {
            return;
        }

        if viewers() == 0 || !gate.is_active() || gate.is_native_push_active() {
            tokio::select! {
                _ = gate.wake.notified() => {}
                _ = sleep(idle_poll) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
            continue;
        }

        let started = Instant::now();
        let res = timeout(Duration::from_secs(2), qmp.screendump_sync(&pump_file)).await;
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                debug!(err = %e, "qmp sync screendump failed — stopping pump");
                return;
            }
            Err(_) => {
                warn!("qmp sync screendump timed out (>2s) — backing off");
                tokio::select! {
                    _ = sleep(Duration::from_millis(250)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        }

        // Enforce BOTH the frame period AND the mandatory post-return BQL
        // breathing gap (adaptively widened to 3x the dump duration) so slow
        // screendumps can never pile up back-to-back or starve `usb-audio`.
        let elapsed = started.elapsed();
        let wait_for = target_period
            .saturating_sub(elapsed)
            .max(adaptive_breathing_gap(breathing_gap, elapsed));

        tokio::select! {
            _ = sleep(wait_for) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn mock_qmp_pair() -> (UnixStream, UnixStream) {
        UnixStream::pair().expect("unix stream pair")
    }

    #[tokio::test]
    async fn qmp_handshake_skips_events_and_checks_tablet() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut()
                .write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":9}}}}\n")
                .await
                .unwrap();

            let mut line = String::new();
            // qmp_capabilities
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "qmp_capabilities");
            let id = req["id"].as_u64().unwrap();
            // Interleave an async event before the return!
            r.get_mut()
                .write_all(
                    format!("{{\"event\":\"STOP\"}}\n{{\"return\":{{}},\"id\":{id}}}\n").as_bytes(),
                )
                .await
                .unwrap();

            // qom-list /machine/peripheral -> mac-tab0 present on xhci.0
            line.clear();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "qom-list");
            assert_eq!(req["arguments"]["path"], "/machine/peripheral");
            let id = req["id"].as_u64().unwrap();
            r.get_mut()
                .write_all(
                    format!(
                        "{{\"return\":[{{\"name\":\"mac-tab0\",\"type\":\"child<usb-tablet>\"}}],\"id\":{id}}}\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();

            // qom-get parent_bus
            line.clear();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "qom-get");
            assert_eq!(req["arguments"]["path"], "/machine/peripheral/mac-tab0");
            let id = req["id"].as_u64().unwrap();
            r.get_mut()
                .write_all(
                    format!("{{\"return\":\"/machine/peripheral/xhci/xhci.0\",\"id\":{id}}}\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
        });

        let qmp = QmpClient::from_stream(client_end).await.expect("handshake");
        assert_eq!(qmp.has_xhci_tablet().await.as_deref(), Some("mac-tab0"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn ensure_xhci_tablet_pins_port_4_when_absent() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut().write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut line = String::new();
            for step in 0..3 {
                line.clear();
                r.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                match step {
                    0 => {
                        assert_eq!(req["execute"], "qmp_capabilities");
                        r.get_mut()
                            .write_all(format!("{{\"return\":{{}},\"id\":{id}}}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    1 => {
                        assert_eq!(req["execute"], "qom-list");
                        r.get_mut()
                            .write_all(format!("{{\"return\":[],\"id\":{id}}}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    2 => {
                        assert_eq!(req["execute"], "device_add");
                        assert_eq!(req["arguments"]["driver"], "usb-tablet");
                        assert_eq!(req["arguments"]["bus"], "xhci.0");
                        assert_eq!(req["arguments"]["port"], "4");
                        assert_eq!(req["arguments"]["id"], "sq-tab0");
                        r.get_mut()
                            .write_all(format!("{{\"return\":{{}},\"id\":{id}}}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                    _ => unreachable!(),
                }
            }
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        qmp.ensure_xhci_tablet().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn getfd_transfers_scm_rights_fd() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let (pass_a, pass_b) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            server_end.writable().await.unwrap();
            // Write greeting via raw write_all by splitting.
            let mut s = server_end;
            s.write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut buf = vec![0u8; 512];
            // Read qmp_capabilities
            let mut r = BufReader::new(s);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let id = req["id"].as_u64().unwrap();
            r.get_mut()
                .write_all(format!("{{\"return\":{{}},\"id\":{id}}}\n").as_bytes())
                .await
                .unwrap();

            // Receive getfd + SCM_RIGHTS fd
            let s = r.into_inner();
            s.readable().await.unwrap();
            let (n, got_fds) = loop {
                let res = s.try_io(Interest::READABLE, || {
                    let mut iov = [std::io::IoSliceMut::new(&mut buf)];
                    let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(4))];
                    let mut anc = rustix::net::RecvAncillaryBuffer::new(&mut cmsg_space);
                    let msg = rustix::net::recvmsg(
                        s.as_fd(),
                        &mut iov,
                        &mut anc,
                        rustix::net::RecvFlags::empty(),
                    )
                    .map_err(std::io::Error::from)?;
                    let mut fds = Vec::new();
                    for c in anc.drain() {
                        if let rustix::net::RecvAncillaryMessage::ScmRights(iter) = c {
                            fds.extend(iter);
                        }
                    }
                    Ok((msg.bytes, fds))
                });
                match res {
                    Ok(v) => break v,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        s.readable().await.unwrap();
                    }
                    Err(e) => panic!("recvmsg failed: {e}"),
                }
            };
            let req: Value = serde_json::from_slice(&buf[..n]).unwrap();
            assert_eq!(req["execute"], "getfd");
            assert_eq!(req["arguments"]["fdname"], "display");
            assert_eq!(got_fds.len(), 1);
            assert!(got_fds[0].as_raw_fd() >= 0);
            let id = req["id"].as_u64().unwrap();
            let mut s = s;
            s.write_all(format!("{{\"return\":{{}},\"id\":{id}}}\n").as_bytes())
                .await
                .unwrap();
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        qmp.getfd("display", pass_a.as_fd()).await.unwrap();
        drop(pass_a);
        drop(pass_b);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn audio_safe_pump_respects_activity_gate_and_breathing_gap() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let dump_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let dump_times_srv = Arc::clone(&dump_times);

        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut().write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut line = String::new();
            loop {
                line.clear();
                let n = r.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                if req["execute"] == "screendump" {
                    dump_times_srv.lock().await.push(Instant::now());
                    // Simulate a slow 12ms screendump!
                    sleep(Duration::from_millis(12)).await;
                }
                if r.get_mut()
                    .write_all(format!("{{\"return\":{{}},\"id\":{id}}}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let qmp = Arc::new(QmpClient::from_stream(client_end).await.unwrap());
        let gate = RefreshPumpGate::new(Duration::from_millis(90), Duration::from_millis(3));
        let (tx, rx) = watch::channel(false);
        let viewers: ViewerCountFn = Arc::new(|| 1);

        let pump_task = tokio::spawn(run_audio_safe_pump(
            Arc::clone(&qmp),
            "/dev/null".to_string(),
            60,
            Duration::from_millis(10),
            viewers,
            Arc::clone(&gate),
            rx,
        ));

        // 1. While idle, zero screendumps should be sent.
        sleep(Duration::from_millis(45)).await;
        assert_eq!(dump_times.lock().await.len(), 0);

        // 2. Wake via input -> screendumps fire with >= (12ms dump + 10ms breathing gap) spacing.
        gate.notify_input();
        sleep(Duration::from_millis(110)).await;
        let count_after_burst = dump_times.lock().await.len();
        assert!(
            count_after_burst >= 2,
            "expected >= 2 screendumps during active window, got {count_after_burst}"
        );

        // 3. After activity window expires (90ms), pump goes silent again (0% BQL overhead).
        sleep(Duration::from_millis(120)).await;
        let count_after_idle = dump_times.lock().await.len();
        assert_eq!(
            count_after_idle, count_after_burst,
            "pump must stop completely after activity window expires"
        );

        // Verify consecutive starts are spaced by >= dump_time + breathing_gap (~20ms).
        let times = dump_times.lock().await.clone();
        for win in times.windows(2) {
            let delta = win[1].duration_since(win[0]);
            assert!(
                delta >= Duration::from_millis(18),
                "BQL breathing gap violated: delta={delta:?}"
            );
        }

        let _ = tx.send(true);
        pump_task.await.unwrap();
        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn hotplug_and_unplug_virtio_input_sends_expected_qmp_commands() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut().write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut line = String::new();
            for step in 0..4 {
                line.clear();
                r.read_line(&mut line).await.unwrap();
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                match step {
                    0 => assert_eq!(req["execute"], "qmp_capabilities"),
                    1 => {
                        assert_eq!(req["execute"], "device_add");
                        assert_eq!(req["arguments"]["driver"], "virtio-input-host-pci");
                        assert_eq!(req["arguments"]["id"], "sq-pad0");
                        assert_eq!(req["arguments"]["evdev"], "/dev/input/event7");
                        assert_eq!(req["arguments"]["bus"], "sq-rp0");
                    }
                    2 => {
                        assert_eq!(req["execute"], "device_add");
                        assert_eq!(req["arguments"]["id"], "sq-pad1");
                        assert!(req["arguments"].get("bus").is_none());
                    }
                    3 => {
                        assert_eq!(req["execute"], "device_del");
                        assert_eq!(req["arguments"]["id"], "sq-pad0");
                    }
                    _ => unreachable!(),
                }
                r.get_mut()
                    .write_all(format!("{{\"return\":{{}},\"id\":{id}}}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        qmp.hotplug_virtio_input("sq-pad0", "/dev/input/event7", "sq-rp0")
            .await
            .unwrap();
        qmp.hotplug_virtio_input("sq-pad1", "/dev/input/event8", "")
            .await
            .unwrap();
        qmp.unplug_device("sq-pad0").await.unwrap();
        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unplug_and_wait_polls_until_async_pcie_removal_completes() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut().write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut line = String::new();
            let mut list_calls = 0usize;
            for _ in 0..5 {
                line.clear();
                let n = r.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                let reply = match req["execute"].as_str().unwrap() {
                    "qmp_capabilities" => json!({"return": {}, "id": id}),
                    "device_del" => {
                        if req["arguments"]["id"] == "sq-missing" {
                            json!({"error": {"class": "DeviceNotFound", "desc": "Device 'sq-missing' not found"}, "id": id})
                        } else {
                            json!({"return": {}, "id": id})
                        }
                    }
                    "qom-list" => {
                        list_calls += 1;
                        if list_calls == 1 {
                            json!({"return": [{"name": "sq-pad0", "type": "child<virtio-input-host-pci>"}], "id": id})
                        } else {
                            json!({"return": [], "id": id})
                        }
                    }
                    other => panic!("unexpected QMP cmd: {other}"),
                };
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(b'\n');
                r.get_mut().write_all(&out).await.unwrap();
            }
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        // First qom-list sees sq-pad0 still ejecting, second sees it gone -> Ok(true).
        assert!(
            qmp.unplug_and_wait("sq-pad0", Duration::from_secs(2))
                .await
                .unwrap()
        );
        // Missing device is treated idempotently as already removed -> Ok(true).
        assert!(
            qmp.unplug_and_wait("sq-missing", Duration::from_secs(1))
                .await
                .unwrap()
        );
        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn native_push_streak_suppresses_auto_pump_without_rearming_idle_gate() {
        let auto_gate = RefreshPumpGate::with_native_auto_suppress(
            Duration::from_millis(200),
            Duration::from_millis(3),
            true,
        );
        assert!(!auto_gate.is_active());
        assert!(!auto_gate.is_native_push_active());

        // Four rapid native updates (<= 25 ms apart) arm native push suppression
        // without re-arming the idle activity window.
        for _ in 0..4 {
            auto_gate.observe_display_update();
            sleep(Duration::from_millis(8)).await;
        }
        assert!(auto_gate.is_native_push_active());
        assert!(!auto_gate.is_active());

        // Explicit QEMU_REFRESH_PUMP=on disables auto-suppression.
        let forced_gate = RefreshPumpGate::with_native_auto_suppress(
            Duration::from_millis(200),
            Duration::from_millis(3),
            false,
        );
        for _ in 0..5 {
            forced_gate.observe_display_update();
            sleep(Duration::from_millis(8)).await;
        }
        assert!(!forced_gate.is_native_push_active());
    }

    #[test]
    fn adaptive_breathing_gap_caps_bql_duty_cycle_and_respects_configured_floor() {
        let ms = Duration::from_millis;
        // Default 60 ms: identical to the previous fixed gap for <= 20 ms dumps.
        assert_eq!(
            adaptive_breathing_gap(DEFAULT_BQL_BREATHING_GAP, ms(3)),
            ms(60)
        );
        assert_eq!(
            adaptive_breathing_gap(DEFAULT_BQL_BREATHING_GAP, ms(20)),
            ms(60)
        );
        // Slower dumps widen the gap so BQL duty never exceeds 25%.
        assert_eq!(
            adaptive_breathing_gap(DEFAULT_BQL_BREATHING_GAP, ms(30)),
            ms(90)
        );
        // Low configured gap + fast dump: refresh at the configured gap (>60 Hz possible).
        assert_eq!(adaptive_breathing_gap(ms(8), ms(2)), ms(8));
        assert_eq!(adaptive_breathing_gap(ms(4), ms(1)), ms(4));
        // Low configured gap + slow dump: adaptive back-off keeps audio headroom.
        assert_eq!(adaptive_breathing_gap(ms(8), ms(15)), ms(45));
        for dump in [1u64, 5, 12, 20, 40, 80] {
            let gap = adaptive_breathing_gap(ms(4), ms(dump));
            let duty = dump as f64 / (dump as f64 + gap.as_secs_f64() * 1000.0);
            assert!(
                duty <= 0.25 + 1e-9,
                "duty {duty} too high for {dump} ms dump"
            );
        }
        // Pathological multi-second dumps are capped at 250 ms (pump stays responsive).
        assert_eq!(
            adaptive_breathing_gap(ms(16), ms(2000)),
            MAX_BQL_BREATHING_GAP
        );
        assert_eq!(
            adaptive_breathing_gap(MAX_BQL_BREATHING_GAP, ms(0)),
            ms(250)
        );
    }

    #[tokio::test]
    async fn cmd_with_timeout_drops_wedged_socket_and_fails_fast() {
        let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
        let _server = tokio::spawn(async move {
            let _ = server_sock
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await;
            let mut reader = BufReader::new(server_sock);
            let mut line = String::new();
            // Answer qmp_capabilities, then stay silent to simulate a hung QEMU monitor.
            let _ = reader.read_line(&mut line).await;
            let _ = reader
                .get_mut()
                .write_all(b"{\"return\":{},\"id\":1}\n")
                .await;
            sleep(Duration::from_secs(5)).await;
        });

        let client = QmpClient::from_stream(client_sock).await.unwrap();
        let err = client
            .cmd_with_timeout("query-status", None, Duration::from_millis(60))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "unexpected err: {err}");

        // Subsequent call must fail fast without waiting for another timeout.
        let started = Instant::now();
        let err2 = client
            .cmd_with_timeout("query-status", None, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err2.contains("socket closed"), "unexpected err2: {err2}");
        assert!(started.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn system_reset_and_powerdown_execute_and_surface_qmp_errors() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut()
                .write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11}}}}\n")
                .await
                .unwrap();

            let mut line = String::new();
            // qmp_capabilities
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "qmp_capabilities");
            r.get_mut()
                .write_all(format!("{{\"return\":{{}},\"id\":{}}}\n", req["id"]).as_bytes())
                .await
                .unwrap();

            // system_reset -> ok
            line.clear();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "system_reset");
            assert!(req.get("arguments").is_none());
            r.get_mut()
                .write_all(format!("{{\"return\":{{}},\"id\":{}}}\n", req["id"]).as_bytes())
                .await
                .unwrap();

            // system_powerdown -> error
            line.clear();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "system_powerdown");
            assert!(req.get("arguments").is_none());
            r.get_mut()
                .write_all(
                    format!(
                        "{{\"error\":{{\"class\":\"GenericError\",\"desc\":\"denied\"}},\"id\":{}}}\n",
                        req["id"]
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        assert_eq!(qmp.system_reset().await, Ok(()));
        let err = qmp.system_powerdown().await.unwrap_err();
        assert_eq!(err, "qmp system_powerdown: denied");
        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn qom_list_returns_name_and_type_pairs() {
        let (client_end, server_end) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut()
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await
                .unwrap();
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            r.get_mut()
                .write_all(format!("{{\"return\":{{}},\"id\":{}}}\n", req["id"]).as_bytes())
                .await
                .unwrap();

            line.clear();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(req["execute"], "qom-list");
            assert_eq!(req["arguments"]["path"], "/machine/peripheral-anon");
            let reply = json!({
                "id": req["id"],
                "return": [
                    {"name": "device[0]", "type": "child<isa-applesmc>"},
                    {"name": "device[1]", "type": "child<vmware-svga>"}
                ]
            });
            let mut out = serde_json::to_vec(&reply).unwrap();
            out.push(b'\n');
            r.get_mut().write_all(&out).await.unwrap();
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        let items = qmp.qom_list("/machine/peripheral-anon").await.unwrap();
        assert_eq!(
            items,
            vec![
                ("device[0]".to_string(), "child<isa-applesmc>".to_string()),
                ("device[1]".to_string(), "child<vmware-svga>".to_string()),
            ]
        );
        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn background_reader_broadcasts_async_events_to_shared_qmp_without_commands_in_flight() {
        let (client_end, mut server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            server_end
                .write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11}}}}\n")
                .await
                .unwrap();
            let mut r = BufReader::new(server_end);
            let mut line = String::new();
            r.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            r.get_mut()
                .write_all(format!("{{\"return\":{{}},\"id\":{}}}\n", req["id"]).as_bytes())
                .await
                .unwrap();

            // Push async QMP events proactively with zero commands in flight.
            tokio::time::sleep(Duration::from_millis(20)).await;
            r.get_mut()
                .write_all(
                    b"{\"event\":\"STOP\",\"timestamp\":{\"seconds\":1700000000,\"microseconds\":123}}\n\
                      {\"event\":\"BLOCK_IO_ERROR\",\"data\":{\"device\":\"drive0\",\"action\":\"report\"}}\n",
                )
                .await
                .unwrap();

            // Keep socket open until client drops.
            line.clear();
            let _ = r.read_line(&mut line).await;
        });

        let shared = SharedQmp::new();
        let mut rx = shared.subscribe_events();
        let qmp = Arc::new(QmpClient::from_stream(client_end).await.unwrap());
        shared.set(Some(Arc::clone(&qmp))).await;

        let ev1 = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("ev1 timeout")
            .expect("ev1 recv");
        assert_eq!(ev1.event, "STOP");
        assert_eq!(ev1.timestamp.unwrap()["seconds"], 1_700_000_000);
        assert!(is_vm_stream_event(&ev1.event));

        let ev2 = timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("ev2 timeout")
            .expect("ev2 recv");
        assert_eq!(ev2.event, "BLOCK_IO_ERROR");
        assert_eq!(ev2.data.unwrap()["device"], "drive0");
        assert!(is_vm_stream_event(&ev2.event));
        assert!(!is_vm_stream_event("VSERPORT_CHANGE"));

        shared.set(None).await;
        drop(qmp);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn tier1_helpers_cover_status_blockstats_pci_and_qom_net_discovery_and_media() {
        let (client_end, server_end) = mock_qmp_pair().await;
        let server = tokio::spawn(async move {
            let mut r = BufReader::new(server_end);
            r.get_mut().write_all(b"{\"QMP\":{}}\n").await.unwrap();
            let mut line = String::new();
            let mut pci_calls = 0usize;
            loop {
                line.clear();
                let n = r.read_line(&mut line).await.unwrap();
                if n == 0 {
                    break;
                }
                let req: Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                let reply = match req["execute"].as_str().unwrap() {
                    "qmp_capabilities"
                    | "stop"
                    | "cont"
                    | "quit"
                    | "set_link"
                    | "eject"
                    | "blockdev-change-medium" => json!({"return": {}, "id": id}),
                    "query-status" => json!({
                        "return": {"status": "running", "running": true, "singlestep": false},
                        "id": id
                    }),
                    "query-blockstats" => json!({
                        "return": [
                            {"device": "disk0", "stats": {"rd_bytes": 1000, "wr_bytes": 2000, "rd_operations": 10, "wr_operations": 20}},
                            {"device": "cd0", "stats": {"rd_bytes": 500, "wr_bytes": 0, "rd_operations": 5, "wr_operations": 0}}
                        ],
                        "id": id
                    }),
                    "query-pci" => {
                        pci_calls += 1;
                        if pci_calls == 1 {
                            json!({
                                "return": [{
                                    "bus": 0,
                                    "devices": [{
                                        "qdev_id": "rp0",
                                        "class_info": {"class": 0x0604, "desc": "PCI bridge"},
                                        "pci_bridge": {
                                            "devices": [{
                                                "qdev_id": "net0",
                                                "class_info": {"class": 0x0200, "desc": "Ethernet controller"}
                                            }]
                                        }
                                    }]
                                }],
                                "id": id
                            })
                        } else {
                            json!({"return": [{"bus": 0, "devices": []}], "id": id})
                        }
                    }
                    "qom-list" => json!({
                        "return": [
                            {"name": "usb0", "type": "child<qemu-xhci>"},
                            {"name": "nic-fallback", "type": "child<virtio-net-pci>"}
                        ],
                        "id": id
                    }),
                    "query-block" => json!({
                        "return": [
                            {"device": "disk0", "removable": false},
                            {"device": "ide1-cd0", "removable": true}
                        ],
                        "id": id
                    }),
                    other => panic!("unexpected cmd: {other}"),
                };
                let mut out = serde_json::to_vec(&reply).unwrap();
                out.push(b'\n');
                r.get_mut().write_all(&out).await.unwrap();
            }
        });

        let qmp = QmpClient::from_stream(client_end).await.unwrap();
        let st = qmp.query_status().await.unwrap();
        assert_eq!(st.status, "running");
        assert!(st.running);
        assert!(!st.singlestep);

        let bio = qmp.query_blockstats().await.unwrap();
        assert_eq!(
            bio,
            BlockIoStats {
                rd_bytes: 1500,
                wr_bytes: 2000,
                rd_ops: 15,
                wr_ops: 20,
            }
        );

        assert_eq!(
            qmp.discover_primary_net_device().await.unwrap().as_deref(),
            Some("net0")
        );
        assert_eq!(
            qmp.discover_primary_net_device().await.unwrap().as_deref(),
            Some("nic-fallback")
        );
        qmp.set_link("net0", false).await.unwrap();

        let media = qmp
            .discover_removable_media_device()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(media, MediaDeviceTarget::Device("ide1-cd0".to_string()));
        qmp.eject_media(&media).await.unwrap();
        qmp.insert_media(&media, "/transfer/boot.iso")
            .await
            .unwrap();

        qmp.stop().await.unwrap();
        qmp.cont().await.unwrap();
        qmp.quit().await.unwrap();

        drop(qmp);
        server.await.unwrap();
    }
}
