//! **Wiring** check for file snapshots: after the agent runs, files it
//! changed can actually be rolled back.
//!
//! # Why this has to be end-to-end
//!
//! Correctness of the snapshot store itself is unit-tested in `modu-tools`.
//! The question here is a different one, and it is the only way this whole
//! thing fails: **was the store actually hung on**.
//!
//! A correct snapshot implementation that is never attached to
//! `ToolContext` behaves identically to having none at all — every test
//! still succeeds, until the moment someone actually needs a restore and
//! finds nothing was recorded. That is also the easiest miss: skip those
//! few lines in `enable_log` and every other test stays green.
//!
//! So this file walks the full chain: `Agent::send` → model asks to write
//! a file → tool runs → restore from the store.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use modu_cli::{Agent, Config, SessionHeader, SessionLog};
use modu_provider::client::ClientError;
use modu_provider::{ChatRequest, EventStream, Protocol, Provider, StreamEvent, Usage};

/// Scripted fake provider; records every request.
struct Scripted {
    replies: Mutex<VecDeque<Vec<StreamEvent>>>,
    calls: AtomicUsize,
}

impl Scripted {
    fn new(replies: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            calls: AtomicUsize::new(0),
        }
    }
}

impl Provider for Scripted {
    fn stream<'a>(
        &'a self,
        _req: &'a ChatRequest,
        _protocol: Protocol,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<EventStream, ClientError>> + Send + 'a>,
    > {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let reply = self.replies.lock().expect("lock poisoned").pop_front();
        Box::pin(async move {
            match reply {
                Some(r) => {
                    let s: EventStream = Box::pin(futures::stream::iter(r.into_iter().map(Ok)));
                    Ok(s)
                }
                None => Err(ClientError::Parse(format!(
                    "script has no answer for call {}",
                    n + 1
                ))),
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

/// One assistant turn: a single call to the given tool.
fn tool_call(id: &str, name: &str, args: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUseStart {
            id: id.into(),
            name: name.into(),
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

fn config() -> Config {
    Config::from_lookup(|k| match k {
        "MODU_API_KEY" => Some("test-key".into()),
        // Unrecognized endpoint: protocol is OpenAI, cache tier is off —
        // this test is unrelated to cache and must not turn it on as a side effect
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
        "modu-undo-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Split working directory from session directory: the snapshot store hangs
/// under the **session directory**; mixing them makes "what appeared in the
/// working tree" hard to judge.
fn agent_with(cwd: &Path, log_dir: &Path, provider: Arc<Scripted>) -> Agent {
    agent_with_id(cwd, log_dir, "undo-test", provider)
}

/// Same as [`agent_with`], but with an explicit session id.
///
/// The snapshot store is keyed by **session id** (see
/// `SessionLog::session_dir`), so tests about "do two sessions leak into
/// each other" must give them different ids — two calls with the same id
/// are the same session in Modu's own identity model.
fn agent_with_id(cwd: &Path, log_dir: &Path, id: &str, provider: Arc<Scripted>) -> Agent {
    let mut agent = Agent::with_provider(config(), cwd.to_path_buf(), provider).unwrap();
    agent.enable_log(
        SessionLog::open(log_dir, SessionHeader::new(id, "/tmp", "m", "openai")).unwrap(),
    );
    agent
}

async fn drive(agent: &mut Agent, text: &str) {
    let mut sink = String::new();
    let _ = agent.send(text, &mut |t: &str| sink.push_str(t)).await;
}

/// Happy path: the model overwrites a file, the snapshot rolls it back.
#[tokio::test]
async fn a_file_the_agent_overwrote_can_be_restored() {
    let cwd = tmp_dir("overwrite-cwd");
    let logs = tmp_dir("overwrite-log");
    let target = cwd.join("important.txt");
    std::fs::write(&target, "a night of careful work\n").unwrap();

    let provider = Arc::new(Scripted::new(vec![
        tool_call(
            "w1",
            "Write",
            &serde_json::json!({ "path": "important.txt", "content": "overwritten\n" }).to_string(),
        ),
        reply("edited"),
    ]));
    let mut agent = agent_with(&cwd, &logs, provider);

    // The wiring itself: a live session should have a store
    assert!(
        agent.checkpoints().is_some(),
        "enable_log should hang a snapshot store"
    );
    drive(&mut agent, "change this file to…").await;

    // Premise: the file was actually changed — otherwise the restore below may pass vacuously
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "overwritten\n");

    let cp = agent.checkpoints().expect("just asserted it exists");
    let restored = cp.restore_latest(&target).expect("restore should succeed");
    assert!(
        matches!(restored, modu_tools::Restored::Content(_)),
        "{restored:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "a night of careful work\n",
        "restored content is not what was there before the edit"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&logs);
}

/// A file a subagent changed can also be rolled back from the parent —
/// they share one store.
///
/// This pins the `ctx.clone()` in `make_child`: `ToolContext` holds
/// `Arc<Checkpoints>`, so clone is sharing. If someone later makes each
/// child its own store, the symptom is "work the subagent did cannot be
/// undone" — and the subagent is exactly the lane that changes the most
/// and most needs a safety net.
#[tokio::test]
async fn a_subagents_change_is_recorded_in_the_parents_store() {
    let cwd = tmp_dir("child-cwd");
    let logs = tmp_dir("child-log");
    let target = cwd.join("shared.txt");
    std::fs::write(&target, "original content\n").unwrap();

    let provider = Arc::new(Scripted::new(vec![
        // Parent dispatches a subagent
        tool_call(
            "t1",
            "Task",
            &serde_json::json!({ "prompt": "把 shared.txt 改掉" }).to_string(),
        ),
        // The subagent's own turn: write the file directly
        tool_call(
            "w1",
            "Write",
            &serde_json::json!({ "path": "shared.txt", "content": "written by the subagent\n" })
                .to_string(),
        ),
        reply("edited"),
        // Parent wrap-up
        reply("subagent says it is done"),
    ]));
    let mut agent = agent_with(&cwd, &logs, provider);
    drive(&mut agent, "have the subagent change shared.txt").await;

    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "written by the subagent\n",
        "premise failed: the subagent did not change the file"
    );

    let cp = agent
        .checkpoints()
        .expect("parent session should have a store");
    let recorded: Vec<PathBuf> = cp.list().into_iter().map(|r| r.path).collect();
    assert!(
        recorded.iter().any(|p| p.ends_with("shared.txt")),
        "subagent change did not enter the parent store: {recorded:?}"
    );
    cp.restore_latest(&target).unwrap();
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "original content\n"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&logs);
}

/// Two sessions sharing a log directory must not share snapshots.
///
/// This pins a real bug: the snapshot store originally hung under the
/// **parent of the log file**, which is `~/.modu/sessions` — the one
/// directory every session shares. The symptom: open a new session, type
/// `/undo`, and the list is files **the previous session** changed; restore
/// would roll them back to another time.
///
/// Sharing the log directory is how we reproduce it, because that is what
/// happens under every normal configuration.
#[tokio::test]
async fn two_sessions_sharing_a_log_directory_do_not_share_snapshots() {
    let cwd = tmp_dir("iso-cwd");
    let logs = tmp_dir("iso-log");
    let target = cwd.join("f.txt");

    // First session changes the file
    std::fs::write(&target, "initial\n").unwrap();
    let provider = Arc::new(Scripted::new(vec![
        tool_call(
            "w1",
            "Write",
            &serde_json::json!({ "path": "f.txt", "content": "changed by session one\n" })
                .to_string(),
        ),
        reply("ok"),
    ]));
    let mut first = agent_with_id(&cwd, &logs, "session-1", provider);
    drive(&mut first, "change it").await;
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "changed by session one\n"
    );
    assert_eq!(first.checkpoints().unwrap().list().len(), 1);

    // Second session, **same log directory**, has done nothing yet
    let provider2 = Arc::new(Scripted::new(vec![reply("ok")]));
    let second = agent_with_id(&cwd, &logs, "session-2", provider2);
    let cp2 = second
        .checkpoints()
        .expect("the second session should also have a store");
    assert!(
        cp2.list().is_empty(),
        "a new session saw the previous session's snapshots: {:?}",
        cp2.list().into_iter().map(|r| r.path).collect::<Vec<_>>()
    );
    assert!(
        matches!(
            cp2.restore_latest(&target),
            Ok(modu_tools::Restored::NotRecorded)
        ),
        "a new session must not be able to restore a file the previous session changed"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&logs);
}

/// A change made by a subagent in an **isolated** worktree must also be
/// roll-back-able from the parent.
///
/// This fills a real gap: `run_one_task` takes the "swap working directory"
/// branch for `isolation: "worktree"` tasks, and that branch **rebuilds**
/// `ToolContext` (`build_tool_context`) without a snapshot store.
///
/// The fallout is especially bad: worktree isolation is exactly the
/// "agent will freely edit files" scene — the place that most needs a
/// safety net is the place that lost it. The previous test covers
/// **non-isolated** subagents (via `self.ctx.clone()`), so it proved less
/// than the docs claimed.
#[tokio::test]
async fn an_isolated_subagents_change_is_recorded_in_the_parents_store() {
    let cwd = tmp_dir("wt-cwd");
    let logs = tmp_dir("wt-log");
    // Isolation opens a worktree, and a worktree needs a real git repo
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@example.com"],
        vec!["config", "user.name", "t"],
    ] {
        let _ = std::process::Command::new("git")
            .args(&args)
            .current_dir(&cwd)
            .output();
    }
    std::fs::write(cwd.join("a.txt"), "initial\n").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "-qm", "init"]] {
        let _ = std::process::Command::new("git")
            .args(&args)
            .current_dir(&cwd)
            .output();
    }

    let provider = Arc::new(Scripted::new(vec![
        // Parent dispatches an **isolated** task
        tool_call(
            "t1",
            "Task",
            &serde_json::json!({ "prompt": "改掉 a.txt", "isolation": "worktree" }).to_string(),
        ),
        // Subagent writes the file in its own checkout
        tool_call(
            "w1",
            "Write",
            &serde_json::json!({ "path": "a.txt", "content": "changed in the isolated tree\n" })
                .to_string(),
        ),
        reply("edited"),
        reply("subagent says it is done"),
    ]));
    let mut agent = agent_with(&cwd, &logs, provider);
    drive(&mut agent, "have the subagent change a.txt in isolation").await;

    // The key assertion: **the parent store must have this record**. The
    // file itself is unchanged in the main working tree (that is the
    // isolation), so looking only at the file would miss the bug — look at
    // the store
    let cp = agent
        .checkpoints()
        .expect("parent session should have a store");
    let recorded: Vec<PathBuf> = cp.list().into_iter().map(|r| r.path).collect();
    assert!(
        !recorded.is_empty(),
        "an isolated task wrote a file and left no snapshot — that branch rebuilt ToolContext without inheriting the store"
    );
    assert!(
        recorded.iter().any(|p| p.ends_with("a.txt")),
        "recorded paths do not include a.txt: {recorded:?}"
    );

    let _ = std::fs::remove_dir_all(&cwd);
    let _ = std::fs::remove_dir_all(&logs);
}

/// No session log means no store — and that must be **visible**, not silent.
#[tokio::test]
async fn a_session_without_a_log_has_no_store_at_all() {
    // Deliberately not "still record, just nowhere to put it": snapshots
    // bind to "this session"; with no session context, nobody will look up
    // what was recorded
    let cwd = tmp_dir("nolog");
    let provider = Arc::new(Scripted::new(vec![reply("ok")]));
    let agent = Agent::with_provider(config(), cwd.to_path_buf(), provider).unwrap();
    assert!(agent.checkpoints().is_none());
    let _ = std::fs::remove_dir_all(&cwd);
}
