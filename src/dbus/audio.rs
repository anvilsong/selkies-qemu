//! Guest audio ingestion for `BACKEND=dbus`.
//!
//! Supports BOTH:
//! 1. Native QEMU `-audiodev dbus` (`org.qemu.Display1.Audio` ->
//!    `org.qemu.Display1.AudioOutListener.Write`), eliminating `/run/audio.py`
//!    and `WEB=Y` dependency when configured, and
//! 2. Legacy raw 48 kHz `s16le` stereo PCM Unix socket (`AUDIO_SOCKET`, e.g.
//!    `/run/shm/audio.sock`).
//!
//! Both paths enforce strict 4-byte stereo `s16le` frame alignment
//! (`PCM_FRAME_BYTES = 4`) and feed a byte- and chunk-bounded drop-oldest queue
//! (`PCM_QUEUE_CAPACITY = 16`, `PCM_QUEUE_MAX_BYTES = 7680` = 40 ms) into
//! `pacat` (`sq_audio` PulseAudio null-sink) with an 8 KiB Linux pipe buffer
//! so slow downstream playback never backpressures QEMU or accumulates
//! standing latency.

use std::collections::VecDeque;
use std::os::fd::AsFd;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::dbus::wire::{
    DBUS_FLAG_NO_REPLY_EXPECTED, DBUS_TYPE_METHOD_CALL, DBusConn, DBusMessage, DBusVal, DBusWriter,
    enc_byte_array, encode_get_all_interfaces_reply, unix_socketpair_handover,
};
use crate::selkies::{PULSE_SINK_NAME, PULSE_SOCK};

pub const DBUS_AUDIO_OBJ: &str = "/org/qemu/Display1/Audio";
pub const DBUS_AUDIO_IFACE: &str = "org.qemu.Display1.Audio";
pub const VIRTUAL_MIC_SOURCE: &str = "SelkiesVirtualMic";

pub const PCM_SAMPLE_RATE: u32 = 48_000;
pub const PCM_CHANNELS: u32 = 2;
/// One 16-bit little-endian stereo PCM frame (2 bytes * 2 channels).
pub const PCM_FRAME_BYTES: usize = 4;
/// Bounded chunk-count depth between audio producer and `pacat`; drops oldest on overflow.
pub const PCM_QUEUE_CAPACITY: usize = 16;
/// Maximum total queued playback bytes (`40 ms` @ 48 kHz stereo `s16le` = 7,680 B).
/// Bounding by bytes absorbs bursty small chunks with 0 drops while strictly
/// capping standing audio latency.
pub const PCM_QUEUE_MAX_BYTES: usize = 7_680;
/// Target Linux pipe buffer size for `pacat` stdin (`8 KiB` = 42.7 ms of
/// 48 kHz stereo `s16le` PCM, 8x smaller than the 64 KiB / 341.3 ms default).
pub const PACAT_PIPE_BYTES: usize = 8_192;
/// Maximum buffered microphone bytes (~500 ms @ 48 kHz s16le stereo) in the
/// non-blocking `AudioInListener` ring buffer.
pub const MIC_RING_CAPACITY: usize = 48_000 * PCM_FRAME_BYTES / 2;

/// PCM stream format negotiated via `org.qemu.Display1.AudioOutListener.Init`
/// (defaults to 48 kHz stereo `s16le` for `AUDIO_SOCKET` and initial boot prime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    pub rate: u32,
    pub channels: u32,
    pub pacat_format: &'static str,
    pub frame_bytes: usize,
}

impl Default for PcmFormat {
    fn default() -> Self {
        Self {
            rate: PCM_SAMPLE_RATE,
            channels: PCM_CHANNELS,
            pacat_format: "s16le",
            frame_bytes: PCM_FRAME_BYTES,
        }
    }
}

impl PcmFormat {
    /// Returns a 10 ms silence buffer size aligned to `frame_bytes`.
    pub fn prime_silence_bytes(self) -> usize {
        let frames = (self.rate as usize / 100).max(1);
        frames.saturating_mul(self.frame_bytes.max(1))
    }
}

/// Parses `org.qemu.Display1.AudioOutListener.Init(id: t, bits: y, is_signed: b,
/// is_float: b, freq: u, nchannels: y, bytes_per_frame: u, bytes_per_second: u,
/// be: b)` (40-byte aligned D-Bus body) into a validated [`PcmFormat`].
pub fn parse_audio_init_format(body: &[u8]) -> Option<PcmFormat> {
    if body.len() < 40 {
        return None;
    }
    let bits = body[8];
    let is_signed = u32::from_le_bytes(body[12..16].try_into().ok()?) != 0;
    let is_float = u32::from_le_bytes(body[16..20].try_into().ok()?) != 0;
    let freq = u32::from_le_bytes(body[20..24].try_into().ok()?);
    let nchannels = u32::from(body[24]);
    let bytes_per_frame = u32::from_le_bytes(body[28..32].try_into().ok()?) as usize;
    let be = u32::from_le_bytes(body[36..40].try_into().ok()?) != 0;

    if !(8_000..=192_000).contains(&freq) || !(1..=8).contains(&nchannels) {
        return None;
    }

    let pacat_format = match (bits, is_signed, is_float, be) {
        (32, _, true, false) => "float32le",
        (32, _, true, true) => "float32be",
        (16, true, false, false) => "s16le",
        (16, true, false, true) => "s16be",
        (32, true, false, false) => "s32le",
        (32, true, false, true) => "s32be",
        (24, true, false, false) => "s24le",
        (24, true, false, true) => "s24be",
        (8, false, false, _) => "u8",
        _ => return None,
    };

    let expected_frame = (usize::from(bits) / 8).saturating_mul(nchannels as usize);
    let frame_bytes = if bytes_per_frame > 0 && bytes_per_frame <= 64 {
        bytes_per_frame
    } else {
        expected_frame.max(1)
    };

    Some(PcmFormat {
        rate: freq,
        channels: nchannels,
        pacat_format,
        frame_bytes,
    })
}

/// Accumulates arbitrary PCM byte chunks and emits strictly frame-aligned chunks.
pub struct FrameAligner {
    frame_bytes: usize,
    rem: Vec<u8>,
}

impl Default for FrameAligner {
    fn default() -> Self {
        Self {
            frame_bytes: PCM_FRAME_BYTES,
            rem: Vec::new(),
        }
    }
}

impl FrameAligner {
    pub fn set_frame_bytes(&mut self, frame_bytes: usize) {
        let fb = frame_bytes.max(1);
        if self.frame_bytes != fb {
            self.frame_bytes = fb;
            self.rem.clear();
        }
    }

    pub fn push(&mut self, incoming: &[u8]) -> Option<Vec<u8>> {
        if incoming.is_empty() {
            return None;
        }
        if self.rem.is_empty() {
            // Fast path (steady state): no carried partial frame, so copy only
            // the whole frames once and stash the (usually empty) tail.
            let whole = (incoming.len() / self.frame_bytes) * self.frame_bytes;
            self.rem.extend_from_slice(&incoming[whole..]);
            return (whole > 0).then(|| incoming[..whole].to_vec());
        }
        let mut combined = Vec::with_capacity(self.rem.len() + incoming.len());
        combined.extend_from_slice(&self.rem);
        combined.extend_from_slice(incoming);
        let whole = (combined.len() / self.frame_bytes) * self.frame_bytes;
        self.rem.clear();
        self.rem.extend_from_slice(&combined[whole..]);
        if whole == 0 {
            return None;
        }
        combined.truncate(whole);
        Some(combined)
    }

    /// Owned variant of [`Self::push`]: when no partial frame is carried over
    /// (the steady state for QEMU's frame-aligned `AudioOutListener.Write`),
    /// returns `incoming` itself with ZERO allocation or copy.
    pub fn push_owned(&mut self, mut incoming: Vec<u8>) -> Option<Vec<u8>> {
        if !self.rem.is_empty() {
            return self.push(&incoming);
        }
        let whole = (incoming.len() / self.frame_bytes) * self.frame_bytes;
        self.rem.extend_from_slice(&incoming[whole..]);
        incoming.truncate(whole);
        (whole > 0).then_some(incoming)
    }

    pub fn clear(&mut self) {
        self.rem.clear();
    }
}

/// Extracts the `ay` PCM payload of `AudioOutListener.Write(t id, ay data)`
/// by shifting it in place inside the owned message body (no allocation).
fn take_write_pcm(msg: &mut DBusMessage) -> Option<Vec<u8>> {
    if msg.body.len() < 12 {
        return None;
    }
    let len = u32::from_le_bytes(msg.body[8..12].try_into().ok()?) as usize;
    let end = 12usize.checked_add(len)?;
    if end > msg.body.len() {
        return None;
    }
    let mut body = std::mem::take(&mut msg.body);
    body.truncate(end);
    body.drain(..12);
    Some(body)
}

/// Bounded drop-oldest async queue for aligned PCM chunks, plus an optional
/// negotiated [`PcmFormat`] watch channel for dynamic `AudioOutListener.Init`
/// sample-rate/format changes (e.g. `hda-duplex` 44.1 kHz vs 48 kHz).
pub struct PcmDropOldestQueue {
    cap: usize,
    max_bytes: usize,
    epoch: Instant,
    inner: Mutex<QueueState>,
    notify: Notify,
    format_tx: watch::Sender<PcmFormat>,
    queued_bytes_atomic: AtomicUsize,
    last_queue_age_us: AtomicU64,
    max_queue_age_us: AtomicU64,
}

struct QueueState {
    buf: VecDeque<(Vec<u8>, u64)>,
    queued_bytes: usize,
    closed: bool,
    dropped: u64,
}

/// Lock-free snapshot of playback queue occupancy and dwell-time telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioQueueTelemetry {
    pub queued_bytes: usize,
    pub last_age_us: u64,
    pub max_age_us: u64,
    pub dropped: u64,
}

impl PcmDropOldestQueue {
    pub fn new(cap: usize) -> Arc<Self> {
        Self::new_bounded(cap, PCM_QUEUE_MAX_BYTES)
    }

    pub fn new_bounded(cap: usize, max_bytes: usize) -> Arc<Self> {
        let (format_tx, _) = watch::channel(PcmFormat::default());
        Arc::new(Self {
            cap: cap.max(1),
            max_bytes: max_bytes.max(1),
            epoch: Instant::now(),
            inner: Mutex::new(QueueState {
                buf: VecDeque::with_capacity(cap.max(1)),
                queued_bytes: 0,
                closed: false,
                dropped: 0,
            }),
            notify: Notify::new(),
            format_tx,
            queued_bytes_atomic: AtomicUsize::new(0),
            last_queue_age_us: AtomicU64::new(0),
            max_queue_age_us: AtomicU64::new(0),
        })
    }

    fn now_us(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Updates the negotiated playback PCM format (clearing any queued chunks
    /// from the prior format so `pacat` never receives mismatched frames).
    pub fn set_format(&self, fmt: PcmFormat) {
        if *self.format_tx.borrow() != fmt {
            let mut g = self.inner.lock().unwrap();
            g.buf.clear();
            g.queued_bytes = 0;
            self.queued_bytes_atomic.store(0, Ordering::Relaxed);
            drop(g);
            // `send_replace` updates the stored format even before `pacat`
            // subscribes, whereas `send` is a no-op with zero receivers.
            let _ = self.format_tx.send_replace(fmt);
        }
    }

    /// Subscribes to playback PCM format updates.
    pub fn subscribe_format(&self) -> watch::Receiver<PcmFormat> {
        self.format_tx.subscribe()
    }

    /// Enqueues `chunk`, dropping the oldest queued chunks if chunk-count or
    /// total queued-byte bounds would be exceeded. Oversized singletons
    /// (`chunk.len() > max_bytes`) are trimmed to their newest frame-aligned
    /// `<= max_bytes` suffix so standing latency never exceeds the byte cap.
    pub fn push(&self, mut chunk: Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        let mut trimmed_oversized = false;
        if chunk.len() > self.max_bytes {
            let frame_bytes = self.format_tx.borrow().frame_bytes.max(1);
            let keep = if self.max_bytes >= frame_bytes {
                (self.max_bytes / frame_bytes) * frame_bytes
            } else {
                self.max_bytes
            };
            let raw_drop = chunk.len() - keep;
            let aligned_drop = if self.max_bytes >= frame_bytes {
                raw_drop.div_ceil(frame_bytes) * frame_bytes
            } else {
                raw_drop
            };
            let start = aligned_drop.min(chunk.len());
            chunk.drain(..start);
            trimmed_oversized = true;
        }
        let enqueued_us = self.now_us();
        let mut g = self.inner.lock().unwrap();
        if g.closed {
            return;
        }
        if trimmed_oversized {
            g.dropped += 1;
            if chunk.is_empty() {
                return;
            }
        }
        while g.buf.len() >= self.cap
            || (!g.buf.is_empty() && g.queued_bytes.saturating_add(chunk.len()) > self.max_bytes)
        {
            if let Some((evicted, _)) = g.buf.pop_front() {
                g.queued_bytes = g.queued_bytes.saturating_sub(evicted.len());
                g.dropped += 1;
            }
        }
        g.queued_bytes = g.queued_bytes.saturating_add(chunk.len());
        self.queued_bytes_atomic
            .store(g.queued_bytes, Ordering::Relaxed);
        g.buf.push_back((chunk, enqueued_us));
        drop(g);
        self.notify.notify_one();
    }

    /// Pops the next queued chunk, awaiting until available or closed.
    pub async fn pop(&self) -> Option<Vec<u8>> {
        loop {
            let notified = self.notify.notified();
            {
                let mut g = self.inner.lock().unwrap();
                if let Some((chunk, enqueued_us)) = g.buf.pop_front() {
                    g.queued_bytes = g.queued_bytes.saturating_sub(chunk.len());
                    self.queued_bytes_atomic
                        .store(g.queued_bytes, Ordering::Relaxed);
                    let age_us = self.now_us().saturating_sub(enqueued_us);
                    self.last_queue_age_us.store(age_us, Ordering::Relaxed);
                    self.max_queue_age_us.fetch_max(age_us, Ordering::Relaxed);
                    return Some(chunk);
                }
                if g.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    pub fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        g.closed = true;
        drop(g);
        self.notify.notify_waiters();
    }

    /// Discards any buffered PCM chunks (e.g. on `AudioOutListener.Fini` during
    /// guest reboot) without closing the queue or disturbing `pacat`'s active
    /// PulseAudio sink prime.
    pub fn clear(&self) {
        let mut g = self.inner.lock().unwrap();
        g.buf.clear();
        g.queued_bytes = 0;
        self.queued_bytes_atomic.store(0, Ordering::Relaxed);
    }

    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().unwrap().dropped
    }

    /// Returns lock-free occupancy and resets the interval peak queue-age watermark.
    pub fn take_telemetry_snapshot(&self) -> AudioQueueTelemetry {
        AudioQueueTelemetry {
            queued_bytes: self.queued_bytes_atomic.load(Ordering::Relaxed),
            last_age_us: self.last_queue_age_us.load(Ordering::Relaxed),
            max_age_us: self.max_queue_age_us.swap(0, Ordering::Relaxed),
            dropped: self.dropped_count(),
        }
    }
}

/// Strictly non-blocking bounded byte ring buffer for `org.qemu.Display1.AudioInListener.Read`.
///
/// QEMU invokes `AudioInListener.Read(id, size)` synchronously inside its audio
/// timer (`call_read_sync` in `audio/dbusaudio.c`). `drain_up_to` NEVER blocks:
/// it immediately returns up to `max_bytes` currently queued PCM bytes (or an
/// empty `Vec` on underrun). Tracks the negotiated [`PcmFormat`] via a watch
/// channel so `run_parec_mic_source` dynamically adapts `parec --rate/--channels/--format`
/// when `hda-duplex` opens at `44100` vs `48000` Hz.
pub struct MicRingBuffer {
    cap: usize,
    inner: Mutex<MicRingState>,
    format_tx: watch::Sender<PcmFormat>,
    capture_active: AtomicBool,
}

struct MicRingState {
    buf: VecDeque<u8>,
    frame_bytes: usize,
    overrun: u64,
    underrun: u64,
}

impl MicRingBuffer {
    pub fn new(cap: usize) -> Arc<Self> {
        let aligned_cap = (cap.max(PCM_FRAME_BYTES) / PCM_FRAME_BYTES) * PCM_FRAME_BYTES;
        let (format_tx, _) = watch::channel(PcmFormat::default());
        Arc::new(Self {
            cap: aligned_cap,
            inner: Mutex::new(MicRingState {
                buf: VecDeque::with_capacity(aligned_cap),
                frame_bytes: PCM_FRAME_BYTES,
                overrun: 0,
                underrun: 0,
            }),
            format_tx,
            capture_active: AtomicBool::new(true),
        })
    }

    /// Marks whether the guest audio frontend is actively capturing microphone
    /// audio. While `false`, incoming `parec` chunks are discarded silently
    /// without incrementing `overrun`.
    pub fn set_capture_active(&self, active: bool) {
        self.capture_active.store(active, Ordering::Release);
        if !active {
            self.clear();
        }
    }

    /// Updates the negotiated capture PCM format, clearing any queued bytes
    /// from the prior format and updating the dynamic frame alignment.
    pub fn set_format(&self, fmt: PcmFormat) {
        if *self.format_tx.borrow() != fmt {
            let mut g = self.inner.lock().unwrap();
            g.buf.clear();
            g.frame_bytes = fmt.frame_bytes.max(1);
            drop(g);
            let _ = self.format_tx.send(fmt);
        }
    }

    /// Subscribes to capture PCM format updates from `AudioInListener.Init`.
    pub fn subscribe_format(&self) -> watch::Receiver<PcmFormat> {
        self.format_tx.subscribe()
    }

    /// Returns the currently active capture PCM format.
    pub fn format(&self) -> PcmFormat {
        *self.format_tx.borrow()
    }

    /// Appends aligned PCM bytes, dropping the oldest bytes on overflow while
    /// preserving the active `frame_bytes` alignment.
    pub fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() || !self.capture_active.load(Ordering::Acquire) {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let fb = g.frame_bytes.max(1);
        let eff_cap = (self.cap / fb).max(1) * fb;
        if bytes.len() >= eff_cap {
            g.overrun = g.overrun.saturating_add(1);
            g.buf.clear();
            let keep_from = bytes.len() - eff_cap;
            let aligned_from = keep_from + ((fb - (keep_from % fb)) % fb);
            g.buf.extend(&bytes[aligned_from..]);
            return;
        }
        let overflow = (g.buf.len() + bytes.len()).saturating_sub(eff_cap);
        if overflow > 0 {
            g.overrun = g.overrun.saturating_add(1);
            let drop_bytes = overflow.div_ceil(fb) * fb;
            let drop_bytes = drop_bytes.min(g.buf.len());
            g.buf.drain(..drop_bytes);
        }
        g.buf.extend(bytes);
    }

    /// Immediately drains up to `max_bytes` (aligned to `frame_bytes`) from
    /// the ring buffer without blocking.
    pub fn drain_up_to(&self, max_bytes: usize) -> Vec<u8> {
        if max_bytes == 0 {
            return Vec::new();
        }
        let mut g = self.inner.lock().unwrap();
        let fb = g.frame_bytes.max(1);
        let raw_take = g.buf.len().min(max_bytes);
        let take = (raw_take / fb) * fb;
        let wanted = (max_bytes / fb) * fb;
        if take < wanted {
            g.underrun = g.underrun.saturating_add(1);
        }
        g.buf.drain(..take).collect()
    }

    pub fn overrun_count(&self) -> u64 {
        self.inner.lock().unwrap().overrun
    }

    pub fn underrun_count(&self) -> u64 {
        self.inner.lock().unwrap().underrun
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().buf.clear();
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().buf.is_empty()
    }
}

pub const AUDIO_TELEMETRY_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct AudioTelemetryState {
    playback_dropped: u64,
    mic_overrun: u64,
    mic_underrun: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct AudioTelemetryDelta {
    playback_dropped: u64,
    mic_overrun: u64,
    mic_underrun: u64,
}

fn audio_telemetry_delta(
    queue: Option<&PcmDropOldestQueue>,
    ring: Option<&MicRingBuffer>,
    previous: &mut AudioTelemetryState,
) -> Option<AudioTelemetryDelta> {
    let current = AudioTelemetryState {
        playback_dropped: queue.map_or(0, PcmDropOldestQueue::dropped_count),
        mic_overrun: ring.map_or(0, MicRingBuffer::overrun_count),
        mic_underrun: ring.map_or(0, MicRingBuffer::underrun_count),
    };
    let delta = AudioTelemetryDelta {
        playback_dropped: current
            .playback_dropped
            .saturating_sub(previous.playback_dropped),
        mic_overrun: current.mic_overrun.saturating_sub(previous.mic_overrun),
        mic_underrun: current.mic_underrun.saturating_sub(previous.mic_underrun),
    };
    *previous = current;
    let dropped_delta = delta.playback_dropped.saturating_add(delta.mic_overrun);
    (dropped_delta > 0 || delta.mic_underrun > 0).then_some(delta)
}

/// Reports production audio loss and drift at a bounded cadence, staying silent
/// while playback and microphone counters remain clean.
pub async fn run_audio_telemetry(
    queue: Option<Arc<PcmDropOldestQueue>>,
    ring: Option<Arc<MicRingBuffer>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut tick = tokio::time::interval(AUDIO_TELEMETRY_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tick.tick().await;
    let mut previous = AudioTelemetryState::default();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if let Some(delta) = audio_telemetry_delta(
                    queue.as_deref(),
                    ring.as_deref(),
                    &mut previous,
                ) {
                    let snap = queue.as_deref().map(PcmDropOldestQueue::take_telemetry_snapshot);
                    warn!(
                        playback_dropped = delta.playback_dropped,
                        mic_overruns = delta.mic_overrun,
                        mic_underruns = delta.mic_underrun,
                        queued_bytes = snap.map_or(0, |s| s.queued_bytes),
                        max_queue_age_ms = snap.map_or(0.0, |s| s.max_age_us as f64 / 1000.0),
                        "audio drop/drift detected"
                    );
                }
            }
            _ = shutdown.wait_for(|v| *v) => return,
        }
    }
}

/// Registers an `org.qemu.Display1.AudioOutListener` over the active QEMU D-Bus
/// client connection and spawns its reader task feeding `queue`.
///
/// `auth_timeout` bounds how long we wait for QEMU to open and authenticate the
/// handed-over audio listener socket (use a short probe timeout like 500 ms in
/// `QemuAudioMode::Auto` so VMs without `-audiodev dbus` fail fast).
pub async fn try_register_dbus_audio(
    client: Arc<AsyncMutex<DBusWriter>>,
    keyring_dir: String,
    queue: Arc<PcmDropOldestQueue>,
    auth_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<JoinHandle<()>, String> {
    let (our_audio, qemu_audio) = unix_socketpair_handover()?;
    {
        let mut c = client.lock().await;
        c.call(
            DBUS_AUDIO_OBJ,
            DBUS_AUDIO_IFACE,
            "RegisterOutListener",
            "h",
            &[DBusVal::UnixFd(0)],
            Some(qemu_audio.as_fd()),
        )
        .await?;
    }

    // Keep `qemu_audio` alive until the peer completes the SASL handshake
    // (proving it has already called `recvmsg`), then close our local copy
    // immediately so EOF propagates cleanly on peer disconnect.
    let mut listener = DBusConn::connect_with_timeouts(
        our_audio,
        false,
        &keyring_dir,
        auth_timeout,
        crate::dbus::wire::DEFAULT_KEYRING_WAIT.min(auth_timeout),
        crate::dbus::wire::DEFAULT_KEYRING_POLL,
    )
    .await?;
    drop(qemu_audio);
    info!("audio feeder: connected (org.qemu.Display1.Audio)");

    let handle = tokio::spawn(async move {
        let mut aligner = FrameAligner::default();
        loop {
            tokio::select! {
                msg_res = listener.read_message() => {
                    match msg_res {
                        Ok(mut msg) => {
                            if msg.msg_type != DBUS_TYPE_METHOD_CALL {
                                continue;
                            }
                            match msg.member.as_str() {
                                "GetAll" => {
                                    if listener
                                        .reply_method_return(
                                            msg.serial,
                                            "a{sv}",
                                            &encode_get_all_interfaces_reply(&[]),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                "Write" => {
                                    // Write(id: t [8 bytes], data: ay [u32 len + bytes])
                                    if let Some(pcm) = take_write_pcm(&mut msg)
                                        && let Some(chunk) = aligner.push_owned(pcm)
                                    {
                                        queue.push(chunk);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Init" => {
                                    if let Some(fmt) = parse_audio_init_format(&msg.body) {
                                        info!(
                                            rate = fmt.rate,
                                            channels = fmt.channels,
                                            format = fmt.pacat_format,
                                            frame_bytes = fmt.frame_bytes,
                                            "dbus audio out Init"
                                        );
                                        aligner.set_frame_bytes(fmt.frame_bytes);
                                        queue.set_format(fmt);
                                    } else {
                                        debug!(
                                            body_len = msg.body.len(),
                                            "dbus audio out Init (using default 48kHz s16le)"
                                        );
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Fini" | "SetEnabled" | "SetVolume" => {
                                    debug!(member = %msg.member, "dbus audio listener event");
                                    if msg.member == "Fini" {
                                        aligner.clear();
                                        queue.clear();
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                _ => {
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            debug!(err = %err, "dbus audio listener closed");
                            return;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    });

    Ok(handle)
}

/// Registers an `org.qemu.Display1.AudioInListener` over the active QEMU D-Bus
/// client connection and spawns its non-blocking `Read(id, size) -> ay` server.
pub async fn try_register_dbus_audio_in(
    client: Arc<AsyncMutex<DBusWriter>>,
    keyring_dir: String,
    ring: Arc<MicRingBuffer>,
    auth_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<JoinHandle<()>, String> {
    let (our_audio_in, qemu_audio_in) = unix_socketpair_handover()?;
    {
        let mut c = client.lock().await;
        c.call(
            DBUS_AUDIO_OBJ,
            DBUS_AUDIO_IFACE,
            "RegisterInListener",
            "h",
            &[DBusVal::UnixFd(0)],
            Some(qemu_audio_in.as_fd()),
        )
        .await?;
    }

    let mut listener = DBusConn::connect_with_timeouts(
        our_audio_in,
        false,
        &keyring_dir,
        auth_timeout,
        crate::dbus::wire::DEFAULT_KEYRING_WAIT.min(auth_timeout),
        crate::dbus::wire::DEFAULT_KEYRING_POLL,
    )
    .await?;
    drop(qemu_audio_in);
    info!("mic feeder: connected (org.qemu.Display1.AudioInListener)");

    let handle = tokio::spawn(async move {
        let mut enabled = true;
        loop {
            tokio::select! {
                msg_res = listener.read_message() => {
                    match msg_res {
                        Ok(msg) => {
                            if msg.msg_type != DBUS_TYPE_METHOD_CALL {
                                continue;
                            }
                            match msg.member.as_str() {
                                "GetAll" => {
                                    if listener
                                        .reply_method_return(
                                            msg.serial,
                                            "a{sv}",
                                            &encode_get_all_interfaces_reply(&[]),
                                        )
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                "Read" => {
                                    // Read(id: t [0..8], size: t [8..16]) -> (data: ay)
                                    // MUST NEVER BLOCK (QEMU calls call_read_sync on its audio timer).
                                    let req_size = if msg.body.len() >= 16 {
                                        u64::from_le_bytes(msg.body[8..16].try_into().unwrap())
                                            .min(65_536) as usize
                                    } else {
                                        0
                                    };
                                    let pcm = if enabled {
                                        ring.drain_up_to(req_size)
                                    } else {
                                        Vec::new()
                                    };
                                    let mut reply_body = Vec::with_capacity(4 + pcm.len());
                                    enc_byte_array(&mut reply_body, &pcm, 0);
                                    if listener
                                        .reply_method_return(msg.serial, "ay", &reply_body)
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                                "SetEnabled" => {
                                    if msg.body.len() >= 12 {
                                        enabled = u32::from_le_bytes(
                                            msg.body[8..12].try_into().unwrap(),
                                        ) != 0;
                                        ring.set_capture_active(enabled);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Init" => {
                                    // Reset enabled state on a fresh guest voice Init so a
                                    // pre-reboot SetEnabled(false) can never mute post-reboot capture.
                                    enabled = true;
                                    ring.set_capture_active(true);
                                    if let Some(fmt) = parse_audio_init_format(&msg.body) {
                                        info!(
                                            rate = fmt.rate,
                                            channels = fmt.channels,
                                            format = fmt.pacat_format,
                                            frame_bytes = fmt.frame_bytes,
                                            "dbus audio in Init"
                                        );
                                        ring.set_format(fmt);
                                    } else {
                                        debug!(
                                            body_len = msg.body.len(),
                                            "dbus audio in Init (using default 48kHz s16le)"
                                        );
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Fini" | "SetVolume" => {
                                    if msg.member == "Fini" {
                                        enabled = false;
                                        ring.set_capture_active(false);
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                _ => {
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            debug!(err = %err, "dbus audio-in listener closed");
                            return;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }
    });

    Ok(handle)
}

/// Target PulseAudio stream latency in milliseconds (`--latency-msec`).
///
/// Paired with `PULSE_PROCESS_TIME_MSEC = 4`, this keeps the D-Bus audio path
/// below 15 ms of buffering jitter while avoiding idle PulseAudio CPU.
pub const PULSE_LATENCY_MSEC: u32 = 12;
/// PulseAudio request/fragment period in milliseconds (`--process-time-msec`).
pub const PULSE_PROCESS_TIME_MSEC: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PulseAudioTuning {
    pub latency_msec: u32,
    pub process_time_msec: u32,
}

impl Default for PulseAudioTuning {
    fn default() -> Self {
        Self {
            latency_msec: PULSE_LATENCY_MSEC,
            process_time_msec: PULSE_PROCESS_TIME_MSEC,
        }
    }
}
/// One 10 ms stereo `s16le` 48 kHz silence prime (480 frames * 4 bytes = 1,920 bytes)
/// written once after spawning `pacat` so `sq_audio` transitions `IDLE -> RUNNING`
/// immediately at startup and drains `module-null-sink`'s initial 2 s virtual clock
/// before any viewer connects.
pub const PULSE_PRIME_SILENCE_BYTES: usize = (PCM_SAMPLE_RATE as usize / 100) * PCM_FRAME_BYTES;

/// Builds the `parec` argv capturing raw PCM in `fmt` from
/// `SelkiesVirtualMic` for `org.qemu.Display1.AudioInListener`.
pub fn parec_mic_args_for_format_with_tuning(
    fmt: PcmFormat,
    tuning: PulseAudioTuning,
) -> Vec<String> {
    vec![
        "--raw".to_string(),
        format!("--format={}", fmt.pacat_format),
        format!("--rate={}", fmt.rate),
        format!("--channels={}", fmt.channels),
        format!("--device={VIRTUAL_MIC_SOURCE}"),
        format!("--latency-msec={}", tuning.latency_msec),
        format!("--process-time-msec={}", tuning.process_time_msec),
        "--client-name=sq-mic".to_string(),
        "--stream-name=browser-mic".to_string(),
    ]
}

pub fn parec_mic_args_for_format(fmt: PcmFormat) -> Vec<String> {
    parec_mic_args_for_format_with_tuning(fmt, PulseAudioTuning::default())
}

/// Builds the `parec` argv capturing default 48 kHz `s16le` stereo PCM from
/// `SelkiesVirtualMic` for `org.qemu.Display1.AudioInListener`.
pub fn parec_mic_args() -> Vec<String> {
    parec_mic_args_for_format(PcmFormat::default())
}

/// Captures microphone PCM from PulseAudio's `SelkiesVirtualMic` into `ring`
/// for QEMU `AudioInListener.Read`, automatically respawning `parec` whenever
/// `AudioInListener.Init` negotiates a new sample rate, channel count, or sample format.
pub async fn run_parec_mic_source(ring: Arc<MicRingBuffer>, shutdown: watch::Receiver<bool>) {
    run_parec_mic_source_with_tuning(ring, PulseAudioTuning::default(), shutdown).await;
}

pub async fn run_parec_mic_source_with_tuning(
    ring: Arc<MicRingBuffer>,
    tuning: PulseAudioTuning,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut buf = vec![0u8; 4096];
    let mut format_rx = ring.subscribe_format();

    while !*shutdown.borrow() {
        if !Path::new(PULSE_SOCK).exists() {
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        let fmt = *format_rx.borrow_and_update();
        let mut child = match Command::new("parec")
            .args(parec_mic_args_for_format_with_tuning(fmt, tuning))
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                warn!(err = %err, "parec spawn failed — retrying");
                tokio::select! {
                    _ = sleep(Duration::from_secs(2)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            continue;
        };

        let mut aligner = FrameAligner::default();
        aligner.set_frame_bytes(fmt.frame_bytes);
        let mut respawn_immediately = false;
        loop {
            tokio::select! {
                res = stdout.read(&mut buf) => {
                    match res {
                        Ok(0) => break,
                        Ok(n) => {
                            if let Some(aligned) = aligner.push(&buf[..n]) {
                                ring.push(&aligned);
                            }
                        }
                        Err(err) => {
                            warn!(err = %err, "parec read error — restarting");
                            break;
                        }
                    }
                }
                Ok(()) = format_rx.changed() => {
                    let next_fmt = *format_rx.borrow();
                    if next_fmt != fmt {
                        info!(
                            rate = next_fmt.rate,
                            channels = next_fmt.channels,
                            format = next_fmt.pacat_format,
                            "parec respawning for negotiated guest mic format"
                        );
                        respawn_immediately = true;
                        break;
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = child.kill().await;
                        return;
                    }
                }
            }
        }

        let _ = child.kill().await;
        let _ = child.wait().await;
        if !respawn_immediately {
            tokio::select! {
                _ = sleep(Duration::from_secs(1)) => {}
                _ = shutdown.changed() => return,
            }
        }
    }
}

/// Reads raw 48 kHz `s16le` stereo PCM from `audio_socket` (e.g.
/// `/run/shm/audio.sock`) into `queue`, reconnecting with exponential backoff.
pub async fn run_socket_audio_feeder(
    audio_socket: String,
    queue: Arc<PcmDropOldestQueue>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(1);
    let mut connected = false;
    let mut buf = vec![0u8; 16 * 1024];

    while !*shutdown.borrow() {
        let stream = match UnixStream::connect(&audio_socket).await {
            Ok(s) => s,
            Err(err) => {
                if connected || backoff == Duration::from_secs(1) {
                    info!(
                        socket = %audio_socket,
                        err = %err,
                        "audio feeder: socket not available — retrying"
                    );
                }
                connected = false;
                tokio::select! {
                    _ = sleep(backoff) => {}
                    _ = shutdown.changed() => return,
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
                continue;
            }
        };

        backoff = Duration::from_secs(1);
        if !connected {
            info!(socket = %audio_socket, "audio feeder: connected");
            connected = true;
        }

        let mut stream = stream;
        let mut aligner = FrameAligner::default();
        loop {
            tokio::select! {
                res = stream.read(&mut buf) => {
                    match res {
                        Ok(0) => {
                            warn!(socket = %audio_socket, "audio feeder: stream ended — reconnecting");
                            break;
                        }
                        Ok(n) => {
                            if let Some(chunk) = aligner.push(&buf[..n]) {
                                queue.push(chunk);
                            }
                        }
                        Err(err) => {
                            warn!(socket = %audio_socket, err = %err, "audio feeder: read error — reconnecting");
                            break;
                        }
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
            }
        }

        tokio::select! {
            _ = sleep(Duration::from_secs(1)) => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// Builds the exact `pacat` argv for raw playback into `sq_audio` using `fmt`.
pub fn pacat_args_for_format_with_tuning(fmt: PcmFormat, tuning: PulseAudioTuning) -> Vec<String> {
    vec![
        "--playback".to_string(),
        "--raw".to_string(),
        format!("--format={}", fmt.pacat_format),
        format!("--rate={}", fmt.rate),
        format!("--channels={}", fmt.channels),
        format!("--device={PULSE_SINK_NAME}"),
        format!("--latency-msec={}", tuning.latency_msec),
        format!("--process-time-msec={}", tuning.process_time_msec),
        "--client-name=sq-audio".to_string(),
        "--stream-name=guest".to_string(),
    ]
}

pub fn pacat_args_for_format(fmt: PcmFormat) -> Vec<String> {
    pacat_args_for_format_with_tuning(fmt, PulseAudioTuning::default())
}

/// Builds the exact `pacat` argv for default 48 kHz `s16le` stereo playback into `sq_audio`.
pub fn pacat_args() -> Vec<String> {
    pacat_args_for_format(PcmFormat::default())
}

/// Shrinks a Linux pipe FD's kernel buffer to `size_bytes` via `F_SETPIPE_SZ`
/// so bursty audio producers cannot accumulate ~341 ms of standing latency
/// inside the default 64 KiB pipe before `pacat` drains it.
///
/// Returns the resulting pipe capacity on Linux, or `Err` if unsupported or
/// denied (e.g. non-pipe FD or `EPERM`). On non-Linux targets, returns
/// `Ok(size_bytes)` as a no-op.
pub fn shrink_pipe_buffer<Fd: AsFd>(fd: &Fd, size_bytes: usize) -> std::io::Result<usize> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // Linux ABI constant `F_LINUX_SPECIFIC_BASE (1024) + 7` on all architectures.
        const F_SETPIPE_SZ: core::ffi::c_int = 1031;
        unsafe extern "C" {
            fn fcntl(fd: core::ffi::c_int, cmd: core::ffi::c_int, ...) -> core::ffi::c_int;
        }
        let raw_fd = fd.as_fd().as_raw_fd();
        let target = core::ffi::c_int::try_from(size_bytes).unwrap_or(core::ffi::c_int::MAX);
        // SAFETY: `raw_fd` is an open descriptor borrowed from `fd`, and
        // `F_SETPIPE_SZ` takes a single `c_int` argument with no pointer aliasing.
        let rc = unsafe { fcntl(raw_fd, F_SETPIPE_SZ, target) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = fd;
        Ok(size_bytes)
    }
}

/// Drains aligned PCM chunks from `queue` into `pacat` connected to PulseAudio's
/// `sq_audio` null-sink, respawning `pacat` cleanly on transient exit or when
/// `AudioOutListener.Init` negotiates a new sample rate / channel format.
///
/// Spawns `pacat` eagerly as soon as `PULSE_SOCK` is ready and writes a 10 ms
/// zero-PCM prime so PulseAudio's `module-null-sink` transitions `IDLE -> RUNNING`
/// immediately at startup, draining its 2-second idle virtual-clock lookahead and
/// keeping `sq_audio` pinned to `configured 4 ms` (`0%` idle `pacat` CPU, silence
/// gate closed on zeros).
pub async fn run_pacat_sink(queue: Arc<PcmDropOldestQueue>, shutdown: watch::Receiver<bool>) {
    run_pacat_sink_with_tuning(queue, PulseAudioTuning::default(), shutdown).await;
}

pub async fn run_pacat_sink_with_tuning(
    queue: Arc<PcmDropOldestQueue>,
    tuning: PulseAudioTuning,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut format_rx = queue.subscribe_format();

    while !*shutdown.borrow() {
        // Wait until PulseAudio Unix socket exists before spawning pacat.
        if !Path::new(PULSE_SOCK).exists() {
            tokio::select! {
                _ = sleep(Duration::from_millis(200)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        let fmt = *format_rx.borrow_and_update();
        let prime_silence = vec![0u8; fmt.prime_silence_bytes()];

        let mut child = match Command::new("pacat")
            .args(pacat_args_for_format_with_tuning(fmt, tuning))
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_TRIM_THRESHOLD_", "131072")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(c) => c,
            Err(err) => {
                warn!(err = %err, "pacat spawn failed — retrying");
                tokio::select! {
                    _ = sleep(Duration::from_secs(2)) => {}
                    _ = shutdown.changed() => return,
                }
                continue;
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            continue;
        };

        match shrink_pipe_buffer(&stdin, PACAT_PIPE_BYTES) {
            Ok(actual) => debug!(bytes = actual, "shrunk pacat stdin pipe buffer"),
            Err(err) => debug!(err = %err, "pacat stdin F_SETPIPE_SZ skipped"),
        }

        // Prime sq_audio immediately with 10 ms of silence so module-null-sink
        // leaves IDLE (2,000 ms virtual lookahead) and locks to 4 ms latency.
        if let Err(err) = stdin.write_all(&prime_silence).await {
            warn!(err = %err, "pacat prime write failed — retrying");
            let _ = child.kill().await;
            let _ = child.wait().await;
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        let mut respawn_immediately = false;
        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = stdin.shutdown().await;
                        let _ = child.kill().await;
                        return;
                    }
                }
                Ok(()) = format_rx.changed() => {
                    let next_fmt = *format_rx.borrow();
                    if next_fmt != fmt {
                        info!(
                            rate = next_fmt.rate,
                            channels = next_fmt.channels,
                            format = next_fmt.pacat_format,
                            "pacat respawning for negotiated guest audio format"
                        );
                        respawn_immediately = true;
                        break;
                    }
                }
                status = child.wait() => {
                    warn!(result = ?status, "pacat exited unexpectedly — restarting");
                    break;
                }
                maybe = queue.pop() => {
                    match maybe {
                        Some(chunk) => {
                            if let Err(err) = stdin.write_all(&chunk).await {
                                warn!(err = %err, "pacat write failed — restarting");
                                break;
                            }
                        }
                        None => {
                            let _ = stdin.shutdown().await;
                            let _ = child.kill().await;
                            return;
                        }
                    }
                }
            }
        }

        drop(stdin);
        let _ = child.kill().await;
        let _ = child.wait().await;
        if !respawn_immediately {
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = shutdown.changed() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_aligner_enforces_4_byte_stereo_s16le_boundaries() {
        let mut aligner = FrameAligner::default();
        assert_eq!(aligner.push(&[1, 2, 3]), None);
        assert_eq!(aligner.push(&[4, 5, 6]), Some(vec![1, 2, 3, 4]));
        assert_eq!(aligner.push(&[7, 8, 9, 10]), Some(vec![5, 6, 7, 8]));
        assert_eq!(aligner.push(&[11, 12]), Some(vec![9, 10, 11, 12]));
    }

    #[test]
    fn frame_aligner_fast_paths_avoid_extra_copies_and_preserve_alignment() {
        // Owned, already-aligned chunk with no carry: returned as-is (same allocation).
        let mut a = FrameAligner::default();
        let chunk = vec![1u8; 1920];
        let ptr = chunk.as_ptr();
        let out = a.push_owned(chunk).unwrap();
        assert_eq!(out.len(), 1920);
        assert_eq!(out.as_ptr(), ptr);

        // Misaligned owned chunk: whole frames emitted in place, tail carried.
        let out = a.push_owned(vec![1, 2, 3, 4, 5, 6]).unwrap();
        assert_eq!(out, vec![1, 2, 3, 4]);
        // Carry present: falls back to the combining path.
        assert_eq!(a.push_owned(vec![7, 8, 9, 10]), Some(vec![5, 6, 7, 8]));
        assert_eq!(a.push_owned(vec![11, 12]), Some(vec![9, 10, 11, 12]));
        assert_eq!(a.push_owned(vec![1]), None);
        assert_eq!(a.push(&[2, 3, 4, 5]), Some(vec![1, 2, 3, 4]));

        // Slice fast path keeps exact parity with the combining path.
        let mut fast = FrameAligner::default();
        let mut reference = Vec::new();
        let mut emitted = Vec::new();
        for n in [4usize, 7, 1, 8, 3, 2, 16, 5] {
            let data: Vec<u8> = (0..n as u8).collect();
            reference.extend_from_slice(&data);
            if let Some(c) = fast.push(&data) {
                assert_eq!(c.len() % PCM_FRAME_BYTES, 0);
                emitted.extend(c);
            }
        }
        let whole = (reference.len() / PCM_FRAME_BYTES) * PCM_FRAME_BYTES;
        assert_eq!(emitted, reference[..whole]);

        // `Write(t, ay)` payload extraction reuses the message body allocation.
        let mut body = vec![0u8; 8];
        body.extend_from_slice(&4u32.to_le_bytes());
        body.extend_from_slice(&[9, 8, 7, 6, 0xEE]);
        let ptr = body.as_ptr();
        let mut msg = DBusMessage {
            msg_type: DBUS_TYPE_METHOD_CALL,
            flags: DBUS_FLAG_NO_REPLY_EXPECTED,
            serial: 1,
            reply_serial: 0,
            unix_fds: 0,
            path: String::new(),
            iface: String::new(),
            member: "Write".to_string(),
            error_name: String::new(),
            signature: "tay".to_string(),
            body,
            fds: Vec::new(),
        };
        let pcm = take_write_pcm(&mut msg).unwrap();
        assert_eq!(pcm, vec![9, 8, 7, 6]);
        assert_eq!(pcm.as_ptr(), ptr);
        let mut short = DBusMessage {
            body: vec![0u8; 8]
                .into_iter()
                .chain(100u32.to_le_bytes())
                .collect(),
            ..msg
        };
        assert!(take_write_pcm(&mut short).is_none());
    }

    #[tokio::test]
    async fn drop_oldest_queue_preserves_newest_chunks() {
        assert_eq!(PCM_QUEUE_CAPACITY, 16);
        assert_eq!(PCM_QUEUE_MAX_BYTES, 7_680);
        assert_eq!(PACAT_PIPE_BYTES, 8_192);
        let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        for i in 0..20u8 {
            q.push(vec![i, i, i, i]);
        }
        assert_eq!(q.dropped_count(), 4);
        for expected in 4..20u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got, vec![expected; 4]);
        }
    }

    #[tokio::test]
    async fn byte_bounded_queue_absorbs_small_burst_without_drops_and_caps_bytes() {
        let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        // 8 x 240 B = 1,920 B (10 ms) fits well under 7,680 B with zero drops.
        for i in 0..8u8 {
            q.push(vec![i; 240]);
        }
        assert_eq!(q.dropped_count(), 0);

        // Drain all 8 chunks cleanly.
        for expected in 0..8u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got.len(), 240);
            assert_eq!(got[0], expected);
        }

        // Pushing 5 x 1,920 B = 9,600 B (> 7,680 B) drops oldest chunk (0) and retains 1..=4 (7,680 B).
        for i in 0..5u8 {
            q.push(vec![i; 1_920]);
        }
        assert_eq!(q.dropped_count(), 1);
        for expected in 1..5u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got.len(), 1_920);
            assert_eq!(got[0], expected);
        }
    }

    #[test]
    fn shrink_pipe_buffer_handles_fds_safely() {
        let (a, _b) = std::os::unix::net::UnixStream::pair().expect("socketpair");
        let res = shrink_pipe_buffer(&a, PACAT_PIPE_BYTES);
        #[cfg(target_os = "linux")]
        assert!(res.is_err(), "non-pipe socketpair must return Err on Linux");
        #[cfg(not(target_os = "linux"))]
        assert_eq!(res.expect("non-linux no-op"), PACAT_PIPE_BYTES);
    }

    #[test]
    fn pacat_args_and_pulse_sock_match_selkies_contract() {
        assert_eq!(PULSE_SOCK, crate::selkies::PULSE_SOCK);
        assert_eq!(PULSE_SOCK, "/tmp/pulse-native");
        assert_eq!(PULSE_SINK_NAME, crate::selkies::PULSE_SINK_NAME);
        assert_eq!(PULSE_PRIME_SILENCE_BYTES, 1920);
        assert_eq!(PULSE_LATENCY_MSEC, 12);
        assert_eq!(PULSE_PROCESS_TIME_MSEC, 4);
        let args = pacat_args();
        assert!(args.contains(&"--raw".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&"--rate=48000".to_string()));
        assert!(args.contains(&"--channels=2".to_string()));
        assert!(args.contains(&"--device=sq_audio".to_string()));
        assert!(args.contains(&format!("--latency-msec={PULSE_LATENCY_MSEC}")));
        assert!(args.contains(&format!("--process-time-msec={PULSE_PROCESS_TIME_MSEC}")));
        let mic_args = parec_mic_args();
        assert!(mic_args.contains(&format!("--latency-msec={PULSE_LATENCY_MSEC}")));
        assert!(mic_args.contains(&format!("--process-time-msec={PULSE_PROCESS_TIME_MSEC}")));
        assert!(args.contains(&"--latency-msec=12".to_string()));
        assert!(args.contains(&"--process-time-msec=4".to_string()));

        let tuned = pacat_args_for_format_with_tuning(
            PcmFormat::default(),
            PulseAudioTuning {
                latency_msec: 20,
                process_time_msec: 5,
            },
        );
        assert!(tuned.contains(&"--latency-msec=20".to_string()));
        assert!(tuned.contains(&"--process-time-msec=5".to_string()));
        let tuned_mic = parec_mic_args_for_format_with_tuning(
            PcmFormat::default(),
            PulseAudioTuning {
                latency_msec: 16,
                process_time_msec: 2,
            },
        );
        assert!(tuned_mic.contains(&"--latency-msec=16".to_string()));
        assert!(tuned_mic.contains(&"--process-time-msec=2".to_string()));
    }

    #[test]
    fn parses_qemu_audio_out_init_format_for_44100_and_float32() {
        use crate::dbus::wire::enc_basic;

        // QEMU AudioOutListener.Init(t, y, b, b, u, y, u, u, b) for 44.1 kHz stereo s16le (hda-duplex default).
        let mut body = Vec::new();
        for v in [
            DBusVal::Uint64(1),
            DBusVal::Byte(16),
            DBusVal::Bool(true),
            DBusVal::Bool(false),
            DBusVal::Uint32(44_100),
            DBusVal::Byte(2),
            DBusVal::Uint32(4),
            DBusVal::Uint32(176_400),
            DBusVal::Bool(false),
        ] {
            enc_basic(&mut body, &v, 0);
        }
        assert_eq!(body.len(), 40);
        let fmt = parse_audio_init_format(&body).expect("valid 44.1kHz s16le Init");
        assert_eq!(
            fmt,
            PcmFormat {
                rate: 44_100,
                channels: 2,
                pacat_format: "s16le",
                frame_bytes: 4,
            }
        );
        let args = pacat_args_for_format(fmt);
        assert!(args.contains(&"--rate=44100".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&"--channels=2".to_string()));

        // Float32le stereo 48 kHz (frame_bytes = 8).
        let mut f32_body = Vec::new();
        for v in [
            DBusVal::Uint64(2),
            DBusVal::Byte(32),
            DBusVal::Bool(true),
            DBusVal::Bool(true),
            DBusVal::Uint32(48_000),
            DBusVal::Byte(2),
            DBusVal::Uint32(8),
            DBusVal::Uint32(384_000),
            DBusVal::Bool(false),
        ] {
            enc_basic(&mut f32_body, &v, 0);
        }
        let f32_fmt = parse_audio_init_format(&f32_body).expect("valid f32le Init");
        assert_eq!(f32_fmt.pacat_format, "float32le");
        assert_eq!(f32_fmt.frame_bytes, 8);
    }

    #[test]
    fn mic_ring_buffer_updates_format_and_parec_args_dynamically() {
        let ring = MicRingBuffer::new(32);
        let mut rx = ring.subscribe_format();
        ring.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(ring.len(), 8);

        let mono_44100 = PcmFormat {
            rate: 44_100,
            channels: 1,
            pacat_format: "s16le",
            frame_bytes: 2,
        };
        ring.set_format(mono_44100);
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), mono_44100);
        assert!(ring.is_empty(), "format change must clear stale PCM bytes");

        // Dynamic 2-byte frame alignment preserved on push & drain.
        ring.push(&[10, 11, 12, 13, 14, 15]);
        assert_eq!(ring.drain_up_to(5), vec![10, 11, 12, 13]);
        assert_eq!(ring.drain_up_to(4), vec![14, 15]);

        let args = parec_mic_args_for_format(mono_44100);
        assert!(args.contains(&"--rate=44100".to_string()));
        assert!(args.contains(&"--channels=1".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&format!("--device={VIRTUAL_MIC_SOURCE}")));
    }

    #[tokio::test]
    async fn dbus_audio_out_listener_streams_aligned_pcm() {
        use crate::dbus::wire::{DBUS_TYPE_METHOD_RETURN, enc_basic, unix_socketpair};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_end, server_end) = unix_socketpair().unwrap();
        let (_client_reader, client_writer) =
            DBusConn::from_authenticated_stream(client_end).into_split();
        let client = Arc::new(AsyncMutex::new(client_writer));
        let mut qemu_display = DBusConn::from_authenticated_stream(server_end);

        let queue = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);

        let q_clone = Arc::clone(&queue);
        let reg_task = tokio::spawn(async move {
            try_register_dbus_audio(
                client,
                String::new(),
                q_clone,
                Duration::from_secs(5),
                stop_rx,
            )
            .await
        });

        // Receive RegisterOutListener + SCM_RIGHTS fd on QEMU display peer.
        let reg_msg = qemu_display.read_message().await.unwrap();
        assert_eq!(reg_msg.path, DBUS_AUDIO_OBJ);
        assert_eq!(reg_msg.iface, DBUS_AUDIO_IFACE);
        assert_eq!(reg_msg.member, "RegisterOutListener");
        assert_eq!(reg_msg.fds.len(), 1);

        let std_audio =
            std::os::unix::net::UnixStream::from(reg_msg.fds.into_iter().next().unwrap());
        std_audio.set_nonblocking(true).unwrap();
        let mut qemu_audio_raw = UnixStream::from_std(std_audio).unwrap();

        // Complete minimal EXTERNAL auth on the listener socket.
        let mut buf = vec![0u8; 128];
        let n1 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert!(n1 > 0 && buf[..n1].ends_with(b"\r\n"));
        qemu_audio_raw
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .await
            .unwrap();
        let n2 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n2], b"BEGIN\r\n");

        let audio_handle = reg_task.await.unwrap().expect("audio listener registered");
        let mut qemu_audio = DBusConn::from_authenticated_stream(qemu_audio_raw);

        // Send AudioOutListener.Write(id=1, data=[8 PCM bytes]).
        let pcm: [u8; 8] = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60, 0x70, 0x80];
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Uint64(1), 0);
        enc_basic(&mut body, &DBusVal::Uint32(pcm.len() as u32), 0);
        body.extend_from_slice(&pcm);
        qemu_audio
            .call_no_reply_raw(
                "/org/qemu/Display1/AudioOutListener",
                "org.qemu.Display1.AudioOutListener",
                "Write",
                "tay",
                &body,
            )
            .await
            .unwrap();

        let got = queue.pop().await.unwrap();
        assert_eq!(got, pcm);

        // Verify GetAll returns empty a{sv}.
        qemu_audio
            .call(
                "/org/qemu/Display1/AudioOutListener",
                "org.freedesktop.DBus.Properties",
                "GetAll",
                "s",
                &[DBusVal::Str("org.qemu.Display1.AudioOutListener")],
                None,
            )
            .await
            .unwrap();
        let reply = qemu_audio.read_message().await.unwrap();
        assert_eq!(reply.msg_type, DBUS_TYPE_METHOD_RETURN);

        let _ = stop_tx.send(true);
        audio_handle.abort();
    }

    #[test]
    fn mic_ring_buffer_is_non_blocking_and_preserves_alignment() {
        let ring = MicRingBuffer::new(16);
        assert_eq!(ring.drain_up_to(8), Vec::<u8>::new());
        ring.push(&[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(ring.len(), 8);
        assert_eq!(ring.drain_up_to(4), vec![1, 2, 3, 4]);
        // Overflow drops oldest aligned frames so newest audio survives.
        ring.push(&[
            10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
        ]);
        assert_eq!(ring.len(), 16);
        assert_eq!(
            ring.drain_up_to(64),
            vec![
                10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25
            ]
        );
        assert!(ring.is_empty());
        assert_eq!(ring.overrun_count(), 1);
        assert_eq!(ring.underrun_count(), 2);
    }

    #[test]
    fn audio_telemetry_reports_only_new_drop_or_underrun_deltas() {
        let queue = PcmDropOldestQueue::new(1);
        let ring = MicRingBuffer::new(4);
        let mut previous = AudioTelemetryState::default();
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            None
        );

        queue.push(vec![1; 4]);
        queue.push(vec![2; 4]);
        ring.push(&[1; 8]);
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            Some(AudioTelemetryDelta {
                playback_dropped: 1,
                mic_overrun: 1,
                mic_underrun: 0,
            })
        );
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            None
        );

        assert_eq!(ring.drain_up_to(4), vec![1; 4]);
        assert_eq!(ring.drain_up_to(4), Vec::<u8>::new());
        assert_eq!(
            audio_telemetry_delta(Some(&queue), Some(&ring), &mut previous),
            Some(AudioTelemetryDelta {
                playback_dropped: 0,
                mic_overrun: 0,
                mic_underrun: 1,
            })
        );
    }

    #[tokio::test]
    async fn dbus_audio_in_listener_answers_read_synchronously_without_blocking() {
        use crate::dbus::wire::{
            DBUS_TYPE_METHOD_RETURN, enc_basic, parse_dbus_byte_array, unix_socketpair,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_end, server_end) = unix_socketpair().unwrap();
        let (_client_reader, client_writer) =
            DBusConn::from_authenticated_stream(client_end).into_split();
        let client = Arc::new(AsyncMutex::new(client_writer));
        let mut qemu_display = DBusConn::from_authenticated_stream(server_end);

        let ring = MicRingBuffer::new(MIC_RING_CAPACITY);
        let (stop_tx, stop_rx) = watch::channel(false);

        let ring_c = Arc::clone(&ring);
        let reg_task = tokio::spawn(async move {
            try_register_dbus_audio_in(
                client,
                String::new(),
                ring_c,
                Duration::from_secs(5),
                stop_rx,
            )
            .await
        });

        let reg_msg = qemu_display.read_message().await.unwrap();
        assert_eq!(reg_msg.path, DBUS_AUDIO_OBJ);
        assert_eq!(reg_msg.iface, DBUS_AUDIO_IFACE);
        assert_eq!(reg_msg.member, "RegisterInListener");
        assert_eq!(reg_msg.fds.len(), 1);

        let std_audio =
            std::os::unix::net::UnixStream::from(reg_msg.fds.into_iter().next().unwrap());
        std_audio.set_nonblocking(true).unwrap();
        let mut qemu_audio_raw = UnixStream::from_std(std_audio).unwrap();
        let mut buf = vec![0u8; 128];
        let n1 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert!(n1 > 0 && buf[..n1].ends_with(b"\r\n"));
        qemu_audio_raw
            .write_all(b"OK 0123456789abcdef0123456789abcdef\r\n")
            .await
            .unwrap();
        let n2 = qemu_audio_raw.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n2], b"BEGIN\r\n");

        let audio_in_handle = reg_task.await.unwrap().expect("audio-in registered");
        let mut qemu_in = DBusConn::from_authenticated_stream(qemu_audio_raw);

        // 1. Underrun Read(id=1, size=64) MUST return immediately with empty ay (never block!).
        let mut body = Vec::new();
        enc_basic(&mut body, &DBusVal::Uint64(1), 0);
        enc_basic(&mut body, &DBusVal::Uint64(64), 0);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Read",
                "tt",
                &body,
                None,
            )
            .await
            .unwrap();
        let empty_reply = qemu_in.read_message().await.unwrap();
        assert_eq!(empty_reply.msg_type, DBUS_TYPE_METHOD_RETURN);
        assert_eq!(empty_reply.signature, "ay");
        let (bytes, _) = parse_dbus_byte_array(&empty_reply.body, 0).unwrap();
        assert!(bytes.is_empty());

        // 2. Push 8 bytes into ring -> Read(id=1, size=64) returns exact 8 PCM bytes.
        let sample = [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08];
        ring.push(&sample);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Read",
                "tt",
                &body,
                None,
            )
            .await
            .unwrap();
        let pcm_reply = qemu_in.read_message().await.unwrap();
        let (got, _) = parse_dbus_byte_array(&pcm_reply.body, 0).unwrap();
        assert_eq!(got, &sample);

        // 3. Simulate guest reboot: SetEnabled(false) -> Fini -> fresh Init -> Read MUST resume!
        let mut disable_body = Vec::new();
        enc_basic(&mut disable_body, &DBusVal::Uint64(1), 0);
        enc_basic(&mut disable_body, &DBusVal::Bool(false), 0);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "SetEnabled",
                "tb",
                &disable_body,
                None,
            )
            .await
            .unwrap();
        let _ = qemu_in.read_message().await.unwrap();

        let mut fini_body = Vec::new();
        enc_basic(&mut fini_body, &DBusVal::Uint64(1), 0);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Fini",
                "t",
                &fini_body,
                None,
            )
            .await
            .unwrap();
        let _ = qemu_in.read_message().await.unwrap();

        let mut init_body = Vec::new();
        for v in [
            DBusVal::Uint64(1),
            DBusVal::Byte(16),
            DBusVal::Bool(true),
            DBusVal::Bool(false),
            DBusVal::Uint32(48_000),
            DBusVal::Byte(2),
            DBusVal::Uint32(4),
            DBusVal::Uint32(192_000),
            DBusVal::Bool(false),
        ] {
            enc_basic(&mut init_body, &v, 0);
        }
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Init",
                "tybbuyuub",
                &init_body,
                None,
            )
            .await
            .unwrap();
        let _ = qemu_in.read_message().await.unwrap();

        let post_reboot = [0x11, 0x22, 0x33, 0x44];
        ring.push(&post_reboot);
        qemu_in
            .call_raw(
                "/org/qemu/Display1/AudioInListener",
                "org.qemu.Display1.AudioInListener",
                "Read",
                "tt",
                &body,
                None,
            )
            .await
            .unwrap();
        let resumed_reply = qemu_in.read_message().await.unwrap();
        let (got2, _) = parse_dbus_byte_array(&resumed_reply.body, 0).unwrap();
        assert_eq!(got2, &post_reboot);

        let _ = stop_tx.send(true);
        audio_in_handle.abort();
    }

    #[tokio::test]
    async fn pcm_queue_trims_oversized_singleton_and_preserves_early_format() {
        let q = PcmDropOldestQueue::new_bounded(16, 16);
        let custom_fmt = PcmFormat {
            rate: 44_100,
            channels: 2,
            pacat_format: "s16le",
            frame_bytes: 4,
        };
        // Calling set_format BEFORE subscribe_format must still persist via send_replace.
        q.set_format(custom_fmt);
        let rx = q.subscribe_format();
        assert_eq!(*rx.borrow(), custom_fmt);

        // Oversized 24-byte singleton (6 stereo frames) pushed into a 16-byte cap
        // keeps the newest 16 bytes (4 frames) and increments dropped.
        let chunk: Vec<u8> = (0u8..24).collect();
        q.push(chunk);
        assert_eq!(q.dropped_count(), 1);
        let popped = q.pop().await.unwrap();
        assert_eq!(popped.len(), 16);
        assert_eq!(popped, (8u8..24).collect::<Vec<u8>>());

        // Atomic queue-age / occupancy telemetry tracks dwell time and resets watermark on take.
        q.push(vec![0xAB; 8]);
        assert_eq!(q.take_telemetry_snapshot().queued_bytes, 8);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let _ = q.pop().await.unwrap();
        let snap = q.take_telemetry_snapshot();
        assert_eq!(snap.queued_bytes, 0);
        assert!(
            snap.max_age_us >= 4_000,
            "expected >=4ms dwell, got {}",
            snap.max_age_us
        );
        assert_eq!(snap.dropped, 1);
        // Second snapshot sees reset peak watermark.
        assert_eq!(q.take_telemetry_snapshot().max_age_us, 0);
    }

    #[test]
    fn mic_ring_buffer_discards_idle_pushes_without_overrun_when_inactive() {
        let ring = MicRingBuffer::new(16);
        ring.set_capture_active(false);
        for _ in 0..10 {
            ring.push(&[0x11; 32]);
        }
        assert_eq!(ring.overrun_count(), 0);
        assert!(ring.drain_up_to(16).is_empty());

        ring.set_capture_active(true);
        ring.push(&[0x22; 12]);
        assert_eq!(ring.overrun_count(), 0);
        assert_eq!(ring.drain_up_to(16), vec![0x22; 12]);
    }
}
