//! `modu-server serve`: the session layer on a Unix socket.
//!
//! Everything a session does — creating it, running turns, approvals, models,
//! MCP, history — is `modu_cli::session`, the same code plain `modu` runs in
//! process. This file is only the transport: accept connections, turn frames
//! into `Op`s for a [`Connection`], and write its `Event`s back as frames.

use std::path::Path;
use std::sync::Arc;

use tokio::io::AsyncReadExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use modu_protocol::{
    Event, FrameKind, Op, decode_frame, encode_frame, read_frame_async, write_frame_async,
};

pub use modu_cli::session::{ApprovalPolicy, Connection, State};

/// Start the server and accept connections until `shutdown` is signalled.
pub async fn serve(
    state: Arc<State>,
    socket_path: &Path,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    // Clean up a stale socket left by a previous run, otherwise bind fails —
    // but probe liveness first.
    //
    // Unconditional unlink has two real consequences: if two modu processes coexist,
    // the later one deletes the earlier one's **live** socket (old process and
    // old connections still exist, but new clients all land on the new one, and
    // the two sides cannot see each other's sessions); and cleanup on old-modu
    // exit would also delete the new modu's socket.
    if socket_path.exists() {
        match tokio::net::UnixStream::connect(socket_path).await {
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrInUse,
                    format!(
                        "a server is already running on {} (do not start two at once: sessions would split into two mutually invisible halves)",
                        socket_path.display()
                    ),
                ));
            }
            // Cannot connect = stale socket file, safe to delete
            Err(_) => {
                let _ = std::fs::remove_file(socket_path);
            }
        }
    }

    let listener = UnixListener::bind(socket_path)?;
    // Owner-only access: this socket can read/write files and run commands
    restrict_permissions(socket_path);

    // See the select below: once every sender is dropped, stop polling this arm.
    let mut listening_shutdown = true;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(stream, st).await {
                                // Client disconnect is normal, not reported as an error
                                if e.kind() != std::io::ErrorKind::UnexpectedEof {
                                    eprintln!("[modu] connection ended: {e}");
                                }
                            }
                        });
                    }
                    Err(e) => eprintln!("[modu] accept failed: {e}"),
                }
            }
            // When every sender is dropped, `changed()` returns Err **immediately**,
            // and every subsequent call also returns immediately — leaving it as-is
            // would make this arm always ready and the select spin a core (every
            // `Harness::start` in the integration tests drops `_tx`, which is
            // exactly this path). Dropping the sender is **not** a shutdown: it
            // only means "there will be no further shutdown signal". So stop
            // polling this arm, rather than exiting the server.
            changed = shutdown.changed(), if listening_shutdown => {
                if changed.is_err() {
                    listening_shutdown = false;
                } else if *shutdown.borrow() {
                    break;
                }
            }
        }
    }

    let _ = std::fs::remove_file(socket_path);
    Ok(())
}

fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Handle the full lifetime of one client connection.
async fn handle_client(stream: UnixStream, state: Arc<State>) -> std::io::Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();

    // Event pump: write Events pushed to this client onto the socket.
    // Separate from the read loop because session execution is async — the
    // read loop must not block waiting for events.
    //
    // If the pump dies, the read loop must know: an event that cannot be
    // written (over MAX_FRAME_BYTES, or a socket error) used to only break
    // the pump, while the read loop kept running — this connection would then
    // "accept requests and never get a reply", looking like a total hang with
    // no error. Only the read loop can actually end the connection.
    let (pump_died_tx, mut pump_died) = tokio::sync::oneshot::channel::<()>();
    let mut pump = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let payload = match postcard::to_allocvec(&ev) {
                Ok(p) => p,
                Err(_) => continue,
            };
            if write_frame_async(&mut writer, FrameKind::Event, &payload)
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = pump_died_tx.send(());
    });

    let conn = Connection::new(state, tx);
    let mut refused = false;
    loop {
        let frame = tokio::select! {
            r = read_frame_async(&mut reader) => r,
            // Event pump has exited: this connection can no longer talk back
            _ = &mut pump_died => break,
        };
        let (kind, payload) = match frame {
            Ok(v) => v,
            Err(_) => break, // peer closed
        };
        if kind != FrameKind::Op {
            continue;
        }
        match postcard::from_bytes::<Op>(&payload) {
            Ok(op) => {
                if !conn.handle(op).await {
                    refused = true;
                    break;
                }
            }
            Err(e) => conn.unparseable(&e.to_string()),
        }
    }

    conn.close().await;
    if refused {
        // The refusal is the last thing this client hears: let the pump write
        // it before the socket closes (the sender is gone, so it drains and ends).
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), &mut pump).await;
    }
    pump.abort();
    Ok(())
}

/// For tests and debugging: encode an event as a frame (handy for assertions).
pub fn encode_event(ev: &Event) -> Vec<u8> {
    let payload = postcard::to_allocvec(ev).expect("failed to encode event");
    encode_frame(FrameKind::Event, &payload).expect("failed to encode frame")
}

/// For tests and debugging: decode one event frame from a buffer.
pub fn decode_event(buf: &[u8]) -> Option<Event> {
    let (kind, payload) = decode_frame(buf).ok()?;
    if kind != FrameKind::Event {
        return None;
    }
    postcard::from_bytes(payload).ok()
}

/// For tests: read and discard until one event arrives.
pub async fn read_event(stream: &mut UnixStream) -> std::io::Result<Event> {
    let (kind, payload) = read_frame_async(stream)
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    debug_assert_eq!(kind, FrameKind::Event);
    postcard::from_bytes(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}

/// For tests: send one Op.
pub async fn write_op(stream: &mut UnixStream, op: &Op) -> std::io::Result<()> {
    let payload = postcard::to_allocvec(op)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    write_frame_async(stream, FrameKind::Op, &payload)
        .await
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(())
}

/// For tests: read N bytes on a connection (used to confirm the peer has closed).
pub async fn read_until_eof(stream: &mut UnixStream) -> std::io::Result<usize> {
    let mut buf = [0u8; 4096];
    let mut total = 0;
    loop {
        match stream.read(&mut buf).await {
            Ok(0) => return Ok(total),
            Ok(n) => total += n,
            Err(e) => return Err(e),
        }
    }
}
