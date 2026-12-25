//! Real-provider history/effort acceptance probe. Prints only its own marker.
use modu_app::transport::{Connection, Update};
use modu_protocol::{Event, Op, SessionId};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn event(c: &Connection) -> Result<Event> {
    loop {
        match tokio::time::timeout(Duration::from_secs(120), c.updates.recv()).await?? {
            Update::Event(Event::Error { message, .. } | Event::TurnFailed { message, .. })
            | Update::Disconnected(message) => return Err(message.into()),
            Update::Event(e) => return Ok(e),
            Update::Connected => {}
        }
    }
}

async fn create(c: &Connection, cwd: &str) -> Result<SessionId> {
    c.commands
        .send(Op::CreateSession {
            cwd: cwd.into(),
            model: String::new(),
        })
        .await?;
    loop {
        if let Event::SessionCreated { session } = event(c).await? {
            return Ok(session);
        }
    }
}

async fn effort(c: &Connection, session: SessionId, level: &str) -> Result<()> {
    c.commands
        .send(Op::SetEffort {
            session,
            level: level.into(),
        })
        .await?;
    loop {
        if let Event::EffortSet {
            session: s,
            requested,
            ladder,
        } = event(c).await?
            && s == session
            && requested == level
        {
            if ladder.is_empty() {
                return Err("empty effort ladder".into());
            }
            println!(
                "PASS effort requested={requested} server_ladder={ladder:?} (receipt only; no inferred internal reasoning)"
            );
            return Ok(());
        }
    }
}

async fn send(c: &Connection, session: SessionId, text: String, expected: &str) -> Result<()> {
    c.commands.send(Op::SendMessage { session, text }).await?;
    let mut response = String::new();
    loop {
        match event(c).await? {
            Event::Delta {
                session: s, text, ..
            } if s == session => response.push_str(&text),
            Event::TurnComplete { session: s, .. } if s == session => {
                if !response.contains(expected) {
                    return Err("provider response did not recall probe marker".into());
                }
                println!("PASS real provider streamed completion contains own marker={expected}");
                return Ok(());
            }
            Event::ApprovalNeeded { .. } => {
                return Err("unexpected tool approval; probe refuses tool execution".into());
            }
            _ => {}
        }
    }
}

async fn page(
    c: &Connection,
    session: SessionId,
    from: usize,
    len: usize,
) -> Result<(usize, usize, usize, Vec<modu_protocol::TurnView>)> {
    c.commands
        .send(Op::GetHistoryPage { session, from, len })
        .await?;
    loop {
        if let Event::HistoryPage {
            session: s,
            from,
            next,
            total,
            turns,
        } = event(c).await?
            && s == session
        {
            return Ok((from, next, total, turns));
        }
    }
}

async fn restore(c: &Connection, cwd: &str, id: &str, marker: &str) -> Result<(SessionId, String)> {
    let session = create(c, cwd).await?;
    c.commands
        .send(Op::ResumeSession {
            session,
            id: id.into(),
        })
        .await?;
    loop {
        if let Event::SessionResumed {
            session: s,
            id: restored,
            ..
        } = event(c).await?
            && s == session
        {
            if restored != id {
                return Err("resumed wrong history".into());
            }
            break;
        }
    }
    let (from, next, total, turns) = page(c, session, usize::MAX, 64).await?;
    if next != total || !turns.iter().any(|t| t.text.contains(marker)) {
        return Err("resumed tail lacks own marker or invalid cursor".into());
    }
    println!("PASS resumed own history id={id} tail={from}..{next}/{total} marker_present=true");
    effort(c, session, "high").await?;
    send(
        c,
        session,
        "刚才要求记住的唯一验收标记是什么？只回复那个标记，不调用任何工具。".into(),
        marker,
    )
    .await?;
    let (_, _, continued_total, _) = page(c, session, usize::MAX, 64).await?;
    if continued_total < total + 2 {
        return Err("continued history did not retain prior turns".into());
    }
    c.commands.send(Op::ListSessions { session }).await?;
    let continued_id = loop {
        if let Event::SessionsListed {
            session: s,
            sessions,
        } = event(c).await?
            && s == session
        {
            break sessions
                .into_iter()
                .filter(|entry| entry.id != id && entry.title.contains(marker))
                .max_by_key(|entry| entry.updated_at_ms)
                .ok_or("continuation log not listed")?
                .id;
        }
    };
    println!(
        "PASS continuation log id={continued_id} raw_total={continued_total}; source id={id} preserved"
    );
    Ok((session, continued_id))
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    let socket = args
        .get(1)
        .ok_or("history_probe SOCKET WORKSPACE [HISTORY_ID MARKER]")?
        .clone();
    let cwd = args.get(2).ok_or("missing workspace")?.clone();
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async move {
        let c = Connection::connect(socket);
        if let (Some(id), Some(marker)) = (args.get(3), args.get(4)) {
            let (s, _) = restore(&c, &cwd, id, marker).await?;
            c.commands.send(Op::CloseSession { session: s }).await?;
            println!("PASS restart_restore id={id} marker={marker}");
        } else {
            let marker = format!("MODU_HISTORY_{}", SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis());
            let s = create(&c, &cwd).await?;
            effort(&c, s, "off").await?;
            send(&c, s, format!("{marker}。请记住这个唯一验收标记，只回复此标记，不调用任何工具、不读写任何文件。"), &marker).await?;
            c.commands.send(Op::ListSessions { session: s }).await?;
            let id = loop {
                if let Event::SessionsListed { session, sessions } = event(&c).await? && session == s {
                    // Other titles and bodies are deliberately never logged.
                    break sessions.into_iter().find(|v| v.title.contains(&marker)).ok_or("own marker missing in ListSessions")?.id;
                }
            };
            println!("PASS own session listed id={id} marker={marker}");
            let mut cursor = 0;
            let mut found = false;
            let mut pages = 0;
            loop {
                let (from, next, total, turns) = page(&c, s, cursor, 1).await?;
                if from != cursor || next < from || next > total || (next == from && next < total) {
                    return Err("history cursor did not advance correctly".into());
                }
                found |= turns.iter().any(|t| t.text.contains(&marker));
                pages += 1;
                cursor = next;
                if next == total { break; }
                if pages > 64 { return Err("unexpected probe history size".into()); }
            }
            if !found || pages < 2 { return Err("paged history incomplete".into()); }
            println!("PASS bounded history pages={pages} raw_total={cursor} marker_present=true");
            // Release the original live session. Resume creates a fresh
            // continuation log; the original history is preserved unchanged.
            c.commands.send(Op::CloseSession { session: s }).await?;
            let (restored, continued_id) = restore(&c, &cwd, &id, &marker).await?;
            c.commands.send(Op::CloseSession { session: restored }).await?;
            println!("RESTART_ARGS {continued_id} {marker}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(())
    })
}
