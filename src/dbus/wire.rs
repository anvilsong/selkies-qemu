//! Minimal zero-`unsafe` async Tokio peer-to-peer D-Bus wire client for QEMU's
//! `-display dbus` and `-audiodev dbus` exports.
//!
//! Preserves 100% parity with `internal/bridge/dbuswire.go`:
//! - SASL `EXTERNAL` with automatic `DBUS_COOKIE_SHA1` fallback across Docker
//!   PID namespaces (GLib >= 2.84 `SO_PEERCRED pid=0`), reading
//!   `G_DBUS_COOKIE_SHA1_KEYRING_DIR` -> `$HOME/.dbus-keyrings` with a 2-second
//!   poll loop retrying both `ENOENT` and missing cookie IDs
//! - Byte-wise SASL line reader (never swallows bytes past `\r\n`)
//! - `NEGOTIATE_UNIX_FD` + `SCM_RIGHTS` FD send & receive (`CMSG_CLOEXEC` on Linux)
//! - Little-endian D-Bus wire framing (method calls, `NO_REPLY_EXPECTED` input,
//!   `METHOD_RETURN`, `ERROR`, `a{sv}`/`v` `Properties.GetAll`/`Get` replies)

use std::collections::VecDeque;
use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use sha1::{Digest, Sha1};
use tokio::io::Interest;
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout};

pub const DBUS_TYPE_METHOD_CALL: u8 = 1;
pub const DBUS_TYPE_METHOD_RETURN: u8 = 2;
pub const DBUS_TYPE_ERROR: u8 = 3;

pub const DBUS_FIELD_PATH: u8 = 1;
pub const DBUS_FIELD_INTERFACE: u8 = 2;
pub const DBUS_FIELD_MEMBER: u8 = 3;
pub const DBUS_FIELD_ERROR_NAME: u8 = 4;
pub const DBUS_FIELD_REPLY_SERIAL: u8 = 5;
pub const DBUS_FIELD_SIGNATURE: u8 = 8;
pub const DBUS_FIELD_UNIX_FDS: u8 = 9;

pub const DBUS_FLAG_NO_REPLY_EXPECTED: u8 = 1;

/// GLib's hardcoded DBUS_COOKIE_SHA1 keyring context (`gdbusauthmechanismsha1.c`).
pub const COOKIE_AUTH_CONTEXT: &str = "org_gtk_gdbus_general";

pub const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_KEYRING_WAIT: Duration = Duration::from_secs(2);
pub const DEFAULT_KEYRING_POLL: Duration = Duration::from_millis(100);

/// Typed D-Bus basic value for wire marshalling.
#[derive(Debug, Clone)]
pub enum DBusVal<'a> {
    Byte(u8),
    Bool(bool),
    Uint16(u16),
    Int32(i32),
    Uint32(u32),
    Uint64(u64),
    Double(f64),
    UnixFd(u32),
    Str(&'a str),
    ObjPath(&'a str),
    Sig(&'a str),
}

impl DBusVal<'_> {
    fn sig_byte(&self) -> u8 {
        match self {
            Self::Byte(_) => b'y',
            Self::Bool(_) => b'b',
            Self::Uint16(_) => b'q',
            Self::Int32(_) => b'i',
            Self::Uint32(_) => b'u',
            Self::Uint64(_) => b't',
            Self::Double(_) => b'd',
            Self::UnixFd(_) => b'h',
            Self::Str(_) => b's',
            Self::ObjPath(_) => b'o',
            Self::Sig(_) => b'g',
        }
    }
}

#[derive(Debug)]
struct HeaderField<'a> {
    code: u8,
    val: DBusVal<'a>,
}

/// Decoded incoming D-Bus message with attached `SCM_RIGHTS` file descriptors.
#[derive(Debug)]
pub struct DBusMessage {
    pub msg_type: u8,
    pub flags: u8,
    pub serial: u32,
    pub reply_serial: u32,
    pub unix_fds: u32,
    pub path: String,
    pub iface: String,
    pub member: String,
    pub error_name: String,
    pub signature: String,
    pub body: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

/// One authenticated peer-to-peer D-Bus connection over a Unix stream.
pub struct DBusConn {
    stream: Arc<UnixStream>,
    serial: u32,
    buf: Vec<u8>,
    read_off: usize,
    rbuf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
}

/// Read half of a split `DBusConn`, enabling concurrent reads (e.g. incoming
/// `org.qemu.Display1.Clipboard` calls) without holding the write mutex.
pub struct DBusReader {
    stream: Arc<UnixStream>,
    buf: Vec<u8>,
    read_off: usize,
    rbuf: Vec<u8>,
    fds: VecDeque<OwnedFd>,
}

/// Write half of a split `DBusConn`.
pub struct DBusWriter {
    stream: Arc<UnixStream>,
    serial: u32,
}

impl DBusConn {
    /// Splits this connection into independent async read and write halves.
    pub fn into_split(self) -> (DBusReader, DBusWriter) {
        let reader = DBusReader {
            stream: Arc::clone(&self.stream),
            buf: self.buf,
            read_off: self.read_off,
            rbuf: self.rbuf,
            fds: self.fds,
        };
        let writer = DBusWriter {
            stream: self.stream,
            serial: self.serial,
        };
        (reader, writer)
    }
    /// Runs the client SASL handshake (`EXTERNAL` -> `DBUS_COOKIE_SHA1` fallback),
    /// optional `NEGOTIATE_UNIX_FD`, and `BEGIN` within `DEFAULT_AUTH_TIMEOUT`.
    pub async fn connect(
        stream: UnixStream,
        negotiate_fds: bool,
        keyring_dir: &str,
    ) -> Result<Self, String> {
        Self::connect_with_timeouts(
            stream,
            negotiate_fds,
            keyring_dir,
            DEFAULT_AUTH_TIMEOUT,
            DEFAULT_KEYRING_WAIT,
            DEFAULT_KEYRING_POLL,
        )
        .await
    }

    pub async fn connect_with_timeouts(
        stream: UnixStream,
        negotiate_fds: bool,
        keyring_dir: &str,
        auth_timeout: Duration,
        keyring_wait: Duration,
        keyring_poll: Duration,
    ) -> Result<Self, String> {
        timeout(auth_timeout, async {
            dbus_auth(&stream, keyring_dir, keyring_wait, keyring_poll).await?;
            if negotiate_fds {
                write_all_unix(&stream, b"NEGOTIATE_UNIX_FD\r\n", None)
                    .await
                    .map_err(|e| format!("dbus fd negotiate: {e}"))?;
                auth_expect_line(&stream, b"AGREE_UNIX_FD").await?;
            }
            write_all_unix(&stream, b"BEGIN\r\n", None)
                .await
                .map_err(|e| format!("dbus begin: {e}"))?;
            Ok::<(), String>(())
        })
        .await
        .map_err(|_| "dbus auth handshake timed out".to_string())??;

        Ok(Self {
            stream: Arc::new(stream),
            serial: 0,
            buf: Vec::with_capacity(64 * 1024),
            read_off: 0,
            rbuf: vec![0u8; 1 << 20],
            fds: VecDeque::new(),
        })
    }

    /// Creates a `DBusConn` directly over an already-authenticated Unix stream
    /// (for unit tests).
    #[cfg(test)]
    pub(crate) fn from_authenticated_stream(stream: UnixStream) -> Self {
        Self {
            stream: Arc::new(stream),
            serial: 0,
            buf: Vec::with_capacity(16 * 1024),
            read_off: 0,
            rbuf: vec![0u8; 64 * 1024],
            fds: VecDeque::new(),
        }
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    /// Sends a D-Bus `METHOD_CALL` with a pre-encoded body.
    pub async fn call_raw(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<u32, String> {
        let serial = self.next_serial();
        send_call_raw(&self.stream, serial, 0, path, iface, member, sig, body, fd).await?;
        Ok(serial)
    }

    /// Sends a D-Bus `METHOD_CALL`. If `fd` is `Some`, attaches it via `SCM_RIGHTS`
    /// and sets `UNIX_FDS = 1`.
    pub async fn call(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        args: &[DBusVal<'_>],
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<u32, String> {
        let mut body = Vec::new();
        for a in args {
            enc_basic(&mut body, a, 0);
        }
        self.call_raw(path, iface, member, sig, &body, fd).await
    }

    /// Sends a D-Bus `METHOD_CALL` with a pre-encoded body and `NO_REPLY_EXPECTED`
    /// flag set (used for high-rate keyboard/pointer input and `UIInfo.Apply`).
    pub async fn call_no_reply_raw(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let serial = self.next_serial();
        let mut fields = vec![
            HeaderField {
                code: DBUS_FIELD_PATH,
                val: DBusVal::ObjPath(path),
            },
            HeaderField {
                code: DBUS_FIELD_INTERFACE,
                val: DBusVal::Str(iface),
            },
            HeaderField {
                code: DBUS_FIELD_MEMBER,
                val: DBusVal::Str(member),
            },
        ];
        if !sig.is_empty() {
            fields.push(HeaderField {
                code: DBUS_FIELD_SIGNATURE,
                val: DBusVal::Sig(sig),
            });
        }
        let msg = marshal_message(
            DBUS_TYPE_METHOD_CALL,
            DBUS_FLAG_NO_REPLY_EXPECTED,
            serial,
            &mut fields,
            body,
        );
        write_all_unix(&self.stream, &msg, None).await
    }

    /// Sends a D-Bus `METHOD_CALL` with `NO_REPLY_EXPECTED` set.
    pub async fn call_no_reply(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        args: &[DBusVal<'_>],
    ) -> Result<(), String> {
        let mut body = Vec::new();
        for a in args {
            enc_basic(&mut body, a, 0);
        }
        self.call_no_reply_raw(path, iface, member, sig, &body)
            .await
    }

    /// Sends a `METHOD_RETURN` replying to `reply_to`.
    pub async fn reply_method_return(
        &mut self,
        reply_to: u32,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let serial = self.next_serial();
        let mut fields = vec![HeaderField {
            code: DBUS_FIELD_REPLY_SERIAL,
            val: DBusVal::Uint32(reply_to),
        }];
        if !sig.is_empty() {
            fields.push(HeaderField {
                code: DBUS_FIELD_SIGNATURE,
                val: DBusVal::Sig(sig),
            });
        }
        let msg = marshal_message(DBUS_TYPE_METHOD_RETURN, 0, serial, &mut fields, body);
        write_all_unix(&self.stream, &msg, None).await
    }

    /// Sends a D-Bus `ERROR` replying to `reply_to`.
    pub async fn reply_error(
        &mut self,
        reply_to: u32,
        err_name: &str,
        err_msg: &str,
    ) -> Result<(), String> {
        let serial = self.next_serial();
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Str(err_msg), 0);
        let mut fields = vec![
            HeaderField {
                code: DBUS_FIELD_ERROR_NAME,
                val: DBusVal::Str(err_name),
            },
            HeaderField {
                code: DBUS_FIELD_REPLY_SERIAL,
                val: DBusVal::Uint32(reply_to),
            },
            HeaderField {
                code: DBUS_FIELD_SIGNATURE,
                val: DBusVal::Sig("s"),
            },
        ];
        let msg = marshal_message(DBUS_TYPE_ERROR, 0, serial, &mut fields, &body);
        write_all_unix(&self.stream, &msg, None).await
    }

    /// Reads one complete D-Bus message, attaching any `SCM_RIGHTS` FDs declared
    /// by its `UNIX_FDS` header field.
    pub async fn read_message(&mut self) -> Result<DBusMessage, String> {
        read_message_parts(
            &self.stream,
            &mut self.buf,
            &mut self.read_off,
            &mut self.rbuf,
            &mut self.fds,
        )
        .await
    }
}

impl DBusReader {
    /// Reads one complete D-Bus message from the split read half.
    pub async fn read_message(&mut self) -> Result<DBusMessage, String> {
        read_message_parts(
            &self.stream,
            &mut self.buf,
            &mut self.read_off,
            &mut self.rbuf,
            &mut self.fds,
        )
        .await
    }
}

impl DBusWriter {
    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    pub async fn call_raw(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<u32, String> {
        let serial = self.next_serial();
        send_call_raw(&self.stream, serial, 0, path, iface, member, sig, body, fd).await?;
        Ok(serial)
    }

    pub async fn call(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        args: &[DBusVal<'_>],
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<u32, String> {
        let mut body = Vec::new();
        for a in args {
            enc_basic(&mut body, a, 0);
        }
        self.call_raw(path, iface, member, sig, &body, fd).await
    }

    pub async fn call_no_reply_raw(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let serial = self.next_serial();
        send_call_raw(
            &self.stream,
            serial,
            DBUS_FLAG_NO_REPLY_EXPECTED,
            path,
            iface,
            member,
            sig,
            body,
            None,
        )
        .await
    }

    pub async fn call_no_reply(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        args: &[DBusVal<'_>],
    ) -> Result<(), String> {
        let mut body = Vec::new();
        for a in args {
            enc_basic(&mut body, a, 0);
        }
        self.call_no_reply_raw(path, iface, member, sig, &body)
            .await
    }

    pub async fn reply_method_return(
        &mut self,
        reply_to: u32,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let serial = self.next_serial();
        let mut fields = vec![HeaderField {
            code: DBUS_FIELD_REPLY_SERIAL,
            val: DBusVal::Uint32(reply_to),
        }];
        if !sig.is_empty() {
            fields.push(HeaderField {
                code: DBUS_FIELD_SIGNATURE,
                val: DBusVal::Sig(sig),
            });
        }
        let msg = marshal_message(DBUS_TYPE_METHOD_RETURN, 0, serial, &mut fields, body);
        write_all_unix(&self.stream, &msg, None).await
    }

    pub async fn reply_error(
        &mut self,
        reply_to: u32,
        err_name: &str,
        err_msg: &str,
    ) -> Result<(), String> {
        let serial = self.next_serial();
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Str(err_msg), 0);
        let mut fields = vec![
            HeaderField {
                code: DBUS_FIELD_ERROR_NAME,
                val: DBusVal::Str(err_name),
            },
            HeaderField {
                code: DBUS_FIELD_REPLY_SERIAL,
                val: DBusVal::Uint32(reply_to),
            },
            HeaderField {
                code: DBUS_FIELD_SIGNATURE,
                val: DBusVal::Sig("s"),
            },
        ];
        let msg = marshal_message(DBUS_TYPE_ERROR, 0, serial, &mut fields, body.as_slice());
        write_all_unix(&self.stream, &msg, None).await
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_call_raw(
    stream: &UnixStream,
    serial: u32,
    flags: u8,
    path: &str,
    iface: &str,
    member: &str,
    sig: &str,
    body: &[u8],
    fd: Option<BorrowedFd<'_>>,
) -> Result<(), String> {
    let mut fields = vec![
        HeaderField {
            code: DBUS_FIELD_PATH,
            val: DBusVal::ObjPath(path),
        },
        HeaderField {
            code: DBUS_FIELD_INTERFACE,
            val: DBusVal::Str(iface),
        },
        HeaderField {
            code: DBUS_FIELD_MEMBER,
            val: DBusVal::Str(member),
        },
    ];
    if !sig.is_empty() {
        fields.push(HeaderField {
            code: DBUS_FIELD_SIGNATURE,
            val: DBusVal::Sig(sig),
        });
    }
    if fd.is_some() {
        fields.push(HeaderField {
            code: DBUS_FIELD_UNIX_FDS,
            val: DBusVal::Uint32(1),
        });
    }
    let msg = marshal_message(DBUS_TYPE_METHOD_CALL, flags, serial, &mut fields, body);
    write_all_unix(stream, &msg, fd).await
}

async fn read_message_parts(
    stream: &UnixStream,
    buf: &mut Vec<u8>,
    read_off: &mut usize,
    rbuf: &mut [u8],
    fds: &mut VecDeque<OwnedFd>,
) -> Result<DBusMessage, String> {
    loop {
        let avail = buf.len() - *read_off;
        if avail >= 16 {
            let slice = &buf[*read_off..];
            let blen = u32::from_le_bytes(slice[4..8].try_into().unwrap()) as usize;
            let hlen = u32::from_le_bytes(slice[12..16].try_into().unwrap()) as usize;
            let hdr_end = align(16usize.saturating_add(hlen), 8);
            let total = hdr_end.saturating_add(blen);
            if total > 128 * 1024 * 1024 {
                return Err(format!("dbus message too large ({total} bytes)"));
            }
            if avail >= total {
                let raw = &buf[*read_off..*read_off + total];
                let mut msg = parse_message(raw)?;
                *read_off += total;
                if *read_off == buf.len() {
                    buf.clear();
                    *read_off = 0;
                } else if *read_off >= 256 * 1024 {
                    buf.drain(..*read_off);
                    *read_off = 0;
                }
                let want = msg.unix_fds as usize;
                for _ in 0..want {
                    if let Some(fd) = fds.pop_front() {
                        msg.fds.push(fd);
                    } else {
                        break;
                    }
                }
                return Ok(msg);
            }
        }

        stream
            .readable()
            .await
            .map_err(|e| format!("dbus read wait: {e}"))?;

        #[cfg(target_os = "linux")]
        let recv_flags = RecvFlags::CMSG_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let recv_flags = RecvFlags::empty();

        let res = stream.try_io(Interest::READABLE, || {
            let mut iov = [IoSliceMut::new(rbuf)];
            let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(16))];
            let mut anc = RecvAncillaryBuffer::new(&mut cmsg_space);
            let m = recvmsg(stream.as_fd(), &mut iov, &mut anc, recv_flags)
                .map_err(std::io::Error::from)?;
            let mut got_fds = Vec::new();
            for c in anc.drain() {
                if let RecvAncillaryMessage::ScmRights(iter) = c {
                    got_fds.extend(iter);
                }
            }
            Ok((m.bytes, got_fds))
        });
        match res {
            Ok((0, _)) => return Err("dbus read: EOF".to_string()),
            Ok((n, got_fds)) => {
                fds.extend(got_fds);
                buf.extend_from_slice(&rbuf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(format!("dbus read: {e}")),
        }
    }
}

/// Runs the client SASL authentication exchange:
/// 1. Tries `EXTERNAL` with leading NUL byte and hex(decimal uid).
/// 2. On `REJECTED` (GLib >= 2.84 across Docker PID namespaces), automatically
///    falls back to `DBUS_COOKIE_SHA1` reading the shared keyring file.
async fn dbus_auth(
    stream: &UnixStream,
    keyring_dir: &str,
    keyring_wait: Duration,
    keyring_poll: Duration,
) -> Result<(), String> {
    let uid_str = rustix::process::getuid().as_raw().to_string();
    let uid_hex = hex_encode(uid_str.as_bytes());

    // Step 1: leading NUL + AUTH EXTERNAL <hex(uid)>\r\n
    let mut ext_line = Vec::with_capacity(1 + 14 + uid_hex.len() + 2);
    ext_line.push(0u8);
    ext_line.extend_from_slice(b"AUTH EXTERNAL ");
    ext_line.extend_from_slice(uid_hex.as_bytes());
    ext_line.extend_from_slice(b"\r\n");
    write_all_unix(stream, &ext_line, None)
        .await
        .map_err(|e| format!("dbus auth: {e}"))?;

    let resp = auth_read_line(stream).await?;
    if resp.starts_with(b"OK ") {
        return Ok(());
    }
    if !resp.starts_with(b"REJECTED") {
        return Err(format!(
            "dbus auth refused: {:?}",
            String::from_utf8_lossy(&resp)
        ));
    }

    // Step 2: DBUS_COOKIE_SHA1 fallback.
    let cookie_req = format!("AUTH DBUS_COOKIE_SHA1 {uid_hex}\r\n");
    write_all_unix(stream, cookie_req.as_bytes(), None)
        .await
        .map_err(|e| format!("dbus cookie auth: {e}"))?;

    let resp = auth_read_line(stream).await?;
    if !resp.starts_with(b"DATA ") {
        return Err(format!(
            "dbus cookie auth: expected DATA, got {:?}",
            String::from_utf8_lossy(&resp)
        ));
    }
    let (context, cookie_id, server_challenge) = parse_cookie_challenge(&resp)?;
    let cookie =
        keyring_cookie(keyring_dir, &context, cookie_id, keyring_wait, keyring_poll).await?;
    let client_challenge = random_challenge(16)?;

    let mut hasher = Sha1::new();
    hasher.update(server_challenge.as_bytes());
    hasher.update(b":");
    hasher.update(client_challenge.as_bytes());
    hasher.update(b":");
    hasher.update(cookie.as_bytes());
    let digest = hasher.finalize();

    let proof = format!("{client_challenge} {}", hex_encode(&digest));
    let proof_line = format!("DATA {}\r\n", hex_encode(proof.as_bytes()));
    write_all_unix(stream, proof_line.as_bytes(), None)
        .await
        .map_err(|e| format!("dbus cookie proof: {e}"))?;

    let resp = auth_read_line(stream).await?;
    if !resp.starts_with(b"OK ") {
        return Err(format!(
            "dbus cookie auth refused: {:?}",
            String::from_utf8_lossy(&resp)
        ));
    }
    Ok(())
}

/// Decodes server `DATA <hex("<context> <cookie_id> <server_challenge>")>`.
pub fn parse_cookie_challenge(line: &[u8]) -> Result<(String, i64, String), String> {
    let hex_part = line
        .strip_prefix(b"DATA ")
        .ok_or_else(|| "missing DATA prefix".to_string())?;
    let hex_str = std::str::from_utf8(hex_part)
        .map_err(|e| format!("dbus cookie challenge utf8: {e}"))?
        .trim();
    let raw = hex_decode(hex_str).map_err(|e| format!("dbus cookie challenge decode: {e}"))?;
    let text = String::from_utf8(raw).map_err(|e| format!("dbus cookie challenge utf8: {e}"))?;
    let parts: Vec<&str> = text.split(' ').collect();
    if parts.len() != 3 {
        return Err(format!("dbus cookie challenge malformed: {text:?}"));
    }
    let cookie_id: i64 = parts[1]
        .parse()
        .map_err(|e| format!("dbus cookie id {:?}: {e}", parts[1]))?;
    Ok((parts[0].to_string(), cookie_id, parts[2].to_string()))
}

/// Reads a cookie entry (`"<id> <unix_timestamp> <cookie_hex>"`) from GLib's
/// keyring file, polling up to `wait` on `ENOENT` or missing cookie ID.
///
/// Directory resolution mirrors GLib: explicit `dir`, then
/// `G_DBUS_COOKIE_SHA1_KEYRING_DIR`, then `$HOME/.dbus-keyrings`.
pub async fn keyring_cookie(
    dir: &str,
    context: &str,
    cookie_id: i64,
    wait: Duration,
    poll: Duration,
) -> Result<String, String> {
    let base: PathBuf = if !dir.is_empty() {
        PathBuf::from(dir)
    } else if let Ok(env_dir) = std::env::var("G_DBUS_COOKIE_SHA1_KEYRING_DIR")
        && !env_dir.trim().is_empty()
    {
        PathBuf::from(env_dir.trim())
    } else if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        PathBuf::from(home).join(".dbus-keyrings")
    } else {
        return Err("dbus keyring: no directory and no HOME set".to_string());
    };
    let path = base.join(context);
    let deadline = Instant::now() + wait;
    loop {
        match read_keyring_cookie(&path, cookie_id) {
            Ok(cookie) => return Ok(cookie),
            Err(KeyringReadErr::NotFound(io_err)) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "dbus keyring {}: not found after {wait:?} (keyring not shared with QEMU?): {io_err}",
                        path.display()
                    ));
                }
            }
            Err(KeyringReadErr::CookieMissing) => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "dbus keyring {}: cookie id {cookie_id} not found after {wait:?} (keyring not shared with QEMU?)",
                        path.display()
                    ));
                }
            }
            Err(KeyringReadErr::Other(msg)) => return Err(msg),
        }
        sleep(poll).await;
    }
}

enum KeyringReadErr {
    NotFound(std::io::Error),
    CookieMissing,
    Other(String),
}

fn read_keyring_cookie(path: &Path, cookie_id: i64) -> Result<String, KeyringReadErr> {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(KeyringReadErr::NotFound(e));
        }
        Err(e) => {
            return Err(KeyringReadErr::Other(format!(
                "dbus keyring {}: {e}",
                path.display()
            )));
        }
    };
    for line in data.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 3 {
            continue;
        }
        if let Ok(n) = fields[0].parse::<i64>()
            && n == cookie_id
        {
            return Ok(fields[2].to_string());
        }
    }
    Err(KeyringReadErr::CookieMissing)
}

fn random_challenge(len: usize) -> Result<String, String> {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).map_err(|e| format!("dbus cookie challenge rng: {e}"))?;
    for b in &mut buf {
        *b = ALPHABET[(*b as usize) % ALPHABET.len()];
    }
    Ok(String::from_utf8(buf).expect("ASCII alphabet"))
}

/// Reads one CRLF-terminated SASL line strictly byte-wise so no bytes past
/// `\r\n` (e.g. the first D-Bus frame) are ever swallowed.
async fn auth_read_line(stream: &UnixStream) -> Result<Vec<u8>, String> {
    let mut line = Vec::with_capacity(64);
    let mut one = [0u8; 1];
    while line.len() < 512 {
        stream
            .readable()
            .await
            .map_err(|e| format!("dbus auth response: {e}"))?;
        let res = stream.try_io(Interest::READABLE, || {
            let mut iov = [IoSliceMut::new(&mut one)];
            let mut anc = RecvAncillaryBuffer::new(&mut []);
            let m = recvmsg(stream.as_fd(), &mut iov, &mut anc, RecvFlags::empty())
                .map_err(std::io::Error::from)?;
            Ok(m.bytes)
        });
        match res {
            Ok(0) => return Err("dbus auth response: EOF".to_string()),
            Ok(_) => {
                if one[0] == b'\n' {
                    break;
                }
                line.push(one[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(format!("dbus auth response: {e}")),
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(line)
}

async fn auth_expect_line(stream: &UnixStream, want: &[u8]) -> Result<(), String> {
    let line = auth_read_line(stream).await?;
    if !line.starts_with(want) {
        return Err(format!(
            "dbus auth refused: {:?}",
            String::from_utf8_lossy(&line)
        ));
    }
    Ok(())
}

async fn write_all_unix(
    stream: &UnixStream,
    data: &[u8],
    fd: Option<BorrowedFd<'_>>,
) -> Result<(), String> {
    let mut sent = 0usize;
    let mut fd_pending = fd;
    while sent < data.len() {
        stream
            .writable()
            .await
            .map_err(|e| format!("dbus write wait: {e}"))?;
        let chunk = &data[sent..];
        let res = stream.try_io(Interest::WRITABLE, || {
            let iov = [IoSlice::new(chunk)];
            if let Some(f) = fd_pending {
                let fds = [f];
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
            Ok(0) => return Err("dbus write: EOF".to_string()),
            Ok(n) => {
                sent += n;
                fd_pending = None;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(format!("dbus write: {e}")),
        }
    }
    Ok(())
}

/// Rounds `n` up to a power-of-two alignment `a`.
#[inline]
pub fn align(n: usize, a: usize) -> usize {
    (n + a - 1) & !(a - 1)
}

#[inline]
pub fn dbus_type_align(sig: u8) -> usize {
    match sig {
        b'y' | b'g' => 1,
        b'q' | b'n' => 2,
        b'u' | b'i' | b's' | b'o' | b'b' | b'h' => 4,
        b't' | b'x' | b'd' => 8,
        _ => 1,
    }
}

pub fn enc_basic(buf: &mut Vec<u8>, val: &DBusVal<'_>, base_off: usize) {
    let a = dbus_type_align(val.sig_byte());
    let cur = base_off + buf.len();
    let pad = align(cur, a) - cur;
    buf.resize(buf.len() + pad, 0);
    match *val {
        DBusVal::Byte(v) => buf.push(v),
        DBusVal::Bool(v) => buf.extend_from_slice(&(u32::from(v)).to_le_bytes()),
        DBusVal::Uint16(v) => buf.extend_from_slice(&v.to_le_bytes()),
        DBusVal::Int32(v) => buf.extend_from_slice(&v.to_le_bytes()),
        DBusVal::Uint32(v) | DBusVal::UnixFd(v) => buf.extend_from_slice(&v.to_le_bytes()),
        DBusVal::Uint64(v) => buf.extend_from_slice(&v.to_le_bytes()),
        DBusVal::Double(v) => buf.extend_from_slice(&v.to_le_bytes()),
        DBusVal::Str(s) | DBusVal::ObjPath(s) => {
            buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
        DBusVal::Sig(s) => {
            buf.push(s.len() as u8);
            buf.extend_from_slice(s.as_bytes());
            buf.push(0);
        }
    }
}

fn enc_header_element(fields: &mut Vec<u8>, code: u8, val: &DBusVal<'_>) {
    let pad = align(fields.len(), 8) - fields.len();
    fields.resize(fields.len() + pad, 0);
    let mut e = Vec::with_capacity(32);
    e.push(code);
    e.push(1); // variant signature length
    e.push(val.sig_byte());
    e.push(0); // NUL
    enc_basic(&mut e, val, 0);
    fields.extend_from_slice(&e);
}

fn marshal_message(
    msg_type: u8,
    flags: u8,
    serial: u32,
    fields: &mut [HeaderField<'_>],
    body: &[u8],
) -> Vec<u8> {
    fields.sort_by_key(|f| f.code);
    let mut fb = Vec::with_capacity(128);
    for f in fields.iter() {
        enc_header_element(&mut fb, f.code, &f.val);
    }
    let fb_len = fb.len();
    let hdr_pad = align(16 + fb_len, 8) - (16 + fb_len);
    let mut out = Vec::with_capacity(16 + fb_len + hdr_pad + body.len());
    out.push(b'l');
    out.push(msg_type);
    out.push(flags);
    out.push(1);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&(fb_len as u32).to_le_bytes());
    out.extend_from_slice(&fb);
    out.resize(out.len() + hdr_pad, 0);
    out.extend_from_slice(body);
    out
}

/// Encodes a D-Bus variant `v` wrapping `as` (array of strings) starting at
/// 8-byte aligned offset 0.
pub fn encode_variant_string_array(ifaces: &[&str]) -> Vec<u8> {
    let mut b = Vec::new();
    b.push(2);
    b.extend_from_slice(b"as");
    b.push(0);
    let mut arr = Vec::new();
    for s in ifaces {
        enc_basic(&mut arr, &DBusVal::Str(s), 0);
    }
    enc_basic(&mut b, &DBusVal::Uint32(arr.len() as u32), 0);
    b.extend_from_slice(&arr);
    b
}

/// Encodes a D-Bus `a{sv}` reply body containing `{"Interfaces": <as ifaces>}`
/// (or an empty `a{sv}` when `ifaces` is empty).
pub fn encode_get_all_interfaces_reply(ifaces: &[&str]) -> Vec<u8> {
    if ifaces.is_empty() {
        return vec![0, 0, 0, 0];
    }
    let mut entry = Vec::new();
    // Dict entry `{sv}` begins at offset 8 (8-byte aligned).
    enc_basic(&mut entry, &DBusVal::Str("Interfaces"), 0);
    entry.push(2);
    entry.extend_from_slice(b"as");
    entry.push(0);
    let pad = align(entry.len(), 4) - entry.len();
    entry.resize(entry.len() + pad, 0);

    let mut arr = Vec::new();
    for s in ifaces {
        enc_basic(&mut arr, &DBusVal::Str(s), 0);
    }
    entry.extend_from_slice(&(arr.len() as u32).to_le_bytes());
    entry.extend_from_slice(&arr);

    let mut out = vec![0u8; 8 + entry.len()];
    out[0..4].copy_from_slice(&(entry.len() as u32).to_le_bytes());
    out[8..].copy_from_slice(&entry);
    out
}

/// Encodes a D-Bus `a{sv}` body for `org.qemu.Display1.UIInfo.Apply` carrying
/// `width` (`u32`) and `height` (`u32`).
pub fn encode_ui_info_dict(width: u32, height: u32) -> Vec<u8> {
    let mut entries = Vec::new();
    for (k, v) in [("width", width), ("height", height)] {
        let pad = align(entries.len(), 8) - entries.len();
        entries.resize(entries.len() + pad, 0);
        let entry_start = entries.len();
        enc_basic(&mut entries, &DBusVal::Str(k), 0);
        entries.push(1);
        entries.push(b'u');
        entries.push(0);
        let vpad = align(entries.len() - entry_start, 4) - (entries.len() - entry_start);
        entries.resize(entries.len() + vpad, 0);
        entries.extend_from_slice(&v.to_le_bytes());
    }
    let mut out = vec![0u8; 8 + entries.len()];
    out[0..4].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    out[8..].copy_from_slice(&entries);
    out
}

/// Appends a D-Bus `ay` (byte array) at `base_off`.
pub fn enc_byte_array(buf: &mut Vec<u8>, bytes: &[u8], base_off: usize) {
    enc_basic(buf, &DBusVal::Uint32(bytes.len() as u32), base_off);
    buf.extend_from_slice(bytes);
}

/// Appends a D-Bus `as` (string array) at `base_off`.
pub fn enc_string_array(buf: &mut Vec<u8>, items: &[&str], base_off: usize) {
    let mut arr = Vec::new();
    for s in items {
        enc_basic(&mut arr, &DBusVal::Str(s), 0);
    }
    enc_basic(buf, &DBusVal::Uint32(arr.len() as u32), base_off);
    buf.extend_from_slice(&arr);
}

/// Decodes a D-Bus `as` (string array) starting at aligned `off`.
pub fn parse_dbus_string_array(body: &[u8], off: usize) -> Option<(Vec<String>, usize)> {
    let off = align(off, 4);
    if off.checked_add(4)? > body.len() {
        return None;
    }
    let byte_len = u32::from_le_bytes(body[off..off + 4].try_into().ok()?) as usize;
    let start = off.checked_add(4)?;
    let end = start.checked_add(byte_len)?;
    if end > body.len() {
        return None;
    }
    let mut out = Vec::new();
    let mut cur = start;
    while cur < end {
        let (s, next) = parse_dbus_string(body, cur)?;
        if next > end {
            return None;
        }
        out.push(s);
        cur = next;
    }
    Some((out, end))
}

/// Decodes a D-Bus `ay` (byte array) starting at aligned `off`.
pub fn parse_dbus_byte_array(body: &[u8], off: usize) -> Option<(&[u8], usize)> {
    let off = align(off, 4);
    if off.checked_add(4)? > body.len() {
        return None;
    }
    let byte_len = u32::from_le_bytes(body[off..off + 4].try_into().ok()?) as usize;
    let start = off.checked_add(4)?;
    let end = start.checked_add(byte_len)?;
    if end > body.len() {
        return None;
    }
    Some((&body[start..end], end))
}

/// Decodes one little-endian D-Bus string starting at aligned `off`.
pub fn parse_dbus_string(body: &[u8], off: usize) -> Option<(String, usize)> {
    let off = align(off, 4);
    if off.checked_add(4)? > body.len() {
        return None;
    }
    let n = u32::from_le_bytes(body[off..off + 4].try_into().ok()?) as usize;
    let end = off.checked_add(4)?.checked_add(n)?.checked_add(1)?;
    if end > body.len() {
        return None;
    }
    let s = String::from_utf8_lossy(&body[off + 4..off + 4 + n]).into_owned();
    Some((s, end))
}

/// Parses one complete little-endian D-Bus wire message.
pub fn parse_message(raw: &[u8]) -> Result<DBusMessage, String> {
    if raw.len() < 16 {
        return Err(format!("short dbus header ({} bytes)", raw.len()));
    }
    if raw[0] != b'l' {
        return Err(format!("unsupported dbus endianness {:?}", raw[0] as char));
    }
    let msg_type = raw[1];
    let flags = raw[2];
    let blen = u32::from_le_bytes(raw[4..8].try_into().unwrap()) as usize;
    let serial = u32::from_le_bytes(raw[8..12].try_into().unwrap());
    let hlen = u32::from_le_bytes(raw[12..16].try_into().unwrap()) as usize;
    let end = 16usize
        .checked_add(hlen)
        .ok_or_else(|| "dbus header overflow".to_string())?;
    let body_start = align(end, 8);
    let body_end = body_start
        .checked_add(blen)
        .ok_or_else(|| "dbus body overflow".to_string())?;
    if body_end > raw.len() {
        return Err(format!(
            "truncated dbus message: need {body_end}, have {}",
            raw.len()
        ));
    }

    let mut m = DBusMessage {
        msg_type,
        flags,
        serial,
        reply_serial: 0,
        unix_fds: 0,
        path: String::new(),
        iface: String::new(),
        member: String::new(),
        error_name: String::new(),
        signature: String::new(),
        body: raw[body_start..body_end].to_vec(),
        fds: Vec::new(),
    };

    let mut off = 16usize;
    while off < end {
        if off + 2 > end {
            return Err("truncated dbus header field".to_string());
        }
        let code = raw[off];
        off += 1;
        let glen = raw[off] as usize;
        off += 1;
        if off + glen + 1 > end || glen == 0 {
            return Err("truncated dbus field signature".to_string());
        }
        let vsig0 = raw[off];
        off += glen + 1;
        off = align(off, dbus_type_align(vsig0));
        match vsig0 {
            b's' | b'o' => {
                if off + 4 > end {
                    return Err("truncated dbus header string".to_string());
                }
                let n = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
                let str_end = off + 4 + n;
                if str_end + 1 > end {
                    return Err("truncated dbus header string body".to_string());
                }
                let s = String::from_utf8_lossy(&raw[off + 4..str_end]).into_owned();
                off = str_end + 1;
                match code {
                    DBUS_FIELD_PATH => m.path = s,
                    DBUS_FIELD_INTERFACE => m.iface = s,
                    DBUS_FIELD_MEMBER => m.member = s,
                    DBUS_FIELD_ERROR_NAME => m.error_name = s,
                    DBUS_FIELD_SIGNATURE => m.signature = s,
                    _ => {}
                }
            }
            b'g' => {
                if off + 1 > end {
                    return Err("truncated dbus header sig".to_string());
                }
                let n = raw[off] as usize;
                off += 1;
                if off + n + 1 > end {
                    return Err("truncated dbus header sig body".to_string());
                }
                let s = String::from_utf8_lossy(&raw[off..off + n]).into_owned();
                off += n + 1;
                if code == DBUS_FIELD_SIGNATURE {
                    m.signature = s;
                }
            }
            b'u' => {
                if off + 4 > end {
                    return Err("truncated dbus header u32".to_string());
                }
                let v = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
                off += 4;
                match code {
                    DBUS_FIELD_REPLY_SERIAL => m.reply_serial = v,
                    DBUS_FIELD_UNIX_FDS => m.unix_fds = v,
                    _ => {}
                }
            }
            b't' => {
                if off + 8 > end {
                    return Err("truncated dbus header u64".to_string());
                }
                off += 8;
            }
            b'y' => {
                off += 1;
            }
            _ => break,
        }
        off = align(off, 8);
    }

    Ok(m)
}

/// Creates a connected Unix stream socketpair where our end is a non-blocking
/// Tokio `UnixStream` and the peer end is a raw `OwnedFd` (with `CLOEXEC`)
/// ready to be transferred to QEMU via `SCM_RIGHTS` without ever registering
/// the peer end in Tokio's reactor.
pub fn unix_socketpair_handover() -> Result<(UnixStream, OwnedFd), String> {
    let (a, b) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        rustix::net::SocketFlags::empty(),
        None,
    )
    .map_err(|e| format!("socketpair: {e}"))?;

    for fd in [&a, &b] {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)
            .map_err(|e| format!("socketpair cloexec: {e}"))?;
    }

    let std_a = std::os::unix::net::UnixStream::from(a);
    std_a
        .set_nonblocking(true)
        .map_err(|e| format!("socketpair nonblocking: {e}"))?;
    let tok_a = UnixStream::from_std(std_a).map_err(|e| format!("tokio unix stream: {e}"))?;
    Ok((tok_a, b))
}

/// Creates a connected Unix stream socketpair with `CLOEXEC` and non-blocking set,
/// returning two Tokio `UnixStream`s.
pub fn unix_socketpair() -> Result<(UnixStream, UnixStream), String> {
    let (a, b) = rustix::net::socketpair(
        rustix::net::AddressFamily::UNIX,
        rustix::net::SocketType::STREAM,
        rustix::net::SocketFlags::empty(),
        None,
    )
    .map_err(|e| format!("socketpair: {e}"))?;

    for fd in [&a, &b] {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)
            .map_err(|e| format!("socketpair cloexec: {e}"))?;
    }

    let std_a = std::os::unix::net::UnixStream::from(a);
    let std_b = std::os::unix::net::UnixStream::from(b);
    std_a
        .set_nonblocking(true)
        .map_err(|e| format!("socketpair nonblocking: {e}"))?;
    std_b
        .set_nonblocking(true)
        .map_err(|e| format!("socketpair nonblocking: {e}"))?;

    let tok_a = UnixStream::from_std(std_a).map_err(|e| format!("tokio unix stream: {e}"))?;
    let tok_b = UnixStream::from_std(std_b).map_err(|e| format!("tokio unix stream: {e}"))?;
    Ok((tok_a, tok_b))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if !s.len().is_multiple_of(2) {
        return Err("odd hex length".to_string());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte 0x{b:02x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn dbus_auth_external_and_negotiate_unix_fd() {
        let (client_end, mut server_end) = unix_socketpair().unwrap();
        let srv = tokio::spawn(async move {
            let mut nul = [0u8; 1];
            server_end.read_exact(&mut nul).await.unwrap();
            assert_eq!(nul[0], 0);
            let mut buf = vec![0u8; 128];
            let n = server_end.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"AUTH EXTERNAL "));
            server_end
                .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
                .await
                .unwrap();

            let n = server_end.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"NEGOTIATE_UNIX_FD\r\n");
            server_end.write_all(b"AGREE_UNIX_FD\r\n").await.unwrap();

            let n = server_end.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"BEGIN\r\n");
        });

        let _conn = DBusConn::connect(client_end, true, "").await.unwrap();
        srv.await.unwrap();
    }

    #[tokio::test]
    async fn dbus_auth_falls_back_to_cookie_sha1_with_delayed_keyring_file() {
        let dir = std::env::temp_dir().join(format!(
            "sq-keyring-test-{}",
            rustix::process::getpid().as_raw_nonzero()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keyring_path = dir.join(COOKIE_AUTH_CONTEXT);
        let dir_str = dir.to_string_lossy().into_owned();

        let (client_end, mut server_end) = unix_socketpair().unwrap();
        let keyring_path_writer = keyring_path.clone();

        // Simulate GLib cold-start race: write keyring file 150ms AFTER auth starts!
        let writer = tokio::spawn(async move {
            sleep(Duration::from_millis(150)).await;
            std::fs::write(&keyring_path_writer, "42 1700000000 deadbeefcafebabe\n").unwrap();
        });

        let srv = tokio::spawn(async move {
            let mut nul = [0u8; 1];
            server_end.read_exact(&mut nul).await.unwrap();
            assert_eq!(nul[0], 0);
            let mut buf = vec![0u8; 256];
            let n = server_end.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"AUTH EXTERNAL "));
            // Reject EXTERNAL (simulating GLib >= 2.84 SO_PEERCRED pid=0).
            server_end
                .write_all(b"REJECTED EXTERNAL DBUS_COOKIE_SHA1\r\n")
                .await
                .unwrap();

            let n = server_end.read(&mut buf).await.unwrap();
            assert!(buf[..n].starts_with(b"AUTH DBUS_COOKIE_SHA1 "));
            let server_chal = "srvchal123456";
            let payload = format!("{COOKIE_AUTH_CONTEXT} 42 {server_chal}");
            let data_line = format!("DATA {}\r\n", hex_encode(payload.as_bytes()));
            server_end.write_all(data_line.as_bytes()).await.unwrap();

            let n = server_end.read(&mut buf).await.unwrap();
            let resp = std::str::from_utf8(&buf[..n]).unwrap().trim();
            let proof_hex = resp.strip_prefix("DATA ").unwrap();
            let proof = String::from_utf8(hex_decode(proof_hex).unwrap()).unwrap();
            let parts: Vec<&str> = proof.split(' ').collect();
            assert_eq!(parts.len(), 2);
            let expected =
                Sha1::digest(format!("{server_chal}:{}:deadbeefcafebabe", parts[0]).as_bytes());
            assert_eq!(parts[1], hex_encode(&expected));

            server_end
                .write_all(b"OK fedcba9876543210fedcba9876543210\r\n")
                .await
                .unwrap();
            let n = server_end.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"BEGIN\r\n");
        });

        let _conn = DBusConn::connect_with_timeouts(
            client_end,
            false,
            &dir_str,
            Duration::from_secs(5),
            Duration::from_secs(2),
            Duration::from_millis(25),
        )
        .await
        .expect("DBUS_COOKIE_SHA1 fallback must succeed after ENOENT retry");

        writer.await.unwrap();
        srv.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn call_and_read_message_preserve_scm_rights_fd() {
        let (a, b) = unix_socketpair().unwrap();
        let (pass_a, _pass_b) = unix_socketpair().unwrap();
        let mut sender = DBusConn::from_authenticated_stream(a);
        let mut receiver = DBusConn::from_authenticated_stream(b);

        let serial = sender
            .call(
                "/org/qemu/Display1/Console_0",
                "org.qemu.Display1.Console",
                "RegisterListener",
                "h",
                &[DBusVal::UnixFd(0)],
                Some(pass_a.as_fd()),
            )
            .await
            .unwrap();
        assert_eq!(serial, 1);

        let msg = receiver.read_message().await.unwrap();
        assert_eq!(msg.msg_type, DBUS_TYPE_METHOD_CALL);
        assert_eq!(msg.path, "/org/qemu/Display1/Console_0");
        assert_eq!(msg.iface, "org.qemu.Display1.Console");
        assert_eq!(msg.member, "RegisterListener");
        assert_eq!(msg.signature, "h");
        assert_eq!(msg.unix_fds, 1);
        assert_eq!(msg.fds.len(), 1);
        assert!(msg.fds[0].as_raw_fd() >= 0);
    }

    #[test]
    fn get_all_and_variant_interfaces_encoding() {
        let empty = encode_get_all_interfaces_reply(&[]);
        assert_eq!(empty, vec![0, 0, 0, 0]);

        let body = encode_get_all_interfaces_reply(&[
            "org.qemu.Display1.Listener.Unix.Map",
            "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2",
        ]);
        let dict_len = u32::from_le_bytes(body[0..4].try_into().unwrap()) as usize;
        assert_eq!(dict_len + 8, body.len());
        let (key, next) = parse_dbus_string(&body, 8).unwrap();
        assert_eq!(key, "Interfaces");
        assert_eq!(&body[next..next + 4], &[2, b'a', b's', 0]);

        let var = encode_variant_string_array(&["org.qemu.Display1.Listener.Unix.Map"]);
        assert_eq!(&var[0..4], &[2, b'a', b's', 0]);
        let (iface, _) = parse_dbus_string(&var, 8).unwrap();
        assert_eq!(iface, "org.qemu.Display1.Listener.Unix.Map");
    }

    #[test]
    fn encodes_double_8_byte_aligned_and_roundtrips_arrays() {
        let mut buf = Vec::new();
        enc_basic(&mut buf, &DBusVal::Uint32(7), 0);
        enc_basic(&mut buf, &DBusVal::Double(123.5), 0);
        assert_eq!(buf.len(), 16);
        assert_eq!(&buf[4..8], &[0, 0, 0, 0]);
        assert_eq!(f64::from_le_bytes(buf[8..16].try_into().unwrap()), 123.5);

        let mut arr = Vec::new();
        enc_string_array(&mut arr, &["text/plain;charset=utf-8", "UTF8_STRING"], 0);
        let (items, next) = parse_dbus_string_array(&arr, 0).unwrap();
        assert_eq!(items, vec!["text/plain;charset=utf-8", "UTF8_STRING"]);
        assert_eq!(next, arr.len());

        let mut raw = Vec::new();
        enc_byte_array(&mut raw, b"hello", 0);
        let (got, end) = parse_dbus_byte_array(&raw, 0).unwrap();
        assert_eq!(got, b"hello");
        assert_eq!(end, raw.len());
    }
}
