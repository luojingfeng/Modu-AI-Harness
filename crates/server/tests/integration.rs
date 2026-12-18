//! End-to-end modu integration tests: real Unix socket round-trips.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Unique suffix for the socket path.
///
/// A counter rather than a timestamp: tests in the same process run
/// **concurrently**, and nanosecond timestamps can collide, so two tests fight
/// over the same socket — the classic "passes alone, flakes together" failure.
static SOCKET_SEQ: AtomicU64 = AtomicU64::new(0);

use modu_cli::Config;
use modu_protocol::{ApprovalChoice, Event, ModelProfileView, Op};
use modu_server::server::{read_event, write_op};
use modu_server::{State, serve};
use tokio::net::UnixStream;

/// Build a config that will not actually issue requests — these tests cover the IPC layer only.
fn test_config() -> Config {
    Config {
        base_url: "http://127.0.0.1:1".into(),
        api_key: "test-key".into(),
        model: "test-model".into(),
        protocol: modu_cli::Protocol::Anthropic,
        auth_mode: modu_cli::AuthMode::ApiKey,
        max_tokens: Some(64),
        context_window: 10_000,
        compaction: modu_core::CompactionPolicy::default(),
        compaction_latency: None,
        prewarm_parallel: false,
        cache: modu_cli::CachePolicy::Off,
        retry_max: 0,
        network_retry: modu_cli::NetworkRetry::disabled(),
        workflow_size: modu_core::WorkflowSize::default(),
        max_subagents: 200,
        root_subagents: 3,
        task_timeout: None,
        max_rounds: None,
        goal_token_budget: None,
        goal_limits: modu_cli::GoalLimits::default(),
        orchestrate: false,
        effort: modu_core::Effort::default(),
        responses_transport: modu_provider::ResponsesTransport::Sse,
        responses_verbosity: None,
        responses_parallel_tool_calls: true,
        responses_transport_override: None,
        responses_verbosity_override: None,
        responses_parallel_override: None,
        responses_async_mode: modu_cli::config::NativeAsyncMode::Auto,
        responses_steering_mode: modu_cli::config::NativeAsyncMode::Auto,
        responses_service_tier: None,
        cache_override: None,
        custom_headers: Vec::new(),
        session_affinity_header: None,
        review_policy: modu_cli::config::ReviewPolicy::OnMutation,
    }
}

struct Harness {
    path: PathBuf,
}

impl Harness {
    async fn start(max_concurrent: usize) -> Self {
        // pid + monotonic counter: concurrent tests never share a name
        let path = std::env::temp_dir().join(format!(
            "modu-test-{}-{}.sock",
            std::process::id(),
            SOCKET_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        // 模型档案也指到临时目录：这些测试会存档，而真的那份
        // `~/.modu/models.json` 里是开发机上的密钥。
        let state = Arc::new(
            State::new(test_config(), max_concurrent)
                .with_session_dir(path.with_extension("sessions"))
                .with_models_path(path.with_extension("models.json")),
        );
        let (_tx, rx) = tokio::sync::watch::channel(false);
        let p = path.clone();
        tokio::spawn(async move {
            let _ = serve(state, &p, rx).await;
        });

        // Wait for the server to finish bind
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Self { path }
    }

    async fn connect(&self) -> UnixStream {
        UnixStream::connect(&self.path)
            .await
            .expect("connect failed")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn create_session(stream: &mut UnixStream, cwd: &str) -> u64 {
    write_op(
        stream,
        &Op::CreateSession {
            cwd: cwd.to_string(),
            model: String::new(),
        },
    )
    .await
    .expect("send failed");
    match read_event(stream).await.expect("recv failed") {
        Event::SessionCreated { session } => {
            assert!(matches!(
                read_event(stream).await.expect("persistent session identity"),
                Event::SessionIdentity { session: got, id } if got == session && !id.is_empty()
            ));
            assert_eq!(
                read_event(stream).await.expect("initial permission state"),
                Event::YoloSet {
                    session,
                    enabled: false
                }
            );
            // 配额也是开会话时就报的：客户端要显示"后端真正在用的数"，不能靠默认值猜。
            assert!(
                matches!(
                    read_event(stream).await.expect("initial swarm limits"),
                    Event::SwarmLimits { session: got, .. } if got == session
                ),
                "the quota rides with the session"
            );
            session
        }
        other => panic!("expected SessionCreated, got {other:?}"),
    }
}

#[tokio::test]
async fn creates_a_session_and_reports_its_id() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let id = create_session(&mut s, "/tmp").await;
    assert!(id > 0, "session id should be greater than 0");
}

#[tokio::test]
async fn ids_are_distinct_across_sessions() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let a = create_session(&mut s, "/tmp/a").await;
    let b = create_session(&mut s, "/tmp/b").await;
    assert_ne!(a, b);
}

#[tokio::test]
async fn closing_a_session_releases_it() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let id = create_session(&mut s, "/tmp").await;

    write_op(&mut s, &Op::CloseSession { session: id })
        .await
        .unwrap();

    // Operating after close should report "does not exist"
    write_op(
        &mut s,
        &Op::GetWindow {
            session: id,
            from: 0,
            len: 10,
        },
    )
    .await
    .unwrap();
    match read_event(&mut s).await.unwrap() {
        Event::Error { message, .. } => {
            assert!(message.contains("does not exist"), "got: {message}")
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

#[tokio::test]
async fn closing_an_unknown_session_reports_an_error() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    write_op(&mut s, &Op::CloseSession { session: 9999 })
        .await
        .unwrap();
    assert!(matches!(
        read_event(&mut s).await.unwrap(),
        Event::Error { .. }
    ));
}

#[tokio::test]
async fn operations_on_unknown_sessions_error_instead_of_panicking() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    for op in [
        Op::SendMessage {
            session: 4242,
            text: "hi".into(),
        },
        Op::Interrupt { session: 4242 },
        Op::GetWindow {
            session: 4242,
            from: 0,
            len: 5,
        },
        Op::ListModels { session: 4242 },
        Op::UseModel {
            session: 4242,
            name: "work".into(),
        },
        // 这一条身上带着密钥，`{op:?}` 会把它打出来——`ModelProfileView` 的 `Debug`
        // 是手写的，只印 `<redacted>`。
        Op::SaveModel {
            session: 4242,
            profile: ModelProfileView {
                name: "work".into(),
                base_url: "https://example.invalid".into(),
                api_key: "placeholder-must-not-appear".into(),
                model: "m".into(),
                protocol: "anthropic".into(),
                context_window: 1000,
                auth_mode: "api_key".into(),
            },
        },
    ] {
        write_op(&mut s, &op).await.unwrap();
        assert!(
            matches!(read_event(&mut s).await.unwrap(), Event::Error { .. }),
            "{op:?} should report an error"
        );
    }
}

#[tokio::test]
async fn a_model_profile_saved_over_the_socket_comes_back_in_use() {
    // 整条线走一遍：TUI 那一侧能做的只有"发一条 op、等一条事件"，所以这条用例就是
    // `/model setup` 的端到端证据——写盘、换端点、回报"现在在用哪个"。
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let id = create_session(&mut s, "/tmp").await;

    write_op(
        &mut s,
        &Op::SaveModel {
            session: id,
            profile: ModelProfileView {
                name: "work".into(),
                base_url: "https://api.deepseek.com/anthropic".into(),
                api_key: "placeholder-over-the-wire".into(),
                model: "deepseek-flash".into(),
                protocol: "anthropic".into(),
                context_window: 670_000,
                auth_mode: "api_key".into(),
            },
        },
    )
    .await
    .unwrap();
    match read_event(&mut s).await.unwrap() {
        Event::ModelInUse { row, .. } => {
            assert_eq!(row.name, "work");
            assert!(row.ready && row.active, "存下来并且立刻在用");
        }
        other => panic!("expected ModelInUse, got {other:?}"),
    }
    // 同一条回答的第二条：窗口跟着档走，水线不该等到下一轮才更新。
    match read_event(&mut s).await.unwrap() {
        Event::ContextUsage { window, .. } => assert_eq!(window, 670_000),
        other => panic!("expected ContextUsage, got {other:?}"),
    }

    // 再问一次清单：它就在里面，而且标着"在用"。
    write_op(&mut s, &Op::ListModels { session: id })
        .await
        .unwrap();
    match read_event(&mut s).await.unwrap() {
        Event::ModelsListed { rows, .. } => {
            let row = rows
                .iter()
                .find(|r| r.name == "work")
                .expect("the profile we just saved");
            assert!(row.active);
            assert!(!row.ready || row.model == "deepseek-flash");
        }
        other => panic!("expected ModelsListed, got {other:?}"),
    }

    // 切到另一个档：名字认不出来时回一句真话。
    write_op(
        &mut s,
        &Op::UseModel {
            session: id,
            name: "nope".into(),
        },
    )
    .await
    .unwrap();
    match read_event(&mut s).await.unwrap() {
        Event::Error { message, .. } => assert!(message.contains("nope"), "{message}"),
        other => panic!("expected an error, got {other:?}"),
    }

    // 文件真的落在**测试指定的**那份路径上（不是开发机上的 ~/.modu/models.json），
    // 而且是 0600。
    let models = h.path.with_extension("models.json");
    let written = std::fs::read_to_string(&models).expect("the store was written");
    assert!(written.contains("work"), "{written}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&models).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "这份文件里有密钥");
    }
    let _ = std::fs::remove_file(&models);
}

#[tokio::test]
async fn window_of_a_fresh_session_is_empty() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let id = create_session(&mut s, "/tmp").await;

    write_op(
        &mut s,
        &Op::GetWindow {
            session: id,
            from: 0,
            len: 10,
        },
    )
    .await
    .unwrap();
    match read_event(&mut s).await.unwrap() {
        Event::Window { turns, from, .. } => {
            assert!(turns.is_empty(), "a new session should have no turns");
            assert_eq!(from, 0);
        }
        other => panic!("expected Window, got {other:?}"),
    }
}

#[tokio::test]
async fn many_sessions_coexist_on_one_modu() {
    // Core claim of high concurrency: one server carries many sessions
    let h = Harness::start(1000).await;
    let mut s = h.connect().await;

    let mut ids = Vec::new();
    for i in 0..50 {
        ids.push(create_session(&mut s, &format!("/tmp/dir{i}")).await);
    }

    // Ids must be unique, and each must close independently
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "duplicate session ids");

    for id in ids {
        write_op(&mut s, &Op::CloseSession { session: id })
            .await
            .unwrap();
    }
    // After all are closed, any of them should report not found
    write_op(
        &mut s,
        &Op::GetWindow {
            session: 1,
            from: 0,
            len: 1,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_event(&mut s).await.unwrap(),
        Event::Error { .. }
    ));
}

#[tokio::test]
async fn closed_ids_are_reusable_by_later_sessions() {
    // In a long-running modu the slot table must be sized by concurrency,
    // not historical total.
    let h = Harness::start(10).await;
    let mut s = h.connect().await;

    let first = create_session(&mut s, "/tmp").await;
    write_op(&mut s, &Op::CloseSession { session: first })
        .await
        .unwrap();
    let second = create_session(&mut s, "/tmp").await;
    assert_eq!(second, first, "a recycled id should be reused");
}

#[tokio::test]
async fn a_client_can_disconnect_without_disturbing_others() {
    let h = Harness::start(100).await;

    let mut a = h.connect().await;
    let id = create_session(&mut a, "/tmp").await;

    // Another client connects, operates, disconnects
    {
        let mut b = h.connect().await;
        write_op(
            &mut b,
            &Op::GetWindow {
                session: id,
                from: 0,
                len: 5,
            },
        )
        .await
        .unwrap();
        let _ = read_event(&mut b).await.unwrap();
    }

    // The first client still works
    write_op(
        &mut a,
        &Op::GetWindow {
            session: id,
            from: 0,
            len: 5,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        read_event(&mut a).await.unwrap(),
        Event::Window { .. }
    ));
}

#[tokio::test]
async fn malformed_frames_do_not_kill_the_connection_loop() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;

    // Send a frame whose length is legal but whose contents are not a valid Op
    use modu_protocol::{FrameKind, encode_frame};
    use tokio::io::AsyncWriteExt;
    let bad = encode_frame(FrameKind::Op, b"this is not postcard").unwrap();
    s.write_all(&bad).await.unwrap();

    match read_event(&mut s).await.unwrap() {
        Event::Error { message, .. } => {
            assert!(message.contains("cannot parse"), "got: {message}")
        }
        other => panic!("expected a parse error, got {other:?}"),
    }

    // The connection is still usable
    let id = create_session(&mut s, "/tmp").await;
    assert!(id > 0);
}

// ── Concurrency slots ──
//
// A slot is a resource occupied while "the session is thinking" and must be
// returned when the turn ends. `Registry::set_phase` only counts the
// inactive → active transition (otherwise the same session would occupy a
// slot every turn), so **release is entirely the caller's job**: miss it,
// and every session that has run at least one turn permanently occupies a
// slot. After 100 the server refuses every new turn, and the only recovery
// is Interrupt / CloseSession one by one.

/// Run one full turn and wait for the turn's terminal event.
async fn run_one_turn(stream: &mut UnixStream, session: u64) {
    write_op(
        stream,
        &Op::SendMessage {
            session,
            text: "hello".into(),
        },
    )
    .await
    .expect("send failed");
    loop {
        match read_event(stream).await.expect("recv failed") {
            // The config points at an address that will not connect, so this
            // is usually Error — success vs failure does not matter: in both
            // cases the turn has ended and the slot must be returned
            Event::TurnComplete { .. } | Event::TurnFailed { .. } | Event::Error { .. } => break,
            Event::Delta { .. } => continue,
            _ => continue,
        }
    }
}

#[tokio::test]
async fn a_finished_turn_gives_its_concurrency_slot_back() {
    // Concurrency limit set to 1: if the first turn does not return the slot,
    // the second turn is refused
    let h = Harness::start(1).await;
    let mut s = h.connect().await;

    let first = create_session(&mut s, "/tmp/first").await;
    run_one_turn(&mut s, first).await;

    // Run one more turn on a **new session** — if the slot was not returned,
    // this step gets `concurrent session limit 1 reached`
    let second = create_session(&mut s, "/tmp/second").await;
    write_op(
        &mut s,
        &Op::SendMessage {
            session: second,
            text: "hello".into(),
        },
    )
    .await
    .unwrap();
    loop {
        match read_event(&mut s).await.unwrap() {
            Event::Error { message, .. } => {
                assert!(
                    !message.contains("limit"),
                    "slot was not returned: {message}"
                );
                break;
            }
            Event::TurnComplete { .. } | Event::TurnFailed { .. } | Event::Delta { .. } => break,
            _ => continue,
        }
    }
}

#[tokio::test]
async fn many_finished_turns_do_not_exhaust_the_slots() {
    // Limit 3, but 8 sessions in sequence: only actually returning the slot
    // every turn can finish. Each Ctrl-T in the TUI is a new session; this
    // path is ordinary.
    let h = Harness::start(3).await;
    let mut s = h.connect().await;

    for i in 0..8 {
        let id = create_session(&mut s, &format!("/tmp/turn{i}")).await;
        write_op(
            &mut s,
            &Op::SendMessage {
                session: id,
                text: "hello".into(),
            },
        )
        .await
        .unwrap();
        loop {
            match read_event(&mut s).await.unwrap() {
                Event::Error { message, .. } => {
                    assert!(
                        !message.contains("limit"),
                        "turn {i} was refused by the concurrency limit — slots are leaking: {message}"
                    );
                    break;
                }
                Event::TurnComplete { .. } | Event::TurnFailed { .. } => break,
                _ => continue,
            }
        }
    }
}

// ── Socket lifetime ──

#[tokio::test]
async fn a_second_modu_on_a_live_socket_is_refused() {
    // Unconditional unlink-then-bind would let a later modu steal the
    // earlier one's **live** socket: the old process and old connections still
    // exist, but every new connection lands on the new modu, so the old
    // modu's sessions "do not exist" for new clients. Probe liveness and refuse.
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    // Create a session on the original modu first; it must survive the attempt below
    let original = create_session(&mut s, "/tmp/original").await;

    let state = Arc::new(
        State::new(test_config(), 100)
            .with_session_dir(std::env::temp_dir().join(modu_cli::persist::new_session_id())),
    );
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let p = h.path.clone();
    let second = tokio::spawn(async move { serve(state, &p, rx).await });

    // Two outcomes: refused immediately (correct), or it steals the socket and
    // keeps running (wrong). Use timeout rather than awaiting directly: the
    // latter hangs forever in the wrong case.
    match tokio::time::timeout(Duration::from_secs(2), second).await {
        Ok(joined) => {
            let err = joined
                .expect("serve should not panic")
                .expect_err("a server is already running; the second must be refused");
            assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "got: {err}");
        }
        Err(_) => panic!(
            "the second modu was not refused: it stole the socket and is coexisting with the first"
        ),
    }

    // The real assertion: a **new** connection must still land on the original
    // modu. Established connections are unaffected under split-brain, so we
    // must reconnect.
    let mut fresh = h.connect().await;
    write_op(
        &mut fresh,
        &Op::GetWindow {
            session: original,
            from: 0,
            len: 5,
        },
    )
    .await
    .unwrap();
    match read_event(&mut fresh).await.unwrap() {
        Event::Window { session, .. } => assert_eq!(session, original),
        other => panic!(
            "new connection landed on another modu; original session {original} is unreachable: {other:?}"
        ),
    }
}

#[tokio::test]
async fn a_stale_socket_file_is_replaced() {
    // A stale socket file (nobody listening) must be cleared and rebound,
    // otherwise the server can never start again after one crash
    let path = std::env::temp_dir().join(format!(
        "modu-stale-{}-{}.sock",
        std::process::id(),
        SOCKET_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    // Bind once and immediately drop, leaving a socket file nobody is listening on
    {
        let l = tokio::net::UnixListener::bind(&path).unwrap();
        drop(l);
    }
    assert!(
        path.exists(),
        "precondition: the stale socket file is still there"
    );

    let state = Arc::new(
        State::new(test_config(), 100)
            .with_session_dir(std::env::temp_dir().join(modu_cli::persist::new_session_id())),
    );
    let (tx, rx) = tokio::sync::watch::channel(false);
    let p = path.clone();
    let handle = tokio::spawn(async move { serve(state, &p, rx).await });
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(&path).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        tokio::net::UnixStream::connect(&path).await.is_ok(),
        "stale socket was not replaced; modu cannot start"
    );

    let _ = tx.send(true);
    let _ = handle.await;
    let _ = std::fs::remove_file(&path);
}

// ── Approval routing ──
//
// A real approval round-trip needs the model to produce an out-of-bounds tool
// call, which we cannot test. Routing itself is pure IPC: the request is
// registered in the wait table, the answer wakes the session by request_id.
// Cover the path "the answer hits no waiting item" — the normal case of the
// user pressing a key after timeout. It must report an error quietly, not
// panic or leak into another session.

#[tokio::test]
async fn an_approval_answer_for_an_unknown_request_is_reported_not_ignored() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let id = create_session(&mut s, "/tmp").await;

    write_op(
        &mut s,
        &Op::ApprovalResponse {
            session: id,
            request_id: 9999,
            decision: ApprovalChoice::Once,
        },
    )
    .await
    .unwrap();

    match read_event(&mut s).await.expect("recv failed") {
        Event::Error {
            session,
            message,
            fatal,
        } => {
            assert_eq!(session, id);
            assert!(!fatal, "an expired approval should not end the session");
            assert!(
                message.contains("no longer valid"),
                "must say why it did not take effect: {message}"
            );
        }
        other => panic!("expected Error, got {other:?}"),
    }
}

#[tokio::test]
async fn an_approval_answer_for_an_unknown_session_is_reported() {
    let h = Harness::start(100).await;
    let mut s = h.connect().await;
    let _id = create_session(&mut s, "/tmp").await;

    write_op(
        &mut s,
        &Op::ApprovalResponse {
            session: 4242,
            request_id: 1,
            decision: ApprovalChoice::Deny,
        },
    )
    .await
    .unwrap();

    // No panic, no leak into another session; an error for that id is enough
    match read_event(&mut s).await.expect("recv failed") {
        Event::Error { session, .. } => assert_eq!(session, 4242),
        other => panic!("expected Error, got {other:?}"),
    }
}
