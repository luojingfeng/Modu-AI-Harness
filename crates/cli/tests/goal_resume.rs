//! 接着跑一个没跑完的 goal：`/goal resume` 走的那条路。
//!
//! # 为什么必须是端到端的
//!
//! "接着跑"的价值全在**跨进程**：goal 循环跑在进程里，进程一没（被打断、被杀、
//! 断电）就只剩会话里的那个检查点。要证明"重新发起会从上次停下的地方继续"，
//! 需要的是一整条真路：检查点写到盘上 → 重新打开 → 读回来接上轮次。
//! 单测拼不出这条链，所以这里不 mock 驱动，只把**模型**换掉。
//!
//! 反向对照：把 [`modu_cli::Agent::resume_goal`] 里读检查点那一步去掉（或让
//! `run_goal_inner` 忽略检查点），`the_resumed_loop_continues_from_the_saved_round`
//! 立刻变红——它断言的是"轮次从 2 开始"，而不是"跑了就算"。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use modu_cli::persist::GoalCheckpoint;
use modu_cli::{Agent, Config, SessionHeader, SessionLog, StopKind};
use modu_provider::Scripted;
use modu_provider::{StreamEvent, Usage};

fn config() -> Config {
    Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("test-key".into()),
        "MODU_BASE_URL" => Some("https://example.invalid".into()),
        "MODU_MODEL" => Some("test-model".into()),
        "MODU_RETRY_MAX" => Some("0".into()),
        _ => None,
    })
    .expect("test config should construct")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "modu-goal-resume-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// 一段纯文本回复（执行轮用它表示"这一轮做了点什么"）。
fn text_reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::Usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Usage::default()
        }),
        StreamEvent::Done {
            stop_reason: Some("end_turn".to_string()),
        },
    ]
}

/// 评审轮的判定行。标记是 `GOAL_STATUS:`（`VERDICT_MARKER`），写错一个词循环就收不了尾。
fn verdict_reply(complete: bool) -> Vec<StreamEvent> {
    text_reply(if complete {
        "GOAL_STATUS: COMPLETE\n目标已达成。"
    } else {
        "GOAL_STATUS: INCOMPLETE\n还差一点。"
    })
}

fn agent_in(cwd: &Path, provider: Arc<Scripted>) -> Agent {
    let mut agent = Agent::with_provider(config(), cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(
        SessionLog::open(
            cwd,
            SessionHeader::new("resume-test", "/tmp", "m", "openai"),
        )
        .unwrap(),
    );
    agent
}

/// 没有检查点时，`resume_goal` 是**正常**的"没得可续"：回 `None`，一个请求都不发。
#[tokio::test]
async fn nothing_to_resume_is_not_an_error() {
    let dir = tmp_dir("empty");
    let provider = Arc::new(Scripted::new(vec![text_reply("不该被叫到")]));
    let mut agent = agent_in(&dir, provider.clone());

    let mut sink = String::new();
    let out = agent
        .resume_goal(&mut |t: &str| sink.push_str(t))
        .await
        .expect("没得可续不是错误");

    assert!(out.is_none(), "没检查点却报出一次 goal 结果：{out:?}");
    assert!(sink.is_empty(), "没得可续就不该往正文里写东西：{sink}");
    assert_eq!(provider.calls(), 0, "没得可续就不该问模型");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 跑完的 goal 会清掉检查点：再按一次 `/goal resume` 应当得到"没得可续"。
#[tokio::test]
async fn a_finished_goal_leaves_nothing_to_resume() {
    let dir = tmp_dir("finished");
    // 一轮执行 + 一轮评审（判定完成）
    let provider = Arc::new(Scripted::new(vec![
        text_reply("执行：改完了。"),
        verdict_reply(true),
    ]));
    let mut agent = agent_in(&dir, provider.clone());
    agent
        .run_goal("把缓存命中率做到 99%", &mut |_t: &str| {})
        .await
        .expect("goal 应当正常跑完");
    assert!(agent.pending_goal().is_none(), "跑完了就不该再有可续的目标");

    let mut sink = String::new();
    let out = agent
        .resume_goal(&mut |t: &str| sink.push_str(t))
        .await
        .unwrap();
    assert!(out.is_none(), "跑完的 goal 不该被再续一次：{out:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 正题：检查点上有 1 轮，`resume_goal` 从**第 2 轮**接着跑，并在正文里说清楚
/// 它是接着跑的（用户看到的不是"又从第 1 轮开始"）。
#[tokio::test]
async fn the_resumed_loop_continues_from_the_saved_round() {
    let dir = tmp_dir("continues");
    let provider = Arc::new(Scripted::new(vec![
        text_reply("执行：接着改。"),
        verdict_reply(true),
    ]));
    let mut agent = agent_in(&dir, provider.clone());

    // 先造一个"上次跑到第 1 轮就被打断"的检查点，模拟进程没了。
    // 检查点归会话文件管：写到 agent 正在用的那个 log 上。
    let log = SessionLog::open(&dir, SessionHeader::new("carried", "/tmp", "m", "openai")).unwrap();
    log.save_goal(&GoalCheckpoint::new("把缓存命中率做到 99%", 1))
        .unwrap();
    agent.enable_log(log);
    assert_eq!(
        agent.pending_goal().as_deref(),
        Some("把缓存命中率做到 99%"),
        "前端要能问出'续的是什么'"
    );

    let mut sink = String::new();
    let out = agent
        .resume_goal(&mut |t: &str| sink.push_str(t))
        .await
        .expect("续跑应当正常返回")
        .expect("有检查点就该跑起来");

    assert!(
        out.iterations >= 1,
        "轮次要接上已经是 1 的那一轮：{}",
        out.iterations
    );
    assert!(
        sink.contains("[Resuming goal: 1 round(s) already done"),
        "要说清楚是接着跑的、接着的是第几轮：{sink}"
    );
    assert!(
        sink.contains("[Goal round 2]"),
        "接着跑的第一轮是第 2 轮，不该从第 1 轮重来：{sink}"
    );
    assert!(
        !sink.contains("[Goal round 1]"),
        "不该有第 1 轮（那一轮上次跑过了）：{sink}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 被预算掐停的 goal 不该被误当成"跑完了"：检查点还在，`/goal resume` 还续得动。
///
/// 这一条钉的是一句**对得上号的承诺**：循环停下时会说"加预算再继续"，
/// 那就得真的能继续——早先这里把检查点收掉了，于是用户加完预算打 `/goal resume`
/// 只会得到"没有可续的"，与刚说过的话自相矛盾。
#[tokio::test]
async fn a_stopped_goal_still_resumes() {
    let dir = tmp_dir("stopped");
    // 每次执行花掉 15 token（text_reply 里写死的），预算 40：
    // 第 1、2 轮跑完（各自存了检查点），第 3 轮的执行一结束就超预算停下。
    let provider = Arc::new(Scripted::new(vec![
        text_reply("执行 1"),
        verdict_reply(false),
        text_reply("执行 2"),
        verdict_reply(false),
        text_reply("执行 3"),
        verdict_reply(false),
    ]));
    let cfg = Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("test-key".into()),
        "MODU_BASE_URL" => Some("https://example.invalid".into()),
        "MODU_MODEL" => Some("test-model".into()),
        "MODU_RETRY_MAX" => Some("0".into()),
        "MODU_GOAL_TOKEN_BUDGET" => Some("40".into()),
        _ => None,
    })
    .unwrap();
    let mut agent = Agent::with_provider(cfg, dir.clone(), provider.clone()).unwrap();
    agent.enable_log(
        SessionLog::open(&dir, SessionHeader::new("stopped", "/tmp", "m", "openai")).unwrap(),
    );
    let out = agent
        .run_goal("把缓存命中率做到 99%", &mut |_t: &str| {})
        .await
        .unwrap();
    assert_eq!(
        out.stop,
        StopKind::BudgetLimited,
        "预算到了就该停：{:?}",
        out.stop
    );
    assert!(out.iterations >= 1, "至少跑完过一整轮：{}", out.iterations);
    assert_eq!(
        agent.pending_goal().as_deref(),
        Some("把缓存命中率做到 99%"),
        "被预算掐停不是'做完了'：检查点得留着，否则用户加完预算也续不上"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
