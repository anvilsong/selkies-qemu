//! Native QEMU D-Bus `org.qemu.Display1.Chardev` discovery & `org.qemu.usbredir`
//! stream handover.
//!
//! When QEMU is launched with `-chardev dbus,id=<id>,name=org.qemu.usbredir`
//! (or a suffixed name such as `org.qemu.usbredir.hid`,
//! `org.qemu.usbredir.gamepad`, or `org.qemu.usbredir.webcam`), QEMU exports
//! `/org/qemu/Display1/Chardev_<id>` under the D-Bus `ObjectManager` at
//! `/org/qemu/Display1`.
//!
//! This module discovers those chardev objects via
//! `org.freedesktop.DBus.ObjectManager.GetManagedObjects()`, hands over a local
//! Unix socketpair FD via `org.qemu.Display1.Chardev.Register(h)`, and passes
//! the local end directly into [`crate::usbredir::run_stream_session`] with
//! zero extra host Unix sockets on disk.

use std::os::fd::AsFd;
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::config::{UsbProfileOverrides, UsbRedirDevice};
use crate::dbus::wire::{
    DBUS_TYPE_ERROR, DBUS_TYPE_METHOD_RETURN, DBusConn, DBusVal, align, parse_dbus_string,
    unix_socketpair_handover,
};
use crate::usbredir::{RumbleState, UsbRedirRuntime, build_device_runtime, run_stream_session};

/// Root object path implementing `org.freedesktop.DBus.ObjectManager` in QEMU.
pub const DBUS_DISPLAY_ROOT_OBJ: &str = "/org/qemu/Display1";
/// Standard D-Bus `ObjectManager` interface name.
pub const DBUS_OBJECT_MANAGER_IFACE: &str = "org.freedesktop.DBus.ObjectManager";
/// QEMU D-Bus character device interface name.
pub const DBUS_CHARDEV_IFACE: &str = "org.qemu.Display1.Chardev";
/// Prefix used by QEMU for exported chardev object paths.
pub const DBUS_CHARDEV_OBJ_PREFIX: &str = "/org/qemu/Display1/Chardev_";
/// QEMU `org.qemu.usbredir` chardev FQDN prefix.
pub const DBUS_USBREDIR_NAME_PREFIX: &str = "org.qemu.usbredir";
/// QEMU `org.qemu.console.serial` chardev FQDN prefix (ISA UART / COM1).
pub const DBUS_SERIAL_CONSOLE_PREFIX: &str = "org.qemu.console.serial";
/// QEMU `org.qemu.console.hvc` chardev FQDN prefix (virtio-console / hvc).
pub const DBUS_HVC_CONSOLE_PREFIX: &str = "org.qemu.console.hvc";
/// QEMU SPICE `vdagent` virtio-serial chardev FQDN (`com.redhat.spice.0`).
pub const DBUS_SPICE_VDAGENT_CHARDEV_NAME: &str = "com.redhat.spice.0";

/// Maximum nesting depth permitted when skipping unknown D-Bus variant values.
const MAX_VARIANT_DEPTH: usize = 16;

/// Metadata for one `org.qemu.Display1.Chardev` object returned by
/// `GetManagedObjects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DBusChardevInfo {
    /// Full D-Bus object path (e.g. `/org/qemu/Display1/Chardev_usbr0`).
    pub object_path: String,
    /// QEMU chardev `id` extracted from `Chardev_<id>` (empty if non-standard).
    pub id: String,
    /// `Name` property (FQDN such as `org.qemu.usbredir` or `org.qemu.usbredir.webcam`).
    pub name: String,
    /// `FEOpened` property (whether the QEMU frontend is attached; defaults to `true`).
    pub fe_opened: bool,
    /// `Echo` property (defaults to `false`).
    pub echo: bool,
    /// `Owner` property (non-empty when another D-Bus client already owns the stream).
    pub owner: String,
}

/// Returns `true` when `name` identifies a QEMU `usbredir` D-Bus chardev
/// (`org.qemu.usbredir` or `org.qemu.usbredir.<kind>`).
pub fn is_usbredir_chardev(name: &str) -> bool {
    name == DBUS_USBREDIR_NAME_PREFIX
        || name
            .strip_prefix(DBUS_USBREDIR_NAME_PREFIX)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Returns `true` when `name` identifies a QEMU serial or virtio-console D-Bus
/// chardev (`org.qemu.console.serial.*` or `org.qemu.console.hvc.*`).
pub fn is_serial_console_chardev(name: &str) -> bool {
    name == DBUS_SERIAL_CONSOLE_PREFIX
        || name
            .strip_prefix(DBUS_SERIAL_CONSOLE_PREFIX)
            .is_some_and(|rest| rest.starts_with('.'))
        || name == DBUS_HVC_CONSOLE_PREFIX
        || name
            .strip_prefix(DBUS_HVC_CONSOLE_PREFIX)
            .is_some_and(|rest| rest.starts_with('.'))
}

/// Returns `true` when `name` identifies the QEMU SPICE `vdagent` virtio-serial
/// D-Bus chardev (`com.redhat.spice.0`).
pub fn is_spice_vdagent_chardev(name: &str) -> bool {
    name == DBUS_SPICE_VDAGENT_CHARDEV_NAME
}

/// Selects the first unowned SPICE `vdagent` (`com.redhat.spice.0`) chardev
/// from `chardevs`, if present.
pub fn select_spice_vdagent_chardev(chardevs: &[DBusChardevInfo]) -> Option<&DBusChardevInfo> {
    chardevs
        .iter()
        .find(|c| is_spice_vdagent_chardev(&c.name) && c.owner.is_empty())
}

/// Selects the highest-priority unowned serial/hvc chardev from `chardevs`,
/// preferring `org.qemu.console.serial.0`, then any `org.qemu.console.serial.*`,
/// then any `org.qemu.console.hvc.*`.
pub fn select_serial_console_chardev(chardevs: &[DBusChardevInfo]) -> Option<&DBusChardevInfo> {
    let eligible = |c: &&DBusChardevInfo| is_serial_console_chardev(&c.name) && c.owner.is_empty();
    chardevs
        .iter()
        .find(|c| eligible(c) && c.name == "org.qemu.console.serial.0")
        .or_else(|| {
            chardevs
                .iter()
                .find(|c| eligible(c) && c.name.starts_with(DBUS_SERIAL_CONSOLE_PREFIX))
        })
        .or_else(|| chardevs.iter().find(eligible))
}

/// Infers which virtual [`UsbRedirDevice`] profile to attach to a discovered
/// `org.qemu.usbredir` chardev.
///
/// Precedence:
/// 1. Explicit `Name` suffix after `org.qemu.usbredir.` (e.g. `.webcam`, `.gamepad`, `.hid`).
/// 2. Semantic hint in the QEMU chardev `id` (e.g. `usbr_cam`, `usbr_pad`, `usbr_hid`).
/// 3. Caller-provided `default_device` (typically `cfg.usbredir_device`).
pub fn infer_usbredir_device(
    info: &DBusChardevInfo,
    default_device: UsbRedirDevice,
) -> UsbRedirDevice {
    if let Some(suffix) = info
        .name
        .strip_prefix(DBUS_USBREDIR_NAME_PREFIX)
        .and_then(|rest| rest.strip_prefix('.'))
    {
        if let Ok(kind) = UsbRedirDevice::parse(suffix) {
            return kind;
        }
        if let Some(kind) = match_device_hint(suffix) {
            return kind;
        }
    }
    if let Some(kind) = match_device_hint(&info.id) {
        return kind;
    }
    default_device
}

fn match_device_hint(raw: &str) -> Option<UsbRedirDevice> {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("webcam") || lower.contains("uvc") || lower.contains("cam") {
        return Some(UsbRedirDevice::Webcam);
    }
    if lower.contains("gamepad") || lower.contains("ds4") || lower.contains("pad") {
        return Some(UsbRedirDevice::Gamepad);
    }
    if lower.contains("hid") || lower.contains("composite") || lower.contains("input") {
        return Some(UsbRedirDevice::HidComposite);
    }
    if lower.contains("tablet") {
        return Some(UsbRedirDevice::Tablet);
    }
    if lower.contains("keyboard") || lower.contains("kbd") {
        return Some(UsbRedirDevice::Keyboard);
    }
    if lower.contains("mouse") {
        return Some(UsbRedirDevice::Mouse);
    }
    if lower == "all" {
        return Some(UsbRedirDevice::All);
    }
    None
}

/// Parses a D-Bus `ObjectManager.GetManagedObjects` reply body (`a{oa{sa{sv}}}`)
/// and extracts every `org.qemu.Display1.Chardev` object.
pub fn parse_managed_chardevs(body: &[u8]) -> Result<Vec<DBusChardevInfo>, String> {
    let (mut off, outer_end) = read_array_bounds(body, 0, 8)?;
    let mut out = Vec::new();

    while off < outer_end {
        off = align(off, 8);
        if off >= outer_end {
            break;
        }
        let (object_path, next) = parse_dbus_string(body, off)
            .ok_or_else(|| "truncated object path in GetManagedObjects".to_string())?;
        off = next;

        let (mut iface_off, iface_end) = read_array_bounds(body, off, 8)?;
        if iface_end > outer_end {
            return Err("interface dictionary exceeds GetManagedObjects bounds".to_string());
        }
        while iface_off < iface_end {
            iface_off = align(iface_off, 8);
            if iface_off >= iface_end {
                break;
            }
            let (iface_name, next) = parse_dbus_string(body, iface_off)
                .ok_or_else(|| "truncated interface name in GetManagedObjects".to_string())?;
            iface_off = next;

            let (mut prop_off, prop_end) = read_array_bounds(body, iface_off, 8)?;
            if prop_end > iface_end {
                return Err("property dictionary exceeds interface bounds".to_string());
            }

            if iface_name == DBUS_CHARDEV_IFACE {
                let mut name = String::new();
                let mut fe_opened = true;
                let mut echo = false;
                let mut owner = String::new();

                while prop_off < prop_end {
                    prop_off = align(prop_off, 8);
                    if prop_off >= prop_end {
                        break;
                    }
                    let (prop_name, next) = parse_dbus_string(body, prop_off)
                        .ok_or_else(|| "truncated property name in Chardev dict".to_string())?;
                    prop_off = next;

                    let (sig, next) = parse_dbus_signature(body, prop_off)?;
                    prop_off = next;

                    match (prop_name.as_str(), sig.as_str()) {
                        ("Name", "s") => {
                            let (val, next) = parse_dbus_string(body, prop_off)
                                .ok_or_else(|| "truncated Chardev.Name string".to_string())?;
                            name = val;
                            prop_off = next;
                        }
                        ("Owner", "s") => {
                            let (val, next) = parse_dbus_string(body, prop_off)
                                .ok_or_else(|| "truncated Chardev.Owner string".to_string())?;
                            owner = val;
                            prop_off = next;
                        }
                        ("FEOpened", "b") => {
                            let (val, next) = read_u32_le(body, prop_off)?;
                            fe_opened = val != 0;
                            prop_off = next;
                        }
                        ("Echo", "b") => {
                            let (val, next) = read_u32_le(body, prop_off)?;
                            echo = val != 0;
                            prop_off = next;
                        }
                        _ => {
                            prop_off = skip_dbus_value(body, prop_off, &sig, 0)?;
                        }
                    }
                    if prop_off > prop_end {
                        return Err("property value exceeds Chardev dict bounds".to_string());
                    }
                }

                let id = object_path
                    .strip_prefix(DBUS_CHARDEV_OBJ_PREFIX)
                    .unwrap_or("")
                    .to_string();
                out.push(DBusChardevInfo {
                    object_path: object_path.clone(),
                    id,
                    name,
                    fe_opened,
                    echo,
                    owner,
                });
            }

            iface_off = prop_end;
        }
        off = iface_end;
    }

    Ok(out)
}

/// Queries `/org/qemu/Display1` via `ObjectManager.GetManagedObjects` and
/// returns all discovered `org.qemu.Display1.Chardev` objects.
pub async fn discover_managed_chardevs(
    client: &mut DBusConn,
    call_timeout: Duration,
) -> Result<Vec<DBusChardevInfo>, String> {
    let serial = client
        .call(
            DBUS_DISPLAY_ROOT_OBJ,
            DBUS_OBJECT_MANAGER_IFACE,
            "GetManagedObjects",
            "",
            &[],
            None,
        )
        .await?;

    let msg = timeout(call_timeout, async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<_, String>(msg);
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for GetManagedObjects reply".to_string())??;

    if msg.msg_type == DBUS_TYPE_ERROR {
        return Err(format!(
            "GetManagedObjects returned D-Bus error: {}",
            msg.error_name
        ));
    }
    if msg.msg_type != DBUS_TYPE_METHOD_RETURN {
        return Err(format!(
            "unexpected D-Bus reply type {} for GetManagedObjects",
            msg.msg_type
        ));
    }

    parse_managed_chardevs(&msg.body)
}

/// Queries `/org/qemu/Display1` via `ObjectManager.GetManagedObjects` and
/// returns all discovered `org.qemu.usbredir` chardevs.
pub async fn discover_usbredir_chardevs(
    client: &mut DBusConn,
    call_timeout: Duration,
) -> Result<Vec<DBusChardevInfo>, String> {
    let all = discover_managed_chardevs(client, call_timeout).await?;
    Ok(all
        .into_iter()
        .filter(|c| is_usbredir_chardev(&c.name))
        .collect())
}

/// Queries `/org/qemu/Display1` via `ObjectManager.GetManagedObjects` and
/// returns all discovered `org.qemu.console.serial.*` / `org.qemu.console.hvc.*`
/// chardevs.
pub async fn discover_serial_console_chardevs(
    client: &mut DBusConn,
    call_timeout: Duration,
) -> Result<Vec<DBusChardevInfo>, String> {
    let all = discover_managed_chardevs(client, call_timeout).await?;
    Ok(all
        .into_iter()
        .filter(|c| is_serial_console_chardev(&c.name))
        .collect())
}

/// Sends a serial line break to a QEMU D-Bus chardev via
/// `org.qemu.Display1.Chardev.SendBreak()`.
pub async fn send_chardev_break(
    client: &mut DBusConn,
    object_path: &str,
    call_timeout: Duration,
) -> Result<(), String> {
    let serial = client
        .call(object_path, DBUS_CHARDEV_IFACE, "SendBreak", "", &[], None)
        .await?;
    let reply = timeout(call_timeout, async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<_, String>(msg);
            }
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for Chardev.SendBreak reply on {object_path}"))??;
    if reply.msg_type == DBUS_TYPE_ERROR {
        return Err(format!(
            "Chardev.SendBreak({object_path}) returned D-Bus error: {}",
            reply.error_name
        ));
    }
    if reply.msg_type != DBUS_TYPE_METHOD_RETURN {
        return Err(format!(
            "unexpected D-Bus reply type {} for Chardev.SendBreak({object_path})",
            reply.msg_type
        ));
    }
    Ok(())
}

/// Creates a Unix socketpair, hands the peer end to QEMU via
/// `org.qemu.Display1.Chardev.Register(h)`, awaits the D-Bus `METHOD_RETURN`
/// reply (proving QEMU accepted the FD via `recvmsg`), and returns the local
/// stream.
pub async fn register_chardev_stream(
    client: &mut DBusConn,
    object_path: &str,
    call_timeout: Duration,
) -> Result<UnixStream, String> {
    let (local_stream, peer_fd) = unix_socketpair_handover()?;
    let serial = client
        .call(
            object_path,
            DBUS_CHARDEV_IFACE,
            "Register",
            "h",
            &[DBusVal::UnixFd(0)],
            Some(peer_fd.as_fd()),
        )
        .await?;

    let reply = timeout(call_timeout, async {
        loop {
            let msg = client.read_message().await?;
            if msg.reply_serial == serial {
                return Ok::<_, String>(msg);
            }
        }
    })
    .await
    .map_err(|_| format!("timed out waiting for Chardev.Register reply on {object_path}"))??;

    // Peer has already called `recvmsg` and replied; drop our local copy so
    // EOF propagates cleanly if QEMU closes its end.
    drop(peer_fd);

    if reply.msg_type == DBUS_TYPE_ERROR {
        return Err(format!(
            "Chardev.Register({object_path}) returned D-Bus error: {}",
            reply.error_name
        ));
    }
    if reply.msg_type != DBUS_TYPE_METHOD_RETURN {
        return Err(format!(
            "unexpected D-Bus reply type {} for Chardev.Register({object_path})",
            reply.msg_type
        ));
    }
    Ok(local_stream)
}

/// Registers every eligible discovered `org.qemu.usbredir` chardev over `client`
/// and spawns its [`crate::usbredir::run_stream_session`] task inside `runtime`.
///
/// Any USB function already provided by an explicit `USBREDIR_SOCKET` entry in
/// `runtime` (or an already-owned chardev) is skipped without error so existing
/// `USBREDIR_*_SOCKET` configurations remain 100% preserved.
#[allow(clippy::too_many_arguments)]
pub async fn attach_usbredir_chardevs_into(
    chardevs: &[DBusChardevInfo],
    client: &mut DBusConn,
    call_timeout: Duration,
    default_device: UsbRedirDevice,
    profile: &UsbProfileOverrides,
    rumble_tx: Option<mpsc::Sender<RumbleState>>,
    shutdown: watch::Receiver<bool>,
    runtime: &mut UsbRedirRuntime,
) -> usize {
    let mut attached = 0usize;
    for info in chardevs {
        if !is_usbredir_chardev(&info.name) {
            continue;
        }
        if !info.owner.is_empty() {
            debug!(
                object_path = %info.object_path,
                name = %info.name,
                owner = %info.owner,
                "skipping D-Bus usbredir chardev already owned by another client"
            );
            continue;
        }
        let device = infer_usbredir_device(info, default_device);
        if runtime.has_function_conflict(device) {
            debug!(
                object_path = %info.object_path,
                name = %info.name,
                device = %device,
                "skipping D-Bus usbredir chardev: function already configured"
            );
            continue;
        }
        match register_chardev_stream(client, &info.object_path, call_timeout).await {
            Ok(stream) => {
                let rt = build_device_runtime(device, profile, rumble_tx.clone(), runtime);
                let label = format!("{} ({})", info.object_path, info.name);
                let mut sd = shutdown.clone();
                info!(
                    object_path = %info.object_path,
                    name = %info.name,
                    device = %device,
                    fe_opened = info.fe_opened,
                    "registered native QEMU D-Bus usbredir chardev"
                );
                runtime.tasks.push(tokio::spawn(async move {
                    let _ = run_stream_session(stream, rt, &label, &mut sd).await;
                }));
                attached += 1;
            }
            Err(err) => {
                warn!(
                    object_path = %info.object_path,
                    name = %info.name,
                    err = %err,
                    "failed to register QEMU D-Bus usbredir chardev"
                );
            }
        }
    }
    attached
}

// ---------------------------------------------------------------------------
// D-Bus wire helpers for `GetManagedObjects` (`a{oa{sa{sv}}}`)
// ---------------------------------------------------------------------------

fn read_u32_le(body: &[u8], off: usize) -> Result<(u32, usize), String> {
    let off = align(off, 4);
    let bytes: [u8; 4] = body
        .get(off..off + 4)
        .ok_or_else(|| "truncated u32 in D-Bus body".to_string())?
        .try_into()
        .map_err(|_| "invalid u32 slice".to_string())?;
    Ok((u32::from_le_bytes(bytes), off + 4))
}

fn read_array_bounds(body: &[u8], off: usize, elem_align: usize) -> Result<(usize, usize), String> {
    let (byte_len, after_len) = read_u32_le(body, off)?;
    let start = align(after_len, elem_align);
    let end = start
        .checked_add(byte_len as usize)
        .ok_or_else(|| "D-Bus array length overflow".to_string())?;
    if end > body.len() {
        return Err(format!(
            "D-Bus array end {end} exceeds body length {}",
            body.len()
        ));
    }
    Ok((start, end))
}

fn parse_dbus_signature(body: &[u8], off: usize) -> Result<(String, usize), String> {
    let len = *body
        .get(off)
        .ok_or_else(|| "truncated D-Bus signature length".to_string())? as usize;
    let start = off + 1;
    let end = start + len;
    if end >= body.len() || body[end] != 0 {
        return Err("truncated or unterminated D-Bus signature".to_string());
    }
    let sig = std::str::from_utf8(&body[start..end])
        .map_err(|_| "non-UTF8 D-Bus signature".to_string())?
        .to_string();
    Ok((sig, end + 1))
}

fn sig_alignment(sig: &[u8]) -> Result<usize, String> {
    let first = *sig
        .first()
        .ok_or_else(|| "empty D-Bus type signature".to_string())?;
    Ok(match first {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'b' | b'i' | b'u' | b'h' | b's' | b'o' | b'a' => 4,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        other => return Err(format!("unsupported D-Bus type byte 0x{other:02x}")),
    })
}

/// Finds the end byte index of one complete D-Bus single type starting at `sig[0]`.
fn complete_type_len(sig: &[u8], depth: usize) -> Result<usize, String> {
    if depth > MAX_VARIANT_DEPTH {
        return Err("D-Bus signature nesting exceeds maximum depth".to_string());
    }
    let first = *sig
        .first()
        .ok_or_else(|| "empty D-Bus type signature".to_string())?;
    match first {
        b'y' | b'b' | b'n' | b'q' | b'i' | b'u' | b'x' | b't' | b'd' | b'h' | b's' | b'o'
        | b'g' | b'v' => Ok(1),
        b'a' => Ok(1 + complete_type_len(&sig[1..], depth + 1)?),
        b'(' | b'{' => {
            let close = if first == b'(' { b')' } else { b'}' };
            let mut pos = 1;
            while pos < sig.len() && sig[pos] != close {
                pos += complete_type_len(&sig[pos..], depth + 1)?;
            }
            if pos >= sig.len() || sig[pos] != close {
                return Err("unterminated D-Bus struct/dict signature".to_string());
            }
            Ok(pos + 1)
        }
        other => Err(format!("unsupported D-Bus signature byte 0x{other:02x}")),
    }
}

/// Skips one D-Bus value described by complete single-type signature `sig`.
fn skip_dbus_value(body: &[u8], off: usize, sig: &str, depth: usize) -> Result<usize, String> {
    if depth > MAX_VARIANT_DEPTH {
        return Err("D-Bus variant nesting exceeds maximum depth".to_string());
    }
    let bytes = sig.as_bytes();
    let first = *bytes
        .first()
        .ok_or_else(|| "empty D-Bus variant signature".to_string())?;
    match first {
        b'y' => {
            if off >= body.len() {
                return Err("truncated byte in D-Bus value".to_string());
            }
            Ok(off + 1)
        }
        b'n' | b'q' => {
            let next = align(off, 2) + 2;
            if next > body.len() {
                return Err("truncated 16-bit int in D-Bus value".to_string());
            }
            Ok(next)
        }
        b'b' | b'i' | b'u' | b'h' => {
            let next = align(off, 4) + 4;
            if next > body.len() {
                return Err("truncated 32-bit int in D-Bus value".to_string());
            }
            Ok(next)
        }
        b'x' | b't' | b'd' => {
            let next = align(off, 8) + 8;
            if next > body.len() {
                return Err("truncated 64-bit value in D-Bus value".to_string());
            }
            Ok(next)
        }
        b's' | b'o' => {
            let (_, next) = parse_dbus_string(body, off)
                .ok_or_else(|| "truncated string/path in D-Bus value".to_string())?;
            Ok(next)
        }
        b'g' => {
            let (_, next) = parse_dbus_signature(body, off)?;
            Ok(next)
        }
        b'v' => {
            let (inner_sig, next) = parse_dbus_signature(body, off)?;
            skip_dbus_value(body, next, &inner_sig, depth + 1)
        }
        b'a' => {
            let elem_align = sig_alignment(&bytes[1..])?;
            let (_, end) = read_array_bounds(body, off, elem_align)?;
            Ok(end)
        }
        b'(' | b'{' => {
            let close = if first == b'(' { b')' } else { b'}' };
            let mut cur = align(off, 8);
            let mut pos = 1;
            while pos < bytes.len() && bytes[pos] != close {
                let len = complete_type_len(&bytes[pos..], depth + 1)?;
                let field_sig = std::str::from_utf8(&bytes[pos..pos + len])
                    .map_err(|_| "invalid UTF-8 in struct signature".to_string())?;
                cur = skip_dbus_value(body, cur, field_sig, depth + 1)?;
                pos += len;
            }
            if pos >= bytes.len() || bytes[pos] != close {
                return Err("unterminated D-Bus struct/dict signature".to_string());
            }
            Ok(cur)
        }
        other => Err(format!("unsupported D-Bus value type 0x{other:02x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::wire::{enc_basic, enc_string_array, unix_socketpair};
    use crate::usbredir::{PKT_HELLO, decode_header, encode_hello, encode_packet};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn enc_sig(buf: &mut Vec<u8>, sig: &str) {
        buf.push(sig.len() as u8);
        buf.extend_from_slice(sig.as_bytes());
        buf.push(0);
    }

    fn enc_dict_entry(buf: &mut Vec<u8>, f: impl FnOnce(&mut Vec<u8>)) {
        let pad = align(buf.len(), 8) - buf.len();
        buf.resize(buf.len() + pad, 0);
        f(buf);
    }

    fn enc_array(buf: &mut Vec<u8>, elem_align: usize, f: impl FnOnce(&mut Vec<u8>)) {
        let pad = align(buf.len(), 4) - buf.len();
        buf.resize(buf.len() + pad, 0);
        let len_pos = buf.len();
        buf.extend_from_slice(&0u32.to_le_bytes());
        let pad_elem = align(buf.len(), elem_align) - buf.len();
        buf.resize(buf.len() + pad_elem, 0);
        let start = buf.len();
        f(buf);
        let byte_len = (buf.len() - start) as u32;
        buf[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
    }

    fn enc_prop_str(buf: &mut Vec<u8>, key: &str, val: &str) {
        enc_dict_entry(buf, |b| {
            enc_basic(b, &DBusVal::Str(key), 0);
            enc_sig(b, "s");
            enc_basic(b, &DBusVal::Str(val), 0);
        });
    }

    fn enc_prop_bool(buf: &mut Vec<u8>, key: &str, val: bool) {
        enc_dict_entry(buf, |b| {
            enc_basic(b, &DBusVal::Str(key), 0);
            enc_sig(b, "b");
            enc_basic(b, &DBusVal::Bool(val), 0);
        });
    }

    fn enc_prop_str_array(buf: &mut Vec<u8>, key: &str, vals: &[&str]) {
        enc_dict_entry(buf, |b| {
            enc_basic(b, &DBusVal::Str(key), 0);
            enc_sig(b, "as");
            enc_string_array(b, vals, 0);
        });
    }

    fn build_sample_managed_objects() -> Vec<u8> {
        let mut body = Vec::new();
        enc_array(&mut body, 8, |b| {
            // 1. /org/qemu/Display1/VM (non-chardev object)
            enc_dict_entry(b, |b| {
                enc_basic(b, &DBusVal::ObjPath("/org/qemu/Display1/VM"), 0);
                enc_array(b, 8, |b| {
                    enc_dict_entry(b, |b| {
                        enc_basic(b, &DBusVal::Str("org.qemu.Display1.VM"), 0);
                        enc_array(b, 8, |b| {
                            enc_prop_str(b, "Name", "test-vm");
                            enc_prop_str_array(b, "Interfaces", &["org.qemu.Display1.VM"]);
                        });
                    });
                });
            });
            // 2. /org/qemu/Display1/Chardev_serial0 (non-usbredir chardev)
            enc_dict_entry(b, |b| {
                enc_basic(
                    b,
                    &DBusVal::ObjPath("/org/qemu/Display1/Chardev_serial0"),
                    0,
                );
                enc_array(b, 8, |b| {
                    enc_dict_entry(b, |b| {
                        enc_basic(b, &DBusVal::Str(DBUS_CHARDEV_IFACE), 0);
                        enc_array(b, 8, |b| {
                            enc_prop_str(b, "Name", "org.qemu.console.serial.0");
                            enc_prop_bool(b, "FEOpened", true);
                            enc_prop_bool(b, "Echo", false);
                            enc_prop_str(b, "Owner", "");
                        });
                    });
                });
            });
            // 3. /org/qemu/Display1/Chardev_usbr_hid (usbredir HID composite)
            enc_dict_entry(b, |b| {
                enc_basic(
                    b,
                    &DBusVal::ObjPath("/org/qemu/Display1/Chardev_usbr_hid"),
                    0,
                );
                enc_array(b, 8, |b| {
                    enc_dict_entry(b, |b| {
                        enc_basic(b, &DBusVal::Str(DBUS_CHARDEV_IFACE), 0);
                        enc_array(b, 8, |b| {
                            // Include an unknown `as` property before known ones to test skipping.
                            enc_prop_str_array(b, "Interfaces", &[]);
                            enc_prop_str(b, "Name", "org.qemu.usbredir.hid");
                            enc_prop_bool(b, "FEOpened", true);
                            enc_prop_bool(b, "Echo", false);
                            enc_prop_str(b, "Owner", "");
                        });
                    });
                });
            });
            // 4. /org/qemu/Display1/Chardev_usbr_cam (usbredir webcam, generic name)
            enc_dict_entry(b, |b| {
                enc_basic(
                    b,
                    &DBusVal::ObjPath("/org/qemu/Display1/Chardev_usbr_cam"),
                    0,
                );
                enc_array(b, 8, |b| {
                    enc_dict_entry(b, |b| {
                        enc_basic(b, &DBusVal::Str(DBUS_CHARDEV_IFACE), 0);
                        enc_array(b, 8, |b| {
                            enc_prop_str(b, "Name", "org.qemu.usbredir");
                            enc_prop_bool(b, "FEOpened", false);
                            enc_prop_str(b, "Owner", "");
                        });
                    });
                });
            });
        });
        body
    }

    #[test]
    fn parse_managed_chardevs_extracts_all_chardevs_and_filters_usbredir() {
        let body = build_sample_managed_objects();
        let all = parse_managed_chardevs(&body).expect("parse managed objects");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].id, "serial0");
        assert_eq!(all[0].name, "org.qemu.console.serial.0");
        assert!(!is_usbredir_chardev(&all[0].name));

        assert_eq!(all[1].object_path, "/org/qemu/Display1/Chardev_usbr_hid");
        assert_eq!(all[1].id, "usbr_hid");
        assert_eq!(all[1].name, "org.qemu.usbredir.hid");
        assert!(all[1].fe_opened);
        assert!(is_usbredir_chardev(&all[1].name));

        assert_eq!(all[2].object_path, "/org/qemu/Display1/Chardev_usbr_cam");
        assert_eq!(all[2].id, "usbr_cam");
        assert_eq!(all[2].name, "org.qemu.usbredir");
        assert!(!all[2].fe_opened);
        assert!(is_usbredir_chardev(&all[2].name));
    }

    #[test]
    fn infer_usbredir_device_resolves_name_suffix_id_and_default() {
        let mk = |id: &str, name: &str| DBusChardevInfo {
            object_path: format!("{DBUS_CHARDEV_OBJ_PREFIX}{id}"),
            id: id.to_string(),
            name: name.to_string(),
            fe_opened: true,
            echo: false,
            owner: String::new(),
        };
        assert_eq!(
            infer_usbredir_device(
                &mk("c0", "org.qemu.usbredir.webcam"),
                UsbRedirDevice::Gamepad
            ),
            UsbRedirDevice::Webcam
        );
        assert_eq!(
            infer_usbredir_device(&mk("c1", "org.qemu.usbredir.hid"), UsbRedirDevice::Gamepad),
            UsbRedirDevice::HidComposite
        );
        assert_eq!(
            infer_usbredir_device(&mk("usbr_ds4", "org.qemu.usbredir"), UsbRedirDevice::Webcam),
            UsbRedirDevice::Gamepad
        );
        assert_eq!(
            infer_usbredir_device(
                &mk("usbr_cam0", "org.qemu.usbredir"),
                UsbRedirDevice::Gamepad
            ),
            UsbRedirDevice::Webcam
        );
        assert_eq!(
            infer_usbredir_device(
                &mk("usbr0", "org.qemu.usbredir"),
                UsbRedirDevice::HidComposite
            ),
            UsbRedirDevice::HidComposite
        );
    }

    #[tokio::test]
    async fn discover_and_register_usbredir_chardev_over_mock_dbus_runs_usbredir_session() {
        let (client_sock, server_sock) = unix_socketpair().unwrap();

        let server_task = tokio::spawn(async move {
            let mut srv = DBusConn::from_authenticated_stream(server_sock);

            // 1. Handle GetManagedObjects
            let req = srv.read_message().await.unwrap();
            assert_eq!(req.path, DBUS_DISPLAY_ROOT_OBJ);
            assert_eq!(req.iface, DBUS_OBJECT_MANAGER_IFACE);
            assert_eq!(req.member, "GetManagedObjects");
            let body = build_sample_managed_objects();
            srv.reply_method_return(req.serial, "a{oa{sa{sv}}}", &body)
                .await
                .unwrap();

            // 2. Receive Register(h) for usbr_hid and usbr_cam and reply.
            let mut received = Vec::new();
            for _ in 0..2 {
                let reg = srv.read_message().await.unwrap();
                assert_eq!(reg.iface, DBUS_CHARDEV_IFACE);
                assert_eq!(reg.member, "Register");
                assert_eq!(reg.fds.len(), 1);
                srv.reply_method_return(reg.serial, "", &[]).await.unwrap();
                let fd = reg.fds.into_iter().next().unwrap();
                let std_stream = std::os::unix::net::UnixStream::from(fd);
                std_stream.set_nonblocking(true).unwrap();
                let stream = UnixStream::from_std(std_stream).unwrap();
                received.push((reg.path, stream));
            }

            // 3. Speak usbredir hello on the first handed-over stream and verify
            // our client responds with hello + device_connect.
            let (path, mut stream) = received.remove(0);
            assert_eq!(path, "/org/qemu/Display1/Chardev_usbr_hid");
            let qemu_hello = encode_packet(
                PKT_HELLO,
                0,
                &encode_hello("qemu usb-redir 9.0", 0x1ff),
                false,
            );
            stream.write_all(&qemu_hello).await.unwrap();

            let mut buf = vec![0u8; 4096];
            let n = timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert!(n >= 12, "expected usbredir hello response, got {n} bytes");
            let (ptype, _len, _id) = decode_header(&buf[..n], false).unwrap();
            assert_eq!(ptype, PKT_HELLO, "first usbredir packet must be PKT_HELLO");
        });

        let mut client = DBusConn::from_authenticated_stream(client_sock);
        let chardevs = discover_usbredir_chardevs(&mut client, Duration::from_secs(2))
            .await
            .expect("discover usbredir chardevs");
        assert_eq!(chardevs.len(), 2);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut runtime = UsbRedirRuntime::default();
        let attached = attach_usbredir_chardevs_into(
            &chardevs,
            &mut client,
            Duration::from_secs(2),
            UsbRedirDevice::HidComposite,
            &UsbProfileOverrides::default(),
            None,
            shutdown_rx,
            &mut runtime,
        )
        .await;
        assert_eq!(attached, 2);
        assert!(runtime.input.is_some());
        assert!(runtime.webcam.is_some());

        server_task.await.unwrap();
        let _ = shutdown_tx.send(true);
        runtime.shutdown(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn discover_serial_console_chardev_register_and_send_break() {
        let (server_sock, client_sock) = UnixStream::pair().unwrap();

        let server_task = tokio::spawn(async move {
            let mut srv = DBusConn::from_authenticated_stream(server_sock);

            // 1. GetManagedObjects with serial.0 and usbredir.
            let call = srv.read_message().await.unwrap();
            assert_eq!(call.member, "GetManagedObjects");
            let body = build_sample_managed_objects();
            srv.reply_method_return(call.serial, "a{oa{sa{sv}}}", &body)
                .await
                .unwrap();

            // 2. Expect Register(h) on /org/qemu/Display1/Chardev_serial0.
            let reg = srv.read_message().await.unwrap();
            assert_eq!(reg.path, "/org/qemu/Display1/Chardev_serial0");
            assert_eq!(reg.iface, DBUS_CHARDEV_IFACE);
            assert_eq!(reg.member, "Register");
            assert_eq!(reg.fds.len(), 1);
            srv.reply_method_return(reg.serial, "", &[]).await.unwrap();
            let fd = reg.fds.into_iter().next().unwrap();
            let std_stream = std::os::unix::net::UnixStream::from(fd);
            std_stream.set_nonblocking(true).unwrap();
            let mut stream = UnixStream::from_std(std_stream).unwrap();
            stream.write_all(b"login: ").await.unwrap();

            // 3. Expect SendBreak() on /org/qemu/Display1/Chardev_serial0.
            let brk = srv.read_message().await.unwrap();
            assert_eq!(brk.path, "/org/qemu/Display1/Chardev_serial0");
            assert_eq!(brk.iface, DBUS_CHARDEV_IFACE);
            assert_eq!(brk.member, "SendBreak");
            srv.reply_method_return(brk.serial, "", &[]).await.unwrap();
        });

        let mut client = DBusConn::from_authenticated_stream(client_sock);
        let serials = discover_serial_console_chardevs(&mut client, Duration::from_secs(2))
            .await
            .expect("discover serial chardevs");
        assert_eq!(serials.len(), 1);

        let chosen = select_serial_console_chardev(&serials).expect("select serial.0");
        assert_eq!(chosen.name, "org.qemu.console.serial.0");

        let mut local =
            register_chardev_stream(&mut client, &chosen.object_path, Duration::from_secs(2))
                .await
                .expect("register serial stream");
        let mut buf = [0u8; 32];
        let n = timeout(Duration::from_secs(2), local.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"login: ");

        send_chardev_break(&mut client, &chosen.object_path, Duration::from_secs(2))
            .await
            .expect("send break");

        server_task.await.unwrap();
    }

    #[test]
    fn spice_vdagent_chardev_matching_selects_unowned_com_redhat_spice_0() {
        assert!(is_spice_vdagent_chardev("com.redhat.spice.0"));
        assert!(!is_spice_vdagent_chardev("com.redhat.spice.1"));
        assert!(!is_spice_vdagent_chardev("org.qemu.usbredir"));

        let owned = DBusChardevInfo {
            object_path: "/org/qemu/Display1/Chardev_spice0".into(),
            id: "spice0".into(),
            name: "com.redhat.spice.0".into(),
            fe_opened: true,
            echo: false,
            owner: ":1.42".into(),
        };
        let free = DBusChardevInfo {
            object_path: "/org/qemu/Display1/Chardev_spice1".into(),
            id: "spice1".into(),
            name: "com.redhat.spice.0".into(),
            fe_opened: true,
            echo: false,
            owner: String::new(),
        };
        let other = DBusChardevInfo {
            object_path: "/org/qemu/Display1/Chardev_serial0".into(),
            id: "serial0".into(),
            name: "org.qemu.console.serial.0".into(),
            fe_opened: true,
            echo: false,
            owner: String::new(),
        };

        assert_eq!(
            select_spice_vdagent_chardev(&[other.clone(), owned.clone()]),
            None
        );
        assert_eq!(
            select_spice_vdagent_chardev(&[other, owned, free.clone()]),
            Some(&free)
        );
    }
}
