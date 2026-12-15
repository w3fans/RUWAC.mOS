use ruwac_core::{Handle, Message};
use ruwac_protocol::{Error, Request, id, read_async, request, response, write_async};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    sync::{Notify, Semaphore},
};
struct Guard {
    socket: PathBuf,
    dev: u64,
    ino: u64,
    _lock: File,
}
impl Drop for Guard {
    fn drop(&mut self) {
        if let Ok(m) = fs::symlink_metadata(&self.socket) {
            if m.dev() == self.dev && m.ino() == self.ino {
                let _ = fs::remove_file(&self.socket);
            }
        }
    }
}
pub async fn serve(socket: &Path, required_session: Option<&str>) -> std::io::Result<()> {
    let uid = unsafe { libc::geteuid() };
    let parent = socket
        .parent()
        .ok_or_else(|| std::io::Error::other("socket needs parent directory"))?;
    if !parent.exists() {
        fs::DirBuilder::new().mode(0o700).create(parent)?;
    }
    let m = fs::symlink_metadata(parent)?;
    if !m.is_dir() || m.uid() != uid || m.mode() & 0o077 != 0 {
        return Err(std::io::Error::other(
            "socket parent must be an owned private directory (0700)",
        ));
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(socket.with_extension("lock"))?;
    let m = lock.metadata()?;
    if !m.is_file() || m.uid() != uid || m.mode() & 0o077 != 0 || m.nlink() != 1 {
        return Err(std::io::Error::other("unsafe lock file"));
    }
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::other("daemon already owns start lock"));
    }
    if let Ok(m) = fs::symlink_metadata(socket) {
        if !m.file_type().is_socket() || m.uid() != uid {
            return Err(std::io::Error::other(
                "refusing to replace non-owned socket",
            ));
        }
        if UnixStream::connect(socket).await.is_ok() {
            return Err(std::io::Error::other("socket already active"));
        }
        fs::remove_file(socket)?;
    }
    // Validate the locked checkpoint before advertising a ready socket.
    let state_path = checkpoint_path(socket)?;
    let store = ruwac_core::Store::open(&state_path)?;
    let handle = ruwac_core::start_with_store(Some(store), required_session)?;

    // No connection can start a PTY while the socket is being bound.

    // Give the socket its final mode at bind time so another launcher can
    // validate it immediately. Restore the caller's mask for later files and PTYs.
    let previous_mask = unsafe { libc::umask(0o177) };
    let listener = UnixListener::bind(socket);
    unsafe { libc::umask(previous_mask) };
    let listener = listener?;
    let m = fs::symlink_metadata(socket)?;
    let _guard = Guard {
        socket: socket.into(),
        dev: m.dev(),
        ino: m.ino(),
        _lock: lock,
    };
    let stop = Arc::new(Notify::new());
    let limit = Arc::new(Semaphore::new(64));
    // Bound outstanding large snapshots independently of the small control API.
    let render_budget = Arc::new(Semaphore::new(2));
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = stop.notified() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = term.recv() => break,
            accepted = listener.accept() => {
                use std::io::ErrorKind;
                let (stream, _) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) if matches!(error.kind(), ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset |
                        ErrorKind::Interrupted | ErrorKind::NotConnected) => continue,
                    Err(error) => return Err(error),
                };
                // Darwin can return ENOTCONN if a short-lived client leaves
                // before the peer credential lookup. Refuse only that peer.
                if !stream.peer_cred().is_ok_and(|credentials| credentials.uid() == uid) { continue; }
                let Ok(permit) = limit.clone().try_acquire_owned() else { continue; };
                let h = handle.clone();
                let stop = stop.clone();
                let renders = render_budget.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let client = id("client");
                    let _ = connection(stream, &h, &client, stop, renders).await;
                    let _ = h.tx.send(Message::Disconnect(client)).await;
                });
            }
        }
    }
    let _ = handle
        .call(request("daemon.stop", json!({})), "shutdown")
        .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    Ok(())
}
use std::os::unix::fs::DirBuilderExt;
async fn write(stream: &mut UnixStream, v: &Value) -> std::io::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), write_async(stream, v))
        .await
        .map_err(|_| std::io::Error::other("write timeout"))?
}
async fn connection(
    mut stream: UnixStream,
    h: &Handle,
    c: &str,
    stop: Arc<Notify>,
    render_budget: Arc<Semaphore>,
) -> std::io::Result<()> {
    loop {
        let b = match tokio::time::timeout(Duration::from_secs(60), read_async(&mut stream)).await {
            Ok(Ok(b)) => b,
            _ => return Ok(()),
        };
        let r: Request = match serde_json::from_slice(&b) {
            Ok(r) => r,
            Err(e) => {
                write(
                    &mut stream,
                    &response(
                        &Value::Null,
                        Err(Error::new("INVALID_REQUEST", e.to_string())),
                    ),
                )
                .await?;
                continue;
            }
        };
        if r.method == "events.subscribe" {
            if r.version != 0 {
                write(
                    &mut stream,
                    &response(
                        &r.id,
                        Err(Error::new("VERSION", "supported protocol version is 0")),
                    ),
                )
                .await?;
                continue;
            }
            let mut rev = h.revision.clone();
            let revision = *rev.borrow_and_update();
            write(
                &mut stream,
                &response(&r.id, Ok(json!({"subscribed":true,"revision":revision}))),
            )
            .await?;
            let mut peer = [0u8; 1];
            loop {
                // A subscribed connection is dedicated to events. Release its
                // connection slot as soon as the peer leaves, even if no
                // terminal produces another revision.
                let changed = tokio::select! {
                    result = stream.read(&mut peer) => return result.map(|_| ()),
                    changed = rev.changed() => changed,
                };
                if changed.is_err() {
                    return Ok(());
                }
                let n = *rev.borrow_and_update();
                write(
                    &mut stream,
                    &json!({"version":0,"event":"state.changed","revision":n}),
                )
                .await?;
            }
        }
        if r.method == "pane.wait" {
            let timeout = r
                .params
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(20000);
            if timeout > 60000 || r.params.get("contains").and_then(Value::as_str).is_none() {
                write(
                    &mut stream,
                    &response(
                        &r.id,
                        Err(Error::new(
                            "INVALID_PARAMS",
                            "contains required; timeout_ms max 60000",
                        )),
                    ),
                )
                .await?;
                continue;
            }
            let mut rev = h.revision.clone();
            let result = tokio::time::timeout(Duration::from_millis(timeout), async {
                loop {
                    let out = h.call(r.clone(), c).await?;
                    if out["matched"] == true {
                        return Ok(out);
                    }
                    if out["ended"] == true {
                        return Err(Error::new("PANE_EXITED", "pane exited before match"));
                    }
                    rev.changed()
                        .await
                        .map_err(|_| Error::new("UNAVAILABLE", "daemon stopped"))?;
                }
            })
            .await
            .unwrap_or_else(|_| Err(Error::new("TIMEOUT", "text not observed before deadline")));
            write(&mut stream, &response(&r.id, result)).await?;
            continue;
        }
        let response_limit = if r.method == "client.render" {
            match r.params.get("max_response_bytes") {
                None => ruwac_protocol::MAX_FRAME,
                Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
                    Some(n)
                        if (ruwac_protocol::MAX_FRAME..=ruwac_protocol::MAX_RENDER_FRAME)
                            .contains(&n) =>
                    {
                        n
                    }
                    _ => {
                        write(
                            &mut stream,
                            &response(
                                &r.id,
                                Err(Error::new(
                                    "INVALID_PARAMS",
                                    "invalid render response bound",
                                )),
                            ),
                        )
                        .await?;
                        continue;
                    }
                },
            }
        } else {
            ruwac_protocol::MAX_FRAME
        };
        let _render_permit = if response_limit > ruwac_protocol::MAX_FRAME {
            match tokio::time::timeout(
                Duration::from_secs(10),
                render_budget.clone().acquire_owned(),
            )
            .await
            {
                Ok(Ok(permit)) => Some(permit),
                _ => {
                    write(
                        &mut stream,
                        &response(
                            &r.id,
                            Err(Error::new(
                                "BUSY",
                                "large render budget busy; retry a render later",
                            )),
                        ),
                    )
                    .await?;
                    continue;
                }
            }
        } else {
            None
        };
        let result = tokio::time::timeout(Duration::from_secs(10), h.call(r.clone(), c))
            .await
            .unwrap_or_else(|_| {
                Err(Error::new(
                    "TIMEOUT",
                    "request timed out; mutation outcome may be unknown",
                ))
            });
        let stopping = matches!(
            r.method.as_str(),
            "daemon.stop"
                | "daemon.stopIfIdle"
                | "daemon.stopIfEmpty"
                | ruwac_protocol::STOP_CONFIRMED
        ) && result.is_ok();
        let value = response(&r.id, result);
        let bytes = ruwac_protocol::encode_frame(&value, response_limit).or_else(|_| {
            ruwac_protocol::encode_frame(&response(&r.id, Err(Error::new("LIMIT", "response exceeds the requested frame bound; terminal renders may opt in to max_response_bytes"))), ruwac_protocol::MAX_FRAME)
        })?;
        let written = tokio::time::timeout(Duration::from_secs(10), async {
            use tokio::io::AsyncWriteExt;
            stream.write_u32(bytes.len() as u32).await?;
            stream.write_all(&bytes).await?;
            stream.flush().await
        })
        .await;
        if stopping {
            stop.notify_one();
        }
        written.map_err(|_| std::io::Error::other("write timeout"))??;
        if stopping {
            return Ok(());
        }
    }
}

/// The ordinary daemon persists outside the volatile runtime directory. Custom
/// sockets keep state alongside their private fixture/workspace unless explicitly
/// given a durable state file. No owner configuration or credentials are read.
fn checkpoint_path(socket: &Path) -> std::io::Result<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("RUWAC_STATE_FILE") {
        return Ok(path.into());
    }
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .map(|r| format!("{r}/ruwac"))
        .unwrap_or_else(|_| format!("/tmp/ruwac-{}", unsafe { libc::geteuid() }));
    if socket != Path::new(&runtime).join("control.sock") {
        return Ok(socket.with_extension("history.json"));
    }
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => std::path::PathBuf::from(std::env::var_os("HOME").ok_or_else(|| {
            std::io::Error::other("HOME or explicit RUWAC_STATE_FILE required for default daemon")
        })?)
        .join(".local/state"),
    };
    if !base.is_absolute() {
        return Err(std::io::Error::other("state home must be absolute"));
    }
    let directory = base.join("RUWAC");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    // Store::open validates the resulting private, nonsymlink directory.
    Ok(directory.join("terminal-history.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{mpsc, watch};

    #[tokio::test]
    async fn event_subscription_delivers_new_revisions_and_releases_an_idle_peer() {
        let (revision_tx, revision) = watch::channel(0);
        revision_tx.send(1).unwrap();
        let (tx, _requests) = mpsc::channel(1);
        let handle = Handle { tx, revision };
        let (mut peer, stream) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move {
            connection(
                stream,
                &handle,
                "subscriber",
                Arc::new(Notify::new()),
                Arc::new(Semaphore::new(2)),
            )
            .await
        });
        let deadline = Duration::from_secs(2);
        let request = serde_json::to_value(request("events.subscribe", json!({}))).unwrap();
        write_async(&mut peer, &request).await.unwrap();
        let ack = tokio::time::timeout(deadline, read_async(&mut peer))
            .await
            .unwrap()
            .unwrap();
        let ack: Value = serde_json::from_slice(&ack).unwrap();
        assert_eq!(ack["id"], request["id"]);
        assert_eq!(ack["result"], json!({"subscribed":true,"revision":1}));
        let mut unexpected = [0u8; 1];
        assert!(
            tokio::time::timeout(Duration::from_millis(30), peer.read(&mut unexpected))
                .await
                .is_err(),
            "the acknowledged revision was sent again"
        );

        revision_tx.send(2).unwrap();
        let event = tokio::time::timeout(deadline, read_async(&mut peer))
            .await
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_slice(&event).unwrap();
        assert_eq!(
            event,
            json!({"version":0,"event":"state.changed","revision":2})
        );
        drop(peer);
        tokio::time::timeout(deadline, server)
            .await
            .expect("closed subscription held the connection open")
            .unwrap()
            .unwrap();
    }
}
