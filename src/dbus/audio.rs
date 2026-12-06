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
//! (`PCM_FRAME_BYTES = 4`) and feed a bounded 8-slot drop-oldest queue
//! (`PCM_QUEUE_CAPACITY = 8`) into `pacat` (`sq_audio` PulseAudio null-sink)
//! so slow downstream playback never backpressures QEMU.

use std::collections::VecDeque;
use std::os::fd::AsFd;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::dbus::wire::{
    DBUS_FLAG_NO_REPLY_EXPECTED, DBUS_TYPE_METHOD_CALL, DBusConn, DBusVal,
    encode_get_all_interfaces_reply, unix_socketpair_handover,
};
use crate::selkies::{PULSE_SINK_NAME, PULSE_SOCK};

pub const DBUS_AUDIO_OBJ: &str = "/org/qemu/Display1/Audio";
pub const DBUS_AUDIO_IFACE: &str = "org.qemu.Display1.Audio";

pub const PCM_SAMPLE_RATE: u32 = 48_000;
pub const PCM_CHANNELS: u32 = 2;
/// One 16-bit little-endian stereo PCM frame (2 bytes * 2 channels).
pub const PCM_FRAME_BYTES: usize = 4;
/// Bounded queue depth between audio producer and `pacat`; drops oldest on overflow.
pub const PCM_QUEUE_CAPACITY: usize = 8;

/// Accumulates arbitrary PCM byte chunks and emits strictly 4-byte-aligned
/// stereo `s16le` chunks.
#[derive(Default)]
pub struct FrameAligner {
    rem: Vec<u8>,
}

impl FrameAligner {
    pub fn push(&mut self, incoming: &[u8]) -> Option<Vec<u8>> {
        if incoming.is_empty() {
            return None;
        }
        let mut combined = Vec::with_capacity(self.rem.len() + incoming.len());
        combined.extend_from_slice(&self.rem);
        combined.extend_from_slice(incoming);
        let whole = (combined.len() / PCM_FRAME_BYTES) * PCM_FRAME_BYTES;
        self.rem.clear();
        self.rem.extend_from_slice(&combined[whole..]);
        if whole == 0 {
            return None;
        }
        combined.truncate(whole);
        Some(combined)
    }

    pub fn clear(&mut self) {
        self.rem.clear();
    }
}

/// Bounded drop-oldest async queue for aligned PCM chunks.
pub struct PcmDropOldestQueue {
    cap: usize,
    inner: Mutex<QueueState>,
    notify: Notify,
}

struct QueueState {
    buf: VecDeque<Vec<u8>>,
    closed: bool,
    dropped: u64,
}

impl PcmDropOldestQueue {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            cap: cap.max(1),
            inner: Mutex::new(QueueState {
                buf: VecDeque::with_capacity(cap.max(1)),
                closed: false,
                dropped: 0,
            }),
            notify: Notify::new(),
        })
    }

    /// Enqueues `chunk`, dropping the oldest queued chunk if already at capacity.
    pub fn push(&self, chunk: Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        if g.closed {
            return;
        }
        while g.buf.len() >= self.cap {
            g.buf.pop_front();
            g.dropped += 1;
        }
        g.buf.push_back(chunk);
        drop(g);
        self.notify.notify_one();
    }

    /// Pops the next queued chunk, awaiting until available or closed.
    pub async fn pop(&self) -> Option<Vec<u8>> {
        loop {
            let notified = self.notify.notified();
            {
                let mut g = self.inner.lock().unwrap();
                if let Some(chunk) = g.buf.pop_front() {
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

    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().unwrap().dropped
    }
}

/// Registers an `org.qemu.Display1.AudioOutListener` over the active QEMU D-Bus
/// client connection and spawns its reader task feeding `queue`.
///
/// `auth_timeout` bounds how long we wait for QEMU to open and authenticate the
/// handed-over audio listener socket (use a short probe timeout like 500 ms in
/// `QemuAudioMode::Auto` so VMs without `-audiodev dbus` fail fast).
pub async fn try_register_dbus_audio(
    client: Arc<AsyncMutex<DBusConn>>,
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
                                "Write" => {
                                    // Write(id: t [8 bytes], data: ay [u32 len + bytes])
                                    if msg.body.len() >= 12 {
                                        let len = u32::from_le_bytes(
                                            msg.body[8..12].try_into().unwrap(),
                                        ) as usize;
                                        if 12 + len <= msg.body.len()
                                            && let Some(chunk) = aligner.push(&msg.body[12..12 + len])
                                        {
                                            queue.push(chunk);
                                        }
                                    }
                                    if msg.flags & DBUS_FLAG_NO_REPLY_EXPECTED == 0 {
                                        let _ = listener.reply_method_return(msg.serial, "", &[]).await;
                                    }
                                }
                                "Init" | "Fini" | "SetEnabled" | "SetVolume" => {
                                    debug!(member = %msg.member, "dbus audio listener event");
                                    if msg.member == "Fini" {
                                        aligner.clear();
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

/// Builds the exact `pacat` argv for raw 48 kHz `s16le` stereo playback into `sq_audio`.
pub fn pacat_args() -> Vec<String> {
    vec![
        "--playback".to_string(),
        "--raw".to_string(),
        "--format=s16le".to_string(),
        format!("--rate={PCM_SAMPLE_RATE}"),
        format!("--channels={PCM_CHANNELS}"),
        format!("--device={PULSE_SINK_NAME}"),
        "--latency-msec=40".to_string(),
        "--client-name=sq-audio".to_string(),
        "--stream-name=guest".to_string(),
    ]
}

/// Drains aligned PCM chunks from `queue` into `pacat` connected to PulseAudio's
/// `sq_audio` null-sink, respawning `pacat` cleanly on transient exit.
pub async fn run_pacat_sink(queue: Arc<PcmDropOldestQueue>, mut shutdown: watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        // Wait until PulseAudio Unix socket exists before spawning pacat.
        if !Path::new(PULSE_SOCK).exists() {
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = shutdown.changed() => return,
            }
            continue;
        }

        // Wait for the first chunk before spawning pacat so idle setups don't
        // hold an unused playback stream open.
        let first = tokio::select! {
            c = queue.pop() => match c {
                Some(v) => v,
                None => return,
            },
            _ = shutdown.changed() => return,
        };

        let mut child = match Command::new("pacat")
            .args(pacat_args())
            .env("PULSE_SERVER", format!("unix:{PULSE_SOCK}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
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

        if let Err(err) = stdin.write_all(&first).await {
            warn!(err = %err, "pacat initial write failed — restarting");
            let _ = child.kill().await;
            continue;
        }

        loop {
            tokio::select! {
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
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        let _ = stdin.shutdown().await;
                        let _ = child.kill().await;
                        return;
                    }
                }
            }
        }

        drop(stdin);
        let _ = child.kill().await;
        let _ = child.wait().await;
        tokio::select! {
            _ = sleep(Duration::from_millis(500)) => {}
            _ = shutdown.changed() => return,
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

    #[tokio::test]
    async fn drop_oldest_queue_preserves_newest_8_chunks() {
        let q = PcmDropOldestQueue::new(PCM_QUEUE_CAPACITY);
        for i in 0..12u8 {
            q.push(vec![i, i, i, i]);
        }
        assert_eq!(q.dropped_count(), 4);
        for expected in 4..12u8 {
            let got = q.pop().await.unwrap();
            assert_eq!(got, vec![expected; 4]);
        }
    }

    #[test]
    fn pacat_args_and_pulse_sock_match_selkies_contract() {
        assert_eq!(PULSE_SOCK, crate::selkies::PULSE_SOCK);
        assert_eq!(PULSE_SOCK, "/tmp/pulse-native");
        assert_eq!(PULSE_SINK_NAME, crate::selkies::PULSE_SINK_NAME);
        let args = pacat_args();
        assert!(args.contains(&"--raw".to_string()));
        assert!(args.contains(&"--format=s16le".to_string()));
        assert!(args.contains(&"--rate=48000".to_string()));
        assert!(args.contains(&"--channels=2".to_string()));
        assert!(args.contains(&"--device=sq_audio".to_string()));
    }

    #[tokio::test]
    async fn dbus_audio_out_listener_streams_aligned_pcm() {
        use crate::dbus::wire::{DBUS_TYPE_METHOD_RETURN, enc_basic, unix_socketpair};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_end, server_end) = unix_socketpair().unwrap();
        let client = Arc::new(AsyncMutex::new(DBusConn::from_authenticated_stream(
            client_end,
        )));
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
}
