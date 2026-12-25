//! Canonicalized jailed file-transfer API (`/sq/files/*`) backed by
//! `FILE_TRANSFER_DIR` and gated by `ENABLE_FILE_TRANSFERS`.
//!
//! Security invariants:
//! - Rejects NUL bytes, absolute paths, `..` components, backslashes, and any
//!   symlink that escapes the canonicalized `FILE_TRANSFER_DIR` root.
//! - Enforces `FileTransferMode` (`none` / `upload` / `download` / `both`) on
//!   every operation.
//! - Caps single-file uploads at [`MAX_FILES_UPLOAD_BYTES`] (256 MiB).

use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;

use crate::config::FileTransferMode;

/// Maximum single-file upload size accepted by `/sq/files/upload` (256 MiB).
pub const MAX_FILES_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilesError {
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    PayloadTooLarge(String),
    Internal(String),
}

impl FilesError {
    pub fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Forbidden(_) => 403,
            Self::NotFound(_) => 404,
            Self::PayloadTooLarge(_) => 413,
            Self::Internal(_) => 500,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(m)
            | Self::Forbidden(m)
            | Self::NotFound(m)
            | Self::PayloadTooLarge(m)
            | Self::Internal(m) => m,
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

    pub fn mode(&self) -> FileTransferMode {
        self.mode
    }

    pub fn mode_name(&self) -> &'static str {
        files_mode_name(self.mode)
    }

    pub fn is_enabled(&self) -> bool {
        self.mode.is_enabled()
    }

    fn canonical_root(&self) -> Result<PathBuf, FilesError> {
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
    /// clean relative components.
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

    /// Validates a single filename component (no `/`, `\`, `..`, `.`, or NUL).
    pub fn validate_filename(raw: &str) -> Result<String, FilesError> {
        let name = raw.trim();
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
            || name.len() > 255
        {
            return Err(FilesError::BadRequest("invalid filename".to_string()));
        }
        Ok(name.to_string())
    }

    /// Resolves an existing path inside `canonical_root`, rejecting any symlink
    /// (direct or intermediate) that escapes the jail.
    fn resolve_existing(&self, rel: &str) -> Result<(PathBuf, PathBuf, String), FilesError> {
        let root = self.canonical_root()?;
        let parts = Self::parse_rel_components(rel)?;
        let mut candidate = root.clone();
        for seg in &parts {
            candidate.push(seg);
        }
        let sym_meta =
            fs::symlink_metadata(&candidate).map_err(|e| map_io_err(e, "path not found"))?;
        if sym_meta.file_type().is_symlink() {
            return Err(FilesError::Forbidden(
                "symlinks are not permitted in transfer jail".to_string(),
            ));
        }
        let canon = fs::canonicalize(&candidate).map_err(|e| map_io_err(e, "path not found"))?;
        if !canon.starts_with(&root) {
            return Err(FilesError::Forbidden(
                "path escapes transfer root".to_string(),
            ));
        }
        Ok((root, canon, parts.join("/")))
    }

    /// Resolves a target path that may not exist yet (for `upload` / `mkdir`),
    /// ensuring every existing ancestor stays strictly inside `canonical_root`
    /// and no symlink component exists along the path.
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
            let Ok(sym_meta) = entry.metadata() else {
                continue;
            };
            // Skip symlinks (defense in depth: never expose escaping links).
            if entry.file_type().map(|ft| ft.is_symlink()).unwrap_or(true) {
                continue;
            }
            if let Ok(canon) = fs::canonicalize(entry.path())
                && !canon.starts_with(&root)
            {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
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

fn map_io_err(err: std::io::Error, not_found_msg: &str) -> FilesError {
    if err.kind() == std::io::ErrorKind::NotFound {
        FilesError::NotFound(not_found_msg.to_string())
    } else if err.kind() == std::io::ErrorKind::PermissionDenied {
        FilesError::Forbidden(format!("permission denied: {err}"))
    } else {
        FilesError::Internal(format!("filesystem error: {err}"))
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

        // mkdir + upload + list + download + delete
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

        // Mode gating: download-only rejects upload/mkdir/delete; upload-only rejects download.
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
    fn rejects_path_traversal_and_symlink_escapes() {
        let root = temp_jail("sec");
        let outside = temp_jail("outside");
        let secret_file = outside.join("secret.txt");
        fs::write(&secret_file, b"top-secret").unwrap();
        symlink(&secret_file, root.join("escape_file")).unwrap();
        symlink(&outside, root.join("escape_dir")).unwrap();

        let jail = JailedFiles::new(root.clone(), FileTransferMode::Both);

        // Traversal & absolute paths -> 400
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

        // Symlink escape -> 403 on download, upload, mkdir, delete, and hidden from list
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
}
