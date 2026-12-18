//! Token budget for the goal loop.
//!
//! # Why this deserves its own file
//!
//! `StopKind::BudgetLimited` is fully modelled in `goal_loop.rs`, and
//! `run_goal_inner` has the matching branch — but `Goal::new` sets the
//! budget to `None`, and **nothing ever sets it**. So that branch is never
//! taken: the code looks present, the behaviour is not.
//!
//! "Declared but not wired" is a failure class this project keeps hitting,
//! so this file walks the full chain: config → `run_goal` → stop reason.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use modu_cli::{Agent, Config, SessionHeader, SessionLog, StopKind};
use modu_provider::client::ClientError;
use modu_provider::{ChatRequest, EventStream, Protocol, Provider, StreamEvent, Usage};

struct Scripted {
    replies: Mutex<VecDeque<Vec<StreamEvent>>>,
    calls: AtomicUsize,
    tool_counts: Mutex<Vec<usize>>,
}

impl Scripted {
    fn new(replies: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            calls: AtomicUsize::new(0),
            tool_counts: Mutex::new(Vec::new()),
        }
    }

    fn tool_counts(&self) -> Vec<usize> {
        self.tool_counts.lock().expect("lock").clone()
    }
}

impl Provider for Scripted {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        _protocol: Protocol,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<EventStream, ClientError>> + Send + 'a>,
    > {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.tool_counts.lock().expect("lock").push(req.tools.len());
        let reply = self.replies.lock().expect("lock").pop_front();
        Box::pin(async move {
            match reply {
                Some(r) => {
                    let s: EventStream = Box::pin(futures::stream::iter(r.into_iter().map(Ok)));
                    Ok(s)
                }
                None => Err(ClientError::Parse(format!(
                    "script exhausted at call {}",
                    n + 1
                ))),
            }
        })
    }
}

/// One reply with a given token usage.
fn reply_with(text: &str, prompt_tokens: u64, output_tokens: u64) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::Usage(Usage {
            input_tokens: prompt_tokens,
            output_tokens,
            ..Usage::default()
        }),
        StreamEvent::Done {
            stop_reason: Some("end_turn".to_string()),
        },
    ]
}

fn config_with(budget: Option<u64>) -> Config {
    Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("test-key".into()),
        "MODU_BASE_URL" => Some("https://example.invalid".into()),
        "MODU_MODEL" => Some("test-model".into()),
        "MODU_RETRY_MAX" => Some("0".into()),
        "MODU_GOAL_TOKEN_BUDGET" => budget.map(|b| b.to_string()),
        _ => None,
    })
    .expect("test config should construct")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "modu-goal-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn agent_in(cwd: &Path, cfg: Config, provider: Arc<Scripted>) -> Agent {
    let mut agent = Agent::with_provider(cfg, cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(
        SessionLog::open(cwd, SessionHeader::new("goal-test", "/tmp", "m", "openai")).unwrap(),
    );
    agent
}

/// Exceeding the budget must stop with `BudgetLimited` — not keep running.
#[tokio::test]
async fn exceeding_the_token_budget_stops_the_goal() {
    let dir = tmp_dir("limited");
    // Each reply costs 1000 tokens, budget is 500 — should stop after the first turn
    let provider = Arc::new(Scripted::new(
        (0..6).map(|_| reply_with("continue", 900, 100)).collect(),
    ));
    let mut agent = agent_in(&dir, config_with(Some(500)), provider.clone());

    let mut sink = String::new();
    let out = agent
        .run_goal(
            "do something that will spend many tokens",
            &mut |t: &str| sink.push_str(t),
        )
        .await
        .expect("goal loop should return normally");

    assert_eq!(
        out.stop,
        StopKind::BudgetLimited,
        "did not stop on budget: {:?} (ran {} iterations)",
        out.stop,
        out.iterations
    );
    assert!(
        sink.contains("budget"),
        "must tell the user why it stopped: {sink}"
    );
    // The point: it **stopped early**, rather than running to the cap and then reporting budget
    assert!(
        provider.calls.load(Ordering::SeqCst) < 6,
        "still sending requests after the budget was exhausted: sent {} times",
        provider.calls.load(Ordering::SeqCst)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// With no budget, behaviour is **identical to before** — run until review says done.
///
/// This guards "adding this feature does not change the default": a default
/// budget would cut off goals that currently finish, and the user never
/// asked for that.
#[tokio::test]
async fn without_a_budget_nothing_changes() {
    let dir = tmp_dir("unlimited");
    let provider = Arc::new(Scripted::new(vec![
        reply_with("I finished", 900, 100),
        reply_with("GOAL_STATUS: COMPLETE", 100, 10),
    ]));
    let mut agent = agent_in(&dir, config_with(None), provider);

    let mut sink = String::new();
    let out = agent
        .run_goal("a small job", &mut |t: &str| sink.push_str(t))
        .await
        .expect("goal loop should return normally");

    assert_eq!(
        out.stop,
        StopKind::Complete,
        "with no budget it should finish as before"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The executor must not be able to mark the goal complete. Only the
/// independent review turn is allowed to do that.
#[tokio::test]
async fn an_executor_declaring_complete_does_not_finish_the_goal() {
    let dir = tmp_dir("self-grade");
    let provider = Arc::new(Scripted::new(vec![
        reply_with("GOAL_STATUS: complete", 100, 10),
        reply_with("GOAL_STATUS: failed - the work is not done", 100, 10),
    ]));
    let mut agent = agent_in(&dir, config_with(None), provider);

    let mut sink = String::new();
    let out = agent
        .run_goal("a real task", &mut |t: &str| sink.push_str(t))
        .await
        .expect("goal loop should return");

    assert_eq!(
        out.stop,
        StopKind::Failed,
        "executor GOAL_STATUS: complete must not win: {sink}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_review_turn_is_the_only_one_that_can_complete() {
    let dir = tmp_dir("review-completes");
    let provider = Arc::new(Scripted::new(vec![
        reply_with("I did the work. No verdict here.", 100, 10),
        reply_with("GOAL_STATUS: complete", 100, 10),
    ]));
    let mut agent = agent_in(&dir, config_with(None), provider);

    let mut sink = String::new();
    let out = agent
        .run_goal("a real task", &mut |t: &str| sink.push_str(t))
        .await
        .expect("goal loop should return");

    assert_eq!(out.stop, StopKind::Complete, "{sink}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_review_request_carries_only_read_only_tools() {
    let dir = tmp_dir("review-no-tools");
    let provider = Arc::new(Scripted::new(vec![
        reply_with("working", 100, 10),
        reply_with("GOAL_STATUS: complete", 100, 10),
    ]));
    let mut agent = agent_in(&dir, config_with(None), provider.clone());

    let mut sink = String::new();
    let _ = agent
        .run_goal("a real task", &mut |t: &str| sink.push_str(t))
        .await
        .expect("goal loop should return");

    let counts = provider.tool_counts();
    assert!(counts.len() >= 2, "execute + review: {counts:?}");
    assert!(
        counts[0] > 0,
        "execute turn must still have tools: {counts:?}"
    );
    // The reviewer is a separate agent that may look (Read/ReadMany/Search/
    // Glob) but never change anything: fewer tools than the executor, and
    // exactly the read-only set.
    assert_eq!(
        counts[1], 4,
        "review gets only the read-only tools: {counts:?}"
    );
    assert!(counts[1] < counts[0], "{counts:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
