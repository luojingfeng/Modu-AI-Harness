//! Modu client connection.
//!
//! # Why send and receive are split into two channels
//!
//! The event loop waits in `select!` for both "keyboard events" and "modu
//! events", then also issues requests. If the connection were a `&mut self`
//! object, waiting and sending would fight over the same mutable borrow —
//! splitting into independent send and receive ends lets them not interfere,
//! and read/write each run on their own task.

use std::path::Path;
use std::sync::OnceLock;

use tokio::net::UnixStream;
use tokio::sync::mpsc;

use modu_protocol::{Event, FrameKind, Op, read_frame_async, write_frame_async};

/// Handle to a server connection.
pub struct ModuHandle {
    ops: mpsc::UnboundedSender<Op>,
    events: mpsc::UnboundedReceiver<Event>,
    /// 断了之后往哪儿重连。`None` = 重连不了（进程内后端：那条通道断了就是真没了）。
    ///
    /// 存的是**路径**而不是"重连函数"：客户端本来就只认 socket 路径，重连与首次
    /// 连接走同一段代码（`connect`），没有第二条路径要维护。
    target: Option<std::path::PathBuf>,
    /// Whether the connection is still healthy.
    alive: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Why it disconnected.
    ///
    /// When the read task drops, `ev_rx` only becomes `None`; the UI cannot
    /// tell "modu exited normally" from "protocol mismatch, cannot decode
    /// frames". A write-once `OnceLock` carries the reason out, without a
    /// lock (this crate relies on "no locks" so the event loop is never
    /// blocked) and without switching to a bounded channel.
    reason: std::sync::Arc<OnceLock<String>>,
}

impl ModuHandle {
    /// Connect to the server's socket.
    pub async fn connect(path: &Path) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path).await?;
        let (mut reader, mut writer) = stream.into_split();

        let (op_tx, mut op_rx) = mpsc::unbounded_channel::<Op>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Event>();
        let alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reason = std::sync::Arc::new(OnceLock::new());

        // Write task: encode Ops as frames and send them
        let write_alive = std::sync::Arc::clone(&alive);
        tokio::spawn(async move {
            while let Some(op) = op_rx.recv().await {
                let payload = match postcard::to_allocvec(&op) {
                    Ok(p) => p,
                    Err(_) => continue,
                };
                if write_frame_async(&mut writer, FrameKind::Op, &payload)
                    .await
                    .is_err()
                {
                    write_alive.store(false, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
            }
        });

        // Read task: decode Events and hand them to the UI
        let read_alive = std::sync::Arc::clone(&alive);
        let read_reason = std::sync::Arc::clone(&reason);
        tokio::spawn(async move {
            loop {
                match read_frame_async(&mut reader).await {
                    Ok((FrameKind::Event, payload)) => {
                        match postcard::from_bytes::<Event>(&payload) {
                            Ok(ev) => {
                                if ev_tx.send(ev).is_err() {
                                    break;
                                }
                            }
                            // An undecodable frame is a protocol mismatch and
                            // must not be swallowed. postcard is not
                            // self-describing: after Event fields are added,
                            // removed, or reordered, mismatched versions can
                            // **decode successfully into a different variant**
                            // — this path cannot catch that. `PROTOCOL_VERSION`
                            // at handshake is the guard (see the protocol crate).
                            Err(e) => {
                                let _ = read_reason.set(format!(
                                    "unparseable event frame from modu (protocol version mismatch?): {e}"
                                ));
                                break;
                            }
                        }
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        let _ = read_reason.set(format!("connection to modu lost: {e}"));
                        break;
                    }
                }
            }
            read_alive.store(false, std::sync::atomic::Ordering::Relaxed);
        });

        let mut handle = Self {
            ops: op_tx,
            events: ev_rx,
            alive,
            reason,
            target: Some(path.to_path_buf()),
        };
        handle.handshake().await?;
        Ok(handle)
    }

    /// Say which protocol this client speaks, and refuse to go on if the
    /// server speaks another.
    ///
    /// postcard numbers enum variants by position, so mismatched builds do not
    /// fail to decode — they decode into *other* messages. Before this check a
    /// mismatch showed up later as a dropped connection or as nonsense.
    ///
    /// A mismatch is `InvalidData`, which the reconnect loop treats as final:
    /// retrying cannot make two versions agree.
    async fn handshake(&mut self) -> std::io::Result<()> {
        use std::io::{Error, ErrorKind};
        let hello = Op::Hello {
            protocol: modu_protocol::PROTOCOL_VERSION,
            client: format!("modu-tui {}", env!("CARGO_PKG_VERSION")),
        };
        if !self.send(hello) {
            return Err(Error::other("connection closed during the handshake"));
        }
        let reply =
            tokio::time::timeout(std::time::Duration::from_secs(5), self.events.recv()).await;
        match reply {
            Ok(Some(Event::HelloAck { .. })) => Ok(()),
            Ok(Some(Event::Error { message, .. })) if message.starts_with("protocol mismatch") => {
                Err(Error::new(ErrorKind::InvalidData, message))
            }
            // An older server cannot decode `Hello` (it is appended at the end
            // of `Op`) and says so with an `Error`, whose position never moved.
            Ok(Some(Event::Error { message, .. }))
                if message.starts_with("cannot parse request") =>
            {
                Err(Error::new(
                    ErrorKind::InvalidData,
                    format!(
                        "modu-server is older than this modu-tui {} (protocol {}) — run the same Modu version on both ends",
                        env!("CARGO_PKG_VERSION"),
                        modu_protocol::PROTOCOL_VERSION
                    ),
                ))
            }
            Ok(Some(other)) => Err(Error::new(
                ErrorKind::InvalidData,
                format!("unexpected handshake reply from modu-server: {other:?}"),
            )),
            Ok(None) => Err(Error::new(
                ErrorKind::InvalidData,
                self.disconnect_reason()
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        "modu-server closed the connection during the handshake".into()
                    }),
            )),
            Err(_) => Err(Error::new(
                ErrorKind::TimedOut,
                "modu-server did not answer the handshake within 5s",
            )),
        }
    }

    /// In-process bus: the `modu` binary drives an Agent on the other end of
    /// these channels so the Grok-style TUI does not need `modu-server`.
    pub fn from_channels(
        ops: mpsc::UnboundedSender<Op>,
        events: mpsc::UnboundedReceiver<Event>,
    ) -> Self {
        Self {
            ops,
            events,
            // 进程内后端没有可重连的东西：它的"断"就是后端任务结束，重连无处可去
            target: None,
            alive: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            reason: std::sync::Arc::new(OnceLock::new()),
        }
    }

    /// 断了之后可以往哪儿重连（`None` = 重连不了，见字段说明）。
    pub fn reconnect_target(&self) -> Option<&Path> {
        self.target.as_deref()
    }

    /// Why the connection dropped (`None` while still connected).
    pub fn disconnect_reason(&self) -> Option<&str> {
        self.reason.get().map(String::as_str)
    }

    /// Send a request. Returns `false` if the connection is already dead.
    pub fn send(&self, op: Op) -> bool {
        self.ops.send(op).is_ok()
    }

    /// Wait for the next event.
    pub async fn recv(&mut self) -> Option<Event> {
        self.events.recv().await
    }

    /// Take one event without blocking.
    pub fn try_recv(&mut self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A socket that answers like a server of another version.
    async fn fake_server(reply: Event) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "modu-hs-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (mut r, mut w) = sock.split();
            let _ = read_frame_async(&mut r).await;
            let payload = postcard::to_allocvec(&reply).unwrap();
            let _ = write_frame_async(&mut w, FrameKind::Event, &payload).await;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        });
        path
    }

    #[tokio::test]
    async fn a_server_of_another_version_is_refused_with_a_clear_message() {
        let mismatch = fake_server(Event::Error {
            session: 0,
            message: "protocol mismatch: modu-tui speaks protocol 8, this modu 0.4.9 speaks 5"
                .into(),
            fatal: true,
        })
        .await;
        let err = ModuHandle::connect(&mismatch).await.err().expect("refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("protocol mismatch"), "{err}");

        let old = fake_server(Event::Error {
            session: 0,
            message: "cannot parse request: unknown variant".into(),
            fatal: false,
        })
        .await;
        let err = ModuHandle::connect(&old).await.err().expect("refused");
        assert!(
            err.to_string().contains("older than this modu-tui"),
            "{err}"
        );

        let ok = fake_server(Event::HelloAck {
            protocol: modu_protocol::PROTOCOL_VERSION,
            server: "modu x".into(),
        })
        .await;
        assert!(ModuHandle::connect(&ok).await.is_ok());
        for p in [mismatch, old, ok] {
            let _ = std::fs::remove_file(p);
        }
    }

    #[tokio::test]
    async fn connecting_to_a_missing_socket_fails_cleanly() {
        let path = std::env::temp_dir().join("modu-definitely-not-here.sock");
        let _ = std::fs::remove_file(&path);
        assert!(ModuHandle::connect(&path).await.is_err());
    }
}
