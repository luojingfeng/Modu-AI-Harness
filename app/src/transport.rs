use modu_protocol::{Event, FrameKind, Op, read_frame_async, write_frame_async};
use tokio::io::{AsyncRead, AsyncWrite};

pub enum Update {
    Connected,
    Event(Event),
    Disconnected(String),
}

pub struct Connection {
    pub commands: tokio::sync::mpsc::Sender<Op>,
    pub updates: async_channel::Receiver<Update>,
}

impl Connection {
    pub fn connect(endpoint: String) -> Self {
        Self::connect_managed(endpoint, false)
    }

    pub fn connect_managed(endpoint: String, auto_start: bool) -> Self {
        let (commands, rx) = tokio::sync::mpsc::channel(32);
        let (tx, updates) = async_channel::bounded(128);
        std::thread::spawn(move || {
            if auto_start && let Err(e) = crate::runtime::ensure_server(&endpoint) {
                let _ = tx.send_blocking(Update::Disconnected(e));
                return;
            }
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send_blocking(Update::Disconnected(e.to_string()));
                    return;
                }
            };
            runtime.block_on(async move {
                let result = open(&endpoint, rx, &tx).await;
                let message = result
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "连接已关闭".into());
                let _ = tx.send(Update::Disconnected(message)).await;
            });
        });
        Self { commands, updates }
    }
}

#[cfg(unix)]
async fn open(
    endpoint: &str,
    rx: tokio::sync::mpsc::Receiver<Op>,
    tx: &async_channel::Sender<Update>,
) -> std::io::Result<()> {
    let stream = tokio::net::UnixStream::connect(endpoint).await?;
    let _ = tx.send(Update::Connected).await;
    pump(stream, rx, tx).await
}

#[cfg(windows)]
async fn open(
    endpoint: &str,
    rx: tokio::sync::mpsc::Receiver<Op>,
    tx: &async_channel::Sender<Update>,
) -> std::io::Result<()> {
    let stream = tokio::net::windows::named_pipe::ClientOptions::new().open(endpoint)?;
    let _ = tx.send(Update::Connected).await;
    pump(stream, rx, tx).await
}

// 收发任务分开，取消等待发送命令时不会丢弃读到一半的帧。
async fn pump<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    mut rx: tokio::sync::mpsc::Receiver<Op>,
    tx: &async_channel::Sender<Update>,
) -> std::io::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let read = async {
        loop {
            let (kind, bytes) = read_frame_async(&mut reader)
                .await
                .map_err(std::io::Error::other)?;
            if kind != FrameKind::Event {
                return Err(std::io::Error::other("服务端返回了错误的帧类型"));
            }
            let event = postcard::from_bytes::<Event>(&bytes).map_err(std::io::Error::other)?;
            if tx.send(Update::Event(event)).await.is_err() {
                return Ok(());
            }
        }
    };
    let write = async {
        // 先报协议版本：服务端版本不一致时回一条致命错误并断开，界面上显示的是
        // "版本不一致"，而不是解码出一条意思不对的消息。
        let hello = Op::Hello {
            protocol: modu_protocol::PROTOCOL_VERSION,
            client: format!("modu-app {}", env!("CARGO_PKG_VERSION")),
        };
        let bytes = postcard::to_allocvec(&hello).map_err(std::io::Error::other)?;
        write_frame_async(&mut writer, FrameKind::Op, &bytes)
            .await
            .map_err(std::io::Error::other)?;
        while let Some(op) = rx.recv().await {
            let bytes = postcard::to_allocvec(&op).map_err(std::io::Error::other)?;
            write_frame_async(&mut writer, FrameKind::Op, &bytes)
                .await
                .map_err(std::io::Error::other)?;
        }
        Ok(())
    };
    tokio::select! { result = read => result, result = write => result }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn real_frames_deliver_text_and_detect_disconnect() {
        let (client, server) = tokio::io::duplex(4096);
        let (ops, rx) = tokio::sync::mpsc::channel(4);
        let (tx, events) = async_channel::bounded(4);
        ops.send(Op::SendMessage {
            session: 7,
            text: "中文任务".into(),
        })
        .await
        .unwrap();
        let server_task = async {
            let (mut r, mut w) = tokio::io::split(server);
            let (_, hello) = read_frame_async(&mut r).await.unwrap();
            assert!(matches!(
                postcard::from_bytes::<Op>(&hello).unwrap(),
                Op::Hello { protocol, .. } if protocol == modu_protocol::PROTOCOL_VERSION
            ));
            let (kind, bytes) = read_frame_async(&mut r).await.unwrap();
            assert_eq!(kind, FrameKind::Op);
            assert!(matches!(
                postcard::from_bytes::<Op>(&bytes).unwrap(),
                Op::SendMessage { session: 7, .. }
            ));
            let reply = Event::Delta {
                session: 7,
                text: "已收到".into(),
            };
            write_frame_async(
                &mut w,
                FrameKind::Event,
                &postcard::to_allocvec(&reply).unwrap(),
            )
            .await
            .unwrap();
        };
        let (result, ()) = tokio::join!(pump(client, rx, &tx), server_task);
        assert!(result.is_err());
        assert!(
            matches!(events.recv().await.unwrap(), Update::Event(Event::Delta { session: 7, text }) if text == "已收到")
        );
    }
}
