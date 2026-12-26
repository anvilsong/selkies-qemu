#![forbid(unsafe_code)]

//! Unified pure-Rust SPICE `vdagent` (`com.redhat.spice.0`) bridge over QEMU
//! native `org.qemu.Display1.Chardev`:
//! - **Bidirectional Clipboard (`VD_AGENT_CLIPBOARD_*`)**: UTF-8 text (`1`) and
//!   PNG images (`2`, up to [`MAX_CLIPBOARD_PNG_BYTES`] = 16 MiB), supporting
//!   both `VD_AGENT_CAP_CLIPBOARD_SELECTION` (`CLIPBOARD`/`PRIMARY`) and legacy
//!   non-selection guests, with strict echo/loop suppression.
//! - **Streaming File Transfer (`VD_AGENT_FILE_XFER_*`)**: zero-agent Browser →
//!   Guest upload for Windows (`vdagent-win`) and Linux (`spice-vdagent`), with
//!   `O_NOFOLLOW` open, atomic `.selkies-upload-*.part` staging ignore, strict
//!   basename sanitization, and `< 300 KiB` bounded RAM (`4 × 64 KiB`).
//! - **Dynamic Display Layout (`VD_AGENT_MONITORS_CONFIG`)**: debounced,
//!   deduplicated `VDAgentMonitorsConfig` updates (`height` before `width` per
//!   `<spice/vd_agent.h>`) for dynamic resize & multi-monitor layouts.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rustix::fs::{Mode, OFlags, open as rustix_open};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::types::{ClipboardEvent, ClipboardSyncGate, MAX_CLIPBOARD_PNG_BYTES};

/// QEMU D-Bus chardev `Name` property for the SPICE `vdagent` virtio-serial port.
pub const DBUS_SPICE_VDAGENT_NAME: &str = "com.redhat.spice.0";

/// `VDIChunkHeader.port` value for host/client → guest messages (`VDP_CLIENT_PORT`).
pub const VDP_CLIENT_PORT: u32 = 1;
/// `VDIChunkHeader.port` value for server → guest messages (`VDP_SERVER_PORT`).
pub const VDP_SERVER_PORT: u32 = 2;

/// `VDAgentMessage.protocol` constant (`VD_AGENT_PROTOCOL`).
pub const VD_AGENT_PROTOCOL: u32 = 1;

/// Maximum payload bytes per `VDIChunkHeader` frame (`VD_AGENT_MAX_DATA_SIZE`).
pub const VDI_MAX_CHUNK_BYTES: usize = 2048;

/// Streaming read chunk size per `VDAgentFileXferDataMessage` (`64 KiB`).
pub const XFER_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum concurrent in-flight file transfers (`4 × 64 KiB = 256 KiB` cap).
pub const MAX_CONCURRENT_XFERS: usize = 4;

/// Hard anti-OOM cap on any incoming `VD_AGENT_CLIPBOARD` message body
/// (`16 MiB + 16 B` header overhead for selection + type prefixes), enforced
/// BEFORE allocation.
pub const MAX_REASSEMBLY_BYTES: usize = MAX_CLIPBOARD_PNG_BYTES + 16;
/// Anti-OOM cap on any non-clipboard incoming `VDAgentMessage` body (`128 KiB`),
/// matching upstream `selkies-qemu` `agent/protocol.rs` bounded-frame rules.
pub const MAX_CONTROL_MESSAGE_BYTES: usize = 128 * 1024;
/// Maximum UTF-8 clipboard text payload accepted from the guest (`4 MiB`).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Standard 8-byte PNG signature required on `VD_AGENT_CLIPBOARD_IMAGE_PNG`.
const PNG_MAGIC: [u8; 8] = *b"\x89PNG\r\n\x1a\n";
/// Maximum BMP/CF_DIB width or height accepted for clipboard transcoding.
pub const MAX_BMP_DIMENSION: u32 = 8192;
/// Maximum total pixels accepted for BMP/CF_DIB transcoding (`16M` px = `64 MiB` RGBA cap).
pub const MAX_BMP_PIXELS: usize = 16_777_216;
const BMP_COMPRESSION_RGB: u32 = 0;
const BMP_COMPRESSION_BITFIELDS: u32 = 3;
/// Capacity shrink threshold after draining large reassembly buffers.
const REASSEMBLY_SHRINK_THRESHOLD: usize = 64 * 1024;
/// Maximum entries retained in the `delivered` file-xfer stamp map.
const MAX_DELIVERED_ENTRIES: usize = 1024;

/// Maximum directory entries queued per scan pass.
const MAX_SCAN_CANDIDATES: usize = 64;

/// Directory scan cadence for newly completed uploads in `VDAGENT_FILE_XFER_DIR`.
const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Per-transfer stall timeout for unanswered `START` or `AwaitingSuccess`.
const XFER_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Debounce interval for coalescing bursty `VD_AGENT_MONITORS_CONFIG` updates.
const MONITORS_CONFIG_DEBOUNCE: Duration = Duration::from_millis(100);

/// `VDAgentMessage.msg_type` constants (`<spice/vd_agent.h>`).
pub const VD_AGENT_MONITORS_CONFIG: u32 = 2;
pub const VD_AGENT_REPLY: u32 = 3;
pub const VD_AGENT_CLIPBOARD: u32 = 4;
pub const VD_AGENT_ANNOUNCE_CAPABILITIES: u32 = 6;
pub const VD_AGENT_CLIPBOARD_GRAB: u32 = 7;
pub const VD_AGENT_CLIPBOARD_REQUEST: u32 = 8;
pub const VD_AGENT_CLIPBOARD_RELEASE: u32 = 9;
pub const VD_AGENT_FILE_XFER_START: u32 = 10;
pub const VD_AGENT_FILE_XFER_STATUS: u32 = 11;
pub const VD_AGENT_FILE_XFER_DATA: u32 = 12;
pub const VD_AGENT_MAX_CLIPBOARD: u32 = 14;

/// `VD_AGENT_CAP_*` bit indices (`<spice/vd_agent.h>`).
pub const VD_AGENT_CAP_MONITORS_CONFIG: u32 = 1 << 1;
pub const VD_AGENT_CAP_REPLY: u32 = 1 << 2;
pub const VD_AGENT_CAP_CLIPBOARD: u32 = 1 << 3;
pub const VD_AGENT_CAP_CLIPBOARD_BY_DEMAND: u32 = 1 << 5;
pub const VD_AGENT_CAP_CLIPBOARD_SELECTION: u32 = 1 << 6;
pub const VD_AGENT_CAP_SPARSE_MONITORS_CONFIG: u32 = 1 << 7;
pub const VD_AGENT_CAP_GUEST_LINEEND_LF: u32 = 1 << 8;
pub const VD_AGENT_CAP_GUEST_LINEEND_CRLF: u32 = 1 << 9;
pub const VD_AGENT_CAP_MAX_CLIPBOARD: u32 = 1 << 10;
pub const VD_AGENT_CAP_MONITORS_CONFIG_POSITION: u32 = 1 << 12;
pub const VD_AGENT_CAP_FILE_XFER_DETAILED_ERRORS: u32 = 1 << 14;
/// Capabilities advertised by `selkies-qemu` (deliberately omits
/// `VD_AGENT_CAP_FILE_XFER_DISABLED` (13) and `VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL` (17)).
pub const HOST_VDAGENT_CAPS: u32 = VD_AGENT_CAP_MONITORS_CONFIG
    | VD_AGENT_CAP_REPLY
    | VD_AGENT_CAP_CLIPBOARD_BY_DEMAND
    | VD_AGENT_CAP_CLIPBOARD_SELECTION
    | VD_AGENT_CAP_SPARSE_MONITORS_CONFIG
    | VD_AGENT_CAP_MAX_CLIPBOARD
    | VD_AGENT_CAP_MONITORS_CONFIG_POSITION
    | VD_AGENT_CAP_FILE_XFER_DETAILED_ERRORS;

/// Returns the host `VD_AGENT_CAP_*` bitmask for a session.
///
/// Even when clipboard bridging is disabled, `CLIPBOARD_BY_DEMAND` and
/// `CLIPBOARD_SELECTION` remain advertised so Linux `spice-vdagentd` answers
/// `SECONDARY` selection backpressure probes during large file uploads
/// (regular `CLIPBOARD` grabs/requests are still ignored when clipboard is off).
pub const fn host_vdagent_caps(clipboard_enabled: bool) -> u32 {
    if clipboard_enabled {
        HOST_VDAGENT_CAPS
    } else {
        HOST_VDAGENT_CAPS & !VD_AGENT_CAP_MAX_CLIPBOARD
    }
}

/// Clears any guest-owned clipboard selections (e.g. on guest disconnect/reboot).
///
/// If the guest had already delivered a copy (`local_text` / `local_pngs`),
/// promotes it to host ownership so the host keeps what the guest copied last
/// and re-offers it after an in-place agent restart. Unfulfilled guest grabs
/// emit `ClipboardEvent::Release` to clear stale host clipboard state.
impl VdAgentClipboardState {
    pub fn clear_guest_owners(&mut self) -> Vec<ClipboardEvent> {
        let guest_sels: Vec<u8> = self
            .owners
            .iter()
            .filter_map(|(&sel, &owner)| (owner == ClipboardOwner::Guest).then_some(sel))
            .collect();
        let mut releases = Vec::with_capacity(guest_sels.len());
        for sel in guest_sels {
            self.pending_request.remove(&sel);
            if self.local_text.contains_key(&sel) || self.local_pngs.contains_key(&sel) {
                self.owners.insert(sel, ClipboardOwner::Host);
            } else {
                self.owners.remove(&sel);
                releases.push(ClipboardEvent::Release {
                    selection: u32::from(sel),
                });
            }
        }
        releases
    }
}

/// `VD_AGENT_CLIPBOARD_*` data type IDs (`<spice/vd_agent.h>`).
pub const VD_AGENT_CLIPBOARD_NONE: u32 = 0;
pub const VD_AGENT_CLIPBOARD_UTF8_TEXT: u32 = 1;
pub const VD_AGENT_CLIPBOARD_IMAGE_PNG: u32 = 2;
pub const VD_AGENT_CLIPBOARD_IMAGE_BMP: u32 = 3;
pub const VD_AGENT_CLIPBOARD_IMAGE_TIFF: u32 = 4;
pub const VD_AGENT_CLIPBOARD_IMAGE_JPG: u32 = 5;

/// Typed SPICE `VD_AGENT_CLIPBOARD_*` payload format with MIME mapping,
/// preference ordering, and magic-byte validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum VdAgentClipboardFormat {
    Utf8Text = VD_AGENT_CLIPBOARD_UTF8_TEXT,
    ImagePng = VD_AGENT_CLIPBOARD_IMAGE_PNG,
    ImageBmp = VD_AGENT_CLIPBOARD_IMAGE_BMP,
    ImageTiff = VD_AGENT_CLIPBOARD_IMAGE_TIFF,
    ImageJpg = VD_AGENT_CLIPBOARD_IMAGE_JPG,
}

impl VdAgentClipboardFormat {
    /// Preference order when a guest grab offers multiple clipboard formats
    /// (text first, then lossless PNG/BMP/TIFF, then JPEG).
    pub const PREFERRED: [Self; 5] = [
        Self::Utf8Text,
        Self::ImagePng,
        Self::ImageBmp,
        Self::ImageTiff,
        Self::ImageJpg,
    ];

    /// Converts a wire `VD_AGENT_CLIPBOARD_*` type ID into a known format.
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            VD_AGENT_CLIPBOARD_UTF8_TEXT => Some(Self::Utf8Text),
            VD_AGENT_CLIPBOARD_IMAGE_PNG => Some(Self::ImagePng),
            VD_AGENT_CLIPBOARD_IMAGE_BMP => Some(Self::ImageBmp),
            VD_AGENT_CLIPBOARD_IMAGE_TIFF => Some(Self::ImageTiff),
            VD_AGENT_CLIPBOARD_IMAGE_JPG => Some(Self::ImageJpg),
            _ => None,
        }
    }

    /// Returns the wire `VD_AGENT_CLIPBOARD_*` type ID.
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    /// Returns the MIME type corresponding to this SPICE clipboard format.
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Utf8Text => "text/plain;charset=utf-8",
            Self::ImagePng => "image/png",
            Self::ImageBmp => "image/bmp",
            Self::ImageTiff => "image/tiff",
            Self::ImageJpg => "image/jpeg",
        }
    }

    /// Validates that `data` matches the expected header/signature for `self`.
    pub fn matches_magic(self, data: &[u8]) -> bool {
        match self {
            Self::Utf8Text => std::str::from_utf8(data).is_ok(),
            Self::ImagePng => data.starts_with(&PNG_MAGIC),
            Self::ImageBmp => data.starts_with(b"BM") || is_cf_dib_header(data),
            Self::ImageTiff => data.starts_with(b"II*\0") || data.starts_with(b"MM\0*"),
            Self::ImageJpg => data.starts_with(b"\xff\xd8\xff"),
        }
    }

    /// Returns whether this format is bridged to the Wayland/Selkies clipboard
    /// (`UTF-8` directly, `PNG` directly, and `BMP`/`CF_DIB` via pure-Rust PNG
    /// transcoding; `TIFF` and `JPEG` are not offered by Selkies' browser
    /// clipboard API which accepts `image/png`).
    pub const fn is_bridge_supported(self) -> bool {
        matches!(self, Self::Utf8Text | Self::ImagePng | Self::ImageBmp)
    }

    /// Picks the highest-priority known format from a list of wire type IDs.
    pub fn select_preferred(offered: &[u32]) -> Option<Self> {
        Self::PREFERRED
            .into_iter()
            .find(|kind| offered.contains(&kind.as_u32()))
    }
}

/// Returns `true` when `data` begins with a recognized headerless Windows
/// `CF_DIB` (`BITMAPINFOHEADER` / V2 / V3 / V4 / V5) structure.
fn is_cf_dib_header(data: &[u8]) -> bool {
    if data.len() < 40 {
        return false;
    }
    let dib_size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    matches!(dib_size, 40 | 52 | 56 | 108 | 124) && (dib_size as usize) <= data.len()
}

#[inline]
fn is_contiguous_mask(mask: u32) -> bool {
    if mask == 0 {
        return true;
    }
    let shifted = mask >> mask.trailing_zeros();
    (shifted & shifted.wrapping_add(1)) == 0
}

#[inline]
fn extract_masked_u8(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let raw = (pixel & mask) >> shift;
    if max_val == 0xFF {
        raw as u8
    } else {
        ((u64::from(raw) * 255 + u64::from(max_val) / 2) / u64::from(max_val)) as u8
    }
}

fn png_crc32(chunk_type: [u8; 4], data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) -> Result<(), String> {
    let len = u32::try_from(data.len()).map_err(|_| "PNG chunk exceeds u32 length".to_string())?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    out.extend_from_slice(&png_crc32(chunk_type, data).to_be_bytes());
    Ok(())
}

fn encode_filtered_png(
    width: u32,
    height: u32,
    color_type: u8,
    raw_filtered: &[u8],
) -> Result<Vec<u8>, String> {
    let zlib = miniz_oxide::deflate::compress_to_vec_zlib(raw_filtered, 1);
    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&PNG_MAGIC);
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = color_type; // 2 = RGB, 6 = RGBA
    push_png_chunk(&mut png, *b"IHDR", &ihdr)?;
    push_png_chunk(&mut png, *b"IDAT", &zlib)?;
    push_png_chunk(&mut png, *b"IEND", &[])?;
    if png.len() > MAX_CLIPBOARD_PNG_BYTES {
        return Err(format!(
            "transcoded PNG exceeds MAX_CLIPBOARD_PNG_BYTES ({} > {MAX_CLIPBOARD_PNG_BYTES})",
            png.len()
        ));
    }
    Ok(png)
}

/// Hardened, pure-Rust **BMP / Windows `CF_DIB` → PNG** converter for clipboard
/// image passthrough (zero `unsafe`, zero new crates).
///
/// Supports:
/// - Standard 14-byte `BM` file-header BMPs and headerless Windows `CF_DIB`
///   (`BITMAPINFOHEADER` / V2 / V3 / V4 / V5).
/// - 24-bit BGR (`BI_RGB`) and 32-bit BGRA/BGRX (`BI_RGB` and `BI_BITFIELDS`).
/// - Both bottom-up (`height > 0`) and top-down (`height < 0`) row orders.
///
/// Enforces strict dimension (`<= 8192`), total pixel (`<= 16_777_216`),
/// stride, offset, and bitmask checks **before** allocating any pixel buffer.
pub fn bmp_or_dib_to_png(data: &[u8]) -> Result<Vec<u8>, String> {
    let (dib_offset, file_pixel_offset) = if data.starts_with(b"BM") {
        if data.len() < 54 {
            return Err("BMP file shorter than 54-byte minimum header".to_string());
        }
        let off_bits = u32::from_le_bytes([data[10], data[11], data[12], data[13]]) as usize;
        if off_bits < 54 || off_bits > data.len() {
            return Err(format!(
                "invalid BMP bfOffBits {off_bits} for {} B payload",
                data.len()
            ));
        }
        (14usize, Some(off_bits))
    } else {
        if data.len() < 40 {
            return Err("CF_DIB shorter than 40-byte BITMAPINFOHEADER".to_string());
        }
        (0usize, None)
    };

    let dib = &data[dib_offset..];
    let dib_size_u32 = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]);
    if !matches!(dib_size_u32, 40 | 52 | 56 | 108 | 124) {
        return Err(format!("unsupported DIB header size {dib_size_u32}"));
    }
    let dib_size = dib_size_u32 as usize;
    let dib_end = dib_offset
        .checked_add(dib_size)
        .ok_or_else(|| "DIB header offset overflow".to_string())?;
    if dib_end > data.len() {
        return Err("DIB header truncated".to_string());
    }

    let width_i32 = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let height_i32 = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    if width_i32 <= 0 || height_i32 == 0 || height_i32 == i32::MIN {
        return Err(format!("invalid BMP dimensions {width_i32}x{height_i32}"));
    }
    let top_down = height_i32 < 0;
    let width = width_i32 as u32;
    let height = height_i32.unsigned_abs();
    if width > MAX_BMP_DIMENSION || height > MAX_BMP_DIMENSION {
        return Err(format!(
            "BMP dimensions {width}x{height} exceed MAX_BMP_DIMENSION ({MAX_BMP_DIMENSION})"
        ));
    }
    let total_pixels = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| "BMP pixel count overflow".to_string())?;
    if total_pixels > MAX_BMP_PIXELS {
        return Err(format!(
            "BMP pixel count {total_pixels} exceeds MAX_BMP_PIXELS ({MAX_BMP_PIXELS})"
        ));
    }

    let planes = u16::from_le_bytes([dib[12], dib[13]]);
    if planes != 1 {
        return Err(format!("unsupported BMP planes {planes}"));
    }
    let bpp = u16::from_le_bytes([dib[14], dib[15]]);
    if bpp != 24 && bpp != 32 {
        return Err(format!("unsupported BMP bit depth {bpp}"));
    }
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);
    let clr_used = u32::from_le_bytes([dib[32], dib[33], dib[34], dib[35]]) as usize;

    let (masks, min_pixel_offset) = match compression {
        BMP_COMPRESSION_RGB => (None, dib_end),
        BMP_COMPRESSION_BITFIELDS => {
            if bpp != 32 {
                return Err(format!(
                    "BI_BITFIELDS only supported for 32-bpp BMP (got {bpp})"
                ));
            }
            let (mask_slice, after_masks) = if dib_size >= 52 {
                (&dib[40..dib_size], dib_end)
            } else {
                let end = dib_end
                    .checked_add(12)
                    .ok_or_else(|| "BMP bitfields offset overflow".to_string())?;
                if end > data.len() {
                    return Err("truncated BI_BITFIELDS masks".to_string());
                }
                (&data[dib_end..end], end)
            };
            let r_mask =
                u32::from_le_bytes([mask_slice[0], mask_slice[1], mask_slice[2], mask_slice[3]]);
            let g_mask =
                u32::from_le_bytes([mask_slice[4], mask_slice[5], mask_slice[6], mask_slice[7]]);
            let b_mask =
                u32::from_le_bytes([mask_slice[8], mask_slice[9], mask_slice[10], mask_slice[11]]);
            let a_mask = if mask_slice.len() >= 16 {
                u32::from_le_bytes([
                    mask_slice[12],
                    mask_slice[13],
                    mask_slice[14],
                    mask_slice[15],
                ])
            } else {
                0
            };
            if r_mask == 0 || g_mask == 0 || b_mask == 0 {
                return Err("BI_BITFIELDS requires non-zero R/G/B masks".to_string());
            }
            if (r_mask & g_mask) != 0
                || (r_mask & b_mask) != 0
                || (g_mask & b_mask) != 0
                || (a_mask != 0 && (a_mask & (r_mask | g_mask | b_mask)) != 0)
            {
                return Err("overlapping BI_BITFIELDS channel masks".to_string());
            }
            if !is_contiguous_mask(r_mask)
                || !is_contiguous_mask(g_mask)
                || !is_contiguous_mask(b_mask)
                || !is_contiguous_mask(a_mask)
            {
                return Err("non-contiguous BI_BITFIELDS channel mask".to_string());
            }
            (Some((r_mask, g_mask, b_mask, a_mask)), after_masks)
        }
        other => {
            return Err(format!("unsupported BMP compression {other}"));
        }
    };

    let pixel_offset = if let Some(off_bits) = file_pixel_offset {
        if off_bits < min_pixel_offset {
            return Err(format!(
                "BMP bfOffBits ({off_bits}) overlaps DIB/bitfields header ({min_pixel_offset})"
            ));
        }
        off_bits
    } else {
        let palette_bytes = clr_used
            .checked_mul(4)
            .ok_or_else(|| "BMP palette size overflow".to_string())?;
        min_pixel_offset
            .checked_add(palette_bytes)
            .ok_or_else(|| "BMP pixel offset overflow".to_string())?
    };
    if pixel_offset > data.len() {
        return Err("BMP pixel offset exceeds payload length".to_string());
    }

    let bytes_per_pixel = usize::from(bpp / 8);
    let unpadded_row = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or_else(|| "BMP row width overflow".to_string())?;
    let row_stride = unpadded_row
        .checked_add(3)
        .map(|v| v & !3)
        .ok_or_else(|| "BMP row stride overflow".to_string())?;
    let required_pixels = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| "BMP pixel buffer size overflow".to_string())?;
    let pixels = &data[pixel_offset..];
    if pixels.len() < required_pixels {
        return Err(format!(
            "truncated BMP pixel data ({} < {required_pixels})",
            pixels.len()
        ));
    }

    let w = width as usize;
    let h = height as usize;

    if bpp == 24 {
        let png_row_bytes = w
            .checked_mul(3)
            .and_then(|v| v.checked_add(1))
            .ok_or_else(|| "PNG RGB row overflow".to_string())?;
        let raw_len = png_row_bytes
            .checked_mul(h)
            .ok_or_else(|| "PNG RGB buffer overflow".to_string())?;
        let mut raw = vec![0u8; raw_len];
        for (dst_y, dst_row) in raw.chunks_exact_mut(png_row_bytes).enumerate() {
            dst_row[0] = 0; // PNG filter None
            let src_y = if top_down { dst_y } else { h - 1 - dst_y };
            let src_row = &pixels[src_y * row_stride..src_y * row_stride + w * 3];
            let dst_rgb = &mut dst_row[1..];
            for (src_px, dst_px) in src_row
                .as_chunks::<3>()
                .0
                .iter()
                .zip(dst_rgb.as_chunks_mut::<3>().0.iter_mut())
            {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
            }
        }
        return encode_filtered_png(width, height, 2, &raw);
    }

    // 32-bpp (BI_RGB BGRA/BGRX or BI_BITFIELDS): detect whether any pixel has
    // non-zero alpha so opaque Windows CF_DIB BGRX images (all alpha=0x00)
    // encode as crisp 24-bit RGB instead of fully transparent RGBA.
    let has_alpha = match masks {
        None => (0..h).any(|y| {
            let row = &pixels[y * row_stride..y * row_stride + w * 4];
            row.as_chunks::<4>().0.iter().any(|px| px[3] != 0)
        }),
        Some((_, _, _, 0)) => false,
        Some((_, _, _, a_mask)) => (0..h).any(|y| {
            let row = &pixels[y * row_stride..y * row_stride + w * 4];
            row.as_chunks::<4>()
                .0
                .iter()
                .any(|px| (u32::from_le_bytes(*px) & a_mask) != 0)
        }),
    };

    let channels = if has_alpha { 4usize } else { 3usize };
    let color_type = if has_alpha { 6u8 } else { 2u8 };
    let png_row_bytes = w
        .checked_mul(channels)
        .and_then(|v| v.checked_add(1))
        .ok_or_else(|| "PNG row overflow".to_string())?;
    let raw_len = png_row_bytes
        .checked_mul(h)
        .ok_or_else(|| "PNG buffer overflow".to_string())?;
    let mut raw = vec![0u8; raw_len];

    for (dst_y, dst_row) in raw.chunks_exact_mut(png_row_bytes).enumerate() {
        dst_row[0] = 0; // PNG filter None
        let src_y = if top_down { dst_y } else { h - 1 - dst_y };
        let src_row = &pixels[src_y * row_stride..src_y * row_stride + w * 4];
        let dst_pxs = &mut dst_row[1..];
        match masks {
            None => {
                for (src_px, dst_px) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_pxs.chunks_exact_mut(channels))
                {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    if has_alpha {
                        dst_px[3] = src_px[3];
                    }
                }
            }
            Some((r_mask, g_mask, b_mask, a_mask)) => {
                for (src_px, dst_px) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_pxs.chunks_exact_mut(channels))
                {
                    let word = u32::from_le_bytes(*src_px);
                    dst_px[0] = extract_masked_u8(word, r_mask);
                    dst_px[1] = extract_masked_u8(word, g_mask);
                    dst_px[2] = extract_masked_u8(word, b_mask);
                    if has_alpha {
                        dst_px[3] = extract_masked_u8(word, a_mask);
                    }
                }
            }
        }
    }

    encode_filtered_png(width, height, color_type, &raw)
}

/// Adapts host clipboard UTF-8 text line endings to match the guest's advertised
/// `VD_AGENT_CAP_GUEST_LINEEND_LF` / `VD_AGENT_CAP_GUEST_LINEEND_CRLF` capability.
pub fn adapt_host_text_for_guest(text: &str, guest_caps: u32) -> Cow<'_, str> {
    if (guest_caps & VD_AGENT_CAP_GUEST_LINEEND_LF) != 0 && text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else if (guest_caps & VD_AGENT_CAP_GUEST_LINEEND_CRLF) != 0 && text.contains('\n') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\n', "\r\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// Normalizes guest clipboard UTF-8 text line endings (`CRLF -> LF`) for the
/// Linux/Wayland host clipboard when the guest advertises
/// `VD_AGENT_CAP_GUEST_LINEEND_CRLF`.
pub fn normalize_guest_text_to_lf(text: &str, guest_caps: u32) -> Cow<'_, str> {
    if (guest_caps & VD_AGENT_CAP_GUEST_LINEEND_CRLF) != 0 && text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// `VD_AGENT_CLIPBOARD_SELECTION_*` IDs (`<spice/vd_agent.h>`).
pub const VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD: u8 = 0;
pub const VD_AGENT_CLIPBOARD_SELECTION_PRIMARY: u8 = 1;
pub const VD_AGENT_CLIPBOARD_SELECTION_SECONDARY: u8 = 2;

/// `VDAgentMonitorsConfig.flags` bit when explicit `(x, y)` positions are valid.
pub const VD_AGENT_CONFIG_MONITORS_FLAG_USE_POS: u32 = 1 << 0;

/// One monitor slot in `VD_AGENT_MONITORS_CONFIG` (`VDAgentMonConfig`, 20 bytes).
/// A disabled sparse slot has `width == 0 && height == 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VdAgentMonitorConfig {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub x: i32,
    pub y: i32,
}

impl VdAgentMonitorConfig {
    pub const DISABLED: Self = Self {
        width: 0,
        height: 0,
        depth: 0,
        x: 0,
        y: 0,
    };
}

/// Interval between repeated `VD_AGENT_ANNOUNCE_CAPABILITIES(req=true)` frames
/// while guest capabilities are still unknown (handles guests booting after
/// the sidecar attaches to `com.redhat.spice.0`).
pub const CAPS_REANNOUNCE_INTERVAL: Duration = Duration::from_secs(1);

/// Optional clipboard bridge endpoints for [`run_vdagent_session`].
pub struct VdAgentClipboardChannels {
    pub from_wayland: mpsc::Receiver<ClipboardEvent>,
    pub to_wayland: mpsc::Sender<ClipboardEvent>,
    pub sync_gate: Option<std::sync::Arc<ClipboardSyncGate>>,
}

/// Configuration bundle for [`run_vdagent_session`].
pub struct VdAgentSessionConfig {
    pub upload_dir: Option<PathBuf>,
    pub clipboard: Option<VdAgentClipboardChannels>,
    pub monitors_rx: Option<watch::Receiver<Vec<VdAgentMonitorConfig>>>,
    pub automation_hub: Option<std::sync::Arc<crate::automation::FrameSnapshotHub>>,
}

/// `VDAgentFileXferStatusMessage.result` values (`<spice/vd_agent.h>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum FileXferStatus {
    CanSendData = 0,
    Cancelled = 1,
    Error = 2,
    Success = 3,
    NotEnoughSpace = 4,
    SessionLocked = 5,
    VdagentNotConnected = 6,
    Disabled = 7,
}

impl FileXferStatus {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::CanSendData),
            1 => Some(Self::Cancelled),
            2 => Some(Self::Error),
            3 => Some(Self::Success),
            4 => Some(Self::NotEnoughSpace),
            5 => Some(Self::SessionLocked),
            6 => Some(Self::VdagentNotConnected),
            7 => Some(Self::Disabled),
            _ => None,
        }
    }
}

/// Decoded `VDAgentMessage` frame (header + payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdAgentMessage {
    pub protocol: u32,
    pub msg_type: u32,
    pub opaque: u64,
    pub body: Vec<u8>,
}

/// Maximum UTF-8 filename byte length permitted for `VD_AGENT_FILE_XFER_START`.
/// Capped at `200` bytes so Windows `MAX_PATH` (`260` chars) retains ample
/// headroom for `C:\Users\<user>\Desktop\` plus ` (1)` dedup suffixes.
pub const MAX_VDAGENT_FILENAME_BYTES: usize = 200;

/// Maximum extension byte length preserved when truncating an overly long filename.
const MAX_PRESERVED_EXT_BYTES: usize = 32;

/// Splits `(stem, extension)` for extension-preserving truncation, supporting
/// both single extensions (`.pdf`, `.png`) and common `.tar.<ext>` compounds
/// up to [`MAX_PRESERVED_EXT_BYTES`].
fn split_xfer_extension(name: &str) -> (&str, &str) {
    let Some(last_dot) = name.rfind('.') else {
        return (name, "");
    };
    if last_dot == 0 || name.len() - last_dot > MAX_PRESERVED_EXT_BYTES {
        return (name, "");
    }
    let before_last = &name[..last_dot];
    if let Some(prev_dot) = before_last.rfind('.')
        && prev_dot > 0
        && before_last[prev_dot..].eq_ignore_ascii_case(".tar")
        && name.len() - prev_dot <= MAX_PRESERVED_EXT_BYTES
    {
        return name.split_at(prev_dot);
    }
    name.split_at(last_dot)
}

/// Truncates a validated single-component filename to at most `max_bytes` UTF-8
/// bytes on a valid character boundary while preserving its file extension.
pub fn truncate_xfer_filename(raw: &str, max_bytes: usize) -> Option<String> {
    if raw.len() <= max_bytes {
        return Some(raw.to_string());
    }
    let (stem, ext) = split_xfer_extension(raw);
    let max_stem_bytes = max_bytes.checked_sub(ext.len())?;
    let mut end = 0usize;
    for ch in stem.chars() {
        let next = end + ch.len_utf8();
        if next > max_stem_bytes {
            break;
        }
        end = next;
    }
    let cut_stem = if ext.is_empty() {
        stem[..end].trim_end_matches([' ', '.'])
    } else {
        stem[..end].trim_end_matches(' ')
    };
    if cut_stem.is_empty() || cut_stem.starts_with('.') {
        return None;
    }
    Some(format!("{cut_stem}{ext}"))
}

/// Sanitizes a host filename into a safe single-component basename suitable for
/// `[vdagent-file-xfer]`, truncating names over [`MAX_VDAGENT_FILENAME_BYTES`]
/// on a UTF-8 char boundary while preserving the extension.
pub fn sanitize_xfer_filename(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with('.')
        || raw.starts_with(|c: char| c.is_ascii_whitespace())
        || raw == "."
        || raw == ".."
    {
        return None;
    }
    if raw
        .bytes()
        .any(|b| b == 0 || b == b'/' || b == b'\\' || b < 0x20 || b == 0x7f)
    {
        return None;
    }
    truncate_xfer_filename(raw, MAX_VDAGENT_FILENAME_BYTES)
}

/// Builds the UTF-8 `[vdagent-file-xfer]` INI metadata payload for
/// `VD_AGENT_FILE_XFER_START`.
pub fn encode_file_xfer_start(id: u32, filename: &str, size: u64) -> Result<Vec<u8>, String> {
    let safe = sanitize_xfer_filename(filename)
        .ok_or_else(|| format!("rejected unsafe file-xfer filename: {filename:?}"))?;
    let meta = format!("[vdagent-file-xfer]\nname={safe}\nsize={size}\n");
    let mut body = Vec::with_capacity(4 + meta.len() + 1);
    body.extend_from_slice(&id.to_le_bytes());
    body.extend_from_slice(meta.as_bytes());
    body.push(0);
    Ok(body)
}

/// Encodes a `VD_AGENT_FILE_XFER_DATA` message body (`id: u32`, `size: u64`, `data`)
/// per `<spice/vd_agent.h>` (`struct VDAgentFileXferDataMessage`, 12-byte header).
pub fn encode_file_xfer_data(id: u32, chunk: &[u8]) -> Vec<u8> {
    let len = chunk.len() as u64;
    let mut body = Vec::with_capacity(12 + chunk.len());
    body.extend_from_slice(&id.to_le_bytes());
    body.extend_from_slice(&len.to_le_bytes());
    body.extend_from_slice(chunk);
    body
}

/// Encodes a `VD_AGENT_FILE_XFER_STATUS` message body (`id: u32`, `result: u32`).
pub fn encode_file_xfer_status(id: u32, status: FileXferStatus) -> Vec<u8> {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&id.to_le_bytes());
    body.extend_from_slice(&(status as u32).to_le_bytes());
    body
}

/// Decodes a `VD_AGENT_FILE_XFER_STATUS` message body into `(id, status)`.
pub fn decode_file_xfer_status(body: &[u8]) -> Option<(u32, FileXferStatus)> {
    if body.len() < 8 {
        return None;
    }
    let id = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
    let code = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    Some((id, FileXferStatus::from_u32(code)?))
}

/// Encodes a `VD_AGENT_ANNOUNCE_CAPABILITIES` message body.
pub fn encode_announce_capabilities(request: bool, caps: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(8);
    body.extend_from_slice(&(u32::from(request)).to_le_bytes());
    body.extend_from_slice(&caps.to_le_bytes());
    body
}

/// Decodes `VD_AGENT_ANNOUNCE_CAPABILITIES` into `(request, caps0)`.
/// Accepts minimal 4-byte announcements (`caps0 = 0`) as well as standard `>= 8` bytes.
pub fn decode_announce_capabilities(body: &[u8]) -> Option<(bool, u32)> {
    if body.len() < 4 {
        return None;
    }
    let req = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) != 0;
    let caps0 = if body.len() >= 8 {
        u32::from_le_bytes([body[4], body[5], body[6], body[7]])
    } else {
        0
    };
    Some((req, caps0))
}

/// Encodes a `VD_AGENT_MONITORS_CONFIG` payload per `<spice/vd_agent.h>`:
/// `num_of_monitors: u32`, `flags: u32`, then `num_of_monitors` × `VDAgentMonConfig`
/// (`height: u32`, `width: u32`, `depth: u32`, `x: i32`, `y: i32`).
pub fn encode_monitors_config(
    monitors: &[VdAgentMonitorConfig],
    use_pos: bool,
    sparse: bool,
) -> Vec<u8> {
    let list: Vec<VdAgentMonitorConfig> = if sparse {
        monitors.to_vec()
    } else {
        monitors
            .iter()
            .copied()
            .filter(|m| m.width > 0 && m.height > 0)
            .collect()
    };
    let flags = if use_pos {
        VD_AGENT_CONFIG_MONITORS_FLAG_USE_POS
    } else {
        0
    };
    let mut body = Vec::with_capacity(8 + list.len() * 20);
    body.extend_from_slice(&(list.len() as u32).to_le_bytes());
    body.extend_from_slice(&flags.to_le_bytes());
    for m in list {
        // WARNING: SPICE `VDAgentMonConfig` places `height` BEFORE `width`!
        body.extend_from_slice(&m.height.to_le_bytes());
        body.extend_from_slice(&m.width.to_le_bytes());
        body.extend_from_slice(&m.depth.to_le_bytes());
        body.extend_from_slice(&m.x.to_le_bytes());
        body.extend_from_slice(&m.y.to_le_bytes());
    }
    body
}

/// Encodes `VD_AGENT_CLIPBOARD_GRAB` (`[selection,0,0,0]` when `has_selection`,
/// followed by offered `VD_AGENT_CLIPBOARD_*` type IDs).
pub fn encode_clipboard_grab(selection: u8, types: &[u32], has_selection: bool) -> Option<Vec<u8>> {
    if !has_selection && selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
        return None;
    }
    let mut body = Vec::with_capacity(if has_selection { 4 } else { 0 } + types.len() * 4);
    if has_selection {
        body.extend_from_slice(&[selection, 0, 0, 0]);
    }
    for &ty in types {
        body.extend_from_slice(&ty.to_le_bytes());
    }
    Some(body)
}

/// Encodes `VD_AGENT_CLIPBOARD_REQUEST` (`[selection,0,0,0]` when `has_selection`,
/// followed by requested `type: u32`).
pub fn encode_clipboard_request(
    selection: u8,
    data_type: u32,
    has_selection: bool,
) -> Option<Vec<u8>> {
    if !has_selection && selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
        return None;
    }
    let mut body = Vec::with_capacity(if has_selection { 8 } else { 4 });
    if has_selection {
        body.extend_from_slice(&[selection, 0, 0, 0]);
    }
    body.extend_from_slice(&data_type.to_le_bytes());
    Some(body)
}

/// Encodes `VD_AGENT_CLIPBOARD` data (`[selection,0,0,0]` when `has_selection`,
/// followed by `type: u32` and raw payload bytes).
pub fn encode_clipboard_data(
    selection: u8,
    data_type: u32,
    data: &[u8],
    has_selection: bool,
) -> Option<Vec<u8>> {
    if !has_selection && selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
        return None;
    }
    if data.len() > MAX_CLIPBOARD_PNG_BYTES {
        return None;
    }
    let mut body = Vec::with_capacity(if has_selection { 8 } else { 4 } + data.len());
    if has_selection {
        body.extend_from_slice(&[selection, 0, 0, 0]);
    }
    body.extend_from_slice(&data_type.to_le_bytes());
    body.extend_from_slice(data);
    Some(body)
}

/// Encodes `VD_AGENT_CLIPBOARD_RELEASE` (`[selection,0,0,0]` when `has_selection`,
/// else empty 0-byte body for legacy `CLIPBOARD` selection).
pub fn encode_clipboard_release(selection: u8, has_selection: bool) -> Option<Vec<u8>> {
    if !has_selection {
        return (selection == VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD).then(Vec::new);
    }
    Some(vec![selection, 0, 0, 0])
}

fn split_clipboard_selection(body: &[u8], has_selection: bool) -> Option<(u8, &[u8])> {
    if has_selection {
        let sel = *body.first()?;
        if sel > VD_AGENT_CLIPBOARD_SELECTION_SECONDARY {
            return None;
        }
        // Standard wire form is 4 bytes (`[selection, 0, 0, 0]`), but some
        // `spice-vdagent` builds emit a 1-byte `RELEASE` without padding on exit.
        if body.len() >= 4 {
            Some((sel, &body[4..]))
        } else if body.len() == 1 {
            Some((sel, &[]))
        } else {
            None
        }
    } else {
        Some((VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, body))
    }
}

/// Frames a complete `VDAgentMessage` into one or more `<= 2048 B`
/// `VDIChunkHeader` segments ready to write onto `com.redhat.spice.0`.
pub fn frame_vdi_message(port: u32, msg_type: u32, opaque: u64, body: &[u8]) -> Vec<u8> {
    let body_len = body.len() as u32;
    let total_msg_len = 20usize + body.len();
    let mut raw = Vec::with_capacity(total_msg_len);
    raw.extend_from_slice(&VD_AGENT_PROTOCOL.to_le_bytes());
    raw.extend_from_slice(&msg_type.to_le_bytes());
    raw.extend_from_slice(&opaque.to_le_bytes());
    raw.extend_from_slice(&body_len.to_le_bytes());
    raw.extend_from_slice(body);

    let chunk_count = total_msg_len.div_ceil(VDI_MAX_CHUNK_BYTES);
    let mut framed = Vec::with_capacity(total_msg_len + chunk_count * 8);
    let mut pos = 0usize;
    while pos < raw.len() {
        let end = (pos + VDI_MAX_CHUNK_BYTES).min(raw.len());
        let seg = &raw[pos..end];
        framed.extend_from_slice(&port.to_le_bytes());
        framed.extend_from_slice(&(seg.len() as u32).to_le_bytes());
        framed.extend_from_slice(seg);
        pos = end;
    }
    framed
}

/// Zero-allocation, cancel-safe streaming `VDIChunkHeader` decoder.
///
/// Guest `spice-vdagentd` may place an entire multi-kilobyte `VDAgentMessage`
/// (e.g. a 50 KiB PNG clipboard payload) inside a single `VDIChunkHeader`
/// rather than splitting at 2048 B. This decoder buffers only the 8-byte
/// header and streams payload slices directly to [`VdiMessageReassembler`],
/// which enforces the `16 MiB` anti-OOM cap + oversize skip mode.
#[derive(Debug, Default)]
struct VdiChunkStreamDecoder {
    hdr_buf: [u8; 8],
    hdr_len: usize,
    active_chunk: Option<(u32, usize)>,
}

impl VdiChunkStreamDecoder {
    fn push_bytes<F>(&mut self, mut data: &[u8], mut on_segment: F) -> Result<(), String>
    where
        F: FnMut(u32, &[u8]) -> Result<(), String>,
    {
        while !data.is_empty() {
            if let Some((port, ref mut remaining)) = self.active_chunk {
                let take = data.len().min(*remaining);
                let seg = &data[..take];
                *remaining -= take;
                let done = *remaining == 0;
                if done {
                    self.active_chunk = None;
                }
                on_segment(port, seg)?;
                data = &data[take..];
            } else {
                let need = 8 - self.hdr_len;
                let take = data.len().min(need);
                self.hdr_buf[self.hdr_len..self.hdr_len + take].copy_from_slice(&data[..take]);
                self.hdr_len += take;
                data = &data[take..];
                if self.hdr_len == 8 {
                    let port = u32::from_le_bytes([
                        self.hdr_buf[0],
                        self.hdr_buf[1],
                        self.hdr_buf[2],
                        self.hdr_buf[3],
                    ]);
                    let size_u32 = u32::from_le_bytes([
                        self.hdr_buf[4],
                        self.hdr_buf[5],
                        self.hdr_buf[6],
                        self.hdr_buf[7],
                    ]);
                    self.hdr_len = 0;
                    if port != VDP_CLIENT_PORT && port != VDP_SERVER_PORT {
                        return Err(format!("invalid VDIChunkHeader port {port}"));
                    }
                    let size = usize::try_from(size_u32)
                        .map_err(|_| "VDIChunkHeader size exceeds host usize".to_string())?;
                    if size > 0 {
                        self.active_chunk = Some((port, size));
                    }
                }
            }
        }
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.hdr_len == 0 && self.active_chunk.is_none()
    }
}

/// Stateful, anti-OOM reassembler for incoming `VDIChunkHeader` → `VDAgentMessage`
/// frames from the guest `vdagent`. Enforces [`MAX_REASSEMBLY_BYTES`] BEFORE
/// allocating any message payload, draining oversize messages without losing
/// stream synchronization.
#[derive(Debug, Default)]
pub struct VdiMessageReassembler {
    buf: Vec<u8>,
    expected_total: Option<usize>,
    discard_remaining: usize,
}

impl VdiMessageReassembler {
    /// Feeds one `VDIChunkHeader` payload segment and returns any completed
    /// [`VdAgentMessage`]s. Oversize messages (`> MAX_REASSEMBLY_BYTES`) are
    /// drained & skipped cleanly while preserving stream framing.
    pub fn push_chunk(&mut self, mut payload: &[u8]) -> Result<Vec<VdAgentMessage>, String> {
        let mut out = Vec::new();
        while !payload.is_empty() {
            if self.discard_remaining > 0 {
                let drop_now = payload.len().min(self.discard_remaining);
                self.discard_remaining -= drop_now;
                payload = &payload[drop_now..];
                continue;
            }
            // Drain any already-complete messages before checking reassembly
            // capacity so back-to-back messages in a single stream never trip
            // the ceiling prematurely.
            self.drain_complete(&mut out)?;

            let max_chunk = (MAX_REASSEMBLY_BYTES + 20).saturating_sub(self.buf.len());
            if max_chunk == 0 {
                self.buf.clear();
                self.buf.shrink_to(REASSEMBLY_SHRINK_THRESHOLD);
                self.expected_total = None;
                return Err("incoming VDAgentMessage exceeds MAX_REASSEMBLY_BYTES".to_string());
            }
            let take = payload.len().min(max_chunk);
            self.buf.extend_from_slice(&payload[..take]);
            payload = &payload[take..];

            self.drain_complete(&mut out)?;
        }
        if self.buf.is_empty() && self.buf.capacity() > REASSEMBLY_SHRINK_THRESHOLD {
            self.buf.shrink_to(REASSEMBLY_SHRINK_THRESHOLD);
        }
        Ok(out)
    }

    fn drain_complete(&mut self, out: &mut Vec<VdAgentMessage>) -> Result<(), String> {
        loop {
            if self.expected_total.is_none() {
                if self.buf.len() < 20 {
                    break;
                }
                let protocol =
                    u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
                if protocol != VD_AGENT_PROTOCOL {
                    self.buf.clear();
                    self.buf.shrink_to(REASSEMBLY_SHRINK_THRESHOLD);
                    return Err(format!(
                        "invalid VDAgentMessage protocol version {protocol}"
                    ));
                }
                let msg_type =
                    u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
                let body_len_u32 =
                    u32::from_le_bytes([self.buf[16], self.buf[17], self.buf[18], self.buf[19]]);
                let body_len = usize::try_from(body_len_u32)
                    .map_err(|_| "VDAgentMessage body length exceeds host usize".to_string())?;
                let cap = if msg_type == VD_AGENT_CLIPBOARD {
                    MAX_REASSEMBLY_BYTES
                } else {
                    MAX_CONTROL_MESSAGE_BYTES
                };
                if body_len > cap {
                    warn!(
                        msg_type,
                        body_len,
                        cap,
                        "dropping oversized incoming VDAgentMessage without disconnecting"
                    );
                    let already_buffered = self.buf.len() - 20;
                    if already_buffered >= body_len {
                        self.buf.drain(..20 + body_len);
                        continue;
                    }
                    self.discard_remaining = body_len - already_buffered;
                    self.buf.clear();
                    break;
                }
                let total = 20usize
                    .checked_add(body_len)
                    .ok_or_else(|| "VDAgentMessage total length overflow".to_string())?;
                self.expected_total = Some(total);
            }
            let total = self.expected_total.unwrap();
            if self.buf.len() < total {
                break;
            }
            let protocol = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
            let msg_type = u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
            let opaque = u64::from_le_bytes([
                self.buf[8],
                self.buf[9],
                self.buf[10],
                self.buf[11],
                self.buf[12],
                self.buf[13],
                self.buf[14],
                self.buf[15],
            ]);
            let body = self.buf[20..total].to_vec();
            self.buf.drain(..total);
            self.expected_total = None;
            out.push(VdAgentMessage {
                protocol,
                msg_type,
                opaque,
                body,
            });
        }
        Ok(())
    }

    fn is_empty(&self) -> bool {
        self.buf.is_empty() && self.discard_remaining == 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardOwner {
    None,
    Host,
    Guest,
}

#[derive(Debug, Default)]
pub struct VdAgentClipboardState {
    owners: HashMap<u8, ClipboardOwner>,
    local_text: HashMap<u8, String>,
    local_pngs: HashMap<u8, Vec<u8>>,
    /// Outstanding `VD_AGENT_CLIPBOARD_REQUEST` format per selection so stale
    /// replies from an earlier guest grab never discard a newer copy.
    pending_request: HashMap<u8, u32>,
}

impl VdAgentClipboardState {
    fn handle_wayland_event(
        &mut self,
        ev: ClipboardEvent,
        has_selection: bool,
        emit_to_guest: bool,
    ) -> Option<(u32, Vec<u8>)> {
        match ev {
            ClipboardEvent::Grab { selection, text } => {
                let sel = u8::try_from(selection).ok()?;
                if sel > VD_AGENT_CLIPBOARD_SELECTION_SECONDARY {
                    return None;
                }
                debug!(
                    selection = sel,
                    bytes = text.len(),
                    emit_to_guest,
                    "vdagent host->guest text Grab"
                );
                self.owners.insert(sel, ClipboardOwner::Host);
                self.local_pngs.remove(&sel);
                self.local_text.insert(sel, text);
                if !emit_to_guest {
                    return None;
                }
                encode_clipboard_grab(sel, &[VD_AGENT_CLIPBOARD_UTF8_TEXT], has_selection)
                    .map(|b| (VD_AGENT_CLIPBOARD_GRAB, b))
            }
            ClipboardEvent::GrabPng { selection, png } => {
                if png.len() > MAX_CLIPBOARD_PNG_BYTES {
                    return None;
                }
                let sel = u8::try_from(selection).ok()?;
                if sel > VD_AGENT_CLIPBOARD_SELECTION_SECONDARY {
                    return None;
                }
                debug!(
                    selection = sel,
                    bytes = png.len(),
                    emit_to_guest,
                    "vdagent host->guest PNG Grab"
                );
                self.owners.insert(sel, ClipboardOwner::Host);
                self.local_text.remove(&sel);
                self.local_pngs.insert(sel, png);
                if !emit_to_guest {
                    return None;
                }
                encode_clipboard_grab(sel, &[VD_AGENT_CLIPBOARD_IMAGE_PNG], has_selection)
                    .map(|b| (VD_AGENT_CLIPBOARD_GRAB, b))
            }
            ClipboardEvent::Release { selection } => {
                let sel = u8::try_from(selection).ok()?;
                if self.owners.get(&sel).copied() != Some(ClipboardOwner::Host) {
                    return None;
                }
                debug!(
                    selection = sel,
                    emit_to_guest, "vdagent host->guest Release"
                );
                self.owners.insert(sel, ClipboardOwner::None);
                self.local_text.remove(&sel);
                self.local_pngs.remove(&sel);
                if !emit_to_guest {
                    return None;
                }
                encode_clipboard_release(sel, has_selection)
                    .map(|b| (VD_AGENT_CLIPBOARD_RELEASE, b))
            }
        }
    }

    /// Clears stale guest ownership on guest agent reconnect/restart and
    /// returns `VD_AGENT_CLIPBOARD_GRAB` frames for any cached host selections.
    fn reannounce_host_grabs(&mut self, has_selection: bool) -> Vec<(u32, Vec<u8>)> {
        self.owners
            .retain(|_, owner| *owner == ClipboardOwner::Host);
        let mut out = Vec::new();
        for &sel in self.owners.keys() {
            let ty = if self.local_text.contains_key(&sel) {
                VD_AGENT_CLIPBOARD_UTF8_TEXT
            } else if self.local_pngs.contains_key(&sel) {
                VD_AGENT_CLIPBOARD_IMAGE_PNG
            } else {
                continue;
            };
            if let Some(body) = encode_clipboard_grab(sel, &[ty], has_selection) {
                out.push((VD_AGENT_CLIPBOARD_GRAB, body));
            }
        }
        out
    }

    fn handle_guest_grab(&mut self, body: &[u8], has_selection: bool) -> Option<(u32, Vec<u8>)> {
        let (sel, rest) = split_clipboard_selection(body, has_selection)?;
        if rest.len() > 4 * 16 {
            return None;
        }
        let mut offered = Vec::with_capacity(rest.len() / 4);
        let mut off = 0usize;
        while off + 4 <= rest.len() {
            offered.push(u32::from_le_bytes([
                rest[off],
                rest[off + 1],
                rest[off + 2],
                rest[off + 3],
            ]));
            off += 4;
        }
        self.owners.insert(sel, ClipboardOwner::Guest);
        self.local_text.remove(&sel);
        self.local_pngs.remove(&sel);
        let chosen = if offered.contains(&VD_AGENT_CLIPBOARD_UTF8_TEXT) {
            VD_AGENT_CLIPBOARD_UTF8_TEXT
        } else if offered.contains(&VD_AGENT_CLIPBOARD_IMAGE_PNG) {
            VD_AGENT_CLIPBOARD_IMAGE_PNG
        } else if offered.contains(&VD_AGENT_CLIPBOARD_IMAGE_BMP) {
            VD_AGENT_CLIPBOARD_IMAGE_BMP
        } else {
            if let Some(other) = VdAgentClipboardFormat::select_preferred(&offered) {
                debug!(
                    selection = sel,
                    format = ?other,
                    mime = other.mime(),
                    "guest clipboard grab only offered unsupported image format; skipping Wayland bridge request"
                );
            }
            self.pending_request.remove(&sel);
            return None;
        };
        self.pending_request.insert(sel, chosen);
        encode_clipboard_request(sel, chosen, has_selection)
            .map(|b| (VD_AGENT_CLIPBOARD_REQUEST, b))
    }

    fn handle_guest_request(
        &self,
        body: &[u8],
        has_selection: bool,
        guest_caps: u32,
    ) -> Option<(u32, Vec<u8>)> {
        let (sel, rest) = split_clipboard_selection(body, has_selection)?;
        if rest.len() < 4 {
            return None;
        }
        let req_type = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if self.owners.get(&sel).copied() == Some(ClipboardOwner::Host) {
            match req_type {
                VD_AGENT_CLIPBOARD_UTF8_TEXT => {
                    if let Some(text) = self.local_text.get(&sel) {
                        let adapted = adapt_host_text_for_guest(text, guest_caps);
                        return encode_clipboard_data(
                            sel,
                            VD_AGENT_CLIPBOARD_UTF8_TEXT,
                            adapted.as_bytes(),
                            has_selection,
                        )
                        .map(|b| (VD_AGENT_CLIPBOARD, b));
                    }
                }
                VD_AGENT_CLIPBOARD_IMAGE_PNG => {
                    if let Some(png) = self.local_pngs.get(&sel) {
                        return encode_clipboard_data(
                            sel,
                            VD_AGENT_CLIPBOARD_IMAGE_PNG,
                            png,
                            has_selection,
                        )
                        .map(|b| (VD_AGENT_CLIPBOARD, b));
                    }
                }
                _ => {}
            }
        }
        encode_clipboard_data(sel, VD_AGENT_CLIPBOARD_NONE, &[], has_selection)
            .map(|b| (VD_AGENT_CLIPBOARD, b))
    }

    fn handle_guest_data(
        &mut self,
        body: &[u8],
        has_selection: bool,
        guest_caps: u32,
    ) -> Option<ClipboardEvent> {
        let (sel, rest) = split_clipboard_selection(body, has_selection)?;
        if rest.len() < 4 || self.owners.get(&sel).copied() != Some(ClipboardOwner::Guest) {
            return None;
        }
        let data_type = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
        let payload = &rest[4..];
        if let Some(&expected) = self.pending_request.get(&sel)
            && data_type != expected
        {
            // Stale answer for an earlier grab (or NONE): keep `pending_request`
            // alive so the latest grab's real reply is still accepted.
            if data_type == VD_AGENT_CLIPBOARD_NONE {
                return Some(ClipboardEvent::Release {
                    selection: u32::from(sel),
                });
            }
            return None;
        }
        self.pending_request.remove(&sel);
        if payload.len() > MAX_CLIPBOARD_PNG_BYTES {
            return None;
        }
        match data_type {
            VD_AGENT_CLIPBOARD_UTF8_TEXT => {
                // Trim optional trailing NUL emitted by some Windows vdagent builds.
                let trimmed = payload.strip_suffix(&[0]).unwrap_or(payload);
                if trimmed.len() > MAX_CLIPBOARD_TEXT_BYTES {
                    warn!(
                        bytes = trimmed.len(),
                        cap = MAX_CLIPBOARD_TEXT_BYTES,
                        "discarding oversized guest vdagent UTF-8 clipboard payload"
                    );
                    return None;
                }
                let raw_text = String::from_utf8_lossy(trimmed);
                let text = normalize_guest_text_to_lf(&raw_text, guest_caps).into_owned();
                debug!(
                    selection = sel,
                    bytes = text.len(),
                    "vdagent guest->host text clipboard data"
                );
                self.local_pngs.remove(&sel);
                self.local_text.insert(sel, text.clone());
                Some(ClipboardEvent::Grab {
                    selection: u32::from(sel),
                    text,
                })
            }
            VD_AGENT_CLIPBOARD_IMAGE_PNG
                if VdAgentClipboardFormat::ImagePng.matches_magic(payload) =>
            {
                debug!(
                    selection = sel,
                    bytes = payload.len(),
                    "vdagent guest->host PNG clipboard data"
                );
                let png = payload.to_vec();
                self.local_text.remove(&sel);
                self.local_pngs.insert(sel, png.clone());
                Some(ClipboardEvent::GrabPng {
                    selection: u32::from(sel),
                    png,
                })
            }
            VD_AGENT_CLIPBOARD_IMAGE_BMP => match bmp_or_dib_to_png(payload) {
                Ok(png) => {
                    debug!(
                        selection = sel,
                        bmp_bytes = payload.len(),
                        png_bytes = png.len(),
                        "vdagent guest->host BMP/CF_DIB transcoded to PNG"
                    );
                    self.local_text.remove(&sel);
                    self.local_pngs.insert(sel, png.clone());
                    Some(ClipboardEvent::GrabPng {
                        selection: u32::from(sel),
                        png,
                    })
                }
                Err(reason) => {
                    warn!(
                        selection = sel,
                        bytes = payload.len(),
                        %reason,
                        "discarding invalid guest vdagent BMP/CF_DIB clipboard payload"
                    );
                    None
                }
            },
            _ => None,
        }
    }

    fn handle_guest_release(&mut self, body: &[u8], has_selection: bool) -> Option<ClipboardEvent> {
        let (sel, _) = split_clipboard_selection(body, has_selection)?;
        if self.owners.get(&sel).copied() != Some(ClipboardOwner::Guest) {
            return None;
        }
        debug!(selection = sel, "vdagent guest->host Release");
        self.owners.insert(sel, ClipboardOwner::None);
        self.local_text.remove(&sel);
        self.local_pngs.remove(&sel);
        self.pending_request.remove(&sel);
        Some(ClipboardEvent::Release {
            selection: u32::from(sel),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    mtime_ns: u128,
    size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferPhase {
    AwaitingCanSend,
    Streaming,
    AwaitingSuccess,
}

/// Bytes of `VD_AGENT_FILE_XFER_DATA` sent before probing a Linux guest
/// (`VD_AGENT_CAP_CLIPBOARD_SELECTION`) via `SECONDARY` clipboard request so
/// `spice-vdagentd` cannot buffer unbounded file data in guest RAM and host
/// clipboard grabs stay responsive during large uploads.
const FILE_XFER_BACKPRESSURE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FILE_XFER_BACKPRESSURE_PINGS: u8 = 2;
const FILE_XFER_BACKPRESSURE_FALLBACK: Duration = Duration::from_secs(10);

struct ActiveTransfer {
    id: u32,
    filename: String,
    stamp: FileStamp,
    file: File,
    total_size: u64,
    sent_bytes: u64,
    phase: TransferPhase,
    last_activity: Instant,
    chunk_buf: Vec<u8>,
    backpressure_enabled: bool,
    backpressure_since: u64,
    backpressure_out: u8,
    backpressure_wait_since: Option<Instant>,
}

const VDAGENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

async fn send_vdi_msg(stream: &mut UnixStream, msg_type: u32, body: &[u8]) -> Result<(), String> {
    let framed = frame_vdi_message(VDP_CLIENT_PORT, msg_type, 0, body);
    match tokio::time::timeout(VDAGENT_WRITE_TIMEOUT, stream.write_all(&framed)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(format!("vdagent stream write: {err}")),
        Err(_) => Err("vdagent stream write timed out".to_string()),
    }
}

/// Opens a regular file safely with `O_NOFOLLOW | O_CLOEXEC` and returns the
/// opened [`std::fs::File`] and its [`FileStamp`] computed from the opened
/// descriptor (preventing symlink TOCTOU).
fn open_regular_nofollow(path: &Path) -> Option<(std::fs::File, FileStamp)> {
    let fd = rustix_open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((
        file,
        FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime_ns,
            size: meta.len(),
        },
    ))
}

/// Scans `upload_dir` for newly landed regular files (ignoring dotfiles,
/// `.selkies-upload-*.part` staging files, symlinks, and subdirectories),
/// prunes deleted filenames from `delivered`, and returns up to
/// [`MAX_SCAN_CANDIDATES`] entries not yet delivered or in flight.
fn scan_new_uploads(
    upload_dir: &Path,
    delivered: &mut HashMap<String, FileStamp>,
    in_flight_names: &HashSet<String>,
) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(upload_dir) else {
        return Vec::new();
    };
    let mut present_names = HashSet::new();
    let mut pending = Vec::new();
    for entry in entries.flatten() {
        let os_name = entry.file_name();
        let Some(name_str) = os_name.to_str() else {
            continue;
        };
        let Some(safe_name) = sanitize_xfer_filename(name_str) else {
            continue;
        };
        present_names.insert(safe_name.clone());
        if in_flight_names.contains(&safe_name) || pending.len() >= MAX_SCAN_CANDIDATES {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let stamp = FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            mtime_ns,
            size: meta.len(),
        };
        if delivered.get(&safe_name) == Some(&stamp) {
            continue;
        }
        pending.push((safe_name, path));
    }
    delivered.retain(|name, _| present_names.contains(name));
    pending.sort_by(|a, b| a.0.cmp(&b.0));
    pending
}

async fn recv_wayland_clipboard(
    clipboard: &mut Option<VdAgentClipboardChannels>,
) -> Option<ClipboardEvent> {
    match clipboard.as_mut() {
        Some(ch) => ch.from_wayland.recv().await,
        None => std::future::pending().await,
    }
}

async fn wait_monitors_changed(rx: &mut Option<watch::Receiver<Vec<VdAgentMonitorConfig>>>) {
    match rx.as_mut() {
        Some(rx) => {
            if rx.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(tokio::time::Instant::from_std(d)).await,
        None => std::future::pending().await,
    }
}

fn record_delivered(
    delivered: &mut HashMap<String, FileStamp>,
    order: &mut VecDeque<String>,
    filename: String,
    stamp: FileStamp,
) {
    if !delivered.contains_key(&filename) {
        while delivered.len() >= MAX_DELIVERED_ENTRIES {
            let Some(oldest) = order.pop_front() else {
                break;
            };
            delivered.remove(&oldest);
        }
        order.push_back(filename.clone());
    }
    delivered.insert(filename, stamp);
}

/// Runs the unified `com.redhat.spice.0` SPICE `vdagent` bridge (`CLIPBOARD`
/// UTF-8 + PNG up to 16 MiB, `FILE_XFER` streaming upload, and
/// `MONITORS_CONFIG` dynamic resize) over a handed-over
/// `org.qemu.Display1.Chardev` Unix stream until `shutdown` or peer EOF.
pub async fn run_vdagent_session(
    stream: UnixStream,
    mut cfg: VdAgentSessionConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut clip_state = VdAgentClipboardState::default();
    run_vdagent_session_reusable(
        stream,
        &mut cfg,
        &mut clip_state,
        CAPS_REANNOUNCE_INTERVAL,
        &mut shutdown,
    )
    .await
}

/// Reusable variant of [`run_vdagent_session`] that borrows `cfg` and
/// `clip_state` across `com.redhat.spice.0` stream reconnects so host
/// clipboard channels and cached host-owned selections survive guest reboots
/// and `vdagent-win` restarts seamlessly.
pub async fn run_vdagent_session_reusable(
    mut stream: UnixStream,
    cfg: &mut VdAgentSessionConfig,
    clip_state: &mut VdAgentClipboardState,
    caps_reannounce_interval: Duration,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    info!(
        file_xfer = cfg.upload_dir.is_some(),
        clipboard = cfg.clipboard.is_some(),
        monitors = cfg.monitors_rx.is_some(),
        "unified vdagent session started on com.redhat.spice.0"
    );

    let host_caps = host_vdagent_caps(cfg.clipboard.is_some());
    let caps_body = encode_announce_capabilities(true, host_caps);
    send_vdi_msg(&mut stream, VD_AGENT_ANNOUNCE_CAPABILITIES, &caps_body).await?;

    let mut chunk_decoder = VdiChunkStreamDecoder::default();
    let mut reassembler = VdiMessageReassembler::default();
    let mut rx_buf = [0u8; 4096];
    let mut guest_caps: u32 = 0;
    let mut guest_caps_known = false;
    let mut delivered: HashMap<String, FileStamp> = HashMap::new();
    let mut delivered_order: VecDeque<String> = VecDeque::new();
    let mut active: HashMap<u32, ActiveTransfer> = HashMap::new();
    let mut next_id: u32 = 1;
    let mut last_sent_monitors: Vec<VdAgentMonitorConfig> = Vec::new();
    let mut pending_monitors: Option<Vec<VdAgentMonitorConfig>> = None;
    let mut monitors_deadline: Option<Instant> = None;

    let mut poll_tick = tokio::time::interval(WATCH_POLL_INTERVAL);
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut caps_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + caps_reannounce_interval,
        caps_reannounce_interval,
    );
    caps_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let now = Instant::now();
        let expired_ids: Vec<u32> = active
            .values()
            .filter(|t| {
                t.phase != TransferPhase::Streaming
                    && now.saturating_duration_since(t.last_activity) >= XFER_STALL_TIMEOUT
            })
            .map(|t| t.id)
            .collect();
        for id in expired_ids {
            if let Some(xfer) = active.remove(&id) {
                warn!(
                    id,
                    filename = %xfer.filename,
                    phase = ?xfer.phase,
                    "vdagent file-xfer timed out waiting for guest status; cancelling"
                );
                record_delivered(
                    &mut delivered,
                    &mut delivered_order,
                    xfer.filename,
                    xfer.stamp,
                );
                let cancel = encode_file_xfer_status(id, FileXferStatus::Cancelled);
                let _ = send_vdi_msg(&mut stream, VD_AGENT_FILE_XFER_STATUS, &cancel).await;
            }
        }

        let has_selection = (guest_caps & VD_AGENT_CAP_CLIPBOARD_SELECTION) != 0;

        // Prioritize any queued host clipboard events BEFORE sending the next
        // file-xfer chunk so a fresh host copy never stalls behind a file upload.
        if let Some(ch) = cfg.clipboard.as_mut() {
            while let Ok(ev) = ch.from_wayland.try_recv() {
                let send_res = if let Some((mt, body)) =
                    clip_state.handle_wayland_event(ev, has_selection, guest_caps_known)
                {
                    send_vdi_msg(&mut stream, mt, &body).await
                } else {
                    Ok(())
                };
                if let Some(gate) = ch.sync_gate.as_ref() {
                    gate.note_grab_flushed();
                }
                send_res?;
            }
        }

        // Release any backpressure-paused transfer whose guest did not answer
        // the `SECONDARY` probe within `FILE_XFER_BACKPRESSURE_FALLBACK`.
        for xfer in active.values_mut() {
            if xfer.backpressure_out >= MAX_FILE_XFER_BACKPRESSURE_PINGS
                && xfer.backpressure_wait_since.is_some_and(|at| {
                    now.saturating_duration_since(at) >= FILE_XFER_BACKPRESSURE_FALLBACK
                })
            {
                xfer.backpressure_enabled = false;
                xfer.backpressure_out = 0;
                xfer.backpressure_wait_since = None;
            }
        }

        // Stream one bounded chunk per active `Streaming` transfer that is not
        // paused on Linux `spice-vdagentd` `SECONDARY` backpressure so clipboard
        // and monitor messages interleave cleanly between 64 KiB chunks.
        let streaming_ids: Vec<u32> = active
            .values()
            .filter(|t| {
                t.phase == TransferPhase::Streaming
                    && (!t.backpressure_enabled
                        || t.backpressure_out < MAX_FILE_XFER_BACKPRESSURE_PINGS)
            })
            .map(|t| t.id)
            .collect();
        for id in streaming_ids {
            let mut finished_sending = false;
            let mut cancel_reason: Option<String> = None;
            let mut send_backpressure_probe = false;
            let data_body = if let Some(xfer) = active.get_mut(&id) {
                if xfer.total_size == 0 {
                    finished_sending = true;
                    xfer.last_activity = Instant::now();
                    Some(encode_file_xfer_data(id, &[]))
                } else {
                    let remaining = xfer.total_size.saturating_sub(xfer.sent_bytes);
                    let to_read = (remaining as usize).min(xfer.chunk_buf.len());
                    match xfer.file.read(&mut xfer.chunk_buf[..to_read]).await {
                        Ok(0) => {
                            cancel_reason = Some("premature EOF before advertised size".into());
                            None
                        }
                        Ok(n) => {
                            xfer.sent_bytes = xfer.sent_bytes.saturating_add(n as u64);
                            xfer.last_activity = Instant::now();
                            if xfer.backpressure_enabled && xfer.sent_bytes < xfer.total_size {
                                xfer.backpressure_since =
                                    xfer.backpressure_since.saturating_add(n as u64);
                                if xfer.backpressure_since >= FILE_XFER_BACKPRESSURE_BYTES {
                                    xfer.backpressure_since = 0;
                                    xfer.backpressure_out = xfer.backpressure_out.saturating_add(1);
                                    if xfer.backpressure_out >= MAX_FILE_XFER_BACKPRESSURE_PINGS {
                                        xfer.backpressure_wait_since = Some(Instant::now());
                                    }
                                    send_backpressure_probe = true;
                                }
                            }
                            if xfer.sent_bytes >= xfer.total_size {
                                finished_sending = true;
                            }
                            Some(encode_file_xfer_data(id, &xfer.chunk_buf[..n]))
                        }
                        Err(err) => {
                            cancel_reason = Some(err.to_string());
                            None
                        }
                    }
                }
            } else {
                None
            };

            if let Some(reason) = cancel_reason {
                warn!(id, reason = %reason, "vdagent file-xfer aborted during read");
                let cancel = encode_file_xfer_status(id, FileXferStatus::Cancelled);
                let _ = send_vdi_msg(&mut stream, VD_AGENT_FILE_XFER_STATUS, &cancel).await;
                active.remove(&id);
                continue;
            }
            if let Some(body) = data_body {
                send_vdi_msg(&mut stream, VD_AGENT_FILE_XFER_DATA, &body).await?;
            }
            if send_backpressure_probe
                && let Some(probe) = encode_clipboard_request(
                    VD_AGENT_CLIPBOARD_SELECTION_SECONDARY,
                    VD_AGENT_CLIPBOARD_UTF8_TEXT,
                    true,
                )
            {
                send_vdi_msg(&mut stream, VD_AGENT_CLIPBOARD_REQUEST, &probe).await?;
            }
            if finished_sending && let Some(xfer) = active.get_mut(&id) {
                xfer.phase = TransferPhase::AwaitingSuccess;
                xfer.last_activity = Instant::now();
            }
        }

        let has_streaming = active.values().any(|t| {
            t.phase == TransferPhase::Streaming
                && (!t.backpressure_enabled
                    || t.backpressure_out < MAX_FILE_XFER_BACKPRESSURE_PINGS)
        });

        tokio::select! {
            biased;
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    return Ok(());
                }
            }
            read_res = stream.read(&mut rx_buf) => {
                let n = read_res.map_err(|err| format!("vdagent stream read: {err}"))?;
                if n == 0 {
                    // Release any guest-owned clipboard selections so a pre-reboot
                    // guest copy never lingers on the host after disconnect/reset.
                    if let Some(ch) = cfg.clipboard.as_ref() {
                        for ev in clip_state.clear_guest_owners() {
                            if let Some(hub) = cfg.automation_hub.as_ref() {
                                hub.record_guest_clipboard(&ev);
                            }
                            let _ = ch.to_wayland.try_send(ev);
                        }
                    }
                    if !chunk_decoder.is_empty() || !reassembler.is_empty() {
                        return Err("vdagent stream EOF mid-frame".to_string());
                    }
                    debug!("vdagent stream closed by peer");
                    return Ok(());
                }
                let mut incoming_msgs = Vec::new();
                chunk_decoder.push_bytes(&rx_buf[..n], |port, seg| {
                    if port == VDP_CLIENT_PORT {
                        incoming_msgs.extend(reassembler.push_chunk(seg)?);
                    }
                    Ok(())
                })?;
                for msg in incoming_msgs {
                    if msg.protocol != VD_AGENT_PROTOCOL {
                        continue;
                    }
                        match msg.msg_type {
                            VD_AGENT_ANNOUNCE_CAPABILITIES => {
                                if let Some((req, caps)) = decode_announce_capabilities(&msg.body) {
                                    let first_caps = !guest_caps_known;
                                    guest_caps = caps;
                                    guest_caps_known = true;
                                    if req {
                                        let reply = encode_announce_capabilities(false, host_caps);
                                        send_vdi_msg(&mut stream, VD_AGENT_ANNOUNCE_CAPABILITIES, &reply).await?;
                                        last_sent_monitors.clear();
                                        // Guest agent restarted in-place: release any stale guest-owned
                                        // clipboard selections before re-announcing host grabs.
                                        if let Some(ch) = cfg.clipboard.as_ref() {
                                            for ev in clip_state.clear_guest_owners() {
                                                if let Some(hub) = cfg.automation_hub.as_ref() {
                                                    hub.record_guest_clipboard(&ev);
                                                }
                                                let _ = ch.to_wayland.try_send(ev);
                                            }
                                        }
                                    }
                                    if cfg.clipboard.is_some()
                                        && (guest_caps & VD_AGENT_CAP_MAX_CLIPBOARD) != 0
                                    {
                                        let max_body = (MAX_CLIPBOARD_PNG_BYTES as i32).to_le_bytes();
                                        send_vdi_msg(&mut stream, VD_AGENT_MAX_CLIPBOARD, &max_body).await?;
                                    }
                                    if (req || first_caps) && cfg.clipboard.is_some() {
                                        let sel_cap = (guest_caps & VD_AGENT_CAP_CLIPBOARD_SELECTION) != 0;
                                        for (mt, body) in clip_state.reannounce_host_grabs(sel_cap) {
                                            send_vdi_msg(&mut stream, mt, &body).await?;
                                        }
                                    }
                                    // Flush any pending monitor config once guest announces caps.
                                    if (guest_caps & VD_AGENT_CAP_MONITORS_CONFIG) != 0
                                        && let Some(ref rx) = cfg.monitors_rx
                                    {
                                        let cur = rx.borrow().clone();
                                        if !cur.is_empty() && cur != last_sent_monitors {
                                            pending_monitors = Some(cur);
                                            monitors_deadline = Some(Instant::now());
                                        }
                                    }
                                }
                            }
                            VD_AGENT_CLIPBOARD_GRAB if cfg.clipboard.is_some() => {
                                let sel_cap = (guest_caps & VD_AGENT_CAP_CLIPBOARD_SELECTION) != 0;
                                if let Some((mt, body)) = clip_state.handle_guest_grab(&msg.body, sel_cap) {
                                    send_vdi_msg(&mut stream, mt, &body).await?;
                                }
                            }
                            VD_AGENT_CLIPBOARD_REQUEST if cfg.clipboard.is_some() => {
                                let sel_cap = (guest_caps & VD_AGENT_CAP_CLIPBOARD_SELECTION) != 0;
                                if let Some((mt, body)) =
                                    clip_state.handle_guest_request(&msg.body, sel_cap, guest_caps)
                                {
                                    send_vdi_msg(&mut stream, mt, &body).await?;
                                }
                            }
                            VD_AGENT_CLIPBOARD => {
                                let sel_cap = (guest_caps & VD_AGENT_CAP_CLIPBOARD_SELECTION) != 0;
                                // Handle `SECONDARY` backpressure probe replies even when
                                // clipboard bridging is disabled (`cfg.clipboard.is_none()`).
                                if sel_cap
                                    && let Some((VD_AGENT_CLIPBOARD_SELECTION_SECONDARY, _)) =
                                        split_clipboard_selection(&msg.body, true)
                                {
                                    if let Some(xfer) =
                                        active.values_mut().find(|t| t.backpressure_out > 0)
                                    {
                                        xfer.backpressure_out -= 1;
                                        if xfer.backpressure_out < MAX_FILE_XFER_BACKPRESSURE_PINGS
                                        {
                                            xfer.backpressure_wait_since = None;
                                        }
                                    }
                                    continue;
                                }
                                if cfg.clipboard.is_some()
                                    && let Some(ev) =
                                        clip_state.handle_guest_data(&msg.body, sel_cap, guest_caps)
                                    && let Some(ch) = cfg.clipboard.as_ref()
                                {
                                    if let Some(hub) = cfg.automation_hub.as_ref() {
                                        hub.record_guest_clipboard(&ev);
                                    }
                                    let _ = ch.to_wayland.try_send(ev);
                                }
                            }
                            VD_AGENT_CLIPBOARD_RELEASE if cfg.clipboard.is_some() => {
                                let sel_cap = (guest_caps & VD_AGENT_CAP_CLIPBOARD_SELECTION) != 0;
                                if let Some(ev) = clip_state.handle_guest_release(&msg.body, sel_cap)
                                    && let Some(ch) = cfg.clipboard.as_ref()
                                {
                                    if let Some(hub) = cfg.automation_hub.as_ref() {
                                        hub.record_guest_clipboard(&ev);
                                    }
                                    let _ = ch.to_wayland.try_send(ev);
                                }
                            }
                            VD_AGENT_FILE_XFER_STATUS => {
                                let Some((id, status)) = decode_file_xfer_status(&msg.body) else {
                                    continue;
                                };
                                match status {
                                    FileXferStatus::CanSendData => {
                                        if let Some(xfer) = active.get_mut(&id)
                                            && xfer.phase == TransferPhase::AwaitingCanSend
                                        {
                                            xfer.phase = TransferPhase::Streaming;
                                            xfer.last_activity = Instant::now();
                                        }
                                    }
                                    FileXferStatus::Success => {
                                        if let Some(xfer) = active.get(&id)
                                            && xfer.phase == TransferPhase::AwaitingSuccess
                                        {
                                            let xfer = active.remove(&id).unwrap();
                                            record_delivered(
                                                &mut delivered,
                                                &mut delivered_order,
                                                xfer.filename.clone(),
                                                xfer.stamp,
                                            );
                                            info!(
                                                id,
                                                filename = %xfer.filename,
                                                bytes = xfer.sent_bytes,
                                                "vdagent file-xfer delivered to guest"
                                            );
                                        }
                                    }
                                    other => {
                                        if let Some(xfer) = active.remove(&id) {
                                            warn!(
                                                id,
                                                filename = %xfer.filename,
                                                ?other,
                                                "vdagent file-xfer aborted by guest"
                                            );
                                            // Record stamp so locked sessions / guest errors do
                                            // not spin-retry the same unchanged file every 500 ms.
                                            record_delivered(&mut delivered, &mut delivered_order, xfer.filename, xfer.stamp);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
            }
            maybe_ev = recv_wayland_clipboard(&mut cfg.clipboard) => {
                match maybe_ev {
                    Some(ev) => {
                        let send_res = if let Some((mt, body)) = clip_state.handle_wayland_event(
                            ev,
                            has_selection,
                            guest_caps_known,
                        ) {
                            send_vdi_msg(&mut stream, mt, &body).await
                        } else {
                            Ok(())
                        };
                        if let Some(gate) = cfg.clipboard.as_ref().and_then(|c| c.sync_gate.as_ref()) {
                            gate.note_grab_flushed();
                        }
                        send_res?;
                    }
                    None => {
                        cfg.clipboard = None;
                    }
                }
            }
            _ = caps_tick.tick(), if !guest_caps_known => {
                debug!("vdagent guest capabilities not yet received — re-announcing host caps");
                send_vdi_msg(&mut stream, VD_AGENT_ANNOUNCE_CAPABILITIES, &caps_body).await?;
            }
            _ = wait_monitors_changed(&mut cfg.monitors_rx) => {
                if let Some(ref rx) = cfg.monitors_rx {
                    let cur = rx.borrow().clone();
                    if !cur.is_empty() && cur != last_sent_monitors {
                        pending_monitors = Some(cur);
                        monitors_deadline = Some(Instant::now() + MONITORS_CONFIG_DEBOUNCE);
                    }
                }
            }
            _ = wait_deadline(monitors_deadline) => {
                monitors_deadline = None;
                if let Some(mons) = pending_monitors.take()
                    && guest_caps_known
                    && (guest_caps & VD_AGENT_CAP_MONITORS_CONFIG) != 0
                    && mons != last_sent_monitors
                {
                    let use_pos = (guest_caps & VD_AGENT_CAP_MONITORS_CONFIG_POSITION) != 0;
                    let sparse = (guest_caps & VD_AGENT_CAP_SPARSE_MONITORS_CONFIG) != 0;
                    let body = encode_monitors_config(&mons, use_pos, sparse);
                    send_vdi_msg(&mut stream, VD_AGENT_MONITORS_CONFIG, &body).await?;
                    last_sent_monitors = mons;
                }
            }
            _ = poll_tick.tick(), if cfg.upload_dir.is_some() && active.len() < MAX_CONCURRENT_XFERS => {
                if let Some(ref upload_dir) = cfg.upload_dir {
                    let in_flight: HashSet<String> =
                        active.values().map(|t| t.filename.clone()).collect();
                    let candidates = scan_new_uploads(upload_dir, &mut delivered, &in_flight);
                    for (safe_name, path) in candidates {
                        if active.len() >= MAX_CONCURRENT_XFERS {
                            break;
                        }
                        let Some((std_file, stamp)) = open_regular_nofollow(&path) else {
                            continue;
                        };
                        if delivered.get(&safe_name) == Some(&stamp) {
                            continue;
                        }
                        let id = next_id;
                        next_id = next_id.wrapping_add(1).max(1);
                        let start_body = encode_file_xfer_start(id, &safe_name, stamp.size)?;
                        send_vdi_msg(&mut stream, VD_AGENT_FILE_XFER_START, &start_body).await?;
                        active.insert(
                            id,
                            ActiveTransfer {
                                id,
                                filename: safe_name,
                                stamp,
                                file: File::from_std(std_file),
                                total_size: stamp.size,
                                sent_bytes: 0,
                                phase: TransferPhase::AwaitingCanSend,
                                last_activity: Instant::now(),
                                chunk_buf: vec![0u8; XFER_CHUNK_BYTES],
                                backpressure_enabled: has_selection,
                                backpressure_since: 0,
                                backpressure_out: 0,
                                backpressure_wait_since: None,
                            },
                        );
                    }
                }
            }
            _ = tokio::task::yield_now(), if has_streaming => {}
        }
    }
}

/// Convenience wrapper for file-transfer-only sessions (used by tests/callers).
pub async fn run_vdagent_file_xfer_session(
    stream: UnixStream,
    upload_dir: PathBuf,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    run_vdagent_session(
        stream,
        VdAgentSessionConfig {
            upload_dir: Some(upload_dir),
            clipboard: None,
            monitors_rx: None,
            automation_hub: None,
        },
        shutdown,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_vdi_chunk_for_test(stream: &mut UnixStream) -> Option<(u32, Vec<u8>)> {
        let mut hdr = [0u8; 8];
        if stream.read_exact(&mut hdr).await.is_err() {
            return None;
        }
        let port = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let size = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        assert!(size <= VDI_MAX_CHUNK_BYTES);
        let mut payload = vec![0u8; size];
        stream.read_exact(&mut payload).await.unwrap();
        Some((port, payload))
    }

    #[test]
    fn sanitize_xfer_filename_rejects_traversal_dotfiles_whitespace_and_controls() {
        assert_eq!(
            sanitize_xfer_filename("report.pdf"),
            Some("report.pdf".into())
        );
        assert_eq!(
            sanitize_xfer_filename("hello world (1).txt"),
            Some("hello world (1).txt".into())
        );
        assert_eq!(sanitize_xfer_filename(""), None);
        assert_eq!(sanitize_xfer_filename("."), None);
        assert_eq!(sanitize_xfer_filename(".."), None);
        assert_eq!(sanitize_xfer_filename(" .."), None);
        assert_eq!(sanitize_xfer_filename("\tleading.txt"), None);
        assert_eq!(
            sanitize_xfer_filename(".selkies-upload-0123456789abcdef.part"),
            None
        );
        assert_eq!(sanitize_xfer_filename(".hidden"), None);
        assert_eq!(sanitize_xfer_filename("../escape.txt"), None);
        assert_eq!(sanitize_xfer_filename("dir/file.txt"), None);
        assert_eq!(sanitize_xfer_filename("dir\\file.txt"), None);
        assert_eq!(sanitize_xfer_filename("bad\nname.txt"), None);
        assert_eq!(sanitize_xfer_filename("bad\0name.txt"), None);

        // Windows MAX_PATH budget: <= 200 bytes preserved verbatim; > 200 bytes truncated
        // on a valid UTF-8 char boundary while preserving extension (.pdf, .tar.gz, etc.).
        let exact_200 = format!("{}.txt", "a".repeat(MAX_VDAGENT_FILENAME_BYTES - 4));
        assert_eq!(exact_200.len(), MAX_VDAGENT_FILENAME_BYTES);
        assert_eq!(sanitize_xfer_filename(&exact_200), Some(exact_200));

        let long_pdf = format!("foo_{}_bar.pdf", "x".repeat(230));
        let cut_pdf = sanitize_xfer_filename(&long_pdf).unwrap();
        assert_eq!(cut_pdf.len(), MAX_VDAGENT_FILENAME_BYTES);
        assert!(cut_pdf.starts_with("foo_"));
        assert!(cut_pdf.ends_with(".pdf"));

        let long_tar = format!("{}.tar.gz", "y".repeat(230));
        let cut_tar = sanitize_xfer_filename(&long_tar).unwrap();
        assert_eq!(cut_tar.len(), MAX_VDAGENT_FILENAME_BYTES);
        assert!(cut_tar.ends_with(".tar.gz"));

        // Multi-byte UTF-8 (3-byte CJK & 4-byte emoji) truncated cleanly on char boundaries.
        let cjk = format!("{}.png", "日".repeat(100));
        let cut_cjk = sanitize_xfer_filename(&cjk).unwrap();
        assert!(cut_cjk.len() <= MAX_VDAGENT_FILENAME_BYTES);
        assert!(cut_cjk.ends_with("日.png"));

        let emoji = format!("{}.txt", "🎉".repeat(80));
        let cut_emoji = sanitize_xfer_filename(&emoji).unwrap();
        assert!(cut_emoji.len() <= MAX_VDAGENT_FILENAME_BYTES);
        assert!(cut_emoji.ends_with("🎉.txt"));

        // Giant extension (> 32 bytes) is treated as part of stem and truncated cleanly.
        let giant_ext = format!("report.{}", "z".repeat(240));
        let cut_giant = sanitize_xfer_filename(&giant_ext).unwrap();
        assert_eq!(cut_giant.len(), MAX_VDAGENT_FILENAME_BYTES);
        assert!(cut_giant.starts_with("report."));

        // Trailing spaces/dots trimmed when no extension; dotfile/empty-stem rejected.
        let trailing_spaces = format!("{}{}", "a".repeat(190), " ".repeat(30));
        assert_eq!(
            sanitize_xfer_filename(&trailing_spaces),
            Some("a".repeat(190))
        );
        assert_eq!(
            sanitize_xfer_filename(&format!(".{}.pdf", "a".repeat(220))),
            None
        );
        assert!(encode_file_xfer_start(1, &long_pdf, 10).is_ok());
    }

    #[test]
    fn vdi_chunk_framing_splits_and_reassembles_large_messages_and_enforces_oom_cap() {
        let payload: Vec<u8> = (0..12_000).map(|i| (i % 251) as u8).collect();
        let framed = frame_vdi_message(VDP_CLIENT_PORT, VD_AGENT_CLIPBOARD, 0, &payload);

        let mut decoder = VdiChunkStreamDecoder::default();
        let mut reassembler = VdiMessageReassembler::default();
        let mut messages = Vec::new();
        // Feed in small odd slices to exercise cancel-safe incremental decoding.
        let mut pos = 0usize;
        while pos < framed.len() {
            let end = (pos + 137).min(framed.len());
            decoder
                .push_bytes(&framed[pos..end], |port, seg| {
                    assert_eq!(port, VDP_CLIENT_PORT);
                    messages.extend(reassembler.push_chunk(seg)?);
                    Ok(())
                })
                .unwrap();
            pos = end;
        }
        assert!(decoder.is_empty());
        assert!(reassembler.is_empty());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].body, payload);

        // Single oversized (>2048 B) guest->host VDIChunkHeader (e.g. 50 KiB PNG from
        // Linux spice-vdagentd) must stream & decode cleanly without error.
        let big_png: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
        let big_body =
            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_IMAGE_PNG, &big_png, true).unwrap();
        let single_chunk_len = (20 + big_body.len()) as u32;
        let mut single_chunk = Vec::with_capacity(8 + single_chunk_len as usize);
        single_chunk.extend_from_slice(&VDP_CLIENT_PORT.to_le_bytes());
        single_chunk.extend_from_slice(&single_chunk_len.to_le_bytes());
        single_chunk.extend_from_slice(&VD_AGENT_PROTOCOL.to_le_bytes());
        single_chunk.extend_from_slice(&VD_AGENT_CLIPBOARD.to_le_bytes());
        single_chunk.extend_from_slice(&0u64.to_le_bytes());
        single_chunk.extend_from_slice(&(big_body.len() as u32).to_le_bytes());
        single_chunk.extend_from_slice(&big_body);

        let mut big_msgs = Vec::new();
        let mut p2 = 0usize;
        while p2 < single_chunk.len() {
            let end = (p2 + 4096).min(single_chunk.len());
            decoder
                .push_bytes(&single_chunk[p2..end], |port, seg| {
                    assert_eq!(port, VDP_CLIENT_PORT);
                    big_msgs.extend(reassembler.push_chunk(seg)?);
                    Ok(())
                })
                .unwrap();
            p2 = end;
        }
        assert!(decoder.is_empty());
        assert!(reassembler.is_empty());
        assert_eq!(big_msgs.len(), 1);
        assert_eq!(big_msgs[0].msg_type, VD_AGENT_CLIPBOARD);
        assert_eq!(big_msgs[0].body, big_body);

        // Anti-OOM: oversize (>16 MiB) message is drained without breaking stream sync.
        let mut huge_hdr = Vec::with_capacity(20);
        huge_hdr.extend_from_slice(&VD_AGENT_PROTOCOL.to_le_bytes());
        huge_hdr.extend_from_slice(&VD_AGENT_CLIPBOARD.to_le_bytes());
        huge_hdr.extend_from_slice(&0u64.to_le_bytes());
        let huge_len = MAX_REASSEMBLY_BYTES + 100;
        huge_hdr.extend_from_slice(&(huge_len as u32).to_le_bytes());
        assert!(reassembler.push_chunk(&huge_hdr).unwrap().is_empty());
        let mut remaining = huge_len;
        let zeros = vec![0u8; VDI_MAX_CHUNK_BYTES];
        while remaining > 0 {
            let n = remaining.min(zeros.len());
            assert!(reassembler.push_chunk(&zeros[..n]).unwrap().is_empty());
            remaining -= n;
        }
        assert!(reassembler.is_empty());
        // Next valid message after the skipped oversize message decodes cleanly.
        let next_raw = frame_vdi_message(
            VDP_CLIENT_PORT,
            VD_AGENT_CLIPBOARD_RELEASE,
            0,
            &[0, 0, 0, 0],
        );
        let seg_len = u32::from_le_bytes(next_raw[4..8].try_into().unwrap()) as usize;
        let next_msgs = reassembler.push_chunk(&next_raw[8..8 + seg_len]).unwrap();
        assert_eq!(next_msgs.len(), 1);
        assert_eq!(next_msgs[0].msg_type, VD_AGENT_CLIPBOARD_RELEASE);
    }

    #[test]
    fn monitors_config_wire_layout_places_height_before_width() {
        let mons = [
            VdAgentMonitorConfig {
                width: 1920,
                height: 1080,
                depth: 32,
                x: 0,
                y: 0,
            },
            VdAgentMonitorConfig::DISABLED,
            VdAgentMonitorConfig {
                width: 1280,
                height: 720,
                depth: 32,
                x: 1920,
                y: 0,
            },
        ];
        let body = encode_monitors_config(&mons, true, true);
        assert_eq!(body.len(), 8 + 3 * 20);
        assert_eq!(u32::from_le_bytes(body[0..4].try_into().unwrap()), 3);
        assert_eq!(
            u32::from_le_bytes(body[4..8].try_into().unwrap()),
            VD_AGENT_CONFIG_MONITORS_FLAG_USE_POS
        );
        // Monitor 0: height=1080 BEFORE width=1920, depth=32, x=0, y=0.
        assert_eq!(u32::from_le_bytes(body[8..12].try_into().unwrap()), 1080);
        assert_eq!(u32::from_le_bytes(body[12..16].try_into().unwrap()), 1920);
        assert_eq!(u32::from_le_bytes(body[16..20].try_into().unwrap()), 32);
        // Monitor 2: height=720, width=1280, depth=32, x=1920, y=0.
        assert_eq!(u32::from_le_bytes(body[48..52].try_into().unwrap()), 720);
        assert_eq!(u32::from_le_bytes(body[52..56].try_into().unwrap()), 1280);
        assert_eq!(i32::from_le_bytes(body[60..64].try_into().unwrap()), 1920);

        // Non-sparse filters out disabled slot.
        let dense = encode_monitors_config(&mons, false, false);
        assert_eq!(u32::from_le_bytes(dense[0..4].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(dense[4..8].try_into().unwrap()), 0);
    }

    #[test]
    fn clipboard_state_supports_selection_legacy_and_echo_suppression() {
        let mut st = VdAgentClipboardState::default();
        // Guest grabs CLIPBOARD with UTF8_TEXT (with selection prefix).
        let grab_body = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_UTF8_TEXT], true).unwrap();
        let (mt, req) = st.handle_guest_grab(&grab_body, true).unwrap();
        assert_eq!(mt, VD_AGENT_CLIPBOARD_REQUEST);
        assert_eq!(req, vec![0, 0, 0, 0, 1, 0, 0, 0]);

        // Guest sends data -> forwarded to Wayland.
        let data_body =
            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_UTF8_TEXT, b"hello", true).unwrap();
        assert_eq!(
            st.handle_guest_data(&data_body, true, VD_AGENT_CAP_GUEST_LINEEND_LF),
            Some(ClipboardEvent::Grab {
                selection: 0,
                text: "hello".into(),
            })
        );

        // Host re-copying the exact same text previously received from guest
        // (`A -> B -> A` / `A -> A`) must succeed (echo filtering lives on the
        // Wayland `ext_data_control` own-source side, never content-equality).
        let (mt_re, grab_re) = st
            .handle_wayland_event(
                ClipboardEvent::Grab {
                    selection: 0,
                    text: "hello".into(),
                },
                true,
                true,
            )
            .unwrap();
        assert_eq!(mt_re, VD_AGENT_CLIPBOARD_GRAB);
        assert_eq!(grab_re, vec![0, 0, 0, 0, 1, 0, 0, 0]);

        // New host text takes ownership and emits GRAB.
        let (mt2, grab2) = st
            .handle_wayland_event(
                ClipboardEvent::Grab {
                    selection: 0,
                    text: "from-host".into(),
                },
                false, // legacy mode: no 4-byte selection prefix
                true,
            )
            .unwrap();
        assert_eq!(mt2, VD_AGENT_CLIPBOARD_GRAB);
        assert_eq!(grab2, vec![1, 0, 0, 0]);
        // Legacy mode drops PRIMARY selection.
        assert_eq!(
            st.handle_wayland_event(
                ClipboardEvent::Grab {
                    selection: 1,
                    text: "primary".into(),
                },
                false,
                true,
            ),
            None
        );
    }

    #[tokio::test]
    async fn unified_vdagent_interleaves_file_xfer_png_clipboard_and_monitors_config() {
        let tmp = std::env::temp_dir().join(format!("selkies-vdagent-uni-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let file_bytes: Vec<u8> = (0..(130 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(tmp.join("interleave.bin"), &file_bytes).unwrap();

        let (host_stream, mut guest_stream) = UnixStream::pair().unwrap();
        let (from_wl_tx, from_wl_rx) = mpsc::channel(16);
        let (to_wl_tx, mut to_wl_rx) = mpsc::channel(16);
        let (mon_tx, mon_rx) = watch::channel(vec![VdAgentMonitorConfig {
            width: 1920,
            height: 1080,
            depth: 32,
            x: 0,
            y: 0,
        }]);
        let (sd_tx, sd_rx) = watch::channel(false);

        let dir_clone = tmp.clone();
        let host_task = tokio::spawn(async move {
            run_vdagent_session(
                host_stream,
                VdAgentSessionConfig {
                    upload_dir: Some(dir_clone),
                    clipboard: Some(VdAgentClipboardChannels {
                        from_wayland: from_wl_rx,
                        to_wayland: to_wl_tx,
                        sync_gate: None,
                    }),
                    monitors_rx: Some(mon_rx),
                    automation_hub: None,
                },
                sd_rx,
            )
            .await
            .unwrap();
        });

        // Multi-chunk >8 KiB PNG payload from host -> guest.
        let mut host_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        host_png.extend((0..10_000).map(|i| (i % 199) as u8));
        from_wl_tx
            .send(ClipboardEvent::GrabPng {
                selection: 0,
                png: host_png.clone(),
            })
            .await
            .unwrap();

        let mut guest_reasm = VdiMessageReassembler::default();
        let mut got_monitors = false;
        let mut got_host_png = false;
        let mut xfer_data = Vec::new();
        let mut xfer_done = false;

        tokio::time::timeout(Duration::from_secs(5), async {
            while !(got_monitors && got_host_png && xfer_done) {
                let (_, payload) = read_vdi_chunk_for_test(&mut guest_stream).await.unwrap();
                for msg in guest_reasm.push_chunk(&payload).unwrap() {
                    match msg.msg_type {
                        VD_AGENT_ANNOUNCE_CAPABILITIES => {
                            let reply = encode_announce_capabilities(false, HOST_VDAGENT_CAPS);
                            send_vdi_msg(&mut guest_stream, VD_AGENT_ANNOUNCE_CAPABILITIES, &reply)
                                .await
                                .unwrap();
                        }
                        VD_AGENT_MONITORS_CONFIG => {
                            assert_eq!(u32::from_le_bytes(msg.body[0..4].try_into().unwrap()), 1);
                            assert_eq!(
                                u32::from_le_bytes(msg.body[8..12].try_into().unwrap()),
                                1080
                            );
                            assert_eq!(
                                u32::from_le_bytes(msg.body[12..16].try_into().unwrap()),
                                1920
                            );
                            got_monitors = true;
                        }
                        VD_AGENT_CLIPBOARD_GRAB => {
                            // Request the PNG from host.
                            let req =
                                encode_clipboard_request(0, VD_AGENT_CLIPBOARD_IMAGE_PNG, true)
                                    .unwrap();
                            send_vdi_msg(&mut guest_stream, VD_AGENT_CLIPBOARD_REQUEST, &req)
                                .await
                                .unwrap();
                        }
                        VD_AGENT_CLIPBOARD => {
                            let ty = u32::from_le_bytes(msg.body[4..8].try_into().unwrap());
                            assert_eq!(ty, VD_AGENT_CLIPBOARD_IMAGE_PNG);
                            assert_eq!(&msg.body[8..], host_png.as_slice());
                            got_host_png = true;
                        }
                        VD_AGENT_FILE_XFER_START => {
                            let id = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                            let ok = encode_file_xfer_status(id, FileXferStatus::CanSendData);
                            send_vdi_msg(&mut guest_stream, VD_AGENT_FILE_XFER_STATUS, &ok)
                                .await
                                .unwrap();
                        }
                        VD_AGENT_FILE_XFER_DATA => {
                            let id = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                            let sz =
                                u64::from_le_bytes(msg.body[4..12].try_into().unwrap()) as usize;
                            xfer_data.extend_from_slice(&msg.body[12..12 + sz]);
                            if xfer_data.len() == file_bytes.len() {
                                let done = encode_file_xfer_status(id, FileXferStatus::Success);
                                send_vdi_msg(&mut guest_stream, VD_AGENT_FILE_XFER_STATUS, &done)
                                    .await
                                    .unwrap();
                                xfer_done = true;
                            }
                        }
                        _ => {}
                    }
                }
            }

            // Guest -> Host PNG roundtrip too.
            let g_grab = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_IMAGE_PNG], true).unwrap();
            send_vdi_msg(&mut guest_stream, VD_AGENT_CLIPBOARD_GRAB, &g_grab)
                .await
                .unwrap();
            let mut got_req = false;
            while !got_req {
                let (_, payload) = read_vdi_chunk_for_test(&mut guest_stream).await.unwrap();
                for msg in guest_reasm.push_chunk(&payload).unwrap() {
                    if msg.msg_type == VD_AGENT_CLIPBOARD_REQUEST {
                        got_req = true;
                        let g_data =
                            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_IMAGE_PNG, &host_png, true)
                                .unwrap();
                        send_vdi_msg(&mut guest_stream, VD_AGENT_CLIPBOARD, &g_data)
                            .await
                            .unwrap();
                    }
                }
            }
            assert_eq!(
                to_wl_rx.recv().await,
                Some(ClipboardEvent::GrabPng {
                    selection: 0,
                    png: host_png.clone(),
                })
            );
        })
        .await
        .expect("timed out waiting for unified vdagent session");

        assert_eq!(xfer_data, file_bytes);
        drop(mon_tx);
        let _ = sd_tx.send(true);
        host_task.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn vdagent_file_xfer_streams_zero_byte_and_multi_chunk_files_end_to_end() {
        let tmp = std::env::temp_dir().join(format!("selkies-vdagent-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        std::fs::write(tmp.join(".selkies-upload-deadbeef.part"), b"partial").unwrap();
        std::fs::write(tmp.join("empty.txt"), b"").unwrap();
        let big: Vec<u8> = (0..(140 * 1024)).map(|i| (i % 251) as u8).collect();
        std::fs::write(tmp.join("payload.bin"), &big).unwrap();

        let (host_stream, mut guest_stream) = UnixStream::pair().unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let dir_clone = tmp.clone();
        let host_task = tokio::spawn(async move {
            run_vdagent_file_xfer_session(host_stream, dir_clone, sd_rx)
                .await
                .unwrap();
        });

        let mut guest_reasm = VdiMessageReassembler::default();
        let mut received: HashMap<u32, (String, u64, Vec<u8>)> = HashMap::new();
        let mut completed: HashMap<String, Vec<u8>> = HashMap::new();

        tokio::time::timeout(Duration::from_secs(5), async {
            while completed.len() < 2 {
                let (_, payload) = read_vdi_chunk_for_test(&mut guest_stream).await.unwrap();
                for msg in guest_reasm.push_chunk(&payload).unwrap() {
                    match msg.msg_type {
                        VD_AGENT_ANNOUNCE_CAPABILITIES => {
                            let reply = encode_announce_capabilities(false, HOST_VDAGENT_CAPS);
                            send_vdi_msg(&mut guest_stream, VD_AGENT_ANNOUNCE_CAPABILITIES, &reply)
                                .await
                                .unwrap();
                        }
                        VD_AGENT_FILE_XFER_START => {
                            let id = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                            assert_eq!(msg.body.last(), Some(&0));
                            let meta =
                                std::str::from_utf8(&msg.body[4..msg.body.len() - 1]).unwrap();
                            let name = meta
                                .lines()
                                .find_map(|l| l.strip_prefix("name="))
                                .unwrap()
                                .to_string();
                            let size: u64 = meta
                                .lines()
                                .find_map(|l| l.strip_prefix("size="))
                                .unwrap()
                                .parse()
                                .unwrap();
                            assert_ne!(name, ".selkies-upload-deadbeef.part");
                            received.insert(id, (name, size, Vec::new()));
                            let ok = encode_file_xfer_status(id, FileXferStatus::CanSendData);
                            send_vdi_msg(&mut guest_stream, VD_AGENT_FILE_XFER_STATUS, &ok)
                                .await
                                .unwrap();
                        }
                        VD_AGENT_FILE_XFER_DATA => {
                            let id = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                            let sz =
                                u64::from_le_bytes(msg.body[4..12].try_into().unwrap()) as usize;
                            assert_eq!(msg.body.len(), 12 + sz);
                            let entry = received.get_mut(&id).unwrap();
                            entry.2.extend_from_slice(&msg.body[12..12 + sz]);
                            if entry.2.len() as u64 == entry.1 {
                                let (name, _, data) = received.remove(&id).unwrap();
                                completed.insert(name, data);
                                let done = encode_file_xfer_status(id, FileXferStatus::Success);
                                send_vdi_msg(&mut guest_stream, VD_AGENT_FILE_XFER_STATUS, &done)
                                    .await
                                    .unwrap();
                            }
                        }
                        _ => {}
                    }
                }
            }
        })
        .await
        .expect("timed out waiting for vdagent file transfers");

        assert_eq!(completed.get("empty.txt").unwrap(), &Vec::<u8>::new());
        assert_eq!(completed.get("payload.bin").unwrap(), &big);

        let _ = sd_tx.send(true);
        host_task.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn vdagent_file_xfer_handles_guest_error_and_cancellation() {
        let tmp =
            std::env::temp_dir().join(format!("selkies-vdagent-err-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("reject.bin"), b"12345").unwrap();

        let (host_stream, mut guest_stream) = UnixStream::pair().unwrap();
        let (sd_tx, sd_rx) = watch::channel(false);
        let dir_clone = tmp.clone();
        let host_task = tokio::spawn(async move {
            run_vdagent_file_xfer_session(host_stream, dir_clone, sd_rx)
                .await
                .unwrap();
        });

        let mut guest_reasm = VdiMessageReassembler::default();
        let mut rejected_id = None;
        tokio::time::timeout(Duration::from_secs(5), async {
            while rejected_id.is_none() {
                let (_, payload) = read_vdi_chunk_for_test(&mut guest_stream).await.unwrap();
                for msg in guest_reasm.push_chunk(&payload).unwrap() {
                    if msg.msg_type == VD_AGENT_FILE_XFER_START {
                        let id = u32::from_le_bytes(msg.body[0..4].try_into().unwrap());
                        let err = encode_file_xfer_status(id, FileXferStatus::NotEnoughSpace);
                        send_vdi_msg(&mut guest_stream, VD_AGENT_FILE_XFER_STATUS, &err)
                            .await
                            .unwrap();
                        rejected_id = Some(id);
                    }
                }
            }
        })
        .await
        .unwrap();

        assert!(rejected_id.is_some());
        let _ = sd_tx.send(true);
        host_task.await.unwrap();
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vdagent_clipboard_enforces_text_cap_png_magic_and_delivered_cap() {
        let mut st = VdAgentClipboardState::default();
        st.owners.insert(0, ClipboardOwner::Guest);

        // Oversized UTF-8 text (> 4 MiB) is rejected.
        let mut big_text = Vec::with_capacity(4 + 4 + MAX_CLIPBOARD_TEXT_BYTES + 1);
        big_text.extend_from_slice(&0u32.to_le_bytes()); // selection 0
        big_text.extend_from_slice(&VD_AGENT_CLIPBOARD_UTF8_TEXT.to_le_bytes());
        big_text.resize(8 + MAX_CLIPBOARD_TEXT_BYTES + 1, b'a');
        assert!(st.handle_guest_data(&big_text, true, 0).is_none());

        // Non-PNG bytes claiming IMAGE_PNG are rejected.
        let mut bad_png = Vec::new();
        bad_png.extend_from_slice(&0u32.to_le_bytes());
        bad_png.extend_from_slice(&VD_AGENT_CLIPBOARD_IMAGE_PNG.to_le_bytes());
        bad_png.extend_from_slice(b"NOT_A_PNG_HEADER");
        assert!(st.handle_guest_data(&bad_png, true, 0).is_none());

        // Valid 8-byte PNG signature is accepted.
        let mut good_png = Vec::new();
        good_png.extend_from_slice(&0u32.to_le_bytes());
        good_png.extend_from_slice(&VD_AGENT_CLIPBOARD_IMAGE_PNG.to_le_bytes());
        good_png.extend_from_slice(&PNG_MAGIC);
        good_png.extend_from_slice(b"rest");
        assert!(matches!(
            st.handle_guest_data(&good_png, true, 0),
            Some(ClipboardEvent::GrabPng { selection: 0, .. })
        ));

        // Delivered stamp map stays strictly capped at MAX_DELIVERED_ENTRIES.
        let mut delivered = HashMap::new();
        let mut order = VecDeque::new();
        let stamp = FileStamp {
            dev: 1,
            ino: 1,
            mtime_ns: 0,
            size: 10,
        };
        for i in 0..(MAX_DELIVERED_ENTRIES + 50) {
            record_delivered(&mut delivered, &mut order, format!("f{i}.bin"), stamp);
        }
        assert_eq!(delivered.len(), MAX_DELIVERED_ENTRIES);
        assert!(!delivered.contains_key("f0.bin"));
        assert!(delivered.contains_key(&format!("f{}.bin", MAX_DELIVERED_ENTRIES + 49)));
    }

    #[tokio::test]
    async fn vdagent_reannounces_caps_until_guest_replies_and_resumes_after_reconnect() {
        let (host_stream1, mut guest_stream1) = UnixStream::pair().unwrap();
        let (from_wl_tx, from_wl_rx) = mpsc::channel(16);
        let (to_wl_tx, _to_wl_rx) = mpsc::channel(16);
        let sync_gate = ClipboardSyncGate::new();
        let (sd_tx, mut sd_rx) = watch::channel(false);

        let mut vd_cfg = VdAgentSessionConfig {
            upload_dir: None,
            clipboard: Some(VdAgentClipboardChannels {
                from_wayland: from_wl_rx,
                to_wayland: to_wl_tx,
                sync_gate: Some(std::sync::Arc::clone(&sync_gate)),
            }),
            monitors_rx: None,
            automation_hub: None,
        };
        let mut clip_state = VdAgentClipboardState::default();

        // Run session 1 with fast 25 ms cap re-announce interval.
        let gate_ref = std::sync::Arc::clone(&sync_gate);
        let session_task = tokio::spawn(async move {
            run_vdagent_session_reusable(
                host_stream1,
                &mut vd_cfg,
                &mut clip_state,
                Duration::from_millis(25),
                &mut sd_rx,
            )
            .await
            .unwrap();
            (vd_cfg, clip_state, sd_rx)
        });

        async fn read_next_msg(stream: &mut UnixStream) -> VdAgentMessage {
            let mut reasm = VdiMessageReassembler::default();
            loop {
                let (port, seg) =
                    tokio::time::timeout(Duration::from_secs(1), read_vdi_chunk_for_test(stream))
                        .await
                        .unwrap()
                        .unwrap();
                assert_eq!(port, VDP_CLIENT_PORT);
                let msgs = reasm.push_chunk(&seg).unwrap();
                if let Some(m) = msgs.into_iter().next() {
                    return m;
                }
            }
        }

        // 1. Host sends initial ANNOUNCE_CAPABILITIES(req=true), then re-announces
        //    automatically while guest capabilities are still unknown.
        let m1 = read_next_msg(&mut guest_stream1).await;
        assert_eq!(m1.msg_type, VD_AGENT_ANNOUNCE_CAPABILITIES);
        assert!(decode_announce_capabilities(&m1.body).unwrap().0);

        let m2 = read_next_msg(&mut guest_stream1).await;
        assert_eq!(m2.msg_type, VD_AGENT_ANNOUNCE_CAPABILITIES);
        assert!(decode_announce_capabilities(&m2.body).unwrap().0);

        // 2. Guest replies with capabilities -> host forwards Grab and clears sync_gate.
        let guest_caps = encode_announce_capabilities(false, VD_AGENT_CAP_CLIPBOARD_SELECTION);
        send_vdi_msg(
            &mut guest_stream1,
            VD_AGENT_ANNOUNCE_CAPABILITIES,
            &guest_caps,
        )
        .await
        .unwrap();
        gate_ref.note_grab_queued();
        assert!(gate_ref.is_busy());
        from_wl_tx
            .send(ClipboardEvent::Grab {
                selection: 0,
                text: "alpha".into(),
            })
            .await
            .unwrap();
        let m_grab = read_next_msg(&mut guest_stream1).await;
        assert_eq!(m_grab.msg_type, VD_AGENT_CLIPBOARD_GRAB);
        assert!(!gate_ref.is_busy());

        // 3. Simulate guest reboot / vdagent-win restart (stream EOF).
        drop(guest_stream1);
        let (mut vd_cfg, mut clip_state, mut sd_rx) = session_task.await.unwrap();

        // 4. Reconnect on a fresh stream preserving vd_cfg + clip_state:
        //    host re-announces cached "alpha" Grab once reconnected guest announces caps.
        let (host_stream2, mut guest_stream2) = UnixStream::pair().unwrap();
        let session_task2 = tokio::spawn(async move {
            run_vdagent_session_reusable(
                host_stream2,
                &mut vd_cfg,
                &mut clip_state,
                Duration::from_millis(25),
                &mut sd_rx,
            )
            .await
            .unwrap();
        });
        let m_re1 = read_next_msg(&mut guest_stream2).await;
        assert_eq!(m_re1.msg_type, VD_AGENT_ANNOUNCE_CAPABILITIES);

        let guest_caps2 = encode_announce_capabilities(true, VD_AGENT_CAP_CLIPBOARD_SELECTION);
        send_vdi_msg(
            &mut guest_stream2,
            VD_AGENT_ANNOUNCE_CAPABILITIES,
            &guest_caps2,
        )
        .await
        .unwrap();

        let mut saw_reannounced_grab = false;
        for _ in 0..4 {
            let m = read_next_msg(&mut guest_stream2).await;
            if m.msg_type == VD_AGENT_CLIPBOARD_GRAB {
                saw_reannounced_grab = true;
                break;
            }
        }
        assert!(
            saw_reannounced_grab,
            "reconnected vdagent must re-announce cached host Grab"
        );

        let _ = sd_tx.send(true);
        session_task2.await.unwrap();
    }

    #[test]
    fn vdagent_clipboard_lineend_adaptation_windows_crlf_and_linux_lf() {
        // Host -> Windows guest (CRLF): LF -> CRLF without doubling existing CRLF.
        assert_eq!(
            adapt_host_text_for_guest("a\nb\r\nc\n", VD_AGENT_CAP_GUEST_LINEEND_CRLF),
            "a\r\nb\r\nc\r\n"
        );
        // Host -> Linux guest (LF): CRLF -> LF.
        assert_eq!(
            adapt_host_text_for_guest("a\r\nb\nc\r\n", VD_AGENT_CAP_GUEST_LINEEND_LF),
            "a\nb\nc\n"
        );
        // Unknown line-end caps leave text untouched (zero-copy borrow).
        assert!(matches!(
            adapt_host_text_for_guest("a\nb\r\n", 0),
            Cow::Borrowed("a\nb\r\n")
        ));

        // Guest -> Host: Windows CRLF normalized to LF; Linux LF left unchanged.
        assert_eq!(
            normalize_guest_text_to_lf("line1\r\nline2\r\n", VD_AGENT_CAP_GUEST_LINEEND_CRLF),
            "line1\nline2\n"
        );
        assert!(matches!(
            normalize_guest_text_to_lf("line1\r\nline2", VD_AGENT_CAP_GUEST_LINEEND_LF),
            Cow::Borrowed("line1\r\nline2")
        ));

        // End-to-end through VdAgentClipboardState: host grab -> Windows request -> CRLF payload.
        let mut st = VdAgentClipboardState::default();
        st.handle_wayland_event(
            ClipboardEvent::Grab {
                selection: 0,
                text: "one\ntwo\r\nthree".into(),
            },
            true,
            true,
        )
        .unwrap();
        let req = encode_clipboard_request(0, VD_AGENT_CLIPBOARD_UTF8_TEXT, true).unwrap();
        let (mt, data_body) = st
            .handle_guest_request(&req, true, VD_AGENT_CAP_GUEST_LINEEND_CRLF)
            .unwrap();
        assert_eq!(mt, VD_AGENT_CLIPBOARD);
        assert_eq!(&data_body[8..], b"one\r\ntwo\r\nthree");

        // Windows guest grab + CRLF data -> Wayland host receives normalized LF.
        let grab = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_UTF8_TEXT], true).unwrap();
        st.handle_guest_grab(&grab, true).unwrap();
        let guest_data =
            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_UTF8_TEXT, b"win1\r\nwin2\0", true)
                .unwrap();
        assert_eq!(
            st.handle_guest_data(&guest_data, true, VD_AGENT_CAP_GUEST_LINEEND_CRLF),
            Some(ClipboardEvent::Grab {
                selection: 0,
                text: "win1\nwin2".into(),
            })
        );
    }

    #[test]
    fn vdagent_clipboard_image_formats_magic_and_negotiation() {
        assert_eq!(
            VdAgentClipboardFormat::from_u32(VD_AGENT_CLIPBOARD_IMAGE_BMP),
            Some(VdAgentClipboardFormat::ImageBmp)
        );
        assert_eq!(
            VdAgentClipboardFormat::from_u32(VD_AGENT_CLIPBOARD_IMAGE_TIFF),
            Some(VdAgentClipboardFormat::ImageTiff)
        );
        assert_eq!(
            VdAgentClipboardFormat::from_u32(VD_AGENT_CLIPBOARD_IMAGE_JPG),
            Some(VdAgentClipboardFormat::ImageJpg)
        );
        assert_eq!(VdAgentClipboardFormat::ImagePng.mime(), "image/png");
        assert_eq!(VdAgentClipboardFormat::ImageBmp.mime(), "image/bmp");
        assert_eq!(VdAgentClipboardFormat::ImageTiff.mime(), "image/tiff");
        assert_eq!(VdAgentClipboardFormat::ImageJpg.mime(), "image/jpeg");

        // Magic-byte verification matches upstream e36ff2f26e protocol rules.
        assert!(VdAgentClipboardFormat::ImagePng.matches_magic(&PNG_MAGIC));
        assert!(!VdAgentClipboardFormat::ImagePng.matches_magic(b"BM123456"));
        assert!(VdAgentClipboardFormat::ImageBmp.matches_magic(b"BM\x00\x00"));
        assert!(!VdAgentClipboardFormat::ImageBmp.matches_magic(b"PNG"));
        assert!(VdAgentClipboardFormat::ImageTiff.matches_magic(b"II*\0rest"));
        assert!(VdAgentClipboardFormat::ImageTiff.matches_magic(b"MM\0*rest"));
        assert!(!VdAgentClipboardFormat::ImageTiff.matches_magic(b"II\0*"));
        assert!(VdAgentClipboardFormat::ImageJpg.matches_magic(b"\xff\xd8\xff\xe0"));
        assert!(!VdAgentClipboardFormat::ImageJpg.matches_magic(b"\xff\xd8\x00"));

        // Preferred selection order: Text > PNG > BMP > TIFF > JPEG.
        assert_eq!(
            VdAgentClipboardFormat::select_preferred(&[
                VD_AGENT_CLIPBOARD_IMAGE_JPG,
                VD_AGENT_CLIPBOARD_IMAGE_BMP,
                VD_AGENT_CLIPBOARD_IMAGE_PNG,
            ]),
            Some(VdAgentClipboardFormat::ImagePng)
        );
        assert_eq!(
            VdAgentClipboardFormat::select_preferred(&[
                VD_AGENT_CLIPBOARD_IMAGE_JPG,
                VD_AGENT_CLIPBOARD_IMAGE_TIFF,
            ]),
            Some(VdAgentClipboardFormat::ImageTiff)
        );
        assert_eq!(VdAgentClipboardFormat::select_preferred(&[99, 100]), None);

        // Grab with [JPG, PNG] selects PNG; grab with only [BMP] requests BMP; grab with only [TIFF] skips.
        let mut st = VdAgentClipboardState::default();
        let grab_png = encode_clipboard_grab(
            0,
            &[VD_AGENT_CLIPBOARD_IMAGE_JPG, VD_AGENT_CLIPBOARD_IMAGE_PNG],
            true,
        )
        .unwrap();
        let (mt, req) = st.handle_guest_grab(&grab_png, true).unwrap();
        assert_eq!(mt, VD_AGENT_CLIPBOARD_REQUEST);
        assert_eq!(req, vec![0, 0, 0, 0, 2, 0, 0, 0]);

        let grab_bmp_only =
            encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_IMAGE_BMP], true).unwrap();
        let (mt_bmp, req_bmp) = st.handle_guest_grab(&grab_bmp_only, true).unwrap();
        assert_eq!(mt_bmp, VD_AGENT_CLIPBOARD_REQUEST);
        assert_eq!(
            req_bmp,
            vec![0, 0, 0, 0, VD_AGENT_CLIPBOARD_IMAGE_BMP as u8, 0, 0, 0]
        );
        assert!(VdAgentClipboardFormat::ImageBmp.is_bridge_supported());
        assert!(!VdAgentClipboardFormat::ImageTiff.is_bridge_supported());
        assert!(!VdAgentClipboardFormat::ImageJpg.is_bridge_supported());

        let grab_tiff_only =
            encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_IMAGE_TIFF], true).unwrap();
        assert!(st.handle_guest_grab(&grab_tiff_only, true).is_none());
    }

    fn decode_test_png(png: &[u8]) -> (u32, u32, u8, Vec<u8>) {
        assert!(png.starts_with(&PNG_MAGIC), "missing PNG magic");
        let mut pos = 8usize;
        let mut width = 0u32;
        let mut height = 0u32;
        let mut color_type = 0u8;
        let mut idat = Vec::new();
        while pos + 12 <= png.len() {
            let len =
                u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
            let ctype = &png[pos + 4..pos + 8];
            let data = &png[pos + 8..pos + 8 + len];
            match ctype {
                b"IHDR" => {
                    assert_eq!(len, 13);
                    width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                    height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                    assert_eq!(data[8], 8);
                    color_type = data[9];
                }
                b"IDAT" => idat.extend_from_slice(data),
                b"IEND" => break,
                _ => {}
            }
            pos += 12 + len;
        }
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&idat).expect("valid zlib IDAT");
        let ch = match color_type {
            2 => 3usize,
            6 => 4usize,
            other => panic!("unexpected PNG color_type {other}"),
        };
        let row_bytes = width as usize * ch;
        let mut pixels = Vec::with_capacity(row_bytes * height as usize);
        for row in raw.chunks_exact(row_bytes + 1) {
            assert_eq!(row[0], 0);
            pixels.extend_from_slice(&row[1..]);
        }
        (width, height, color_type, pixels)
    }

    fn make_dib_header(
        dib_size: u32,
        width: i32,
        height: i32,
        bpp: u16,
        compression: u32,
    ) -> Vec<u8> {
        let mut dib = vec![0u8; dib_size as usize];
        dib[0..4].copy_from_slice(&dib_size.to_le_bytes());
        dib[4..8].copy_from_slice(&width.to_le_bytes());
        dib[8..12].copy_from_slice(&height.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&bpp.to_le_bytes());
        dib[16..20].copy_from_slice(&compression.to_le_bytes());
        dib
    }

    fn wrap_bm_file(dib_and_pixels: &[u8], pixel_offset_from_dib: usize) -> Vec<u8> {
        let off_bits = (14 + pixel_offset_from_dib) as u32;
        let file_size = (14 + dib_and_pixels.len()) as u32;
        let mut out = Vec::with_capacity(14 + dib_and_pixels.len());
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&file_size.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&off_bits.to_le_bytes());
        out.extend_from_slice(dib_and_pixels);
        out
    }

    #[test]
    fn bmp_and_cf_dib_transcode_to_png_formats() {
        // 1. 24-bit bottom-up BMP (3x2, odd width exercises 4-byte row padding: 9 -> 12 B/row)
        let mut dib24 = make_dib_header(40, 3, 2, 24, BMP_COMPRESSION_RGB);
        // Bottom row (y=1): [Blue, Green, Red] in BGR + 3 padding bytes
        dib24.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0]);
        // Top row (y=0): [White, Black, Yellow(R=255,G=255,B=0)] in BGR + 3 padding bytes
        dib24.extend_from_slice(&[255, 255, 255, 0, 0, 0, 0, 255, 255, 0, 0, 0]);
        let bmp24 = wrap_bm_file(&dib24, 40);
        let png24 = bmp_or_dib_to_png(&bmp24).expect("24-bit bottom-up BMP");
        let (w, h, ct, px) = decode_test_png(&png24);
        assert_eq!((w, h, ct), (3, 2, 2));
        assert_eq!(
            px,
            vec![
                255, 255, 255, 0, 0, 0, 255, 255, 0, // y=0
                0, 0, 255, 0, 255, 0, 255, 0, 0, // y=1
            ]
        );

        // 2. 32-bit top-down BMP (2x1, height = -1) with real alpha channel
        let mut dib32_td = make_dib_header(40, 2, -1, 32, BMP_COMPRESSION_RGB);
        dib32_td.extend_from_slice(&[10, 20, 30, 128, 40, 50, 60, 255]); // BGRA
        let bmp32_td = wrap_bm_file(&dib32_td, 40);
        let png32_td = bmp_or_dib_to_png(&bmp32_td).expect("32-bit top-down BMP");
        let (w, h, ct, px) = decode_test_png(&png32_td);
        assert_eq!((w, h, ct), (2, 1, 6));
        assert_eq!(px, vec![30, 20, 10, 128, 60, 50, 40, 255]);

        // 3. Raw headerless Windows CF_DIB (32-bit BGRX with all alpha=0 -> opaque RGB PNG)
        let mut cf_dib = make_dib_header(40, 2, 1, 32, BMP_COMPRESSION_RGB);
        cf_dib.extend_from_slice(&[1, 2, 3, 0, 4, 5, 6, 0]);
        assert!(VdAgentClipboardFormat::ImageBmp.matches_magic(&cf_dib));
        let png_dib = bmp_or_dib_to_png(&cf_dib).expect("headerless CF_DIB");
        let (w, h, ct, px) = decode_test_png(&png_dib);
        assert_eq!((w, h, ct), (2, 1, 2));
        assert_eq!(px, vec![3, 2, 1, 6, 5, 4]);

        // 4. 32-bit BI_BITFIELDS (dib_size=40 + 12-byte custom RGBX masks: R=low byte, G=byte1, B=byte2)
        let mut bf_dib = make_dib_header(40, 1, -1, 32, BMP_COMPRESSION_BITFIELDS);
        bf_dib.extend_from_slice(&0x0000_00FFu32.to_le_bytes()); // R
        bf_dib.extend_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        bf_dib.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // B
        bf_dib.extend_from_slice(&0x0033_2211u32.to_le_bytes()); // R=0x11, G=0x22, B=0x33
        let png_bf = bmp_or_dib_to_png(&bf_dib).expect("32-bit BI_BITFIELDS CF_DIB");
        let (w, h, ct, px) = decode_test_png(&png_bf);
        assert_eq!((w, h, ct), (1, 1, 2));
        assert_eq!(px, vec![0x11, 0x22, 0x33]);

        // 5. End-to-end vdagent guest grab (BMP only) -> request -> CF_DIB data -> GrabPng
        let mut st = VdAgentClipboardState::default();
        let grab = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_IMAGE_BMP], true).unwrap();
        let (mt, req) = st.handle_guest_grab(&grab, true).unwrap();
        assert_eq!(mt, VD_AGENT_CLIPBOARD_REQUEST);
        assert_eq!(
            req,
            vec![0, 0, 0, 0, VD_AGENT_CLIPBOARD_IMAGE_BMP as u8, 0, 0, 0]
        );
        let data_frame =
            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_IMAGE_BMP, &cf_dib, true).unwrap();
        match st.handle_guest_data(&data_frame, true, VD_AGENT_CAP_CLIPBOARD_SELECTION) {
            Some(ClipboardEvent::GrabPng { selection: 0, png }) => {
                let (w, h, ct, px) = decode_test_png(&png);
                assert_eq!((w, h, ct), (2, 1, 2));
                assert_eq!(px, vec![3, 2, 1, 6, 5, 4]);
            }
            other => panic!("expected transcoded GrabPng, got {other:?}"),
        }
    }

    #[test]
    fn bmp_transcoder_rejects_adversarial_and_malformed_inputs() {
        // 1. i32::MIN height (negation overflow trap)
        let bad_min_h = make_dib_header(40, 1, i32::MIN, 24, BMP_COMPRESSION_RGB);
        assert!(bmp_or_dib_to_png(&bad_min_h).is_err());

        // 2. 100000x100000 OOM attempt
        let bad_oom = make_dib_header(40, 100_000, 100_000, 32, BMP_COMPRESSION_RGB);
        assert!(bmp_or_dib_to_png(&bad_oom).is_err());

        // 3. 8192x8192 = 67M pixels > MAX_BMP_PIXELS (16M)
        let bad_pixels = make_dib_header(40, 8192, 8192, 32, BMP_COMPRESSION_RGB);
        assert!(bmp_or_dib_to_png(&bad_pixels).is_err());

        // 4. Truncated pixel buffer
        let mut trunc = make_dib_header(40, 4, 4, 24, BMP_COMPRESSION_RGB);
        trunc.extend_from_slice(&[0u8; 10]);
        assert!(bmp_or_dib_to_png(&trunc).is_err());

        // 5. Bad bfOffBits overlapping header or past EOF
        let dib = make_dib_header(40, 1, 1, 32, BMP_COMPRESSION_RGB);
        let mut bad_off = wrap_bm_file(&dib, 40);
        bad_off[10..14].copy_from_slice(&20u32.to_le_bytes()); // < 54
        assert!(bmp_or_dib_to_png(&bad_off).is_err());
        bad_off[10..14].copy_from_slice(&9999u32.to_le_bytes()); // > len
        assert!(bmp_or_dib_to_png(&bad_off).is_err());

        // 6. Unsupported compression (BI_RLE8 = 1)
        let mut rle = make_dib_header(40, 2, 2, 24, 1);
        rle.extend_from_slice(&[0u8; 32]);
        assert!(bmp_or_dib_to_png(&rle).is_err());

        // 7. Overlapping and non-contiguous BI_BITFIELDS masks
        let mut bad_mask = make_dib_header(40, 1, 1, 32, BMP_COMPRESSION_BITFIELDS);
        bad_mask.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
        bad_mask.extend_from_slice(&0x00FF_0000u32.to_le_bytes()); // overlaps R
        bad_mask.extend_from_slice(&0x0000_00FFu32.to_le_bytes());
        bad_mask.extend_from_slice(&[0u8; 4]);
        assert!(bmp_or_dib_to_png(&bad_mask).is_err());

        let mut non_contig = make_dib_header(40, 1, 1, 32, BMP_COMPRESSION_BITFIELDS);
        non_contig.extend_from_slice(&0x0000_0101u32.to_le_bytes()); // non-contiguous
        non_contig.extend_from_slice(&0x0000_FF00u32.to_le_bytes());
        non_contig.extend_from_slice(&0x00FF_0000u32.to_le_bytes());
        non_contig.extend_from_slice(&[0u8; 4]);
        assert!(bmp_or_dib_to_png(&non_contig).is_err());
    }

    #[test]
    fn vdagent_parser_rejects_malformed_frames_and_bounds_control_messages() {
        // 1. Invalid VDIChunkHeader port is rejected immediately.
        let mut decoder = VdiChunkStreamDecoder::default();
        let mut bad_port = Vec::new();
        bad_port.extend_from_slice(&99u32.to_le_bytes());
        bad_port.extend_from_slice(&4u32.to_le_bytes());
        bad_port.extend_from_slice(&[0u8; 4]);
        assert!(decoder.push_bytes(&bad_port, |_, _| Ok(())).is_err());

        // 2. Invalid VDAgentMessage protocol version is rejected before allocating body.
        let mut reasm = VdiMessageReassembler::default();
        let mut bad_proto = Vec::new();
        bad_proto.extend_from_slice(&2u32.to_le_bytes()); // protocol != 1
        bad_proto.extend_from_slice(&VD_AGENT_CLIPBOARD_RELEASE.to_le_bytes());
        bad_proto.extend_from_slice(&0u64.to_le_bytes());
        bad_proto.extend_from_slice(&1024u32.to_le_bytes());
        assert!(reasm.push_chunk(&bad_proto).is_err());

        // 3. Oversized non-clipboard control message (> 128 KiB) is drained in O(1) memory.
        let mut reasm2 = VdiMessageReassembler::default();
        let mut big_ctrl = Vec::new();
        let oversize = MAX_CONTROL_MESSAGE_BYTES + 64;
        big_ctrl.extend_from_slice(&VD_AGENT_PROTOCOL.to_le_bytes());
        big_ctrl.extend_from_slice(&VD_AGENT_CLIPBOARD_GRAB.to_le_bytes());
        big_ctrl.extend_from_slice(&0u64.to_le_bytes());
        big_ctrl.extend_from_slice(&(oversize as u32).to_le_bytes());
        assert!(reasm2.push_chunk(&big_ctrl).unwrap().is_empty());
        let drain_buf = vec![0u8; 4096];
        let mut rem = oversize;
        while rem > 0 {
            let take = rem.min(drain_buf.len());
            assert!(reasm2.push_chunk(&drain_buf[..take]).unwrap().is_empty());
            rem -= take;
        }
        assert!(reasm2.is_empty());

        // 4. 1-byte VD_AGENT_CLIPBOARD_RELEASE (without padding) is accepted; 2-byte is rejected.
        let mut st = VdAgentClipboardState::default();
        st.owners.insert(1, ClipboardOwner::Guest);
        assert_eq!(
            st.handle_guest_release(&[1], true),
            Some(ClipboardEvent::Release { selection: 1 })
        );
        assert_eq!(split_clipboard_selection(&[0, 0], true), None);

        // 5. Minimal 4-byte ANNOUNCE_CAPABILITIES (caps=0) decodes; <4 bytes rejected.
        assert_eq!(decode_announce_capabilities(&[1, 0, 0, 0]), Some((true, 0)));
        assert_eq!(decode_announce_capabilities(&[1, 0, 0]), None);
    }

    #[test]
    fn vdagent_clears_stale_guest_clipboard_on_reset_and_masks_caps_when_clipboard_off() {
        let mut st = VdAgentClipboardState::default();
        // Guest owns selection 0; host owns selection 1.
        let grab0 = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_UTF8_TEXT], true).unwrap();
        st.handle_guest_grab(&grab0, true).unwrap();
        st.handle_wayland_event(
            ClipboardEvent::Grab {
                selection: 1,
                text: "host-sel".into(),
            },
            true,
            true,
        )
        .unwrap();

        // Guest disconnect/reset clears ONLY guest-owned selection 0 and emits Release(0),
        // while preserving host-owned selection 1 for re-announcement.
        assert_eq!(
            st.clear_guest_owners(),
            vec![ClipboardEvent::Release { selection: 0 }]
        );
        assert!(st.clear_guest_owners().is_empty());
        assert_eq!(st.reannounce_host_grabs(true).len(), 1);

        // When clipboard is disabled, host_vdagent_caps retains CLIPBOARD_BY_DEMAND +
        // CLIPBOARD_SELECTION so Linux spice-vdagentd answers SECONDARY file-xfer
        // backpressure probes, while masking MAX_CLIPBOARD and keeping monitors +
        // file-xfer detailed errors intact.
        let no_clip = host_vdagent_caps(false);
        assert_ne!(no_clip & VD_AGENT_CAP_CLIPBOARD_BY_DEMAND, 0);
        assert_ne!(no_clip & VD_AGENT_CAP_CLIPBOARD_SELECTION, 0);
        assert_eq!(no_clip & VD_AGENT_CAP_MAX_CLIPBOARD, 0);
        assert_ne!(no_clip & VD_AGENT_CAP_FILE_XFER_DETAILED_ERRORS, 0);
        assert_ne!(no_clip & VD_AGENT_CAP_MONITORS_CONFIG, 0);
    }

    #[test]
    fn vdagent_keeps_last_guest_copy_across_restart_and_ignores_stale_reply() {
        let mut st = VdAgentClipboardState::default();

        // Guest grabs PNG, then immediately grabs UTF-8 before the PNG reply arrives.
        let grab_png = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_IMAGE_PNG], true).unwrap();
        let (mt1, _) = st.handle_guest_grab(&grab_png, true).unwrap();
        assert_eq!(mt1, VD_AGENT_CLIPBOARD_REQUEST);

        let grab_txt = encode_clipboard_grab(0, &[VD_AGENT_CLIPBOARD_UTF8_TEXT], true).unwrap();
        let (mt2, _) = st.handle_guest_grab(&grab_txt, true).unwrap();
        assert_eq!(mt2, VD_AGENT_CLIPBOARD_REQUEST);

        // Stale PNG reply for the earlier grab is ignored without clearing pending_request!
        let stale_png =
            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_IMAGE_PNG, b"\x89PNG\r\n\x1a\nx", true)
                .unwrap();
        assert!(st.handle_guest_data(&stale_png, true, 0).is_none());

        // Real UTF-8 reply for the latest grab still lands!
        let fresh_txt =
            encode_clipboard_data(0, VD_AGENT_CLIPBOARD_UTF8_TEXT, "한😀".as_bytes(), true)
                .unwrap();
        assert_eq!(
            st.handle_guest_data(&fresh_txt, true, 0),
            Some(ClipboardEvent::Grab {
                selection: 0,
                text: "한😀".into(),
            })
        );

        // On guest agent restart/disconnect, delivered guest copy is promoted to Host
        // (no spurious Release) and re-announced to the restarted guest!
        assert!(st.clear_guest_owners().is_empty());
        let reannounced = st.reannounce_host_grabs(true);
        assert_eq!(reannounced.len(), 1);
        assert_eq!(reannounced[0].0, VD_AGENT_CLIPBOARD_GRAB);
        let req = encode_clipboard_request(0, VD_AGENT_CLIPBOARD_UTF8_TEXT, true).unwrap();
        let (resp_mt, resp_body) = st.handle_guest_request(&req, true, 0).unwrap();
        assert_eq!(resp_mt, VD_AGENT_CLIPBOARD);
        assert!(resp_body.ends_with("한😀".as_bytes()));
    }
}
