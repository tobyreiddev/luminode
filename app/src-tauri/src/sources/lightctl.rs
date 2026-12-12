//! Unix-socket listener for the `lightctl` CLI (cli/lightctl).
//!
//! Protocol: newline-delimited JSON, one event per line:
//!     {"type": "progress", "payload": {"percent": 42}}
//!     {"source": "claude", "type": "usage", "payload": {"session": 24}}
//! `source` is optional and defaults to "cli" (the `lightctl claude` bridge
//! sets it so Claude events aren't conflated with terminal ones). Replies
//! `ok\n`, or `err\n` for unparseable lines. The socket lives in the app
//! data dir; lightctl computes the same path, overridable via
//! $LIGHTCTL_SOCK on both sides.

use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::Semaphore;

use crate::events::{Bus, Event};

pub const SOCKET_NAME: &str = "lightctl.sock";
const MAX_LINE_BYTES: usize = 65_536;
const MAX_CONNECTIONS: usize = 32;
const IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// A second instance must leave a live listener alone. Only recover a
// refused socket in a directory controlled by this account.
async fn bind_socket(path: &Path) -> io::Result<UnixListener> {
    let uid = rustix::process::geteuid().as_raw();
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = dir.metadata()?;
    if parent.uid() != uid || parent.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "use a private socket directory",
        ));
    }
    if let Ok(meta) = path.symlink_metadata() {
        if !meta.file_type().is_socket() || meta.uid() != uid {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        match tokio::net::UnixStream::connect(path).await {
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                let current = path.symlink_metadata()?;
                if current.ino() != meta.ino() || current.dev() != meta.dev() {
                    return Err(io::ErrorKind::AddrInUse.into());
                }
                std::fs::remove_file(path)?;
            }
            Err(e) => return Err(e),
            Ok(_) => return Err(io::ErrorKind::AddrInUse.into()),
        }
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

// Keep fingerprints in this process. The next statusline update repopulates
// the gauge after a restart, without writing session IDs into filenames.
#[derive(Default)]
struct UsageCache(std::collections::HashMap<String, [Option<i64>; 2]>);

impl UsageCache {
    fn accept(&mut self, event: &Event) -> bool {
        if event.source != "claude" {
            return true;
        }
        let session = event.payload["session_id"].as_str().unwrap_or_default();
        if event.event_type == "active" {
            self.0.remove(session);
        }
        if event.event_type != "usage" {
            return true;
        }
        let values =
            ["session", "weekly"].map(|key| event.payload[key].as_f64().map(|n| n.round() as i64));
        if self.0.len() >= 256 {
            self.0.clear();
        }
        self.0.insert(session.to_owned(), values) != Some(values)
    }
}

pub fn spawn(sock_path: PathBuf, bus: Bus) {
    tauri::async_runtime::spawn(async move {
        let listener = match bind_socket(&sock_path).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("lightctl: cannot bind {}: {e}", sock_path.display());
                return;
            }
        };
        let usage = Arc::new(Mutex::new(UsageCache::default()));
        let permits = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            if !stream
                .peer_cred()
                .is_ok_and(|peer| peer.uid() == rustix::process::geteuid().as_raw())
            {
                continue;
            }
            let usage = Arc::clone(&usage);
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                continue;
            };
            let bus = bus.clone();
            tauri::async_runtime::spawn(async move {
                let _permit = permit;
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);
                loop {
                    let read =
                        tokio::time::timeout(IO_TIMEOUT, read_bounded_line(&mut reader)).await;
                    let Ok(Ok(Some(line))) = read else { break };
                    let reply = match line.as_deref() {
                        Some(line) => match parse_line(line) {
                            Some(ev) => {
                                if usage.lock().unwrap().accept(&ev) {
                                    let _ = bus.send(ev);
                                }
                                "ok\n"
                            }
                            None => "err\n",
                        },
                        None => "err\n",
                    };
                    if !matches!(
                        tokio::time::timeout(IO_TIMEOUT, write_half.write_all(reply.as_bytes()))
                            .await,
                        Ok(Ok(()))
                    ) {
                        break;
                    }
                    if line.is_none() {
                        break;
                    }
                }
            });
        }
    });
}

/// Read one newline-delimited UTF-8 message without allocating beyond the
/// protocol limit. `Some(None)` is a rejected line; `None` is clean EOF.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Option<String>>> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if out.is_empty() { None } else { Some(None) });
        }
        let newline = buf.iter().position(|b| *b == b'\n');
        let take = newline.map_or(buf.len(), |i| i + 1);
        if out.len() + take > MAX_LINE_BYTES {
            reader.consume(take);
            return Ok(Some(None));
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if newline.is_some() {
            out.pop();
            if out.last() == Some(&b'\r') {
                out.pop();
            }
            return Ok(Some(String::from_utf8(out).ok()));
        }
    }
}

fn parse_line(line: &str) -> Option<Event> {
    if line.len() > MAX_LINE_BYTES {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let event_type = v.get("type")?.as_str()?.to_string();
    let source = match v.get("source") {
        None => "cli",
        Some(s) => s.as_str()?,
    };
    if source != "cli" && source != "claude" && source != "codex" {
        return None;
    }
    if event_type.trim().is_empty()
        || event_type.len() > 64
        || event_type.chars().any(char::is_control)
    {
        return None;
    }
    let payload = v.get("payload").cloned().unwrap_or(serde_json::Value::Null);
    // Only these Claude events use the ID for session tracking. Other
    // producers are free to use the same key in an arbitrary JSON payload.
    if source == "claude" && matches!(event_type.as_str(), "active" | "usage") {
        if let Some(id) = payload.get("session_id") {
            let id = id.as_str()?;
            if id.len() > 256 || id.chars().any(char::is_control) {
                return None;
            }
        }
    }
    Some(Event::new(source, &event_type, payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_validation_is_scoped_to_claude_session_tracking() {
        let event = parse_line(r#"{"type":"build","payload":{"session_id":42}}"#).unwrap();
        assert_eq!(event.payload["session_id"], 42);
        for kind in ["active", "usage"] {
            for id in [
                serde_json::json!(42),
                serde_json::json!("x".repeat(257)),
                serde_json::json!("bad\nid"),
            ] {
                let line = serde_json::json!({
                    "source":"claude", "type":kind, "payload":{"session_id":id}
                });
                assert!(parse_line(&line.to_string()).is_none());
            }
        }
    }

    #[test]
    fn only_known_sources_and_sane_types_are_accepted() {
        assert!(parse_line(r#"{"source":"codex","type":"active"}"#).is_some());
        assert!(parse_line(r#"{"source":"system","type":"screen_locked"}"#).is_none());
        assert!(parse_line(r#"{"type":""}"#).is_none());
        assert!(parse_line("not json").is_none());
    }

    #[test]
    fn legacy_run_arguments_never_reach_the_bus() {
        for kind in ["run_started", "run_succeeded", "run_failed"] {
            let line = serde_json::json!({
                "type": kind,
                "payload": {"command":"/usr/bin/tool --private example", "duration_secs":1}
            });
            let ev = parse_line(&line.to_string()).unwrap();
            assert_eq!(ev.payload["command"], "[redacted]");
            assert_eq!(ev.payload["duration_secs"], 1);
        }
        let parsed = |line| parse_line(line).unwrap().payload["command"].clone();
        assert_eq!(
            parsed(r#"{"type":"run_started","payload":{"command":"/bin/sh"}}"#),
            "sh"
        );
        assert_eq!(
            parsed(r#"{"type":"run_started","payload":{"command":"make"}}"#),
            "make"
        );
        assert_eq!(
            parsed(r#"{"type":"custom","payload":{"command":"two words"}}"#),
            "two words"
        );
    }

    #[tokio::test]
    async fn bounded_reader_rejects_oversized_lines() {
        let input = format!("{}\n", "x".repeat(MAX_LINE_BYTES));
        let mut reader = BufReader::new(input.as_bytes());
        assert!(read_bounded_line(&mut reader)
            .await
            .unwrap()
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn bind_only_replaces_stale_sockets() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("lightctl.sock");
        std::fs::write(&path, "keep").unwrap();
        assert!(bind_socket(&path).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
        let sock = dir.path().join("app.sock");
        let first = bind_socket(&sock).await.unwrap();
        assert_eq!(sock.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(bind_socket(&sock).await.is_err());
        drop(first);
        assert!(bind_socket(&sock).await.is_ok());
    }

    #[test]
    fn usage_deduplicates_per_session_until_the_next_prompt() {
        let mut cache = UsageCache::default();
        let usage = |id: &str| {
            Event::new(
                "claude",
                "usage",
                serde_json::json!({"session_id":id,"weekly":22.2}),
            )
        };
        assert!(cache.accept(&usage("a")));
        assert!(cache.accept(&usage("b")));
        assert!(!cache.accept(&usage("a")));
        assert!(cache.accept(&Event::new(
            "claude",
            "active",
            serde_json::json!({"session_id":"a"})
        )));
        assert!(cache.accept(&usage("a")));
    }
}
