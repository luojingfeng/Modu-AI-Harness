use modu_app::transport::{Connection, Update};
use modu_protocol::{Event, Op};
use std::time::Duration;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = std::env::args().nth(1).ok_or("expected socket/pipe path")?;
    let workspace = std::env::current_dir()?.display().to_string();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let connection = Connection::connect(endpoint);
        let mut text = String::new();
        let mut session_id = None;
        loop {
            let update = tokio::time::timeout(Duration::from_secs(15), connection.updates.recv()).await??;
            match update {
                Update::Connected => connection.commands.send(Op::CreateSession { cwd: workspace.clone(), model: String::new() }).await?,
                Update::Event(Event::SessionCreated { session }) => {
                    session_id = Some(session);
                    connection.commands.send(Op::SendMessage { session, text: "仅回复 MODU_DESKTOP_OK，不执行工具。".into() }).await?;
                }
                Update::Event(Event::Delta { text: delta, .. }) => text.push_str(&delta),
                Update::Event(Event::TurnComplete { session, .. }) => {
                    if session_id != Some(session) || !text.contains("MODU_DESKTOP_OK") { return Err("unexpected live result".into()); }
                    connection.commands.send(Op::CloseSession { session }).await?;
                    // 允许写任务发出关闭操作，再释放连接。
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    println!("PASS: app transport → real harness → local fixture → streamed completion: {text}");
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
                Update::Event(Event::TurnFailed { message, .. } | Event::Error { message, .. }) | Update::Disconnected(message) => return Err(message.into()),
                _ => {}
            }
        }
    })
}
