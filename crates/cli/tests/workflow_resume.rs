//! End-to-end checks for workflow checkpoint resume.
//!
//! # Why this has to be end-to-end
//!
//! The value of this logic is entirely **cross-process**: a workflow lives
//! inside one tool call, and the moment the process is killed it vanishes.
//! Proving "a re-issue continues where it left off" needs things a unit test
//! cannot assemble — a real execution path that writes phase output to disk,
//! then reads it back to decide which phases to skip.
//!
//! So this file does not mock the driver: it installs a scripted provider and
//! walks the full chain `Agent::send` → `RunWorkflow` tool → phases →
//! subagents. The only fake is the model itself, which should not be called
//! for real in a unit test.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::Stream;
use modu_cli::{Agent, Config, SessionHeader, SessionLog};
use modu_provider::client::ClientError;
use modu_provider::{ChatRequest, EventStream, Protocol, Provider, StreamEvent, Usage};

// ── A scriptable fake provider ──

/// Answers from a script, and can **hang on the Nth call**.
///
/// "Hang" is the core of this file: a killed process is equivalent to a call
/// that never returns. A never-ready stream is far more controllable than
/// actually killing a child — crash timing there depends on scheduling and
/// the test would flake.
struct ScriptedProvider {
    replies: Mutex<VecDeque<Vec<StreamEvent>>>,
    /// Call index (from 0) at which hanging starts. `None` means never hang.
    hang_from: Option<usize>,
    /// Hang only this one call (from 0).
    hang_only: Option<usize>,
    calls: AtomicUsize,
    /// What the model was **asked to do** on each request (see [`ask`]).
    asked: Mutex<Vec<String>>,
    /// Full text of each request (see [`whole_request`]).
    whole: Mutex<Vec<String>>,
    /// Simulate a successor changing an earlier input before its request fails.
    fail_after_write: Option<(usize, PathBuf)>,
}

impl ScriptedProvider {
    fn new(replies: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            hang_from: None,
            hang_only: None,
            calls: AtomicUsize::new(0),
            asked: Mutex::new(Vec::new()),
            whole: Mutex::new(Vec::new()),
            fail_after_write: None,
        }
    }

    fn hanging_after(replies: Vec<Vec<StreamEvent>>, hang_from: usize) -> Self {
        Self {
            hang_from: Some(hang_from),
            ..Self::new(replies)
        }
    }

    /// **Hang only the `n`th call**; answer the rest normally.
    ///
    /// Split with `hanging_after`: that one models "the process is killed
    /// right now" (everything after hangs); this one models "one lane is
    /// stuck while the rest continue", e.g. a subagent hangs and the parent
    /// still has to wrap up. Using `hanging_after` would hang the parent too
    /// and the test would never finish.
    fn hanging_only(replies: Vec<Vec<StreamEvent>>, n: usize) -> Self {
        Self {
            hang_only: Some(n),
            ..Self::new(replies)
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The single request body that contains `needle`.
    ///
    /// Cannot look only at the last one: after the run the parent still has
    /// a wrap-up turn, and that turn has no subagent task description. To
    /// check what a subagent received, search all requests.
    fn ask_containing(&self, needle: &str) -> Option<String> {
        self.asked
            .lock()
            .expect("asked lock poisoned")
            .iter()
            .find(|t| t.contains(needle))
            .cloned()
    }

    /// All request bodies, in occurrence order.
    fn all_asks(&self) -> Vec<String> {
        self.asked.lock().expect("asked lock poisoned").clone()
    }

    /// Whether a snippet appeared in **any** request (including tool results).
    ///
    /// Split with `ask_containing`: that one looks only at the user-turn
    /// body, for "which task this request is aimed at"; this one looks at
    /// every block, for "did this sentence get back to the model" —
    /// error text travels back as a tool result, not in the user turn.
    fn saw(&self, needle: &str) -> bool {
        self.whole
            .lock()
            .expect("whole lock poisoned")
            .iter()
            .any(|s| s.contains(needle))
    }

    /// Full text of the i-th request.
    fn whole(&self, i: usize) -> String {
        self.whole
            .lock()
            .expect("whole lock poisoned")
            .get(i)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether a task prompt was **dispatched**.
    ///
    /// The criterion is "it is the landing point of this request", not "this
    /// text appeared somewhere" — see [`ask`].
    fn dispatched(&self, needle: &str) -> bool {
        self.asked
            .lock()
            .expect("asked lock poisoned")
            .iter()
            .any(|t| t.ends_with(needle))
    }
}

/// What the model was **asked to do** on this request: all text of the last
/// user turn.
///
/// Why "this word appeared somewhere in the request" cannot prove a task
/// was dispatched: a subagent report carries the task prompt as proof of
/// "this output belongs to which job" (see `render_subagent_report`), and
/// that report is then relayed into the next phase's prompt (see
/// `compose_task_prompt`). So `勘探甲` still appears in the request that
/// dispatches the second phase — a substring test would always pass and
/// prove nothing.
///
/// `compose_task_prompt`'s contract is that the task prompt is **always at
/// the end**, so "ends with it" is a reliable criterion for "this request
/// is dispatching it".
/// Concatenate every block of a request into searchable text.
///
/// Used for assertions like "did this sentence get back to the model" —
/// errors travel as tool results, which [`ask`] cannot see.
fn whole_request(req: &ChatRequest) -> String {
    let mut out = String::with_capacity(req.system.len() + 256);
    for turn in req.messages.iter() {
        for block in &turn.blocks {
            match block {
                modu_provider::ChatBlock::Text(t) => out.push_str(t),
                modu_provider::ChatBlock::ToolCall { name, args, .. } => {
                    out.push_str(name);
                    out.push_str(args);
                }
                modu_provider::ChatBlock::ToolResult { content, .. } => out.push_str(content),
                modu_provider::ChatBlock::NativeResponse(_)
                | modu_provider::ChatBlock::Image { .. }
                | modu_provider::ChatBlock::Reasoning(_) => {}
            }
            out.push('\n');
        }
    }
    out
}

fn ask(req: &ChatRequest) -> String {
    let Some(last_user) = req
        .messages
        .iter()
        .rev()
        .find(|t| t.role == modu_provider::ChatRole::User)
    else {
        return String::new();
    };
    let mut out = String::new();
    for block in &last_user.blocks {
        if let modu_provider::ChatBlock::Text(t) = block {
            out.push_str(t);
        }
    }
    out
}

impl Provider for ScriptedProvider {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        _protocol: Protocol,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<EventStream, ClientError>> + Send + 'a>,
    > {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.asked
            .lock()
            .expect("asked lock poisoned")
            .push(ask(req));
        self.whole
            .lock()
            .expect("whole lock poisoned")
            .push(whole_request(req));

        if let Some((failed_call, path)) = &self.fail_after_write
            && n == *failed_call
        {
            std::fs::write(path, "changed by failed successor").unwrap();
            return Box::pin(async {
                Err(ClientError::Parse(
                    "successor failed after editing source".into(),
                ))
            });
        }

        let hang = self.hang_from.is_some_and(|from| n >= from) || self.hang_only == Some(n);
        let reply = if hang {
            None
        } else {
            self.replies
                .lock()
                .expect("script lock poisoned")
                .pop_front()
        };

        Box::pin(async move {
            match (hang, reply) {
                // Never ready: the caller waits forever, equivalent to the
                // process being killed at this moment.
                (true, _) => {
                    let s: std::pin::Pin<Box<dyn Stream<Item = _> + Send>> =
                        Box::pin(futures::stream::pending());
                    Ok(s)
                }
                (false, Some(r)) => {
                    let s: EventStream = Box::pin(futures::stream::iter(r.into_iter().map(Ok)));
                    Ok(s)
                }
                (false, None) => Err(ClientError::Parse(format!(
                    "script only prepared this many replies; call {} has no content",
                    n + 1
                ))),
            }
        })
    }
}

// ── Scaffolding ──

/// One phase, one task. Used by timeout tests — one stuck task is enough.
const ONE_PHASE_TASK: &str = r#"[{"title":"only","tasks":[{"prompt":"会卡住的任务"}]}]"#;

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

/// One assistant turn: a single `RunWorkflow` call.
fn workflow_call(name: &str, phases_json: &str) -> Vec<StreamEvent> {
    let args = format!(r#"{{"name":"{name}","phases":{phases_json}}}"#);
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

/// Parent wrap-up turn after the tool result comes back.
fn final_reply() -> Vec<StreamEvent> {
    reply("done")
}

fn config() -> Config {
    config_with(&[])
}

/// Same as [`config`], with extra env vars injected.
///
/// Uses `from_lookup` instead of actually setting env vars: the environment
/// is **process-global**, and tests run in parallel — one test changing
/// `MODU_TASK_TIMEOUT_SECS` would affect others running at the same time and
/// show up as flakes.
fn config_with(extra: &[(&str, &str)]) -> Config {
    let extra: Vec<(String, String)> = extra
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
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
        "modu-wf-resume-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn open_log(dir: &Path) -> SessionLog {
    SessionLog::open(
        dir,
        SessionHeader::new("wf-test", "/tmp", "test-model", "anthropic"),
    )
    .unwrap()
}

fn agent_with(dir: &Path, provider: Arc<ScriptedProvider>) -> Agent {
    agent_at(dir, dir, provider)
}

/// Split working directory from session-log directory: isolation tests need
/// the agent working inside a **git repo**, with logs in a temp dir —
/// dropping logs into the repo would dirty `git status`, which is exactly
/// what the code under test uses to decide "is the working tree clean".
fn agent_at(cwd: &Path, log_dir: &Path, provider: Arc<ScriptedProvider>) -> Agent {
    let mut agent = Agent::with_provider(config(), cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(open_log(log_dir));
    agent
}

fn agent_at_with_config(
    cwd: &Path,
    log_dir: &Path,
    cfg: Config,
    provider: Arc<ScriptedProvider>,
) -> Agent {
    let mut agent = Agent::with_provider(cfg, cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(open_log(log_dir));
    agent
}

async fn drive(agent: &mut Agent, text: &str) -> Result<modu_cli::TurnStats, modu_cli::AgentError> {
    let mut sink = String::new();
    agent.send(text, &mut |t: &str| sink.push_str(t)).await
}

/// Three phases, one task each. Prompts stay Chinese so dispatch matching
/// still covers CJK task text handed to subagents.
const THREE_PHASES: &str = r#"[
  {"title":"probe","tasks":[{"prompt":"勘探甲"}]},
  {"title":"build","tasks":[{"prompt":"施工乙"}]},
  {"title":"review","tasks":[{"prompt":"验收丙"}]}
]"#;
fn readonly_phases() -> String {
    let mut phases: serde_json::Value = serde_json::from_str(THREE_PHASES).unwrap();
    for phase in phases.as_array_mut().unwrap() {
        for task in phase["tasks"].as_array_mut().unwrap() {
            task["read_only"] = true.into();
        }
    }
    phases.to_string()
}

// ── Tests ──

/// After a workflow finishes, the checkpoint must be cleared.
///
/// If it is not, the next same-named workflow would resume from this
/// **already-finished** checkpoint, skip the whole workflow, and report
/// "done" without ever sending a model call.
#[tokio::test]
async fn a_completed_workflow_leaves_no_checkpoint_behind() {
    let dir = tmp_dir("cleared");
    // Parent turn → A (probe) → B (build) → C (review) → parent wrap-up
    let p = Arc::new(ScriptedProvider::new(vec![
        workflow_call("pipeline", THREE_PHASES),
        reply("A done"),
        reply("B done"),
        reply("C done"),
        final_reply(),
    ]));
    let mut agent = agent_with(&dir, Arc::clone(&p));
    drive(&mut agent, "run that workflow").await.unwrap();

    assert!(
        !open_log(&dir).path().with_extension("dag.json").exists(),
        "checkpoint must not remain after a finished run"
    );
    assert_eq!(p.calls(), 5, "one call per phase plus two parent turns");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An interrupted writer leaves a journal, not verified evidence. Re-issue
/// conservatively rechecks all work instead of associating a successor's edits
/// with the earlier completed set while the fingerprint was running.
#[tokio::test]
async fn a_workflow_cut_off_midway_rechecks_unverified_completed_jobs() {
    let dir = tmp_dir("resume");

    // ── First run: cut off when "build" starts ──
    {
        let p = Arc::new(ScriptedProvider::hanging_after(
            vec![
                workflow_call("pipeline", THREE_PHASES),
                reply("A done"), // probe
                                 // The build-phase task call hangs here
            ],
            2,
        ));
        let mut agent = agent_with(&dir, Arc::clone(&p));

        let cut = tokio::time::timeout(
            Duration::from_millis(300),
            drive(&mut agent, "run that workflow"),
        )
        .await;
        assert!(
            cut.is_err(),
            "phase two must keep hanging — otherwise this test did not actually simulate an interrupt"
        );
    }

    // Disk should say "probe is done"
    let path = open_log(&dir).path().with_extension("dag.json");
    let cp: serde_json::Value = serde_json::from_slice(
        &std::fs::read(path).expect("an interrupt should leave a DAG checkpoint"),
    )
    .unwrap();
    assert!(cp["completed"]["phase-1-task-1"].is_object());
    assert_eq!(cp["completed"].as_object().unwrap().len(), 1);
    assert_eq!(cp["version"], 2);
    assert!(
        cp["workspace"].is_null(),
        "an active writer cannot leave a verified checkpoint"
    );

    // ── Second run: new process, new agent, new provider, same session dir ──
    let p2 = Arc::new(ScriptedProvider::new(vec![
        workflow_call("pipeline", THREE_PHASES), // parent re-issues the same workflow
        reply("A rechecked"),                    // journal requires revalidation
        reply("B done"),                         // build
        reply("C done"),                         // review
        final_reply(),
    ]));
    let mut agent2 = agent_with(&dir, Arc::clone(&p2));
    drive(&mut agent2, "continue that workflow").await.unwrap();

    assert_eq!(
        p2.calls(),
        5,
        "unverified completed jobs must be rechecked before their dependents"
    );
    assert!(
        p2.dispatched("勘探甲"),
        "unverified journal output must not bypass a completed job"
    );
    assert!(p2.dispatched("施工乙"), "phase two must actually run");
    assert!(p2.dispatched("验收丙"), "phase three must actually run");

    // Resume has to **say so**. Quietly skipping a phase makes a log reader
    // think it ran.
    assert!(
        !open_log(&dir).path().with_extension("dag.json").exists(),
        "a finished resume must also clear the checkpoint"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn settled_readonly_partial_failure_retains_verified_progress_for_resume() {
    let dir = tmp_dir("settled-resume");
    let phases = readonly_phases();
    let p = Arc::new(ScriptedProvider::hanging_only(
        vec![
            workflow_call("pipeline", &phases),
            reply("A done"),
            final_reply(),
        ],
        2,
    ));
    let cfg = config_with(&[("MODU_TASK_TIMEOUT_SECS", "1")]);
    {
        let mut agent = agent_at_with_config(&dir, &dir, cfg.clone(), p.clone());
        drive(&mut agent, "run").await.unwrap();
        assert_eq!(agent.active_children(), 0);
    }
    let path = open_log(&dir).path().with_extension("dag.json");
    let cp: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(cp["version"], 2);
    assert!(cp["workspace"].is_string());
    assert_eq!(cp["completed"].as_object().unwrap().len(), 1);
    let resumed = Arc::new(ScriptedProvider::new(vec![
        workflow_call("pipeline", &phases),
        reply("B done"),
        reply("C done"),
        final_reply(),
    ]));
    let mut agent = agent_at_with_config(&dir, &dir, cfg, resumed.clone());
    drive(&mut agent, "resume").await.unwrap();
    assert_eq!(resumed.calls(), 4);
    assert!(!resumed.dispatched("勘探甲"));
    assert!(resumed.dispatched("施工乙"));
    let resumed_handoff = resumed.ask_containing("施工乙").unwrap();
    assert!(resumed_handoff.contains("full result unavailable after restore"));
    assert!(resumed_handoff.contains(&dir.display().to_string()));
    assert!(!path.exists());
    drop(agent);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn failed_successor_cannot_attach_its_changed_inputs_to_prior_completion() {
    for readonly in [false, true] {
        let dir = tmp_dir(if readonly {
            "readonly-external-edit"
        } else {
            "failed-writer-edits"
        });
        let source = dir.join("source.rs");
        std::fs::write(&source, "original source").unwrap();
        let phases = if readonly {
            readonly_phases()
        } else {
            THREE_PHASES.into()
        };
        let provider = Arc::new(ScriptedProvider {
            fail_after_write: Some((2, source.clone())),
            ..ScriptedProvider::new(vec![
                workflow_call("pipeline", &phases),
                reply("A verified original source"),
                final_reply(),
            ])
        });
        {
            let mut agent = agent_with(&dir, provider);
            drive(&mut agent, "run").await.unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "changed by failed successor"
        );
        let checkpoint: serde_json::Value = serde_json::from_slice(
            &std::fs::read(open_log(&dir).path().with_extension("dag.json")).unwrap(),
        )
        .unwrap();
        assert!(
            checkpoint["workspace"].is_null(),
            "a later writer/external edit cannot certify earlier job input versions: {checkpoint}"
        );
        let resumed = Arc::new(ScriptedProvider::new(vec![
            workflow_call("pipeline", &phases),
            reply("A rechecked"),
            reply("B"),
            reply("C"),
            final_reply(),
        ]));
        let mut agent = agent_with(&dir, resumed.clone());
        drive(&mut agent, "retry").await.unwrap();
        assert!(
            resumed.dispatched("勘探甲"),
            "prior output must be rechecked against changed inputs"
        );
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A retitled workflow must not resume.
///
/// The complete workflow input is fingerprinted. A changed title or prompt
/// must invalidate the saved results even if the other fields are unchanged.
#[tokio::test]
async fn a_retitled_workflow_starts_over_instead_of_reusing_stale_output() {
    let dir = tmp_dir("retitled");
    {
        let p = Arc::new(ScriptedProvider::hanging_after(
            vec![workflow_call("pipeline", THREE_PHASES), reply("A done")],
            2,
        ));
        let mut agent = agent_with(&dir, Arc::clone(&p));
        let _ = tokio::time::timeout(Duration::from_millis(300), drive(&mut agent, "run")).await;
    }
    assert!(
        open_log(&dir).path().with_extension("dag.json").exists(),
        "first confirm the checkpoint was actually written"
    );

    let renamed = r#"[
      {"title":"probe (redo)","tasks":[{"prompt":"勘探甲"}]},
      {"title":"build","tasks":[{"prompt":"施工乙"}]},
      {"title":"review","tasks":[{"prompt":"验收丙"}]}
    ]"#;
    let p2 = Arc::new(ScriptedProvider::new(vec![
        workflow_call("pipeline", renamed),
        reply("A done"),
        reply("B done"),
        reply("C done"),
        final_reply(),
    ]));
    let mut agent2 = agent_with(&dir, Arc::clone(&p2));
    drive(&mut agent2, "run").await.unwrap();

    assert!(
        p2.dispatched("勘探甲"),
        "a changed outline must start over, not continue from stale output"
    );
    assert_eq!(p2.calls(), 5);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A different name is a different workflow.
#[tokio::test]
async fn a_checkpoint_from_another_workflow_is_not_reused() {
    let dir = tmp_dir("other-name");
    {
        let p = Arc::new(ScriptedProvider::hanging_after(
            vec![workflow_call("pipeline", THREE_PHASES), reply("A done")],
            2,
        ));
        let mut agent = agent_with(&dir, Arc::clone(&p));
        let _ = tokio::time::timeout(Duration::from_millis(300), drive(&mut agent, "run")).await;
    }

    let p2 = Arc::new(ScriptedProvider::new(vec![
        workflow_call("other-line", THREE_PHASES),
        reply("A done"),
        reply("B done"),
        reply("C done"),
        final_reply(),
    ]));
    let mut agent2 = agent_with(&dir, Arc::clone(&p2));
    drive(&mut agent2, "run").await.unwrap();

    assert!(
        p2.dispatched("勘探甲"),
        "a name mismatch must re-run the whole workflow"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn changing_code_or_prompt_invalidates_completed_job_evidence() {
    let readonly = readonly_phases();
    for change_code in [false, true] {
        let dir = tmp_dir(if change_code {
            "changed-code"
        } else {
            "changed-prompt"
        });
        let cfg = config_with(&[("MODU_TASK_TIMEOUT_SECS", "1")]);
        {
            let p = Arc::new(ScriptedProvider::hanging_only(
                vec![
                    workflow_call("pipeline", &readonly),
                    reply("A done"),
                    final_reply(),
                ],
                2,
            ));
            let mut agent = agent_at_with_config(&dir, &dir, cfg.clone(), p);
            drive(&mut agent, "run").await.unwrap();
        }
        let checkpoint: serde_json::Value = serde_json::from_slice(
            &std::fs::read(open_log(&dir).path().with_extension("dag.json")).unwrap(),
        )
        .unwrap();
        assert!(
            checkpoint["workspace"].is_string(),
            "first establish verified evidence, not just a journal"
        );
        let phases = if change_code {
            std::fs::write(dir.join("source.rs"), "changed implementation").unwrap();
            readonly.clone()
        } else {
            readonly.replace("施工乙", "施工乙新的要求")
        };
        let p = Arc::new(ScriptedProvider::new(vec![
            workflow_call("pipeline", &phases),
            reply("A refreshed"),
            reply("B refreshed"),
            reply("C refreshed"),
            final_reply(),
        ]));
        let mut agent = agent_at_with_config(&dir, &dir, cfg, p.clone());
        drive(&mut agent, "resume").await.unwrap();
        assert!(
            p.dispatched("勘探甲"),
            "completed evidence cannot survive changed code or changed workflow input"
        );
        assert_eq!(p.calls(), 5);
        drop(agent);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

// ── Workspace isolation ──
//
// The same scripted provider is enough here: what is under test is the
// **dispatch path**, and isolation happens before the model sees the task.

/// Build a temp repo with one commit; return the repo path.
fn repo(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "modu-wt-e2e-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&p)
            .output()
            .expect("git should be available")
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "t@example.com"]);
    run(&["config", "user.name", "t"]);
    std::fs::write(p.join("README.md"), "hello\n").unwrap();
    run(&["add", "-A"]);
    run(&["commit", "-qm", "init"]);
    p
}

/// One assistant turn: a single `Task` call.
fn task_call(args: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUseStart {
            id: "t-1".into(),
            name: "Task".into(),
        },
        StreamEvent::ToolInputDelta(args.to_string()),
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

fn source_audit_result(files: &[String]) -> String {
    serde_json::json!({
        "version": 1, "conclusion": "Source inspection complete; no quantities approved",
        "files": files, "evidence": ["Existing source files; no writes or runtime verification"],
        "verification": [], "artifacts": [], "unfinished": []
    })
    .to_string()
}

fn parent_task_receipt(agent: &Agent) -> serde_json::Value {
    agent
        .session()
        .turns()
        .flat_map(|turn| turn.blocks())
        .filter_map(|block| match block {
            modu_core::Block::ToolResult {
                call_id, content, ..
            } if call_id.as_ref() == "t-1" => {
                Some(serde_json::from_str(content).expect("Task must return its public receipt"))
            }
            _ => None,
        })
        .last()
        .expect("parent did not collect a Task receipt")
}

/// Files in a read-only audit are source citations, not write deliveries.
/// Exercise real dispatch and result collection, including relative paths and
/// the macOS /var -> /private/var alias. Only model responses are scripted.
#[tokio::test]
async fn readonly_task_result_accepts_existing_external_source_files() {
    let dir = tmp_dir("readonly-source-files");
    let cwd = dir.join("checkout");
    let inputs = dir.join("inputs");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&inputs).unwrap();
    let source = inputs.join("evidence.txt");
    std::fs::write(&source, "actual source evidence\n").unwrap();
    let result = source_audit_result(&[
        source.display().to_string(),
        "../inputs/evidence.txt".into(),
    ]);
    let p = Arc::new(ScriptedProvider::new(vec![
        task_call(
            r#"{"prompt":"Inspect existing sources","read_only":true,"isolation":"none","result_format":"task_result"}"#,
        ),
        reply(&result),
        // If admission is wrong, the one permitted contract repair repeats the
        // same valid evidence. This ensures RED diagnoses the path rule itself.
        reply(&result),
        final_reply(),
    ]));
    let mut agent = agent_at(&cwd, &dir, p.clone());
    drive(&mut agent, "audit external project sources")
        .await
        .unwrap();
    let receipt = parent_task_receipt(&agent);
    assert_eq!(receipt["status"], "completed", "{receipt}");
    assert_eq!(
        p.calls(),
        3,
        "a valid source audit needs no contract repair"
    );
    assert_eq!(
        std::fs::read_to_string(source).unwrap(),
        "actual source evidence\n"
    );
    drop(agent);
    std::fs::remove_dir_all(dir).unwrap();
}

async fn collect_source_audit(
    cwd: &Path,
    log_dir: &Path,
    result: &str,
    read_only: bool,
    isolated: bool,
    yolo: bool,
) -> serde_json::Value {
    let args = serde_json::json!({
        "prompt": "Inspect existing sources", "read_only": read_only,
        "isolation": if isolated { "worktree" } else { "none" },
        "result_format": "task_result"
    });
    let p = Arc::new(ScriptedProvider::new(vec![
        task_call(&args.to_string()),
        reply(result),
        reply(result),
        final_reply(),
    ]));
    let mut agent = agent_at(cwd, log_dir, p);
    agent.set_yolo(yolo);
    drive(&mut agent, "collect the source audit").await.unwrap();
    parent_task_receipt(&agent)
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_task_result_checks_resolved_source_type_and_read_permission() {
    let dir = tmp_dir("readonly-source-boundaries");
    let cwd = dir.join("checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("evidence.txt");
    std::fs::write(&source, "source evidence\n").unwrap();
    let link = cwd.join("readable-link.txt");
    std::os::unix::fs::symlink(&source, &link).unwrap();
    let dangling = cwd.join("dangling-link.txt");
    std::os::unix::fs::symlink(dir.join("missing.txt"), &dangling).unwrap();
    for (path, expected) in [
        (&link, "completed"),
        (&dir, "failed"),
        (&dir.join("missing.txt"), "failed"),
        (&dangling, "failed"),
    ] {
        let result = source_audit_result(&[path.display().to_string()]);
        let receipt = collect_source_audit(&cwd, &dir, &result, true, false, false).await;
        assert_eq!(receipt["status"], expected, "{path:?}: {receipt}");
    }

    // This is our dummy fixture, never an existing credential. Default Read
    // policy must still block its final target even through an in-workspace link.
    let secret_dir = PathBuf::from(std::env::var_os("HOME").expect("test HOME"))
        .join(".ssh")
        .join(format!(
            "modu-source-audit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
    struct RemoveFixture(PathBuf);
    impl Drop for RemoveFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    std::fs::create_dir_all(secret_dir.parent().unwrap()).unwrap();
    std::fs::create_dir(&secret_dir).unwrap();
    let _cleanup = RemoveFixture(secret_dir.clone());
    let secret = secret_dir.join("dummy-evidence.txt");
    std::fs::write(&secret, "dummy fixture; no credentials\n").unwrap();
    let secret_link = cwd.join("restricted-link.txt");
    std::os::unix::fs::symlink(&secret, &secret_link).unwrap();
    for path in [&secret, &secret_link] {
        let result = source_audit_result(&[path.display().to_string()]);
        let receipt = collect_source_audit(&cwd, &dir, &result, true, false, false).await;
        assert_eq!(receipt["status"], "failed", "{receipt}");
        assert!(
            receipt["output"].as_str().unwrap().contains("permission"),
            "{receipt}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn readonly_source_exception_does_not_authorize_writers_or_isolated_tasks() {
    let dir = tmp_dir("readonly-writer-boundary");
    let cwd = dir.join("checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("evidence.txt");
    std::fs::write(&source, "source evidence\n").unwrap();
    let result = source_audit_result(&[source.display().to_string()]);
    // YOLO grants tool permissions but must not grant output ownership.
    let receipt = collect_source_audit(&cwd, &dir, &result, false, false, true).await;
    assert_eq!(receipt["status"], "failed", "{receipt}");
    assert!(receipt["output"].as_str().unwrap().contains("output scope"));

    let isolated_repo = repo("readonly-source-isolated");
    let receipt = collect_source_audit(&isolated_repo, &dir, &result, true, true, true).await;
    assert_eq!(receipt["status"], "failed", "{receipt}");
    assert!(receipt["output"].as_str().unwrap().contains("output scope"));
    assert_eq!(
        std::fs::read_to_string(source).unwrap(),
        "source evidence\n"
    );
    std::fs::remove_dir_all(isolated_repo).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn readonly_source_citations_do_not_bypass_completion_evidence_guards() {
    let dir = tmp_dir("readonly-evidence-guards");
    let cwd = dir.join("checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("evidence.txt");
    std::fs::write(&source, "source evidence\n").unwrap();
    let base: serde_json::Value =
        serde_json::from_str(&source_audit_result(&[source.display().to_string()])).unwrap();
    for (key, value, reason) in [
        (
            "artifacts",
            serde_json::json!(["invented-artifact"]),
            "unknown artifact",
        ),
        (
            "verification",
            serde_json::json!([{"id": "a".repeat(64), "input_version": "a".repeat(64)}]),
            "unknown or unsuccessful verification",
        ),
        (
            "unfinished",
            serde_json::json!(["quantity review still incomplete"]),
            "unfinished work",
        ),
    ] {
        let mut result = base.clone();
        result[key] = value;
        let receipt =
            collect_source_audit(&cwd, &dir, &result.to_string(), true, false, false).await;
        assert_eq!(receipt["status"], "failed", "{receipt}");
        assert!(
            receipt["output"].as_str().unwrap().contains(reason),
            "{receipt}"
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn readonly_source_citations_survive_task_reuse_and_workflow_dispatch() {
    let dir = tmp_dir("readonly-source-callers");
    let cwd = dir.join("checkout");
    std::fs::create_dir_all(&cwd).unwrap();
    let source = dir.join("evidence.txt");
    std::fs::write(&source, "source evidence\n").unwrap();
    let result = source_audit_result(&[source.display().to_string()]);
    let p = Arc::new(ScriptedProvider::new(vec![
        task_call(
            r#"{"prompt":"first audit","read_only":true,"isolation":"none","result_format":"task_result"}"#,
        ),
        reply(&result),
        // Omission must inherit the actual read-only profile of the reused child.
        task_call(
            r#"{"prompt":"followup audit","reuse_agent_id":1,"result_format":"task_result"}"#,
        ),
        reply(&result),
        final_reply(),
    ]));
    let mut agent = agent_at(&cwd, &dir, p.clone());
    drive(&mut agent, "audit twice using the same child")
        .await
        .unwrap();
    let receipt = parent_task_receipt(&agent);
    assert_eq!(receipt["status"], "completed", "{receipt}");
    assert_eq!(receipt["agent_id"], 1);
    assert_eq!(receipt["revision"], 2);
    assert_eq!(p.calls(), 5);
    drop(agent);

    let phases = serde_json::json!([{"title":"review", "tasks":[{
        "prompt":"independent source audit", "read_only":true,
        "isolation":"none", "result_format":"task_result"
    }]}]);
    let p = Arc::new(ScriptedProvider::new(vec![
        workflow_call("source-review", &phases.to_string()),
        reply(&result),
        final_reply(),
    ]));
    let mut agent = agent_at(&cwd, &dir, p.clone());
    drive(&mut agent, "run an independent review workflow")
        .await
        .unwrap();
    assert!(
        p.saw("Completed"),
        "workflow did not collect a completed audit"
    );
    assert!(
        !p.saw("Subagent failed"),
        "workflow rejected readable sources"
    );
    assert_eq!(p.calls(), 3);
    drop(agent);
    std::fs::remove_dir_all(dir).unwrap();
}

/// With `isolation: worktree`, the path the subagent is told to edit must
/// land in a separate checkout.
///
/// This tests the **whole dispatch**: the task prompt must name a workspace
/// path that is neither the main repo nor missing. Drop either, and the
/// subagent edits along the main-repo path in the prompt — isolation becomes
/// theatre, and it does not even error.
#[tokio::test]
async fn an_isolated_task_gets_its_own_checkout_and_is_told_where_it_is() {
    let repo = repo("isolated");
    let log_dir = tmp_dir("wt-log");

    let p = Arc::new(ScriptedProvider::new(vec![
        task_call(r#"{"prompt":"改一下 README","isolation":"worktree"}"#),
        reply("edited"),
        final_reply(),
    ]));
    let mut agent = agent_at(&repo, &log_dir, Arc::clone(&p));
    drive(&mut agent, "dispatch an isolated task")
        .await
        .unwrap();

    // The prompt the subagent received must carry the worktree path
    let asked = p
        .ask_containing("Working directory for this task:")
        .expect("subagent prompt did not name the worktree path");
    let wt_path = asked
        .lines()
        .find_map(|l| l.strip_prefix("Working directory for this task: "))
        .expect("prompt has that sentence but no path")
        .trim()
        .to_string();
    let wt = PathBuf::from(&wt_path);

    assert_ne!(wt, repo, "worktree is the main repo, which is no isolation");
    assert!(
        wt.starts_with(repo.canonicalize().unwrap()),
        "worktree should sit inside the repo, got {wt_path}"
    );
    assert!(
        wt.join("README.md").exists(),
        "worktree has no checked-out content"
    );
    // The prompt says "do not touch the main repo" — a wrong path there is wasted ink
    assert!(
        asked.contains(&repo.canonicalize().unwrap().display().to_string()),
        "prompt did not name which directory must not be touched"
    );

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// Leaving `isolation` unset must behave exactly as before — no silent worktree.
#[tokio::test]
async fn an_ordinary_task_still_runs_in_the_main_working_tree() {
    let repo = repo("plain");
    let log_dir = tmp_dir("wt-log-plain");

    let p = Arc::new(ScriptedProvider::new(vec![
        task_call(r#"{"prompt":"改一下 README"}"#),
        reply("edited"),
        final_reply(),
    ]));
    let mut agent = agent_at(&repo, &log_dir, Arc::clone(&p));
    drive(&mut agent, "dispatch an ordinary task")
        .await
        .unwrap();

    assert!(
        p.ask_containing("Working directory for this task:")
            .is_none(),
        "opened a worktree without isolation: the subagent would work in an unexpected directory"
    );
    assert!(
        !repo.join(modu_tools::WORKTREE_DIR).exists(),
        "no isolation was requested, yet a worktree directory was left in the repo"
    );

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// 孙子代理的标记行必须回到**主会话那条流**上，而且带着它爹的编号。
///
/// 前端把树画成 `1-1-1` 全靠这一行里的两个字段：层级画缩进，父决定归属。孙子那行
/// 要是只走子代理自己的通道（`SA` 那条），前端根本看不见它，三层同屏就永远只是
/// 三行平级记录——而"谁是谁的孩子"恰恰只在第 2 层以下才看得出来。
#[tokio::test]
async fn a_nested_subagent_reports_its_parent_on_the_root_stream() {
    let dir = tmp_dir("nested-marker");
    let p = Arc::new(ScriptedProvider::new(vec![
        // 主会话派子代理
        task_call(r#"{"prompt":"child work"}"#),
        // 子代理再派孙子
        task_call(r#"{"prompt":"grandchild work"}"#),
        reply("gc done"),
        reply("child done"),
        final_reply(),
    ]));
    let mut agent = agent_with(&dir, Arc::clone(&p));
    let events = Arc::new(Mutex::new(String::new()));
    let copied = Arc::clone(&events);
    agent.set_progress_reporter(Arc::new(move |text| copied.lock().unwrap().push_str(text)));
    drive(&mut agent, "派一个子代理").await.unwrap();

    let events = events.lock().unwrap();
    assert!(
        events.contains("[subagent #1 started d1 | child work]"),
        "{events}"
    );
    assert!(
        events.contains("[subagent #2 started d2 p1 | grandchild work]"),
        "{events}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An unrecognized isolation value must error, not silently mean "no isolation".
#[tokio::test]
async fn an_unrecognized_isolation_value_is_refused_rather_than_ignored() {
    let repo = repo("bad-iso");
    let log_dir = tmp_dir("wt-log-bad");

    let p = Arc::new(ScriptedProvider::new(vec![
        task_call(r#"{"prompt":"改一下","isolation":"sandbox"}"#),
        final_reply(),
    ]));
    let mut agent = agent_at(&repo, &log_dir, Arc::clone(&p));
    drive(&mut agent, "dispatch a task with a bad parameter")
        .await
        .unwrap();

    // The subagent must not be dispatched — a bad parameter is stopped on the parent
    assert_eq!(
        p.calls(),
        2,
        "an invalid parameter must not actually spawn a subagent"
    );
    assert!(
        !repo.join(modu_tools::WORKTREE_DIR).exists(),
        "parameter was invalid, yet a worktree was still opened"
    );

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// Two concurrent tasks in the same phase each get their own worktree.
///
/// This is the problem isolation actually solves: in-phase tasks run
/// **concurrently**; sharing one checkout means the later write overwrites
/// the earlier — and neither side errors, one lane's conclusion just
/// vanishes.
#[tokio::test]
async fn tasks_in_the_same_phase_do_not_share_a_working_tree() {
    let repo = repo("phase-iso");
    let log_dir = tmp_dir("wt-log-phase");

    let phases = r#"[
      {"title":"parallel-rewrite","tasks":[
        {"prompt":"给甲模块加日志","isolation":"worktree"},
        {"prompt":"给乙模块加日志","isolation":"worktree"}
      ]}
    ]"#;
    let p = Arc::new(ScriptedProvider::new(vec![
        workflow_call("parallel-rewrite", phases),
        reply("A done"),
        reply("B done"),
        final_reply(),
    ]));
    let mut agent = agent_at(&repo, &log_dir, Arc::clone(&p));
    drive(&mut agent, "run that workflow").await.unwrap();

    // The prompts each lane received must name **two different** worktree dirs
    let workspaces: Vec<String> = p
        .all_asks()
        .into_iter()
        .filter_map(|a| {
            a.lines()
                .find_map(|l| l.strip_prefix("Working directory for this task: "))
                .map(|s| s.trim().to_string())
        })
        .collect();
    assert_eq!(
        workspaces.len(),
        2,
        "both tasks should be told a worktree, got {workspaces:?}"
    );
    assert_ne!(
        workspaces[0], workspaces[1],
        "two concurrent tasks got the same worktree, which is no isolation"
    );
    for w in &workspaces {
        assert!(
            PathBuf::from(w).join("README.md").exists(),
            "{w} has no checked-out content"
        );
    }

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&log_dir);
}

/// A bad isolation value in the outline must name **which phase, which task**.
///
/// A workflow may have dozens of tasks; saying only "bad parameter" makes
/// the model guess — and it will most likely re-send the whole outline with
/// the same mistake still in it.
#[tokio::test]
async fn a_bad_isolation_in_a_phase_names_the_offending_task() {
    let repo = repo("phase-bad");
    let log_dir = tmp_dir("wt-log-bad-phase");

    let phases = r#"[
      {"title":"phase-A","tasks":[{"prompt":"a"},{"prompt":"b","isolation":"docker"}]}
    ]"#;
    let p = Arc::new(ScriptedProvider::new(vec![
        workflow_call("bad-outline", phases),
        final_reply(),
    ]));
    let mut agent = agent_at(&repo, &log_dir, Arc::clone(&p));
    drive(&mut agent, "run").await.unwrap();

    assert!(
        p.saw("unrecognised isolation value"),
        "a bad parameter must hand the reason back to the model, otherwise it will re-send the same thing"
    );
    assert!(
        p.saw("phase 1 task 2"),
        "error did not name which task — a workflow may have dozens of tasks, saying only 'bad parameter' makes it guess"
    );
    assert!(
        !repo.join(modu_tools::WORKTREE_DIR).exists(),
        "the whole outline should be refused before it starts; no worktree should be left"
    );

    let _ = std::fs::remove_dir_all(&repo);
    let _ = std::fs::remove_dir_all(&log_dir);
}

// ── Per-task timeout ──

/// A stuck task must be **cut off and reported**, not hang the whole phase
/// indefinitely.
///
/// Phases are barriers, so one stuck task stops every later phase; the user
/// sees "it ran a long time with no output", indistinguishable from "it is
/// still digging productively".
#[tokio::test]
async fn a_stuck_task_is_cut_off_instead_of_hanging_the_phase() {
    let dir = tmp_dir("task-timeout");
    // 1s is short enough for a fast test; inject rather than mutate env vars
    // so parallel cases do not affect each other
    let cfg = config_with(&[("MODU_TASK_TIMEOUT_SECS", "1")]);

    let provider = Arc::new(ScriptedProvider::hanging_only(
        // Call 0 is the parent issuing the workflow; call 1 is the subagent
        // — it hangs; call 2 is the parent wrap-up, which must answer
        // normally or the test never finishes
        vec![workflow_call("stuck", ONE_PHASE_TASK), reply("done")],
        1,
    ));
    let mut agent = agent_at_with_config(&dir, &dir, cfg, provider.clone());

    let started = std::time::Instant::now();
    let _ = drive(&mut agent, "start").await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(30),
        "phase was not cut off, ran for {elapsed:?}"
    );
    // Timeout must go back as **output**, so later phases know this lane has no conclusion
    let whole = provider.whole(0);
    assert!(
        whole.contains("timed out") || provider.saw("timed out"),
        "timeout was not reported back"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// After a stuck task is cut off, its concurrency slot must be **returned**.
///
/// This pins the cancel path: `tokio::time::timeout` dropping the future
/// means none of `run_one_task`'s tail runs — a manual `release_child` then
/// never runs. After `max_concurrent` leaks, the session can never spawn
/// another subagent, and the symptom is just "no response", far from the
/// real cause.
#[tokio::test]
async fn a_cancelled_task_returns_its_concurrency_slot() {
    let dir = tmp_dir("slot-guard");
    let cfg = config_with(&[("MODU_TASK_TIMEOUT_SECS", "1")]);
    let provider = Arc::new(ScriptedProvider::hanging_only(
        vec![workflow_call("stuck", ONE_PHASE_TASK), reply("done")],
        1,
    ));
    let mut agent = agent_at_with_config(&dir, &dir, cfg, provider);

    let _ = drive(&mut agent, "start").await;

    assert_eq!(
        agent.active_children(),
        0,
        "cancelled task did not return its slot — after max_concurrent leaks, no more subagents spawn"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Sibling results in one phase must all reach the next phase and the parent.
/// A HashMap keyed by phase title would overwrite; a Vec in task order must not.
#[tokio::test]
async fn sibling_reports_in_a_phase_do_not_overwrite_each_other() {
    let dir = tmp_dir("siblings");
    let phases = r#"[
      {"title":"probe","tasks":[{"prompt":"probe-A"},{"prompt":"probe-B"}]},
      {"title":"merge","tasks":[{"prompt":"merge-them"}]}
    ]"#;
    let p = Arc::new(ScriptedProvider::new(vec![
        workflow_call("siblings", phases),
        reply("UNIQUE_ALPHA_RESULT"),
        reply("UNIQUE_BETA_RESULT"),
        reply("merged"),
        final_reply(),
    ]));
    let mut agent = agent_with(&dir, Arc::clone(&p));
    drive(&mut agent, "run it").await.unwrap();

    assert!(p.dispatched("merge-them"), "second phase must run");
    let merge_ask = p
        .ask_containing("merge-them")
        .expect("merge task prompt missing");
    assert!(
        merge_ask.contains("UNIQUE_ALPHA_RESULT"),
        "sibling A missing from handoff: {merge_ask}"
    );
    assert!(
        merge_ask.contains("UNIQUE_BETA_RESULT"),
        "sibling B missing from handoff: {merge_ask}"
    );
    assert!(
        p.saw("UNIQUE_ALPHA_RESULT") && p.saw("UNIQUE_BETA_RESULT"),
        "parent must see both sibling reports"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
