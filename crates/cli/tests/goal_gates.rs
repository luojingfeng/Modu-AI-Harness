//! Goal-loop stop gates and non-complete stops, end to end with a scripted model.
//!
//! Every way a goal stops short of "complete" — blocked, failed, round cap,
//! wall-clock timeout, budget, a reviewer that never gives a verdict — must
//! keep the checkpoint, so `/goal resume` picks the goal back up once the
//! cause is fixed. And every gate in `GoalLimits` must actually fire: a gate
//! that is configured but unreachable is worse than none.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use modu_cli::{Agent, Config, SessionHeader, SessionLog, StopKind};
use modu_provider::{
    ChatRequest, ClientError, EventStream, Protocol, Provider, Scripted, StreamEvent, Usage,
};

fn config_with(extra: &[(&str, &str)]) -> Config {
    let extra: Vec<(String, String)> = extra
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    Config::from_lookup(move |k| {
        if let Some((_, v)) = extra.iter().find(|(key, _)| key == k) {
            return Some(v.clone());
        }
        match k {
            "MODU_API_KEY" => Some("test-key".into()),
            "MODU_BASE_URL" => Some("https://example.invalid".into()),
            "MODU_MODEL" => Some("test-model".into()),
            "MODU_RETRY_MAX" => Some("0".into()),
            _ => None,
        }
    })
    .expect("test config should construct")
}

fn tmp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "modu-goal-gates-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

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

fn agent_in(cwd: &Path, config: Config, provider: Arc<dyn Provider>) -> Agent {
    let mut agent = Agent::with_provider(config, cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(
        SessionLog::open(cwd, SessionHeader::new("gates-test", "/tmp", "m", "openai")).unwrap(),
    );
    agent
}

/// Delegates to a script, except call number `hang_on` (0-based) never answers.
struct HangOn {
    inner: Scripted,
    hang_on: usize,
    calls: std::sync::atomic::AtomicUsize,
}

impl Provider for HangOn {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == self.hang_on {
            return Box::pin(futures::future::pending());
        }
        self.inner.stream(req, protocol)
    }
}

#[tokio::test]
async fn a_blocked_goal_keeps_its_checkpoint_and_resumes_after_the_fix() {
    let dir = tmp_dir("blocked");
    let provider = Arc::new(Scripted::new(vec![
        text_reply("tried to fetch the drawings"),
        text_reply("GOAL_STATUS: blocked - the drawing archive needs a password"),
        // after the user fixes it: resume runs round 2 and completes
        text_reply("fetched and finished"),
        text_reply("GOAL_STATUS: complete"),
    ]));
    let mut agent = agent_in(&dir, config_with(&[]), provider.clone());

    let mut shown = String::new();
    let out = agent
        .run_goal("price the steel frame", &mut |t: &str| shown.push_str(t))
        .await
        .unwrap();
    assert_eq!(out.stop, StopKind::Blocked);
    assert!(
        shown.contains("the drawing archive needs a password"),
        "the stop line must carry the reviewer's reason: {shown}"
    );
    assert!(shown.contains("/goal resume"), "{shown}");
    assert_eq!(
        agent.pending_goal().as_deref(),
        Some("price the steel frame"),
        "blocked is not done: the checkpoint must survive for /goal resume"
    );

    let mut shown = String::new();
    let resumed = agent
        .resume_goal(&mut |t: &str| shown.push_str(t))
        .await
        .unwrap()
        .expect("a blocked goal must be resumable");
    assert_eq!(resumed.stop, StopKind::Complete);
    assert!(
        shown.contains("[Goal round 2]"),
        "resume continues after round 1: {shown}"
    );
    assert_eq!(resumed.final_text, "fetched and finished");
    assert!(
        agent.pending_goal().is_none(),
        "complete clears the checkpoint"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_goal_also_keeps_its_checkpoint() {
    let dir = tmp_dir("failed");
    let provider = Arc::new(Scripted::new(vec![
        text_reply("looked"),
        text_reply("GOAL_STATUS: failed - the source file is corrupt"),
    ]));
    let mut agent = agent_in(&dir, config_with(&[]), provider);
    let out = agent.run_goal("convert it", &mut |_| {}).await.unwrap();
    assert_eq!(out.stop, StopKind::Failed);
    assert_eq!(agent.pending_goal().as_deref(), Some("convert it"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_round_cap_fires_and_resume_gets_a_fresh_allotment() {
    let dir = tmp_dir("cap");
    // In call order: round 1 executes and is reviewed; round 2 changes nothing
    // (same answer, no tool), so its review is skipped. Same again after resume.
    let script = vec![
        text_reply("worked"),
        text_reply("GOAL_STATUS: incomplete - more to do"),
        text_reply("worked"),
        text_reply("worked"),
        text_reply("GOAL_STATUS: incomplete - more to do"),
        text_reply("worked"),
    ];
    let provider = Arc::new(Scripted::new(script));
    let mut agent = agent_in(
        &dir,
        config_with(&[("MODU_GOAL_MAX_ITERATIONS", "2")]),
        provider.clone(),
    );

    let out = agent.run_goal("long job", &mut |_| {}).await.unwrap();
    assert_eq!(out.stop, StopKind::MaxIterations);
    assert_eq!(out.iterations, 2);
    // Round 2 repeats round 1 word for word and runs no tool: nothing new to
    // review, so the reviewer's verdict stands without another request
    // (0.4.20). Two executions + one review.
    assert_eq!(provider.calls(), 3, "two executions, one review");
    assert_eq!(agent.pending_goal().as_deref(), Some("long job"));

    let resumed = agent.resume_goal(&mut |_| {}).await.unwrap().unwrap();
    assert_eq!(resumed.stop, StopKind::MaxIterations);
    assert_eq!(
        resumed.iterations, 4,
        "resume runs two more rounds, not zero"
    );
    // A resumed goal starts with a fresh reviewer: one more review, then the
    // unchanged round is skipped again.
    assert_eq!(provider.calls(), 6);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_hung_round_is_interrupted_by_the_round_timeout() {
    let dir = tmp_dir("timeout");
    let provider = Arc::new(HangOn {
        inner: Scripted::new(vec![
            text_reply("round 1 work"),
            text_reply("GOAL_STATUS: incomplete - keep going"),
        ]),
        hang_on: 2, // round 2's execution never answers
        calls: Default::default(),
    });
    let mut agent = agent_in(
        &dir,
        config_with(&[("MODU_GOAL_ITERATION_TIMEOUT_SECS", "0.3")]),
        provider,
    );

    let mut shown = String::new();
    let started = std::time::Instant::now();
    let out = tokio::time::timeout(
        Duration::from_secs(20),
        agent.run_goal("never ends", &mut |t: &str| shown.push_str(t)),
    )
    .await
    .expect("the round timeout must stop a hung round instead of waiting forever")
    .unwrap();
    assert_eq!(out.stop, StopKind::Timeout);
    assert_eq!(out.iterations, 1, "round 1 was reviewed; round 2 was cut");
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(shown.contains("[Goal stopped: timeout"), "{shown}");
    assert_eq!(agent.pending_goal().as_deref(), Some("never ends"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_whole_goal_timeout_fires_during_a_round() {
    let dir = tmp_dir("total-timeout");
    let provider = Arc::new(HangOn {
        inner: Scripted::new(vec![]),
        hang_on: 0,
        calls: Default::default(),
    });
    let mut agent = agent_in(
        &dir,
        config_with(&[("MODU_GOAL_TIMEOUT_SECS", "0.2")]),
        provider,
    );
    let out = tokio::time::timeout(Duration::from_secs(20), agent.run_goal("x", &mut |_| {}))
        .await
        .expect("total timeout must fire while the first round hangs")
        .unwrap();
    assert_eq!(out.stop, StopKind::Timeout);
    assert_eq!(out.iterations, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_time_budget_reports_budget_limited() {
    let dir = tmp_dir("time-budget");
    let provider = Arc::new(Scripted::new(vec![
        text_reply("worked"),
        text_reply("GOAL_STATUS: incomplete - more"),
    ]));
    // Any non-zero time exceeds a 1µs budget after the first execution.
    let mut agent = agent_in(
        &dir,
        config_with(&[("MODU_GOAL_TIME_BUDGET_SECS", "0.000001")]),
        provider.clone(),
    );
    let mut shown = String::new();
    let out = agent
        .run_goal("x", &mut |t: &str| shown.push_str(t))
        .await
        .unwrap();
    assert_eq!(out.stop, StopKind::BudgetLimited);
    assert!(shown.contains("time budget"), "{shown}");
    assert_eq!(provider.calls(), 1, "stops before spending a review");
    assert_eq!(agent.pending_goal().as_deref(), Some("x"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reviewer_that_never_gives_a_verdict_cannot_spin_forever() {
    let dir = tmp_dir("no-verdict");
    let mut script = Vec::new();
    for _ in 0..3 {
        script.push(text_reply("worked"));
        script.push(text_reply("Looks mostly fine to me."));
    }
    let provider = Arc::new(Scripted::new(script));
    let mut agent = agent_in(&dir, config_with(&[]), provider.clone());
    let mut shown = String::new();
    let out = agent
        .run_goal("x", &mut |t: &str| shown.push_str(t))
        .await
        .unwrap();
    assert_eq!(out.stop, StopKind::Blocked);
    assert_eq!(out.iterations, 3);
    assert_eq!(provider.calls(), 6);
    assert!(shown.contains("no GOAL_STATUS: verdict"), "{shown}");
    assert_eq!(agent.pending_goal().as_deref(), Some("x"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_todo_form_blocked_verdict_ends_the_goal_instead_of_looping() {
    let dir = tmp_dir("todo-blocked");
    let provider = Arc::new(Scripted::new(vec![
        text_reply("worked"),
        text_reply("TODO_STATUS: blocked - original request archive exceeded bounded coverage"),
    ]));
    let mut agent = agent_in(&dir, config_with(&[]), provider.clone());
    let out = agent.run_goal("x", &mut |_| {}).await.unwrap();
    assert_eq!(out.stop, StopKind::Blocked);
    assert_eq!(provider.calls(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}
