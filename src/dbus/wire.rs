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

/// Decoded incoming D-Bus message with attached `SCM_RIGHTS` file descriptors.
#[derive(Debug, Default)]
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

impl DBusMessage {
    /// Resets message contents while preserving heap capacities of `path`,
    /// `iface`, `member`, `error_name`, `signature`, `body`, and `fds` for
    /// zero-allocation steady-state hot-loop reads via
    /// [`DBusConn::read_message_into`].
    pub fn clear_for_reuse(&mut self) {
        self.msg_type = 0;
        self.flags = 0;
        self.serial = 0;
        self.reply_serial = 0;
        self.unix_fds = 0;
        self.path.clear();
        self.iface.clear();
        self.member.clear();
        self.error_name.clear();
        self.signature.clear();
        self.body.clear();
        if self.body.capacity() > WIRE_BUF_SHRINK_THRESHOLD {
            self.body = Vec::new();
        }
        self.fds.clear();
    }
}

/// Initial capacity of the reusable per-writer message encoding scratch buffer.
/// Every hot-path input call (`SetAbsPosition`, `RelMotion`, `Press`, ...) is
/// well below this, so steady-state encoding performs zero heap allocations.
pub const WRITER_SCRATCH_INITIAL_CAP: usize = 512;

/// Scratch buffers that grew beyond this (e.g. a 1 MiB clipboard reply) are
/// released after the write so multi-hour sessions never pin large buffers.
pub const WRITER_SCRATCH_RETAIN_CAP: usize = 64 * 1024;

/// One authenticated peer-to-peer D-Bus connection over a Unix stream.
pub struct DBusConn {
    writer: DBusWriter,
    buf: Vec<u8>,
    read_off: usize,
    write_off: usize,
    last_large_msg: Option<Instant>,
    fds: VecDeque<OwnedFd>,
}

/// Read half of a split `DBusConn`, enabling concurrent reads (e.g. incoming
/// `org.qemu.Display1.Clipboard` calls) without holding the write mutex.
pub struct DBusReader {
    stream: Arc<UnixStream>,
    buf: Vec<u8>,
    read_off: usize,
    write_off: usize,
    last_large_msg: Option<Instant>,
    fds: VecDeque<OwnedFd>,
}

/// Write half of a split `DBusConn`.
///
/// Owns a reusable `scratch` encoding buffer so every outgoing message is
/// marshalled in a single pass with zero per-call heap allocations.
pub struct DBusWriter {
    stream: Arc<UnixStream>,
    serial: u32,
    scratch: Vec<u8>,
}

/// Source of an outgoing message body: pre-encoded bytes or typed arguments
/// marshalled directly into the writer's scratch buffer.
#[derive(Clone, Copy)]
enum BodySrc<'b, 'a> {
    Raw(&'b [u8]),
    Args(&'b [DBusVal<'a>]),
}

impl DBusConn {
    fn with_stream(stream: UnixStream, initial_buf_len: usize) -> Self {
        Self {
            writer: DBusWriter::new(Arc::new(stream)),
            buf: vec![0u8; initial_buf_len],
            read_off: 0,
            write_off: 0,
            last_large_msg: None,
            fds: VecDeque::new(),
        }
    }

    /// Splits this connection into independent async read and write halves.
    pub fn into_split(self) -> (DBusReader, DBusWriter) {
        let reader = DBusReader {
            stream: Arc::clone(&self.writer.stream),
            buf: self.buf,
            read_off: self.read_off,
            write_off: self.write_off,
            last_large_msg: self.last_large_msg,
            fds: self.fds,
        };
        (reader, self.writer)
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

        Ok(Self::with_stream(stream, WIRE_BUF_SHRINK_THRESHOLD))
    }

    /// Creates a `DBusConn` directly over an already-authenticated Unix stream
    /// (for unit tests).
    #[cfg(test)]
    pub(crate) fn from_authenticated_stream(stream: UnixStream) -> Self {
        Self::with_stream(stream, 16 * 1024)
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
        self.writer
            .call_raw(path, iface, member, sig, body, fd)
            .await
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
        self.writer.call(path, iface, member, sig, args, fd).await
    }

    /// Sends a D-Bus `METHOD_CALL` with a pre-encoded body and `NO_REPLY_EXPECTED`
    /// flag set (used for high-rate keyboard/pointer input and display resize).
    pub async fn call_no_reply_raw(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        self.writer
            .call_no_reply_raw(path, iface, member, sig, body)
            .await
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
        self.writer
            .call_no_reply(path, iface, member, sig, args)
            .await
    }

    /// Sends a `METHOD_RETURN` replying to `reply_to`.
    pub async fn reply_method_return(
        &mut self,
        reply_to: u32,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        self.writer.reply_method_return(reply_to, sig, body).await
    }

    /// Sends a D-Bus `ERROR` replying to `reply_to`.
    pub async fn reply_error(
        &mut self,
        reply_to: u32,
        err_name: &str,
        err_msg: &str,
    ) -> Result<(), String> {
        self.writer.reply_error(reply_to, err_name, err_msg).await
    }

    /// Reads one complete D-Bus message, attaching any `SCM_RIGHTS` FDs declared
    /// by its `UNIX_FDS` header field.
    pub async fn read_message(&mut self) -> Result<DBusMessage, String> {
        let mut msg = DBusMessage::default();
        self.read_message_into(&mut msg).await?;
        Ok(msg)
    }

    /// Reads one complete D-Bus message into `out`, reusing its heap capacities
    /// for zero-allocation steady-state hot-loop parsing (`UpdateMap`,
    /// `UpdateDMABUF`, `MouseSet`, etc.).
    pub async fn read_message_into(&mut self, out: &mut DBusMessage) -> Result<(), String> {
        read_message_parts_into(
            &self.writer.stream,
            &mut self.buf,
            &mut self.read_off,
            &mut self.write_off,
            &mut self.last_large_msg,
            &mut self.fds,
            out,
        )
        .await
    }
}

impl DBusReader {
    /// Reads one complete D-Bus message from the split read half.
    pub async fn read_message(&mut self) -> Result<DBusMessage, String> {
        let mut msg = DBusMessage::default();
        read_message_parts_into(
            &self.stream,
            &mut self.buf,
            &mut self.read_off,
            &mut self.write_off,
            &mut self.last_large_msg,
            &mut self.fds,
            &mut msg,
        )
        .await?;
        Ok(msg)
    }
}

impl DBusWriter {
    fn new(stream: Arc<UnixStream>) -> Self {
        Self {
            stream,
            serial: 0,
            scratch: Vec::with_capacity(WRITER_SCRATCH_INITIAL_CAP),
        }
    }

    fn next_serial(&mut self) -> u32 {
        self.serial = self.serial.wrapping_add(1).max(1);
        self.serial
    }

    /// Writes the message currently encoded in `scratch` (optionally passing
    /// `fd` via `SCM_RIGHTS`), then releases oversized scratch capacity.
    async fn send_scratch(&mut self, fd: Option<BorrowedFd<'_>>) -> Result<(), String> {
        let res = write_all_unix(&self.stream, &self.scratch, fd).await;
        if self.scratch.capacity() > WRITER_SCRATCH_RETAIN_CAP {
            self.scratch = Vec::with_capacity(WRITER_SCRATCH_INITIAL_CAP);
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_method_call(
        &mut self,
        flags: u8,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: BodySrc<'_, '_>,
        fd: Option<BorrowedFd<'_>>,
    ) -> Result<u32, String> {
        let serial = self.next_serial();
        encode_method_call(
            &mut self.scratch,
            serial,
            flags,
            path,
            iface,
            member,
            sig,
            body,
            fd.is_some(),
        );
        self.send_scratch(fd).await?;
        Ok(serial)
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
        self.send_method_call(0, path, iface, member, sig, BodySrc::Raw(body), fd)
            .await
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
        self.send_method_call(0, path, iface, member, sig, BodySrc::Args(args), fd)
            .await
    }

    pub async fn call_no_reply_raw(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        self.send_method_call(
            DBUS_FLAG_NO_REPLY_EXPECTED,
            path,
            iface,
            member,
            sig,
            BodySrc::Raw(body),
            None,
        )
        .await
        .map(|_| ())
    }

    /// Sends a `NO_REPLY_EXPECTED` method call, marshalling `args` directly
    /// into the reusable scratch buffer (zero heap allocations on the hot
    /// keyboard / pointer / touch input path).
    pub async fn call_no_reply(
        &mut self,
        path: &str,
        iface: &str,
        member: &str,
        sig: &str,
        args: &[DBusVal<'_>],
    ) -> Result<(), String> {
        self.send_method_call(
            DBUS_FLAG_NO_REPLY_EXPECTED,
            path,
            iface,
            member,
            sig,
            BodySrc::Args(args),
            None,
        )
        .await
        .map(|_| ())
    }

    pub async fn reply_method_return(
        &mut self,
        reply_to: u32,
        sig: &str,
        body: &[u8],
    ) -> Result<(), String> {
        let serial = self.next_serial();
        encode_method_return(&mut self.scratch, serial, reply_to, sig, body);
        self.send_scratch(None).await
    }

    pub async fn reply_error(
        &mut self,
        reply_to: u32,
        err_name: &str,
        err_msg: &str,
    ) -> Result<(), String> {
        let serial = self.next_serial();
        encode_error(&mut self.scratch, serial, reply_to, err_name, err_msg);
        self.send_scratch(None).await
    }
}

/// Starts a little-endian D-Bus message in `out` (cleared first) with
/// placeholder body-length and header-field-array-length words.
fn begin_header(out: &mut Vec<u8>, msg_type: u8, flags: u8, serial: u32) {
    out.clear();
    out.extend_from_slice(&[b'l', msg_type, flags, 1, 0, 0, 0, 0]);
    out.extend_from_slice(&serial.to_le_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
}

/// Appends one `(yv)` header field struct (8-byte aligned). Offsets are
/// absolute within the message, which starts 8-byte aligned.
fn push_header_field(out: &mut Vec<u8>, code: u8, val: &DBusVal<'_>) {
    let pad = align(out.len(), 8) - out.len();
    out.resize(out.len() + pad, 0);
    out.extend_from_slice(&[code, 1, val.sig_byte(), 0]);
    enc_basic(out, val, 0);
}

/// Patches the header-field array length, pads to the 8-byte body boundary,
/// and returns the body start offset.
fn end_header(out: &mut Vec<u8>) -> usize {
    let fb_len = (out.len() - 16) as u32;
    out[12..16].copy_from_slice(&fb_len.to_le_bytes());
    let pad = align(out.len(), 8) - out.len();
    out.resize(out.len() + pad, 0);
    out.len()
}

/// Appends `body` at the (8-byte aligned) body start and patches the body length.
fn finish_body(out: &mut Vec<u8>, body_start: usize, body: BodySrc<'_, '_>) {
    match body {
        BodySrc::Raw(raw) => out.extend_from_slice(raw),
        BodySrc::Args(args) => {
            for a in args {
                // `body_start` is 8-byte aligned, so absolute alignment equals
                // body-relative alignment.
                enc_basic(out, a, 0);
            }
        }
    }
    let blen = (out.len() - body_start) as u32;
    out[4..8].copy_from_slice(&blen.to_le_bytes());
}

/// Single-pass `METHOD_CALL` marshaller into a reusable buffer.
#[allow(clippy::too_many_arguments)]
fn encode_method_call(
    out: &mut Vec<u8>,
    serial: u32,
    flags: u8,
    path: &str,
    iface: &str,
    member: &str,
    sig: &str,
    body: BodySrc<'_, '_>,
    with_fd: bool,
) {
    begin_header(out, DBUS_TYPE_METHOD_CALL, flags, serial);
    push_header_field(out, DBUS_FIELD_PATH, &DBusVal::ObjPath(path));
    push_header_field(out, DBUS_FIELD_INTERFACE, &DBusVal::Str(iface));
    push_header_field(out, DBUS_FIELD_MEMBER, &DBusVal::Str(member));
    if !sig.is_empty() {
        push_header_field(out, DBUS_FIELD_SIGNATURE, &DBusVal::Sig(sig));
    }
    if with_fd {
        push_header_field(out, DBUS_FIELD_UNIX_FDS, &DBusVal::Uint32(1));
    }
    let body_start = end_header(out);
    finish_body(out, body_start, body);
}

/// Single-pass `METHOD_RETURN` marshaller into a reusable buffer.
fn encode_method_return(out: &mut Vec<u8>, serial: u32, reply_to: u32, sig: &str, body: &[u8]) {
    begin_header(out, DBUS_TYPE_METHOD_RETURN, 0, serial);
    push_header_field(out, DBUS_FIELD_REPLY_SERIAL, &DBusVal::Uint32(reply_to));
    if !sig.is_empty() {
        push_header_field(out, DBUS_FIELD_SIGNATURE, &DBusVal::Sig(sig));
    }
    let body_start = end_header(out);
    finish_body(out, body_start, BodySrc::Raw(body));
}

/// Single-pass `ERROR` marshaller (`s` error message body) into a reusable buffer.
fn encode_error(out: &mut Vec<u8>, serial: u32, reply_to: u32, err_name: &str, err_msg: &str) {
    begin_header(out, DBUS_TYPE_ERROR, 0, serial);
    push_header_field(out, DBUS_FIELD_ERROR_NAME, &DBusVal::Str(err_name));
    push_header_field(out, DBUS_FIELD_REPLY_SERIAL, &DBusVal::Uint32(reply_to));
    push_header_field(out, DBUS_FIELD_SIGNATURE, &DBusVal::Sig("s"));
    let body_start = end_header(out);
    finish_body(out, body_start, BodySrc::Args(&[DBusVal::Str(err_msg)]));
}

const MAX_QUEUED_FDS: usize = 256;
const WIRE_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;
const WIRE_INCREMENTAL_GROW: usize = 256 * 1024;
const WIRE_LARGE_RETAIN_WINDOW: Duration = Duration::from_secs(2);
const WIRE_MAX_MSG_BYTES: usize = 128 * 1024 * 1024;

async fn read_message_parts_into(
    stream: &UnixStream,
    buf: &mut Vec<u8>,
    read_off: &mut usize,
    write_off: &mut usize,
    last_large_msg: &mut Option<Instant>,
    fds: &mut VecDeque<OwnedFd>,
    out: &mut DBusMessage,
) -> Result<(), String> {
    loop {
        let avail = *write_off - *read_off;
        if avail >= 16 {
            let slice = &buf[*read_off..*write_off];
            let blen = u32::from_le_bytes(slice[4..8].try_into().unwrap()) as usize;
            let hlen = u32::from_le_bytes(slice[12..16].try_into().unwrap()) as usize;
            let hdr_end = align(16usize.saturating_add(hlen), 8);
            let total = hdr_end.saturating_add(blen);
            if total > WIRE_MAX_MSG_BYTES {
                return Err(format!("dbus message too large ({total} bytes)"));
            }
            if avail >= total {
                if total > WIRE_BUF_SHRINK_THRESHOLD {
                    *last_large_msg = Some(Instant::now());
                }
                let raw = &buf[*read_off..*read_off + total];
                parse_message_into(raw, out)?;
                *read_off += total;
                let buf_drained = *read_off == *write_off;
                if buf_drained {
                    *read_off = 0;
                    *write_off = 0;
                    // Delay shrinking oversized buffers while inline frames are
                    // streaming so we never mmap/munmap 8.3 MiB on every frame,
                    // while still reclaiming after 2s idle.
                    if buf.len() > WIRE_BUF_SHRINK_THRESHOLD
                        && last_large_msg.is_none_or(|t| t.elapsed() >= WIRE_LARGE_RETAIN_WINDOW)
                    {
                        buf.truncate(WIRE_BUF_SHRINK_THRESHOLD);
                        buf.shrink_to(WIRE_BUF_SHRINK_THRESHOLD);
                        *last_large_msg = None;
                    }
                } else if *read_off >= 256 * 1024 {
                    let rem = *write_off - *read_off;
                    buf.copy_within(*read_off..*write_off, 0);
                    *read_off = 0;
                    *write_off = rem;
                }
                let want = out.unix_fds as usize;
                for _ in 0..want {
                    if let Some(fd) = fds.pop_front() {
                        out.fds.push(fd);
                    } else {
                        break;
                    }
                }
                // Only drop leftover surplus FDs when the byte buffer is fully
                // drained (`avail == total`); when `avail > total`, remaining
                // FDs may belong to pipelined D-Bus messages still in `buf`.
                if buf_drained && !fds.is_empty() {
                    fds.clear();
                }
                return Ok(());
            }
            // Grow incrementally in bounded chunks so a crafted 16-byte header
            // claiming 128 MiB cannot force a giant upfront allocation, while
            // reading directly into `buf` with zero intermediate `rbuf` copy.
            let spare = buf.len() - *write_off;
            let want_more = (total - avail).min(WIRE_INCREMENTAL_GROW);
            if spare < want_more {
                if *read_off > 0 {
                    let rem = *write_off - *read_off;
                    buf.copy_within(*read_off..*write_off, 0);
                    *read_off = 0;
                    *write_off = rem;
                }
                let spare_after = buf.len() - *write_off;
                if spare_after < want_more {
                    let new_len = (*write_off + want_more).min(WIRE_MAX_MSG_BYTES);
                    if new_len > buf.len() {
                        buf.resize(new_len, 0);
                    }
                }
            }
        } else if *write_off == buf.len() {
            if *read_off > 0 {
                let rem = *write_off - *read_off;
                buf.copy_within(*read_off..*write_off, 0);
                *read_off = 0;
                *write_off = rem;
            } else {
                let new_len = (buf.len() + WIRE_BUF_SHRINK_THRESHOLD).min(WIRE_MAX_MSG_BYTES);
                buf.resize(new_len, 0);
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
            let mut iov = [IoSliceMut::new(&mut buf[*write_off..])];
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
                if fds.len().saturating_add(got_fds.len()) > MAX_QUEUED_FDS {
                    return Err("dbus queued FD limit exceeded".to_string());
                }
                fds.extend(got_fds);
                *write_off += n;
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
    let mut need_wait = false;
    while sent < data.len() {
        if need_wait {
            stream
                .writable()
                .await
                .map_err(|e| format!("dbus write wait: {e}"))?;
            need_wait = false;
        }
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
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                need_wait = true;
            }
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

fn assign_lossy_utf8(dst: &mut String, raw: &[u8]) {
    dst.clear();
    match std::str::from_utf8(raw) {
        Ok(valid) => dst.push_str(valid),
        Err(_) => dst.push_str(&String::from_utf8_lossy(raw)),
    }
}

/// Parses one complete little-endian D-Bus wire message.
pub fn parse_message(raw: &[u8]) -> Result<DBusMessage, String> {
    let mut m = DBusMessage::default();
    parse_message_into(raw, &mut m)?;
    Ok(m)
}

/// Parses one complete little-endian D-Bus wire message into `m`, reusing its
/// `String` and `Vec` capacities so steady-state hot-loop parsing performs zero
/// heap allocations.
pub fn parse_message_into(raw: &[u8], m: &mut DBusMessage) -> Result<(), String> {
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

    m.clear_for_reuse();
    m.msg_type = msg_type;
    m.flags = flags;
    m.serial = serial;
    m.body.extend_from_slice(&raw[body_start..body_end]);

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
                if off.checked_add(4).is_none_or(|o| o > end) {
                    return Err("truncated dbus header string".to_string());
                }
                let n = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap()) as usize;
                let str_start = off + 4;
                let Some(str_end) = str_start.checked_add(n) else {
                    return Err("dbus header string length overflow".to_string());
                };
                if str_end.checked_add(1).is_none_or(|o| o > end) {
                    return Err("truncated dbus header string body".to_string());
                }
                let bytes = &raw[str_start..str_end];
                off = str_end + 1;
                match code {
                    DBUS_FIELD_PATH => assign_lossy_utf8(&mut m.path, bytes),
                    DBUS_FIELD_INTERFACE => assign_lossy_utf8(&mut m.iface, bytes),
                    DBUS_FIELD_MEMBER => assign_lossy_utf8(&mut m.member, bytes),
                    DBUS_FIELD_ERROR_NAME => assign_lossy_utf8(&mut m.error_name, bytes),
                    DBUS_FIELD_SIGNATURE => assign_lossy_utf8(&mut m.signature, bytes),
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
                let bytes = &raw[off..off + n];
                off += n + 1;
                if code == DBUS_FIELD_SIGNATURE {
                    assign_lossy_utf8(&mut m.signature, bytes);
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
                if off.checked_add(1).is_none_or(|o| o > end) {
                    return Err("truncated dbus header byte".to_string());
                }
                off += 1;
            }
            _ => break,
        }
        off = align(off, 8);
    }

    Ok(())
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

    /// Verbatim copy of the previous multi-allocation marshaller, kept as a
    /// byte-for-byte reference for the single-pass scratch encoder.
    fn reference_marshal(
        msg_type: u8,
        flags: u8,
        serial: u32,
        fields: &mut [(u8, DBusVal<'_>)],
        body: &[u8],
    ) -> Vec<u8> {
        fields.sort_by_key(|f| f.0);
        let mut fb = Vec::with_capacity(128);
        for (code, val) in fields.iter() {
            let pad = align(fb.len(), 8) - fb.len();
            fb.resize(fb.len() + pad, 0);
            let mut e = Vec::with_capacity(32);
            e.push(*code);
            e.push(1);
            e.push(val.sig_byte());
            e.push(0);
            enc_basic(&mut e, val, 0);
            fb.extend_from_slice(&e);
        }
        let fb_len = fb.len();
        let hdr_pad = align(16 + fb_len, 8) - (16 + fb_len);
        let mut out = vec![b'l', msg_type, flags, 1];
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&(fb_len as u32).to_le_bytes());
        out.extend_from_slice(&fb);
        out.resize(out.len() + hdr_pad, 0);
        out.extend_from_slice(body);
        out
    }

    fn encode_args(args: &[DBusVal<'_>]) -> Vec<u8> {
        let mut body = Vec::new();
        for a in args {
            enc_basic(&mut body, a, 0);
        }
        body
    }

    #[test]
    fn single_pass_encoder_matches_reference_byte_for_byte() {
        type Case<'a> = (&'a str, &'a str, &'a str, &'a str, Vec<DBusVal<'a>>, bool);
        let cases: Vec<Case<'_>> = vec![
            (
                "/org/qemu/Display1/Console_0",
                "org.qemu.Display1.Mouse",
                "SetAbsPosition",
                "uu",
                vec![DBusVal::Uint32(1919), DBusVal::Uint32(1079)],
                false,
            ),
            (
                "/org/qemu/Display1/Console_1",
                "org.qemu.Display1.Mouse",
                "RelMotion",
                "ii",
                vec![DBusVal::Int32(-7), DBusVal::Int32(12)],
                false,
            ),
            (
                "/org/qemu/Display1/Console_0",
                "org.qemu.Display1.Keyboard",
                "Press",
                "u",
                vec![DBusVal::Uint32(0x1E)],
                false,
            ),
            (
                "/org/qemu/Display1/Console_0",
                "org.qemu.Display1.MultiTouch",
                "SendEvent",
                "utdd",
                vec![
                    DBusVal::Uint32(1),
                    DBusVal::Uint64(3),
                    DBusVal::Double(960.5),
                    DBusVal::Double(540.25),
                ],
                false,
            ),
            (
                "/org/qemu/Display1/Clipboard",
                "org.qemu.Display1.Clipboard",
                "Register",
                "",
                vec![],
                false,
            ),
            (
                "/org/qemu/Display1/Console_0",
                "org.qemu.Display1.Console",
                "RegisterListener",
                "h",
                vec![DBusVal::UnixFd(0)],
                true,
            ),
        ];
        let mut scratch = Vec::with_capacity(WRITER_SCRATCH_INITIAL_CAP);
        for (i, (path, iface, member, sig, args, with_fd)) in cases.into_iter().enumerate() {
            let serial = 41 + i as u32;
            for flags in [0, DBUS_FLAG_NO_REPLY_EXPECTED] {
                let body = encode_args(&args);
                let mut fields = vec![
                    (DBUS_FIELD_PATH, DBusVal::ObjPath(path)),
                    (DBUS_FIELD_INTERFACE, DBusVal::Str(iface)),
                    (DBUS_FIELD_MEMBER, DBusVal::Str(member)),
                ];
                if !sig.is_empty() {
                    fields.push((DBUS_FIELD_SIGNATURE, DBusVal::Sig(sig)));
                }
                if with_fd {
                    fields.push((DBUS_FIELD_UNIX_FDS, DBusVal::Uint32(1)));
                }
                let want =
                    reference_marshal(DBUS_TYPE_METHOD_CALL, flags, serial, &mut fields, &body);

                encode_method_call(
                    &mut scratch,
                    serial,
                    flags,
                    path,
                    iface,
                    member,
                    sig,
                    BodySrc::Args(&args),
                    with_fd,
                );
                assert_eq!(scratch, want, "args encoding mismatch for {member}");
                encode_method_call(
                    &mut scratch,
                    serial,
                    flags,
                    path,
                    iface,
                    member,
                    sig,
                    BodySrc::Raw(&body),
                    with_fd,
                );
                assert_eq!(scratch, want, "raw encoding mismatch for {member}");

                let parsed = parse_message(&scratch).unwrap();
                assert_eq!(parsed.flags, flags);
                assert_eq!(parsed.serial, serial);
                assert_eq!(parsed.member, member);
                assert_eq!(parsed.signature, sig);
                assert_eq!(parsed.body, body);
            }
        }

        // METHOD_RETURN with and without signature.
        for (sig, body) in [("", Vec::new()), ("ay", vec![3, 0, 0, 0, 1, 2, 3])] {
            let mut fields = vec![(DBUS_FIELD_REPLY_SERIAL, DBusVal::Uint32(77))];
            if !sig.is_empty() {
                fields.push((DBUS_FIELD_SIGNATURE, DBusVal::Sig(sig)));
            }
            let want = reference_marshal(DBUS_TYPE_METHOD_RETURN, 0, 9, &mut fields, &body);
            encode_method_return(&mut scratch, 9, 77, sig, &body);
            assert_eq!(scratch, want);
        }

        // ERROR replies carry an `s` message body.
        let err_body = encode_args(&[DBusVal::Str("clipboard empty")]);
        let mut fields = vec![
            (
                DBUS_FIELD_ERROR_NAME,
                DBusVal::Str("org.qemu.Display1.Error.Failed"),
            ),
            (DBUS_FIELD_REPLY_SERIAL, DBusVal::Uint32(5)),
            (DBUS_FIELD_SIGNATURE, DBusVal::Sig("s")),
        ];
        let want = reference_marshal(DBUS_TYPE_ERROR, 0, 10, &mut fields, &err_body);
        encode_error(
            &mut scratch,
            10,
            5,
            "org.qemu.Display1.Error.Failed",
            "clipboard empty",
        );
        assert_eq!(scratch, want);
    }

    #[tokio::test]
    async fn writer_reuses_scratch_without_reallocating_and_sheds_oversized_buffers() {
        let (a, b) = unix_socketpair().unwrap();
        let (_reader, mut writer) = DBusConn::from_authenticated_stream(a).into_split();
        let mut peer = DBusConn::from_authenticated_stream(b);

        writer
            .call_no_reply(
                "/org/qemu/Display1/Console_0",
                "org.qemu.Display1.Mouse",
                "SetAbsPosition",
                "uu",
                &[DBusVal::Uint32(1), DBusVal::Uint32(2)],
            )
            .await
            .unwrap();
        let ptr = writer.scratch.as_ptr();
        let cap = writer.scratch.capacity();
        assert_eq!(cap, WRITER_SCRATCH_INITIAL_CAP);

        // 1,000 hot-path input calls never reallocate the scratch buffer.
        let drain = tokio::spawn(async move {
            for i in 0..1001u32 {
                let m = peer.read_message().await.unwrap();
                assert_eq!(m.flags, DBUS_FLAG_NO_REPLY_EXPECTED);
                if i == 0 {
                    assert_eq!(m.member, "SetAbsPosition");
                }
            }
            peer
        });
        for i in 0..1000u32 {
            writer
                .call_no_reply(
                    "/org/qemu/Display1/Console_0",
                    "org.qemu.Display1.Keyboard",
                    if i % 2 == 0 { "Press" } else { "Release" },
                    "u",
                    &[DBusVal::Uint32(0x1E)],
                )
                .await
                .unwrap();
            assert_eq!(writer.scratch.as_ptr(), ptr);
            assert_eq!(writer.scratch.capacity(), cap);
        }
        let mut peer = drain.await.unwrap();

        // A one-off 256 KiB body grows the scratch, which is released afterwards.
        let big = vec![0x5Au8; 256 * 1024];
        let recv = tokio::spawn(async move { peer.read_message().await.unwrap() });
        writer
            .call_no_reply_raw(
                "/org/qemu/Display1/Clipboard",
                "org.qemu.Display1.Clipboard",
                "Blob",
                "",
                &big,
            )
            .await
            .unwrap();
        assert!(writer.scratch.capacity() <= WRITER_SCRATCH_RETAIN_CAP);
        assert_eq!(recv.await.unwrap().body.len(), big.len());
    }

    #[tokio::test]
    async fn read_message_parts_shrinks_large_buf_and_drops_surplus_fds_only_when_drained() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut sender = DBusConn::from_authenticated_stream(a);
        let mut receiver = DBusConn::from_authenticated_stream(b);

        // Send a 256 KiB message with no FDs: while streaming large frames,
        // `buf` stays allocated to avoid per-frame mmap/munmap churn, then
        // shrinks to <= 64 KiB once the retention window expires on a drained read.
        let big = vec![0xABu8; 256 * 1024];
        let send_task = tokio::spawn(async move {
            sender
                .call_no_reply_raw("/o", "org.test.I", "Big", "", &big)
                .await
                .unwrap();
            sender
                .call_no_reply_raw("/o", "org.test.I", "Small", "", &[1, 2, 3, 4])
                .await
                .unwrap();
            sender
        });
        let msg = receiver.read_message().await.unwrap();
        assert_eq!(msg.body.len(), 256 * 1024);
        assert_eq!(receiver.read_off, 0);
        assert_eq!(receiver.write_off, 0);
        assert!(receiver.buf.capacity() >= 256 * 1024);

        // Expire the large-buffer retention window and read a small message -> shrinks back.
        receiver.last_large_msg =
            Some(Instant::now() - WIRE_LARGE_RETAIN_WINDOW - Duration::from_secs(1));
        let small = receiver.read_message().await.unwrap();
        assert_eq!(small.member, "Small");
        assert_eq!(small.body, vec![1, 2, 3, 4]);
        assert_eq!(receiver.read_off, 0);
        assert_eq!(receiver.write_off, 0);
        assert!(receiver.buf.capacity() <= WIRE_BUF_SHRINK_THRESHOLD);
        let _sender = send_task.await.unwrap();
    }

    #[tokio::test]
    async fn read_message_into_reuses_header_and_body_capacities_without_reallocating() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut sender = DBusConn::from_authenticated_stream(a);
        let mut receiver = DBusConn::from_authenticated_stream(b);

        let send_task = tokio::spawn(async move {
            for i in 0..8u32 {
                sender
                    .call_no_reply(
                        "/org/qemu/Display1/Listener",
                        "org.qemu.Display1.Listener.Unix.Map",
                        "UpdateMap",
                        "iiii",
                        &[
                            DBusVal::Int32(i as i32),
                            DBusVal::Int32(0),
                            DBusVal::Int32(1920),
                            DBusVal::Int32(1080),
                        ],
                    )
                    .await
                    .unwrap();
            }
            sender
        });

        let mut msg = DBusMessage::default();
        receiver.read_message_into(&mut msg).await.unwrap();
        assert_eq!(msg.member, "UpdateMap");
        let path_ptr = msg.path.as_ptr();
        let iface_ptr = msg.iface.as_ptr();
        let member_ptr = msg.member.as_ptr();
        let body_ptr = msg.body.as_ptr();

        for i in 1..8u32 {
            receiver.read_message_into(&mut msg).await.unwrap();
            assert_eq!(msg.member, "UpdateMap");
            assert_eq!(u32::from_le_bytes(msg.body[0..4].try_into().unwrap()), i);
            assert_eq!(msg.path.as_ptr(), path_ptr);
            assert_eq!(msg.iface.as_ptr(), iface_ptr);
            assert_eq!(msg.member.as_ptr(), member_ptr);
            assert_eq!(msg.body.as_ptr(), body_ptr);
        }
        let _sender = send_task.await.unwrap();
    }
}
