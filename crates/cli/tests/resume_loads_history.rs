//! `ResumeSession` 之后，历史到底在不在内存里。
//!
//! 起因：`mem-live` 探针量真实服务端时发现，第二个会话起 resume 之后 RSS 几乎不涨——
//! 要么是历史根本没被装进内存，要么是它被共享了。这一条把问题钉在 core 上问：
//! 写一份 670K token 的日志、resume 回来，会话里应该真的多出那么多轮。

use std::sync::Arc;

use modu_cli::persist::{SessionHeader, SessionLog};
use modu_cli::{Agent, Config};
use modu_core::{Block, Role, Session, Turn, estimate_tokens};
use modu_provider::Scripted;

const CHUNK: &str = "\
用户要求排查构建失败。我先看了 crates/core/src/history.rs 里的 compact 实现，\
发现 cutoff 计算在 recent 为空时会越界。修复方式是改用 saturating_sub。\
The error message was: thread 'main' panicked at src/history.rs:131 assertion failed. \
我已运行 cargo test 验证，54 个测试全部通过。";

fn fill(session: &mut Session, target_tokens: u64) -> u64 {
    let per_turn = u64::from(estimate_tokens(CHUNK));
    let turns = target_tokens / per_turn;
    for i in 0..turns {
        let turn = match i % 3 {
            0 => Turn::user(CHUNK),
            1 => Turn::new(
                Role::Assistant,
                [
                    Block::Text(CHUNK.into()),
                    Block::ToolCall {
                        id: format!("call_{i}").into(),
                        name: "Edit".into(),
                        args: "{}".into(),
                    },
                ],
                per_turn as u32,
            ),
            _ => Turn::new(
                Role::Tool,
                // 结果引用的是**上一拍**那个调用的 id
                [Block::ToolResult {
                    call_id: format!("call_{}", i - 1).into(),
                    content: CHUNK.into(),
                    is_error: false,
                }],
                per_turn as u32,
            ),
        };
        session.push(turn);
    }
    session.used_tokens()
}

#[test]
fn resuming_a_big_session_actually_loads_its_turns() {
    let dir = std::env::temp_dir().join(format!("modu-resume-loads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 写一份 670K token 的日志（与两个探针同一种填充）
    let id = "big-session";
    let log =
        SessionLog::open(&dir, SessionHeader::new(id, "/tmp", "mock-model", "openai")).unwrap();
    let mut original = Session::new(1_000_000);
    let written_tokens = fill(&mut original, 670_000);
    let written_turns = original.turns().count();
    for turn in original.turns() {
        log.append(turn).unwrap();
    }
    drop(log);
    let on_disk = std::fs::metadata(dir.join(format!("{id}.jsonl")))
        .unwrap()
        .len();
    println!("写入 {written_turns} 轮 / {written_tokens} tokens / {on_disk} 字节");

    // resume 回来
    let cfg = Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("k".into()),
        "MODU_BASE_URL" => Some("https://example.invalid".into()),
        "MODU_MODEL" => Some("mock-model".into()),
        "MODU_CONTEXT_WINDOW" => Some("1000000".into()),
        _ => None,
    })
    .unwrap();
    // 先量中间那一步：load_all 到底读回来多少轮
    let reread = SessionLog::open_existing(&dir, id)
        .unwrap()
        .load_all()
        .unwrap();
    println!(
        "load_all 读回 {} 轮（skipped {}，dangling {}）",
        reread.turns.len(),
        reread.skipped,
        reread.dangling
    );
    let mut agent =
        Agent::with_provider(cfg, dir.clone(), Arc::new(Scripted::new(vec![]))).unwrap();
    let header = agent.resume_session(&dir, id).expect("resume");
    assert_eq!(header.id, id);

    let loaded_turns = agent.session().turns().count();
    let loaded_tokens = agent.session().used_tokens();
    println!(
        "resume 回来 {loaded_turns} 轮 / {loaded_tokens} tokens（窗口 {}）",
        agent.session().window()
    );
    for t in agent.session().turns() {
        println!(
            "  剩下的那一轮: role={:?} blocks={:?}",
            t.role(),
            t.blocks()
                .iter()
                .map(|b| match b {
                    Block::Text(s) => format!("Text({} 字节)", s.len()),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
        );
    }
    println!("config.context_window = {}", agent.config().context_window);
    assert!(
        loaded_turns > written_turns / 2,
        "resume 只装回 {loaded_turns} 轮，写进去的是 {written_turns} 轮——历史被丢掉了"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
