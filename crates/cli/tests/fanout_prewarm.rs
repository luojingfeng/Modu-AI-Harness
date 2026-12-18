//! Shared-prefix prewarm before a fan-out.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use modu_cli::{Agent, Config};
use modu_provider::client::ClientError;
use modu_provider::{ChatRequest, EventStream, Protocol, Provider, StreamEvent, Usage};

/// Fake provider that records every request.
struct Recorder {
    replies: Mutex<VecDeque<Vec<StreamEvent>>>,
    calls: AtomicUsize,
    seen: Mutex<Vec<Seen>>,
}

/// The parts of a request we care about.
#[derive(Clone)]
struct Seen {
    /// Text of the last user turn — "who this request is aimed at".
    ask: String,
    system: String,
    tools: String,
    max_tokens: u32,
    cache_key: Option<String>,
}

impl Recorder {
    fn new(n: usize) -> Self {
        let replies = (0..n).map(|_| reply("ok")).collect();
        Self {
            replies: Mutex::new(replies),
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("lock poisoned").clone()
    }

    /// Prewarm requests: output capped at 1 — the discriminant vs every real request.
    fn prewarms(&self) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.max_tokens == 1)
            .collect()
    }

    fn asks(&self) -> Vec<String> {
        self.seen().into_iter().map(|s| s.ask).collect()
    }

    /// Server cache routing key on each request. `None` means the wire format has no such field.
    fn keys(&self) -> Vec<Option<String>> {
        self.seen().into_iter().map(|s| s.cache_key).collect()
    }
}

impl Provider for Recorder {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        _protocol: Protocol,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<EventStream, ClientError>> + Send + 'a>,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let ask = req
            .messages
            .iter()
            .rev()
            .find(|t| t.role == modu_provider::ChatRole::User)
            .map(|t| {
                t.blocks
                    .iter()
                    .filter_map(|b| match b {
                        modu_provider::ChatBlock::Text(t) => Some(t.to_string()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        self.seen.lock().expect("lock poisoned").push(Seen {
            ask,
            system: req.system.to_string(),
            tools: format!("{:?}", req.tools),
            max_tokens: req.max_tokens,
            cache_key: req.cache_key.as_ref().map(|k| k.to_string()),
        });

        let reply = self.replies.lock().expect("lock poisoned").pop_front();
        Box::pin(async move {
            match reply {
                Some(r) => {
                    let s: EventStream = Box::pin(futures::stream::iter(r.into_iter().map(Ok)));
                    Ok(s)
                }
                None => Err(ClientError::Parse("script exhausted".into())),
            }
        })
    }
}

fn reply(text: &str) -> Vec<StreamEvent> {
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

/// Reply for a prewarm request: one write report.
///
/// Used only to verify "the server confirmed a write"; the body itself is
/// meaningless — that request bought cache, not an answer (`max_tokens` is
/// capped at 1).
fn prewarm_reply() -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta("·".to_string()),
        StreamEvent::Usage(Usage {
            input_tokens: 8000,
            output_tokens: 1,
            cache_creation_input_tokens: 8000,
            ..Usage::default()
        }),
        StreamEvent::Done {
            stop_reason: Some("end_turn".to_string()),
        },
    ]
}

fn workflow_call(name: &str, tasks_json: &str) -> Vec<StreamEvent> {
    let args = format!(r#"{{"name":"{name}","tasks":{tasks_json}}}"#);
    vec![
        StreamEvent::ToolUseStart {
            id: "wf-1".into(),
            name: "RunWorkflow".into(),
        },
        StreamEvent::ToolInputDelta(args),
        StreamEvent::BlockStop,
        StreamEvent::Usage(Usage {
            input_tokens: 20,
            output_tokens: 10,
            ..Usage::default()
        }),
        StreamEvent::Done {
            stop_reason: Some("tool_use".to_string()),
        },
    ]
}

fn config_for(endpoint: &str, model: &str, cache: &str) -> Config {
    Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("test-key".into()),
        "MODU_BASE_URL" => Some(endpoint.into()),
        "MODU_MODEL" => Some(model.into()),
        "MODU_RETRY_MAX" => Some("0".into()),
        "MODU_CACHE_TTL" => Some(cache.into()),
        // Global docs come from $HOME, which is process-global state; if
        // this is left on, the test reads the real ~/.claude/CLAUDE.md on
        // the machine running it, showing up as "passes here, prefix length
        // changes on another box".
        "MODU_PROJECT_DOC_BYTES" => Some("32768".into()),
        _ => None,
    })
    .expect("test config should construct")
}

/// Temp working directory, **with a `.git`**.
///
/// `.git` is deliberate: project-instruction lookup stops at the repo root;
/// without it the walk continues to `/` and picks up any ancestor CLAUDE.md
/// — then prefix length depends on the machine running the test.
fn tmp_cwd(tag: &str, project_doc_bytes: usize) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("modu-prewarm-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(p.join(".git")).unwrap();
    if project_doc_bytes > 0 {
        // A real project's CLAUDE.md is about this size; the prefix has to
        // be long enough for the floor to matter. CJK filler keeps the
        // multi-byte project-doc path in the prefix.
        let body = "项目约定：所有改动必须双语注释。\n".repeat(project_doc_bytes / 40);
        std::fs::write(p.join("CLAUDE.md"), body).unwrap();
    }
    p
}

fn agent_in(cwd: &Path, config: Config, provider: Arc<Recorder>) -> Agent {
    Agent::with_provider(config, cwd.to_path_buf(), provider).unwrap()
}

async fn drive(agent: &mut Agent, text: &str) -> modu_cli::TurnStats {
    let mut sink = String::new();
    agent
        .send(text, &mut |t: &str| sink.push_str(t))
        .await
        .expect("drive should succeed")
}

/// Independent DAG tasks with distinct owned paths. Prompts stay Chinese so matching still
/// covers CJK task text handed to subagents.
fn parallel_tasks(n: usize) -> String {
    let tasks: Vec<String> = (0..n)
        .map(|i| format!(r#"{{"id":"job{i}","prompt":"任务{i}","owned_paths":["job{i}"]}}"#))
        .collect();
    format!("[{}]", tasks.join(","))
}

#[tokio::test]
async fn a_fan_out_prewarms_the_shared_prefix_before_dispatching() {
    let cwd = tmp_cwd("warm", 8192);
    let provider = Arc::new(Recorder::new(8));

    let mut agent = agent_in(
        &cwd,
        config_for("https://api.anthropic.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );
    // Call order: parent first turn → prewarm → three tasks (concurrent,
    // order undefined) → parent wrap-up.
    // The prewarm is **second**, because incoming requests are answered in
    // occurrence order.
    let mut scripts = vec![
        workflow_call("prewarm", &parallel_tasks(3)),
        prewarm_reply(),
        reply("A"),
        reply("B"),
        reply("C"),
        reply("done"),
    ];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "start").await;

    let seen = provider.seen();
    let prewarms = provider.prewarms();
    assert_eq!(
        prewarms.len(),
        1,
        "three tasks share one prefix, so prewarm should happen exactly once. actual request sequence: {:?}",
        provider.asks()
    );

    // The key ordering property: prewarm must sit before **all** task requests.
    //
    // After the fan-out it cannot stop the race — three requests still hit a
    // cold prefix at once, each writes it, and this prewarm is just an extra
    // round trip. The parent session's own turns (issue workflow, wrap-up)
    // are not under this constraint.
    let warm_at = seen
        .iter()
        .position(|s| s.max_tokens == 1)
        .expect("just asserted there is one");
    let tasks: Vec<usize> = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| (0..3).any(|i| s.ask.lines().any(|line| line == format!("任务{i}"))))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        tasks.len(),
        3,
        "all three tasks should be dispatched: {:?}",
        provider.asks()
    );
    assert!(
        tasks.iter().all(|&i| i > warm_at),
        "a task request landed before prewarm — that prewarm cannot stop the race. \
         prewarm at {warm_at}, tasks at {tasks:?}"
    );
    // Stronger: after prewarm returns, fan-out is **immediate**; no other request in between
    assert_eq!(
        warm_at + 1,
        tasks[0],
        "another request was inserted between prewarm and fan-out, so the wait is in the wrong place: {:?}",
        provider.asks()
    );

    // It bought the prefix, so the prefix must be identical to the subagents'
    let subagents: Vec<&Seen> = seen.iter().filter(|s| s.max_tokens != 1).collect();
    assert!(
        subagents.iter().any(|s| s.system == prewarms[0].system),
        "prewarm system prompt does not match a subagent's — the cache entries would never line up"
    );
    assert!(
        subagents.iter().any(|s| s.tools == prewarms[0].tools),
        "prewarm tool table does not match a subagent's"
    );
    // Prewarm is only to buy cache; it must not also ask for an answer
    assert_eq!(
        prewarms[0].ask.trim(),
        ".",
        "prewarm request carried extra body: {:?}",
        prewarms[0].ask
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// The parent session's own request just wrote this prefix — the common case,
/// and the case that **must not** prewarm.
///
/// Before fan-out, the request that produced the "dispatch" action already
/// carried the same stable-prefix breakpoint and wrote the tool table and
/// system prompt; the subagents clone those two, the breakpoint lands in
/// the same place, and they would hit anyway. Prewarming then is a wasted
/// round trip.
///
/// This case was originally missed: the code only asked "is there
/// concurrency", so every fan-out batch spent an extra request that bought
/// nothing.
#[tokio::test]
async fn a_prefix_the_parent_just_wrote_is_not_prewarmed_again() {
    let cwd = tmp_cwd("warm-already", 8192);
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.anthropic.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );

    // The parent's first turn already reported a write — matching reality:
    // that request carried the stable-prefix breakpoint, and the server
    // reports `cache_creation_input_tokens`.
    let mut first = workflow_call("already-warm", &parallel_tasks(3));
    for e in first.iter_mut() {
        if let StreamEvent::Usage(u) = e {
            u.cache_creation_input_tokens = 8000;
        }
    }
    let mut scripts = vec![first, reply("A"), reply("B"), reply("C"), reply("done")];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "start").await;

    assert!(
        provider.prewarms().is_empty(),
        "prefix was just written; this batch would hit anyway, must not prewarm: {:?}",
        provider.asks()
    );
    // The three tasks are still dispatched concurrently
    let asks = provider.asks();
    for i in 0..3 {
        assert!(
            asks.iter()
                .any(|a| a.lines().any(|line| line == format!("任务{i}"))),
            "task {i} was not dispatched: {asks:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&cwd);
}

/// A **read** also counts as "still in use" — cache-entry lifetime is measured
/// from the most recent use.
///
/// This was originally inverted: the code only counted writes, and the
/// comment even said "a read does not extend lifetime". Prefixes that "keep
/// getting read" were then judged about to expire, and every fan-out batch
/// wasted a prewarm.
#[tokio::test]
async fn a_prefix_that_was_just_read_is_also_still_warm() {
    let cwd = tmp_cwd("warm-read", 8192);
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.anthropic.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );

    // Parent first turn **read** the cache (no write) — someone wrote it
    // earlier, and this read renewed the lifetime
    let mut first = workflow_call("read-hit", &parallel_tasks(3));
    for e in first.iter_mut() {
        if let StreamEvent::Usage(u) = e {
            u.cache_read_input_tokens = 8000;
        }
    }
    let mut scripts = vec![first, reply("A"), reply("B"), reply("C"), reply("done")];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "start").await;

    assert!(
        provider.prewarms().is_empty(),
        "prefix was just read (lifetime renewed); this batch will hit, must not prewarm: {:?}",
        provider.asks()
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn a_single_task_phase_is_not_prewarmed() {
    // With one task, prewarm is **more expensive**: write then read, vs a
    // direct run that only writes once
    let cwd = tmp_cwd("single", 8192);
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.anthropic.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );
    let mut scripts = vec![
        workflow_call("solo", &parallel_tasks(1)),
        reply("A"),
        reply("done"),
    ];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "start").await;
    assert!(
        provider.prewarms().is_empty(),
        "a single task must not prewarm: {:?}",
        provider.asks()
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Dispatching several `Task`s in one batch is the same thing as in-phase
/// fan-out.
///
/// It walks a different code path (`run_tool_batch` rather than `run_phase`),
/// and the subagents still share the same tool table and system prompt.
/// This path was originally missed; mutation testing found it: deleting the
/// call inside `run_tool_batch` left every other test green.
#[tokio::test]
async fn isolated_tasks_are_prewarmed_like_a_workflow_phase() {
    let cwd = tmp_cwd("task-batch", 8192);
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=Modu Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "fixture",
        ],
    ] {
        let result = std::process::Command::new("git")
            .args(args)
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.anthropic.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );

    // Two Task calls in one assistant message — `batch_is_concurrent` runs them in parallel
    let mut scripts = vec![
        vec![
            StreamEvent::ToolUseStart {
                id: "t-1".into(),
                name: "Task".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"prompt":"查甲","isolation":"worktree"}"#.into()),
            StreamEvent::BlockStop,
            StreamEvent::ToolUseStart {
                id: "t-2".into(),
                name: "Task".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"prompt":"查乙","isolation":"worktree"}"#.into()),
            StreamEvent::BlockStop,
            StreamEvent::Done {
                stop_reason: Some("tool_use".to_string()),
            },
        ],
        prewarm_reply(),
        reply("A"),
        reply("B"),
        reply("done"),
    ];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "start").await;

    let seen = provider.seen();
    let prewarms = provider.prewarms();
    assert_eq!(
        prewarms.len(),
        1,
        "two Tasks share a prefix, so prewarm once: {:?}",
        provider.asks()
    );

    let warm_at = seen
        .iter()
        .position(|s| s.max_tokens == 1)
        .expect("just asserted it exists");
    let subagents: Vec<usize> = seen
        .iter()
        .enumerate()
        .filter(|(_, s)| s.max_tokens != 1 && s.ask.contains("查"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(
        subagents.len(),
        2,
        "both subagents should be dispatched: {:?}",
        provider.asks()
    );
    assert!(
        subagents.iter().all(|&i| i > warm_at),
        "a subagent landed before prewarm — prewarm cannot stop the race. prewarm at {warm_at}, subagents at {subagents:?}"
    );
    // It bought the same prefix
    assert!(
        prewarms[0].system.contains(&seen[warm_at].system),
        "prewarm system prompt does not line up with the subagents'"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn a_provider_without_a_write_premium_is_not_prewarmed() {
    // Families with automatic prefix cache do not charge extra for a concurrent
    // miss — the worst case is full price. Prewarming them is a wasted round
    // trip, and their wire format has no breakpoint to plant.
    //
    // **The model name is deliberately mismatched**: a Claude model name on an
    // OpenAI-family endpoint (a proxy gateway translating Claude into OpenAI
    // wire format is a real configuration). With `deepseek-chat`,
    // `min_cacheable_tokens` would not recognize the model and return a huge
    // floor, so the "prefix too short" gate would **replace** the "no write
    // premium" gate this test is meant to prove — the test would still pass
    // and prove nothing. Mutation testing found this: deleting that gate
    // left every test green.
    let cwd = tmp_cwd("no-premium", 8192);
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.openai.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );
    let mut scripts = vec![
        workflow_call("parallel", &parallel_tasks(3)),
        reply("A"),
        reply("B"),
        reply("C"),
        reply("done"),
    ];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "start").await;
    assert!(
        provider.prewarms().is_empty(),
        "a wire format with no write premium must not prewarm: {:?}",
        provider.asks()
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

// ── Server cache routing key ──

/// In one session, the parent and the subagents it dispatches must use
/// **the same** routing key.
///
/// OpenAI sticks a request to a machine by "prefix hash + routing key"; a
/// hit depends on that machine having the prefix. Subagents share the
/// parent's system prompt and tool table, so only the same key lands them
/// on the same machine; minting a key each would scatter the fan-out and
/// every lane would start from a cold cache.
#[tokio::test]
async fn a_subagent_inherits_the_parents_routing_key() {
    let cwd = tmp_cwd("routing", 0);
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.openai.com", "gpt-5", "off"),
        provider.clone(),
    );
    // Session id comes from the session log — that is the routing key
    agent.enable_log(
        modu_cli::SessionLog::open(
            &cwd,
            modu_cli::SessionHeader::new("session-xyz", "/tmp", "gpt-5", "openai"),
        )
        .unwrap(),
    );

    let mut scripts = vec![
        vec![
            StreamEvent::ToolUseStart {
                id: "t-1".into(),
                name: "Task".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"prompt":"查一下"}"#.into()),
            StreamEvent::BlockStop,
            StreamEvent::Done {
                stop_reason: Some("tool_use".to_string()),
            },
        ],
        reply("subagent says lookup done"),
        reply("done"),
    ];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();

    drive(&mut agent, "dispatch a job").await;

    let keys = provider.keys();
    assert!(
        keys.len() >= 2,
        "at least parent and child requests: {keys:?}"
    );
    assert!(
        keys.iter().all(|k| k.as_deref() == Some("session-xyz")),
        "parent and child did not share one routing key: {keys:?}"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Endpoints outside the allow-list **must not see the field at all**.
#[tokio::test]
async fn a_gateway_that_may_reject_the_key_never_sees_it() {
    let cwd = tmp_cwd("routing-off", 0);
    let provider = Arc::new(Recorder::new(4));
    let mut agent = agent_in(
        &cwd,
        // Unrecognized self-hosted gateway: strict validators 400 the whole request
        config_for("https://my-gateway.internal/v1", "anything", "off"),
        provider.clone(),
    );
    agent.enable_log(
        modu_cli::SessionLog::open(
            &cwd,
            modu_cli::SessionHeader::new("session-xyz", "/tmp", "m", "openai"),
        )
        .unwrap(),
    );

    let mut scripts = vec![reply("ok")];
    *provider.replies.lock().unwrap() = scripts.drain(..).collect();
    drive(&mut agent, "ask once").await;

    assert!(
        provider.keys().iter().all(Option::is_none),
        "an endpoint outside the allow-list must not receive a routing key: {:?}",
        provider.keys()
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn legacy_shared_tasks_with_conflicting_paths_are_not_prewarmed() {
    let cwd = tmp_cwd("legacy-conflict", 8192);
    let provider = Arc::new(Recorder::new(8));
    let mut agent = agent_in(
        &cwd,
        config_for("https://api.anthropic.com", "claude-sonnet-4", "long"),
        provider.clone(),
    );
    let mut first = workflow_call("legacy-shared", "[]");
    for event in &mut first {
        if let StreamEvent::ToolInputDelta(args) = event {
            *args = r#"{"name":"legacy-shared","phases":[{"title":"shared","tasks":[{"prompt":"任务0"},{"prompt":"任务1"}]}]}"#.into();
        }
    }
    *provider.replies.lock().unwrap() = vec![first, reply("A"), reply("B"), reply("done")]
        .into_iter()
        .collect();
    drive(&mut agent, "start").await;
    assert!(
        provider.prewarms().is_empty(),
        "conflicting shared jobs cannot fan out"
    );
    assert!(
        provider
            .asks()
            .iter()
            .any(|s| s.lines().any(|line| line == "任务1"))
    );
    let _ = std::fs::remove_dir_all(&cwd);
}
