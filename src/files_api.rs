//! Canonicalized jailed file-transfer API (`/sq/files/*` and `/api/v1/files/*`)
//! with 100 GB+ zero-OOM `64 KiB` streaming I/O, resumable chunked uploads,
//! RFC 9110 `Range` downloads, opaque capability download tickets, and disk
//! headroom admission (`507 Insufficient Storage`).
//!
//! Security invariants:
//! - Rejects NUL bytes, absolute paths, `..` components, backslashes, `.sqpart`
//!   staging directory access, and any symlink escaping `FILE_TRANSFER_DIR`.
//! - Enforces `FileTransferMode` (`none` / `upload` / `download` / `both`).
//! - NEVER logs download tickets, auth tokens, or file contents.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rustix::fs::{Mode, OFlags, open as rustix_open};
use serde::{Deserialize, Serialize};
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tracing::warn;

use crate::config::{Config, FileTransferMode};

/// Legacy constant retained for backwards compatibility; streaming uploads now
/// honor `FILE_TRANSFER_MAX_BYTES` (`0` = unlimited).
pub const MAX_FILES_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;
/// Reserved internal staging directory name inside `FILE_TRANSFER_DIR`.
pub const STAGING_DIR_NAME: &str = ".sqpart";
/// Fixed streaming copy buffer size (64 KiB -> < 1 MiB RSS even at 100 GB+).
pub const STREAM_BUF_BYTES: usize = 64 * 1024;
/// Default download capability ticket sliding TTL (60 s).
pub const DOWNLOAD_TICKET_TTL_SECS: u64 = 60;
/// Hard absolute maximum lifetime for any download capability ticket (600 s).
pub const DOWNLOAD_TICKET_MAX_TTL_SECS: u64 = 600;
/// Maximum in-memory opaque download tickets retained concurrently.
const MAX_DOWNLOAD_TICKETS: usize = 256;
/// Maximum concurrent resumable staging sessions in `.sqpart/`.
pub const MAX_STAGING_SESSIONS: usize = 64;
/// Maximum age of an idle staging session before the janitor reaps it (24 h).
pub const STAGING_SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Minimum interval between periodic janitor sweeps.
const JANITOR_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Per-read idle timeout for streaming uploads so stalled clients release permits.
pub const UPLOAD_IO_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum entries returned by `JailedFiles::list`.
pub const MAX_LIST_ENTRIES: usize = 10_000;

/// Streaming SHA-256 hasher (FIPS 180-4, zero external crates) for upload
/// integrity verification.
pub struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.saturating_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finish_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut hex = String::with_capacity(64);
        for word in self.state {
            let _ = write!(&mut hex, "{word:08x}");
        }
        hex
    }

    fn compress(&mut self, block: &[u8; 64]) {
        const K: [u32; 64] = [
            0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
            0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
            0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
            0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
            0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
            0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
            0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
            0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
            0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
            0xc67178f2,
        ];
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256Hasher::new();
    h.update(data);
    h.finish_hex()
}

/// Returns available free bytes on the filesystem containing `path` (or its
/// nearest existing ancestor), using `rustix::fs::statvfs`.
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let mut cur = path;
    while !cur.exists() {
        cur = cur.parent()?;
    }
    let st = rustix::fs::statvfs(cur).ok()?;
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilesError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    RequestTimeout(String),
    Conflict {
        message: String,
        expected_offset: Option<u64>,
    },
    PayloadTooLarge(String),
    RangeNotSatisfiable {
        total_size: u64,
    },
    InsufficientStorage(String),
    Internal(String),
}

impl FilesError {
    pub fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Unauthorized(_) => 401,
            Self::Forbidden(_) => 403,
            Self::NotFound(_) => 404,
            Self::RequestTimeout(_) => 408,
            Self::Conflict { .. } => 409,
            Self::PayloadTooLarge(_) => 413,
            Self::RangeNotSatisfiable { .. } => 416,
            Self::InsufficientStorage(_) => 507,
            Self::Internal(_) => 500,
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::BadRequest(m)
            | Self::Unauthorized(m)
            | Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::RequestTimeout(m)
            | Self::Conflict { message: m, .. }
            | Self::PayloadTooLarge(m)
            | Self::InsufficientStorage(m)
            | Self::Internal(m) => m.clone(),
            Self::RangeNotSatisfiable { total_size } => {
                format!("requested range not satisfiable (total size {total_size})")
            }
        }
    }

    pub fn expected_offset(&self) -> Option<u64> {
        match self {
            Self::Conflict {
                expected_offset, ..
            } => *expected_offset,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileListResponse {
    pub path: String,
    pub mode: String,
    pub entries: Vec<FileEntry>,
}

/// Canonical mode string matching the `/sq/meta` & `/sq/files/list` contract
/// (`"none" | "upload" | "download" | "both"`).
pub fn files_mode_name(mode: FileTransferMode) -> &'static str {
    match mode {
        FileTransferMode::None => "none",
        FileTransferMode::Upload => "upload",
        FileTransferMode::Download => "download",
        FileTransferMode::Both => "both",
    }
}

/// Jailed filesystem handle rooted at `FILE_TRANSFER_DIR`.
#[derive(Debug, Clone)]
pub struct JailedFiles {
    root: PathBuf,
    mode: FileTransferMode,
}

impl JailedFiles {
    pub fn new(root: PathBuf, mode: FileTransferMode) -> Self {
        Self { root, mode }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn mode(&self) -> FileTransferMode {
        self.mode
    }

    pub fn mode_name(&self) -> &'static str {
        files_mode_name(self.mode)
    }

    pub fn is_enabled(&self) -> bool {
        self.mode.is_enabled()
    }

    pub fn canonical_root(&self) -> Result<PathBuf, FilesError> {
        if !self.mode.is_enabled() {
            return Err(FilesError::Forbidden(
                "file transfers are disabled (ENABLE_FILE_TRANSFERS=none)".to_string(),
            ));
        }
        if !self.root.exists() {
            fs::create_dir_all(&self.root)
                .map_err(|e| FilesError::Internal(format!("create transfer root: {e}")))?;
        }
        fs::canonicalize(&self.root)
            .map_err(|e| FilesError::Internal(format!("canonicalize transfer root: {e}")))
    }

    /// Validates a user-supplied relative path string and returns normalized
    /// clean relative components. Rejects `.sqpart` staging directory access.
    fn parse_rel_components(raw: &str) -> Result<Vec<String>, FilesError> {
        if raw.contains('\0') {
            return Err(FilesError::BadRequest("path contains NUL byte".to_string()));
        }
        if raw.contains('\\') {
            return Err(FilesError::BadRequest(
                "path must use '/' separators".to_string(),
            ));
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "." {
            return Ok(Vec::new());
        }
        if trimmed.starts_with('/') {
            return Err(FilesError::BadRequest(
                "path must be relative to transfer root".to_string(),
            ));
        }
        let mut parts = Vec::new();
        for comp in Path::new(trimmed).components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg
                        .to_str()
                        .ok_or_else(|| FilesError::BadRequest("path must be UTF-8".to_string()))?;
                    if s.is_empty() || s == "." || s == ".." {
                        return Err(FilesError::BadRequest("invalid path segment".to_string()));
                    }
                    if s == STAGING_DIR_NAME {
                        return Err(FilesError::Forbidden(
                            "staging directory is reserved".to_string(),
                        ));
                    }
                    parts.push(s.to_string());
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(FilesError::BadRequest(
                        "path traversal or absolute prefix rejected".to_string(),
                    ));
                }
            }
        }
        Ok(parts)
    }

    /// Validates a single filename component (no `/`, `\`, `..`, `.`, `.sqpart`, or NUL).
    pub fn validate_filename(raw: &str) -> Result<String, FilesError> {
        let name = raw.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name == STAGING_DIR_NAME
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
            || name.len() > 255
        {
            return Err(FilesError::BadRequest("invalid filename".to_string()));
        }
        Ok(name.to_string())
    }

    fn resolve_existing(&self, rel: &str) -> Result<(PathBuf, PathBuf, String), FilesError> {
        let root = self.canonical_root()?;
        let parts = Self::parse_rel_components(rel)?;
        let mut candidate = root.clone();
        for seg in &parts {
            candidate.push(seg);
            let sym_meta =
                fs::symlink_metadata(&candidate).map_err(|e| map_io_err(e, "path not found"))?;
            if sym_meta.file_type().is_symlink() {
                return Err(FilesError::Forbidden(
                    "symlinks are not permitted in transfer jail".to_string(),
                ));
            }
        }
        let canon = fs::canonicalize(&candidate).map_err(|e| map_io_err(e, "path not found"))?;
        if !canon.starts_with(&root) {
            return Err(FilesError::Forbidden(
                "path escapes transfer root".to_string(),
            ));
        }
        Ok((root, canon, parts.join("/")))
    }

    fn resolve_for_create(&self, rel: &str) -> Result<(PathBuf, PathBuf, String), FilesError> {
        let root = self.canonical_root()?;
        let parts = Self::parse_rel_components(rel)?;
        let mut cur = root.clone();
        for seg in &parts {
            cur.push(seg);
            if let Ok(meta) = fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    return Err(FilesError::Forbidden(
                        "symlinks are not permitted in transfer jail".to_string(),
                    ));
                }
                let canon = fs::canonicalize(&cur)
                    .map_err(|e| FilesError::Internal(format!("canonicalize ancestor: {e}")))?;
                if !canon.starts_with(&root) {
                    return Err(FilesError::Forbidden(
                        "path escapes transfer root".to_string(),
                    ));
                }
            }
        }
        Ok((root, cur, parts.join("/")))
    }

    pub fn list(&self, rel_dir: &str) -> Result<FileListResponse, FilesError> {
        let (root, dir_path, norm) = self.resolve_existing(rel_dir)?;
        let meta = fs::metadata(&dir_path).map_err(|e| map_io_err(e, "directory not found"))?;
        if !meta.is_dir() {
            return Err(FilesError::BadRequest(
                "path is not a directory".to_string(),
            ));
        }
        let mut entries = Vec::new();
        let rd = fs::read_dir(&dir_path)
            .map_err(|e| FilesError::Internal(format!("read directory: {e}")))?;
        for item in rd {
            let Ok(entry) = item else { continue };
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            // Always hide reserved staging directory.
            if name == STAGING_DIR_NAME {
                continue;
            }
            if entry.file_type().map(|ft| ft.is_symlink()).unwrap_or(true) {
                continue;
            }
            let Ok(sym_meta) = entry.metadata() else {
                continue;
            };
            if let Ok(canon) = fs::canonicalize(entry.path())
                && !canon.starts_with(&root)
            {
                continue;
            }
            let modified_ms = sym_meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            entries.push(FileEntry {
                name,
                is_dir: sym_meta.is_dir(),
                size: if sym_meta.is_dir() { 0 } else { sym_meta.len() },
                modified_ms,
            });
            if entries.len() >= MAX_LIST_ENTRIES {
                break;
            }
        }
        entries.sort_by(|a, b| {
            b.is_dir.cmp(&a.is_dir).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            })
        });
        Ok(FileListResponse {
            path: norm,
            mode: self.mode_name().to_string(),
            entries,
        })
    }

    pub fn resolve_upload_target(
        &self,
        rel_dir: &str,
        filename: &str,
    ) -> Result<(PathBuf, String), FilesError> {
        if !self.mode.allows_upload() {
            return Err(FilesError::Forbidden(
                "file upload is disabled by ENABLE_FILE_TRANSFERS".to_string(),
            ));
        }
        let clean_name = Self::validate_filename(filename)?;
        let (_root, dir_path, norm_dir) = self.resolve_for_create(rel_dir)?;
        if !dir_path.exists() {
            fs::create_dir_all(&dir_path)
                .map_err(|e| FilesError::Internal(format!("create upload dir: {e}")))?;
        }
        let target_rel = if norm_dir.is_empty() {
            clean_name
        } else {
            format!("{norm_dir}/{clean_name}")
        };
        let (_root2, target_path, norm_target) = self.resolve_for_create(&target_rel)?;
        if target_path.is_dir() {
            return Err(FilesError::BadRequest(
                "upload target is an existing directory".to_string(),
            ));
        }
        Ok((target_path, norm_target))
    }

    pub fn resolve_download_target(
        &self,
        rel_file: &str,
    ) -> Result<(PathBuf, String, u64), FilesError> {
        if !matches!(
            self.mode,
            FileTransferMode::Download | FileTransferMode::Both
        ) {
            return Err(FilesError::Forbidden(
                "file download is disabled by ENABLE_FILE_TRANSFERS".to_string(),
            ));
        }
        let (_root, file_path, _norm) = self.resolve_existing(rel_file)?;
        let meta = fs::metadata(&file_path).map_err(|e| map_io_err(e, "file not found"))?;
        if !meta.is_file() {
            return Err(FilesError::BadRequest(
                "download target must be a regular file".to_string(),
            ));
        }
        let filename = file_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download.bin")
            .to_string();
        Ok((file_path, filename, meta.len()))
    }

    pub fn mkdir(&self, rel_path: &str) -> Result<String, FilesError> {
        if !self.mode.allows_upload() {
            return Err(FilesError::Forbidden(
                "mkdir requires upload permission in ENABLE_FILE_TRANSFERS".to_string(),
            ));
        }
        let (_root, target, norm) = self.resolve_for_create(rel_path)?;
        if norm.is_empty() {
            return Err(FilesError::BadRequest(
                "mkdir path must be non-empty".to_string(),
            ));
        }
        fs::create_dir_all(&target)
            .map_err(|e| FilesError::Internal(format!("create directory: {e}")))?;
        Ok(norm)
    }

    pub fn delete(&self, rel_path: &str) -> Result<(), FilesError> {
        if !self.mode.allows_upload() {
            return Err(FilesError::Forbidden(
                "delete requires upload permission in ENABLE_FILE_TRANSFERS".to_string(),
            ));
        }
        let (root, target, norm) = self.resolve_existing(rel_path)?;
        if norm.is_empty() || target == root {
            return Err(FilesError::Forbidden(
                "cannot delete transfer root directory".to_string(),
            ));
        }
        let meta = fs::symlink_metadata(&target).map_err(|e| map_io_err(e, "path not found"))?;
        if meta.is_dir() {
            fs::remove_dir_all(&target)
                .map_err(|e| FilesError::Internal(format!("remove directory: {e}")))?;
        } else {
            fs::remove_file(&target)
                .map_err(|e| FilesError::Internal(format!("remove file: {e}")))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// 100 GB+ Zero-OOM Streaming TransferManager
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct TransferConfig {
    pub max_bytes: u64,
    pub chunk_bytes: usize,
    pub max_concurrent: usize,
    pub min_free_bytes: u64,
}

impl Default for TransferConfig {
    fn default() -> Self {
        Self {
            max_bytes: 0,
            chunk_bytes: 16 * 1024 * 1024,
            max_concurrent: 4,
            min_free_bytes: 1024 * 1024 * 1024,
        }
    }
}

impl TransferConfig {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            max_bytes: cfg.file_transfer_max_bytes,
            chunk_bytes: cfg.file_transfer_chunk_bytes,
            max_concurrent: cfg.file_transfer_max_concurrent,
            min_free_bytes: cfg.file_transfer_min_free_bytes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UploadManifest {
    upload_id: String,
    rel_dir: String,
    filename: String,
    target_rel: String,
    size: u64,
    offset: u64,
    overwrite: bool,
    created_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct UploadSessionView {
    pub upload_id: String,
    pub path: String,
    pub size: u64,
    pub offset: u64,
    pub chunk_size: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct UploadCommitResponse {
    pub ok: bool,
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct DownloadTarget {
    pub file_path: PathBuf,
    pub filename: String,
    pub size: u64,
    pub etag: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadTicketView {
    pub ticket: String,
    pub url: String,
    pub expires_in: u64,
}

struct TicketEntry {
    rel_path: String,
    expires_at: Instant,
    hard_expires_at: Instant,
}

#[derive(Default)]
struct ReservationLedger {
    direct_reserved: u64,
    session_reserved: HashMap<String, u64>,
}

impl ReservationLedger {
    fn total(&self) -> u64 {
        let sessions: u64 = self
            .session_reserved
            .values()
            .copied()
            .fold(0u64, u64::saturating_add);
        self.direct_reserved.saturating_add(sessions)
    }
}

struct DirectReservationGuard {
    ledger: Arc<Mutex<ReservationLedger>>,
    bytes: u64,
}

impl Drop for DirectReservationGuard {
    fn drop(&mut self) {
        let mut guard = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        guard.direct_reserved = guard.direct_reserved.saturating_sub(self.bytes);
    }
}

/// Opens a regular file strictly with `O_NOFOLLOW | O_CLOEXEC` and verifies via
/// `fstat` that the opened descriptor is a regular file (eliminating symlink
/// TOCTOU races between path validation and `open`).
pub fn open_regular_nofollow(path: &Path) -> Result<std::fs::File, FilesError> {
    let owned_fd = rustix_open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| {
        if errno == rustix::io::Errno::LOOP {
            FilesError::Forbidden("symlinks are not permitted in transfer jail".to_string())
        } else {
            map_io_err(std::io::Error::from(errno), "file not found")
        }
    })?;
    let file = std::fs::File::from(owned_fd);
    let meta = file
        .metadata()
        .map_err(|e| map_io_err(e, "file not found"))?;
    if !meta.is_file() {
        return Err(FilesError::BadRequest(
            "download target must be a regular file".to_string(),
        ));
    }
    Ok(file)
}

/// Atomically moves a staged upload `src` to `dst`, honoring `overwrite`:
/// - When `overwrite == false`, uses atomic `fs::hard_link` + `remove_file`
///   so an existing target file (or symlink) can never be clobbered.
/// - When `overwrite == true`, verifies `dst` is not a symlink before renaming.
fn finalize_upload_file(src: &Path, dst: &Path, overwrite: bool) -> Result<(), FilesError> {
    if let Ok(meta) = fs::symlink_metadata(dst)
        && meta.file_type().is_symlink()
    {
        return Err(FilesError::Forbidden(
            "symlinks are not permitted in transfer jail".to_string(),
        ));
    }
    if !overwrite {
        match fs::hard_link(src, dst) {
            Ok(()) => {
                let _ = fs::remove_file(src);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(FilesError::Conflict {
                    message: "target file already exists".to_string(),
                    expected_offset: None,
                });
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                // Filesystem does not support hard links; fall back to existence check + rename.
                if fs::symlink_metadata(dst).is_ok() {
                    return Err(FilesError::Conflict {
                        message: "target file already exists".to_string(),
                        expected_offset: None,
                    });
                }
            }
            Err(e) => {
                warn!(target: "files_api", err = %e, "atomic link upload failed");
                return Err(FilesError::Internal(
                    "failed to finalize upload".to_string(),
                ));
            }
        }
    }
    fs::rename(src, dst).map_err(|e| {
        warn!(target: "files_api", err = %e, "atomic rename upload failed");
        FilesError::Internal("failed to finalize upload".to_string())
    })
}

/// Shared zero-OOM streaming transfer manager used by both `:8080 /sq/files/*`
/// and `:9090 /api/v1/files/*`.
pub struct TransferManager {
    jail: JailedFiles,
    cfg: TransferConfig,
    concurrency: Arc<Semaphore>,
    session_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    reservations: Arc<Mutex<ReservationLedger>>,
    tickets: Mutex<HashMap<String, TicketEntry>>,
    last_janitor: Mutex<Option<Instant>>,
    io_timeout: Duration,
    staging_ttl: Duration,
}

impl TransferManager {
    pub fn new(jail: JailedFiles, cfg: TransferConfig) -> Self {
        let permits = cfg.max_concurrent.max(1);
        let mgr = Self {
            jail,
            cfg,
            concurrency: Arc::new(Semaphore::new(permits)),
            session_locks: Mutex::new(HashMap::new()),
            reservations: Arc::new(Mutex::new(ReservationLedger::default())),
            tickets: Mutex::new(HashMap::new()),
            last_janitor: Mutex::new(None),
            io_timeout: UPLOAD_IO_IDLE_TIMEOUT,
            staging_ttl: STAGING_SESSION_TTL,
        };
        // Startup sweep reaps orphaned `direct_*.part` and stale `.sqpart` sessions.
        mgr.sweep_stale_staging(true);
        mgr
    }

    pub fn jail(&self) -> &JailedFiles {
        &self.jail
    }

    pub fn config(&self) -> &TransferConfig {
        &self.cfg
    }

    fn staging_dir(&self) -> Result<PathBuf, FilesError> {
        let root = self.jail.canonical_root()?;
        let dir = root.join(STAGING_DIR_NAME);
        if !dir.exists() {
            fs::create_dir_all(&dir).map_err(|e| {
                warn!(target: "files_api", err = %e, "create staging dir failed");
                FilesError::Internal("failed to initialize staging directory".to_string())
            })?;
        }
        Ok(dir)
    }

    fn validate_upload_id(id: &str) -> Result<&str, FilesError> {
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FilesError::BadRequest("invalid upload_id".to_string()));
        }
        Ok(id)
    }

    fn session_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(id.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn remove_session_state(&self, id: &str) {
        {
            let mut map = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(id);
        }
        {
            let mut ledger = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
            ledger.session_reserved.remove(id);
        }
    }

    /// Sweeps expired `.sqpart` staging sessions and orphaned `direct_*.part`
    /// files, skipping any session currently holding its per-session lock.
    pub fn sweep_stale_staging(&self, force: bool) {
        if !self.jail.is_enabled() {
            return;
        }
        let now = Instant::now();
        {
            let mut last = self.last_janitor.lock().unwrap_or_else(|e| e.into_inner());
            if !force
                && let Some(prev) = *last
                && now.duration_since(prev) < JANITOR_SWEEP_INTERVAL
            {
                return;
            }
            *last = Some(now);
        }
        let Ok(root) = self.jail.canonical_root() else {
            return;
        };
        let staging = root.join(STAGING_DIR_NAME);
        let Ok(rd) = fs::read_dir(&staging) else {
            return;
        };
        let now_sys = std::time::SystemTime::now();
        let ttl = self.staging_ttl;

        for entry in rd.flatten() {
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let is_expired = |p: &Path| -> bool {
                fs::metadata(p)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| now_sys.duration_since(mtime).ok())
                    .is_some_and(|age| age >= ttl)
            };

            if name.starts_with("direct_") && name.ends_with(".part") {
                if force || is_expired(&path) {
                    let _ = fs::remove_file(&path);
                }
                continue;
            }
            if let Some(id) = name.strip_suffix(".json") {
                if Self::validate_upload_id(id).is_err() {
                    continue;
                }
                // Check if session is actively locked by an in-flight chunk/commit.
                let is_active = {
                    let map = self.session_locks.lock().unwrap_or_else(|e| e.into_inner());
                    map.get(id).is_some_and(|lk| lk.try_lock().is_err())
                };
                if is_active {
                    continue;
                }
                let part = Self::part_path(&staging, id);
                let expired = is_expired(&path) && (!part.exists() || is_expired(&part));
                if expired {
                    let _ = fs::remove_file(&part);
                    let _ = fs::remove_file(&path);
                    let _ = fs::remove_file(staging.join(format!("{id}.json.tmp")));
                    self.remove_session_state(id);
                }
                continue;
            }
            if let Some(id) = name.strip_suffix(".part") {
                let manifest = Self::manifest_path(&staging, id);
                if !manifest.exists() && is_expired(&path) {
                    let _ = fs::remove_file(&path);
                    self.remove_session_state(id);
                }
            }
        }
    }

    fn count_staging_sessions(staging: &Path) -> usize {
        let Ok(rd) = fs::read_dir(staging) else {
            return 0;
        };
        rd.flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".json")))
            .count()
    }

    fn reserve_session_space(&self, upload_id: &str, needed_bytes: u64) -> Result<(), FilesError> {
        if self.cfg.max_bytes > 0 && needed_bytes > self.cfg.max_bytes {
            return Err(FilesError::PayloadTooLarge(format!(
                "file size {needed_bytes} exceeds FILE_TRANSFER_MAX_BYTES ({})",
                self.cfg.max_bytes
            )));
        }
        let root = self.jail.canonical_root()?;
        let mut ledger = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(free) = available_disk_bytes(&root) {
            let required = needed_bytes
                .saturating_add(ledger.total())
                .saturating_add(self.cfg.min_free_bytes);
            if free < required {
                return Err(FilesError::InsufficientStorage(format!(
                    "insufficient disk headroom: {free} bytes free, need {required} bytes"
                )));
            }
        }
        ledger
            .session_reserved
            .insert(upload_id.to_string(), needed_bytes);
        Ok(())
    }

    fn reserve_direct_space(
        &self,
        needed_bytes: u64,
    ) -> Result<DirectReservationGuard, FilesError> {
        if self.cfg.max_bytes > 0 && needed_bytes > self.cfg.max_bytes {
            return Err(FilesError::PayloadTooLarge(format!(
                "file size {needed_bytes} exceeds FILE_TRANSFER_MAX_BYTES ({})",
                self.cfg.max_bytes
            )));
        }
        let root = self.jail.canonical_root()?;
        let mut ledger = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(free) = available_disk_bytes(&root) {
            let required = needed_bytes
                .saturating_add(ledger.total())
                .saturating_add(self.cfg.min_free_bytes);
            if free < required {
                return Err(FilesError::InsufficientStorage(format!(
                    "insufficient disk headroom: {free} bytes free, need {required} bytes"
                )));
            }
        }
        ledger.direct_reserved = ledger.direct_reserved.saturating_add(needed_bytes);
        Ok(DirectReservationGuard {
            ledger: Arc::clone(&self.reservations),
            bytes: needed_bytes,
        })
    }

    fn check_chunk_free_space(&self, chunk_bytes: u64) -> Result<(), FilesError> {
        let root = self.jail.canonical_root()?;
        if let Some(free) = available_disk_bytes(&root) {
            let required = chunk_bytes.saturating_add(self.cfg.min_free_bytes);
            if free < required {
                return Err(FilesError::InsufficientStorage(format!(
                    "insufficient disk headroom: {free} bytes free, need {required} bytes"
                )));
            }
        }
        Ok(())
    }

    fn manifest_path(staging: &Path, id: &str) -> PathBuf {
        staging.join(format!("{id}.json"))
    }

    fn part_path(staging: &Path, id: &str) -> PathBuf {
        staging.join(format!("{id}.part"))
    }

    fn write_manifest(staging: &Path, manifest: &UploadManifest) -> Result<(), FilesError> {
        let final_path = Self::manifest_path(staging, &manifest.upload_id);
        let tmp_path = staging.join(format!("{}.json.tmp", manifest.upload_id));
        let data = serde_json::to_vec(manifest)
            .map_err(|e| FilesError::Internal(format!("serialize manifest: {e}")))?;
        fs::write(&tmp_path, data)
            .map_err(|e| FilesError::Internal(format!("write manifest tmp: {e}")))?;
        fs::rename(&tmp_path, &final_path)
            .map_err(|e| FilesError::Internal(format!("rename manifest: {e}")))?;
        Ok(())
    }

    fn read_manifest(staging: &Path, id: &str) -> Result<UploadManifest, FilesError> {
        let path = Self::manifest_path(staging, id);
        let raw = fs::read(&path).map_err(|e| map_io_err(e, "upload session not found"))?;
        serde_json::from_slice(&raw)
            .map_err(|e| FilesError::Internal(format!("corrupt upload manifest: {e}")))
    }

    /// Initializes a new resumable chunked upload session (`POST .../uploads`).
    pub fn create_upload(
        &self,
        rel_dir: &str,
        filename: &str,
        size: u64,
        overwrite: bool,
    ) -> Result<UploadSessionView, FilesError> {
        let (target_path, target_rel) = self.jail.resolve_upload_target(rel_dir, filename)?;
        if !overwrite && target_path.exists() {
            return Err(FilesError::Conflict {
                message: "target file already exists (pass overwrite=true to replace)".to_string(),
                expected_offset: None,
            });
        }
        self.sweep_stale_staging(false);
        let staging = self.staging_dir()?;
        if Self::count_staging_sessions(&staging) >= MAX_STAGING_SESSIONS {
            return Err(FilesError::InsufficientStorage(format!(
                "maximum concurrent upload sessions ({MAX_STAGING_SESSIONS}) reached"
            )));
        }
        let upload_id = random_hex(16)?;
        self.reserve_session_space(&upload_id, size)?;
        let part = Self::part_path(&staging, &upload_id);
        if let Err(e) = fs::File::create(&part) {
            self.remove_session_state(&upload_id);
            warn!(target: "files_api", err = %e, "create part file failed");
            return Err(FilesError::Internal(
                "failed to create staging file".to_string(),
            ));
        }
        let now_ms = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let manifest = UploadManifest {
            upload_id: upload_id.clone(),
            rel_dir: rel_dir.trim().to_string(),
            filename: JailedFiles::validate_filename(filename)?,
            target_rel: target_rel.clone(),
            size,
            offset: 0,
            overwrite,
            created_ms: now_ms,
        };
        if let Err(e) = Self::write_manifest(&staging, &manifest) {
            let _ = fs::remove_file(&part);
            self.remove_session_state(&upload_id);
            return Err(e);
        }
        Ok(UploadSessionView {
            upload_id,
            path: target_rel,
            size,
            offset: 0,
            chunk_size: self.cfg.chunk_bytes,
        })
    }

    /// Queries an existing resumable upload session (`GET .../uploads/{id}`).
    pub fn get_upload(&self, id: &str) -> Result<UploadSessionView, FilesError> {
        let id = Self::validate_upload_id(id)?;
        let staging = self.staging_dir()?;
        let m = Self::read_manifest(&staging, id)?;
        Ok(UploadSessionView {
            upload_id: m.upload_id,
            path: m.target_rel,
            size: m.size,
            offset: m.offset,
            chunk_size: self.cfg.chunk_bytes,
        })
    }

    /// Streams one sequential chunk (`PATCH .../uploads/{id}`) into `.sqpart/{id}.part`
    /// using a bounded 64 KiB buffer. Truncates back to the last committed offset on
    /// any interrupted stream so retries always resume cleanly.
    pub async fn write_chunk<S: AsyncRead + Unpin>(
        &self,
        id: &str,
        expected_offset: u64,
        chunk_len: u64,
        initial: &[u8],
        stream: &mut S,
    ) -> Result<u64, FilesError> {
        let id = Self::validate_upload_id(id)?.to_string();
        if !self.jail.mode().allows_upload() {
            return Err(FilesError::Forbidden(
                "file upload is disabled by ENABLE_FILE_TRANSFERS".to_string(),
            ));
        }
        if chunk_len > self.cfg.chunk_bytes as u64 {
            return Err(FilesError::PayloadTooLarge(format!(
                "chunk size {chunk_len} exceeds FILE_TRANSFER_CHUNK_BYTES ({})",
                self.cfg.chunk_bytes
            )));
        }
        let staging = self.staging_dir()?;
        if !Self::manifest_path(&staging, &id).exists() {
            return Err(FilesError::NotFound("upload session not found".to_string()));
        }
        let _permit = self
            .concurrency
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FilesError::Internal("transfer semaphore closed".to_string()))?;
        let lock = self.session_lock(&id);
        let _guard = lock.lock().await;

        let mut manifest = Self::read_manifest(&staging, &id)?;
        if expected_offset != manifest.offset {
            return Err(FilesError::Conflict {
                message: format!(
                    "upload offset mismatch: expected {}, got {}",
                    manifest.offset, expected_offset
                ),
                expected_offset: Some(manifest.offset),
            });
        }
        let new_offset = manifest.offset.saturating_add(chunk_len);
        if new_offset > manifest.size {
            return Err(FilesError::BadRequest(format!(
                "chunk exceeds declared upload size ({new_offset} > {})",
                manifest.size
            )));
        }
        self.check_chunk_free_space(chunk_len)?;

        let part = Self::part_path(&staging, &id);
        let mut file = OpenOptions::new()
            .write(true)
            .open(&part)
            .await
            .map_err(|e| map_io_err(e, "upload part file missing"))?;
        file.set_len(manifest.offset)
            .await
            .map_err(|e| FilesError::Internal(format!("align part file: {e}")))?;
        file.seek(std::io::SeekFrom::Start(manifest.offset))
            .await
            .map_err(|e| FilesError::Internal(format!("seek part file: {e}")))?;

        let mut remaining = chunk_len;
        let init_take = (initial.len() as u64).min(remaining) as usize;
        if init_take > 0 {
            if let Err(e) = file.write_all(&initial[..init_take]).await {
                let _ = file.set_len(manifest.offset).await;
                warn!(target: "files_api", err = %e, "write chunk failed");
                return Err(FilesError::Internal(
                    "failed to write upload chunk".to_string(),
                ));
            }
            remaining -= init_take as u64;
        }
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            match tokio::time::timeout(self.io_timeout, stream.read(&mut buf[..want])).await {
                Err(_) => {
                    let _ = file.set_len(manifest.offset).await;
                    return Err(FilesError::RequestTimeout(
                        "upload chunk read timed out".to_string(),
                    ));
                }
                Ok(Ok(0)) => {
                    let _ = file.set_len(manifest.offset).await;
                    return Err(FilesError::BadRequest(
                        "connection closed before full chunk body".to_string(),
                    ));
                }
                Ok(Ok(n)) => {
                    if let Err(e) = file.write_all(&buf[..n]).await {
                        let _ = file.set_len(manifest.offset).await;
                        warn!(target: "files_api", err = %e, "write chunk failed");
                        return Err(FilesError::Internal(
                            "failed to write upload chunk".to_string(),
                        ));
                    }
                    remaining -= n as u64;
                }
                Ok(Err(e)) => {
                    let _ = file.set_len(manifest.offset).await;
                    warn!(target: "files_api", err = %e, "chunk read failed");
                    return Err(FilesError::BadRequest("chunk read failed".to_string()));
                }
            }
        }
        file.flush().await.map_err(|e| {
            warn!(target: "files_api", err = %e, "flush chunk failed");
            FilesError::Internal("failed to flush upload chunk".to_string())
        })?;

        manifest.offset = new_offset;
        Self::write_manifest(&staging, &manifest)?;
        {
            let mut ledger = self.reservations.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rem) = ledger.session_reserved.get_mut(&id) {
                *rem = manifest.size.saturating_sub(new_offset);
            }
        }
        Ok(new_offset)
    }

    /// Commits a completed upload session (`POST .../uploads/{id}/commit`),
    /// computing streaming SHA-256 in 64 KiB chunks and atomically finalizing
    /// `.part` into the destination inside the canonicalized jail.
    pub async fn commit_upload(&self, id: &str) -> Result<UploadCommitResponse, FilesError> {
        let id = Self::validate_upload_id(id)?.to_string();
        let staging = self.staging_dir()?;
        if !Self::manifest_path(&staging, &id).exists() {
            return Err(FilesError::NotFound("upload session not found".to_string()));
        }
        let lock = self.session_lock(&id);
        let _guard = lock.lock().await;

        let manifest = Self::read_manifest(&staging, &id)?;
        if manifest.offset != manifest.size {
            return Err(FilesError::Conflict {
                message: format!(
                    "upload incomplete: committed {} of {} bytes",
                    manifest.offset, manifest.size
                ),
                expected_offset: Some(manifest.offset),
            });
        }
        let (target_path, _norm_path) = self
            .jail
            .resolve_upload_target(&manifest.rel_dir, &manifest.filename)?;
        if !manifest.overwrite && target_path.exists() {
            return Err(FilesError::Conflict {
                message: "target file already exists".to_string(),
                expected_offset: None,
            });
        }

        let part = Self::part_path(&staging, &id);
        let mut f = File::open(&part)
            .await
            .map_err(|e| map_io_err(e, "upload part file missing"))?;
        let mut hasher = Sha256Hasher::new();
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        loop {
            let n = f.read(&mut buf).await.map_err(|e| {
                warn!(target: "files_api", err = %e, "hash part file failed");
                FilesError::Internal("failed to read staged upload".to_string())
            })?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let _ = f.sync_data().await;
        drop(f);

        // Re-validate destination containment immediately before finalization.
        let (target_path, norm_path) = self
            .jail
            .resolve_upload_target(&manifest.rel_dir, &manifest.filename)?;
        finalize_upload_file(&part, &target_path, manifest.overwrite)?;
        let _ = fs::remove_file(Self::manifest_path(&staging, &id));
        self.remove_session_state(&id);

        Ok(UploadCommitResponse {
            ok: true,
            path: norm_path,
            size: manifest.size,
            sha256: hasher.finish_hex(),
        })
    }

    /// Cancels and deletes an in-progress upload session (`DELETE .../uploads/{id}`).
    pub fn abort_upload(&self, id: &str) -> Result<(), FilesError> {
        let id = Self::validate_upload_id(id)?;
        let staging = self.staging_dir()?;
        let _ = fs::remove_file(Self::part_path(&staging, id));
        let _ = fs::remove_file(Self::manifest_path(&staging, id));
        self.remove_session_state(id);
        Ok(())
    }

    /// Direct streaming upload (`PUT .../upload` or legacy `POST .../upload`):
    /// streams 64 KiB slices straight into `.sqpart/direct_*.part` with on-the-fly
    /// SHA-256 and atomic finalization (zero full-file RAM buffering!).
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_direct_upload<S: AsyncRead + Unpin>(
        &self,
        rel_dir: &str,
        filename: &str,
        content_len: u64,
        overwrite: bool,
        initial: &[u8],
        stream: &mut S,
    ) -> Result<UploadCommitResponse, FilesError> {
        let (target_path, _norm_path) = self.jail.resolve_upload_target(rel_dir, filename)?;
        if !overwrite && target_path.exists() {
            return Err(FilesError::Conflict {
                message: "target file already exists".to_string(),
                expected_offset: None,
            });
        }
        let _reservation = self.reserve_direct_space(content_len)?;
        let _permit = self
            .concurrency
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| FilesError::Internal("transfer semaphore closed".to_string()))?;

        let staging = self.staging_dir()?;
        let tmp_id = random_hex(12)?;
        let tmp_part = staging.join(format!("direct_{tmp_id}.part"));
        let mut file = File::create(&tmp_part).await.map_err(|e| {
            warn!(target: "files_api", err = %e, "create staging file failed");
            FilesError::Internal("failed to create staging file".to_string())
        })?;

        let mut hasher = Sha256Hasher::new();
        let mut remaining = content_len;
        let init_take = (initial.len() as u64).min(remaining) as usize;
        if init_take > 0 {
            if let Err(e) = file.write_all(&initial[..init_take]).await {
                drop(file);
                let _ = fs::remove_file(&tmp_part);
                warn!(target: "files_api", err = %e, "write upload failed");
                return Err(FilesError::Internal("failed to write upload".to_string()));
            }
            hasher.update(&initial[..init_take]);
            remaining -= init_take as u64;
        }
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        while remaining > 0 {
            let want = (remaining as usize).min(buf.len());
            match tokio::time::timeout(self.io_timeout, stream.read(&mut buf[..want])).await {
                Err(_) => {
                    drop(file);
                    let _ = fs::remove_file(&tmp_part);
                    return Err(FilesError::RequestTimeout(
                        "upload body read timed out".to_string(),
                    ));
                }
                Ok(Ok(0)) => {
                    drop(file);
                    let _ = fs::remove_file(&tmp_part);
                    return Err(FilesError::BadRequest(
                        "connection closed before full upload body".to_string(),
                    ));
                }
                Ok(Ok(n)) => {
                    if let Err(e) = file.write_all(&buf[..n]).await {
                        drop(file);
                        let _ = fs::remove_file(&tmp_part);
                        warn!(target: "files_api", err = %e, "write upload failed");
                        return Err(FilesError::Internal("failed to write upload".to_string()));
                    }
                    hasher.update(&buf[..n]);
                    remaining -= n as u64;
                }
                Ok(Err(e)) => {
                    drop(file);
                    let _ = fs::remove_file(&tmp_part);
                    warn!(target: "files_api", err = %e, "upload read failed");
                    return Err(FilesError::BadRequest("upload read failed".to_string()));
                }
            }
        }
        file.flush().await.map_err(|e| {
            warn!(target: "files_api", err = %e, "flush upload failed");
            FilesError::Internal("failed to flush upload".to_string())
        })?;
        let _ = file.sync_data().await;
        drop(file);

        // Re-validate destination containment immediately before finalization.
        let (target_path, norm_path) = match self.jail.resolve_upload_target(rel_dir, filename) {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&tmp_part);
                return Err(e);
            }
        };
        if let Err(e) = finalize_upload_file(&tmp_part, &target_path, overwrite) {
            let _ = fs::remove_file(&tmp_part);
            return Err(e);
        }
        Ok(UploadCommitResponse {
            ok: true,
            path: norm_path,
            size: content_len,
            sha256: hasher.finish_hex(),
        })
    }

    /// Resolves download metadata (canonical path, filename, size, strong ETag).
    pub fn resolve_download_info(&self, rel_file: &str) -> Result<DownloadTarget, FilesError> {
        let (file_path, filename, size) = self.jail.resolve_download_target(rel_file)?;
        let etag = compute_etag(&file_path, size);
        Ok(DownloadTarget {
            file_path,
            filename,
            size,
            etag,
        })
    }

    /// Mints an opaque 256-bit capability ticket bound to `rel_file` (60 s
    /// sliding TTL, 600 s hard absolute cap; NEVER logged!).
    pub fn mint_download_ticket(&self, rel_file: &str) -> Result<DownloadTicketView, FilesError> {
        let _target = self.resolve_download_info(rel_file)?;
        let (_root, _canon, norm_rel) = self.jail.resolve_existing(rel_file)?;
        let ticket = random_hex(32)?;
        let now = Instant::now();
        let expires_at = now + Duration::from_secs(DOWNLOAD_TICKET_TTL_SECS);
        let hard_expires_at = now + Duration::from_secs(DOWNLOAD_TICKET_MAX_TTL_SECS);
        {
            let mut map = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, v| v.expires_at > now && v.hard_expires_at > now);
            if map.len() >= MAX_DOWNLOAD_TICKETS
                && let Some(oldest_k) = map
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_k);
            }
            map.insert(
                ticket.clone(),
                TicketEntry {
                    rel_path: norm_rel,
                    expires_at,
                    hard_expires_at,
                },
            );
        }
        let url = format!("./sq/files/download?ticket={ticket}");
        Ok(DownloadTicketView {
            ticket,
            url,
            expires_in: DOWNLOAD_TICKET_TTL_SECS,
        })
    }

    /// Redeems an opaque capability ticket (validates sliding + hard absolute
    /// TTL, re-verifies `jail.mode()`, and re-validates symlink containment).
    pub fn resolve_download_ticket(&self, ticket: &str) -> Result<DownloadTarget, FilesError> {
        if ticket.len() != 64 || !ticket.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(FilesError::Unauthorized(
                "invalid or expired download ticket".to_string(),
            ));
        }
        if !matches!(
            self.jail.mode(),
            FileTransferMode::Download | FileTransferMode::Both
        ) {
            return Err(FilesError::Forbidden(
                "file download is disabled by ENABLE_FILE_TRANSFERS".to_string(),
            ));
        }
        let now = Instant::now();
        let rel_path = {
            let mut map = self.tickets.lock().unwrap_or_else(|e| e.into_inner());
            map.retain(|_, v| v.expires_at > now && v.hard_expires_at > now);
            let Some(entry) = map.get_mut(ticket) else {
                return Err(FilesError::Unauthorized(
                    "invalid or expired download ticket".to_string(),
                ));
            };
            // Extend sliding lease for HTTP Range retries, strictly capped by hard_expires_at.
            entry.expires_at =
                (now + Duration::from_secs(DOWNLOAD_TICKET_TTL_SECS)).min(entry.hard_expires_at);
            entry.rel_path.clone()
        };
        // Re-resolve through JailedFiles (blocks symlinks swapped in after minting)
        // and verify O_NOFOLLOW regular-file openability.
        let target = self.resolve_download_info(&rel_path)?;
        let _ = open_regular_nofollow(&target.file_path)?;
        Ok(target)
    }
}

/// Parses an RFC 9110 `Range: bytes=...` header into an inclusive `(start, end)`
/// byte range for a resource of `total_size` bytes.
pub fn parse_byte_range(header: &str, total_size: u64) -> Result<Option<(u64, u64)>, FilesError> {
    let trimmed = header.trim();
    let Some(spec) = trimmed.strip_prefix("bytes=") else {
        return Ok(None);
    };
    // Only single byte ranges are served; multi-range falls back to full 200.
    if spec.contains(',') {
        return Ok(None);
    }
    if total_size == 0 {
        return Err(FilesError::RangeNotSatisfiable { total_size: 0 });
    }
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return Err(FilesError::RangeNotSatisfiable { total_size });
    };
    let start_s = start_s.trim();
    let end_s = end_s.trim();

    if start_s.is_empty() {
        // Suffix range: bytes=-N
        let suffix: u64 = end_s
            .parse()
            .map_err(|_| FilesError::RangeNotSatisfiable { total_size })?;
        if suffix == 0 {
            return Err(FilesError::RangeNotSatisfiable { total_size });
        }
        let start = total_size.saturating_sub(suffix);
        return Ok(Some((start, total_size - 1)));
    }
    let start: u64 = start_s
        .parse()
        .map_err(|_| FilesError::RangeNotSatisfiable { total_size })?;
    if start >= total_size {
        return Err(FilesError::RangeNotSatisfiable { total_size });
    }
    let end = if end_s.is_empty() {
        total_size - 1
    } else {
        let parsed: u64 = end_s
            .parse()
            .map_err(|_| FilesError::RangeNotSatisfiable { total_size })?;
        parsed.min(total_size - 1)
    };
    if end < start {
        return Err(FilesError::RangeNotSatisfiable { total_size });
    }
    Ok(Some((start, end)))
}

fn compute_etag(path: &Path, size: u64) -> String {
    let mtime_ns = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("\"{size:x}-{mtime_ns:x}\"")
}

fn random_hex(num_bytes: usize) -> Result<String, FilesError> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf)
        .map_err(|e| FilesError::Internal(format!("random generator failed: {e}")))?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn map_io_err(err: std::io::Error, not_found_msg: &str) -> FilesError {
    if err.kind() == std::io::ErrorKind::NotFound {
        FilesError::NotFound(not_found_msg.to_string())
    } else if err.kind() == std::io::ErrorKind::PermissionDenied {
        warn!(target: "files_api", err = %err, "filesystem permission denied");
        FilesError::Forbidden("permission denied".to_string())
    } else {
        warn!(target: "files_api", err = %err, "filesystem error");
        FilesError::Internal("filesystem error".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn temp_jail(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        let mut rand = [0u8; 6];
        getrandom::fill(&mut rand).unwrap();
        let hex: String = rand.iter().map(|b| format!("{b:02x}")).collect();
        dir.push(format!("selkies-files-test-{tag}-{hex}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn crud_list_upload_download_mkdir_delete_and_mode_gating() {
        let root = temp_jail("crud");
        let jail = JailedFiles::new(root.clone(), FileTransferMode::Both);

        assert_eq!(jail.mkdir("sub/dir").unwrap(), "sub/dir");
        let (up_path, norm) = jail.resolve_upload_target("sub/dir", "hello.txt").unwrap();
        assert_eq!(norm, "sub/dir/hello.txt");
        fs::write(&up_path, b"hello world").unwrap();

        let listed = jail.list("sub/dir").unwrap();
        assert_eq!(listed.mode, "both");
        assert_eq!(listed.entries.len(), 1);
        assert_eq!(listed.entries[0].name, "hello.txt");
        assert_eq!(listed.entries[0].size, 11);

        let (dl_path, name, size) = jail.resolve_download_target("sub/dir/hello.txt").unwrap();
        assert_eq!(name, "hello.txt");
        assert_eq!(size, 11);
        assert_eq!(fs::read(dl_path).unwrap(), b"hello world");

        jail.delete("sub").unwrap();
        assert!(jail.list("").unwrap().entries.is_empty());

        let dl_only = JailedFiles::new(root.clone(), FileTransferMode::Download);
        assert_eq!(
            dl_only
                .resolve_upload_target("", "a.txt")
                .unwrap_err()
                .status(),
            403
        );
        assert_eq!(dl_only.mkdir("x").unwrap_err().status(), 403);
        let ul_only = JailedFiles::new(root.clone(), FileTransferMode::Upload);
        assert_eq!(
            ul_only
                .resolve_download_target("a.txt")
                .unwrap_err()
                .status(),
            403
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_path_traversal_sqpart_and_symlink_escapes() {
        let root = temp_jail("sec");
        let outside = temp_jail("outside");
        let secret_file = outside.join("secret.txt");
        fs::write(&secret_file, b"top-secret").unwrap();
        symlink(&secret_file, root.join("escape_file")).unwrap();
        symlink(&outside, root.join("escape_dir")).unwrap();
        fs::create_dir_all(root.join(STAGING_DIR_NAME)).unwrap();

        let jail = JailedFiles::new(root.clone(), FileTransferMode::Both);

        for bad in [
            "../etc/passwd",
            "/etc/passwd",
            "a/../../b",
            "bad\0name",
            "a\\b",
        ] {
            assert_eq!(jail.list(bad).unwrap_err().status(), 400, "bad={bad:?}");
            assert_eq!(
                jail.resolve_download_target(bad).unwrap_err().status(),
                400,
                "bad={bad:?}"
            );
        }
        // `.sqpart` is reserved and hidden from listing.
        assert_eq!(jail.list(STAGING_DIR_NAME).unwrap_err().status(), 403);
        assert_eq!(
            jail.resolve_download_target(".sqpart/foo.part")
                .unwrap_err()
                .status(),
            403
        );
        assert_eq!(
            jail.resolve_download_target("escape_file")
                .unwrap_err()
                .status(),
            403
        );
        assert_eq!(
            jail.resolve_upload_target("escape_dir", "pwn.txt")
                .unwrap_err()
                .status(),
            403
        );
        assert_eq!(jail.mkdir("escape_dir/sub").unwrap_err().status(), 403);
        assert_eq!(jail.delete("escape_file").unwrap_err().status(), 403);
        assert_eq!(jail.delete("").unwrap_err().status(), 403);
        assert!(jail.list("").unwrap().entries.is_empty());

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[tokio::test]
    async fn resumable_chunked_upload_conflict_truncate_commit_and_ticket() {
        let root = temp_jail("chunk");
        let mgr = TransferManager::new(
            JailedFiles::new(root.clone(), FileTransferMode::Both),
            TransferConfig {
                max_bytes: 0,
                chunk_bytes: 64 * 1024,
                max_concurrent: 2,
                min_free_bytes: 0,
            },
        );

        let payload: Vec<u8> = (0..(150 * 1024)).map(|i| (i % 251) as u8).collect();
        let expected_sha = sha256_hex(&payload);

        let sess = mgr
            .create_upload("nested", "big.bin", payload.len() as u64, true)
            .unwrap();
        assert_eq!(sess.offset, 0);

        // Chunk 1 (64 KiB)
        let mut c1 = &payload[..64 * 1024];
        let off1 = mgr
            .write_chunk(&sess.upload_id, 0, 64 * 1024, &[], &mut c1)
            .await
            .unwrap();
        assert_eq!(off1, 64 * 1024);

        // Wrong offset -> 409 with authoritative expected_offset
        let mut dummy = &b"abc"[..];
        let err = mgr
            .write_chunk(&sess.upload_id, 0, 3, &[], &mut dummy)
            .await
            .unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(err.expected_offset(), Some(64 * 1024));

        // Interrupted chunk (declares 64 KiB, EOF after 100 B) -> truncates back to 64 KiB!
        let mut short = &payload[64 * 1024..64 * 1024 + 100];
        let err2 = mgr
            .write_chunk(&sess.upload_id, 64 * 1024, 64 * 1024, &[], &mut short)
            .await
            .unwrap_err();
        assert_eq!(err2.status(), 400);
        assert_eq!(mgr.get_upload(&sess.upload_id).unwrap().offset, 64 * 1024);

        // Retry Chunk 2 (64 KiB) + Chunk 3 (22 KiB)
        let mut c2 = &payload[64 * 1024..128 * 1024];
        assert_eq!(
            mgr.write_chunk(&sess.upload_id, 64 * 1024, 64 * 1024, &[], &mut c2)
                .await
                .unwrap(),
            128 * 1024
        );
        let mut c3 = &payload[128 * 1024..];
        assert_eq!(
            mgr.write_chunk(
                &sess.upload_id,
                128 * 1024,
                (payload.len() - 128 * 1024) as u64,
                &[],
                &mut c3
            )
            .await
            .unwrap(),
            payload.len() as u64
        );

        let committed = mgr.commit_upload(&sess.upload_id).await.unwrap();
        assert!(committed.ok);
        assert_eq!(committed.path, "nested/big.bin");
        assert_eq!(committed.size, payload.len() as u64);
        assert_eq!(committed.sha256, expected_sha);

        // Capability download ticket + invalid ticket rejection
        let ticket = mgr.mint_download_ticket("nested/big.bin").unwrap();
        assert!(
            ticket.url.starts_with("./sq/files/download?ticket="),
            "download ticket url must be subpath-safe relative: {}",
            ticket.url
        );
        let resolved = mgr.resolve_download_ticket(&ticket.ticket).unwrap();
        assert_eq!(resolved.size, payload.len() as u64);
        assert_eq!(
            mgr.resolve_download_ticket("bad-ticket")
                .unwrap_err()
                .status(),
            401
        );

        // Range parsing (206 + 416)
        assert_eq!(parse_byte_range("bytes=0-99", 1000).unwrap(), Some((0, 99)));
        assert_eq!(
            parse_byte_range("bytes=-50", 1000).unwrap(),
            Some((950, 999))
        );
        assert_eq!(
            parse_byte_range("bytes=2000-2100", 1000)
                .unwrap_err()
                .status(),
            416
        );

        // 507 Insufficient Storage admission check
        let tiny_quota = TransferManager::new(
            JailedFiles::new(root.clone(), FileTransferMode::Both),
            TransferConfig {
                max_bytes: 0,
                chunk_bytes: 64 * 1024,
                max_concurrent: 2,
                min_free_bytes: u64::MAX / 2,
            },
        );
        assert_eq!(
            tiny_quota
                .create_upload("", "nope.bin", 1024, true)
                .unwrap_err()
                .status(),
            507
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hardening_staging_cap_reservation_symlink_ticket_and_idle_timeout() {
        let root = temp_jail("harden");
        let outside = temp_jail("harden-outside");
        let secret = outside.join("secret.txt");
        fs::write(&secret, b"outside-secret").unwrap();

        // 1. F-05: Symlink swapped after download ticket mint is rejected (403).
        let target = root.join("swap.txt");
        fs::write(&target, b"legit").unwrap();
        let mgr = TransferManager::new(
            JailedFiles::new(root.clone(), FileTransferMode::Both),
            TransferConfig {
                max_bytes: 0,
                chunk_bytes: 64 * 1024,
                max_concurrent: 2,
                min_free_bytes: 0,
            },
        );
        let ticket = mgr.mint_download_ticket("swap.txt").unwrap();
        fs::remove_file(&target).unwrap();
        symlink(&secret, &target).unwrap();
        assert_eq!(
            mgr.resolve_download_ticket(&ticket.ticket)
                .unwrap_err()
                .status(),
            403
        );
        fs::remove_file(&target).unwrap();

        // 2. F-05: overwrite=false atomic no-clobber rejects existing file (409).
        let existing = root.join("existing.txt");
        fs::write(&existing, b"keep-me").unwrap();
        let mut body = &b"clobber"[..];
        assert_eq!(
            mgr.stream_direct_upload("", "existing.txt", 7, false, &[], &mut body)
                .await
                .unwrap_err()
                .status(),
            409
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");

        // 3. F-04: Nonexistent upload_id does NOT leak entries into session_locks.
        let fake_id = "0123456789abcdef0123456789abcdef";
        assert_eq!(mgr.commit_upload(fake_id).await.unwrap_err().status(), 404);
        assert!(
            mgr.session_locks.lock().unwrap().is_empty(),
            "nonexistent upload_id must not insert into session_locks"
        );

        // 4. F-04: Staging session cap (MAX_STAGING_SESSIONS) enforced.
        let mut ids = Vec::new();
        for i in 0..MAX_STAGING_SESSIONS {
            let s = mgr
                .create_upload("", &format!("f{i}.bin"), 10, true)
                .unwrap();
            ids.push(s.upload_id);
        }
        assert_eq!(
            mgr.create_upload("", "overflow.bin", 10, true)
                .unwrap_err()
                .status(),
            507
        );
        for id in ids {
            mgr.abort_upload(&id).unwrap();
        }
        assert!(mgr.reservations.lock().unwrap().total() == 0);

        // 5. F-04: Concurrent reservation ledger prevents oversubscribing disk.
        let free_now = available_disk_bytes(&root).unwrap_or(0);
        let budget = 96 * 1024 * 1024;
        let part = 64 * 1024 * 1024;
        if free_now > budget * 2 {
            let mgr_tight = TransferManager::new(
                JailedFiles::new(root.clone(), FileTransferMode::Both),
                TransferConfig {
                    max_bytes: 0,
                    chunk_bytes: 64 * 1024,
                    max_concurrent: 2,
                    min_free_bytes: free_now.saturating_sub(budget),
                },
            );
            let s1 = mgr_tight.create_upload("", "r1.bin", part, true).unwrap();
            // Second concurrent 64 MiB reservation exceeds remaining 32 MiB budget!
            assert_eq!(
                mgr_tight
                    .create_upload("", "r2.bin", part, true)
                    .unwrap_err()
                    .status(),
                507
            );
            mgr_tight.abort_upload(&s1.upload_id).unwrap();
        }

        // 6. F-03: Stalled upload triggers idle timeout (408) and releases semaphore.
        let mut mgr_fast = TransferManager::new(
            JailedFiles::new(root.clone(), FileTransferMode::Both),
            TransferConfig {
                max_bytes: 0,
                chunk_bytes: 64 * 1024,
                max_concurrent: 1,
                min_free_bytes: 0,
            },
        );
        mgr_fast.io_timeout = Duration::from_millis(40);
        let (mut stalled_reader, _stalled_writer) = tokio::io::duplex(64);
        let err = mgr_fast
            .stream_direct_upload("", "stalled.bin", 1024, true, &[], &mut stalled_reader)
            .await
            .unwrap_err();
        assert_eq!(err.status(), 408);
        assert_eq!(mgr_fast.concurrency.available_permits(), 1);

        // 7. F-08: Hard absolute expiry on download tickets cannot be extended past hard_expires_at.
        let good = root.join("good.txt");
        fs::write(&good, b"ok").unwrap();
        let t2 = mgr.mint_download_ticket("good.txt").unwrap();
        {
            let mut map = mgr.tickets.lock().unwrap();
            let entry = map.get_mut(&t2.ticket).unwrap();
            entry.hard_expires_at = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(
            mgr.resolve_download_ticket(&t2.ticket)
                .unwrap_err()
                .status(),
            401
        );

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }
}
