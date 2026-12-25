//! QEMU D-Bus bidirectional clipboard bridge (`org.qemu.Display1.Clipboard`).
//!
//! Implements the symmetric `/org/qemu/Display1/Clipboard` interface defined in
//! QEMU `ui/dbus-display1.xml` & `ui/dbus-clipboard.c` for `qemu-vdagent`
//! guests (Linux & Windows `virtio-gpu`):
//! - `Register()` / `Unregister()`
//! - `Grab(selection: u, serial: u, mimes: as)` with serial counter loop
//!   prevention (resets to `0` on `Register`, increments by `1` per grab,
//!   discards stale serials, client wins equal-serial ties)
//! - `Release(selection: u)`
//! - `Request(selection: u, mimes: as) -> (reply_mime: s, data: ay)` for
//!   UTF-8 text (`text/plain;charset=utf-8`) and capped PNG (`image/png`).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Mutex, mpsc};
use tracing::{debug, info, warn};

use crate::automation::FrameSnapshotHub;
use crate::dbus::wire::{
    DBUS_FLAG_NO_REPLY_EXPECTED, DBUS_TYPE_ERROR, DBUS_TYPE_METHOD_CALL, DBUS_TYPE_METHOD_RETURN,
    DBusMessage, DBusVal, DBusWriter, enc_basic, enc_byte_array, enc_string_array,
    encode_get_all_interfaces_reply, parse_dbus_byte_array, parse_dbus_string,
    parse_dbus_string_array,
};
use crate::types::{
    CLIPBOARD_MIME_PNG, CLIPBOARD_MIME_UTF8, ClipboardEvent, MAX_CLIPBOARD_PNG_BYTES,
};

pub const DBUS_CLIPBOARD_OBJ: &str = "/org/qemu/Display1/Clipboard";
pub const DBUS_CLIPBOARD_IFACE: &str = "org.qemu.Display1.Clipboard";

/// How long the guest's clipboard agent is given to claim ownership after QEMU
/// receives a host `Grab` before subsequent input (such as a paste shortcut or
/// menu click) is delivered.
pub const GUEST_CLIPBOARD_SETTLE: Duration = Duration::from_millis(20);

/// Maximum outstanding guest `Request` calls tracked at once. QEMU replies
/// normally clear entries immediately; the cap guarantees replies dropped by
/// a stalled or rebooting guest can never grow the map over multi-hour runs.
pub const MAX_PENDING_CLIPBOARD_REQUESTS: usize = 64;
/// Maximum UTF-8 clipboard text payload accepted from the guest (`4 MiB`).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Standard 8-byte PNG signature required on `image/png` clipboard payloads.
const PNG_MAGIC: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
/// Maximum valid SPICE/QEMU D-Bus clipboard selection index (`0..=2`).
const MAX_CLIPBOARD_SELECTION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardOwner {
    None,
    Client,
    Guest,
}

/// Pure protocol state machine + async D-Bus bridge for `org.qemu.Display1.Clipboard`.
pub struct DBusClipboard {
    writer: Arc<Mutex<DBusWriter>>,
    to_wayland: mpsc::Sender<ClipboardEvent>,
    automation_hub: Option<Arc<FrameSnapshotHub>>,
    /// Per-selection next grab serial (starts at `0` after `Register`, matching
    /// QEMU `ui/dbus-clipboard.c` and `spice-vdagent`'s `do_client_clipboard`).
    next_serials: HashMap<u32, u32>,
    /// Monotonic generation counter to reject late `Request` replies from
    /// superseded guest grabs.
    next_gen: u64,
    selection_gen: HashMap<u32, u64>,
    owners: HashMap<u32, ClipboardOwner>,
    local_text: HashMap<u32, String>,
    local_pngs: HashMap<u32, Vec<u8>>,
    /// Maps outgoing `Request` D-Bus call serial -> `(selection, generation)`.
    pending_requests: HashMap<u32, (u32, u64)>,
    /// D-Bus serial of the in-flight `Register` call, cleared on reply/error.
    register_serial: Option<u32>,
    /// `true` once QEMU returns `METHOD_RETURN` for `Register`.
    registered: bool,
    /// `true` if QEMU returns `DBUS_TYPE_ERROR` for `Register`.
    registration_failed: bool,
    /// Bounded map of reply-expected outgoing call serials -> method name
    /// (`Grab`, `Release`) so any QEMU `DBUS_TYPE_ERROR` is logged with context.
    pending_calls: HashMap<u32, &'static str>,
}

impl DBusClipboard {
    pub fn new(writer: Arc<Mutex<DBusWriter>>, to_wayland: mpsc::Sender<ClipboardEvent>) -> Self {
        Self {
            writer,
            to_wayland,
            automation_hub: None,
            next_serials: HashMap::new(),
            next_gen: 0,
            selection_gen: HashMap::new(),
            owners: HashMap::new(),
            local_text: HashMap::new(),
            local_pngs: HashMap::new(),
            pending_requests: HashMap::new(),
            register_serial: None,
            registered: false,
            registration_failed: false,
            pending_calls: HashMap::new(),
        }
    }

    /// Returns `true` once QEMU acknowledged `Register` with `METHOD_RETURN`.
    pub fn is_registered(&self) -> bool {
        self.registered
    }

    /// Returns `true` if QEMU rejected `Register` with `DBUS_TYPE_ERROR`.
    pub fn registration_failed(&self) -> bool {
        self.registration_failed
    }

    /// Attaches an optional `:9090` [`FrameSnapshotHub`] so guest clipboard
    /// grabs and releases are mirrored for `GET /api/v1/clipboard`.
    pub fn with_automation_hub(mut self, hub: Option<Arc<FrameSnapshotHub>>) -> Self {
        self.automation_hub = hub;
        self
    }

    fn bump_generation(&mut self, selection: u32) -> u64 {
        self.next_gen = self.next_gen.wrapping_add(1);
        let generation = self.next_gen;
        self.selection_gen.insert(selection, generation);
        generation
    }

    fn take_next_serial(&mut self, selection: u32) -> u32 {
        let entry = self.next_serials.entry(selection).or_insert(0);
        let serial = *entry;
        *entry = serial.wrapping_add(1);
        serial
    }

    /// Records an outstanding `Request` call, evicting the oldest entries
    /// (by wrapping D-Bus serial distance) beyond [`MAX_PENDING_CLIPBOARD_REQUESTS`].
    fn track_pending_request(&mut self, req_serial: u32, selection: u32, generation: u64) {
        while self.pending_requests.len() >= MAX_PENDING_CLIPBOARD_REQUESTS {
            let Some(oldest) = self
                .pending_requests
                .keys()
                .copied()
                .max_by_key(|&s| req_serial.wrapping_sub(s))
            else {
                break;
            };
            self.pending_requests.remove(&oldest);
        }
        self.pending_requests
            .insert(req_serial, (selection, generation));
    }

    fn track_pending_call(&mut self, call_serial: u32, method: &'static str) {
        while self.pending_calls.len() >= MAX_PENDING_CLIPBOARD_REQUESTS {
            let Some(oldest) = self
                .pending_calls
                .keys()
                .copied()
                .max_by_key(|&s| call_serial.wrapping_sub(s))
            else {
                break;
            };
            self.pending_calls.remove(&oldest);
        }
        self.pending_calls.insert(call_serial, method);
    }

    /// Registers this client on `/org/qemu/Display1/Clipboard` and resets next serials to 0.
    pub async fn register(&mut self) -> Result<(), String> {
        self.next_serials.clear();
        self.selection_gen.clear();
        self.owners.clear();
        self.pending_requests.clear();
        self.pending_calls.clear();
        self.registered = false;
        self.registration_failed = false;
        let serial = {
            let mut w = self.writer.lock().await;
            w.call(
                DBUS_CLIPBOARD_OBJ,
                DBUS_CLIPBOARD_IFACE,
                "Register",
                "",
                &[],
                None,
            )
            .await?
        };
        self.register_serial = Some(serial);
        debug!(serial, "qemu dbus clipboard Register sent");
        Ok(())
    }

    /// Handles an outgoing clipboard event from Wayland (`ext_data_control` /
    /// `zwlr_data_control`) and forwards `Grab`/`Release` to QEMU.
    pub async fn handle_wayland_event(&mut self, ev: ClipboardEvent) -> Result<(), String> {
        if self.registration_failed {
            return Ok(());
        }
        match ev {
            ClipboardEvent::Grab { selection, text } => {
                let bytes = text.len();
                let serial = self.take_next_serial(selection);
                self.bump_generation(selection);
                self.owners.insert(selection, ClipboardOwner::Client);
                self.local_text.insert(selection, text);
                self.local_pngs.remove(&selection);

                let mut body = Vec::new();
                enc_basic(&mut body, &DBusVal::Uint32(selection), 0);
                enc_basic(&mut body, &DBusVal::Uint32(serial), 0);
                enc_string_array(&mut body, &[CLIPBOARD_MIME_UTF8], 0);

                let call_serial = {
                    let mut w = self.writer.lock().await;
                    w.call_raw(
                        DBUS_CLIPBOARD_OBJ,
                        DBUS_CLIPBOARD_IFACE,
                        "Grab",
                        "uuas",
                        &body,
                        None,
                    )
                    .await?
                };
                self.track_pending_call(call_serial, "Grab");
                debug!(
                    call_serial,
                    selection,
                    grab_serial = serial,
                    mime = CLIPBOARD_MIME_UTF8,
                    bytes,
                    "qemu dbus clipboard host->guest Grab sent"
                );
                tokio::time::sleep(GUEST_CLIPBOARD_SETTLE).await;
                Ok(())
            }
            ClipboardEvent::GrabPng { selection, png } => {
                if png.len() > MAX_CLIPBOARD_PNG_BYTES {
                    return Err(format!(
                        "PNG clipboard payload exceeds {MAX_CLIPBOARD_PNG_BYTES} bytes"
                    ));
                }
                let bytes = png.len();
                let serial = self.take_next_serial(selection);
                self.bump_generation(selection);
                self.owners.insert(selection, ClipboardOwner::Client);
                self.local_text.remove(&selection);
                self.local_pngs.insert(selection, png);

                let mut body = Vec::new();
                enc_basic(&mut body, &DBusVal::Uint32(selection), 0);
                enc_basic(&mut body, &DBusVal::Uint32(serial), 0);
                enc_string_array(&mut body, &[CLIPBOARD_MIME_PNG], 0);

                let call_serial = {
                    let mut w = self.writer.lock().await;
                    w.call_raw(
                        DBUS_CLIPBOARD_OBJ,
                        DBUS_CLIPBOARD_IFACE,
                        "Grab",
                        "uuas",
                        &body,
                        None,
                    )
                    .await?
                };
                self.track_pending_call(call_serial, "Grab");
                debug!(
                    call_serial,
                    selection,
                    grab_serial = serial,
                    mime = CLIPBOARD_MIME_PNG,
                    bytes,
                    "qemu dbus clipboard host->guest Grab sent"
                );
                tokio::time::sleep(GUEST_CLIPBOARD_SETTLE).await;
                Ok(())
            }
            ClipboardEvent::Release { selection } => {
                if self.owners.get(&selection).copied() != Some(ClipboardOwner::Client) {
                    return Ok(());
                }
                self.bump_generation(selection);
                self.owners.insert(selection, ClipboardOwner::None);
                self.local_text.remove(&selection);
                self.local_pngs.remove(&selection);
                let call_serial = {
                    let mut w = self.writer.lock().await;
                    w.call(
                        DBUS_CLIPBOARD_OBJ,
                        DBUS_CLIPBOARD_IFACE,
                        "Release",
                        "u",
                        &[DBusVal::Uint32(selection)],
                        None,
                    )
                    .await?
                };
                self.track_pending_call(call_serial, "Release");
                debug!(
                    call_serial,
                    selection, "qemu dbus clipboard host->guest Release sent"
                );
                Ok(())
            }
        }
    }

    /// Handles one incoming message on the main `client` p2p D-Bus connection.
    pub async fn handle_dbus_message(&mut self, msg: DBusMessage) -> Result<(), String> {
        match msg.msg_type {
            DBUS_TYPE_METHOD_RETURN => {
                if self.register_serial == Some(msg.reply_serial) {
                    self.register_serial = None;
                    self.registered = true;
                    info!(
                        reply_serial = msg.reply_serial,
                        "qemu dbus clipboard registered"
                    );
                    return Ok(());
                }
                if let Some((selection, generation)) =
                    self.pending_requests.remove(&msg.reply_serial)
                    && self.owners.get(&selection).copied() == Some(ClipboardOwner::Guest)
                    && self.selection_gen.get(&selection).copied() == Some(generation)
                    && let Some((mime, data)) = parse_request_reply(&msg.body)
                {
                    if is_utf8_text_mime(&mime) {
                        // Windows spice-vdagent / qemu-vdagent may include a trailing NUL byte.
                        let trimmed = data.strip_suffix(b"\0").unwrap_or(data);
                        if trimmed.len() > MAX_CLIPBOARD_TEXT_BYTES {
                            warn!(
                                bytes = trimmed.len(),
                                cap = MAX_CLIPBOARD_TEXT_BYTES,
                                "discarding oversized QEMU UTF-8 clipboard reply"
                            );
                        } else if let Ok(text) = String::from_utf8(trimmed.to_vec()) {
                            debug!(
                                selection,
                                mime = %mime,
                                bytes = text.len(),
                                "qemu dbus clipboard guest->host Request reply"
                            );
                            let ev = ClipboardEvent::Grab { selection, text };
                            if let Some(hub) = self.automation_hub.as_ref() {
                                hub.record_guest_clipboard(&ev);
                            }
                            let _ = self.to_wayland.try_send(ev);
                        }
                    } else if mime.eq_ignore_ascii_case(CLIPBOARD_MIME_PNG) {
                        if data.len() > MAX_CLIPBOARD_PNG_BYTES {
                            warn!(
                                bytes = data.len(),
                                "discarding oversized QEMU PNG clipboard reply"
                            );
                        } else if data.len() >= PNG_MAGIC.len() && data.starts_with(&PNG_MAGIC) {
                            debug!(
                                selection,
                                mime = %mime,
                                bytes = data.len(),
                                "qemu dbus clipboard guest->host Request reply"
                            );
                            let ev = ClipboardEvent::GrabPng {
                                selection,
                                png: data.to_vec(),
                            };
                            if let Some(hub) = self.automation_hub.as_ref() {
                                hub.record_guest_clipboard(&ev);
                            }
                            let _ = self.to_wayland.try_send(ev);
                        } else {
                            warn!(
                                bytes = data.len(),
                                "discarding invalid QEMU PNG clipboard reply (bad magic)"
                            );
                        }
                    }
                } else if let Some(call) = self.pending_calls.remove(&msg.reply_serial) {
                    debug!(
                        reply_serial = msg.reply_serial,
                        call, "qemu dbus clipboard call acknowledged"
                    );
                }
            }
            DBUS_TYPE_ERROR => {
                let err_detail = parse_dbus_string(&msg.body, 0)
                    .map(|(s, _)| s)
                    .unwrap_or_default();
                if self.register_serial == Some(msg.reply_serial) {
                    self.register_serial = None;
                    self.registered = false;
                    self.registration_failed = true;
                    warn!(
                        reply_serial = msg.reply_serial,
                        error_name = %msg.error_name,
                        message = %err_detail,
                        "qemu dbus clipboard Register rejected"
                    );
                } else if let Some((selection, _)) = self.pending_requests.remove(&msg.reply_serial)
                {
                    warn!(
                        reply_serial = msg.reply_serial,
                        selection,
                        error_name = %msg.error_name,
                        message = %err_detail,
                        "qemu dbus clipboard Request returned error"
                    );
                } else if let Some(call) = self.pending_calls.remove(&msg.reply_serial) {
                    warn!(
                        reply_serial = msg.reply_serial,
                        call,
                        error_name = %msg.error_name,
                        message = %err_detail,
                        "qemu dbus clipboard call returned error"
                    );
                } else {
                    warn!(
                        reply_serial = msg.reply_serial,
                        error_name = %msg.error_name,
                        message = %err_detail,
                        "qemu dbus client received error reply"
                    );
                }
            }
            DBUS_TYPE_METHOD_CALL => {
                if msg.member == "GetAll" {
                    let mut w = self.writer.lock().await;
                    w.reply_method_return(
                        msg.serial,
                        "a{sv}",
                        &encode_get_all_interfaces_reply(&[]),
                    )
                    .await?;
                    return Ok(());
                }
                if msg.member == "Get" {
                    let mut w = self.writer.lock().await;
                    w.reply_error(
                        msg.serial,
                        "org.freedesktop.DBus.Error.UnknownProperty",
                        "unknown property",
                    )
                    .await?;
                    return Ok(());
                }
                if msg.member == "Ping" {
                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                        let mut w = self.writer.lock().await;
                        w.reply_method_return(msg.serial, "", &[]).await?;
                    }
                    return Ok(());
                }
                if msg.iface != DBUS_CLIPBOARD_IFACE || msg.path != DBUS_CLIPBOARD_OBJ {
                    return Ok(());
                }
                match msg.member.as_str() {
                    "Register" => {
                        // QEMU calls `Register` back whenever `qemu_clipboard_reset_serial()`
                        // runs — including when guest `spice-vdagent` first boots or reconnects
                        // after an in-guest reboot (`ui/dbus-clipboard.c:104-126`).
                        // Snapshot any client-owned selections before resetting so text copied
                        // during UEFI boot auto-syncs to the guest the moment vdagent connects.
                        let reannounce: Vec<ClipboardEvent> = self
                            .owners
                            .iter()
                            .filter(|&(_, &owner)| owner == ClipboardOwner::Client)
                            .filter_map(|(&selection, _)| {
                                if let Some(text) = self.local_text.get(&selection) {
                                    Some(ClipboardEvent::Grab {
                                        selection,
                                        text: text.clone(),
                                    })
                                } else {
                                    self.local_pngs.get(&selection).map(|png| {
                                        ClipboardEvent::GrabPng {
                                            selection,
                                            png: png.clone(),
                                        }
                                    })
                                }
                            })
                            .collect();
                        self.next_serials.clear();
                        self.selection_gen.clear();
                        self.owners.clear();
                        self.pending_requests.clear();
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                        for ev in reannounce {
                            self.handle_wayland_event(ev).await?;
                        }
                    }
                    "Unregister" => {
                        self.next_serials.clear();
                        self.selection_gen.clear();
                        self.owners.clear();
                        self.local_text.clear();
                        self.local_pngs.clear();
                        self.pending_requests.clear();
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                    }
                    "Grab" => {
                        let mut request_sel_mime: Option<(u32, String, u64)> = None;
                        if let Some((selection, serial, mimes)) = parse_grab_body(&msg.body)
                            && selection <= MAX_CLIPBOARD_SELECTION
                        {
                            let expected_next =
                                self.next_serials.get(&selection).copied().unwrap_or(0);
                            // Serial tie-break rule (matching QEMU ui/dbus-clipboard.c &
                            // spice-vdagent `do_client_clipboard`):
                            // - first grab after Register is serial 0 (`expected_next == 0`)
                            // - a guest grab reusing a serial already taken by the client
                            //   (`serial < expected_next`) lost the race and is discarded
                            // - any guest grab with `serial >= expected_next` wins and
                            //   advances `next_serial` past it.
                            if serial >= expected_next {
                                debug!(
                                    selection,
                                    guest_serial = serial,
                                    ?mimes,
                                    "qemu dbus clipboard guest->host Grab received"
                                );
                                self.next_serials.insert(selection, serial.wrapping_add(1));
                                let generation = self.bump_generation(selection);
                                self.owners.insert(selection, ClipboardOwner::Guest);
                                self.local_text.remove(&selection);
                                self.local_pngs.remove(&selection);
                                if let Some(mime) = pick_utf8_text_mime(&mimes).or_else(|| {
                                    mimes
                                        .iter()
                                        .find(|mime| mime.eq_ignore_ascii_case(CLIPBOARD_MIME_PNG))
                                        .map(String::as_str)
                                }) {
                                    request_sel_mime =
                                        Some((selection, mime.to_string(), generation));
                                }
                            } else {
                                debug!(
                                    selection,
                                    guest_serial = serial,
                                    expected_next,
                                    "discarded stale/tied qemu clipboard grab"
                                );
                            }
                        }
                        // Reply to QEMU's Grab BEFORE issuing our Request call so a
                        // synchronous GLib caller never deadlocks waiting for Grab's
                        // METHOD_RETURN before servicing Request.
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                        if let Some((selection, mime, generation)) = request_sel_mime {
                            let mut req_body = Vec::new();
                            enc_basic(&mut req_body, &DBusVal::Uint32(selection), 0);
                            enc_string_array(&mut req_body, &[mime.as_str()], 0);
                            let req_serial = {
                                let mut w = self.writer.lock().await;
                                w.call_raw(
                                    DBUS_CLIPBOARD_OBJ,
                                    DBUS_CLIPBOARD_IFACE,
                                    "Request",
                                    "uas",
                                    &req_body,
                                    None,
                                )
                                .await?
                            };
                            self.track_pending_request(req_serial, selection, generation);
                            debug!(
                                req_serial,
                                selection,
                                mime = %mime,
                                "qemu dbus clipboard guest->host Request sent"
                            );
                        }
                    }
                    "Release" => {
                        if msg.body.len() >= 4 {
                            let selection = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                            debug!(
                                selection,
                                "qemu dbus clipboard guest->host Release received"
                            );
                            if self.owners.get(&selection).copied() == Some(ClipboardOwner::Guest) {
                                self.bump_generation(selection);
                                self.owners.insert(selection, ClipboardOwner::None);
                                let ev = ClipboardEvent::Release { selection };
                                if let Some(hub) = self.automation_hub.as_ref() {
                                    hub.record_guest_clipboard(&ev);
                                }
                                let _ = self.to_wayland.send(ev).await;
                            }
                        }
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                    }
                    "Request" => {
                        // QEMU calls Request synchronously (`call_request_sync`) when
                        // guest requests client clipboard text.
                        let parsed = parse_request_call(&msg.body);
                        debug!(
                            request = ?parsed,
                            "qemu dbus clipboard host->guest Request received"
                        );
                        let reply = parsed.and_then(|(selection, mimes)| {
                            if self.owners.get(&selection).copied() != Some(ClipboardOwner::Client)
                            {
                                return None;
                            }
                            if let Some(text) = self.local_text.get(&selection) {
                                let mime = pick_utf8_text_mime(&mimes)?.to_string();
                                return Some((mime, text.clone().into_bytes()));
                            }
                            let png = self.local_pngs.get(&selection)?;
                            let mime = mimes
                                .iter()
                                .find(|mime| mime.eq_ignore_ascii_case(CLIPBOARD_MIME_PNG))?
                                .clone();
                            Some((mime, png.clone()))
                        });
                        let mut w = self.writer.lock().await;
                        if let Some((mime, data)) = reply {
                            let body = encode_request_reply(&mime, &data);
                            w.reply_method_return(msg.serial, "say", &body).await?;
                        } else {
                            w.reply_error(
                                msg.serial,
                                "org.qemu.Display1.Error.Failed",
                                "clipboard empty or unsupported MIME type",
                            )
                            .await?;
                        }
                    }
                    other => {
                        warn!(member = other, "ignoring unknown dbus clipboard method");
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn is_utf8_text_mime(mime: &str) -> bool {
    mime.eq_ignore_ascii_case(CLIPBOARD_MIME_UTF8)
        || mime.eq_ignore_ascii_case("UTF8_STRING")
        || mime.eq_ignore_ascii_case("text/plain")
        || mime.to_ascii_lowercase().starts_with("text/plain;")
}

fn pick_utf8_text_mime(mimes: &[String]) -> Option<&str> {
    for preferred in [CLIPBOARD_MIME_UTF8, "UTF8_STRING", "text/plain"] {
        if let Some(found) = mimes.iter().find(|m| m.eq_ignore_ascii_case(preferred)) {
            return Some(found.as_str());
        }
    }
    mimes
        .iter()
        .find(|m| is_utf8_text_mime(m))
        .map(String::as_str)
}

fn parse_grab_body(body: &[u8]) -> Option<(u32, u32, Vec<String>)> {
    if body.len() < 8 {
        return None;
    }
    let selection = u32::from_le_bytes(body[0..4].try_into().ok()?);
    let serial = u32::from_le_bytes(body[4..8].try_into().ok()?);
    let (mimes, _) = parse_dbus_string_array(body, 8)?;
    Some((selection, serial, mimes))
}

fn parse_request_call(body: &[u8]) -> Option<(u32, Vec<String>)> {
    if body.len() < 4 {
        return None;
    }
    let selection = u32::from_le_bytes(body[0..4].try_into().ok()?);
    let (mimes, _) = parse_dbus_string_array(body, 4)?;
    Some((selection, mimes))
}

fn parse_request_reply(body: &[u8]) -> Option<(String, &[u8])> {
    let (mime, next) = parse_dbus_string(body, 0)?;
    let (data, _) = parse_dbus_byte_array(body, next)?;
    Some((mime, data))
}

fn encode_request_reply(mime: &str, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    enc_basic(&mut body, &DBusVal::Str(mime), 0);
    enc_byte_array(&mut body, data, 0);
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::wire::{DBusConn, unix_socketpair};
    use crate::types::CLIPBOARD_SELECTION_CLIPBOARD;

    #[tokio::test]
    async fn clipboard_client_to_guest_grab_and_sync_request_reply() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (to_wl_tx, _to_wl_rx) = mpsc::channel(8);

        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);
        clip.register().await.unwrap();
        let reg = qemu.read_message().await.unwrap();
        assert_eq!(reg.member, "Register");

        // Wayland user copies UTF-8 text -> client sends Grab(0, serial=0, ["text/plain;charset=utf-8"])
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "HELLO_FROM_HOST".to_string(),
        })
        .await
        .unwrap();
        let grab = qemu.read_message().await.unwrap();
        assert_eq!(grab.member, "Grab");
        assert_eq!(grab.signature, "uuas");
        let (sel, ser, mimes) = parse_grab_body(&grab.body).unwrap();
        assert_eq!(sel, CLIPBOARD_SELECTION_CLIPBOARD);
        assert_eq!(ser, 0);
        assert_eq!(mimes, vec![CLIPBOARD_MIME_UTF8]);

        // QEMU sends Request(0, ["text/plain;charset=utf-8"]) -> client replies ("text/plain;charset=utf-8", b"HELLO_FROM_HOST")
        let mut req_body = Vec::new();
        enc_basic(
            &mut req_body,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_string_array(&mut req_body, &[CLIPBOARD_MIME_UTF8], 0);
        let req_msg = DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: 0,
            serial: 99,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Request".to_string(),
            error_name: String::new(),
            signature: "uas".to_string(),
            body: req_body,
            fds: Vec::new(),
        };
        clip.handle_dbus_message(req_msg).await.unwrap();

        let reply = qemu.read_message().await.unwrap();
        assert_eq!(reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(reply.reply_serial, 99);
        assert_eq!(reply.signature, "say");
        let (mime, data) = parse_request_reply(&reply.body).unwrap();
        assert_eq!(mime, CLIPBOARD_MIME_UTF8);
        assert_eq!(data, b"HELLO_FROM_HOST");
    }

    #[tokio::test]
    async fn clipboard_serial_tie_break_and_guest_to_client_flow() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (to_wl_tx, mut to_wl_rx) = mpsc::channel(8);

        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "CLIENT_WINS".to_string(),
        })
        .await
        .unwrap();
        let _ = qemu.read_message().await.unwrap();

        // Guest sends tied serial=0 -> MUST be discarded (client already took serial=0!).
        let mut tied_body = Vec::new();
        enc_basic(
            &mut tied_body,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut tied_body, &DBusVal::Uint32(0), 0);
        enc_string_array(&mut tied_body, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 10,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uas".to_string(),
            body: tied_body,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(clip.pending_requests.is_empty());

        // Guest sends next serial=1 WITH reply expected -> client MUST send Grab's
        // METHOD_RETURN before issuing Request, and strip trailing NUL from Windows vdagent.
        let mut newer_body = Vec::new();
        enc_basic(
            &mut newer_body,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut newer_body, &DBusVal::Uint32(1), 0);
        enc_string_array(&mut newer_body, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: 0,
            serial: 11,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: newer_body,
            fds: Vec::new(),
        })
        .await
        .unwrap();

        let grab_reply = qemu.read_message().await.unwrap();
        assert_eq!(grab_reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(grab_reply.reply_serial, 11);

        let req = qemu.read_message().await.unwrap();
        assert_eq!(req.member, "Request");
        assert_eq!(req.signature, "uas");

        // Feed QEMU's METHOD_RETURN back with Windows vdagent trailing NUL -> trimmed cleanly!
        let reply_body = encode_request_reply(CLIPBOARD_MIME_UTF8, b"GUEST_COPIED_99\0");
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 50,
            reply_serial: req.serial,
            unix_fds: 0,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: reply_body,
            fds: Vec::new(),
        })
        .await
        .unwrap();

        assert_eq!(
            to_wl_rx.recv().await.unwrap(),
            ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "GUEST_COPIED_99".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn clipboard_reannounces_preboot_client_selection_on_guest_register_reset() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (to_wl_tx, _to_wl_rx) = mpsc::channel(8);

        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);
        // User copies text while guest is still in UEFI boot (before spice-vdagent connects).
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "PREBOOT_CLIP_TEXT".to_string(),
        })
        .await
        .unwrap();
        let _initial_grab = qemu.read_message().await.unwrap();

        // Guest spice-vdagent finishes booting -> QEMU calls Register() to reset serial.
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: 0,
            serial: 77,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Register".to_string(),
            error_name: String::new(),
            signature: String::new(),
            body: Vec::new(),
            fds: Vec::new(),
        })
        .await
        .unwrap();

        // Client replies to Register() AND immediately re-announces Grab(sel=0, serial=0).
        let reg_reply = qemu.read_message().await.unwrap();
        assert_eq!(reg_reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(reg_reply.reply_serial, 77);

        let regrab = qemu.read_message().await.unwrap();
        assert_eq!(regrab.member, "Grab");
        let (sel, ser, mimes) = parse_grab_body(&regrab.body).unwrap();
        assert_eq!(sel, CLIPBOARD_SELECTION_CLIPBOARD);
        assert_eq!(ser, 0);
        assert_eq!(mimes, vec![CLIPBOARD_MIME_UTF8]);
    }

    #[tokio::test]
    async fn clipboard_serial_starts_at_zero_for_guest_first_and_host_next() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (to_wl_tx, _to_wl_rx) = mpsc::channel(8);

        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);
        clip.register().await.unwrap();
        let _ = qemu.read_message().await.unwrap();

        // Guest's very first grab after Register uses serial=0 -> MUST be accepted!
        let mut guest0 = Vec::new();
        enc_basic(
            &mut guest0,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut guest0, &DBusVal::Uint32(0), 0);
        enc_string_array(&mut guest0, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 1,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: guest0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let req = qemu.read_message().await.unwrap();
        assert_eq!(req.member, "Request");

        // Subsequent host grab advances to serial=1 (matching spice-vdagent's next expected serial).
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "HOST_AFTER_GUEST_0".to_string(),
        })
        .await
        .unwrap();
        let host_grab = qemu.read_message().await.unwrap();
        let (_, serial, _) = parse_grab_body(&host_grab.body).unwrap();
        assert_eq!(serial, 1);

        // Next host grab uses serial=2.
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "HOST_2".to_string(),
        })
        .await
        .unwrap();
        let host_grab2 = qemu.read_message().await.unwrap();
        let (_, serial2, _) = parse_grab_body(&host_grab2.body).unwrap();
        assert_eq!(serial2, 2);
    }

    #[tokio::test]
    async fn png_clipboard_roundtrips_bidirectionally_and_enforces_cap() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (to_wl_tx, mut to_wl_rx) = mpsc::channel(8);
        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);
        let png = b"\x89PNG\r\n\x1a\nvalid-test-payload".to_vec();

        clip.handle_wayland_event(ClipboardEvent::GrabPng {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            png: png.clone(),
        })
        .await
        .unwrap();
        let grab = qemu.read_message().await.unwrap();
        let (_, serial, mimes) = parse_grab_body(&grab.body).unwrap();
        assert_eq!(serial, 0);
        assert_eq!(mimes, vec![CLIPBOARD_MIME_PNG]);

        let mut request_body = Vec::new();
        enc_basic(
            &mut request_body,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_string_array(&mut request_body, &[CLIPBOARD_MIME_PNG], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: 0,
            serial: 100,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Request".to_string(),
            error_name: String::new(),
            signature: "uas".to_string(),
            body: request_body,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let reply = qemu.read_message().await.unwrap();
        let (mime, data) = parse_request_reply(&reply.body).unwrap();
        assert_eq!(mime, CLIPBOARD_MIME_PNG);
        assert_eq!(data, png);

        let mut guest_grab = Vec::new();
        enc_basic(
            &mut guest_grab,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut guest_grab, &DBusVal::Uint32(2), 0);
        enc_string_array(&mut guest_grab, &[CLIPBOARD_MIME_PNG], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 101,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: guest_grab,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let request = qemu.read_message().await.unwrap();
        assert_eq!(request.member, "Request");
        let guest_png = b"\x89PNG\r\n\x1a\nguest-png-payload".to_vec();
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 102,
            reply_serial: request.serial,
            unix_fds: 0,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: encode_request_reply(CLIPBOARD_MIME_PNG, &guest_png),
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert_eq!(
            to_wl_rx.recv().await.unwrap(),
            ClipboardEvent::GrabPng {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                png: guest_png,
            }
        );

        let mut oversized_grab = Vec::new();
        enc_basic(
            &mut oversized_grab,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut oversized_grab, &DBusVal::Uint32(3), 0);
        enc_string_array(&mut oversized_grab, &[CLIPBOARD_MIME_PNG], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 103,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: oversized_grab,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let oversized_request = qemu.read_message().await.unwrap();
        let oversized = vec![0x5a; MAX_CLIPBOARD_PNG_BYTES + 1];
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 104,
            reply_serial: oversized_request.serial,
            unix_fds: 0,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: encode_request_reply(CLIPBOARD_MIME_PNG, &oversized),
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(to_wl_rx.try_recv().is_err());
        assert!(
            clip.handle_wayland_event(ClipboardEvent::GrabPng {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                png: oversized,
            })
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn pending_requests_are_capped_and_keep_newest_across_serial_wrap() {
        let (a, _b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let (to_wl_tx, _to_wl_rx) = mpsc::channel(8);
        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);

        // Thousands of guest grabs whose Request replies never arrive.
        let start = u32::MAX - 100; // exercise serial wraparound
        for i in 0..5000u32 {
            clip.track_pending_request(start.wrapping_add(i).max(1), i % 2, u64::from(i));
            assert!(clip.pending_requests.len() <= MAX_PENDING_CLIPBOARD_REQUESTS);
        }
        assert_eq!(clip.pending_requests.len(), MAX_PENDING_CLIPBOARD_REQUESTS);
        // The newest 64 serials survive; the oldest were evicted.
        let newest = start.wrapping_add(4999);
        for back in 0..MAX_PENDING_CLIPBOARD_REQUESTS as u32 {
            assert!(
                clip.pending_requests
                    .contains_key(&newest.wrapping_sub(back))
            );
        }
        assert!(!clip.pending_requests.contains_key(&start));
    }

    #[tokio::test]
    async fn clipboard_generation_discards_late_reply_and_tracks_per_selection_serials() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut qemu = DBusConn::from_authenticated_stream(b);
        let (to_wl_tx, mut to_wl_rx) = mpsc::channel(8);
        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), to_wl_tx);

        // Guest grabs CLIPBOARD with PNG (serial 1) -> issues Request #1.
        let mut grab1 = Vec::new();
        enc_basic(
            &mut grab1,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut grab1, &DBusVal::Uint32(1), 0);
        enc_string_array(&mut grab1, &[CLIPBOARD_MIME_PNG], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 10,
            reply_serial: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: grab1,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let req1 = qemu.read_message().await.unwrap();
        assert_eq!(req1.member, "Request");

        // Guest grabs CLIPBOARD again with text (serial 2) -> supersedes PNG.
        let mut grab2 = Vec::new();
        enc_basic(
            &mut grab2,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut grab2, &DBusVal::Uint32(2), 0);
        enc_string_array(&mut grab2, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 11,
            reply_serial: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: grab2,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let req2 = qemu.read_message().await.unwrap();
        assert_eq!(req2.member, "Request");

        // Late reply for Request #1 (stale PNG) must be discarded.
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 12,
            reply_serial: req1.serial,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: encode_request_reply(CLIPBOARD_MIME_PNG, b"\x89PNG"),
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(to_wl_rx.try_recv().is_err());

        // Current reply for Request #2 (text) is forwarded.
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 13,
            reply_serial: req2.serial,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: encode_request_reply(CLIPBOARD_MIME_UTF8, b"fresh"),
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert_eq!(
            to_wl_rx.try_recv().unwrap(),
            ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text: "fresh".to_string(),
            }
        );

        // PRIMARY has an independent serial counter (starting at 0), so guest
        // serial 1 on PRIMARY is accepted even though CLIPBOARD is at serial 2.
        let mut grab_primary = Vec::new();
        enc_basic(&mut grab_primary, &DBusVal::Uint32(1), 0);
        enc_basic(&mut grab_primary, &DBusVal::Uint32(1), 0);
        enc_string_array(&mut grab_primary, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 14,
            reply_serial: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: grab_primary,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let req_primary = qemu.read_message().await.unwrap();
        assert_eq!(req_primary.member, "Request");
    }

    #[tokio::test]
    async fn dbus_clipboard_rejects_bad_selection_bad_iface_oversize_text_and_bad_png() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (_r, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let _qemu = DBusConn::from_authenticated_stream(b);
        let (tx, mut rx) = mpsc::channel(4);
        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), tx);

        // Out-of-range selection (> 2) is ignored and does not pollute maps.
        let mut bad_grab = Vec::new();
        enc_basic(&mut bad_grab, &DBusVal::Uint32(99), 0);
        enc_basic(&mut bad_grab, &DBusVal::Uint32(1), 0);
        enc_string_array(&mut bad_grab, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 20,
            reply_serial: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: bad_grab,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(!clip.owners.contains_key(&99));

        // Mismatched interface with matching path must be ignored (`||` filter).
        let mut wrong_iface_grab = Vec::new();
        enc_basic(&mut wrong_iface_grab, &DBusVal::Uint32(0), 0);
        enc_basic(&mut wrong_iface_grab, &DBusVal::Uint32(1), 0);
        enc_string_array(&mut wrong_iface_grab, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 21,
            reply_serial: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: "org.evil.WrongInterface".to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uuas".to_string(),
            body: wrong_iface_grab,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(!clip.owners.contains_key(&0));

        // Invalid PNG magic is dropped on Request reply.
        clip.owners.insert(0, ClipboardOwner::Guest);
        clip.selection_gen.insert(0, 1);
        clip.pending_requests.insert(50, (0, 1));
        let mut bad_png_reply = Vec::new();
        enc_basic(&mut bad_png_reply, &DBusVal::Str(CLIPBOARD_MIME_PNG), 0);
        enc_byte_array(&mut bad_png_reply, b"NOT_PNG_BYTES", 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 51,
            reply_serial: 50,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: bad_png_reply,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn dbus_clipboard_records_guest_text_png_and_release_into_automation_hub() {
        let (a, b) = tokio::net::UnixStream::pair().unwrap();
        let (_r, writer) = DBusConn::from_authenticated_stream(a).into_split();
        let _qemu = DBusConn::from_authenticated_stream(b);
        let (tx, mut rx) = mpsc::channel(4);
        let hub = Arc::new(FrameSnapshotHub::new());
        let mut clip = DBusClipboard::new(Arc::new(Mutex::new(writer)), tx)
            .with_automation_hub(Some(Arc::clone(&hub)));

        // 1. Guest UTF-8 text reply is recorded in FrameSnapshotHub and forwarded to Wayland.
        clip.owners.insert(0, ClipboardOwner::Guest);
        clip.selection_gen.insert(0, 1);
        clip.pending_requests.insert(10, (0, 1));
        let mut text_reply = Vec::new();
        enc_basic(&mut text_reply, &DBusVal::Str(CLIPBOARD_MIME_UTF8), 0);
        enc_byte_array(&mut text_reply, b"WIN11-E2E-CLIP\0", 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 11,
            reply_serial: 10,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: text_reply,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let snap1 = hub.clipboard_snapshot();
        assert_eq!(snap1.text.as_deref(), Some("WIN11-E2E-CLIP"));
        assert_eq!(snap1.seq, 1);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClipboardEvent::Grab { selection: 0, text }) if text == "WIN11-E2E-CLIP"
        ));

        // 2. Guest PNG reply is recorded in FrameSnapshotHub.
        clip.pending_requests.insert(12, (0, 1));
        let mut png_bytes = PNG_MAGIC.to_vec();
        png_bytes.extend_from_slice(&[0x00, 0x01, 0x02, 0x03]);
        let mut png_reply = Vec::new();
        enc_basic(&mut png_reply, &DBusVal::Str(CLIPBOARD_MIME_PNG), 0);
        enc_byte_array(&mut png_reply, &png_bytes, 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 13,
            reply_serial: 12,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: "say".to_string(),
            body: png_reply,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let snap2 = hub.clipboard_snapshot();
        assert_eq!(snap2.png.as_deref(), Some(png_bytes.as_slice()));
        assert_eq!(snap2.text, None);
        assert_eq!(snap2.seq, 2);
        assert!(matches!(rx.try_recv(), Ok(ClipboardEvent::GrabPng { .. })));

        // 3. Guest Release clears FrameSnapshotHub clipboard state.
        let mut rel_body = Vec::new();
        enc_basic(&mut rel_body, &DBusVal::Uint32(0), 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 14,
            reply_serial: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Release".to_string(),
            error_name: String::new(),
            signature: "u".to_string(),
            body: rel_body,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        let snap3 = hub.clipboard_snapshot();
        assert_eq!(snap3.text, None);
        assert_eq!(snap3.png, None);
        assert_eq!(snap3.seq, 3);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClipboardEvent::Release { selection: 0 })
        ));
    }

    #[tokio::test]
    async fn register_reply_and_error_tracking_and_reply_expected_calls() {
        let (peer_stream, client_stream) = tokio::net::UnixStream::pair().unwrap();
        let mut peer = DBusConn::from_authenticated_stream(peer_stream);
        let client = DBusConn::from_authenticated_stream(client_stream);
        let (_client_reader, client_writer) = client.into_split();
        let writer = Arc::new(Mutex::new(client_writer));
        let (tx, _rx) = mpsc::channel(8);

        let mut clip = DBusClipboard::new(Arc::clone(&writer), tx);
        clip.register().await.unwrap();
        let reg_msg = peer.read_message().await.unwrap();
        assert_eq!(reg_msg.member, "Register");
        assert_eq!(reg_msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED, 0);
        assert!(!clip.is_registered());
        assert!(!clip.registration_failed());

        // METHOD_RETURN marks registration active.
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_RETURN,
            flags: 0,
            serial: 50,
            reply_serial: reg_msg.serial,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: String::new(),
            signature: String::new(),
            body: Vec::new(),
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(clip.is_registered());
        assert!(!clip.registration_failed());

        // Grab and Release are reply-expected so QEMU errors are surfaced.
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: 0,
            text: "hello".into(),
        })
        .await
        .unwrap();
        let grab_msg = peer.read_message().await.unwrap();
        assert_eq!(grab_msg.member, "Grab");
        assert_eq!(grab_msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED, 0);
        assert_eq!(clip.pending_calls.get(&grab_msg.serial), Some(&"Grab"));

        clip.handle_wayland_event(ClipboardEvent::Release { selection: 0 })
            .await
            .unwrap();
        let rel_msg = peer.read_message().await.unwrap();
        assert_eq!(rel_msg.member, "Release");
        assert_eq!(rel_msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED, 0);
        assert_eq!(clip.pending_calls.get(&rel_msg.serial), Some(&"Release"));

        // Error reply on Grab clears its pending call entry cleanly.
        let mut err_body = Vec::new();
        enc_basic(&mut err_body, &DBusVal::Str("Unregistered caller"), 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_ERROR,
            flags: 0,
            serial: 51,
            reply_serial: grab_msg.serial,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: "org.qemu.Display1.Error.Failed".to_string(),
            signature: "s".to_string(),
            body: err_body.clone(),
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(!clip.pending_calls.contains_key(&grab_msg.serial));
        assert!(!clip.registration_failed());

        // Register error sets registration_failed() and silences further sends.
        clip.register().await.unwrap();
        let reg_msg2 = peer.read_message().await.unwrap();
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_ERROR,
            flags: 0,
            serial: 52,
            reply_serial: reg_msg2.serial,
            path: String::new(),
            iface: String::new(),
            member: String::new(),
            error_name: "org.freedesktop.DBus.Error.UnknownObject".to_string(),
            signature: "s".to_string(),
            body: err_body,
            unix_fds: 0,
            fds: Vec::new(),
        })
        .await
        .unwrap();
        assert!(clip.registration_failed());
        assert!(!clip.is_registered());
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: 0,
            text: "ignored-after-reject".into(),
        })
        .await
        .unwrap();
        assert!(clip.pending_calls.is_empty());
    }
}
