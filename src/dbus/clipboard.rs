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
//!   UTF-8 text (`text/plain;charset=utf-8`).

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, mpsc};
use tracing::{debug, warn};

use crate::dbus::wire::{
    DBUS_FLAG_NO_REPLY_EXPECTED, DBUS_TYPE_ERROR, DBUS_TYPE_METHOD_CALL, DBUS_TYPE_METHOD_RETURN,
    DBusMessage, DBusVal, DBusWriter, enc_basic, enc_byte_array, enc_string_array,
    encode_get_all_interfaces_reply, parse_dbus_byte_array, parse_dbus_string,
    parse_dbus_string_array,
};
use crate::types::{CLIPBOARD_MIME_UTF8, ClipboardEvent};

pub const DBUS_CLIPBOARD_OBJ: &str = "/org/qemu/Display1/Clipboard";
pub const DBUS_CLIPBOARD_IFACE: &str = "org.qemu.Display1.Clipboard";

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
    serial: u32,
    owners: HashMap<u32, ClipboardOwner>,
    local_text: HashMap<u32, String>,
    /// Maps outgoing `Request` D-Bus call serial -> selection ID.
    pending_requests: HashMap<u32, u32>,
}

impl DBusClipboard {
    pub fn new(writer: Arc<Mutex<DBusWriter>>, to_wayland: mpsc::Sender<ClipboardEvent>) -> Self {
        Self {
            writer,
            to_wayland,
            serial: 0,
            owners: HashMap::new(),
            local_text: HashMap::new(),
            pending_requests: HashMap::new(),
        }
    }

    /// Registers this client on `/org/qemu/Display1/Clipboard` and resets serial to 0.
    pub async fn register(&mut self) -> Result<(), String> {
        self.serial = 0;
        self.owners.clear();
        self.pending_requests.clear();
        let mut w = self.writer.lock().await;
        w.call(
            DBUS_CLIPBOARD_OBJ,
            DBUS_CLIPBOARD_IFACE,
            "Register",
            "",
            &[],
            None,
        )
        .await?;
        Ok(())
    }

    /// Handles an outgoing clipboard event from Wayland (`ext_data_control` /
    /// `zwlr_data_control`) and forwards `Grab`/`Release` to QEMU.
    pub async fn handle_wayland_event(&mut self, ev: ClipboardEvent) -> Result<(), String> {
        match ev {
            ClipboardEvent::Grab { selection, text } => {
                self.serial = self.serial.saturating_add(1);
                let serial = self.serial;
                self.owners.insert(selection, ClipboardOwner::Client);
                self.local_text.insert(selection, text);

                let mut body = Vec::new();
                enc_basic(&mut body, &DBusVal::Uint32(selection), 0);
                enc_basic(&mut body, &DBusVal::Uint32(serial), 0);
                enc_string_array(&mut body, &[CLIPBOARD_MIME_UTF8], 0);

                let mut w = self.writer.lock().await;
                w.call_no_reply_raw(
                    DBUS_CLIPBOARD_OBJ,
                    DBUS_CLIPBOARD_IFACE,
                    "Grab",
                    "uas",
                    &body,
                )
                .await
            }
            ClipboardEvent::Release { selection } => {
                if self.owners.get(&selection).copied() != Some(ClipboardOwner::Client) {
                    return Ok(());
                }
                self.owners.insert(selection, ClipboardOwner::None);
                self.local_text.remove(&selection);
                let mut w = self.writer.lock().await;
                w.call_no_reply(
                    DBUS_CLIPBOARD_OBJ,
                    DBUS_CLIPBOARD_IFACE,
                    "Release",
                    "u",
                    &[DBusVal::Uint32(selection)],
                )
                .await
            }
        }
    }

    /// Handles one incoming message on the main `client` p2p D-Bus connection.
    pub async fn handle_dbus_message(&mut self, msg: DBusMessage) -> Result<(), String> {
        match msg.msg_type {
            DBUS_TYPE_METHOD_RETURN => {
                if let Some(selection) = self.pending_requests.remove(&msg.reply_serial)
                    && let Some((mime, data)) = parse_request_reply(&msg.body)
                    && mime == CLIPBOARD_MIME_UTF8
                    && let Ok(text) = String::from_utf8(data.to_vec())
                {
                    let _ = self
                        .to_wayland
                        .send(ClipboardEvent::Grab { selection, text })
                        .await;
                }
            }
            DBUS_TYPE_ERROR => {
                if self.pending_requests.remove(&msg.reply_serial).is_some() {
                    debug!(
                        error_name = %msg.error_name,
                        "qemu clipboard request returned error"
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
                if msg.iface != DBUS_CLIPBOARD_IFACE && msg.path != DBUS_CLIPBOARD_OBJ {
                    return Ok(());
                }
                match msg.member.as_str() {
                    "Register" => {
                        self.serial = 0;
                        self.owners.clear();
                        self.pending_requests.clear();
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                    }
                    "Unregister" => {
                        self.owners.clear();
                        self.pending_requests.clear();
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                    }
                    "Grab" => {
                        if let Some((selection, serial, mimes)) = parse_grab_body(&msg.body) {
                            let cur_owner = self
                                .owners
                                .get(&selection)
                                .copied()
                                .unwrap_or(ClipboardOwner::None);
                            // Serial tie-break rule (ui/dbus-display1.xml):
                            // - lower serial is discarded
                            // - equal serial favors client over guest
                            let accept = serial > self.serial
                                || (serial == self.serial && cur_owner != ClipboardOwner::Client);
                            if accept {
                                self.serial = serial;
                                self.owners.insert(selection, ClipboardOwner::Guest);
                                self.local_text.remove(&selection);
                                if mimes.iter().any(|m| m == CLIPBOARD_MIME_UTF8) {
                                    let mut req_body = Vec::new();
                                    enc_basic(&mut req_body, &DBusVal::Uint32(selection), 0);
                                    enc_string_array(&mut req_body, &[CLIPBOARD_MIME_UTF8], 0);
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
                                    self.pending_requests.insert(req_serial, selection);
                                }
                            } else {
                                debug!(
                                    selection,
                                    guest_serial = serial,
                                    our_serial = self.serial,
                                    "discarded stale/tied qemu clipboard grab"
                                );
                            }
                        }
                        if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                            let mut w = self.writer.lock().await;
                            w.reply_method_return(msg.serial, "", &[]).await?;
                        }
                    }
                    "Release" => {
                        if msg.body.len() >= 4 {
                            let selection = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                            if self.owners.get(&selection).copied() == Some(ClipboardOwner::Guest) {
                                self.owners.insert(selection, ClipboardOwner::None);
                                let _ = self
                                    .to_wayland
                                    .send(ClipboardEvent::Release { selection })
                                    .await;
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
                        let reply = parse_request_call(&msg.body).and_then(|(selection, mimes)| {
                            if self.owners.get(&selection).copied() != Some(ClipboardOwner::Client)
                            {
                                return None;
                            }
                            if !mimes.iter().any(|m| m == CLIPBOARD_MIME_UTF8) {
                                return None;
                            }
                            self.local_text.get(&selection).cloned()
                        });
                        let mut w = self.writer.lock().await;
                        if let Some(text) = reply {
                            let body = encode_request_reply(CLIPBOARD_MIME_UTF8, text.as_bytes());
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

        // Wayland user copies UTF-8 text -> client sends Grab(0, serial=1, ["text/plain;charset=utf-8"])
        clip.handle_wayland_event(ClipboardEvent::Grab {
            selection: CLIPBOARD_SELECTION_CLIPBOARD,
            text: "HELLO_FROM_HOST".to_string(),
        })
        .await
        .unwrap();
        let grab = qemu.read_message().await.unwrap();
        assert_eq!(grab.member, "Grab");
        let (sel, ser, mimes) = parse_grab_body(&grab.body).unwrap();
        assert_eq!(sel, CLIPBOARD_SELECTION_CLIPBOARD);
        assert_eq!(ser, 1);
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

        // Guest sends tied serial=1 -> MUST be discarded (client wins ties!).
        let mut tied_body = Vec::new();
        enc_basic(
            &mut tied_body,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut tied_body, &DBusVal::Uint32(1), 0);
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

        // Guest sends newer serial=2 -> client accepts and sends Request!
        let mut newer_body = Vec::new();
        enc_basic(
            &mut newer_body,
            &DBusVal::Uint32(CLIPBOARD_SELECTION_CLIPBOARD),
            0,
        );
        enc_basic(&mut newer_body, &DBusVal::Uint32(2), 0);
        enc_string_array(&mut newer_body, &[CLIPBOARD_MIME_UTF8], 0);
        clip.handle_dbus_message(DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 11,
            reply_serial: 0,
            unix_fds: 0,
            path: DBUS_CLIPBOARD_OBJ.to_string(),
            iface: DBUS_CLIPBOARD_IFACE.to_string(),
            member: "Grab".to_string(),
            error_name: String::new(),
            signature: "uas".to_string(),
            body: newer_body,
            fds: Vec::new(),
        })
        .await
        .unwrap();

        let req = qemu.read_message().await.unwrap();
        assert_eq!(req.member, "Request");

        // Feed QEMU's METHOD_RETURN back into clip -> emits ClipboardEvent::Grab to Wayland!
        let reply_body = encode_request_reply(CLIPBOARD_MIME_UTF8, b"GUEST_COPIED_99");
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
}
