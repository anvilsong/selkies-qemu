#![forbid(unsafe_code)]

//! Lightweight QEMU Guest Agent (`qga`) client over Unix domain sockets.
//!
//! Currently implements the minimal, hardened `guest-sync-delimited` +
//! `guest-set-time` sequence used after `CheckpointManager::start_restore`
//! to resynchronize guest wall-clock time without pulling in extra crates.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

/// Default end-to-end timeout for a single QGA clock-sync exchange.
pub const QGA_DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// Hard anti-OOM cap on any single JSON response line read from QGA (`64 KiB`).
pub const QGA_MAX_LINE_BYTES: usize = 64 * 1024;

/// Hard anti-OOM cap on stale bytes drained while scanning for `0xFF` sentinel.
const QGA_MAX_DRAIN_BYTES: usize = 64 * 1024;

/// Maximum `0xFF`-delimited frames inspected while matching our `guest-sync-delimited` ID.
const QGA_MAX_SYNC_FRAMES: usize = 16;

/// QGA delimited-sync sentinel byte (`0xFF`).
const QGA_SENTINEL: u8 = 0xFF;

/// Connects to a QEMU Guest Agent Unix stream socket at `socket_path`,
/// synchronizes framing via `guest-sync-delimited`, and updates guest UTC time
/// to host `SystemTime::now()` via `guest-set-time` within `op_timeout`.
pub async fn sync_guest_clock(socket_path: &Path, op_timeout: Duration) -> Result<(), String> {
    timeout(op_timeout, sync_guest_clock_inner(socket_path))
        .await
        .map_err(|_| {
            format!(
                "qga sync_guest_clock {:?}: timed out after {}ms",
                socket_path,
                op_timeout.as_millis()
            )
        })?
}

async fn sync_guest_clock_inner(socket_path: &Path) -> Result<(), String> {
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|e| format!("qga connect {:?}: {e}", socket_path))?;
    let mut reader = BufReader::new(stream);

    // 1. Send 0xFF sentinel + guest-sync-delimited with a fresh positive sync ID.
    let sync_id = random_sync_id();
    let mut sync_req = Vec::with_capacity(96);
    sync_req.push(QGA_SENTINEL);
    let sync_json = serde_json::to_vec(&json!({
        "execute": "guest-sync-delimited",
        "arguments": { "id": sync_id },
    }))
    .map_err(|e| format!("qga encode guest-sync-delimited: {e}"))?;
    sync_req.extend_from_slice(&sync_json);
    sync_req.push(b'\n');

    reader
        .get_mut()
        .write_all(&sync_req)
        .await
        .map_err(|e| format!("qga write guest-sync-delimited: {e}"))?;
    reader
        .get_mut()
        .flush()
        .await
        .map_err(|e| format!("qga flush guest-sync-delimited: {e}"))?;

    // 2. Drain any stale bytes until 0xFF + matching `{"return": <sync_id>}`.
    let mut synced = false;
    for _ in 0..QGA_MAX_SYNC_FRAMES {
        drain_until_sentinel(&mut reader, QGA_MAX_DRAIN_BYTES).await?;
        let line = read_bounded_line(&mut reader, QGA_MAX_LINE_BYTES).await?;
        let val: Value = serde_json::from_slice(&line)
            .map_err(|e| format!("qga invalid JSON after sync sentinel: {e}"))?;
        if let Some(err) = format_qga_error(&val) {
            return Err(format!("qga guest-sync-delimited error: {err}"));
        }
        if val.get("return").and_then(Value::as_i64) == Some(sync_id) {
            synced = true;
            break;
        }
    }
    if !synced {
        return Err("qga guest-sync-delimited did not return matching id".to_string());
    }

    // 3. Send guest-set-time with current host UTC epoch nanoseconds.
    let now_ns = current_unix_epoch_ns()?;
    let mut set_time_req = serde_json::to_vec(&json!({
        "execute": "guest-set-time",
        "arguments": { "time": now_ns },
    }))
    .map_err(|e| format!("qga encode guest-set-time: {e}"))?;
    set_time_req.push(b'\n');

    reader
        .get_mut()
        .write_all(&set_time_req)
        .await
        .map_err(|e| format!("qga write guest-set-time: {e}"))?;
    reader
        .get_mut()
        .flush()
        .await
        .map_err(|e| format!("qga flush guest-set-time: {e}"))?;

    // 4. Verify `{"return": {}}` (or surface QGA error cleanly).
    let reply_line = read_bounded_line(&mut reader, QGA_MAX_LINE_BYTES).await?;
    let reply: Value = serde_json::from_slice(&reply_line)
        .map_err(|e| format!("qga invalid JSON on guest-set-time: {e}"))?;
    if let Some(err) = format_qga_error(&reply) {
        return Err(format!("qga guest-set-time error: {err}"));
    }
    if reply.get("return").is_some() {
        Ok(())
    } else {
        Err("qga guest-set-time returned unexpected payload without 'return'".to_string())
    }
}

fn current_unix_epoch_ns() -> Result<i64, String> {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("host system clock before UNIX_EPOCH: {e}"))?;
    i64::try_from(dur.as_nanos())
        .map_err(|_| "host system clock nanoseconds exceed i64::MAX".to_string())
}

fn random_sync_id() -> i64 {
    let mut buf = [0u8; 4];
    let _ = getrandom::fill(&mut buf);
    let positive = (u32::from_le_bytes(buf) & 0x7FFF_FFFF).max(1);
    i64::from(positive)
}

fn format_qga_error(val: &Value) -> Option<String> {
    let err = val.get("error")?.as_object()?;
    let class = err
        .get("class")
        .and_then(Value::as_str)
        .unwrap_or("GenericError");
    let desc = err
        .get("desc")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    Some(format!("{class}: {desc}"))
}

async fn drain_until_sentinel(
    reader: &mut BufReader<UnixStream>,
    max_bytes: usize,
) -> Result<(), String> {
    let mut drained = 0usize;
    loop {
        let buf = reader
            .fill_buf()
            .await
            .map_err(|e| format!("qga read while draining sentinel: {e}"))?;
        if buf.is_empty() {
            return Err("qga stream closed before 0xFF sync sentinel".to_string());
        }
        if let Some(pos) = buf.iter().position(|&b| b == QGA_SENTINEL) {
            if drained.saturating_add(pos) > max_bytes {
                return Err(format!(
                    "qga stream exceeded {max_bytes} bytes before 0xFF sync sentinel"
                ));
            }
            reader.consume(pos + 1);
            return Ok(());
        }
        let n = buf.len();
        drained = drained.saturating_add(n);
        reader.consume(n);
        if drained > max_bytes {
            return Err(format!(
                "qga stream exceeded {max_bytes} bytes before 0xFF sync sentinel"
            ));
        }
    }
}

async fn read_bounded_line(
    reader: &mut BufReader<UnixStream>,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let buf = reader
            .fill_buf()
            .await
            .map_err(|e| format!("qga read line: {e}"))?;
        if buf.is_empty() {
            return Err("qga stream closed before newline".to_string());
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            if out.len().saturating_add(pos) > max_bytes {
                return Err(format!("qga response line exceeded {max_bytes} bytes"));
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(out);
        }
        let n = buf.len();
        if out.len().saturating_add(n) > max_bytes {
            return Err(format!("qga response line exceeded {max_bytes} bytes"));
        }
        out.extend_from_slice(buf);
        reader.consume(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tokio::net::UnixListener;

    fn temp_qga_socket(tag: &str) -> PathBuf {
        let mut r = [0u8; 4];
        let _ = getrandom::fill(&mut r);
        let suffix = u32::from_le_bytes(r);
        std::env::temp_dir().join(format!(
            "selkies-qga-{tag}-{}-{suffix:08x}.sock",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn sync_guest_clock_drains_stale_bytes_and_sets_current_utc_ns() {
        let sock_path = temp_qga_socket("happy");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        let before_ns = current_unix_epoch_ns().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);

            // Emit stale pre-sentinel noise before responding to guest-sync-delimited.
            reader
                .get_mut()
                .write_all(b"{\"stale\":\"leftover\"}\n")
                .await
                .unwrap();

            drain_until_sentinel(&mut reader, 1024).await.unwrap();
            let sync_line = read_bounded_line(&mut reader, 1024).await.unwrap();
            let sync_req: Value = serde_json::from_slice(&sync_line).unwrap();
            assert_eq!(sync_req["execute"], "guest-sync-delimited");
            let id = sync_req["arguments"]["id"].as_i64().unwrap();
            assert!(id > 0);

            let mut reply = vec![QGA_SENTINEL];
            reply.extend_from_slice(format!("{{\"return\":{id}}}\n").as_bytes());
            reader.get_mut().write_all(&reply).await.unwrap();

            let set_line = read_bounded_line(&mut reader, 1024).await.unwrap();
            let set_req: Value = serde_json::from_slice(&set_line).unwrap();
            assert_eq!(set_req["execute"], "guest-set-time");
            let sent_ns = set_req["arguments"]["time"].as_i64().unwrap();
            reader
                .get_mut()
                .write_all(b"{\"return\":{}}\n")
                .await
                .unwrap();
            sent_ns
        });

        sync_guest_clock(&sock_path, Duration::from_secs(2))
            .await
            .unwrap();
        let sent_ns = server.await.unwrap();
        let after_ns = current_unix_epoch_ns().unwrap();
        assert!(sent_ns >= before_ns && sent_ns <= after_ns);

        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn sync_guest_clock_surfaces_qga_error_reply() {
        let sock_path = temp_qga_socket("err");
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();

        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            drain_until_sentinel(&mut reader, 1024).await.unwrap();
            let sync_line = read_bounded_line(&mut reader, 1024).await.unwrap();
            let sync_req: Value = serde_json::from_slice(&sync_line).unwrap();
            let id = sync_req["arguments"]["id"].as_i64().unwrap();
            let mut reply = vec![QGA_SENTINEL];
            reply.extend_from_slice(format!("{{\"return\":{id}}}\n").as_bytes());
            reader.get_mut().write_all(&reply).await.unwrap();

            let _ = read_bounded_line(&mut reader, 1024).await.unwrap();
            reader
                .get_mut()
                .write_all(
                    b"{\"error\":{\"class\":\"GenericError\",\"desc\":\"hwclock failed\"}}\n",
                )
                .await
                .unwrap();
        });

        let err = sync_guest_clock(&sock_path, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(err.contains("hwclock failed"), "unexpected error: {err}");
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn sync_guest_clock_enforces_timeout_oversized_line_and_missing_socket() {
        // 1. Missing socket fails cleanly.
        let missing = temp_qga_socket("missing");
        let _ = std::fs::remove_file(&missing);
        assert!(
            sync_guest_clock(&missing, Duration::from_millis(200))
                .await
                .is_err()
        );

        // 2. Stalled server triggers strict timeout.
        let stall_path = temp_qga_socket("timeout");
        let _ = std::fs::remove_file(&stall_path);
        let stall_listener = UnixListener::bind(&stall_path).unwrap();
        let _stall_srv = tokio::spawn(async move {
            let (_stream, _) = stall_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let err = sync_guest_clock(&stall_path, Duration::from_millis(80))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "expected timeout, got: {err}");
        let _ = std::fs::remove_file(&stall_path);

        // 3. Oversized (> 64 KiB) QGA response line is rejected without OOM.
        let big_path = temp_qga_socket("oversize");
        let _ = std::fs::remove_file(&big_path);
        let big_listener = UnixListener::bind(&big_path).unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = big_listener.accept().await.unwrap();
            let mut huge = vec![QGA_SENTINEL];
            huge.resize(1 + QGA_MAX_LINE_BYTES + 128, b'a');
            huge.push(b'\n');
            let _ = stream.write_all(&huge).await;
        });
        let err = sync_guest_clock(&big_path, Duration::from_secs(2))
            .await
            .unwrap_err();
        assert!(
            err.contains("exceeded"),
            "expected oversize error, got: {err}"
        );
        let _ = std::fs::remove_file(&big_path);
    }
}
