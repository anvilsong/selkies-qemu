//! Transparent `:8080` HTTP + WebSocket UI proxy (`ENABLE_UI_TOOLS=true`).
//!
//! When enabled, `selkies` runs on loopback `127.0.0.1:<internal_port>` and this
//! module fronts `SELKIES_BIND_HOST:SELKIES_PORT`:
//! - Non-`/sq/*` HTTP & WebSocket paths proxy transparently (raw
//!   `copy_bidirectional` for `/api/websockets` — zero latency overhead).
//! - `GET /` (`text/html` root only, non-view-only sessions) injects
//!   `<link rel="stylesheet" href="./sq/drawer.css">` and
//!   `<script defer src="./sq/drawer.js"></script>` before `</body>`.
//! - Serves embedded zero-CDN UI assets (`/sq/drawer.css`, `/sq/drawer.js`,
//!   `/sq/serial`, `/sq/files`), `/sq/meta`, RFC 6455 `/sq/serial/ws` (with
//!   first-frame JSON auth, exclusive lease handoff, backlog replay, break, and
//!   HID bootstrap), and canonicalized jailed `/sq/files/*`.
//! - View-only Basic auth sessions skip drawer HTML injection and receive
//!   `403 Forbidden` on every `/sq` and `/sq/*` path regardless of `UI_TOOLS_AUTH`.
//!
//! **Security invariant**: NEVER log auth tokens, serial terminal I/O, or file
//! contents.

use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, Semaphore, mpsc, watch};
use tracing::{debug, info, warn};

use crate::automation::{FrameSnapshotHub, inject_serial_bootstrap_hid_raw};
use crate::checkpoints::{CheckpointError, CheckpointManager, CheckpointMode};
use crate::config::{Backend, Config, UiToolsAuthMode};
use crate::dbus::serial::{
    BOOTSTRAP_READY_SENTINEL, BOOTSTRAP_STAGE1_SENTINEL, BootstrapOs, DEFAULT_BOOTSTRAP_IDLE_SECS,
    DEFAULT_BOOTSTRAP_READY_TIMEOUT_MS, DEFAULT_LEASE_TTL_MS, MAX_READ_BYTES, SerialConsoleManager,
    build_bootstrap_spec,
};
use crate::files_api::{
    DownloadTarget, FilesError, JailedFiles, STREAM_BUF_BYTES, TransferConfig, TransferManager,
    open_regular_nofollow, parse_byte_range,
};
use crate::qmp::{QmpClient, SharedQmp};
use crate::types::InputEvent;

const MAX_PROXY_HEADER_BYTES: usize = 32 * 1024;
const MAX_HTML_INJECT_BYTES: usize = 2 * 1024 * 1024;
const MAX_PROXY_CONNECTIONS: usize = 256;
const PROXY_BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const UPSTREAM_HTML_READ_TIMEOUT: Duration = Duration::from_secs(15);
const WS_AUTH_TIMEOUT: Duration = Duration::from_secs(30);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_WS_FRAME_BYTES: usize = 64 * 1024;
const MAX_WS_CONTROL_FRAME_BYTES: usize = 125;

pub(crate) const DRAWER_CSS: &str = include_str!("../ui/drawer.css");
pub(crate) const DRAWER_JS: &str = include_str!("../ui/drawer.js");
pub(crate) const SERIAL_HTML: &str = include_str!("../ui/serial.html");
pub(crate) const FILES_HTML: &str = include_str!("../ui/files.html");
pub(crate) const CHECKPOINTS_HTML: &str = include_str!("../ui/checkpoints.html");

#[derive(Clone)]
pub struct UiProxyConfig {
    pub listen_addr: String,
    pub upstream_addr: String,
    pub serial_enabled: bool,
    pub token: Option<String>,
    pub basic_auth: Option<(String, String)>,
    pub viewonly_password: Option<String>,
    pub auth_mode: UiToolsAuthMode,
    pub files: JailedFiles,
    pub qmp_socket: Option<PathBuf>,
    pub backend: Backend,
    pub guest_os: Option<String>,
}

impl UiProxyConfig {
    pub fn from_config(cfg: &Config) -> Self {
        let host = if cfg.selkies_bind_host.trim().is_empty() {
            "0.0.0.0"
        } else {
            cfg.selkies_bind_host.trim()
        };
        let listen_addr = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]:{}", cfg.selkies_port)
        } else {
            format!("{host}:{}", cfg.selkies_port)
        };
        let upstream_addr = format!("127.0.0.1:{}", cfg.effective_selkies_internal_port());
        let basic_auth = if cfg.auth_enabled() {
            Some((
                cfg.selkies_auth_user.clone(),
                cfg.selkies_auth_password.clone(),
            ))
        } else {
            None
        };
        let viewonly_password =
            (!cfg.viewonly_password.is_empty()).then(|| cfg.viewonly_password.clone());
        Self {
            listen_addr,
            upstream_addr,
            serial_enabled: cfg.backend == Backend::DBus && cfg.automation_enable_serial,
            token: cfg.automation_token.clone(),
            basic_auth,
            viewonly_password,
            auth_mode: cfg.ui_tools_auth,
            files: JailedFiles::new(PathBuf::from(&cfg.file_transfer_dir), cfg.file_transfers),
            qmp_socket: (!cfg.qmp_socket.is_empty()).then(|| PathBuf::from(&cfg.qmp_socket)),
            backend: cfg.backend,
            guest_os: cfg.guest_os.clone(),
        }
    }

    /// True only when `UI_TOOLS_AUTH=basic` AND read-write Basic auth is
    /// configured at the outer `:8080` gate (fail-closed otherwise).
    pub fn effective_basic_ui_auth(&self) -> bool {
        self.auth_mode == UiToolsAuthMode::Basic && self.basic_auth.is_some()
    }
}

pub struct UiProxyState {
    pub config: UiProxyConfig,
    pub serial: Option<Arc<SerialConsoleManager>>,
    pub transfers: Arc<TransferManager>,
    pub checkpoints: Option<Arc<CheckpointManager>>,
    pub hub: Option<Arc<FrameSnapshotHub>>,
    pub input_tx: Option<mpsc::Sender<InputEvent>>,
    pub qmp_socket: Option<PathBuf>,
    pub shared_qmp: Option<Arc<SharedQmp>>,
    pub detected_os_cache: RwLock<Option<&'static str>>,
    pub paste_type_busy: std::sync::atomic::AtomicBool,
    pub mobile_subscribers: Arc<std::sync::atomic::AtomicUsize>,
}

/// Runs the `:8080` transparent UI proxy until `shutdown` triggers.
pub async fn run_ui_proxy(
    config: UiProxyConfig,
    serial: Option<Arc<SerialConsoleManager>>,
    hub: Option<Arc<FrameSnapshotHub>>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let transfers = Arc::new(TransferManager::new(
        config.files.clone(),
        TransferConfig::default(),
    ));
    run_ui_proxy_full(config, serial, transfers, None, hub, input_tx, shutdown).await
}

/// Runs the `:8080` transparent UI proxy with shared [`TransferManager`] and
/// optional [`CheckpointManager`].
#[allow(clippy::too_many_arguments)]
pub async fn run_ui_proxy_full(
    config: UiProxyConfig,
    serial: Option<Arc<SerialConsoleManager>>,
    transfers: Arc<TransferManager>,
    checkpoints: Option<Arc<CheckpointManager>>,
    hub: Option<Arc<FrameSnapshotHub>>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_ui_proxy_with_qmp(
        config,
        serial,
        transfers,
        checkpoints,
        hub,
        input_tx,
        None,
        shutdown,
    )
    .await
}

/// Runs the `:8080` transparent UI proxy with shared [`TransferManager`],
/// optional [`CheckpointManager`], and optional [`SharedQmp`] live QMP handle.
#[allow(clippy::too_many_arguments)]
pub async fn run_ui_proxy_with_qmp(
    config: UiProxyConfig,
    serial: Option<Arc<SerialConsoleManager>>,
    transfers: Arc<TransferManager>,
    checkpoints: Option<Arc<CheckpointManager>>,
    hub: Option<Arc<FrameSnapshotHub>>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    shared_qmp: Option<Arc<SharedQmp>>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let listener = TcpListener::bind(&config.listen_addr)
        .await
        .map_err(|e| format!("bind ui_proxy {}: {e}", config.listen_addr))?;
    info!(
        target: "ui_proxy",
        listen = %config.listen_addr,
        upstream = %config.upstream_addr,
        auth_mode = config.auth_mode.as_str(),
        serial_enabled = config.serial_enabled,
        checkpoints_enabled = checkpoints.as_ref().is_some_and(|c| c.is_enabled()),
        files_mode = config.files.mode_name(),
        "UI tools proxy listening"
    );
    let qmp_socket = config.qmp_socket.clone();
    let state = Arc::new(UiProxyState {
        config,
        serial,
        transfers,
        checkpoints,
        hub,
        input_tx,
        qmp_socket,
        shared_qmp,
        detected_os_cache: RwLock::new(None),
        paste_type_busy: std::sync::atomic::AtomicBool::new(false),
        mobile_subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });

    let conn_sem = Arc::new(Semaphore::new(MAX_PROXY_CONNECTIONS));

    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((mut stream, _addr)) => {
                        let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(2),
                                write_json(&mut stream, 503, json!({"error": "too many concurrent connections"})),
                            ).await;
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let st = Arc::clone(&state);
                        let sd = shutdown.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(err) = handle_connection(stream, st, sd).await {
                                debug!(target: "ui_proxy", err = %err, "ui_proxy connection closed");
                            }
                        });
                    }
                    Err(err) => {
                        warn!(target: "ui_proxy", err = %err, "ui_proxy accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return Ok(());
                }
            }
        }
    }
}

pub(crate) struct ParsedHead {
    pub(crate) method: String,
    target: String,
    pub(crate) path: String,
    pub(crate) query: HashMap<String, String>,
    version: String,
    pub(crate) headers: HashMap<String, String>,
    raw_head: Vec<u8>,
    pub(crate) leftover: Vec<u8>,
}

impl ParsedHead {
    pub(crate) fn from_parts(
        method: String,
        path: String,
        query: HashMap<String, String>,
        headers: HashMap<String, String>,
        leftover: Vec<u8>,
    ) -> Self {
        Self {
            method,
            target: path.clone(),
            path,
            query,
            version: "HTTP/1.1".to_string(),
            headers,
            raw_head: Vec::new(),
            leftover,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SqToolAuth {
    pub(crate) basic_auth: Option<(String, String)>,
    pub(crate) token: Option<String>,
    pub(crate) auth_mode: UiToolsAuthMode,
}

impl SqToolAuth {
    pub(crate) fn from_ui_proxy(cfg: &UiProxyConfig) -> Self {
        Self {
            basic_auth: cfg.basic_auth.clone(),
            token: cfg.token.clone(),
            auth_mode: cfg.auth_mode,
        }
    }

    pub(crate) fn effective_basic_ui_auth(&self) -> bool {
        self.auth_mode == UiToolsAuthMode::Basic && self.basic_auth.is_some()
    }
}

async fn read_http_head<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<ParsedHead>> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() >= MAX_PROXY_HEADER_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP headers exceed 32 KiB",
            ));
        }
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF before HTTP headers",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let head_str = std::str::from_utf8(&buf[..header_end - 4])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 HTTP headers"))?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed HTTP request line",
        ));
    };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported HTTP version",
        ));
    }

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed HTTP header line",
            ));
        };
        let key = k.trim().to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "content-length" | "transfer-encoding" | "host" | "authorization" | "x-upload-offset"
        ) && headers.contains_key(&key)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "duplicate sensitive HTTP header",
            ));
        }
        headers.insert(key, v.trim().to_string());
    }
    let (path, query) =
        parse_query(target).map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))?;
    let raw_head = buf[..header_end].to_vec();
    let leftover = buf[header_end..].to_vec();

    Ok(Some(ParsedHead {
        method: method.to_string(),
        target: target.to_string(),
        path,
        query,
        version: version.to_string(),
        headers,
        raw_head,
        leftover,
    }))
}

/// Percent-decodes, collapses repeated slashes, and resolves `.`/`..` segments
/// to produce a clean path while preserving original segment case.
fn normalize_path_for_dispatch(raw_path: &str) -> String {
    let decoded = percent_decode(raw_path);
    let mut stack: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}

fn is_sq_dispatch_path(cleaned_path: &str) -> bool {
    let lower = cleaned_path.to_ascii_lowercase();
    lower == "/sq" || lower.starts_with("/sq/")
}

async fn handle_connection(
    mut stream: TcpStream,
    state: Arc<UiProxyState>,
    shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let req = match tokio::time::timeout(Duration::from_secs(15), read_http_head(&mut stream)).await
    {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData => {
            let _ = write_json(&mut stream, 400, json!({"error": "bad HTTP request"})).await;
            return Ok(());
        }
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            let _ = write_json(&mut stream, 408, json!({"error": "request header timeout"})).await;
            return Ok(());
        }
    };

    let norm_path = normalize_path_for_dispatch(&req.path);
    if is_sq_dispatch_path(&norm_path) {
        // Enforce view-only 403 BEFORE non-canonical 400 so view-only callers
        // receive 403 Forbidden on every /sq variant (case, dot-segments,
        // repeated slashes, percent-encoding).
        if classify_basic_auth(
            &req.headers,
            state.config.basic_auth.as_ref(),
            state.config.viewonly_password.as_deref(),
        ) == BasicAuthRole::ViewOnly
        {
            return write_json(
                &mut stream,
                403,
                json!({"error": "view-only session is not permitted to access /sq/ tools"}),
            )
            .await;
        }
        let is_canonical_sq =
            req.path == norm_path && (req.path == "/sq" || req.path.starts_with("/sq/"));
        if !is_canonical_sq {
            return write_json(
                &mut stream,
                400,
                json!({"error": "non-canonical /sq/ request path rejected"}),
            )
            .await;
        }
        if req.headers.contains_key("transfer-encoding") {
            return write_json(
                &mut stream,
                400,
                json!({"error": "Transfer-Encoding is not supported on /sq/ endpoints"}),
            )
            .await;
        }
        return handle_sq_route(stream, req, state, shutdown).await;
    }

    // Transparent proxy to loopback `selkies`.
    let is_upgrade = req
        .headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let is_root_html = !is_upgrade && req.method == "GET" && req.path == "/";

    let mut upstream = match TcpStream::connect(&state.config.upstream_addr).await {
        Ok(s) => s,
        Err(err) => {
            warn!(target: "ui_proxy", err = %err, "upstream selkies connect failed");
            let body = br#"{"error":"upstream selkies unavailable"}"#;
            write_simple_response(&mut stream, 502, "application/json", body).await?;
            return Ok(());
        }
    };
    let _ = upstream.set_nodelay(true);

    if is_root_html {
        let inject_drawer = classify_basic_auth(
            &req.headers,
            state.config.basic_auth.as_ref(),
            state.config.viewonly_password.as_deref(),
        ) != BasicAuthRole::ViewOnly;
        return proxy_and_inject_root_html(&mut stream, &mut upstream, &req, inject_drawer).await;
    }

    if !is_upgrade {
        return proxy_single_http_request(&mut stream, &mut upstream, &req).await;
    }

    upstream.write_all(&req.raw_head).await?;
    if !req.leftover.is_empty() {
        upstream.write_all(&req.leftover).await?;
    }
    upstream.flush().await?;
    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
    Ok(())
}

fn rewrite_request_head_connection_close(
    req: &ParsedHead,
    force_identity_encoding: bool,
) -> Vec<u8> {
    let mut forwarded = format!("{} {} {}\r\n", req.method, req.target, req.version);
    let head_text = std::str::from_utf8(&req.raw_head[..req.raw_head.len() - 4]).unwrap_or("");
    for line in head_text.split("\r\n").skip(1) {
        if let Some((k, _)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            if kl == "connection"
                || kl == "keep-alive"
                || kl == "proxy-connection"
                || (force_identity_encoding && kl == "accept-encoding")
            {
                continue;
            }
        }
        forwarded.push_str(line);
        forwarded.push_str("\r\n");
    }
    if force_identity_encoding {
        forwarded.push_str("Accept-Encoding: identity\r\n");
    }
    forwarded.push_str("Connection: close\r\n\r\n");
    forwarded.into_bytes()
}

/// Proxies a single non-upgrade HTTP request to loopback `selkies` with
/// `Connection: close` forced on both the forwarded request and the returned
/// response so upstream closes after one exchange and HTTP/1.1 reverse proxies
/// never reuse the socket to bypass `ui_proxy` (`/sq/*`, `GET /` injection).
async fn proxy_single_http_request(
    stream: &mut TcpStream,
    upstream: &mut TcpStream,
    req: &ParsedHead,
) -> io::Result<()> {
    let forwarded = rewrite_request_head_connection_close(req, false);
    upstream.write_all(&forwarded).await?;

    let is_chunked_req = req.headers.contains_key("transfer-encoding");
    let remaining_body = if is_chunked_req {
        if !req.leftover.is_empty() {
            upstream.write_all(&req.leftover).await?;
        }
        None
    } else if let Some(cl) = req
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok())
    {
        let take = usize::try_from(cl)
            .map(|n| n.min(req.leftover.len()))
            .unwrap_or(req.leftover.len());
        if take > 0 {
            upstream.write_all(&req.leftover[..take]).await?;
        }
        Some(cl.saturating_sub(take as u64))
    } else {
        // No Content-Length or Transfer-Encoding => request has no body.
        // Never forward pipelined leftover bytes past the first request.
        Some(0)
    };
    upstream.flush().await?;

    let (mut client_read, mut client_write) = stream.split();
    let (mut up_read, mut up_write) = upstream.split();
    let req_is_head = req.method.eq_ignore_ascii_case("HEAD");

    let up_to_client =
        forward_upstream_response_close(&mut up_read, &mut client_write, req_is_head);
    let client_to_up = async {
        if let Some(rem) = remaining_body {
            if rem > 0 {
                let mut limited = (&mut client_read).take(rem);
                let _ = tokio::io::copy(&mut limited, &mut up_write).await;
                let _ = up_write.flush().await;
            }
        } else if is_chunked_req {
            let _ = tokio::io::copy(&mut client_read, &mut up_write).await;
            let _ = up_write.flush().await;
        }
        std::future::pending::<()>().await;
    };

    tokio::select! {
        res = up_to_client => res,
        () = client_to_up => Ok(()),
    }
}

async fn forward_upstream_response_close<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    up_read: &mut R,
    client_write: &mut W,
    req_is_head: bool,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    loop {
        let hdr_end_rel = loop {
            if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                break Some(pos);
            }
            if buf.len() >= MAX_PROXY_HEADER_BYTES {
                break None;
            }
            let n = up_read.read(&mut tmp).await?;
            if n == 0 {
                break None;
            }
            buf.extend_from_slice(&tmp[..n]);
        };

        let Some(hdr_end_rel) = hdr_end_rel else {
            if !buf.is_empty() {
                client_write.write_all(&buf).await?;
            }
            let _ = tokio::io::copy(up_read, client_write).await;
            let _ = client_write.flush().await;
            return Ok(());
        };

        let hdr_end = hdr_end_rel + 4;
        let hdr_str = String::from_utf8_lossy(&buf[..hdr_end_rel]);
        let mut lines = hdr_str.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status_code = status_line.split_whitespace().nth(1).unwrap_or("");

        // Forward interim 1xx responses (e.g. 100 Continue) verbatim and read
        // the final response head that follows.
        if status_line.starts_with("HTTP/1.")
            && status_code.len() == 3
            && status_code.starts_with('1')
        {
            client_write.write_all(&buf[..hdr_end]).await?;
            client_write.flush().await?;
            buf.drain(..hdr_end);
            continue;
        }

        if !status_line.starts_with("HTTP/1.") {
            client_write.write_all(&buf).await?;
            let _ = tokio::io::copy(up_read, client_write).await;
            let _ = client_write.flush().await;
            return Ok(());
        }

        let mut out = format!("{status_line}\r\n");
        let mut has_te = false;
        let mut content_length: Option<u64> = None;
        let mut multiple_cl = false;

        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                if kl == "connection" || kl == "keep-alive" || kl == "proxy-connection" {
                    continue;
                }
                if kl == "transfer-encoding" {
                    has_te = true;
                } else if kl == "content-length" {
                    if content_length.is_some() {
                        multiple_cl = true;
                    } else if let Ok(n) = v.trim().parse::<u64>() {
                        content_length = Some(n);
                    }
                }
            }
            out.push_str(line);
            out.push_str("\r\n");
        }
        out.push_str("Connection: close\r\n\r\n");
        client_write.write_all(out.as_bytes()).await?;

        let resp_body_len = if req_is_head || matches!(status_code, "204" | "304") {
            Some(0)
        } else if has_te || multiple_cl {
            None
        } else {
            content_length
        };

        let trailing = &buf[hdr_end..];
        if let Some(total) = resp_body_len {
            let take = usize::try_from(total)
                .map(|n| n.min(trailing.len()))
                .unwrap_or(trailing.len());
            if take > 0 {
                client_write.write_all(&trailing[..take]).await?;
            }
            let rem = total.saturating_sub(take as u64);
            if rem > 0 {
                let mut limited = up_read.take(rem);
                let _ = tokio::io::copy(&mut limited, client_write).await;
            }
        } else {
            if !trailing.is_empty() {
                client_write.write_all(trailing).await?;
            }
            let _ = tokio::io::copy(up_read, client_write).await;
        }
        let _ = client_write.flush().await;
        return Ok(());
    }
}

async fn proxy_and_inject_root_html(
    client: &mut TcpStream,
    upstream: &mut TcpStream,
    req: &ParsedHead,
    inject_drawer: bool,
) -> io::Result<()> {
    // Request uncompressed identity HTML so we can inject before </body> cleanly.
    let forwarded = rewrite_request_head_connection_close(req, true);
    upstream.write_all(&forwarded).await?;
    upstream.flush().await?;

    let mut resp = Vec::with_capacity(16 * 1024);
    let mut tmp = [0u8; 8192];
    loop {
        let n = tokio::time::timeout(UPSTREAM_HTML_READ_TIMEOUT, upstream.read(&mut tmp))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream html read timeout"))??;
        if n == 0 {
            break;
        }
        if resp.len() + n > MAX_HTML_INJECT_BYTES {
            // Too large for HTML injection; stream raw through.
            client.write_all(&resp).await?;
            client.write_all(&tmp[..n]).await?;
            let _ = tokio::io::copy(upstream, client).await;
            return Ok(());
        }
        resp.extend_from_slice(&tmp[..n]);
    }

    let Some(hdr_end_rel) = find_bytes(&resp, b"\r\n\r\n") else {
        client.write_all(&resp).await?;
        return Ok(());
    };
    let hdr_end = hdr_end_rel + 4;
    let hdr_str = String::from_utf8_lossy(&resp[..hdr_end_rel]);
    let mut lines = hdr_str.split("\r\n");
    let status_line = lines.next().unwrap_or("HTTP/1.1 200 OK");
    let mut is_html = false;
    let mut is_chunked = false;
    let mut is_encoded = false;
    let mut kept_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_ascii_lowercase();
            if kl == "content-type" && vl.contains("text/html") {
                is_html = true;
            } else if kl == "transfer-encoding" && vl.contains("chunked") {
                is_chunked = true;
                continue;
            } else if kl == "content-encoding" && vl != "identity" {
                is_encoded = true;
            } else if kl == "content-length" || kl == "connection" {
                continue;
            }
        }
        kept_headers.push(line);
    }

    let is_status_200 =
        status_line.starts_with("HTTP/1.") && status_line.split_whitespace().nth(1) == Some("200");
    if !inject_drawer || !is_html || is_encoded || !is_status_200 {
        client.write_all(&resp).await?;
        return Ok(());
    }

    let raw_body = &resp[hdr_end..];
    let decoded_body = if is_chunked {
        match dechunk(raw_body) {
            Some(decoded) => decoded,
            None => {
                // Malformed chunked encoding — forward original untouched response.
                client.write_all(&resp).await?;
                return Ok(());
            }
        }
    } else {
        raw_body.to_vec()
    };

    let injected = inject_drawer_tags(&decoded_body);
    let mut out = format!("{status_line}\r\n");
    for h in kept_headers {
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        injected.len()
    ));
    client.write_all(out.as_bytes()).await?;
    client.write_all(&injected).await?;
    client.flush().await
}

/// Injects relative `./sq/drawer.css` and `./sq/drawer.js` immediately before
/// `</body>` (case-insensitive) without mutating any other HTML so the drawer
/// works identically at `/` and behind subpath reverse proxies.
pub fn inject_drawer_tags(html: &[u8]) -> Vec<u8> {
    const TAGS: &str = "<link rel=\"stylesheet\" href=\"./sq/drawer.css\"><script defer src=\"./sq/drawer.js\"></script>";
    let text = String::from_utf8_lossy(html);
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.rfind("</body>") {
        let mut out = String::with_capacity(text.len() + TAGS.len());
        out.push_str(&text[..pos]);
        out.push_str(TAGS);
        out.push_str(&text[pos..]);
        out.into_bytes()
    } else {
        let mut out = html.to_vec();
        out.extend_from_slice(TAGS.as_bytes());
        out
    }
}

fn dechunk(mut src: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let crlf = find_bytes(src, b"\r\n")?;
        let size_str = std::str::from_utf8(&src[..crlf])
            .ok()?
            .split(';')
            .next()?
            .trim();
        let size = usize::from_str_radix(size_str, 16).ok()?;
        src = &src[crlf + 2..];
        if size == 0 {
            return Some(out);
        }
        if src.len() < size.checked_add(2)? || &src[size..size + 2] != b"\r\n" {
            return None;
        }
        out.extend_from_slice(&src[..size]);
        src = &src[size + 2..];
    }
}

async fn handle_sq_route(
    mut stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    // 0. View-only Basic auth sessions are strictly forbidden from ALL `/sq` and
    //    `/sq/*` routes (regardless of `UI_TOOLS_AUTH`).
    let basic_role = classify_basic_auth(
        &req.headers,
        state.config.basic_auth.as_ref(),
        state.config.viewonly_password.as_deref(),
    );
    if basic_role == BasicAuthRole::ViewOnly {
        return write_json(
            &mut stream,
            403,
            json!({"error": "view-only session is not permitted to access /sq/ tools"}),
        )
        .await;
    }

    // 1. F-01: Enforce Basic Auth on ALL `/sq/*` routes whenever configured
    //    (except `GET|HEAD /sq/{files,mobile/files}/download?ticket=...`, which uses
    //    its 256-bit opaque capability ticket). When `AUTOMATION_TOKEN` is also
    //    configured, valid `Authorization: Bearer <token>` is accepted so API/drawer
    //    fetches carrying Bearer auth succeed cleanly.
    let is_ticket_download = matches!(req.method.as_str(), "GET" | "HEAD")
        && matches!(
            req.path.as_str(),
            "/sq/files/download" | "/sq/mobile/files/download"
        )
        && req.query.contains_key("ticket");

    if !is_ticket_download && state.config.basic_auth.is_some() {
        let basic_ok = basic_role == BasicAuthRole::ReadWrite;
        let bearer_ok = state
            .config
            .token
            .as_deref()
            .filter(|t| !t.is_empty())
            .is_some_and(|tok| check_bearer(&req.headers, tok));
        if !basic_ok && !bearer_ok {
            let extra = vec![(
                "WWW-Authenticate".to_string(),
                "Basic realm=\"selkies\"".to_string(),
            )];
            let body = br#"{"error":"authentication required"}"#;
            return write_response_with_headers(&mut stream, 401, "application/json", &extra, body)
                .await;
        }
    }

    // 2. F-02: Enforce same-origin `Origin` + CSRF header (`X-Selkies-CSRF: 1`
    //    or `Authorization`) on all mutating `/sq/*` methods.
    if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        if !validate_same_origin(&req.headers) {
            return write_json(
                &mut stream,
                403,
                json!({"error": "cross-origin request rejected"}),
            )
            .await;
        }
        let has_csrf = req
            .headers
            .get("x-selkies-csrf")
            .is_some_and(|v| v.trim() == "1");
        let has_auth = req.headers.contains_key("authorization");
        if !has_csrf && !has_auth {
            return write_json(
                &mut stream,
                403,
                json!({"error": "missing X-Selkies-CSRF: 1 or Authorization header"}),
            )
            .await;
        }
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET" | "HEAD", "/sq/drawer.css") => {
            write_asset_response_inner(
                &mut stream,
                "text/css; charset=utf-8",
                DRAWER_CSS.as_bytes(),
                req.method == "HEAD",
            )
            .await
        }
        ("GET" | "HEAD", "/sq/drawer.js") => {
            write_asset_response_inner(
                &mut stream,
                "application/javascript; charset=utf-8",
                DRAWER_JS.as_bytes(),
                req.method == "HEAD",
            )
            .await
        }
        ("GET", "/sq/serial") => {
            write_asset_response(
                &mut stream,
                "text/html; charset=utf-8",
                SERIAL_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/sq/files") => {
            write_asset_response(
                &mut stream,
                "text/html; charset=utf-8",
                FILES_HTML.as_bytes(),
            )
            .await
        }
        ("GET", "/sq/checkpoints")
            if state.checkpoints.as_ref().is_some_and(|c| c.is_enabled())
                && !req
                    .headers
                    .get("authorization")
                    .is_some_and(|v| v.trim_start().starts_with("Bearer "))
                && req
                    .headers
                    .get("accept")
                    .is_some_and(|a| a.contains("text/html")) =>
        {
            write_asset_response(
                &mut stream,
                "text/html; charset=utf-8",
                CHECKPOINTS_HTML.as_bytes(),
            )
            .await
        }
        ("GET" | "HEAD", "/sq/meta") => {
            let serial_attached = state.serial.as_ref().is_some_and(|s| s.status().attached);
            let effective_basic = state.config.effective_basic_ui_auth();
            let has_token = state.config.token.as_deref().is_some_and(|t| !t.is_empty());
            let basic_misconfigured =
                state.config.auth_mode == UiToolsAuthMode::Basic && !effective_basic;
            let auth_mode = if effective_basic { "basic" } else { "bearer" };
            let token_required = !effective_basic && (has_token || basic_misconfigured);
            let files_auth_required =
                has_token || state.config.basic_auth.is_some() || basic_misconfigured;
            let checkpoints_enabled = state.checkpoints.as_ref().is_some_and(|c| c.is_enabled());
            let detected_os = detect_guest_os(&state).await;
            let body = json!({
                "ui_tools": true,
                "auth_mode": auth_mode,
                "token_required": token_required,
                "detected_os": detected_os,
                "serial_enabled": state.config.serial_enabled,
                "serial_attached": serial_attached,
                "serial_auth_required": !effective_basic,
                "files_enabled": state.config.files.is_enabled(),
                "files_mode": state.config.files.mode_name(),
                "files_auth_required": files_auth_required,
                "files_token_required": token_required,
                "files_streaming": true,
                "files_chunk_bytes": state.transfers.config().chunk_bytes,
                "checkpoints_enabled": checkpoints_enabled,
                "checkpoints_auth_required": !effective_basic,
                "cad_available": state.input_tx.is_some(),
                "paste_type_available": state.input_tx.is_some(),
                "power_controls_available": state.qmp_socket.is_some(),
            });
            let body = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
            write_response_with_headers_inner(
                &mut stream,
                200,
                "application/json",
                &[],
                &body,
                req.method == "HEAD",
            )
            .await
        }
        ("GET" | "HEAD", p)
            if matches!(
                p,
                "/sq/mobile"
                    | "/sq/mobile/"
                    | "/sq/mobile.css"
                    | "/sq/mobile.js"
                    | "/sq/mobile/meta"
            ) || (p == "/sq/mobile/frame"
                || p == "/sq/mobile/stream"
                || p == "/sq/mobile/clipboard") =>
        {
            let mstate = crate::mobile_console::MobileConsoleState {
                layout: crate::mobile_console::UiLayout::Mobile,
                form_factor: crate::mobile_console::DeviceFormFactor::Phone,
                display_width: 0,
                display_height: 0,
                fps: 30,
                jpeg_quality: 80,
                min_frame_interval: Duration::from_millis(33),
                hub: state.hub.clone(),
                input_tx: state.input_tx.clone(),
                serial: state.serial.clone(),
                transfers: Some(Arc::clone(&state.transfers)),
                checkpoints: state.checkpoints.clone(),
                subscriber_count: Arc::clone(&state.mobile_subscribers),
                mode_label: "selkies",
                media: crate::mobile_console::MobileMediaHandles::default(),
            };
            crate::mobile_console::handle_mobile_route(
                stream,
                &req.method,
                &req.path,
                &req.query,
                &[],
                mstate,
                shutdown,
            )
            .await
        }
        (
            "POST",
            "/sq/mobile/touch" | "/sq/mobile/key" | "/sq/mobile/type" | "/sq/mobile/clipboard",
        ) => {
            let body = match read_bounded_body(&mut stream, &req, 64 * 1024).await {
                Ok(b) => b,
                Err(msg) => {
                    return write_json(&mut stream, 400, json!({"error": msg.to_string()})).await;
                }
            };
            let mstate = crate::mobile_console::MobileConsoleState {
                layout: crate::mobile_console::UiLayout::Mobile,
                form_factor: crate::mobile_console::DeviceFormFactor::Phone,
                display_width: 0,
                display_height: 0,
                fps: 30,
                jpeg_quality: 80,
                min_frame_interval: Duration::from_millis(33),
                hub: state.hub.clone(),
                input_tx: state.input_tx.clone(),
                serial: state.serial.clone(),
                transfers: Some(Arc::clone(&state.transfers)),
                checkpoints: state.checkpoints.clone(),
                subscriber_count: Arc::clone(&state.mobile_subscribers),
                mode_label: "selkies",
                media: crate::mobile_console::MobileMediaHandles::default(),
            };
            crate::mobile_console::handle_mobile_route(
                stream,
                &req.method,
                &req.path,
                &req.query,
                &body,
                mstate,
                shutdown,
            )
            .await
        }
        ("POST", "/sq/vm/cad") => handle_vm_cad(stream, req, state, basic_role).await,
        ("POST", "/sq/vm/paste-type") => handle_vm_paste_type(stream, req, state, basic_role).await,
        ("POST", "/sq/vm/powerdown") => {
            handle_vm_power(stream, req, state, basic_role, VmPowerAction::Powerdown).await
        }
        ("POST", "/sq/vm/reset") => {
            handle_vm_power(stream, req, state, basic_role, VmPowerAction::Reset).await
        }
        ("GET", "/sq/serial/ws") => {
            handle_serial_ws(stream, req, state, basic_role, shutdown).await
        }
        (_, p) if p.starts_with("/sq/files/") || p.starts_with("/sq/mobile/files/") => {
            let mut req = req;
            if let Some(rest) = req.path.strip_prefix("/sq/mobile/files/") {
                req.path = format!("/sq/files/{rest}");
            }
            handle_files_http(stream, req, state, basic_role).await
        }
        (_, p)
            if p == "/sq/checkpoints"
                || p.starts_with("/sq/checkpoints/")
                || p == "/sq/mobile/checkpoints"
                || p.starts_with("/sq/mobile/checkpoints/") =>
        {
            let mut req = req;
            if let Some(rest) = req.path.strip_prefix("/sq/mobile/checkpoints") {
                req.path = format!("/sq/checkpoints{rest}");
            }
            handle_checkpoints_http(stream, req, state, basic_role).await
        }
        _ => write_json(&mut stream, 404, json!({"error": "endpoint not found"})).await,
    }
}

// ---------------------------------------------------------------------------
// `/sq/files/*` HTTP Handlers (100 GB+ zero-OOM streaming + resumable + Range)
// ---------------------------------------------------------------------------

async fn write_files_error<S: AsyncWrite + Unpin>(
    stream: &mut S,
    err: FilesError,
) -> io::Result<()> {
    let status = err.status();
    let msg = err.message();
    let mut extra = Vec::new();
    if let Some(off) = err.expected_offset() {
        extra.push(("X-Upload-Offset".to_string(), off.to_string()));
    }
    if let FilesError::RangeNotSatisfiable { total_size } = err {
        extra.push(("Content-Range".to_string(), format!("bytes */{total_size}")));
    }
    let body = serde_json::to_vec(&json!({"error": msg})).unwrap_or_else(|_| b"{}".to_vec());
    write_response_with_headers(stream, status, "application/json", &extra, &body).await
}

/// Streams a `GET` or `HEAD` file download over `stream` in 64 KiB slices with
/// RFC 9110 `Range` (`206` / `416`), `ETag`, `If-Range`, `Accept-Ranges: bytes`,
/// `Content-Disposition: attachment`, and `Referrer-Policy: no-referrer`.
pub(crate) async fn stream_file_download_response<S: AsyncWrite + Unpin>(
    stream: &mut S,
    target: &DownloadTarget,
    headers: &HashMap<String, String>,
    head_only: bool,
) -> io::Result<()> {
    let range_hdr = headers.get("range").map(String::as_str);
    let if_range_ok = match headers.get("if-range").map(String::as_str) {
        Some(val) => val.trim() == target.etag,
        None => true,
    };
    let byte_range = if let Some(rh) = range_hdr
        && if_range_ok
    {
        match parse_byte_range(rh, target.size) {
            Ok(r) => r,
            Err(e) => return write_files_error(stream, e).await,
        }
    } else {
        None
    };

    let (status, reason, start, length, content_range) = match byte_range {
        Some((s, e)) => (
            206u16,
            "Partial Content",
            s,
            e - s + 1,
            Some(format!("bytes {s}-{e}/{}", target.size)),
        ),
        None => (200u16, "OK", 0, target.size, None),
    };

    // F-05: Open with O_NOFOLLOW before writing response headers so a symlink
    // swapped in after path validation is rejected cleanly with 403/404.
    let file = if head_only {
        None
    } else {
        match open_regular_nofollow(&target.file_path) {
            Ok(std_f) => Some(File::from_std(std_f)),
            Err(e) => return write_files_error(stream, e).await,
        }
    };

    // F-09: Sanitize ASCII filename="..." and emit RFC 5987 filename*=UTF-8''...
    let safe_disp_name: String = target
        .filename
        .chars()
        .map(|c| {
            if !c.is_ascii() || c.is_ascii_control() || matches!(c, '"' | '\\' | ';') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let rfc5987_name = percent_encode_rfc5987(&target.filename);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{safe_disp_name}\"; filename*=UTF-8''{rfc5987_name}\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nCache-Control: private, no-store\r\nAccept-Ranges: bytes\r\nETag: {}\r\nContent-Length: {length}\r\n",
        target.etag
    );
    if let Some(cr) = content_range {
        head.push_str(&format!("Content-Range: {cr}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if head_only {
        return stream.flush().await;
    }

    let mut file = file.expect("file opened for non-HEAD download");
    if start > 0 {
        file.seek(std::io::SeekFrom::Start(start)).await?;
    }
    let mut remaining = length;
    let mut buf = vec![0u8; STREAM_BUF_BYTES];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..want]).await?;
        if n == 0 {
            break;
        }
        tokio::time::timeout(PROXY_BODY_IDLE_TIMEOUT, stream.write_all(&buf[..n]))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "download write timed out"))??;
        remaining -= n as u64;
    }
    stream.flush().await
}

async fn handle_files_http(
    stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    basic_role: BasicAuthRole,
) -> io::Result<()> {
    let auth = SqToolAuth::from_ui_proxy(&state.config);
    handle_files_route(
        stream,
        req,
        Some(Arc::clone(&state.transfers)),
        &auth,
        basic_role,
    )
    .await
}

pub(crate) async fn handle_files_route(
    mut stream: TcpStream,
    req: ParsedHead,
    transfers: Option<Arc<TransferManager>>,
    auth: &SqToolAuth,
    basic_role: BasicAuthRole,
) -> io::Result<()> {
    let Some(mgr) = transfers.as_ref().filter(|t| t.jail().is_enabled()) else {
        return write_json(
            &mut stream,
            403,
            json!({"error": "file transfers are disabled (ENABLE_FILE_TRANSFERS=none)"}),
        )
        .await;
    };

    // Download supports opaque `?ticket=`, read-write Basic auth under
    // `UI_TOOLS_AUTH=basic`, or Bearer `AUTOMATION_TOKEN`.
    let is_ticket_download = matches!(req.method.as_str(), "GET" | "HEAD")
        && req.path == "/sq/files/download"
        && req.query.contains_key("ticket");

    if !is_ticket_download
        && let Err(msg) = check_privileged_sq_auth_with(&req.headers, auth, basic_role)
    {
        return write_json(&mut stream, 401, json!({"error": msg})).await;
    }

    let method = req.method.as_str();
    let path = req.path.as_str();

    // Resumable chunked uploads: `/sq/files/uploads`, `/sq/files/uploads/{id}`, `/sq/files/uploads/{id}/commit`
    if path == "/sq/files/uploads" && method == "POST" {
        let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
        #[derive(Deserialize)]
        struct InitUploadReq {
            #[serde(default)]
            path: String,
            filename: String,
            size: u64,
            #[serde(default = "default_true")]
            overwrite: bool,
        }
        let parsed: InitUploadReq = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return write_json(
                    &mut stream,
                    400,
                    json!({"error": format!("invalid JSON: {e}")}),
                )
                .await;
            }
        };
        return match mgr.create_upload(
            &parsed.path,
            &parsed.filename,
            parsed.size,
            parsed.overwrite,
        ) {
            Ok(view) => {
                write_json(
                    &mut stream,
                    200,
                    serde_json::to_value(view).unwrap_or_else(|_| json!({})),
                )
                .await
            }
            Err(e) => write_files_error(&mut stream, e).await,
        };
    }

    if let Some(rest) = path.strip_prefix("/sq/files/uploads/") {
        if let Some(id) = rest.strip_suffix("/commit") {
            if method != "POST" {
                return write_json(&mut stream, 405, json!({"error": "method not allowed"})).await;
            }
            return match mgr.commit_upload(id).await {
                Ok(res) => {
                    write_json(
                        &mut stream,
                        200,
                        serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                    )
                    .await
                }
                Err(e) => write_files_error(&mut stream, e).await,
            };
        }
        if !rest.contains('/') {
            let id = rest;
            return match method {
                "GET" => match mgr.get_upload(id) {
                    Ok(view) => {
                        write_json(
                            &mut stream,
                            200,
                            serde_json::to_value(view).unwrap_or_else(|_| json!({})),
                        )
                        .await
                    }
                    Err(e) => write_files_error(&mut stream, e).await,
                },
                "PATCH" => {
                    let Some(off) = req
                        .headers
                        .get("x-upload-offset")
                        .and_then(|v| v.parse::<u64>().ok())
                    else {
                        return write_json(
                            &mut stream,
                            400,
                            json!({"error": "missing or invalid X-Upload-Offset header"}),
                        )
                        .await;
                    };
                    let Some(len) = req
                        .headers
                        .get("content-length")
                        .and_then(|v| v.parse::<u64>().ok())
                    else {
                        return write_json(
                            &mut stream,
                            400,
                            json!({"error": "missing or invalid Content-Length header"}),
                        )
                        .await;
                    };
                    match mgr
                        .write_chunk(id, off, len, &req.leftover, &mut stream)
                        .await
                    {
                        Ok(new_off) => {
                            let extra = vec![("X-Upload-Offset".to_string(), new_off.to_string())];
                            write_response_with_headers(
                                &mut stream,
                                204,
                                "application/octet-stream",
                                &extra,
                                &[],
                            )
                            .await
                        }
                        Err(e) => write_files_error(&mut stream, e).await,
                    }
                }
                "DELETE" => match mgr.abort_upload(id) {
                    Ok(()) => write_json(&mut stream, 200, json!({"ok": true})).await,
                    Err(e) => write_files_error(&mut stream, e).await,
                },
                _ => write_json(&mut stream, 405, json!({"error": "method not allowed"})).await,
            };
        }
    }

    match (method, path) {
        ("GET", "/sq/files/list") => {
            let rel = req.query.get("path").map(String::as_str).unwrap_or("");
            match mgr.jail().list(rel) {
                Ok(resp) => {
                    write_json(
                        &mut stream,
                        200,
                        serde_json::to_value(resp).unwrap_or_else(|_| json!({})),
                    )
                    .await
                }
                Err(e) => write_files_error(&mut stream, e).await,
            }
        }
        ("POST" | "PUT", "/sq/files/upload") => {
            let Some(content_len) = req
                .headers
                .get("content-length")
                .and_then(|v| v.parse::<u64>().ok())
            else {
                return write_json(
                    &mut stream,
                    400,
                    json!({"error": "Content-Length header is required"}),
                )
                .await;
            };
            let rel_dir = req.query.get("path").map(String::as_str).unwrap_or("");
            let filename = req
                .headers
                .get("x-filename")
                .map(String::as_str)
                .or_else(|| req.query.get("filename").map(String::as_str))
                .unwrap_or("");
            let overwrite = req
                .query
                .get("overwrite")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true);
            match mgr
                .stream_direct_upload(
                    rel_dir,
                    filename,
                    content_len,
                    overwrite,
                    &req.leftover,
                    &mut stream,
                )
                .await
            {
                Ok(res) => {
                    write_json(
                        &mut stream,
                        200,
                        serde_json::to_value(res).unwrap_or_else(|_| json!({})),
                    )
                    .await
                }
                Err(e) => write_files_error(&mut stream, e).await,
            }
        }
        ("POST", "/sq/files/download-ticket") => {
            let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
            #[derive(Deserialize)]
            struct TicketReq {
                path: String,
            }
            let parsed: TicketReq = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        json!({"error": format!("invalid JSON: {e}")}),
                    )
                    .await;
                }
            };
            match mgr.mint_download_ticket(&parsed.path) {
                Ok(view) => {
                    write_json(
                        &mut stream,
                        200,
                        serde_json::to_value(view).unwrap_or_else(|_| json!({})),
                    )
                    .await
                }
                Err(e) => write_files_error(&mut stream, e).await,
            }
        }
        ("GET" | "HEAD", "/sq/files/download") => {
            let target = if let Some(ticket) = req.query.get("ticket") {
                mgr.resolve_download_ticket(ticket)
            } else {
                let rel = req.query.get("path").map(String::as_str).unwrap_or("");
                mgr.resolve_download_info(rel)
            };
            match target {
                Ok(t) => {
                    stream_file_download_response(&mut stream, &t, &req.headers, method == "HEAD")
                        .await
                }
                Err(e) => write_files_error(&mut stream, e).await,
            }
        }
        ("POST", "/sq/files/mkdir") => {
            let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
            #[derive(Deserialize)]
            struct MkdirReq {
                path: String,
            }
            let parsed: MkdirReq = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        json!({"error": format!("invalid JSON: {e}")}),
                    )
                    .await;
                }
            };
            match mgr.jail().mkdir(&parsed.path) {
                Ok(norm) => write_json(&mut stream, 200, json!({"ok": true, "path": norm})).await,
                Err(e) => write_files_error(&mut stream, e).await,
            }
        }
        ("DELETE", "/sq/files/item") => {
            let rel = req.query.get("path").map(String::as_str).unwrap_or("");
            match mgr.jail().delete(rel) {
                Ok(()) => write_json(&mut stream, 200, json!({"ok": true})).await,
                Err(e) => write_files_error(&mut stream, e).await,
            }
        }
        _ => write_json(&mut stream, 405, json!({"error": "method not allowed"})).await,
    }
}

fn default_true() -> bool {
    true
}

// ---------------------------------------------------------------------------
// `/sq/checkpoints*` HTTP Handlers (Time Machine)
// ---------------------------------------------------------------------------

async fn write_ckpt_err(stream: &mut TcpStream, err: CheckpointError) -> io::Result<()> {
    write_json(stream, err.status(), json!({"error": err.message()})).await
}

async fn handle_checkpoints_http(
    stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    basic_role: BasicAuthRole,
) -> io::Result<()> {
    let auth = SqToolAuth::from_ui_proxy(&state.config);
    handle_checkpoints_route(stream, req, state.checkpoints.clone(), &auth, basic_role).await
}

pub(crate) async fn handle_checkpoints_route(
    mut stream: TcpStream,
    req: ParsedHead,
    checkpoints: Option<Arc<CheckpointManager>>,
    auth: &SqToolAuth,
    basic_role: BasicAuthRole,
) -> io::Result<()> {
    let Some(ckpt) = checkpoints.as_ref().filter(|c| c.is_enabled()) else {
        return write_json(
            &mut stream,
            404,
            json!({"error": "checkpoints are disabled (set CHECKPOINTS_ENABLED=true)"}),
        )
        .await;
    };
    if !basic_ui_authorized_with(auth, basic_role) {
        let Some(tok) = auth.token.as_deref().filter(|t| !t.is_empty()) else {
            return write_json(
                &mut stream,
                401,
                json!({"error": "AUTOMATION_TOKEN is required for checkpoints"}),
            )
            .await;
        };
        if !check_bearer(&req.headers, tok) {
            return write_json(
                &mut stream,
                401,
                json!({"error": "missing or invalid Authorization: Bearer token"}),
            )
            .await;
        }
    }

    let method = req.method.as_str();
    let path = req.path.as_str();

    if method == "GET" && path == "/sq/checkpoints/capabilities" {
        let caps = ckpt.discover_capabilities().await;
        return write_json(
            &mut stream,
            200,
            serde_json::to_value(caps).unwrap_or_else(|_| json!({})),
        )
        .await;
    }
    if method == "GET" && path == "/sq/checkpoints" {
        let list = ckpt.list();
        return write_json(
            &mut stream,
            200,
            serde_json::to_value(list).unwrap_or_else(|_| json!({})),
        )
        .await;
    }
    if method == "POST" && path == "/sq/checkpoints" {
        let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
        #[derive(Default, Deserialize)]
        struct CreateReq {
            #[serde(default)]
            label: Option<String>,
            #[serde(default)]
            pinned: bool,
            #[serde(default)]
            mode: Option<String>,
            #[serde(default)]
            disk_only: Option<bool>,
        }
        let parsed: CreateReq = if body.is_empty() {
            CreateReq::default()
        } else {
            match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        json!({"error": format!("invalid JSON: {e}")}),
                    )
                    .await;
                }
            }
        };
        let mode = match CheckpointMode::from_request(parsed.mode.as_deref(), parsed.disk_only) {
            Ok(m) => m,
            Err(e) => return write_ckpt_err(&mut stream, e).await,
        };
        return match ckpt
            .start_create_with_mode(parsed.label, parsed.pinned, mode)
            .await
        {
            Ok(acc) => {
                write_json(
                    &mut stream,
                    202,
                    serde_json::to_value(acc).unwrap_or_else(|_| json!({})),
                )
                .await
            }
            Err(e) => write_ckpt_err(&mut stream, e).await,
        };
    }

    if let Some(job_id) = path.strip_prefix("/sq/checkpoints/jobs/") {
        if method != "GET" {
            return write_json(&mut stream, 405, json!({"error": "method not allowed"})).await;
        }
        return match ckpt.get_job(job_id) {
            Ok(j) => {
                write_json(
                    &mut stream,
                    200,
                    serde_json::to_value(j).unwrap_or_else(|_| json!({})),
                )
                .await
            }
            Err(e) => write_ckpt_err(&mut stream, e).await,
        };
    }

    if let Some(rest) = path.strip_prefix("/sq/checkpoints/") {
        if let Some(id) = rest.strip_suffix("/restore") {
            if method != "POST" {
                return write_json(&mut stream, 405, json!({"error": "method not allowed"})).await;
            }
            let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
            #[derive(Deserialize)]
            struct RestoreReq {
                confirm_checkpoint_id: String,
                expected_vm_generation: u64,
                #[serde(default)]
                allow_irreversible: bool,
            }
            let parsed: RestoreReq = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return write_json(
                        &mut stream,
                        400,
                        json!({"error": format!("invalid JSON: {e}")}),
                    )
                    .await;
                }
            };
            return match ckpt
                .start_restore(
                    id,
                    &parsed.confirm_checkpoint_id,
                    parsed.expected_vm_generation,
                    parsed.allow_irreversible,
                )
                .await
            {
                Ok(acc) => {
                    write_json(
                        &mut stream,
                        202,
                        serde_json::to_value(acc).unwrap_or_else(|_| json!({})),
                    )
                    .await
                }
                Err(e) => write_ckpt_err(&mut stream, e).await,
            };
        }

        if !rest.contains('/') {
            let id = rest;
            return match method {
                "PATCH" => {
                    let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
                    #[derive(Deserialize)]
                    struct PatchReq {
                        #[serde(default)]
                        label: Option<String>,
                        #[serde(default)]
                        pinned: Option<bool>,
                    }
                    let parsed: PatchReq = match serde_json::from_slice(&body) {
                        Ok(v) => v,
                        Err(e) => {
                            return write_json(
                                &mut stream,
                                400,
                                json!({"error": format!("invalid JSON: {e}")}),
                            )
                            .await;
                        }
                    };
                    match ckpt.update_checkpoint(id, parsed.label, parsed.pinned) {
                        Ok(rec) => write_json(&mut stream, 200, json!({"checkpoint": rec})).await,
                        Err(e) => write_ckpt_err(&mut stream, e).await,
                    }
                }
                "DELETE" => {
                    let body = read_bounded_body(&mut stream, &req, 64 * 1024).await?;
                    #[derive(Default, Deserialize)]
                    struct DelReq {
                        #[serde(default)]
                        confirm_checkpoint_id: Option<String>,
                        #[serde(default)]
                        allow_irreversible: Option<bool>,
                    }
                    let parsed: DelReq = if body.is_empty() {
                        DelReq::default()
                    } else {
                        serde_json::from_slice(&body).unwrap_or_default()
                    };
                    match ckpt
                        .start_delete(
                            id,
                            parsed.confirm_checkpoint_id.as_deref(),
                            parsed.allow_irreversible,
                        )
                        .await
                    {
                        Ok(acc) => {
                            write_json(
                                &mut stream,
                                202,
                                serde_json::to_value(acc).unwrap_or_else(|_| json!({})),
                            )
                            .await
                        }
                        Err(e) => write_ckpt_err(&mut stream, e).await,
                    }
                }
                _ => write_json(&mut stream, 405, json!({"error": "method not allowed"})).await,
            };
        }
    }

    write_json(&mut stream, 404, json!({"error": "endpoint not found"})).await
}

// ---------------------------------------------------------------------------
// RFC 6455 WebSocket Serial Console (`/sq/serial/ws`)
// ---------------------------------------------------------------------------

async fn handle_vm_cad(
    mut stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    basic_role: BasicAuthRole,
) -> io::Result<()> {
    if let Err(msg) = check_privileged_sq_auth(&req.headers, &state.config, basic_role) {
        return write_json(&mut stream, 401, json!({ "error": msg })).await;
    }
    let Some(input_tx) = state.input_tx.as_ref() else {
        return write_json(
            &mut stream,
            503,
            json!({ "error": "HID input channel unavailable" }),
        )
        .await;
    };
    const CAD_KEYS: [u32; 3] = [29, 56, 111]; // KEY_LEFTCTRL, KEY_LEFTALT, KEY_DELETE
    for &evdev_code in &CAD_KEYS {
        if input_tx
            .send(InputEvent::Key {
                evdev_code,
                pressed: true,
            })
            .await
            .is_err()
        {
            return write_json(
                &mut stream,
                503,
                json!({ "error": "HID input channel closed" }),
            )
            .await;
        }
    }
    tokio::time::sleep(Duration::from_millis(35)).await;
    for &evdev_code in CAD_KEYS.iter().rev() {
        let _ = input_tx
            .send(InputEvent::Key {
                evdev_code,
                pressed: false,
            })
            .await;
    }
    write_json(&mut stream, 200, json!({ "ok": true })).await
}

const PASTE_TYPE_MAX_BYTES: usize = 1024;
const PASTE_TYPE_HOLD: Duration = Duration::from_millis(12);
const PASTE_TYPE_GAP: Duration = Duration::from_millis(12);
const PASTE_TYPE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PasteTypeRequest {
    text: String,
}

/// Maps printable ASCII (`0x20..=0x7E`), `\n`, and `\t` to `(evdev_code, needs_shift)`.
/// Returns `None` for any non-ASCII or unsupported control character (fail-closed `400`).
pub(crate) fn paste_ascii_to_evdev(ch: char) -> Option<(u32, bool)> {
    let pair = match ch {
        'a'..='z' => (
            match ch {
                'a' => 30,
                'b' => 48,
                'c' => 46,
                'd' => 32,
                'e' => 18,
                'f' => 33,
                'g' => 34,
                'h' => 35,
                'i' => 23,
                'j' => 36,
                'k' => 37,
                'l' => 38,
                'm' => 50,
                'n' => 49,
                'o' => 24,
                'p' => 25,
                'q' => 16,
                'r' => 19,
                's' => 31,
                't' => 20,
                'u' => 22,
                'v' => 47,
                'w' => 17,
                'x' => 45,
                'y' => 21,
                'z' => 44,
                _ => return None,
            },
            false,
        ),
        'A'..='Z' => {
            let (code, _) = paste_ascii_to_evdev(ch.to_ascii_lowercase())?;
            (code, true)
        }
        '1' => (2, false),
        '2' => (3, false),
        '3' => (4, false),
        '4' => (5, false),
        '5' => (6, false),
        '6' => (7, false),
        '7' => (8, false),
        '8' => (9, false),
        '9' => (10, false),
        '0' => (11, false),
        '!' => (2, true),
        '@' => (3, true),
        '#' => (4, true),
        '$' => (5, true),
        '%' => (6, true),
        '^' => (7, true),
        '&' => (8, true),
        '*' => (9, true),
        '(' => (10, true),
        ')' => (11, true),
        '-' => (12, false),
        '_' => (12, true),
        '=' => (13, false),
        '+' => (13, true),
        '[' => (26, false),
        '{' => (26, true),
        ']' => (27, false),
        '}' => (27, true),
        ';' => (39, false),
        ':' => (39, true),
        '\'' => (40, false),
        '"' => (40, true),
        '`' => (41, false),
        '~' => (41, true),
        '\\' => (43, false),
        '|' => (43, true),
        ',' => (51, false),
        '<' => (51, true),
        '.' => (52, false),
        '>' => (52, true),
        '/' => (53, false),
        '?' => (53, true),
        ' ' => (57, false),
        '\t' => (15, false),
        '\n' => (28, false),
        _ => return None,
    };
    Some(pair)
}

struct PasteReleaseGuard<'a> {
    tx: &'a mpsc::Sender<InputEvent>,
    busy: &'a std::sync::atomic::AtomicBool,
    armed: bool,
}

impl Drop for PasteReleaseGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.tx.try_send(InputEvent::ReleaseAll);
        }
        self.busy.store(false, std::sync::atomic::Ordering::Release);
    }
}

async fn handle_vm_paste_type(
    mut stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    basic_role: BasicAuthRole,
) -> io::Result<()> {
    if let Err(msg) = check_privileged_sq_auth(&req.headers, &state.config, basic_role) {
        return write_json(&mut stream, 401, json!({ "error": msg })).await;
    }
    let has_csrf = req
        .headers
        .get("x-selkies-csrf")
        .is_some_and(|v| v.trim() == "1");
    if !has_csrf {
        return write_json(
            &mut stream,
            403,
            json!({ "error": "missing required X-Selkies-CSRF: 1 header" }),
        )
        .await;
    }
    let Some(tx) = state.input_tx.as_ref() else {
        return write_json(
            &mut stream,
            503,
            json!({ "error": "VM keyboard input unavailable in this mode" }),
        )
        .await;
    };
    let body = match read_bounded_body(&mut stream, &req, 4096).await {
        Ok(b) => b,
        Err(msg) => {
            return write_json(&mut stream, 400, json!({ "error": msg.to_string() })).await;
        }
    };
    let parsed: PasteTypeRequest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return write_json(
                &mut stream,
                400,
                json!({ "error": format!("invalid paste-type JSON: {err}") }),
            )
            .await;
        }
    };
    let normalized = parsed.text.replace("\r\n", "\n");
    if normalized.is_empty() || normalized.len() > PASTE_TYPE_MAX_BYTES {
        return write_json(
            &mut stream,
            400,
            json!({ "error": format!("text must be 1..={PASTE_TYPE_MAX_BYTES} bytes") }),
        )
        .await;
    }
    let mut seq = Vec::with_capacity(normalized.len());
    for ch in normalized.chars() {
        let Some(pair) = paste_ascii_to_evdev(ch) else {
            return write_json(
                &mut stream,
                400,
                json!({ "error": "paste-type supports printable ASCII, tab, and newline only" }),
            )
            .await;
        };
        seq.push(pair);
    }

    if state
        .paste_type_busy
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return write_json(
            &mut stream,
            409,
            json!({ "error": "paste-type already in progress" }),
        )
        .await;
    }

    const KEY_LEFTSHIFT: u32 = 42;
    let typed = seq.len();
    let res = tokio::time::timeout(PASTE_TYPE_TIMEOUT, async {
        let mut guard = PasteReleaseGuard {
            tx,
            busy: &state.paste_type_busy,
            armed: true,
        };
        for (i, (code, shift)) in seq.into_iter().enumerate() {
            if shift {
                tx.send(InputEvent::Key {
                    evdev_code: KEY_LEFTSHIFT,
                    pressed: true,
                })
                .await
                .map_err(|_| "input channel closed")?;
            }
            tx.send(InputEvent::Key {
                evdev_code: code,
                pressed: true,
            })
            .await
            .map_err(|_| "input channel closed")?;
            tokio::time::sleep(PASTE_TYPE_HOLD).await;
            tx.send(InputEvent::Key {
                evdev_code: code,
                pressed: false,
            })
            .await
            .map_err(|_| "input channel closed")?;
            if shift {
                tx.send(InputEvent::Key {
                    evdev_code: KEY_LEFTSHIFT,
                    pressed: false,
                })
                .await
                .map_err(|_| "input channel closed")?;
            }
            if i + 1 < typed {
                tokio::time::sleep(PASTE_TYPE_GAP).await;
            }
        }
        guard.armed = false;
        Ok::<(), &'static str>(())
    })
    .await;

    match res {
        Ok(Ok(())) => write_json(&mut stream, 200, json!({ "ok": true, "typed": typed })).await,
        Ok(Err(msg)) => write_json(&mut stream, 503, json!({ "error": msg })).await,
        Err(_) => {
            write_json(
                &mut stream,
                408,
                json!({ "error": "paste-type timed out after 30s" }),
            )
            .await
        }
    }
}

#[derive(Clone, Copy)]
enum VmPowerAction {
    Powerdown,
    Reset,
}

impl VmPowerAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Powerdown => "powerdown",
            Self::Reset => "reset",
        }
    }
}

const VM_POWER_QMP_TIMEOUT: Duration = Duration::from_secs(5);
const GUEST_OS_DETECT_TIMEOUT: Duration = Duration::from_millis(1500);

/// Detects the running guest OS (`"windows" | "macos" | "linux" | "unknown"`)
/// without requiring any guest agent, caching any non-`"unknown"` result in
/// `state.detected_os_cache` so subsequent `GET /sq/meta` calls stay `< 1 ms`.
async fn detect_guest_os(state: &UiProxyState) -> &'static str {
    // Priority 1: Explicit GUEST_OS override.
    if let Some(explicit) = state.config.guest_os.as_deref() {
        match explicit.trim().to_ascii_lowercase().as_str() {
            "windows" => return "windows",
            "macos" => return "macos",
            "linux" => return "linux",
            _ => {}
        }
    }
    // Priority 2: BACKEND=rdp always targets Windows; BACKEND=x11 attaches to an X11 Linux display.
    if state.config.backend == Backend::Rdp {
        return "windows";
    }
    if state.config.backend == Backend::X11 {
        return "linux";
    }
    // Fast cached path.
    if let Some(cached) = *state.detected_os_cache.read().await {
        return cached;
    }
    // Priority 3: Zero-agent QMP hardware & block fingerprint via SharedQmp.
    let Some(shared) = state.shared_qmp.as_ref() else {
        return "unknown";
    };
    let Some(qmp) = shared.get().await else {
        return "unknown";
    };
    let detected = tokio::time::timeout(GUEST_OS_DETECT_TIMEOUT, probe_guest_os_via_qmp(&qmp))
        .await
        .unwrap_or("unknown");
    if detected != "unknown" {
        *state.detected_os_cache.write().await = Some(detected);
    }
    detected
}

async fn probe_guest_os_via_qmp(qmp: &QmpClient) -> &'static str {
    // 1. macOS hardware fingerprint: isa-applesmc on peripheral QOM trees.
    for path in ["/machine/peripheral", "/machine/peripheral-anon"] {
        if let Ok(items) = qmp.qom_list(path).await
            && items
                .iter()
                .any(|(_, ty)| ty.to_ascii_lowercase().contains("applesmc"))
        {
            return "macos";
        }
    }

    // 2. Windows Hyper-V vCPU enlightenment fingerprint on first vCPU.
    if let Ok(Value::Array(cpus)) = qmp.query_cpus_fast().await
        && let Some(qom_path) = cpus
            .first()
            .and_then(|cpu| cpu.get("qom-path"))
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
    {
        for prop in ["hv-passthrough", "hv-relaxed", "hv-vapic", "hv-time"] {
            if matches!(qmp.qom_get(qom_path, prop).await, Ok(Value::Bool(true))) {
                return "windows";
            }
        }
    }

    // 3. Block device filename / node-name fingerprint.
    let mut block_hints: Vec<String> = Vec::new();
    if let Ok(Value::Array(blocks)) = qmp.cmd("query-block", None).await {
        for blk in blocks {
            if let Some(dev) = blk.get("device").and_then(Value::as_str) {
                block_hints.push(dev.to_ascii_lowercase());
            }
            if let Some(ins) = blk.get("inserted") {
                for key in ["node-name", "file"] {
                    if let Some(s) = ins.get(key).and_then(Value::as_str) {
                        block_hints.push(s.to_ascii_lowercase());
                    }
                }
                if let Some(fname) = ins
                    .get("image")
                    .and_then(|img| img.get("filename"))
                    .and_then(Value::as_str)
                {
                    block_hints.push(fname.to_ascii_lowercase());
                }
            }
        }
    }
    let has_any_hint = |needles: &[&str]| {
        block_hints
            .iter()
            .any(|h| needles.iter().any(|n| h.contains(n)))
    };
    if has_any_hint(&["macos", "opencore", "darwin", "osx"]) {
        return "macos";
    }
    if has_any_hint(&["windows", "win11", "win10", "win20", "virtio-win"]) {
        return "windows";
    }

    // 4. Linux direct kernel boot or distro disk hint.
    if let Ok(Value::String(kernel)) = qmp.qom_get("/machine", "kernel").await
        && !kernel.trim().is_empty()
    {
        return "linux";
    }
    if has_any_hint(&[
        "linux", "debian", "ubuntu", "fedora", "arch", "alpine", "centos", "rocky", "alma",
        "nixos", "vmlinuz", "cloudimg",
    ]) {
        return "linux";
    }

    "unknown"
}

async fn handle_vm_power(
    mut stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    basic_role: BasicAuthRole,
    action: VmPowerAction,
) -> io::Result<()> {
    if let Err(msg) = check_privileged_sq_auth(&req.headers, &state.config, basic_role) {
        return write_json(&mut stream, 401, json!({ "error": msg })).await;
    }
    let Some(qmp_path) = state.qmp_socket.as_ref() else {
        return write_json(
            &mut stream,
            503,
            json!({ "error": "QMP power controls unavailable" }),
        )
        .await;
    };
    let qmp_res = tokio::time::timeout(VM_POWER_QMP_TIMEOUT, async {
        // Reuse the live single-client QmpClient held by dbus/display.rs when
        // available so we never contend with QEMU's single-client qmp.sock.
        if let Some(shared) = state.shared_qmp.as_ref()
            && let Some(live) = shared.get().await
        {
            return match action {
                VmPowerAction::Powerdown => live.system_powerdown().await,
                VmPowerAction::Reset => live.system_reset().await,
            };
        }
        let qmp = QmpClient::connect(qmp_path).await?;
        match action {
            VmPowerAction::Powerdown => qmp.system_powerdown().await,
            VmPowerAction::Reset => qmp.system_reset().await,
        }
    })
    .await;
    match qmp_res {
        Ok(Ok(())) => {
            info!(
                target: "ui_proxy",
                action = action.as_str(),
                "QMP VM power action executed"
            );
            write_json(
                &mut stream,
                200,
                json!({ "ok": true, "action": action.as_str() }),
            )
            .await
        }
        Ok(Err(err)) => {
            warn!(
                target: "ui_proxy",
                action = action.as_str(),
                err = %err,
                "QMP VM power action failed"
            );
            write_json(&mut stream, 502, json!({ "error": "QMP command failed" })).await
        }
        Err(_) => {
            warn!(
                target: "ui_proxy",
                action = action.as_str(),
                "QMP VM power action timed out"
            );
            write_json(
                &mut stream,
                504,
                json!({ "error": "QMP command timed out" }),
            )
            .await
        }
    }
}

async fn handle_serial_ws(
    stream: TcpStream,
    req: ParsedHead,
    state: Arc<UiProxyState>,
    basic_role: BasicAuthRole,
    shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    let auth = SqToolAuth::from_ui_proxy(&state.config);
    handle_serial_ws_route(
        stream,
        req,
        state.config.serial_enabled,
        state.serial.clone(),
        state.hub.clone(),
        state.input_tx.clone(),
        &auth,
        basic_role,
        shutdown,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_serial_ws_route(
    mut stream: TcpStream,
    req: ParsedHead,
    serial_enabled: bool,
    serial: Option<Arc<SerialConsoleManager>>,
    hub: Option<Arc<FrameSnapshotHub>>,
    input_tx: Option<mpsc::Sender<InputEvent>>,
    auth: &SqToolAuth,
    basic_role: BasicAuthRole,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    if !validate_same_origin(&req.headers) {
        return write_json(
            &mut stream,
            403,
            json!({"error": "cross-origin WebSocket upgrade rejected"}),
        )
        .await;
    }
    if !serial_enabled {
        return write_json(
            &mut stream,
            404,
            json!({"error": "serial console disabled (AUTOMATION_ENABLE_SERIAL=false)"}),
        )
        .await;
    }
    let basic_authed = basic_ui_authorized_with(auth, basic_role);
    let expected_token = if basic_authed {
        None
    } else {
        let Some(tok) = auth
            .token
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(str::to_string)
        else {
            return write_json(
                &mut stream,
                401,
                json!({"error": "AUTOMATION_TOKEN is required for serial WebSocket"}),
            )
            .await;
        };
        Some(tok)
    };
    let Some(serial) = serial else {
        return write_json(
            &mut stream,
            503,
            json!({"error": "serial console manager not initialized"}),
        )
        .await;
    };
    let Some(ws_key) = req.headers.get("sec-websocket-key") else {
        return write_json(
            &mut stream,
            400,
            json!({"error": "missing Sec-WebSocket-Key header"}),
        )
        .await;
    };
    // Perform RFC 6455 upgrade handshake.
    let accept = ws_accept_key(ws_key);
    let upgrade = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(upgrade.as_bytes()).await?;
    stream.flush().await?;

    // 1. First text frame MUST authenticate (NEVER token in URL query string!).
    let mut leftover = req.leftover;
    let first = match tokio::time::timeout(
        WS_AUTH_TIMEOUT,
        ws_read_frame(&mut stream, &mut leftover),
    )
    .await
    {
        Ok(Ok(Some(WsFrame::Text(txt)))) => txt,
        _ => {
            let _ = ws_write_close(&mut stream, 1008).await;
            return Ok(());
        }
    };

    #[derive(Deserialize)]
    struct WsAuthFrame {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        token: String,
        #[serde(default)]
        owner: Option<String>,
    }
    let auth: WsAuthFrame = match serde_json::from_str::<WsAuthFrame>(&first) {
        Ok(v) if v.kind == "auth" => v,
        _ => {
            let _ = ws_write_text(
                &mut stream,
                &json!({"type":"error","code":401,"message":"first frame must be auth"})
                    .to_string(),
            )
            .await;
            let _ = ws_write_close(&mut stream, 1008).await;
            return Ok(());
        }
    };
    if let Some(ref expected) = expected_token
        && !constant_time_eq(auth.token.as_bytes(), expected.as_bytes())
    {
        let _ = ws_write_text(
            &mut stream,
            &json!({"type":"error","code":401,"message":"invalid auth token"}).to_string(),
        )
        .await;
        let _ = ws_write_close(&mut stream, 1008).await;
        return Ok(());
    }
    let owner = auth
        .owner
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("web-drawer")
        .to_string();

    let lease = match serial.acquire_or_renew_lease(&owner, None, Some(DEFAULT_LEASE_TTL_MS)) {
        Ok(v) => v,
        Err(err) => {
            let _ = ws_write_text(
                &mut stream,
                &json!({"type":"error","code":err.status(),"message":err.message()}).to_string(),
            )
            .await;
            let _ = ws_write_close(&mut stream, 1008).await;
            return Ok(());
        }
    };
    let lease_id = lease.lease_id.clone();

    // Send initial auth_ok + backlog.
    let st = serial.status();
    let backlog = serial.read(0, 0, MAX_READ_BYTES).await;
    let mut rx_cursor = backlog.cursor;
    let auth_ok = json!({
        "type": "auth_ok",
        "lease_id": lease_id,
        "attached": st.attached,
        "chardev": st.chardev,
        "backlog_b64": base64_encode(&backlog.bytes),
    });
    if ws_write_text(&mut stream, &auth_ok.to_string())
        .await
        .is_err()
    {
        serial.release_lease(&lease_id);
        return Ok(());
    }

    let mut last_attached = st.attached;
    let mut last_chardev = st.chardev.clone();
    let mut renew_interval = tokio::time::interval(Duration::from_secs(20));
    renew_interval.tick().await;

    loop {
        tokio::select! {
            chunk = serial.read(rx_cursor, 400, MAX_READ_BYTES) => {
                rx_cursor = chunk.cursor;
                if !chunk.bytes.is_empty() {
                    let msg = json!({
                        "type": "output",
                        "data_b64": base64_encode(&chunk.bytes),
                        "cursor": rx_cursor,
                    });
                    if ws_write_text(&mut stream, &msg.to_string()).await.is_err() {
                        break;
                    }
                }
                let cur_st = serial.status();
                if cur_st.attached != last_attached || cur_st.chardev != last_chardev {
                    last_attached = cur_st.attached;
                    last_chardev = cur_st.chardev.clone();
                    let msg = json!({
                        "type": "status",
                        "attached": last_attached,
                        "chardev": last_chardev,
                    });
                    if ws_write_text(&mut stream, &msg.to_string()).await.is_err() {
                        break;
                    }
                }
            }
            frame = ws_read_frame(&mut stream, &mut leftover) => {
                match frame {
                    Ok(Some(WsFrame::Text(txt))) => {
                        let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        match val.get("type").and_then(Value::as_str).unwrap_or("") {
                            "input" => {
                                let payload = if let Some(b64) = val.get("data_b64").and_then(Value::as_str) {
                                    base64_decode(b64).ok()
                                } else {
                                    val.get("data").and_then(Value::as_str).map(|s| s.as_bytes().to_vec())
                                };
                                if let Some(bytes) = payload
                                    && let Err(e) = serial.write(&lease_id, &bytes).await
                                {
                                    let _ = ws_write_text(
                                        &mut stream,
                                        &json!({"type":"error","code":e.status(),"message":e.message()}).to_string(),
                                    ).await;
                                }
                            }
                            "break" => {
                                if let Err(e) = serial.send_break(&lease_id).await {
                                    let _ = ws_write_text(
                                        &mut stream,
                                        &json!({"type":"error","code":e.status(),"message":e.message()}).to_string(),
                                    ).await;
                                }
                            }
                            "bootstrap" => {
                                let os_raw = val.get("os").and_then(Value::as_str).unwrap_or("");
                                let shell_raw = val.get("shell").and_then(Value::as_str);
                                let idle = val
                                    .get("idle_timeout_secs")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(DEFAULT_BOOTSTRAP_IDLE_SECS);
                                let res = run_ws_bootstrap(
                                    input_tx.as_ref(),
                                    hub.as_ref(),
                                    &serial,
                                    &lease_id,
                                    os_raw,
                                    shell_raw,
                                    idle,
                                    &mut rx_cursor,
                                )
                                .await;
                                if ws_write_text(&mut stream, &res.to_string()).await.is_err() {
                                    break;
                                }
                            }
                            "clipboard_sync" => {
                                let enabled = val
                                    .get("enabled")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);
                                let guest_to_host = val
                                    .get("guest_to_host")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true);
                                serial.set_clipboard_sync_for_lease(
                                    Some(&lease_id),
                                    enabled,
                                    guest_to_host,
                                );
                                if ws_write_text(
                                    &mut stream,
                                    &json!({
                                        "type": "clipboard_sync",
                                        "enabled": enabled,
                                        "guest_to_host": guest_to_host
                                    })
                                    .to_string(),
                                )
                                .await
                                .is_err()
                                {
                                    break;
                                }
                            }
                            "release" => {
                                let _ = ws_write_close(&mut stream, 1000).await;
                                break;
                            }
                            _ => {}
                        }
                    }
                    Ok(Some(WsFrame::Ping(p))) => {
                        if ws_write_pong(&mut stream, &p).await.is_err() {
                            break;
                        }
                    }
                    Ok(Some(WsFrame::Pong)) => {}
                    Ok(Some(WsFrame::Close)) | Ok(None) | Err(_) => break,
                }
            }
            _ = renew_interval.tick() => {
                if serial
                    .acquire_or_renew_lease(&owner, Some(&lease_id), Some(DEFAULT_LEASE_TTL_MS))
                    .is_err()
                {
                    break;
                }
            }
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = ws_write_close(&mut stream, 1001).await;
                    break;
                }
            }
        }
    }

    serial.release_lease(&lease_id);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_ws_bootstrap(
    input_tx: Option<&mpsc::Sender<InputEvent>>,
    hub: Option<&Arc<FrameSnapshotHub>>,
    serial: &SerialConsoleManager,
    lease_id: &str,
    os_raw: &str,
    shell_raw: Option<&str>,
    idle_secs: u64,
    rx_cursor: &mut u64,
) -> Value {
    let Ok(os) = BootstrapOs::parse(os_raw) else {
        return json!({"type":"bootstrap_result","ok":false,"ready":false,"detail":"invalid os"});
    };
    let spec = match build_bootstrap_spec(os, shell_raw, idle_secs) {
        Ok(s) => s,
        Err(e) => return json!({"type":"bootstrap_result","ok":false,"ready":false,"detail":e}),
    };
    let (Some(input_tx), Some(hub)) = (input_tx, hub) else {
        return json!({
            "type": "bootstrap_result",
            "ok": false,
            "ready": false,
            "detail": "HID input injection unavailable in this mode"
        });
    };
    if let Err(e) = inject_serial_bootstrap_hid_raw(input_tx, hub, &spec).await {
        return json!({"type":"bootstrap_result","ok":false,"ready":false,"detail":e});
    }

    let deadline = Instant::now() + Duration::from_millis(DEFAULT_BOOTSTRAP_READY_TIMEOUT_MS);
    let mut acc = String::new();
    let mut stage2_sent = spec.stage2_serial_line.is_none();
    let mut ready = false;
    while Instant::now() < deadline {
        let rem_ms = u64::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(1)
        .clamp(1, 500);
        let chunk = serial.read(*rx_cursor, rem_ms, MAX_READ_BYTES).await;
        *rx_cursor = chunk.cursor;
        if !chunk.bytes.is_empty() {
            acc.push_str(&String::from_utf8_lossy(&chunk.bytes));
            if !stage2_sent
                && acc.contains(BOOTSTRAP_STAGE1_SENTINEL)
                && spec.stage2_serial_line.is_some()
                && serial
                    .send_stage2_payload(lease_id, &spec, rx_cursor)
                    .await
                    .is_ok()
            {
                stage2_sent = true;
            }
            if stage2_sent && acc.contains(BOOTSTRAP_READY_SENTINEL) {
                ready = true;
                break;
            }
        }
    }
    if ready && spec.os == BootstrapOs::Windows {
        serial.set_bootstrapped_powershell(true);
    }
    json!({
        "type": "bootstrap_result",
        "ok": ready,
        "ready": ready,
        "detail": if ready {
            format!("received {BOOTSTRAP_READY_SENTINEL} from {} {}", spec.os.as_str(), spec.shell)
        } else {
            format!("timed out waiting for {BOOTSTRAP_READY_SENTINEL}")
        }
    })
}

// ---------------------------------------------------------------------------
// Minimal RFC 6455 Framing & HTTP Helpers (zero extra crates)
// ---------------------------------------------------------------------------

enum WsFrame {
    Text(String),
    Ping(Vec<u8>),
    Pong,
    Close,
}

fn ws_accept_key(client_key: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(client_key.trim().as_bytes());
    hasher.update(WS_GUID.as_bytes());
    let digest = hasher.finalize();
    base64_encode(&digest)
}

async fn read_exact_buffered<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
    out: &mut [u8],
) -> io::Result<bool> {
    let mut filled = 0usize;
    if !leftover.is_empty() {
        let take = leftover.len().min(out.len());
        out[..take].copy_from_slice(&leftover[..take]);
        leftover.drain(..take);
        filled += take;
    }
    while filled < out.len() {
        let n = stream.read(&mut out[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws frame",
            ));
        }
        filled += n;
    }
    Ok(true)
}

async fn ws_read_single_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
    require_masked: bool,
) -> io::Result<Option<(bool, u8, Vec<u8>)>> {
    let mut hdr = [0u8; 2];
    if !read_exact_buffered(stream, leftover, &mut hdr).await? {
        return Ok(None);
    }
    let fin = (hdr[0] & 0x80) != 0;
    let rsv = hdr[0] & 0x70;
    if rsv != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ws non-zero RSV bits rejected",
        ));
    }
    let opcode = hdr[0] & 0x0F;
    let masked = (hdr[1] & 0x80) != 0;
    if require_masked && !masked {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unmasked client ws frame rejected",
        ));
    }
    let mut len = u64::from(hdr[1] & 0x7F);
    if len == 126 {
        let mut ext = [0u8; 2];
        if !read_exact_buffered(stream, leftover, &mut ext).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws extended length",
            ));
        }
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0u8; 8];
        if !read_exact_buffered(stream, leftover, &mut ext).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws 64-bit length",
            ));
        }
        len = u64::from_be_bytes(ext);
    }
    let is_control = opcode >= 0x8;
    if is_control && (!fin || len > MAX_WS_CONTROL_FRAME_BYTES as u64) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid ws control frame",
        ));
    }
    if len > MAX_WS_FRAME_BYTES as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ws frame exceeds limit",
        ));
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        if !read_exact_buffered(stream, leftover, &mut m).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws mask key",
            ));
        }
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len as usize];
    if !payload.is_empty() {
        if !read_exact_buffered(stream, leftover, &mut payload).await? {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated ws payload",
            ));
        }
        if let Some(m) = mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= m[i & 3];
            }
        }
    }
    Ok(Some((fin, opcode, payload)))
}

async fn ws_read_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
) -> io::Result<Option<WsFrame>> {
    ws_read_frame_inner(stream, leftover, true).await
}

async fn ws_read_frame_inner<S: AsyncRead + Unpin>(
    stream: &mut S,
    leftover: &mut Vec<u8>,
    require_masked: bool,
) -> io::Result<Option<WsFrame>> {
    let mut frag_buf: Option<Vec<u8>> = None;
    loop {
        let Some((fin, opcode, payload)) =
            ws_read_single_frame(stream, leftover, require_masked).await?
        else {
            if frag_buf.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF mid-fragmented ws message",
                ));
            }
            return Ok(None);
        };
        match opcode {
            0x8 => return Ok(Some(WsFrame::Close)),
            0x9 => return Ok(Some(WsFrame::Ping(payload))),
            0xA => return Ok(Some(WsFrame::Pong)),
            0x1 => {
                if frag_buf.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected new text frame during fragmentation",
                    ));
                }
                if fin {
                    let s = String::from_utf8(payload).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in ws text")
                    })?;
                    return Ok(Some(WsFrame::Text(s)));
                }
                frag_buf = Some(payload);
            }
            0x0 => {
                let Some(buf) = frag_buf.as_mut() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected ws continuation frame",
                    ));
                };
                if buf.len().saturating_add(payload.len()) > MAX_WS_FRAME_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "fragmented ws message exceeds 64 KiB limit",
                    ));
                }
                buf.extend_from_slice(&payload);
                if fin {
                    let assembled = frag_buf.take().unwrap_or_default();
                    let s = String::from_utf8(assembled).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8 in ws text")
                    })?;
                    return Ok(Some(WsFrame::Text(s)));
                }
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsupported ws opcode",
                ));
            }
        }
    }
}

async fn ws_write_raw<S: AsyncWrite + Unpin>(
    stream: &mut S,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    let mut header = Vec::with_capacity(10);
    header.push(0x80 | (opcode & 0x0F));
    if payload.len() < 126 {
        header.push(payload.len() as u8);
    } else if payload.len() <= u16::MAX as usize {
        header.push(126);
        header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        header.push(127);
        header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    tokio::time::timeout(WS_WRITE_TIMEOUT, async {
        stream.write_all(&header).await?;
        if !payload.is_empty() {
            stream.write_all(payload).await?;
        }
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "ws write timed out"))?
}

async fn ws_write_text<S: AsyncWrite + Unpin>(stream: &mut S, text: &str) -> io::Result<()> {
    ws_write_raw(stream, 0x1, text.as_bytes()).await
}

async fn ws_write_pong<S: AsyncWrite + Unpin>(stream: &mut S, payload: &[u8]) -> io::Result<()> {
    ws_write_raw(stream, 0xA, payload).await
}

async fn ws_write_close<S: AsyncWrite + Unpin>(stream: &mut S, code: u16) -> io::Result<()> {
    ws_write_raw(stream, 0x8, &code.to_be_bytes()).await
}

async fn read_bounded_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    req: &ParsedHead,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let len = req
        .headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request body too large",
        ));
    }
    let mut body = Vec::with_capacity(len);
    let take = req.leftover.len().min(len);
    body.extend_from_slice(&req.leftover[..take]);
    while body.len() < len {
        let mut buf = [0u8; 8192];
        let want = (len - body.len()).min(buf.len());
        let n = tokio::time::timeout(PROXY_BODY_IDLE_TIMEOUT, stream.read(&mut buf[..want]))
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "request body read timed out")
            })??;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&buf[..n]);
    }
    Ok(body)
}

async fn write_asset_response(
    stream: &mut TcpStream,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write_asset_response_inner(stream, content_type, body, false).await
}

pub(crate) async fn write_asset_response_inner(
    stream: &mut TcpStream,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    let csp = if content_type.starts_with("text/html") {
        "Content-Security-Policy: default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss:; base-uri 'none'; object-src 'none'; frame-ancestors 'self'\r\n"
    } else {
        ""
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nX-Content-Type-Options: nosniff\r\n{csp}Cache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    if !head_only {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

async fn write_json(stream: &mut TcpStream, status: u16, value: Value) -> io::Result<()> {
    let body = serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec());
    write_simple_response(stream, status, "application/json", &body).await
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> io::Result<()> {
    write_response_with_headers(stream, status, content_type, &[], body).await
}

async fn write_response_with_headers<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    extra: &[(String, String)],
    body: &[u8],
) -> io::Result<()> {
    write_response_with_headers_inner(stream, status, content_type, extra, body, false).await
}

async fn write_response_with_headers_inner<S: AsyncWrite + Unpin>(
    stream: &mut S,
    status: u16,
    content_type: &str,
    extra: &[(String, String)],
    body: &[u8],
    head_only: bool,
) -> io::Result<()> {
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !head_only && !body.is_empty() {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn parse_query(target: &str) -> Result<(String, HashMap<String, String>), &'static str> {
    let (path, raw_q) = target.split_once('?').unwrap_or((target, ""));
    let mut map = HashMap::new();
    if !raw_q.is_empty() {
        for pair in raw_q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let key = percent_decode(k);
            if map.contains_key(&key) {
                return Err("duplicate query parameter");
            }
            map.insert(key, percent_decode(v));
        }
    }
    Ok((path.to_string(), map))
}

pub(crate) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode_rfc5987(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn normalize_authority(scheme_default_port: Option<u16>, authority: &str) -> String {
    let lower = authority.trim().to_ascii_lowercase();
    if let Some(def) = scheme_default_port {
        let suffix = format!(":{def}");
        if let Some(stripped) = lower.strip_suffix(&suffix) {
            return stripped.to_string();
        }
    }
    lower
}

fn validate_same_origin(headers: &HashMap<String, String>) -> bool {
    let Some(origin) = headers.get("origin") else {
        return true;
    };
    let origin = origin.trim();
    if origin.is_empty() || origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(host) = headers
        .get("host")
        .map(|h| h.trim())
        .filter(|h| !h.is_empty())
    else {
        return false;
    };
    let (default_port, rest) = if let Some(r) = origin.strip_prefix("http://") {
        (Some(80u16), r)
    } else if let Some(r) = origin.strip_prefix("https://") {
        (Some(443u16), r)
    } else {
        return false;
    };
    let origin_auth = rest.split('/').next().unwrap_or("");
    if origin_auth.is_empty() {
        return false;
    }
    normalize_authority(default_port, origin_auth) == normalize_authority(default_port, host)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BasicAuthRole {
    None,
    ReadWrite,
    ViewOnly,
}

fn basic_ui_authorized_with(auth: &SqToolAuth, basic_role: BasicAuthRole) -> bool {
    auth.effective_basic_ui_auth() && basic_role == BasicAuthRole::ReadWrite
}

/// Authorizes `/sq/files/*` (non-ticket) and `/sq/vm/cad`. Fails closed with an
/// error when `UI_TOOLS_AUTH=basic` is configured without Basic auth (even when
/// `AUTOMATION_TOKEN` is also unset).
fn check_privileged_sq_auth_with(
    headers: &HashMap<String, String>,
    auth: &SqToolAuth,
    basic_role: BasicAuthRole,
) -> Result<(), &'static str> {
    if basic_ui_authorized_with(auth, basic_role) {
        return Ok(());
    }
    if let Some(tok) = auth.token.as_deref().filter(|t| !t.is_empty()) {
        if check_bearer(headers, tok) {
            return Ok(());
        }
        return Err("missing or invalid Authorization: Bearer token");
    }
    if auth.auth_mode == UiToolsAuthMode::Basic {
        return Err("UI_TOOLS_AUTH=basic requires configured Basic auth or AUTOMATION_TOKEN");
    }
    Ok(())
}

fn check_privileged_sq_auth(
    headers: &HashMap<String, String>,
    config: &UiProxyConfig,
    basic_role: BasicAuthRole,
) -> Result<(), &'static str> {
    check_privileged_sq_auth_with(headers, &SqToolAuth::from_ui_proxy(config), basic_role)
}

pub(crate) fn classify_basic_auth(
    headers: &HashMap<String, String>,
    basic_auth: Option<&(String, String)>,
    viewonly_password: Option<&str>,
) -> BasicAuthRole {
    let Some(actual) = headers.get("authorization") else {
        return BasicAuthRole::None;
    };
    let trimmed = actual.trim();
    if trimmed.len() < 6 || !trimmed[..6].eq_ignore_ascii_case("basic ") {
        return BasicAuthRole::None;
    }
    let b64 = &trimmed[6..];
    let Ok(decoded) = base64_decode(b64.trim()) else {
        return BasicAuthRole::None;
    };
    let Ok(creds) = std::str::from_utf8(&decoded) else {
        return BasicAuthRole::None;
    };
    let Some((u, p)) = creds.split_once(':') else {
        return BasicAuthRole::None;
    };
    // Check view-only password first (fail-closed if misconfigured equal to the
    // read-write password, and matches any username such as `monitor` or
    // `SELKIES_AUTH_USER` presenting the view-only password).
    if let Some(vo) = viewonly_password.filter(|v| !v.is_empty())
        && constant_time_eq(p.as_bytes(), vo.as_bytes())
    {
        return BasicAuthRole::ViewOnly;
    }
    if let Some((user, pass)) = basic_auth
        && constant_time_eq(u.as_bytes(), user.as_bytes())
        && constant_time_eq(p.as_bytes(), pass.as_bytes())
    {
        return BasicAuthRole::ReadWrite;
    }
    BasicAuthRole::None
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

fn check_bearer(headers: &HashMap<String, String>, token: &str) -> bool {
    let Some(actual) = headers.get("authorization") else {
        return false;
    };
    let expected = format!("Bearer {token}");
    constant_time_eq(actual.as_bytes(), expected.as_bytes())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n =
            (u32::from(input[i]) << 16) | (u32::from(input[i + 1]) << 8) | u32::from(input[i + 2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = u32::from(input[i]) << 16;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = (u32::from(input[i]) << 16) | (u32::from(input[i + 1]) << 8);
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }
    let val = |c: u8| -> Result<u8, String> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("invalid base64 char".to_string()),
        }
    };
    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    for chunk in clean.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixStream;

    #[test]
    fn html_injection_inserts_drawer_tags_before_body_close() {
        let html = b"<html><head></head><body><div>Selkies</div></body></html>";
        let out = String::from_utf8(inject_drawer_tags(html)).unwrap();
        assert!(out.contains("href=\"./sq/drawer.css\""));
        assert!(out.contains("src=\"./sq/drawer.js\""));
        assert!(
            !out.contains("\"/sq/"),
            "injected HTML must never hardcode root-absolute /sq/ paths: {out}"
        );
        assert!(out.find("./sq/drawer.js").unwrap() < out.find("</body>").unwrap());

        // Standalone embedded HTML pages must use strictly relative URLs (zero root-absolute /sq/ or href="/").
        for (name, doc) in [
            ("serial.html", SERIAL_HTML),
            ("files.html", FILES_HTML),
            ("checkpoints.html", CHECKPOINTS_HTML),
        ] {
            assert!(
                doc.contains("href=\"./drawer.css\""),
                "{name} missing relative ./drawer.css"
            );
            assert!(
                doc.contains("src=\"./drawer.js\""),
                "{name} missing relative ./drawer.js"
            );
            assert!(
                doc.contains("href=\"../\""),
                "{name} missing relative ../ Desktop link"
            );
            assert!(
                !doc.contains("\"/sq/"),
                "{name} must not hardcode root /sq/ paths"
            );
            assert!(
                !doc.contains("href=\"/\""),
                "{name} must not hardcode root href=\"/\""
            );
        }
    }

    #[test]
    fn rfc6455_accept_key_matches_standard_test_vector() {
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn proxy_injects_html_serves_meta_and_ws_serial_auth_and_lease_handoff() {
        // 1. Mock upstream Selkies HTTP server.
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = "<!doctype html><html><body><div id='app'>hi</div></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        // 2. Attach mock serial stream.
        let serial = Arc::new(SerialConsoleManager::new(true));
        let (host_s, mut guest_s) = UnixStream::pair().unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let mut s_sd_rx = sd_rx.clone();
        let s_run = Arc::clone(&serial);
        tokio::spawn(async move {
            let _ = s_run
                .run_session(
                    "org.qemu.console.serial.0".into(),
                    host_s,
                    None,
                    &mut s_sd_rx,
                )
                .await;
        });
        for _ in 0..50 {
            if serial.status().attached {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 3. Start ui_proxy on ephemeral port.
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = probe.local_addr().unwrap();
        drop(probe);
        let tmp_dir = std::env::temp_dir().join("selkies-ui-proxy-test");
        let _ = std::fs::create_dir_all(&tmp_dir);

        let cfg = UiProxyConfig {
            listen_addr: proxy_addr.to_string(),
            upstream_addr: up_addr.to_string(),
            serial_enabled: true,
            token: Some("ws-secret".to_string()),
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Bearer,
            files: JailedFiles::new(tmp_dir.clone(), crate::config::FileTransferMode::Both),
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        let proxy_sd = sd_rx.clone();
        tokio::spawn(async move {
            let _ = run_ui_proxy(cfg, Some(serial), None, None, proxy_sd).await;
        });
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 4. Verify GET / injects relative ./sq/drawer.css + ./sq/drawer.js.
        let mut c1 = TcpStream::connect(proxy_addr).await.unwrap();
        c1.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp1 = Vec::new();
        c1.read_to_end(&mut resp1).await.unwrap();
        let resp1_str = String::from_utf8_lossy(&resp1);
        assert!(resp1_str.contains("href=\"./sq/drawer.css\""));
        assert!(resp1_str.contains("src=\"./sq/drawer.js\""));
        assert!(!resp1_str.contains("\"/sq/"));

        // 5. Verify GET /sq/meta.
        let mut c2 = TcpStream::connect(proxy_addr).await.unwrap();
        c2.write_all(b"GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp2 = Vec::new();
        c2.read_to_end(&mut resp2).await.unwrap();
        let body2 = &resp2[find_bytes(&resp2, b"\r\n\r\n").unwrap() + 4..];
        let meta: Value = serde_json::from_slice(body2).unwrap();
        assert_eq!(meta["ui_tools"], true);
        assert_eq!(meta["serial_enabled"], true);
        assert_eq!(meta["serial_attached"], true);
        assert_eq!(meta["files_mode"], "both");

        // 6. Verify /sq/serial/ws auth fail (bad token) -> 401 error frame.
        let mut ws_bad = TcpStream::connect(proxy_addr).await.unwrap();
        ws_bad
            .write_all(b"GET /sq/serial/ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n")
            .await
            .unwrap();
        let mut lo = Vec::new();
        let mut hdr_buf = [0u8; 256];
        let n = ws_bad.read(&mut hdr_buf).await.unwrap();
        let h_end = find_bytes(&hdr_buf[..n], b"\r\n\r\n").unwrap() + 4;
        assert!(String::from_utf8_lossy(&hdr_buf[..h_end]).contains("101 Switching Protocols"));
        lo.extend_from_slice(&hdr_buf[h_end..n]);
        ws_write_client_text(
            &mut ws_bad,
            &json!({"type":"auth","token":"wrong","owner":"web-drawer"}).to_string(),
        )
        .await
        .unwrap();
        if let Ok(Some(WsFrame::Text(msg))) = ws_read_frame_inner(&mut ws_bad, &mut lo, false).await
        {
            let v: Value = serde_json::from_str(&msg).unwrap();
            assert_eq!(v["type"], "error");
            assert_eq!(v["code"], 401);
        } else {
            panic!("expected 401 error frame");
        }
        drop(ws_bad);

        // 7. Verify /sq/serial/ws auth ok + I/O + clean lease release on close -> second tab acquires!
        let mut ws_ok = TcpStream::connect(proxy_addr).await.unwrap();
        ws_ok
            .write_all(b"GET /sq/serial/ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n")
            .await
            .unwrap();
        let mut lo2 = Vec::new();
        let n2 = ws_ok.read(&mut hdr_buf).await.unwrap();
        let h_end2 = find_bytes(&hdr_buf[..n2], b"\r\n\r\n").unwrap() + 4;
        lo2.extend_from_slice(&hdr_buf[h_end2..n2]);
        ws_write_client_text(
            &mut ws_ok,
            &json!({"type":"auth","token":"ws-secret","owner":"web-drawer"}).to_string(),
        )
        .await
        .unwrap();
        let Some(WsFrame::Text(ok_msg)) = ws_read_frame_inner(&mut ws_ok, &mut lo2, false)
            .await
            .unwrap()
        else {
            panic!("expected auth_ok");
        };
        let ok_v: Value = serde_json::from_str(&ok_msg).unwrap();
        assert_eq!(ok_v["type"], "auth_ok");

        ws_write_client_text(
            &mut ws_ok,
            &json!({"type":"input","data":"hi\n"}).to_string(),
        )
        .await
        .unwrap();
        let mut gbuf = [0u8; 16];
        let gn = guest_s.read(&mut gbuf).await.unwrap();
        assert_eq!(&gbuf[..gn], b"hi\n");
        guest_s.write_all(b"yo\n").await.unwrap();

        let Some(WsFrame::Text(out_msg)) = ws_read_frame_inner(&mut ws_ok, &mut lo2, false)
            .await
            .unwrap()
        else {
            panic!("expected output frame");
        };
        let out_v: Value = serde_json::from_str(&out_msg).unwrap();
        assert_eq!(out_v["type"], "output");
        assert_eq!(
            base64_decode(out_v["data_b64"].as_str().unwrap()).unwrap(),
            b"yo\n"
        );

        // Explicit release -> closes cleanly and frees lease.
        ws_write_client_text(&mut ws_ok, &json!({"type":"release"}).to_string())
            .await
            .unwrap();
        drop(ws_ok);
        tokio::time::sleep(Duration::from_millis(30)).await;

        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    async fn ws_write_client_text<S: AsyncWrite + Unpin>(
        stream: &mut S,
        text: &str,
    ) -> io::Result<()> {
        let payload = text.as_bytes();
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut header = Vec::with_capacity(14);
        header.push(0x81); // FIN + Text
        if payload.len() < 126 {
            header.push(0x80 | (payload.len() as u8));
        } else if payload.len() <= u16::MAX as usize {
            header.push(0x80 | 126);
            header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            header.push(0x80 | 127);
            header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        header.extend_from_slice(&mask);
        let masked: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ mask[i & 3])
            .collect();
        stream.write_all(&header).await?;
        stream.write_all(&masked).await?;
        stream.flush().await
    }

    async fn raw_http(addr: std::net::SocketAddr, req: &str) -> String {
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn hardening_basic_auth_csrf_origin_http_framing_and_ws_parser() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = probe.local_addr().unwrap();
        drop(probe);
        let tmp_dir = std::env::temp_dir().join("selkies-ui-proxy-harden-test");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("c++file.txt"), b"hello").unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let cfg = UiProxyConfig {
            listen_addr: proxy_addr.to_string(),
            upstream_addr: "127.0.0.1:1".to_string(),
            serial_enabled: true,
            token: None,
            basic_auth: Some(("admin".to_string(), "s3cr3t".to_string())),
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Bearer,
            files: JailedFiles::new(tmp_dir.clone(), crate::config::FileTransferMode::Both),
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        let transfers = Arc::new(TransferManager::new(
            cfg.files.clone(),
            TransferConfig::default(),
        ));
        let ticket = transfers.mint_download_ticket("c++file.txt").unwrap();
        tokio::spawn(run_ui_proxy_full(
            cfg,
            None,
            Arc::clone(&transfers),
            None,
            None,
            None,
            sd_rx.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        let basic_hdr = format!("Basic {}", base64_encode(b"admin:s3cr3t"));

        // 1. F-01: Unauthenticated /sq/meta, /sq/files/list, /sq/vm/cad -> 401 + WWW-Authenticate!
        for req in [
            "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "POST /sq/vm/cad HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\n\r\n",
        ] {
            let resp = raw_http(proxy_addr, req).await;
            assert!(
                resp.starts_with("HTTP/1.1 401"),
                "expected 401, got: {resp}"
            );
            assert!(resp.contains("WWW-Authenticate: Basic realm=\"selkies\""));
        }

        // Valid Basic Auth succeeds on /sq/meta and /sq/files/list.
        let resp_ok = raw_http(
            proxy_addr,
            &format!(
                "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {basic_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(resp_ok.starts_with("HTTP/1.1 200"));
        assert!(resp_ok.contains("\"files_auth_required\":true"));

        // Ticket download works without Basic Auth AND emits sanitized RFC 5987 Content-Disposition (F-09).
        let resp_dl = raw_http(
            proxy_addr,
            &format!(
                "GET /sq/files/download?ticket={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                ticket.ticket
            ),
        )
        .await;
        assert!(resp_dl.starts_with("HTTP/1.1 200"));
        assert!(resp_dl.contains("filename*=UTF-8''c%2B%2Bfile.txt"));
        assert!(resp_dl.ends_with("hello"));

        // 2. F-02: Cross-origin POST -> 403; cross-origin WS upgrade -> 403; missing CSRF+Auth header -> 403.
        let resp_xorig = raw_http(
            proxy_addr,
            &format!(
                "POST /sq/vm/cad HTTP/1.1\r\nHost: localhost:8080\r\nOrigin: https://evil.example\r\nAuthorization: {basic_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
            ),
        )
        .await;
        assert!(resp_xorig.starts_with("HTTP/1.1 403"));
        assert!(!validate_same_origin(&HashMap::from([
            ("origin".to_string(), "null".to_string()),
            ("host".to_string(), "localhost:8080".to_string()),
        ])));
        assert!(validate_same_origin(&HashMap::from([
            ("origin".to_string(), "http://localhost:8080".to_string()),
            ("host".to_string(), "localhost:8080".to_string()),
        ])));

        let resp_ws_xorig = raw_http(
            proxy_addr,
            &format!(
                "GET /sq/serial/ws HTTP/1.1\r\nHost: localhost:8080\r\nOrigin: https://evil.example\r\nAuthorization: {basic_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            ),
        )
        .await;
        assert!(resp_ws_xorig.starts_with("HTTP/1.1 403"));

        // 3. F-07: Duplicate Content-Length, Transfer-Encoding on /sq/*, non-canonical //sq/, duplicate query -> 400.
        for bad_req in [
            "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nContent-Length: 5\r\n\r\n",
            "POST /sq/vm/cad HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n",
            "GET //sq/meta HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET /%73q/meta HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET /sq/files/list?path=a&path=b HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ] {
            let resp = raw_http(proxy_addr, bad_req).await;
            assert!(
                resp.starts_with("HTTP/1.1 400"),
                "expected 400 for {bad_req:?}, got: {resp}"
            );
        }

        // 4. F-09: percent_decode preserves literal '+'.
        assert_eq!(percent_decode("c++file%20name.txt"), "c++file name.txt");

        // 5. F-12: /sq/serial HTML carries CSP; /sq/checkpoints disabled -> 404 even with Accept: text/html.
        let resp_html = raw_http(
            proxy_addr,
            &format!(
                "GET /sq/serial HTTP/1.1\r\nHost: localhost\r\nAuthorization: {basic_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(resp_html.contains("Content-Security-Policy:"));
        let resp_ckpt = raw_http(
            proxy_addr,
            &format!("GET /sq/checkpoints HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\nAuthorization: {basic_hdr}\r\n\r\n"),
        )
        .await;
        assert!(resp_ckpt.starts_with("HTTP/1.1 404"));

        // 6. F-06: ws_read_frame rejects truncated EOF, unmasked client frame, non-zero RSV, >125B control frame, and assembles valid fragments.
        let mut lo = Vec::new();
        let mut truncated = &b"\x81\x85"[..]; // claims 5-byte masked payload, EOF immediately
        assert!(ws_read_frame(&mut truncated, &mut lo).await.is_err());

        let mut unmasked = &b"\x81\x02hi"[..];
        assert!(ws_read_frame(&mut unmasked, &mut lo).await.is_err());

        let mut bad_rsv = &b"\xC1\x80\x00\x00\x00\x00"[..];
        assert!(ws_read_frame(&mut bad_rsv, &mut lo).await.is_err());

        let mut big_ping = vec![0x89u8, 0x80 | 126, 0x00, 126, 0, 0, 0, 0];
        big_ping.extend(std::iter::repeat_n(b'a', 126));
        let mut ping_slice = big_ping.as_slice();
        assert!(ws_read_frame(&mut ping_slice, &mut lo).await.is_err());

        // Valid 2-fragment masked text message ("he" + "llo" => "hello").
        let frag1 = [0x01u8, 0x82, 0, 0, 0, 0, b'h', b'e'];
        let frag2 = [0x80u8, 0x83, 0, 0, 0, 0, b'l', b'l', b'o'];
        let mut frags = Vec::new();
        frags.extend_from_slice(&frag1);
        frags.extend_from_slice(&frag2);
        let mut frag_slice = frags.as_slice();
        match ws_read_frame(&mut frag_slice, &mut lo).await.unwrap() {
            Some(WsFrame::Text(s)) => assert_eq!(s, "hello"),
            _ => panic!("expected assembled fragmented text frame"),
        }

        // 7. F-12: dechunk rejects missing trailing CRLF.
        assert!(dechunk(b"4\r\nWikiXX0\r\n\r\n").is_none());
        assert_eq!(dechunk(b"4\r\nWiki\r\n0\r\n\r\n").unwrap(), b"Wiki");

        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn ui_tools_auth_basic_vs_bearer_and_viewonly_monitor_protection() {
        use crate::checkpoints::CheckpointConfig;

        // Mock upstream Selkies server returning HTML for GET /.
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = "<!doctype html><html><body><div id='selkies'>ok</div></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let tmp_dir = std::env::temp_dir().join("selkies-ui-proxy-auth-modes-test");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let files_dir = tmp_dir.join("files");
        let ckpt_dir = tmp_dir.join("ckpts");
        std::fs::create_dir_all(&files_dir).unwrap();
        std::fs::create_dir_all(&ckpt_dir).unwrap();
        std::fs::write(files_dir.join("note.txt"), b"hello-basic").unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);

        // Attach mock serial console.
        let serial = Arc::new(SerialConsoleManager::new(true));
        let (host_s, mut guest_s) = UnixStream::pair().unwrap();
        let mut s_sd_rx = sd_rx.clone();
        let s_run = Arc::clone(&serial);
        tokio::spawn(async move {
            let _ = s_run
                .run_session(
                    "org.qemu.console.serial.0".into(),
                    host_s,
                    None,
                    &mut s_sd_rx,
                )
                .await;
        });
        for _ in 0..50 {
            if serial.status().attached {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(32);
        let ckpt = Arc::new(CheckpointManager::new(
            CheckpointConfig {
                enabled: true,
                state_dir: ckpt_dir.clone(),
                max_unpinned: 3,
                max_pinned: 5,
                min_free_bytes: 0,
                auto_prune: true,
            },
            Some(input_tx.clone()),
            Some(Arc::clone(&serial)),
        ));

        let rw_hdr = format!("Basic {}", base64_encode(b"admin:rw-secret"));
        let vo_same_user_hdr = format!("Basic {}", base64_encode(b"admin:vo-secret"));
        let vo_monitor_hdr = format!("Basic {}", base64_encode(b"monitor:vo-secret"));
        let bearer_hdr = "Bearer srv-only-token".to_string();

        // --- A. UI_TOOLS_AUTH=basic mode ---
        let probe_basic = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let basic_addr = probe_basic.local_addr().unwrap();
        drop(probe_basic);
        let basic_files =
            JailedFiles::new(files_dir.clone(), crate::config::FileTransferMode::Both);
        let basic_transfers = Arc::new(TransferManager::new(
            basic_files.clone(),
            TransferConfig::default(),
        ));
        let basic_ticket = basic_transfers.mint_download_ticket("note.txt").unwrap();
        let basic_cfg = UiProxyConfig {
            listen_addr: basic_addr.to_string(),
            upstream_addr: up_addr.to_string(),
            serial_enabled: true,
            token: Some("srv-only-token".to_string()),
            basic_auth: Some(("admin".to_string(), "rw-secret".to_string())),
            viewonly_password: Some("vo-secret".to_string()),
            auth_mode: UiToolsAuthMode::Basic,
            files: basic_files,
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        tokio::spawn(run_ui_proxy_full(
            basic_cfg,
            Some(Arc::clone(&serial)),
            Arc::clone(&basic_transfers),
            Some(Arc::clone(&ckpt)),
            None,
            Some(input_tx.clone()),
            sd_rx.clone(),
        ));

        // --- B. UI_TOOLS_AUTH=bearer mode (default) ---
        let probe_bearer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bearer_addr = probe_bearer.local_addr().unwrap();
        drop(probe_bearer);
        let bearer_files =
            JailedFiles::new(files_dir.clone(), crate::config::FileTransferMode::Both);
        let bearer_transfers = Arc::new(TransferManager::new(
            bearer_files.clone(),
            TransferConfig::default(),
        ));
        let bearer_cfg = UiProxyConfig {
            listen_addr: bearer_addr.to_string(),
            upstream_addr: up_addr.to_string(),
            serial_enabled: true,
            token: Some("srv-only-token".to_string()),
            basic_auth: Some(("admin".to_string(), "rw-secret".to_string())),
            viewonly_password: Some("vo-secret".to_string()),
            auth_mode: UiToolsAuthMode::Bearer,
            files: bearer_files,
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        tokio::spawn(run_ui_proxy_full(
            bearer_cfg,
            Some(Arc::clone(&serial)),
            Arc::clone(&bearer_transfers),
            Some(Arc::clone(&ckpt)),
            None,
            Some(input_tx.clone()),
            sd_rx.clone(),
        ));

        // --- C. UI_TOOLS_AUTH=basic with basic_auth=None (must fail closed to bearer!) ---
        let probe_failclosed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let failclosed_addr = probe_failclosed.local_addr().unwrap();
        drop(probe_failclosed);
        let fc_files = JailedFiles::new(files_dir.clone(), crate::config::FileTransferMode::Both);
        let fc_transfers = Arc::new(TransferManager::new(
            fc_files.clone(),
            TransferConfig::default(),
        ));
        let fc_cfg = UiProxyConfig {
            listen_addr: failclosed_addr.to_string(),
            upstream_addr: up_addr.to_string(),
            serial_enabled: true,
            token: Some("srv-only-token".to_string()),
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Basic,
            files: fc_files,
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        assert!(!fc_cfg.effective_basic_ui_auth());
        tokio::spawn(run_ui_proxy_full(
            fc_cfg,
            Some(Arc::clone(&serial)),
            fc_transfers,
            Some(Arc::clone(&ckpt)),
            None,
            Some(input_tx.clone()),
            sd_rx.clone(),
        ));

        tokio::time::sleep(Duration::from_millis(50)).await;

        // 1. Root HTML injection: read-write Basic auth injects ./sq/drawer.{css,js};
        //    view-only Basic auth (both admin:vo and monitor:vo) MUST skip injection!
        for addr in [basic_addr, bearer_addr] {
            let rw_html = raw_http(
                addr,
                &format!("GET / HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"),
            )
            .await;
            assert!(rw_html.starts_with("HTTP/1.1 200"));
            assert!(rw_html.contains("href=\"./sq/drawer.css\""));
            assert!(rw_html.contains("src=\"./sq/drawer.js\""));

            for vo_hdr in [&vo_same_user_hdr, &vo_monitor_hdr] {
                let vo_html = raw_http(
                    addr,
                    &format!(
                        "GET / HTTP/1.1\r\nHost: localhost\r\nAuthorization: {vo_hdr}\r\n\r\n"
                    ),
                )
                .await;
                assert!(vo_html.starts_with("HTTP/1.1 200"));
                assert!(vo_html.contains("<div id='selkies'>ok</div>"));
                assert!(
                    !vo_html.contains("drawer.css") && !vo_html.contains("drawer.js"),
                    "view-only GET / must NOT inject drawer tags: {vo_html}"
                );
            }
        }

        // 2. View-only Basic auth MUST receive 403 Forbidden on EVERY /sq and /sq/* path
        //    (including case, dot-segment, repeated-slash, and percent-encoded variants)
        //    regardless of UI_TOOLS_AUTH=basic or UI_TOOLS_AUTH=bearer!
        let sq_probes = [
            ("GET", "/sq"),
            ("GET", "/sq/"),
            ("GET", "/sq/meta"),
            ("GET", "/SQ/meta"),
            ("GET", "/Sq"),
            ("GET", "/./sq/meta"),
            ("GET", "/assets/../sq/meta"),
            ("GET", "//sq/meta"),
            ("GET", "/%73%71/meta"),
            ("GET", "/sq/drawer.css"),
            ("GET", "/sq/drawer.js"),
            ("GET", "/sq/serial"),
            ("GET", "/sq/files"),
            ("GET", "/sq/checkpoints"),
            ("GET", "/sq/files/list"),
            ("POST", "/sq/vm/cad"),
            ("GET", "/sq/checkpoints/capabilities"),
            ("GET", "/sq/serial/ws"),
        ];
        for addr in [basic_addr, bearer_addr] {
            for vo_hdr in [&vo_same_user_hdr, &vo_monitor_hdr] {
                for (method, path) in sq_probes {
                    let resp = raw_http(
                        addr,
                        &format!(
                            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {vo_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
                        ),
                    )
                    .await;
                    assert!(
                        resp.starts_with("HTTP/1.1 403"),
                        "expected 403 for view-only {method} {path} on {addr}, got: {resp}"
                    );
                }
                let dl_resp = raw_http(
                    addr,
                    &format!(
                        "GET /sq/files/download?ticket={} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {vo_hdr}\r\n\r\n",
                        basic_ticket.ticket
                    ),
                )
                .await;
                assert!(
                    dl_resp.starts_with("HTTP/1.1 403"),
                    "expected 403 for view-only ticket download, got: {dl_resp}"
                );
            }

            // Non-view-only callers must receive 400 on non-canonical case/dot/encoded /sq paths.
            for bad_sq in [
                "/SQ/meta",
                "/Sq",
                "/./sq/meta",
                "/assets/../sq/meta",
                "//sq/meta",
                "/%73%71/meta",
            ] {
                let resp = raw_http(
                    addr,
                    &format!(
                        "GET {bad_sq} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"
                    ),
                )
                .await;
                assert!(
                    resp.starts_with("HTTP/1.1 400"),
                    "expected 400 for non-canonical {bad_sq} on {addr}, got: {resp}"
                );
            }
        }

        // 3. UI_TOOLS_AUTH=basic: read-write Basic auth works across /sq/meta, /sq/files/*,
        //    /sq/checkpoints*, /sq/vm/cad, and /sq/serial/ws WITHOUT AUTOMATION_TOKEN!
        let meta_basic_raw = raw_http(
            basic_addr,
            &format!("GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"),
        )
        .await;
        assert!(meta_basic_raw.starts_with("HTTP/1.1 200"));
        let meta_basic: Value = serde_json::from_str(
            meta_basic_raw
                .split_once("\r\n\r\n")
                .map(|(_, b)| b)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(meta_basic["auth_mode"], "basic");
        assert_eq!(meta_basic["token_required"], false);
        assert_eq!(meta_basic["serial_auth_required"], false);
        assert_eq!(meta_basic["files_token_required"], false);
        assert_eq!(meta_basic["checkpoints_auth_required"], false);

        let files_basic = raw_http(
            basic_addr,
            &format!(
                "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            files_basic.starts_with("HTTP/1.1 200") && files_basic.contains("note.txt"),
            "basic auth /sq/files/list failed: {files_basic}"
        );

        let tkt_body = r#"{"path":"note.txt"}"#;
        let tkt_basic = raw_http(
            basic_addr,
            &format!(
                "POST /sq/files/download-ticket HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{tkt_body}",
                tkt_body.len()
            ),
        )
        .await;
        assert!(tkt_basic.starts_with("HTTP/1.1 200"));
        assert!(
            tkt_basic.contains("./sq/files/download?ticket="),
            "download-ticket URL must be relative: {tkt_basic}"
        );

        let ckpt_basic = raw_http(
            basic_addr,
            &format!(
                "GET /sq/checkpoints HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nAuthorization: {rw_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            ckpt_basic.starts_with("HTTP/1.1 200"),
            "basic auth /sq/checkpoints failed: {ckpt_basic}"
        );

        let cad_basic = raw_http(
            basic_addr,
            &format!(
                "POST /sq/vm/cad HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
            ),
        )
        .await;
        assert!(
            cad_basic.starts_with("HTTP/1.1 200"),
            "basic auth /sq/vm/cad failed: {cad_basic}"
        );
        assert!(
            input_rx.try_recv().is_ok(),
            "expected Ctrl+Alt+Del input events"
        );

        // /sq/serial/ws under UI_TOOLS_AUTH=basic accepts auth frame with NO token!
        let mut ws_basic = TcpStream::connect(basic_addr).await.unwrap();
        ws_basic
            .write_all(
                format!(
                    "GET /sq/serial/ws HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut lo = Vec::new();
        let mut hdr_buf = [0u8; 256];
        let n = ws_basic.read(&mut hdr_buf).await.unwrap();
        let h_end = find_bytes(&hdr_buf[..n], b"\r\n\r\n").unwrap() + 4;
        assert!(String::from_utf8_lossy(&hdr_buf[..h_end]).contains("101 Switching Protocols"));
        lo.extend_from_slice(&hdr_buf[h_end..n]);
        ws_write_client_text(
            &mut ws_basic,
            &json!({"type":"auth","owner":"web-drawer"}).to_string(),
        )
        .await
        .unwrap();
        let Some(WsFrame::Text(ok_msg)) = ws_read_frame_inner(&mut ws_basic, &mut lo, false)
            .await
            .unwrap()
        else {
            panic!("expected auth_ok under UI_TOOLS_AUTH=basic");
        };
        let ok_v: Value = serde_json::from_str(&ok_msg).unwrap();
        assert_eq!(ok_v["type"], "auth_ok");
        ws_write_client_text(
            &mut ws_basic,
            &json!({"type":"input","data":"ok\n"}).to_string(),
        )
        .await
        .unwrap();
        let mut gbuf = [0u8; 16];
        let gn = guest_s.read(&mut gbuf).await.unwrap();
        assert_eq!(&gbuf[..gn], b"ok\n");
        ws_write_client_text(&mut ws_basic, &json!({"type":"release"}).to_string())
            .await
            .unwrap();
        drop(ws_basic);
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 4. UI_TOOLS_AUTH=bearer (default): read-write Basic auth alone MUST get 401
        //    on privileged endpoints, while valid Bearer AUTOMATION_TOKEN succeeds!
        let meta_bearer_raw = raw_http(
            bearer_addr,
            &format!("GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"),
        )
        .await;
        let meta_bearer: Value = serde_json::from_str(
            meta_bearer_raw
                .split_once("\r\n\r\n")
                .map(|(_, b)| b)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(meta_bearer["auth_mode"], "bearer");
        assert_eq!(meta_bearer["token_required"], true);
        assert_eq!(meta_bearer["serial_auth_required"], true);

        for req in [
            format!(
                "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"
            ),
            format!(
                "GET /sq/checkpoints HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nAuthorization: {rw_hdr}\r\n\r\n"
            ),
            format!(
                "POST /sq/vm/cad HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
            ),
        ] {
            let resp = raw_http(bearer_addr, &req).await;
            assert!(
                resp.starts_with("HTTP/1.1 401"),
                "bearer mode must reject Basic-only request with 401: {resp}"
            );
        }
        // Valid Bearer token succeeds in bearer mode.
        let files_bearer_ok = raw_http(
            bearer_addr,
            &format!(
                "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(files_bearer_ok.starts_with("HTTP/1.1 200"));

        // `/sq/mobile/files/*` and `/sq/mobile/checkpoints*` mirror auth & reuse shared handlers.
        let mobile_files_ok = raw_http(
            bearer_addr,
            &format!(
                "GET /sq/mobile/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(
            mobile_files_ok.starts_with("HTTP/1.1 200") && mobile_files_ok.contains("note.txt"),
            "mobile files list failed: {mobile_files_ok}"
        );
        let mobile_ckpt_ok = raw_http(
            bearer_addr,
            &format!(
                "GET /sq/mobile/checkpoints HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(mobile_ckpt_ok.starts_with("HTTP/1.1 200"));
        let mobile_tkt_body = r#"{"path":"note.txt"}"#;
        let mobile_tkt_raw = raw_http(
            bearer_addr,
            &format!(
                "POST /sq/mobile/files/download-ticket HTTP/1.1\r\nHost: localhost\r\nAuthorization: {bearer_hdr}\r\nX-Selkies-CSRF: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{mobile_tkt_body}",
                mobile_tkt_body.len()
            ),
        )
        .await;
        assert!(mobile_tkt_raw.starts_with("HTTP/1.1 200"));
        let mobile_tkt_json: Value =
            serde_json::from_str(mobile_tkt_raw.split_once("\r\n\r\n").unwrap().1).unwrap();
        let mobile_ticket = mobile_tkt_json["ticket"].as_str().unwrap();
        let mobile_dl = raw_http(
            bearer_addr,
            &format!(
                "GET /sq/mobile/files/download?ticket={mobile_ticket} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            ),
        )
        .await;
        assert!(
            mobile_dl.starts_with("HTTP/1.1 200"),
            "mobile ticket download failed: {mobile_dl}"
        );

        // 5. Fail-closed: UI_TOOLS_AUTH=basic without Basic auth configured falls back to bearer!
        let fc_meta_raw = raw_http(
            failclosed_addr,
            "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        let fc_meta: Value =
            serde_json::from_str(fc_meta_raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap())
                .unwrap();
        assert_eq!(fc_meta["auth_mode"], "bearer");
        assert_eq!(fc_meta["token_required"], true);
        let fc_files = raw_http(
            failclosed_addr,
            "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        assert!(fc_files.starts_with("HTTP/1.1 401"));

        // 6. Fail-closed: UI_TOOLS_AUTH=basic with BOTH basic_auth=None AND token=None
        //    must reject /sq/files/* (non-ticket), /sq/vm/cad, /sq/checkpoints, /sq/serial/ws with 401!
        let probe_no_creds = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let no_creds_addr = probe_no_creds.local_addr().unwrap();
        drop(probe_no_creds);
        let nc_files = JailedFiles::new(files_dir.clone(), crate::config::FileTransferMode::Both);
        let nc_transfers = Arc::new(TransferManager::new(
            nc_files.clone(),
            TransferConfig::default(),
        ));
        let nc_ticket = nc_transfers.mint_download_ticket("note.txt").unwrap();
        let nc_cfg = UiProxyConfig {
            listen_addr: no_creds_addr.to_string(),
            upstream_addr: up_addr.to_string(),
            serial_enabled: true,
            token: None,
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Basic,
            files: nc_files,
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        tokio::spawn(run_ui_proxy_full(
            nc_cfg,
            Some(Arc::clone(&serial)),
            nc_transfers,
            Some(Arc::clone(&ckpt)),
            None,
            Some(input_tx),
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        let nc_meta_raw = raw_http(
            no_creds_addr,
            "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .await;
        let nc_meta: Value =
            serde_json::from_str(nc_meta_raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap())
                .unwrap();
        assert_eq!(nc_meta["auth_mode"], "bearer");
        assert_eq!(nc_meta["token_required"], true);
        assert_eq!(nc_meta["files_token_required"], true);
        for req in [
            "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "POST /sq/vm/cad HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\n\r\n",
            "GET /sq/checkpoints HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\n",
            "GET /sq/serial/ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        ] {
            let resp = raw_http(no_creds_addr, req).await;
            assert!(
                resp.starts_with("HTTP/1.1 401"),
                "UI_TOOLS_AUTH=basic without basic_auth or token must fail closed (401) for {req:?}, got: {resp}"
            );
        }
        // Opaque capability ticket download still succeeds cleanly.
        let nc_dl = raw_http(
            no_creds_addr,
            &format!(
                "GET /sq/files/download?ticket={} HTTP/1.1\r\nHost: localhost\r\n\r\n",
                nc_ticket.ticket
            ),
        )
        .await;
        assert!(nc_dl.starts_with("HTTP/1.1 200") && nc_dl.ends_with("hello-basic"));

        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn rdp_backend_ui_proxy_serves_files_and_reports_no_serial_or_checkpoints() {
        // Bind mock upstream Selkies on an ephemeral port (effective_selkies_internal_port).
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = "<!doctype html><html><body><div>RDP Selkies</div></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = probe.local_addr().unwrap().port();
        let proxy_addr = probe.local_addr().unwrap();
        drop(probe);

        let tmp_dir = std::env::temp_dir().join("selkies-ui-proxy-rdp-test");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("win-file.txt"), b"from-win11").unwrap();

        let env_map: HashMap<String, String> = [
            ("BACKEND", "rdp"),
            ("RDP_HOST", "127.0.0.1"),
            ("ENABLE_UI_TOOLS", "true"),
            ("UI_TOOLS_AUTH", "basic"),
            ("SELKIES_BIND_HOST", "127.0.0.1"),
            ("SELKIES_PORT", &proxy_port.to_string()),
            ("SELKIES_INTERNAL_PORT", &up_port.to_string()),
            ("SELKIES_AUTH_USER", "rdpuser"),
            ("SELKIES_AUTH_PASSWORD", "rdppass"),
            ("FILE_TRANSFER_DIR", tmp_dir.to_str().unwrap()),
            ("ENABLE_FILE_TRANSFERS", "both"),
            ("AUTOMATION_ENABLE_SERIAL", "true"),
            ("AUTOMATION_TOKEN", "server-only-tok"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let cfg =
            Config::load_with_reader(|k| env_map.get(k).cloned(), |_| Ok(Vec::new())).unwrap();
        let proxy_cfg = UiProxyConfig::from_config(&cfg);
        assert!(
            !proxy_cfg.serial_enabled,
            "Backend::Rdp must cleanly report serial_enabled=false"
        );
        assert_eq!(proxy_cfg.upstream_addr, format!("127.0.0.1:{up_port}"));

        let (sd_tx, sd_rx) = watch::channel(false);
        let transfers = Arc::new(TransferManager::new(
            proxy_cfg.files.clone(),
            TransferConfig::from_config(&cfg),
        ));
        tokio::spawn(run_ui_proxy_full(
            proxy_cfg, None, transfers, None, None, None, sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        let basic_hdr = format!("Basic {}", base64_encode(b"rdpuser:rdppass"));
        let root_resp = raw_http(
            proxy_addr,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\nAuthorization: {basic_hdr}\r\n\r\n"),
        )
        .await;
        assert!(root_resp.starts_with("HTTP/1.1 200"));
        assert!(root_resp.contains("RDP Selkies"));
        assert!(root_resp.contains("href=\"./sq/drawer.css\""));
        assert!(root_resp.contains("src=\"./sq/drawer.js\""));

        let meta_raw = raw_http(
            proxy_addr,
            &format!(
                "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {basic_hdr}\r\n\r\n"
            ),
        )
        .await;
        let meta: Value =
            serde_json::from_str(meta_raw.split_once("\r\n\r\n").map(|(_, b)| b).unwrap()).unwrap();
        assert_eq!(meta["ui_tools"], true);
        assert_eq!(meta["auth_mode"], "basic");
        assert_eq!(meta["serial_enabled"], false);
        assert_eq!(meta["checkpoints_enabled"], false);
        assert_eq!(meta["files_enabled"], true);

        let list_raw = raw_http(
            proxy_addr,
            &format!(
                "GET /sq/files/list HTTP/1.1\r\nHost: localhost\r\nAuthorization: {basic_hdr}\r\n\r\n"
            ),
        )
        .await;
        assert!(list_raw.starts_with("HTTP/1.1 200") && list_raw.contains("win-file.txt"));

        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn non_upgrade_passthrough_forces_connection_close_and_supports_sq_head() {
        use std::sync::Mutex;

        // Keep-alive-capable mock upstream mimicking loopback selkies (:8081):
        // - Keeps HTTP/1.1 connections open unless the forwarded request sends
        //   `Connection: close` (exact precondition of the keep-alive bypass bug).
        // - Returns 404 on `/sq/*` (upstream has no `/sq/*` routes).
        // - Upgrades `/api/websockets` to a live bidirectional raw tunnel.
        let seen_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_bg = Arc::clone(&seen_requests);
        let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = up_listener.accept().await {
                let seen_conn = Arc::clone(&seen_bg);
                tokio::spawn(async move {
                    let mut carry = Vec::new();
                    loop {
                        let mut buf = std::mem::take(&mut carry);
                        let mut tmp = [0u8; 4096];
                        let hdr_end = loop {
                            if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                                break Some(pos + 4);
                            }
                            let Ok(n) = s.read(&mut tmp).await else {
                                break None;
                            };
                            if n == 0 {
                                break None;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        };
                        let Some(hdr_end) = hdr_end else {
                            break;
                        };
                        let head = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
                        seen_conn.lock().unwrap().push(head.clone());

                        let mut lines = head.split("\r\n");
                        let req_line = lines.next().unwrap_or("");
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let path = parts.next().unwrap_or("");
                        let mut wants_close = false;
                        let mut is_ws = false;
                        let mut content_len: usize = 0;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                let kl = k.trim().to_ascii_lowercase();
                                let vl = v.trim().to_ascii_lowercase();
                                if kl == "connection" && vl.contains("close") {
                                    wants_close = true;
                                } else if kl == "upgrade" && vl == "websocket" {
                                    is_ws = true;
                                } else if kl == "content-length" {
                                    content_len = vl.parse::<usize>().unwrap_or(0);
                                }
                            }
                        }

                        if is_ws {
                            let _ = s
                                .write_all(
                                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                                )
                                .await;
                            let leftover = &buf[hdr_end..];
                            if !leftover.is_empty() {
                                let _ = s.write_all(leftover).await;
                            }
                            let mut echo = [0u8; 256];
                            while let Ok(n) = s.read(&mut echo).await {
                                if n == 0 {
                                    break;
                                }
                                if s.write_all(&echo[..n]).await.is_err() {
                                    break;
                                }
                            }
                            break;
                        }

                        let mut body = buf[hdr_end..].to_vec();
                        while body.len() < content_len {
                            let Ok(n) = s.read(&mut tmp).await else {
                                break;
                            };
                            if n == 0 {
                                break;
                            }
                            body.extend_from_slice(&tmp[..n]);
                        }
                        if body.len() > content_len {
                            carry = body.split_off(content_len);
                        }

                        let conn_hdr = if wants_close { "close" } else { "keep-alive" };
                        let (status, ctype, resp_body): (&str, &str, Vec<u8>) = match (method, path)
                        {
                            ("GET", "/api/status") => (
                                "200 OK",
                                "application/json",
                                br#"{"status":"ready"}"#.to_vec(),
                            ),
                            ("POST", "/api/echo") => ("200 OK", "text/plain", body),
                            ("GET", "/") => (
                                "200 OK",
                                "text/html; charset=utf-8",
                                b"<html><body>selkies</body></html>".to_vec(),
                            ),
                            _ => ("404 Not Found", "text/plain", b"upstream-404".to_vec()),
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: {conn_hdr}\r\n\r\n",
                            resp_body.len()
                        );
                        if s.write_all(resp.as_bytes()).await.is_err()
                            || s.write_all(&resp_body).await.is_err()
                        {
                            break;
                        }
                        if wants_close {
                            break;
                        }
                    }
                });
            }
        });

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = probe.local_addr().unwrap();
        drop(probe);
        let tmp_dir = std::env::temp_dir().join("selkies-ui-proxy-keepalive-test");
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        let cfg = UiProxyConfig {
            listen_addr: proxy_addr.to_string(),
            upstream_addr: up_addr.to_string(),
            serial_enabled: false,
            token: None,
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Bearer,
            files: JailedFiles::new(tmp_dir.clone(), crate::config::FileTransferMode::Both),
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        tokio::spawn(run_ui_proxy(cfg, None, None, None, sd_rx));
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 1. Exact #1168 repro: send GET /api/status with Connection: keep-alive +
        //    Keep-Alive header. Proxy MUST force Connection: close to upstream and
        //    close the client connection after 1 response so a follow-up /sq/meta
        //    cannot bypass ui_proxy into :8081.
        let mut c1 = TcpStream::connect(proxy_addr).await.unwrap();
        c1.write_all(
            b"GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\nKeep-Alive: timeout=30\r\n\r\n",
        )
        .await
        .unwrap();
        let mut resp1 = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), c1.read_to_end(&mut resp1))
            .await
            .expect("proxy must close client TCP socket after single non-upgrade response")
            .unwrap();
        let resp1_str = String::from_utf8_lossy(&resp1);
        assert!(
            resp1_str.starts_with("HTTP/1.1 200 OK\r\n"),
            "unexpected /api/status response: {resp1_str}"
        );
        assert!(
            resp1_str.to_ascii_lowercase().contains("connection: close"),
            "response must carry Connection: close: {resp1_str}"
        );
        assert!(
            !resp1_str.to_ascii_lowercase().contains("keep-alive"),
            "response must not carry keep-alive: {resp1_str}"
        );
        assert!(resp1_str.ends_with(r#"{"status":"ready"}"#));

        // Verify upstream received Connection: close and stripped Connection/Keep-Alive.
        {
            let seen = seen_requests.lock().unwrap();
            assert_eq!(seen.len(), 1);
            let fwd_lower = seen[0].to_ascii_lowercase();
            assert!(
                fwd_lower.contains("connection: close\r\n"),
                "upstream must receive Connection: close: {}",
                seen[0]
            );
            assert!(
                !fwd_lower.contains("keep-alive"),
                "upstream must not receive Keep-Alive / keep-alive: {}",
                seen[0]
            );
        }

        // 2. Pipelined second request (/sq/meta) in the same TCP write after
        //    GET /api/status must NEVER reach upstream :8081.
        let mut c_pipe = TcpStream::connect(proxy_addr).await.unwrap();
        c_pipe
            .write_all(
                b"GET /api/status HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\nGET /sq/meta HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut resp_pipe = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), c_pipe.read_to_end(&mut resp_pipe))
            .await
            .expect("pipelined connection must close after first response")
            .unwrap();
        let resp_pipe_str = String::from_utf8_lossy(&resp_pipe);
        assert!(resp_pipe_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(
            !resp_pipe_str.contains("upstream-404"),
            "pipelined /sq/meta bypassed ui_proxy into upstream: {resp_pipe_str}"
        );
        assert!(
            seen_requests
                .lock()
                .unwrap()
                .iter()
                .all(|h| !h.contains("/sq/meta")),
            "upstream must never receive pipelined /sq/meta"
        );

        // 3. Non-upgrade POST with request body + Connection: keep-alive works and closes.
        let mut c_post = TcpStream::connect(proxy_addr).await.unwrap();
        c_post
            .write_all(
                b"POST /api/echo HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\nContent-Length: 11\r\n\r\nhello-world",
            )
            .await
            .unwrap();
        let mut resp_post = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), c_post.read_to_end(&mut resp_post))
            .await
            .expect("POST passthrough must close after response")
            .unwrap();
        let resp_post_str = String::from_utf8_lossy(&resp_post);
        assert!(resp_post_str.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(
            resp_post_str
                .to_ascii_lowercase()
                .contains("connection: close")
        );
        assert!(resp_post_str.ends_with("hello-world"));

        // 4. WebSocket upgrade (is_upgrade == true) remains completely untouched and
        //    stays open for bidirectional traffic.
        let mut ws = TcpStream::connect(proxy_addr).await.unwrap();
        ws.write_all(
            b"GET /api/websockets HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        let mut ws_buf = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), ws.read(&mut ws_buf))
            .await
            .unwrap()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&ws_buf[..n]).starts_with("HTTP/1.1 101 Switching Protocols"),
            "WebSocket upgrade must pass through untouched"
        );
        for payload in [&b"frame-1"[..], &b"frame-2"[..]] {
            ws.write_all(payload).await.unwrap();
            let mut got = vec![0u8; payload.len()];
            tokio::time::timeout(Duration::from_secs(2), ws.read_exact(&mut got))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(got, payload);
        }
        drop(ws);

        // 5. HEAD on /sq/drawer.js, /sq/drawer.css, and /sq/meta returns 200 OK with
        //    matching Content-Type and Content-Length and empty body.
        for (path, expected_ctype) in [
            ("/sq/drawer.js", "application/javascript; charset=utf-8"),
            ("/sq/drawer.css", "text/css; charset=utf-8"),
            ("/sq/meta", "application/json"),
        ] {
            let get_resp = raw_http(
                proxy_addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            let (get_head, get_body) = get_resp.split_once("\r\n\r\n").unwrap();
            assert!(
                get_head.starts_with("HTTP/1.1 200 OK\r\n"),
                "GET {path} failed: {get_head}"
            );
            assert!(!get_body.is_empty(), "GET {path} unexpectedly empty");

            let head_resp = raw_http(
                proxy_addr,
                &format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            let (head_hdrs, head_body) = head_resp.split_once("\r\n\r\n").unwrap();
            assert!(
                head_hdrs.starts_with("HTTP/1.1 200 OK\r\n"),
                "HEAD {path} must return 200 OK, got: {head_hdrs}"
            );
            assert!(
                head_hdrs.contains(&format!("Content-Type: {expected_ctype}")),
                "HEAD {path} missing Content-Type: {head_hdrs}"
            );
            assert!(
                head_hdrs.contains(&format!("Content-Length: {}", get_body.len())),
                "HEAD {path} Content-Length mismatch: {head_hdrs}"
            );
            assert!(
                head_body.is_empty(),
                "HEAD {path} must not return a body (got {} bytes)",
                head_body.len()
            );
        }

        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn vm_powerdown_and_reset_auth_csrf_503_and_mock_qmp() {
        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixListener;
        use tokio::sync::Mutex as TokioMutex;

        let tmp_dir =
            std::env::temp_dir().join(format!("selkies-ui-proxy-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();

        // 1. Spawn a mock QMP Unix socket server recording received commands.
        let qmp_path = tmp_dir.join("qmp.sock");
        let qmp_listener = UnixListener::bind(&qmp_path).unwrap();
        let qmp_cmds: Arc<TokioMutex<Vec<String>>> = Arc::new(TokioMutex::new(Vec::new()));
        let qmp_cmds_bg = Arc::clone(&qmp_cmds);
        let qmp_task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = qmp_listener.accept().await else {
                    break;
                };
                let cmds = Arc::clone(&qmp_cmds_bg);
                tokio::spawn(async move {
                    let (rd, mut wr) = stream.into_split();
                    let _ = wr
                        .write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"micro\":4,\"minor\":1,\"major\":11}},\"capabilities\":[]}}\r\n")
                        .await;
                    let mut reader = tokio::io::BufReader::new(rd);
                    let mut line = String::new();
                    while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                        let reply = if let Ok(v) = serde_json::from_str::<Value>(&line) {
                            if let Some(exec) = v.get("execute").and_then(|e| e.as_str()) {
                                cmds.lock().await.push(exec.to_string());
                            }
                            if let Some(id) = v.get("id") {
                                format!("{{\"id\":{id},\"return\":{{}}}}\r\n")
                            } else {
                                "{\"return\":{}}\r\n".to_string()
                            }
                        } else {
                            "{\"return\":{}}\r\n".to_string()
                        };
                        let _ = wr.write_all(reply.as_bytes()).await;
                        line.clear();
                    }
                });
            }
        });

        let (sd_tx, sd_rx) = watch::channel(false);

        // 2. Proxy A: Basic auth + viewonly + QMP socket configured.
        let p_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = p_a.local_addr().unwrap();
        drop(p_a);
        let cfg_a = UiProxyConfig {
            listen_addr: addr_a.to_string(),
            upstream_addr: "127.0.0.1:1".to_string(),
            serial_enabled: false,
            token: Some("power-tok".to_string()),
            basic_auth: Some(("admin".to_string(), "rw-pass".to_string())),
            viewonly_password: Some("ro-pass".to_string()),
            auth_mode: UiToolsAuthMode::Basic,
            files: JailedFiles::new(tmp_dir.clone(), crate::config::FileTransferMode::None),
            qmp_socket: Some(qmp_path.clone()),
            backend: Backend::DBus,
            guest_os: None,
        };
        tokio::spawn(run_ui_proxy(cfg_a, None, None, None, sd_rx.clone()));

        // 3. Proxy B: No QMP socket (503 check + power_controls_available=false).
        let p_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = p_b.local_addr().unwrap();
        drop(p_b);
        let cfg_b = UiProxyConfig {
            listen_addr: addr_b.to_string(),
            upstream_addr: "127.0.0.1:1".to_string(),
            serial_enabled: false,
            token: Some("power-tok".to_string()),
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Bearer,
            files: JailedFiles::new(tmp_dir.clone(), crate::config::FileTransferMode::None),
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        tokio::spawn(run_ui_proxy(cfg_b, None, None, None, sd_rx));
        tokio::time::sleep(Duration::from_millis(50)).await;

        let rw_hdr = format!("Basic {}", base64_encode(b"admin:rw-pass"));
        let ro_hdr = format!("Basic {}", base64_encode(b"admin:ro-pass"));

        // GET /sq/meta reports power_controls_available accurately.
        let meta_a = raw_http(
            addr_a,
            &format!("GET /sq/meta HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\n\r\n"),
        )
        .await;
        assert!(
            meta_a.contains("\"power_controls_available\":true"),
            "meta_a: {meta_a}"
        );
        let meta_b = raw_http(addr_b, "GET /sq/meta HTTP/1.1\r\nHost: localhost\r\n\r\n").await;
        assert!(
            meta_b.contains("\"power_controls_available\":false"),
            "meta_b: {meta_b}"
        );

        // 401 unauthenticated on both endpoints.
        for ep in ["/sq/vm/powerdown", "/sq/vm/reset"] {
            let r = raw_http(
                addr_a,
                &format!("POST {ep} HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\n\r\n"),
            )
            .await;
            assert!(r.starts_with("HTTP/1.1 401 "), "{ep} unauth: {r}");

            // 403 read-only viewonly Basic auth.
            let r_ro = raw_http(
                addr_a,
                &format!(
                    "POST {ep} HTTP/1.1\r\nHost: localhost\r\nAuthorization: {ro_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
                ),
            )
            .await;
            assert!(r_ro.starts_with("HTTP/1.1 403 "), "{ep} viewonly: {r_ro}");

            // 403 cross-origin Origin header.
            let r_origin = raw_http(
                addr_a,
                &format!(
                    "POST {ep} HTTP/1.1\r\nHost: localhost:8080\r\nOrigin: https://evil.example\r\nAuthorization: {rw_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
                ),
            )
            .await;
            assert!(
                r_origin.starts_with("HTTP/1.1 403 "),
                "{ep} bad origin: {r_origin}"
            );

            // 403 missing X-Selkies-CSRF: 1 (and no Authorization header) on Proxy B.
            let r_csrf = raw_http(
                addr_b,
                &format!("POST {ep} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            )
            .await;
            assert!(
                r_csrf.starts_with("HTTP/1.1 403 "),
                "{ep} missing csrf: {r_csrf}"
            );

            // 503 when QMP socket is absent (authorized on Proxy B).
            let r_503 = raw_http(
                addr_b,
                &format!(
                    "POST {ep} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer power-tok\r\nX-Selkies-CSRF: 1\r\n\r\n"
                ),
            )
            .await;
            assert!(r_503.starts_with("HTTP/1.1 503 "), "{ep} no qmp: {r_503}");
        }

        // 200 OK invoking mock QMP system_powerdown and system_reset.
        let r_pd = raw_http(
            addr_a,
            &format!(
                "POST /sq/vm/powerdown HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
            ),
        )
        .await;
        assert!(r_pd.starts_with("HTTP/1.1 200 "), "powerdown: {r_pd}");
        assert!(
            r_pd.contains("\"action\":\"powerdown\""),
            "powerdown: {r_pd}"
        );

        let r_rst = raw_http(
            addr_a,
            &format!(
                "POST /sq/vm/reset HTTP/1.1\r\nHost: localhost\r\nAuthorization: {rw_hdr}\r\nX-Selkies-CSRF: 1\r\n\r\n"
            ),
        )
        .await;
        assert!(r_rst.starts_with("HTTP/1.1 200 "), "reset: {r_rst}");
        assert!(r_rst.contains("\"action\":\"reset\""), "reset: {r_rst}");

        let recorded = qmp_cmds.lock().await.clone();
        assert!(
            recorded.iter().any(|c| c == "system_powerdown"),
            "expected system_powerdown in QMP log, got: {recorded:?}"
        );
        assert!(
            recorded.iter().any(|c| c == "system_reset"),
            "expected system_reset in QMP log, got: {recorded:?}"
        );

        qmp_task.abort();
        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn vm_powerdown_and_reset_reuse_live_shared_qmp_on_single_client_socket() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::UnixListener;

        let tmp_dir = std::env::temp_dir().join(format!(
            "sq-ui-single-qmp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let qmp_path = tmp_dir.join("qmp.sock");
        let qmp_listener = UnixListener::bind(&qmp_path).unwrap();
        let qmp_cmds: Arc<tokio::sync::Mutex<Vec<String>>> =
            Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let qmp_cmds_srv = Arc::clone(&qmp_cmds);
        // Strictly single-client mock QMP server: accepts ONLY ONE connection
        // (matching QEMU `-qmp unix:...,server=on,wait=off`). A second connect()
        // would stall forever in the listen backlog.
        let qmp_task = tokio::spawn(async move {
            let (mut sock, _) = qmp_listener.accept().await.unwrap();
            let _ = sock
                .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await;
            let mut reader = BufReader::new(sock);
            let mut line = String::new();
            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let Ok(val) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let id = val.get("id").cloned().unwrap_or(Value::Null);
                let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                if exec != "qmp_capabilities" {
                    qmp_cmds_srv.lock().await.push(exec.to_string());
                }
                let mut out = serde_json::to_vec(&json!({"return": {}, "id": id})).unwrap();
                out.push(b'\n');
                if reader.get_mut().write_all(&out).await.is_err() {
                    break;
                }
            }
        });

        // Simulate dbus/display.rs holding the single QMP connection open continuously.
        let live_qmp = Arc::new(QmpClient::connect(&qmp_path).await.unwrap());
        let shared_qmp = SharedQmp::new();
        shared_qmp.set(Some(Arc::clone(&live_qmp))).await;

        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let (sd_tx, sd_rx) = watch::channel(false);
        let cfg = UiProxyConfig {
            listen_addr: addr.to_string(),
            upstream_addr: "127.0.0.1:1".into(),
            serial_enabled: false,
            token: Some("tok-single-qmp".into()),
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Bearer,
            files: JailedFiles::new(tmp_dir.clone(), crate::config::FileTransferMode::Both),
            qmp_socket: Some(qmp_path.clone()),
            backend: Backend::DBus,
            guest_os: None,
        };
        let transfers = Arc::new(TransferManager::new(
            cfg.files.clone(),
            TransferConfig::default(),
        ));
        tokio::spawn(run_ui_proxy_with_qmp(
            cfg,
            None,
            transfers,
            None,
            None,
            None,
            Some(Arc::clone(&shared_qmp)),
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        let r_pd = raw_http(
            addr,
            "POST /sq/vm/powerdown HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-single-qmp\r\nX-Selkies-CSRF: 1\r\n\r\n",
        )
        .await;
        assert!(r_pd.starts_with("HTTP/1.1 200 "), "powerdown: {r_pd}");

        let r_rst = raw_http(
            addr,
            "POST /sq/vm/reset HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-single-qmp\r\nX-Selkies-CSRF: 1\r\n\r\n",
        )
        .await;
        assert!(r_rst.starts_with("HTTP/1.1 200 "), "reset: {r_rst}");

        let recorded = qmp_cmds.lock().await.clone();
        assert_eq!(
            recorded,
            vec!["system_powerdown".to_string(), "system_reset".to_string()]
        );

        drop(live_qmp);
        qmp_task.abort();
        let _ = sd_tx.send(true);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn detect_guest_os_covers_override_rdp_qmp_fingerprints_and_caching() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncBufReadExt, BufReader};
        use tokio::net::UnixStream;

        #[derive(Clone, Copy)]
        enum MockOs {
            MacOsAppleSmc,
            WindowsHvRelaxed,
            WindowsBlockVars,
            LinuxKernelProp,
            LinuxDebianBlock,
            Unknown,
        }

        async fn spawn_os_qmp(mode: MockOs) -> (Arc<QmpClient>, Arc<AtomicUsize>) {
            let (client_sock, mut server_sock) = UnixStream::pair().unwrap();
            let qmp_calls = Arc::new(AtomicUsize::new(0));
            let calls_bg = Arc::clone(&qmp_calls);
            tokio::spawn(async move {
                let _ = server_sock
                    .write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                    .await;
                let mut reader = BufReader::new(server_sock);
                let mut line = String::new();
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                    let exec = val.get("execute").and_then(Value::as_str).unwrap_or("");
                    if exec != "qmp_capabilities" {
                        calls_bg.fetch_add(1, Ordering::Relaxed);
                    }
                    let reply = match exec {
                        "qmp_capabilities" => json!({"return": {}, "id": id}),
                        "qom-list" => {
                            let path = val["arguments"]["path"].as_str().unwrap_or("");
                            if matches!(mode, MockOs::MacOsAppleSmc)
                                && path == "/machine/peripheral-anon"
                            {
                                json!({"return": [{"name": "device[0]", "type": "child<isa-applesmc>"}], "id": id})
                            } else {
                                json!({"return": [], "id": id})
                            }
                        }
                        "query-cpus-fast" => json!({
                            "return": [{"cpu-index": 0, "qom-path": "/machine/unattached/device[0]"}],
                            "id": id
                        }),
                        "qom-get" => {
                            let path = val["arguments"]["path"].as_str().unwrap_or("");
                            let prop = val["arguments"]["property"].as_str().unwrap_or("");
                            if matches!(mode, MockOs::WindowsHvRelaxed) && prop == "hv-relaxed" {
                                json!({"return": true, "id": id})
                            } else if matches!(mode, MockOs::LinuxKernelProp)
                                && path == "/machine"
                                && prop == "kernel"
                            {
                                json!({"return": "/boot/vmlinuz-6.12", "id": id})
                            } else {
                                json!({"error": {"class": "PropertyNotFound", "desc": "not found"}, "id": id})
                            }
                        }
                        "query-block" => {
                            let blocks = match mode {
                                MockOs::WindowsBlockVars => json!([{
                                    "device": "pflash1",
                                    "inserted": {"file": "/srv/vm/windows.vars", "node-name": "pf1"}
                                }]),
                                MockOs::LinuxDebianBlock => json!([{
                                    "device": "virtio0",
                                    "inserted": {"file": "/srv/vm/debian-12.qcow2", "node-name": "os0"}
                                }]),
                                _ => json!([{
                                    "device": "virtio0",
                                    "inserted": {"file": "/srv/vm/data.img", "node-name": "drive0"}
                                }]),
                            };
                            json!({"return": blocks, "id": id})
                        }
                        _ => json!({"return": {}, "id": id}),
                    };
                    let mut out = serde_json::to_vec(&reply).unwrap();
                    out.push(b'\n');
                    if reader.get_mut().write_all(&out).await.is_err() {
                        break;
                    }
                }
            });
            (
                Arc::new(QmpClient::from_stream(client_sock).await.unwrap()),
                qmp_calls,
            )
        }

        fn make_state(
            backend: Backend,
            guest_os: Option<&str>,
            shared_qmp: Option<Arc<SharedQmp>>,
        ) -> UiProxyState {
            let files =
                JailedFiles::new(std::env::temp_dir(), crate::config::FileTransferMode::None);
            UiProxyState {
                config: UiProxyConfig {
                    listen_addr: "127.0.0.1:0".into(),
                    upstream_addr: "127.0.0.1:1".into(),
                    serial_enabled: false,
                    token: None,
                    basic_auth: None,
                    viewonly_password: None,
                    auth_mode: UiToolsAuthMode::Bearer,
                    files: files.clone(),
                    qmp_socket: None,
                    backend,
                    guest_os: guest_os.map(str::to_string),
                },
                serial: None,
                transfers: Arc::new(TransferManager::new(files, TransferConfig::default())),
                checkpoints: None,
                hub: None,
                input_tx: None,
                qmp_socket: None,
                shared_qmp,
                detected_os_cache: RwLock::new(None),
                paste_type_busy: std::sync::atomic::AtomicBool::new(false),
                mobile_subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            }
        }

        // 1. Explicit GUEST_OS override wins over everything.
        assert_eq!(
            detect_guest_os(&make_state(Backend::Rdp, Some("linux"), None)).await,
            "linux"
        );
        // 2. BACKEND=rdp defaults to "windows".
        assert_eq!(
            detect_guest_os(&make_state(Backend::Rdp, None, None)).await,
            "windows"
        );
        // 3. QMP fingerprints.
        for (mode, expected) in [
            (MockOs::MacOsAppleSmc, "macos"),
            (MockOs::WindowsHvRelaxed, "windows"),
            (MockOs::WindowsBlockVars, "windows"),
            (MockOs::LinuxKernelProp, "linux"),
            (MockOs::LinuxDebianBlock, "linux"),
            (MockOs::Unknown, "unknown"),
        ] {
            let (qmp, calls) = spawn_os_qmp(mode).await;
            let shared = SharedQmp::new();
            shared.set(Some(qmp)).await;
            let state = make_state(Backend::DBus, None, Some(shared));
            assert_eq!(detect_guest_os(&state).await, expected);

            // Non-"unknown" results are cached so a second call issues ZERO QMP commands.
            let before_second = calls.load(Ordering::Relaxed);
            assert_eq!(detect_guest_os(&state).await, expected);
            let after_second = calls.load(Ordering::Relaxed);
            if expected != "unknown" {
                assert_eq!(
                    before_second, after_second,
                    "expected cached {expected} without extra QMP calls"
                );
            }
        }
    }

    #[tokio::test]
    async fn vm_paste_type_enforces_auth_csrf_ascii_length_and_emits_evdev_keys() {
        let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let (sd_tx, sd_rx) = watch::channel(false);
        let (input_tx, mut input_rx) = mpsc::channel(64);
        let cfg = UiProxyConfig {
            listen_addr: addr.to_string(),
            upstream_addr: "127.0.0.1:1".into(),
            serial_enabled: false,
            token: Some("tok-paste".into()),
            basic_auth: None,
            viewonly_password: None,
            auth_mode: UiToolsAuthMode::Bearer,
            files: JailedFiles::new(std::env::temp_dir(), crate::config::FileTransferMode::None),
            qmp_socket: None,
            backend: Backend::DBus,
            guest_os: None,
        };
        let transfers = Arc::new(TransferManager::new(
            cfg.files.clone(),
            TransferConfig::default(),
        ));
        tokio::spawn(run_ui_proxy_with_qmp(
            cfg,
            None,
            transfers,
            None,
            None,
            Some(input_tx),
            None,
            sd_rx,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 401 unauthenticated
        let body_ok = r#"{"text":"Hi!"}"#;
        let r401 = raw_http(
            addr,
            &format!(
                "POST /sq/vm/paste-type HTTP/1.1\r\nHost: localhost\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n{}",
                body_ok.len(),
                body_ok
            ),
        )
        .await;
        assert!(r401.starts_with("HTTP/1.1 401 "), "r401: {r401}");

        // 403 missing CSRF
        let r403 = raw_http(
            addr,
            &format!(
                "POST /sq/vm/paste-type HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-paste\r\nContent-Length: {}\r\n\r\n{}",
                body_ok.len(),
                body_ok
            ),
        )
        .await;
        assert!(r403.starts_with("HTTP/1.1 403 "), "r403: {r403}");

        // 400 non-ASCII rejected (never silently dropped)
        let body_utf8 = "{\"text\":\"caf\u{00e9}\"}";
        let r400_utf8 = raw_http(
            addr,
            &format!(
                "POST /sq/vm/paste-type HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-paste\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n{}",
                body_utf8.len(),
                body_utf8
            ),
        )
        .await;
        assert!(
            r400_utf8.starts_with("HTTP/1.1 400 "),
            "r400_utf8: {r400_utf8}"
        );

        // 400 > 1024 bytes rejected
        let body_big = format!("{{\"text\":\"{}\"}}", "a".repeat(1025));
        let r400_big = raw_http(
            addr,
            &format!(
                "POST /sq/vm/paste-type HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-paste\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n{}",
                body_big.len(),
                body_big
            ),
        )
        .await;
        assert!(
            r400_big.starts_with("HTTP/1.1 400 "),
            "r400_big: {r400_big}"
        );

        // 200 valid ASCII emits exact Shift + Key events
        let r200 = raw_http(
            addr,
            &format!(
                "POST /sq/vm/paste-type HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer tok-paste\r\nX-Selkies-CSRF: 1\r\nContent-Length: {}\r\n\r\n{}",
                body_ok.len(),
                body_ok
            ),
        )
        .await;
        assert!(r200.starts_with("HTTP/1.1 200 "), "r200: {r200}");
        assert!(r200.contains("\"typed\":3"), "r200: {r200}");
        let mut events = Vec::new();
        while let Ok(ev) = input_rx.try_recv() {
            events.push(ev);
        }
        // 'H' (shift+35: 4 events) + 'i' (23: 2 events) + '!' (shift+2: 4 events) = 10 events
        assert_eq!(events.len(), 10);

        let _ = sd_tx.send(true);
    }
}
