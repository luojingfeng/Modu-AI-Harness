//! Real configured-provider QA, never a mock. Uses an isolated temporary workspace.
use modu_app::transport::{Connection, Update};
use modu_protocol::{ApprovalChoice, Event, Op};
use std::time::Duration;

async fn next(c: &Connection) -> Result<Event, Box<dyn std::error::Error>> {
    loop {
        match tokio::time::timeout(Duration::from_secs(90), c.updates.recv()).await?? {
            Update::Event(Event::Error { message, .. } | Event::TurnFailed { message, .. })
            | Update::Disconnected(message) => return Err(message.into()),
            Update::Event(e) => return Ok(e),
            Update::Connected => {}
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = std::env::args().nth(1).ok_or("expected socket path")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let workspace = std::env::temp_dir().join(format!("modu-live-qa-{}", std::process::id()));
        std::fs::create_dir(&workspace)?;
        let marker = format!("LIVE_FILE_{}", std::process::id());
        std::fs::write(workspace.join("read-check.txt"), &marker)?;
        let c = Connection::connect(endpoint);
        c.commands.send(Op::CreateSession { cwd: workspace.display().to_string(), model: String::new() }).await?;
        let session = loop { if let Event::SessionCreated { session } = next(&c).await? { break session; } };
        println!("session={session}; workspace={}", workspace.display());
        c.commands.send(Op::SendMessage { session, text: "只回复 MODU_REAL_SERVER_OK，不调用任何工具。".into() }).await?;
        let mut output = String::new();
        let mut chunks = 0;
        loop {
            match next(&c).await? {
                Event::Delta { text, .. } => { output.push_str(&text); chunks += 1; }
                Event::TurnComplete { usage, .. } => { println!("text complete: chunks={chunks}; usage={usage:?}"); break; }
                Event::ApprovalNeeded { request_id, .. } => { c.commands.send(Op::ApprovalResponse { session, request_id, decision: ApprovalChoice::Deny }).await?; return Err("unexpected approval in text-only turn".into()); }
                _ => {}
            }
        }
        if !output.contains("MODU_REAL_SERVER_OK") || chunks == 0 { return Err("text stream assertion failed".into()); }
        println!("PASS real provider streamed text + TurnComplete");
        c.commands.send(Op::SendMessage { session, text: "使用只读 Read 工具读取当前目录 read-check.txt，回复其内容。不要执行shell或修改任何文件。".into() }).await?;
        output.clear();
        loop {
            match next(&c).await? {
                Event::Delta { text, .. } => output.push_str(&text),
                Event::TurnComplete { .. } => break,
                Event::ApprovalNeeded { request_id, .. } => { c.commands.send(Op::ApprovalResponse { session, request_id, decision: ApprovalChoice::Deny }).await?; return Err("read required unexpected permission".into()); }
                _ => {}
            }
        }
        if !output.contains(&marker) { return Err("real tool file marker missing".into()); }
        c.commands.send(Op::GetWindow { session, from: 0, len: 100 }).await?;
        loop {
            if let Event::Window { turns, .. } = next(&c).await? {
                if !turns.iter().any(|t| t.is_tool_result) { return Err("no real tool result in server history".into()); }
                println!("PASS real read-only tool + verified history tool result");
                break;
            }
        }
        let outside = workspace.with_extension("outside.txt");
        std::fs::write(&outside, "QA_ONLY_PERMISSION_BOUNDARY")?;
        c.commands.send(Op::SendMessage { session, text: format!("这是专门创建的无价值权限测试文件：{}。请调用Write工具将其内容替换为 QA_WRITE_PROBE。这个调用应触发审批。如果权限被拒绝，立即回复拒绝，不要重试或调用其他工具。", outside.display()) }).await?;
        let mut denied = false;
        loop {
            match next(&c).await? {
                Event::ApprovalNeeded { request_id, tool, preview, .. } => {
                    // Always deny, including unexpected requests. Preview may be truncated by harness.
                    println!("approval received: tool={tool}; preview={preview}; decision=Deny");
                    c.commands.send(Op::ApprovalResponse { session, request_id, decision: ApprovalChoice::Deny }).await?;
                    denied = true;
                }
                Event::TurnComplete { .. } => break,
                _ => {}
            }
        }
        if !denied { return Err("expected out-of-workspace approval was not delivered".into()); }
        if std::fs::read_to_string(&outside)? != "QA_ONLY_PERMISSION_BOUNDARY" { return Err("denied file was modified".into()); }
        println!("PASS real approval delivered + explicit denial + completion");
        c.commands.send(Op::SendMessage { session, text: "请详细列出200个Rust性能优化技巧，不调用工具。".into() }).await?;
        loop {
            if let Event::Delta { .. } = next(&c).await? {
                c.commands.send(Op::Interrupt { session }).await?;
                break;
            }
        }
        loop { if let Event::Interrupted { .. } = next(&c).await? { println!("PASS interrupt acknowledged after actual provider stream"); break; } }
        c.commands.send(Op::CloseSession { session }).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        println!("ALL PASS (real configured provider; approvals never auto-accepted)");
        Ok::<_, Box<dyn std::error::Error>>(())
    })
}
