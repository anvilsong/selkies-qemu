//! Opt-in native QEMU D-Bus serial console (`org.qemu.console.serial.*` /
//! `org.qemu.console.hvc.*`) manager, exclusive writer lease, bounded 256 KiB
//! ring buffer, randomized-sentinel `exec`, and zero-install HID bootstrap
//! helpers.
//!
//! **Security invariant**: NEVER log `text`, `base64`, `command`, or `output`
//! payloads. Only metadata (lease ID/owner, chardev name, byte counts, exit
//! code, duration) may be emitted in tracing events.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use crate::types::{CLIPBOARD_SELECTION_CLIPBOARD, ClipboardEvent};

/// Maximum retained RX bytes in the bounded ring buffer (256 KiB).
pub const SERIAL_RING_CAPACITY: usize = 256 * 1024;
/// Default exclusive writer lease TTL (60 s).
pub const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
/// Maximum permitted exclusive writer lease TTL (300 s).
pub const MAX_LEASE_TTL_MS: u64 = 300_000;
/// Maximum long-poll wait on `GET /v1/serial/read` (10 s).
pub const MAX_READ_WAIT_MS: u64 = 10_000;
/// Maximum bytes returned by a single `GET /v1/serial/read` (64 KiB).
pub const MAX_READ_BYTES: usize = 65_536;
/// Maximum bytes accepted by a single `POST /v1/serial/write` (64 KiB).
pub const MAX_WRITE_BYTES: usize = 65_536;
/// Default `POST /v1/serial/exec` timeout (15 s).
pub const DEFAULT_EXEC_TIMEOUT_MS: u64 = 15_000;
/// Maximum `POST /v1/serial/exec` timeout (120 s).
pub const MAX_EXEC_TIMEOUT_MS: u64 = 120_000;
/// Default ephemeral bootstrap idle auto-exit timeout (5 min).
pub const DEFAULT_BOOTSTRAP_IDLE_SECS: u64 = 300;
/// Maximum ephemeral bootstrap idle auto-exit timeout (1 hour).
pub const MAX_BOOTSTRAP_IDLE_SECS: u64 = 3_600;
/// Default wait for `__SQ_READY__` during bootstrap (15 s).
pub const DEFAULT_BOOTSTRAP_READY_TIMEOUT_MS: u64 = 15_000;
/// Sentinel emitted by the ephemeral serial bridge once it has opened the UART.
pub const BOOTSTRAP_READY_SENTINEL: &str = "__SQ_READY__";
/// Sentinel emitted by the compact (<259-char) Windows `Win+R` Stage-1 loader
/// to signal it is ready to read the Stage-2 bridge loop from `COM1`.
pub const BOOTSTRAP_STAGE1_SENTINEL: &str = "__SQ_S1__";
/// Windows `Shell32` `Win+R` Run dialog `MAX_PATH` character limit.
pub const WINDOWS_RUN_DIALOG_MAX_CHARS: usize = 259;
/// Control command that cleanly terminates an ephemeral serial bridge.
pub const BOOTSTRAP_EXIT_CMD: &str = "__SQ_EXIT__";
/// Control commands that toggle in-band `SQC1` guest clipboard polling.
pub const BOOTSTRAP_CLIP_ON_CMD: &str = "__SQ_CLIP_ON__";
pub const BOOTSTRAP_CLIP_OFF_CMD: &str = "__SQ_CLIP_OFF__";

/// In-band serial clipboard frame prefix (`SQC1 T/P/R ...`).
pub const SQC1_PREFIX: &[u8] = b"SQC1 ";
/// Maximum decoded UTF-8 clipboard text carried over in-band `SQC1` (`64 KiB`).
pub const SQC1_MAX_TEXT_BYTES: usize = 64 * 1024;
/// Maximum decoded PNG clipboard image carried over in-band `SQC1` (`256 KiB`).
pub const SQC1_MAX_PNG_BYTES: usize = 256 * 1024;
/// Hard anti-OOM cap on any single `SQC1 ` line before `\n` (`400 KiB`).
const SQC1_MAX_LINE_BYTES: usize = 400 * 1024;
/// Standard 8-byte PNG signature required on `SQC1 P` frames.
const SQC1_PNG_MAGIC: [u8; 8] = *b"\x89PNG\r\n\x1a\n";

/// Computes a 20-byte SHA-1 echo-suppression digest for a clipboard payload.
pub fn sqc1_digest(kind: u8, payload: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update([kind]);
    h.update(payload);
    h.finalize().into()
}

/// Encodes `input` as standard base64 (no line breaks).
pub fn sqc1_base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Decodes standard base64 into at most `max_bytes`, rejecting invalid characters
/// or oversized payloads BEFORE allocating.
pub fn sqc1_base64_decode(raw: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let s = raw.trim();
    if s.is_empty() {
        return Some(Vec::new());
    }
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let est = (s.len() / 4).saturating_mul(3);
    if est > max_bytes.saturating_add(3) {
        return None;
    }
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(est.min(max_bytes));
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == bytes.len();
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 || pad3) && !is_last {
            return None;
        }
        if pad2 && !pad3 {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if !pad2 {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if !pad3 {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
        if out.len() > max_bytes {
            return None;
        }
    }
    Some(out)
}

/// Parses one complete `SQC1 ` line (without trailing `\r\n`) into a
/// [`ClipboardEvent`] and its SHA-1 echo-suppression digest.
pub fn parse_sqc1_frame(line: &str) -> Option<(ClipboardEvent, [u8; 20])> {
    let rest = line.trim_end_matches(['\r', '\n']).strip_prefix("SQC1 ")?;
    if rest == "R" {
        return Some((
            ClipboardEvent::Release {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
            },
            sqc1_digest(b'R', &[]),
        ));
    }
    if let Some(b64) = rest.strip_prefix("T ") {
        let decoded = sqc1_base64_decode(b64, SQC1_MAX_TEXT_BYTES)?;
        let text = String::from_utf8(decoded).ok()?;
        let digest = sqc1_digest(b'T', text.as_bytes());
        return Some((
            ClipboardEvent::Grab {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                text,
            },
            digest,
        ));
    }
    if let Some(b64) = rest.strip_prefix("P ") {
        let png = sqc1_base64_decode(b64, SQC1_MAX_PNG_BYTES)?;
        if png.len() < SQC1_PNG_MAGIC.len() || !png.starts_with(&SQC1_PNG_MAGIC) {
            return None;
        }
        let digest = sqc1_digest(b'P', &png);
        return Some((
            ClipboardEvent::GrabPng {
                selection: CLIPBOARD_SELECTION_CLIPBOARD,
                png,
            },
            digest,
        ));
    }
    None
}

/// Encodes a host [`ClipboardEvent`] into an in-band `SQC1 ` line (with `\n`)
/// and its SHA-1 digest. Non-`CLIPBOARD` selections or oversized payloads return `None`.
pub fn encode_sqc1_frame(ev: &ClipboardEvent) -> Option<(Vec<u8>, [u8; 20])> {
    match ev {
        ClipboardEvent::Grab { selection, text }
            if *selection == CLIPBOARD_SELECTION_CLIPBOARD && text.len() <= SQC1_MAX_TEXT_BYTES =>
        {
            let digest = sqc1_digest(b'T', text.as_bytes());
            let b64 = sqc1_base64_encode(text.as_bytes());
            Some((format!("SQC1 T {b64}\n").into_bytes(), digest))
        }
        ClipboardEvent::GrabPng { selection, png }
            if *selection == CLIPBOARD_SELECTION_CLIPBOARD
                && png.len() >= SQC1_PNG_MAGIC.len()
                && png.len() <= SQC1_MAX_PNG_BYTES
                && png.starts_with(&SQC1_PNG_MAGIC) =>
        {
            let digest = sqc1_digest(b'P', png);
            let b64 = sqc1_base64_encode(png);
            Some((format!("SQC1 P {b64}\n").into_bytes(), digest))
        }
        ClipboardEvent::Release { selection } if *selection == CLIPBOARD_SELECTION_CLIPBOARD => {
            Some((b"SQC1 R\n".to_vec(), sqc1_digest(b'R', &[])))
        }
        _ => None,
    }
}

/// Zero-delay streaming demuxer separating `SQC1 ` clipboard lines from normal
/// interactive shell / `exec` byte streams without holding non-`SQC1` prompts.
#[derive(Debug)]
pub struct Sqc1Demuxer {
    at_line_start: bool,
    in_sqc1: bool,
    discard_sqc1: bool,
    pending: Vec<u8>,
}

impl Default for Sqc1Demuxer {
    fn default() -> Self {
        Self {
            at_line_start: true,
            in_sqc1: false,
            discard_sqc1: false,
            pending: Vec::new(),
        }
    }
}

impl Sqc1Demuxer {
    /// Feeds raw serial RX bytes, appending normal shell bytes to `shell_out`
    /// and complete `SQC1 ...` lines (without trailing newline) to `sqc1_out`.
    pub fn push(&mut self, input: &[u8], shell_out: &mut Vec<u8>, sqc1_out: &mut Vec<String>) {
        for &b in input {
            if self.in_sqc1 {
                if b == b'\n' {
                    if !self.discard_sqc1
                        && let Ok(line) = std::str::from_utf8(&self.pending)
                    {
                        sqc1_out.push(line.trim_end_matches('\r').to_string());
                    }
                    self.pending.clear();
                    self.in_sqc1 = false;
                    self.discard_sqc1 = false;
                    self.at_line_start = true;
                } else if !self.discard_sqc1 {
                    if self.pending.len() < SQC1_MAX_LINE_BYTES {
                        self.pending.push(b);
                    } else {
                        self.pending.clear();
                        self.discard_sqc1 = true;
                    }
                }
                continue;
            }
            if self.at_line_start {
                let idx = self.pending.len();
                if idx < SQC1_PREFIX.len() && b == SQC1_PREFIX[idx] {
                    self.pending.push(b);
                    if self.pending.len() == SQC1_PREFIX.len() {
                        self.in_sqc1 = true;
                        self.at_line_start = false;
                    }
                    continue;
                }
                if !self.pending.is_empty() {
                    shell_out.extend_from_slice(&self.pending);
                    self.pending.clear();
                }
                shell_out.push(b);
                self.at_line_start = b == b'\n';
            } else {
                shell_out.push(b);
                if b == b'\n' {
                    self.at_line_start = true;
                }
            }
        }
    }
}

/// Sender used to request an out-of-band `Chardev.SendBreak()` on the D-Bus loop.
pub type BreakSender = mpsc::Sender<oneshot::Sender<Result<(), String>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SerialShell {
    Posix,
    Powershell,
    Cmd,
}

impl SerialShell {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "posix" | "sh" | "bash" | "zsh" => Ok(Self::Posix),
            "powershell" | "pwsh" => Ok(Self::Powershell),
            "cmd" => Ok(Self::Cmd),
            other => Err(format!(
                "invalid shell {other:?}; expected posix, powershell, or cmd"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapOs {
    Windows,
    Macos,
    Linux,
}

impl BootstrapOs {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "windows" | "win" => Ok(Self::Windows),
            "macos" | "darwin" | "mac" => Ok(Self::Macos),
            "linux" => Ok(Self::Linux),
            other => Err(format!(
                "invalid os {other:?}; expected windows, macos, or linux"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Linux => "linux",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapSpec {
    pub os: BootstrapOs,
    pub shell: &'static str,
    pub exec_shell: SerialShell,
    /// Pure-ASCII command line to launch in the guest's native shell/run dialog.
    /// For Windows `Win+R`, this is strictly `<= 259` chars (`MAX_PATH`) Stage 1.
    pub command_line: String,
    /// Optional Stage-2 line sent over the serial stream once Stage 1 emits
    /// [`BOOTSTRAP_STAGE1_SENTINEL`] (used on Windows so `Win+R` never truncates).
    pub stage2_serial_line: Option<String>,
}

/// Builds the zero-install, pure-ASCII ephemeral serial bridge command line for
/// `os`/`shell` with bounded `idle_timeout_secs` auto-exit and `__SQ_EXIT__`
/// teardown.
///
/// - **Windows**: inbox PowerShell 5.1 + `.NET System.IO.Ports.SerialPort` on
///   `COM1` (2-stage: `<= 259`-char `Win+R` stage-1 loader + stage-2 loop sent
///   over `COM1`, pure ASCII, zero disk files).
/// - **macOS**: stock `/bin/zsh` + `stty -f /dev/cu.serial1 115200 raw -echo`
///   (ZERO Python, ZERO Swift, ZERO Xcode CLT stubs!).
/// - **Linux**: stock `/bin/bash` + `stty -F /dev/ttyS0 115200 raw -echo`.
pub fn build_bootstrap_spec(
    os: BootstrapOs,
    requested_shell: Option<&str>,
    idle_timeout_secs: u64,
) -> Result<BootstrapSpec, String> {
    let idle = idle_timeout_secs.clamp(10, MAX_BOOTSTRAP_IDLE_SECS);
    match os {
        BootstrapOs::Windows => {
            let shell = match requested_shell
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None | Some("powershell") | Some("pwsh") => "powershell",
                Some("cmd") => "cmd",
                Some(other) => {
                    return Err(format!(
                        "unsupported Windows bootstrap shell {other:?}; expected powershell or cmd"
                    ));
                }
            };
            // Two-stage zero-install Windows COM1 bootstrap (ZERO Add-Type / csc.exe / disk files!):
            // - Stage 1 (<= 259 chars for Win+R MAX_PATH limit): opens COM1, emits
            //   `__SQ_S1__`, reads one line from COM1, and evaluates Stage 2 in-memory.
            // - Stage 2 (sent over COM1): configures 250 ms polling ReadTimeout, emits
            //   `__SQ_READY__`, handles interactive exec + in-band `SQC1` clipboard sync
            //   using inbox System.Windows.Forms.Clipboard (PowerShell 5.1 is STA by default).
            let command_line = format!(
                "powershell -NoP -W Hidden -c \"$p=New-Object IO.Ports.SerialPort COM1,115200;$p.ReadTimeout=15000;$p.Open();$p.WriteLine('{s1}');iex $p.ReadLine();$p.Close()\"",
                s1 = BOOTSTRAP_STAGE1_SENTINEL,
            );
            let stage2_serial_line = format!(
                concat!(
                    "[void][Reflection.Assembly]::LoadWithPartialName('System.Windows.Forms');",
                    "[void][Reflection.Assembly]::LoadWithPartialName('System.Drawing');",
                    "$ab=[AppDomain]::CurrentDomain.DefineDynamicAssembly((New-Object Reflection.AssemblyName q),'Run');",
                    "$tb=$ab.DefineDynamicModule('q').DefineType('Q','Public,Class');",
                    "[void]$tb.DefinePInvokeMethod('GetClipboardSequenceNumber','user32.dll','Public,Static,PinvokeImpl',[Reflection.CallingConventions]::Standard,[uint32],[Type[]]@(),[Runtime.InteropServices.CallingConvention]::Winapi,[Runtime.InteropServices.CharSet]::Auto);",
                    "$Q=$tb.CreateType();$lastSeq=$Q::GetClipboardSequenceNumber();",
                    "$p.ReadTimeout=250;$p.WriteTimeout=60000;$p.DtrEnable=$true;$p.RtsEnable=$true;",
                    "$ce=$false;$sh='';$sha=[Security.Cryptography.SHA1]::Create();",
                    "$p.WriteLine('{ready}');",
                    "$last=[DateTime]::UtcNow;",
                    "while(([DateTime]::UtcNow-$last).TotalSeconds -lt {idle}){{",
                    "try{{$line=$p.ReadLine()}}catch [TimeoutException]{{",
                    "if($ce){{try{{$seq=$Q::GetClipboardSequenceNumber();if($seq -ne $lastSeq){{$lastSeq=$seq;",
                    "if([Windows.Forms.Clipboard]::ContainsText()){{$t=[Windows.Forms.Clipboard]::GetText();$b=[Text.Encoding]::UTF8.GetBytes($t);if($b.Length -le 65536){{$h=[BitConverter]::ToString($sha.ComputeHash($b));if($h -ne $sh){{$sh=$h;$p.WriteLine('SQC1 T '+[Convert]::ToBase64String($b))}}}}}}",
                    "elseif([Windows.Forms.Clipboard]::ContainsImage()){{$im=[Windows.Forms.Clipboard]::GetImage();$ms=New-Object IO.MemoryStream;$im.Save($ms,[Drawing.Imaging.ImageFormat]::Png);$b=$ms.ToArray();$ms.Dispose();$im.Dispose();if($b.Length -le 262144){{$h=[BitConverter]::ToString($sha.ComputeHash($b));if($h -ne $sh){{$sh=$h;$p.WriteLine('SQC1 P '+[Convert]::ToBase64String($b))}}}}}}",
                    "}}}}catch{{}}}}continue}};",
                    "$last=[DateTime]::UtcNow;",
                    "$line=$line.TrimEnd(\"`r\");",
                    "if($line -eq '{exit_cmd}'){{break}};",
                    "if($line -eq '{clip_on}'){{$ce=$true;$lastSeq=$Q::GetClipboardSequenceNumber();continue}};",
                    "if($line -eq '{clip_off}'){{$ce=$false;continue}};",
                    "if($line.StartsWith('SQC1 T ')){{$b=[Convert]::FromBase64String($line.Substring(7));$sh=[BitConverter]::ToString($sha.ComputeHash($b));$t=[Text.Encoding]::UTF8.GetString($b);for($i=0;$i -lt 3;$i++){{try{{[Windows.Forms.Clipboard]::SetText($t);$lastSeq=$Q::GetClipboardSequenceNumber();break}}catch{{Start-Sleep -Milliseconds 20}}}};continue}};",
                    "if($line.StartsWith('SQC1 P ')){{$b=[Convert]::FromBase64String($line.Substring(7));$sh=[BitConverter]::ToString($sha.ComputeHash($b));$ms=New-Object IO.MemoryStream(,$b);$im=[Drawing.Image]::FromStream($ms);for($i=0;$i -lt 3;$i++){{try{{[Windows.Forms.Clipboard]::SetImage($im);$lastSeq=$Q::GetClipboardSequenceNumber();break}}catch{{Start-Sleep -Milliseconds 20}}}};try{{$im.Dispose();$ms.Dispose()}}catch{{}};continue}};",
                    "if($line -eq 'SQC1 R'){{$sh='';try{{[Windows.Forms.Clipboard]::Clear();$lastSeq=$Q::GetClipboardSequenceNumber()}}catch{{}};continue}};",
                    "if([string]::IsNullOrWhiteSpace($line)){{continue}};",
                    "try{{$out=(Invoke-Expression $line *>&1 | Out-String);if($out.Length -gt 0){{$p.Write($out)}}}}",
                    "catch{{$p.WriteLine($_.ToString())}}",
                    "}}\r\n"
                ),
                ready = BOOTSTRAP_READY_SENTINEL,
                idle = idle,
                exit_cmd = BOOTSTRAP_EXIT_CMD,
                clip_on = BOOTSTRAP_CLIP_ON_CMD,
                clip_off = BOOTSTRAP_CLIP_OFF_CMD,
            );
            Ok(BootstrapSpec {
                os,
                shell,
                exec_shell: SerialShell::Powershell,
                command_line,
                stage2_serial_line: Some(stage2_serial_line),
            })
        }
        BootstrapOs::Macos => {
            let shell = match requested_shell
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None | Some("zsh") => "zsh",
                Some("sh") => "sh",
                Some("bash") => "bash",
                Some(other) => {
                    return Err(format!(
                        "unsupported macOS bootstrap shell {other:?}; expected zsh, sh, or bash"
                    ));
                }
            };
            // Stock /bin/zsh owns the `read -r -t 0.25` single-writer loop on
            // /dev/cu.serial1 (0666, inbox Apple16X50Serial.kext) + optional
            // zero-disk JXA `coproc` clipboard watcher (ZERO Python/Swift/CLT).
            let exec_cmd = if shell == "zsh" {
                "eval \"$l\"".to_string()
            } else {
                format!("/bin/{shell} -c \"$l\"")
            };
            let inner = format!(
                concat!(
                    "stty -f /dev/cu.serial1 115200 raw -echo; exec </dev/cu.serial1 >/dev/cu.serial1 2>&1; ",
                    "__sq_jxa=\"ObjC.import(\\\"AppKit\\\");ObjC.import(\\\"Foundation\\\");const pb=$.NSPasteboard.generalPasteboard,out=$.NSFileHandle.fileHandleWithStandardOutput;let lc=pb.changeCount;while(true){{$.NSThread.sleepForTimeInterval(0.25);const cc=pb.changeCount;if(cc===lc)continue;lc=cc;const s=pb.stringForType($.NSPasteboardTypeString);if(!s.isNil()){{const d=s.dataUsingEncoding($.NSUTF8StringEncoding);if(d.length>0&&d.length<=65536){{const b=ObjC.unwrap(d.base64EncodedStringWithOptions(0));out.writeData($(\\\"SQC1 T \\\"+b+\\\"\\\\n\\\").dataUsingEncoding($.NSUTF8StringEncoding));continue}}}}let pd=pb.dataForType($.NSPasteboardTypePNG);if(pd.isNil()){{const td=pb.dataForType($.NSPasteboardTypeTIFF);if(!td.isNil()&&td.length<=262144){{const r=$.NSBitmapImageRep.imageRepWithData(td);if(!r.isNil())pd=r.representationUsingTypeProperties($.NSBitmapImageFileTypePNG,$({{}}))}}}}if(!pd.isNil()&&pd.length>8&&pd.length<=262144){{const b=ObjC.unwrap(pd.base64EncodedStringWithOptions(0));out.writeData($(\\\"SQC1 P \\\"+b+\\\"\\\\n\\\").dataUsingEncoding($.NSUTF8StringEncoding))}}}}\"; ",
                    "__sq_cpid=0; __sq_idle=0; printf '{ready}\\n'; ",
                    "while [ $__sq_idle -lt {idle_ticks} ]; do ",
                    "if IFS= read -r -t 0.25 l; then ",
                    "__sq_idle=0; l=${{l%$'\\r'}}; ",
                    "[ \"$l\" = '{exit_cmd}' ] && break; ",
                    "if [ \"$l\" = '{clip_on}' ]; then [ $__sq_cpid -eq 0 ] && {{ coproc /usr/bin/osascript -l JavaScript -e \"$__sq_jxa\" 2>/dev/null; __sq_cpid=$!; }}; continue; fi; ",
                    "if [ \"$l\" = '{clip_off}' ]; then [ $__sq_cpid -gt 0 ] && {{ kill $__sq_cpid 2>/dev/null; __sq_cpid=0; }}; continue; fi; ",
                    "if [[ \"$l\" == 'SQC1 T '* ]]; then printf '%s' \"${{l#SQC1 T }}\" | /usr/bin/base64 -D | LANG=en_US.UTF-8 /usr/bin/pbcopy 2>/dev/null; continue; fi; ",
                    "if [[ \"$l\" == 'SQC1 P '* ]]; then /usr/bin/osascript -l JavaScript -e \"ObjC.import('AppKit');ObjC.import('Foundation');const d=$.NSData.alloc.initWithBase64EncodedStringOptions($('${{l#SQC1 P }}'),0);if(!d.isNil()){{const p=$.NSPasteboard.generalPasteboard;p.clearContents;p.setDataForType(d,$.NSPasteboardTypePNG)}}\" 2>/dev/null; continue; fi; ",
                    "[ -z \"$l\" ] && continue; {exec_cmd}; ",
                    "else __sq_idle=$((__sq_idle+1)); fi; ",
                    "if [ $__sq_cpid -gt 0 ]; then while IFS= read -r -t 0 -p __sq_cl 2>/dev/null; do printf '%s\\n' \"$__sq_cl\"; done; fi; ",
                    "done; [ $__sq_cpid -gt 0 ] && kill $__sq_cpid 2>/dev/null"
                ),
                ready = BOOTSTRAP_READY_SENTINEL,
                idle_ticks = idle.saturating_mul(4),
                exit_cmd = BOOTSTRAP_EXIT_CMD,
                clip_on = BOOTSTRAP_CLIP_ON_CMD,
                clip_off = BOOTSTRAP_CLIP_OFF_CMD,
                exec_cmd = exec_cmd,
            );
            let command_line = format!("/bin/zsh -c '{}' &", inner.replace('\'', "'\\''"));
            Ok(BootstrapSpec {
                os,
                shell,
                exec_shell: SerialShell::Posix,
                command_line,
                stage2_serial_line: None,
            })
        }
        BootstrapOs::Linux => {
            let shell = match requested_shell
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                None | Some("bash") => "bash",
                Some("sh") => "sh",
                Some("zsh") => "zsh",
                Some(other) => {
                    return Err(format!(
                        "unsupported Linux bootstrap shell {other:?}; expected bash, sh, or zsh"
                    ));
                }
            };
            let inner = format!(
                "stty -F /dev/ttyS0 115200 raw -echo; exec </dev/ttyS0 >/dev/ttyS0 2>&1; printf '{ready}\\n'; while IFS= read -r -t {idle} l; do l=${{l%$'\\r'}}; [ \"$l\" = '{exit_cmd}' ] && break; [ -z \"$l\" ] && continue; eval \"$l\"; done",
                ready = BOOTSTRAP_READY_SENTINEL,
                idle = idle,
                exit_cmd = BOOTSTRAP_EXIT_CMD,
            );
            let command_line = format!("/bin/bash -c '{}' &", inner.replace('\'', "'\\''"));
            Ok(BootstrapSpec {
                os,
                shell,
                exec_shell: SerialShell::Posix,
                command_line,
                stage2_serial_line: None,
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SerialLeaseView {
    pub lease_id: String,
    pub owner: String,
    pub expires_in_ms: u64,
}

/// Read-only lease summary exposed by `GET /v1/serial/status` (intentionally
/// omits `lease_id` so read-only callers cannot hijack another writer's lease).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SerialLeaseStatus {
    pub owner: String,
    pub expires_in_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SerialStatus {
    pub enabled: bool,
    pub attached: bool,
    pub chardev: Option<String>,
    pub rx_cursor: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub lease: Option<SerialLeaseStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialReadResult {
    pub cursor: u64,
    pub bytes: Vec<u8>,
    pub dropped_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SerialExecResult {
    pub ok: bool,
    pub exit_code: i32,
    pub output: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SerialError {
    BadRequest(String),
    Conflict(String),
    Unavailable(String),
}

impl SerialError {
    pub fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Conflict(_) => 409,
            Self::Unavailable(_) => 503,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::BadRequest(m) | Self::Conflict(m) | Self::Unavailable(m) => m,
        }
    }
}

#[derive(Debug, Clone)]
struct SerialLeaseState {
    lease_id: String,
    owner: String,
    expires_at: Instant,
}

struct SerialState {
    enabled: bool,
    attached: bool,
    chardev: Option<String>,
    ring: VecDeque<u8>,
    rx_cursor: u64,
    tx_bytes: u64,
    rx_bytes: u64,
    lease: Option<SerialLeaseState>,
    writer_tx: Option<mpsc::Sender<Vec<u8>>>,
    break_tx: Option<BreakSender>,
    /// Tracks whether the active session was bootstrapped with a PowerShell COM1
    /// bridge so `shell="cmd"` can transparently dispatch `cmd.exe /d /c ...`.
    bootstrapped_powershell: bool,
    /// Optional host clipboard sink (`to_wayland`) for in-band `SQC1` guest→host sync.
    clipboard_to_wayland: Option<mpsc::Sender<ClipboardEvent>>,
    /// Per-session in-band `SQC1` clipboard sync toggle (dies with lease/disconnect).
    clipboard_sync_enabled: bool,
    /// Per-session guest→host direction toggle (default `true`).
    clipboard_guest_to_host: bool,
    /// SHA-1 echo-suppression digests for the last host→guest and guest→host payloads.
    last_host_clip_digest: Option<[u8; 20]>,
    last_guest_clip_digest: Option<[u8; 20]>,
}

impl SerialState {
    fn prune_expired_lease(&mut self, now: Instant) {
        if let Some(lease) = &self.lease
            && now >= lease.expires_at
        {
            info!(
                target: "serial",
                owner = %lease.owner,
                "serial console lease expired"
            );
            self.lease = None;
            self.clipboard_sync_enabled = false;
        }
    }

    fn lease_status(&self, now: Instant) -> Option<SerialLeaseStatus> {
        self.lease.as_ref().and_then(|l| {
            let rem = l.expires_at.saturating_duration_since(now);
            if rem.is_zero() {
                None
            } else {
                Some(SerialLeaseStatus {
                    owner: l.owner.clone(),
                    expires_in_ms: u64::try_from(rem.as_millis()).unwrap_or(u64::MAX),
                })
            }
        })
    }

    fn append_rx(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.rx_bytes = self.rx_bytes.saturating_add(chunk.len() as u64);
        self.rx_cursor = self.rx_cursor.saturating_add(chunk.len() as u64);
        if chunk.len() >= SERIAL_RING_CAPACITY {
            self.ring.clear();
            self.ring
                .extend(&chunk[chunk.len() - SERIAL_RING_CAPACITY..]);
            return;
        }
        let overflow = (self.ring.len() + chunk.len()).saturating_sub(SERIAL_RING_CAPACITY);
        if overflow > 0 {
            self.ring.drain(..overflow);
        }
        self.ring.extend(chunk.iter().copied());
    }
}

/// Manages a single QEMU D-Bus serial console attachment, bounded RX ring,
/// exclusive writer lease, and framed command execution.
pub struct SerialConsoleManager {
    state: Mutex<SerialState>,
    rx_notify: Notify,
}

impl SerialConsoleManager {
    pub fn new(enabled: bool) -> Self {
        Self {
            state: Mutex::new(SerialState {
                enabled,
                attached: false,
                chardev: None,
                ring: VecDeque::with_capacity(4096),
                rx_cursor: 0,
                tx_bytes: 0,
                rx_bytes: 0,
                lease: None,
                writer_tx: None,
                break_tx: None,
                bootstrapped_powershell: false,
                clipboard_to_wayland: None,
                clipboard_sync_enabled: false,
                clipboard_guest_to_host: true,
                last_host_clip_digest: None,
                last_guest_clip_digest: None,
            }),
            rx_notify: Notify::new(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).enabled
    }

    pub fn status(&self) -> SerialStatus {
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prune_expired_lease(now);
        SerialStatus {
            enabled: guard.enabled,
            attached: guard.attached,
            chardev: guard.chardev.clone(),
            rx_cursor: guard.rx_cursor,
            tx_bytes: guard.tx_bytes,
            rx_bytes: guard.rx_bytes,
            lease: guard.lease_status(now),
        }
    }

    pub fn set_bootstrapped_powershell(&self, active: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.bootstrapped_powershell = active;
    }

    /// Installs or clears the Wayland clipboard sink for in-band `SQC1` guest→host sync.
    pub fn set_clipboard_to_wayland(&self, tx: Option<mpsc::Sender<ClipboardEvent>>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.clipboard_to_wayland = tx;
    }

    /// Toggles per-session in-band `SQC1` clipboard sync and notifies the guest
    /// bridge (`__SQ_CLIP_ON__` / `__SQ_CLIP_OFF__`) if attached.
    pub fn set_clipboard_sync(&self, enabled: bool, guest_to_host: bool) {
        let writer_tx = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.clipboard_sync_enabled = enabled;
            guard.clipboard_guest_to_host = guest_to_host;
            if !enabled {
                guard.last_host_clip_digest = None;
                guard.last_guest_clip_digest = None;
            }
            guard.writer_tx.clone()
        };
        if let Some(tx) = writer_tx {
            let cmd = if enabled && guest_to_host {
                format!("{BOOTSTRAP_CLIP_ON_CMD}\n")
            } else {
                format!("{BOOTSTRAP_CLIP_OFF_CMD}\n")
            };
            let _ = tx.try_send(cmd.into_bytes());
        }
    }

    /// Forwards a host clipboard update into the guest over the attached serial
    /// stream as an in-band `SQC1` frame when `clipboard_sync_enabled` is true,
    /// suppressing echoes of the last guest→host payload via SHA-1 digest.
    pub fn notify_host_clipboard(&self, ev: &ClipboardEvent) -> bool {
        let Some((wire, digest)) = encode_sqc1_frame(ev) else {
            return false;
        };
        let writer_tx = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.clipboard_sync_enabled {
                return false;
            }
            if guard.last_guest_clip_digest == Some(digest)
                || guard.last_host_clip_digest == Some(digest)
            {
                return false;
            }
            guard.last_host_clip_digest = Some(digest);
            guard.last_guest_clip_digest = None;
            guard.writer_tx.clone()
        };
        writer_tx.is_some_and(|tx| tx.try_send(wire).is_ok())
    }

    /// Processes a demuxed `SQC1 ` line from the guest, suppressing echoes of
    /// the last host→guest payload and forwarding to `clipboard_to_wayland`.
    pub fn handle_guest_sqc1_line(&self, line: &str) -> bool {
        let Some((ev, digest)) = parse_sqc1_frame(line) else {
            return false;
        };
        let sink = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.clipboard_sync_enabled || !guard.clipboard_guest_to_host {
                return false;
            }
            if guard.last_host_clip_digest == Some(digest)
                || guard.last_guest_clip_digest == Some(digest)
            {
                return false;
            }
            guard.last_guest_clip_digest = Some(digest);
            guard.last_host_clip_digest = None;
            guard.clipboard_to_wayland.clone()
        };
        sink.is_some_and(|tx| tx.try_send(ev).is_ok())
    }

    /// Revokes any active writer lease (used on VM checkpoint rollback so stale
    /// pre-rollback sessions cannot execute commands against the restored state).
    pub fn revoke_all_leases(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = guard.lease.take() {
            info!(
                target: "serial",
                owner = %old.owner,
                "revoked serial console lease on VM state change"
            );
        }
        guard.bootstrapped_powershell = false;
        guard.clipboard_sync_enabled = false;
    }

    /// Extends the active lease so an in-flight `exec` never expires mid-command.
    fn extend_lease_for_exec(
        &self,
        lease_id: &str,
        min_remaining: Duration,
    ) -> Result<(), SerialError> {
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prune_expired_lease(now);
        match guard.lease.as_mut() {
            Some(cur) if cur.lease_id == lease_id => {
                let target = now + min_remaining.min(Duration::from_millis(MAX_LEASE_TTL_MS));
                if cur.expires_at < target {
                    cur.expires_at = target;
                }
                Ok(())
            }
            Some(cur) => Err(SerialError::Conflict(format!(
                "serial console lease held by another owner {:?}",
                cur.owner
            ))),
            None => Err(SerialError::Conflict(
                "no active serial console lease; acquire via POST /v1/serial/lease".to_string(),
            )),
        }
    }

    /// Acquires a new exclusive writer lease or renews the active lease when
    /// `lease_id` matches the current holder. Returns `409 Conflict` if another
    /// non-expired lease is active.
    pub fn acquire_or_renew_lease(
        &self,
        owner: &str,
        lease_id: Option<&str>,
        ttl_ms: Option<u64>,
    ) -> Result<SerialLeaseView, SerialError> {
        let owner = owner.trim();
        if owner.is_empty() || owner.len() > 128 {
            return Err(SerialError::BadRequest(
                "owner must be 1..=128 non-empty characters".to_string(),
            ));
        }
        let ttl = ttl_ms.unwrap_or(DEFAULT_LEASE_TTL_MS);
        if ttl == 0 || ttl > MAX_LEASE_TTL_MS {
            return Err(SerialError::BadRequest(format!(
                "ttl_ms must be between 1 and {MAX_LEASE_TTL_MS}"
            )));
        }
        let now = Instant::now();
        let expires_at = now + Duration::from_millis(ttl);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prune_expired_lease(now);

        if let Some(current) = guard.lease.as_mut() {
            if lease_id.is_some_and(|id| id == current.lease_id) {
                current.expires_at = expires_at;
                current.owner = owner.to_string();
                let view = SerialLeaseView {
                    lease_id: current.lease_id.clone(),
                    owner: current.owner.clone(),
                    expires_in_ms: ttl,
                };
                info!(
                    target: "serial",
                    owner = %view.owner,
                    ttl_ms = ttl,
                    "renewed serial console lease"
                );
                return Ok(view);
            }
            return Err(SerialError::Conflict(format!(
                "serial console lease already held by {:?}",
                current.owner
            )));
        }

        let new_id = random_hex(16)?;
        guard.lease = Some(SerialLeaseState {
            lease_id: new_id.clone(),
            owner: owner.to_string(),
            expires_at,
        });
        info!(
            target: "serial",
            owner = %owner,
            ttl_ms = ttl,
            "acquired serial console lease"
        );
        Ok(SerialLeaseView {
            lease_id: new_id,
            owner: owner.to_string(),
            expires_in_ms: ttl,
        })
    }

    pub fn release_lease(&self, lease_id: &str) -> bool {
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prune_expired_lease(now);
        if guard
            .lease
            .as_ref()
            .is_some_and(|current| current.lease_id == lease_id)
        {
            if let Some(old) = guard.lease.take() {
                info!(
                    target: "serial",
                    owner = %old.owner,
                    "released serial console lease"
                );
            }
            let was_clip = guard.clipboard_sync_enabled;
            guard.clipboard_sync_enabled = false;
            if was_clip && let Some(tx) = guard.writer_tx.as_ref() {
                let _ = tx.try_send(format!("{BOOTSTRAP_CLIP_OFF_CMD}\n").into_bytes());
            }
            return true;
        }
        false
    }

    pub fn validate_lease(&self, lease_id: &str) -> Result<(), SerialError> {
        if lease_id.is_empty() {
            return Err(SerialError::Conflict(
                "missing or expired serial console lease".to_string(),
            ));
        }
        let now = Instant::now();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prune_expired_lease(now);
        match &guard.lease {
            Some(cur) if cur.lease_id == lease_id => Ok(()),
            Some(cur) => Err(SerialError::Conflict(format!(
                "serial console lease held by another owner {:?}",
                cur.owner
            ))),
            None => Err(SerialError::Conflict(
                "no active serial console lease; acquire via POST /v1/serial/lease".to_string(),
            )),
        }
    }

    /// Runs an attached `UnixStream` session until EOF, I/O error, or `shutdown`.
    /// Callers (e.g. `dbus/display.rs`) can invoke this inside a reconnect loop.
    pub async fn run_session(
        &self,
        chardev_name: String,
        stream: UnixStream,
        break_tx: Option<BreakSender>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        let (mut reader, mut writer) = stream.into_split();
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.attached = true;
            guard.chardev = Some(chardev_name.clone());
            guard.writer_tx = Some(tx);
            guard.break_tx = break_tx;
        }
        info!(
            target: "serial",
            chardev = %chardev_name,
            "attached native QEMU D-Bus serial console stream"
        );

        let write_loop = async {
            while let Some(chunk) = rx.recv().await {
                if let Err(err) = writer.write_all(&chunk).await {
                    return Err(format!("serial stream write error: {err}"));
                }
            }
            Ok::<(), String>(())
        };

        let read_loop = async {
            let mut buf = [0u8; 4096];
            let mut demux = Sqc1Demuxer::default();
            let mut shell_chunk = Vec::with_capacity(4096);
            let mut sqc1_lines = Vec::new();
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) => return Ok::<(), String>(()),
                    Ok(n) => {
                        shell_chunk.clear();
                        sqc1_lines.clear();
                        demux.push(&buf[..n], &mut shell_chunk, &mut sqc1_lines);
                        for line in sqc1_lines.drain(..) {
                            let _ = self.handle_guest_sqc1_line(&line);
                        }
                        if !shell_chunk.is_empty() {
                            {
                                let mut guard =
                                    self.state.lock().unwrap_or_else(|e| e.into_inner());
                                guard.append_rx(&shell_chunk);
                            }
                            self.rx_notify.notify_waiters();
                        }
                    }
                    Err(err) => return Err(format!("serial stream read error: {err}")),
                }
            }
        };

        let mut sd = shutdown.clone();
        let shutdown_wait = async move {
            loop {
                if *sd.borrow() {
                    return;
                }
                if sd.changed().await.is_err() {
                    return;
                }
            }
        };

        let outcome = tokio::select! {
            res = read_loop => res,
            res = write_loop => res,
            _ = shutdown_wait => Ok(()),
        };

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.attached = false;
            guard.writer_tx = None;
            guard.break_tx = None;
            guard.bootstrapped_powershell = false;
            guard.clipboard_sync_enabled = false;
        }
        match &outcome {
            Ok(()) => info!(
                target: "serial",
                chardev = %chardev_name,
                "detached native QEMU D-Bus serial console stream"
            ),
            Err(err) => warn!(
                target: "serial",
                chardev = %chardev_name,
                err = %err,
                "serial console stream ended with error"
            ),
        }
        outcome
    }

    /// Writes raw bytes to the attached serial console after validating `lease_id`.
    pub async fn write(&self, lease_id: &str, data: &[u8]) -> Result<(usize, u64), SerialError> {
        if data.len() > MAX_WRITE_BYTES {
            return Err(SerialError::BadRequest(format!(
                "write payload exceeds maximum {MAX_WRITE_BYTES} bytes"
            )));
        }
        let (writer_tx, rx_cursor) = {
            let now = Instant::now();
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.prune_expired_lease(now);
            match &guard.lease {
                Some(cur) if cur.lease_id == lease_id => {}
                Some(cur) => {
                    return Err(SerialError::Conflict(format!(
                        "serial console lease held by another owner {:?}",
                        cur.owner
                    )));
                }
                None => {
                    return Err(SerialError::Conflict(
                        "no active serial console lease; acquire via POST /v1/serial/lease"
                            .to_string(),
                    ));
                }
            }
            let tx = guard.writer_tx.clone().ok_or_else(|| {
                SerialError::Unavailable("serial console is not attached".to_string())
            })?;
            (tx, guard.rx_cursor)
        };

        if data.is_empty() {
            return Ok((0, rx_cursor));
        }

        writer_tx
            .send(data.to_vec())
            .await
            .map_err(|_| SerialError::Unavailable("serial console writer closed".to_string()))?;

        let new_cursor = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.tx_bytes = guard.tx_bytes.saturating_add(data.len() as u64);
            guard.rx_cursor
        };
        debug!(
            target: "serial",
            bytes = data.len(),
            "wrote bytes to serial console"
        );
        Ok((data.len(), new_cursor))
    }

    /// Reads bytes from the bounded 256 KiB RX ring buffer starting at `since`.
    /// When no bytes are immediately available and `wait_ms > 0`, blocks via
    /// `tokio::sync::Notify` (zero polling).
    pub async fn read(&self, since: u64, wait_ms: u64, max_bytes: usize) -> SerialReadResult {
        let wait_ms = wait_ms.min(MAX_READ_WAIT_MS);
        let max_bytes = max_bytes.clamp(1, MAX_READ_BYTES);

        if wait_ms > 0 {
            let notified = self.rx_notify.notified();
            let has_data = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.rx_cursor > since
            };
            if !has_data {
                let _ = tokio::time::timeout(Duration::from_millis(wait_ms), notified).await;
            }
        }

        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ring_len = guard.ring.len() as u64;
        let ring_start = guard.rx_cursor.saturating_sub(ring_len);

        if since >= guard.rx_cursor {
            return SerialReadResult {
                cursor: guard.rx_cursor,
                bytes: Vec::new(),
                dropped_bytes: 0,
            };
        }

        let (start_cursor, dropped_bytes) = if since < ring_start {
            (ring_start, ring_start - since)
        } else {
            (since, 0)
        };

        let offset = (start_cursor - ring_start) as usize;
        let avail = guard.ring.len().saturating_sub(offset);
        let mut take = avail.min(max_bytes);
        // Preserve multi-byte UTF-8 boundaries when slicing mid-stream (T2-13).
        if take < avail && take > 4 {
            let mut back = 0usize;
            while back < 3 && back < take {
                let b = guard.ring[offset + take - 1 - back];
                if (b & 0xC0) != 0x80 {
                    // Found a UTF-8 lead byte (or ASCII); check if its sequence is complete.
                    let expected_len = if b < 0x80 {
                        1
                    } else if (b & 0xE0) == 0xC0 {
                        2
                    } else if (b & 0xF0) == 0xE0 {
                        3
                    } else if (b & 0xF8) == 0xF0 {
                        4
                    } else {
                        1
                    };
                    if back + 1 < expected_len {
                        take -= back + 1;
                    }
                    break;
                }
                back += 1;
            }
        }
        let mut bytes = Vec::with_capacity(take);
        for &b in guard.ring.iter().skip(offset).take(take) {
            bytes.push(b);
        }
        SerialReadResult {
            cursor: start_cursor + take as u64,
            bytes,
            dropped_bytes,
        }
    }

    /// Triggers `org.qemu.Display1.Chardev.SendBreak()` on the active serial
    /// chardev.
    pub async fn send_break(&self, lease_id: &str) -> Result<bool, SerialError> {
        self.validate_lease(lease_id)?;
        let break_tx = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.break_tx.clone().ok_or_else(|| {
                SerialError::Unavailable(
                    "serial console is not attached or break unsupported".to_string(),
                )
            })?
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        break_tx
            .send(reply_tx)
            .await
            .map_err(|_| SerialError::Unavailable("serial break channel closed".to_string()))?;
        match tokio::time::timeout(Duration::from_secs(2), reply_rx).await {
            Ok(Ok(Ok(()))) => {
                info!(target: "serial", "sent serial break");
                Ok(true)
            }
            Ok(Ok(Err(err))) => Err(SerialError::Unavailable(err)),
            Ok(Err(_)) => Err(SerialError::Unavailable(
                "serial break responder dropped".to_string(),
            )),
            Err(_) => Err(SerialError::Unavailable(
                "timed out waiting for serial break".to_string(),
            )),
        }
    }

    /// Executes `command` over the attached serial console using randomized
    /// per-call start/end sentinels so guest output cannot spoof completion.
    pub async fn exec(
        &self,
        lease_id: &str,
        command: &str,
        shell: SerialShell,
        timeout_ms: Option<u64>,
    ) -> Result<SerialExecResult, SerialError> {
        if command.trim().is_empty() {
            return Err(SerialError::BadRequest(
                "command must be non-empty".to_string(),
            ));
        }
        if command.contains('\0') || command.contains('\r') || command.contains('\n') {
            return Err(SerialError::BadRequest(
                "command must be a single line without CR, LF, or NUL characters".to_string(),
            ));
        }
        let timeout_ms = timeout_ms
            .unwrap_or(DEFAULT_EXEC_TIMEOUT_MS)
            .clamp(100, MAX_EXEC_TIMEOUT_MS);
        // Pin/extend active lease for the full exec window so another writer cannot
        // interleave commands if a long exec outlives the initial 60 s lease TTL (T2-10).
        self.extend_lease_for_exec(
            lease_id,
            Duration::from_millis(timeout_ms.saturating_add(5_000)),
        )?;
        let nonce = random_hex(8)?;
        let start_marker = format!("__SQB_{nonce}__");
        let end_prefix = format!("__SQE_{nonce}_");
        let bootstrapped_ps = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.bootstrapped_powershell
        };
        let wire_cmd = build_exec_wire_command(command, shell, &nonce, bootstrapped_ps);

        let started = Instant::now();
        let (_, mut cursor) = self.write(lease_id, wire_cmd.as_bytes()).await?;
        let deadline = started + Duration::from_millis(timeout_ms);
        let mut acc = Vec::<u8>::with_capacity(4096);

        loop {
            let text = String::from_utf8_lossy(&acc);
            if let Some((output, exit_code)) =
                parse_sentinel_output(&text, &start_marker, &end_prefix)
            {
                let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                info!(
                    target: "serial",
                    shell = ?shell,
                    exit_code,
                    output_bytes = output.len(),
                    duration_ms,
                    "serial exec completed"
                );
                return Ok(SerialExecResult {
                    ok: exit_code == 0,
                    exit_code,
                    output,
                    duration_ms,
                    timed_out: false,
                });
            }

            let now = Instant::now();
            if now >= deadline {
                let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let partial = extract_partial_output(&text, &start_marker);
                warn!(
                    target: "serial",
                    shell = ?shell,
                    output_bytes = partial.len(),
                    duration_ms,
                    "serial exec timed out"
                );
                return Ok(SerialExecResult {
                    ok: false,
                    exit_code: -1,
                    output: partial,
                    duration_ms,
                    timed_out: true,
                });
            }

            let rem_ms = u64::try_from(deadline.saturating_duration_since(now).as_millis())
                .unwrap_or(1)
                .clamp(1, 500);
            let chunk = self.read(cursor, rem_ms, MAX_READ_BYTES).await;
            cursor = chunk.cursor;
            if !chunk.bytes.is_empty() {
                acc.extend_from_slice(&chunk.bytes);
                // Keep memory bounded while preserving sentinel detection & UTF-8 boundaries (T2-13).
                if acc.len() > SERIAL_RING_CAPACITY * 2 {
                    let mut drop_n = acc.len() - SERIAL_RING_CAPACITY * 2;
                    while drop_n < acc.len() && (acc[drop_n] & 0xC0) == 0x80 {
                        drop_n += 1;
                    }
                    acc.drain(..drop_n);
                }
            }
        }
    }
}

/// Builds a shell command line whose echoed text NEVER contains the expanded
/// `__SQB_<nonce>__` or `__SQE_<nonce>_<rc>__` sentinel strings.
pub fn build_exec_wire_command(
    command: &str,
    shell: SerialShell,
    nonce: &str,
    bootstrapped_powershell: bool,
) -> String {
    match shell {
        SerialShell::Posix => {
            // Split literal via printf format so terminal echo never matches start/end markers.
            // Subshell `( eval '...' )` catches `exit N` AND isolates `#` comments from closing `)`.
            let escaped = command.replace('\'', "'\\''");
            format!(
                "printf '__SQB_%s__\\n' '{nonce}'; ( eval '{escaped}' ) 2>&1; printf '\\n__SQE_%s_%d__\\n' '{nonce}' \"$?\"\n"
            )
        }
        SerialShell::Powershell => {
            // Single-quoted ScriptBlock prevents `}` or quotes in `command` from breaking `try { ... }`.
            let escaped = command.replace('\'', "''");
            format!(
                "Write-Output ('__SQB_' + '{nonce}__'); $global:LASTEXITCODE = 0; try {{ & ([ScriptBlock]::Create('{escaped}')) }} catch {{ Write-Output $_; if (-not $global:LASTEXITCODE) {{ $global:LASTEXITCODE = 1 }} }}; $__sq_rc = if ($LASTEXITCODE -is [int] -and $LASTEXITCODE -ne 0) {{ $LASTEXITCODE }} elseif ($?) {{ 0 }} else {{ 1 }}; Write-Output ('__SQE_' + '{nonce}_' + $__sq_rc + '__')\r\n"
            )
        }
        SerialShell::Cmd => {
            if bootstrapped_powershell {
                // Inside a PowerShell COM1 bootstrap bridge, execute via cmd.exe /d /c
                // and report cmd's exact $LASTEXITCODE.
                let escaped = command.replace('\'', "''");
                format!(
                    "Write-Output ('__SQB_' + '{nonce}__'); $global:LASTEXITCODE = 0; & cmd.exe /d /c '{escaped}' 2>&1; $__sq_rc = if ($LASTEXITCODE -is [int]) {{ $LASTEXITCODE }} else {{ 0 }}; Write-Output ('__SQE_' + '{nonce}_' + $__sq_rc + '__')\r\n"
                )
            } else {
                // Raw cmd.exe serial console: caret-escape splits the echoed sentinel.
                format!(
                    "echo __SQB_^{nonce}__ & ({command}) & call echo __SQE_^{nonce}_%ERRORLEVEL%__\r\n"
                )
            }
        }
    }
}

fn parse_sentinel_output(
    text: &str,
    start_marker: &str,
    end_prefix: &str,
) -> Option<(String, i32)> {
    let start_pos = text.find(start_marker)?;
    let after_start = &text[start_pos + start_marker.len()..];
    let after_start = after_start
        .strip_prefix("\r\n")
        .or_else(|| after_start.strip_prefix('\n'))
        .unwrap_or(after_start);

    let mut search_from = 0usize;
    while let Some(rel) = after_start[search_from..].find(end_prefix) {
        let end_pos = search_from + rel;
        let tail = &after_start[end_pos + end_prefix.len()..];
        if let Some(close_rel) = tail.find("__") {
            let rc_str = &tail[..close_rel];
            if let Ok(exit_code) = rc_str.parse::<i32>() {
                let raw_out = &after_start[..end_pos];
                let cleaned = raw_out
                    .replace("\r\n", "\n")
                    .trim_end_matches('\n')
                    .to_string();
                return Some((cleaned, exit_code));
            }
        }
        search_from = end_pos + end_prefix.len();
    }
    None
}

fn extract_partial_output(text: &str, start_marker: &str) -> String {
    match text.find(start_marker) {
        Some(pos) => {
            let after = &text[pos + start_marker.len()..];
            after
                .strip_prefix("\r\n")
                .or_else(|| after.strip_prefix('\n'))
                .unwrap_or(after)
                .replace("\r\n", "\n")
        }
        None => text.replace("\r\n", "\n"),
    }
}

fn random_hex(num_bytes: usize) -> Result<String, SerialError> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::fill(&mut buf)
        .map_err(|e| SerialError::Unavailable(format!("random generator failed: {e}")))?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn lease_conflict_renew_release_and_expiry() {
        let mgr = SerialConsoleManager::new(true);
        let l1 = mgr
            .acquire_or_renew_lease("agent-a", None, Some(10_000))
            .unwrap();
        assert_eq!(l1.owner, "agent-a");
        assert!(mgr.validate_lease(&l1.lease_id).is_ok());

        // Second owner gets 409 Conflict.
        let err = mgr
            .acquire_or_renew_lease("agent-b", None, Some(10_000))
            .unwrap_err();
        assert_eq!(err.status(), 409);

        // Same lease_id renews cleanly.
        let renewed = mgr
            .acquire_or_renew_lease("agent-a", Some(&l1.lease_id), Some(20_000))
            .unwrap();
        assert_eq!(renewed.lease_id, l1.lease_id);
        assert_eq!(renewed.expires_in_ms, 20_000);

        // Release frees it for another owner.
        assert!(!mgr.release_lease("wrong-id"));
        assert!(mgr.release_lease(&l1.lease_id));
        let l2 = mgr
            .acquire_or_renew_lease("agent-b", None, Some(5_000))
            .unwrap();
        assert_eq!(l2.owner, "agent-b");

        // Forced expiry lets a third owner acquire.
        {
            let mut guard = mgr.state.lock().unwrap();
            guard.lease.as_mut().unwrap().expires_at = Instant::now() - Duration::from_secs(1);
        }
        assert_eq!(mgr.validate_lease(&l2.lease_id).unwrap_err().status(), 409);
        let l3 = mgr
            .acquire_or_renew_lease("agent-c", None, Some(5_000))
            .unwrap();
        assert_eq!(l3.owner, "agent-c");
    }

    #[tokio::test]
    async fn ring_buffer_truncation_and_dropped_bytes() {
        let mgr = SerialConsoleManager::new(true);
        {
            let mut guard = mgr.state.lock().unwrap();
            let big = vec![b'A'; SERIAL_RING_CAPACITY];
            guard.append_rx(&big);
            let tail = vec![b'B'; 1024];
            guard.append_rx(&tail);
        }
        let st = mgr.status();
        assert_eq!(st.rx_cursor, (SERIAL_RING_CAPACITY + 1024) as u64);

        let res = mgr.read(0, 0, 2048).await;
        assert_eq!(res.dropped_bytes, 1024);
        assert_eq!(res.bytes.len(), 2048);
        assert!(res.bytes.iter().all(|&b| b == b'A'));

        let tail_res = mgr.read(SERIAL_RING_CAPACITY as u64, 0, 4096).await;
        assert_eq!(tail_res.dropped_bytes, 0);
        assert_eq!(tail_res.bytes.len(), 1024);
        assert!(tail_res.bytes.iter().all(|&b| b == b'B'));
    }

    #[tokio::test]
    async fn event_driven_read_wakes_on_incoming_bytes() {
        let mgr = Arc::new(SerialConsoleManager::new(true));
        let (host_stream, mut guest_stream) = UnixStream::pair().unwrap();
        let (sd_tx, mut sd_rx) = watch::channel(false);

        let mgr_session = Arc::clone(&mgr);
        let task = tokio::spawn(async move {
            let _ = mgr_session
                .run_session(
                    "org.qemu.console.serial.0".to_string(),
                    host_stream,
                    None,
                    &mut sd_rx,
                )
                .await;
        });

        let reader_mgr = Arc::clone(&mgr);
        let read_fut = tokio::spawn(async move { reader_mgr.read(0, 5_000, 1024).await });

        tokio::time::sleep(Duration::from_millis(30)).await;
        guest_stream.write_all(b"login: ").await.unwrap();

        let res = read_fut.await.unwrap();
        assert_eq!(res.bytes, b"login: ");
        assert_eq!(res.cursor, 7);

        let _ = sd_tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn exec_parses_exit_codes_ignores_echo_and_handles_timeout() {
        let mgr = Arc::new(SerialConsoleManager::new(true));
        let (host_stream, mut guest_stream) = UnixStream::pair().unwrap();
        let (sd_tx, mut sd_rx) = watch::channel(false);

        let mgr_session = Arc::clone(&mgr);
        let session = tokio::spawn(async move {
            let _ = mgr_session
                .run_session(
                    "org.qemu.console.serial.0".to_string(),
                    host_stream,
                    None,
                    &mut sd_rx,
                )
                .await;
        });

        // Wait for attach.
        for _ in 0..50 {
            if mgr.status().attached {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(mgr.status().attached);

        let lease = mgr
            .acquire_or_renew_lease("tester", None, Some(30_000))
            .unwrap();

        // Mock guest responder: echoes raw command line, extracts nonce, and replies
        // with exit code 42 for "fail42", exit code 0 for "ok", or hangs for "hang".
        let guest_task = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            for _ in 0..3 {
                let n = guest_stream.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                let line = String::from_utf8_lossy(&buf[..n]).to_string();
                // Echo the command line verbatim (must NOT trigger sentinel match!).
                guest_stream.write_all(line.as_bytes()).await.unwrap();
                if line.contains("hang") {
                    continue;
                }
                // Extract the 16-char hex nonce between `'__SQB_%s__\n' '` and `'`.
                let nonce = line
                    .split('\'')
                    .find(|tok| tok.len() == 16 && tok.bytes().all(|b| b.is_ascii_hexdigit()))
                    .unwrap();
                if line.contains("fail42") {
                    let reply = format!("__SQB_{nonce}__\nboom\n__SQE_{nonce}_42__\n");
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                } else {
                    let reply = format!("__SQB_{nonce}__\nhello world\n__SQE_{nonce}_0__\n");
                    guest_stream.write_all(reply.as_bytes()).await.unwrap();
                }
            }
        });

        let r1 = mgr
            .exec(&lease.lease_id, "echo ok", SerialShell::Posix, Some(2_000))
            .await
            .unwrap();
        assert!(r1.ok);
        assert_eq!(r1.exit_code, 0);
        assert_eq!(r1.output, "hello world");
        assert!(!r1.timed_out);

        let r2 = mgr
            .exec(&lease.lease_id, "fail42", SerialShell::Posix, Some(2_000))
            .await
            .unwrap();
        assert!(!r2.ok);
        assert_eq!(r2.exit_code, 42);
        assert_eq!(r2.output, "boom");
        assert!(!r2.timed_out);

        let r3 = mgr
            .exec(&lease.lease_id, "hang", SerialShell::Posix, Some(150))
            .await
            .unwrap();
        assert!(!r3.ok);
        assert!(r3.timed_out);

        let _ = sd_tx.send(true);
        let _ = session.await;
        let _ = guest_task.await;
    }

    #[test]
    fn bootstrap_specs_are_pure_ascii_and_avoid_macos_clt_stubs() {
        let win = build_bootstrap_spec(BootstrapOs::Windows, Some("powershell"), 300).unwrap();
        assert!(win.command_line.is_ascii());
        assert!(
            win.command_line.len() <= WINDOWS_RUN_DIALOG_MAX_CHARS,
            "Windows Win+R Stage-1 command ({} chars) exceeds MAX_PATH ({})",
            win.command_line.len(),
            WINDOWS_RUN_DIALOG_MAX_CHARS
        );
        assert!(win.command_line.contains(BOOTSTRAP_STAGE1_SENTINEL));
        let stage2 = win
            .stage2_serial_line
            .as_deref()
            .expect("Windows bootstrap requires Stage-2 serial payload");
        assert!(stage2.is_ascii());
        assert!(stage2.contains(BOOTSTRAP_READY_SENTINEL));
        assert!(stage2.contains(BOOTSTRAP_EXIT_CMD));
        assert!(stage2.ends_with("\r\n"));

        let mac_zsh = build_bootstrap_spec(BootstrapOs::Macos, Some("zsh"), 300).unwrap();
        assert!(mac_zsh.command_line.is_ascii());
        assert!(mac_zsh.stage2_serial_line.is_none());
        assert!(mac_zsh.command_line.contains("/dev/cu.serial1"));
        assert!(mac_zsh.command_line.contains(BOOTSTRAP_READY_SENTINEL));
        assert!(mac_zsh.command_line.contains(BOOTSTRAP_EXIT_CMD));
        let lower = mac_zsh.command_line.to_ascii_lowercase();
        assert!(
            !lower.contains("python"),
            "macOS bootstrap must not use python"
        );
        assert!(
            !lower.contains("swift"),
            "macOS bootstrap must not use swift"
        );

        let lin = build_bootstrap_spec(BootstrapOs::Linux, Some("bash"), 120).unwrap();
        assert!(lin.command_line.is_ascii());
        assert!(lin.stage2_serial_line.is_none());
        assert!(lin.command_line.contains("/dev/ttyS0"));
    }

    #[test]
    fn wire_commands_never_contain_expanded_sentinels() {
        let nonce = "0123456789abcdef";
        let start = format!("__SQB_{nonce}__");
        let end_pref = format!("__SQE_{nonce}_");
        for (shell, boot_ps) in [
            (SerialShell::Posix, false),
            (SerialShell::Powershell, true),
            (SerialShell::Cmd, true),
            (SerialShell::Cmd, false),
        ] {
            let cmd = build_exec_wire_command("whoami", shell, nonce, boot_ps);
            assert!(
                !cmd.contains(&start),
                "wire cmd for {shell:?} leaked start sentinel"
            );
            assert!(
                !cmd.contains(&end_pref),
                "wire cmd for {shell:?} leaked end sentinel"
            );
        }
    }

    #[tokio::test]
    async fn exec_rejects_multiline_and_preserves_utf8_boundaries() {
        let mgr = SerialConsoleManager::new(true);
        let lease = mgr
            .acquire_or_renew_lease("tester", None, Some(5_000))
            .unwrap();
        let err = mgr
            .exec(&lease.lease_id, "echo a\necho b", SerialShell::Posix, None)
            .await
            .unwrap_err();
        assert_eq!(err.status(), 400);

        // POSIX eval isolates `# comment`, PowerShell ScriptBlock isolates `}`.
        let posix = build_exec_wire_command(
            "echo hi # comment",
            SerialShell::Posix,
            "0123456789abcdef",
            false,
        );
        assert!(posix.contains("eval 'echo hi # comment'"));
        let ps = build_exec_wire_command(
            "Write-Output '}'",
            SerialShell::Powershell,
            "0123456789abcdef",
            true,
        );
        assert!(ps.contains("[ScriptBlock]::Create('Write-Output ''}''')"));

        // UTF-8 boundary preservation on read(max_bytes) (T2-13).
        {
            let mut guard = mgr.state.lock().unwrap();
            // "aaaa" (4 bytes) + "€" (3 bytes: E2 82 AC) + "z" (1 byte)
            guard.append_rx("aaaa€z".as_bytes());
        }
        let r1 = mgr.read(0, 0, 5).await; // 5 bytes would split "€" -> backs off to 4
        assert_eq!(std::str::from_utf8(&r1.bytes).unwrap(), "aaaa");
        let r2 = mgr.read(r1.cursor, 0, 10).await;
        assert_eq!(std::str::from_utf8(&r2.bytes).unwrap(), "€z");

        // revoke_all_leases clears active lease (T2-09).
        mgr.revoke_all_leases();
        assert!(mgr.validate_lease(&lease.lease_id).is_err());
    }

    #[test]
    fn sqc1_demux_1000_concurrent_exec_storm_echo_suppression_caps_and_zero_add_type() {
        // 1. Windows Stage-2 uses zero Add-Type / csc.exe; macOS uses zsh coproc single-writer.
        let win = build_bootstrap_spec(BootstrapOs::Windows, Some("powershell"), 300).unwrap();
        let win_s2 = win.stage2_serial_line.unwrap();
        assert!(
            !win_s2.contains("Add-Type"),
            "Windows Stage-2 must not use Add-Type"
        );
        assert!(win_s2.contains("LoadWithPartialName('System.Windows.Forms')"));
        assert!(win_s2.contains("GetClipboardSequenceNumber"));
        assert!(win_s2.contains("DefineDynamicAssembly"));
        assert!(win_s2.contains("WriteTimeout=60000"));
        assert!(win_s2.contains("SQC1 T "));
        let mac = build_bootstrap_spec(BootstrapOs::Macos, Some("zsh"), 300).unwrap();
        assert!(
            mac.command_line
                .contains("coproc /usr/bin/osascript -l JavaScript")
        );
        assert!(
            mac.command_line
                .contains("LANG=en_US.UTF-8 /usr/bin/pbcopy")
        );

        // 2. 1,000-iteration concurrent exec + SQC1 clipboard storm -> 100% byte-exact shell output!
        let mut demux = Sqc1Demuxer::default();
        let mut shell_out = Vec::new();
        let mut sqc1_out = Vec::new();
        let mut expected_shell = Vec::new();
        let mut raw_stream = Vec::new();
        for i in 0..1000u32 {
            let line = format!("exec-line-{i}: ok\n");
            expected_shell.extend_from_slice(line.as_bytes());
            raw_stream.extend_from_slice(line.as_bytes());
            let b64 = sqc1_base64_encode(format!("clip-{i}").as_bytes());
            raw_stream.extend_from_slice(format!("SQC1 T {b64}\n").as_bytes());
        }
        // Feed in odd 13-byte chunks to stress line-start prefix boundary splitting.
        for chunk in raw_stream.chunks(13) {
            demux.push(chunk, &mut shell_out, &mut sqc1_out);
        }
        assert_eq!(shell_out, expected_shell);
        assert_eq!(sqc1_out.len(), 1000);
        let (ev0, _) = parse_sqc1_frame(&sqc1_out[0]).unwrap();
        assert_eq!(
            ev0,
            ClipboardEvent::Grab {
                selection: 0,
                text: "clip-0".into()
            }
        );

        // 3. PNG magic & 256 KiB / 64 KiB caps enforced.
        let mut good_png = SQC1_PNG_MAGIC.to_vec();
        good_png.extend_from_slice(b"payload");
        let good_png_line = format!("SQC1 P {}", sqc1_base64_encode(&good_png));
        assert!(matches!(
            parse_sqc1_frame(&good_png_line),
            Some((ClipboardEvent::GrabPng { selection: 0, .. }, _))
        ));
        let bad_png_line = format!("SQC1 P {}", sqc1_base64_encode(b"NOT_PNG_HEADER"));
        assert!(parse_sqc1_frame(&bad_png_line).is_none());
        let big_text = "a".repeat(SQC1_MAX_TEXT_BYTES + 1);
        assert!(
            encode_sqc1_frame(&ClipboardEvent::Grab {
                selection: 0,
                text: big_text
            })
            .is_none()
        );

        // 4. 100-toggle host <-> guest echo suppression: zero echo loops.
        let mgr = SerialConsoleManager::new(true);
        let (wl_tx, mut wl_rx) = mpsc::channel(16);
        let (ser_tx, mut ser_rx) = mpsc::channel(16);
        mgr.set_clipboard_to_wayland(Some(wl_tx));
        {
            let mut g = mgr.state.lock().unwrap();
            g.writer_tx = Some(ser_tx);
        }
        mgr.set_clipboard_sync(true, true);
        let _ = ser_rx.try_recv(); // __SQ_CLIP_ON__

        for i in 0..100u32 {
            let text = format!("toggle-{i}");
            let ev = ClipboardEvent::Grab {
                selection: 0,
                text: text.clone(),
            };
            // Host -> guest sends once; guest echoing same payload back is suppressed.
            assert!(mgr.notify_host_clipboard(&ev));
            let wire = ser_rx.try_recv().unwrap();
            let line = std::str::from_utf8(&wire).unwrap().trim_end();
            assert!(!mgr.handle_guest_sqc1_line(line));
            assert!(wl_rx.try_recv().is_err());

            // Fresh guest copy -> forwarded once; host echoing same payload back is suppressed.
            let g_text = format!("guest-{i}");
            let g_line = format!("SQC1 T {}", sqc1_base64_encode(g_text.as_bytes()));
            assert!(mgr.handle_guest_sqc1_line(&g_line));
            assert_eq!(
                wl_rx.try_recv().unwrap(),
                ClipboardEvent::Grab {
                    selection: 0,
                    text: g_text.clone(),
                }
            );
            assert!(!mgr.notify_host_clipboard(&ClipboardEvent::Grab {
                selection: 0,
                text: g_text,
            }));
            assert!(ser_rx.try_recv().is_err());
        }

        // 5. Explicit A -> B -> A round-trip in BOTH directions (regression test for
        //    stale-digest suppression when returning to a previously seen payload).
        let ev_a = ClipboardEvent::Grab {
            selection: 0,
            text: "alpha-A".into(),
        };
        let line_a = format!("SQC1 T {}", sqc1_base64_encode(b"alpha-A"));
        let ev_b = ClipboardEvent::Grab {
            selection: 0,
            text: "beta-B".into(),
        };
        let line_b = format!("SQC1 T {}", sqc1_base64_encode(b"beta-B"));

        // Host A -> Guest B -> Host A must NOT drop the second Host A!
        assert!(mgr.notify_host_clipboard(&ev_a));
        assert!(ser_rx.try_recv().is_ok());
        assert!(!mgr.handle_guest_sqc1_line(&line_a)); // echo suppressed
        assert!(mgr.handle_guest_sqc1_line(&line_b)); // guest copies B
        assert_eq!(wl_rx.try_recv().unwrap(), ev_b);
        assert!(!mgr.notify_host_clipboard(&ev_b)); // echo suppressed
        assert!(mgr.notify_host_clipboard(&ev_a)); // host re-copies A -> ACCEPTED!
        assert!(ser_rx.try_recv().is_ok());

        // Reverse: Guest B -> Host A -> Guest B (100 alternating A/B steps).
        for step in 0..100u32 {
            if step % 2 == 0 {
                assert!(mgr.handle_guest_sqc1_line(&line_b));
                assert_eq!(wl_rx.try_recv().unwrap(), ev_b);
                assert!(!mgr.notify_host_clipboard(&ev_b));
            } else {
                assert!(mgr.notify_host_clipboard(&ev_a));
                assert!(ser_rx.try_recv().is_ok());
                assert!(!mgr.handle_guest_sqc1_line(&line_a));
            }
        }
    }
}
