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
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, Notify, RwLock, watch};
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

struct QmpInner {
    reader: Option<BufReader<UnixStream>>,
    next_id: u64,
}

/// Async QMP client guarding a single-client QEMU QMP Unix socket.
pub struct QmpClient {
    inner: Mutex<QmpInner>,
}

/// Shared handle to the single live [`QmpClient`] connection for QEMU's
/// single-client `-qmp unix:...,server=on,wait=off` socket.
///
/// The D-Bus display supervisor installs its live `Arc<QmpClient>` via
/// [`Self::set`] on connect and clears it on disconnect so `ui_proxy`
/// (`POST /sq/vm/powerdown` & `POST /sq/vm/reset`) reuses the live connection
/// instead of deadlocking in QEMU's single-client listen backlog.
#[derive(Default)]
pub struct SharedQmp {
    live: RwLock<Option<Arc<QmpClient>>>,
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
        *self.live.write().await = client;
    }

    pub async fn get(&self) -> Option<Arc<QmpClient>> {
        self.live.read().await.clone()
    }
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
        let client = Self {
            inner: Mutex::new(QmpInner {
                reader: Some(BufReader::new(stream)),
                next_id: 0,
            }),
        };
        timeout(QMP_HANDSHAKE_TIMEOUT, async {
            {
                let mut g = client.inner.lock().await;
                let reader = g
                    .reader
                    .as_mut()
                    .ok_or_else(|| "qmp stream closed".to_string())?;
                read_non_event_line(reader)
                    .await
                    .map_err(|e| format!("qmp greeting: {e}"))?;
            }
            client.cmd("qmp_capabilities", None).await?;
            Ok::<(), String>(())
        })
        .await
        .map_err(|_| "qmp handshake timed out".to_string())??;
        Ok(client)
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
        if g.reader.is_none() {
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

        let io_res = timeout(cmd_timeout, async {
            let reader = g
                .reader
                .as_mut()
                .ok_or_else(|| format!("qmp {execute}: socket closed"))?;
            reader
                .get_mut()
                .write_all(&line)
                .await
                .map_err(|e| format!("qmp write {execute}: {e}"))?;

            loop {
                let msg = read_non_event_line(reader).await?;
                if msg.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(err_obj) = msg.get("error").and_then(Value::as_object) {
                    let desc = err_obj
                        .get("desc")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    return Ok(Err(format!("qmp {execute}: {desc}")));
                }
                return Ok(Ok(msg.get("return").cloned().unwrap_or(Value::Null)));
            }
        })
        .await;

        match io_res {
            Ok(Ok(cmd_result)) => cmd_result,
            Ok(Err(transport_err)) => {
                // Drop wedged/broken stream so callers reconnect cleanly.
                g.reader = None;
                Err(transport_err)
            }
            Err(_) => {
                g.reader = None;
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
        if g.reader.is_none() {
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

        let io_res = timeout(QMP_DEFAULT_CMD_TIMEOUT, async {
            let reader = g
                .reader
                .as_mut()
                .ok_or_else(|| "qmp getfd: socket closed".to_string())?;
            send_with_fd(reader.get_ref(), &payload, fd).await?;

            loop {
                let msg = read_non_event_line(reader).await?;
                if let Some(resp_id) = msg.get("id").and_then(Value::as_u64)
                    && resp_id != id
                {
                    continue;
                }
                if let Some(err_obj) = msg.get("error").and_then(Value::as_object) {
                    let desc = err_obj
                        .get("desc")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    return Ok(Err(format!("qmp getfd: {desc}")));
                }
                return Ok(Ok(()));
            }
        })
        .await;

        match io_res {
            Ok(Ok(cmd_result)) => cmd_result,
            Ok(Err(transport_err)) => {
                g.reader = None;
                Err(transport_err)
            }
            Err(_) => {
                g.reader = None;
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

async fn read_non_event_line(reader: &mut BufReader<UnixStream>) -> Result<Value, String> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("qmp read: {e}"))?;
        if n == 0 {
            return Err("qmp read: EOF".to_string());
        }
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("event").is_some() {
            continue;
        }
        return Ok(val);
    }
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
}
