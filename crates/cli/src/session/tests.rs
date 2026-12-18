//! Session layer tests (moved from modu-server with the code they cover).

use super::*;
use modu_protocol::{FrameKind, decode_frame, encode_frame};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn test_config() -> Config {
    Config {
        base_url: "http://127.0.0.1:1".into(),
        api_key: "test-key".into(),
        model: "test-model".into(),
        protocol: crate::Protocol::Anthropic,
        auth_mode: crate::AuthMode::ApiKey,
        max_tokens: Some(64),
        context_window: 10_000,
        compaction: modu_core::CompactionPolicy::default(),
        compaction_latency: None,
        prewarm_parallel: false,
        cache: crate::CachePolicy::Off,
        retry_max: 0,
        network_retry: crate::NetworkRetry::disabled(),
        workflow_size: modu_core::WorkflowSize::default(),
        max_subagents: 200,
        root_subagents: 3,
        task_timeout: None,
        max_rounds: None,
        goal_token_budget: None,
        goal_limits: crate::GoalLimits::default(),
        orchestrate: false,
        effort: modu_core::Effort::default(),
        responses_transport: modu_provider::ResponsesTransport::Sse,
        responses_verbosity: None,
        responses_parallel_tool_calls: true,
        responses_async_mode: crate::config::NativeAsyncMode::Auto,
        responses_steering_mode: crate::config::NativeAsyncMode::Auto,
        responses_service_tier: None,
        responses_transport_override: None,
        responses_verbosity_override: None,
        responses_parallel_override: None,
        cache_override: None,
        custom_headers: Vec::new(),
        session_affinity_header: None,
        review_policy: crate::config::ReviewPolicy::OnMutation,
    }
}

/// 一次性的模型档案路径。**测试绝不能碰** `~/.modu/models.json`——那里面是开发机
/// 上真的密钥，写坏一次就是真的丢东西。
fn temp_models_path() -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "modu-test-models-{}.json",
        crate::persist::new_session_id()
    ));
    let _ = std::fs::remove_file(&path);
    path
}

/// Create a session and return (state, its id, the client's event receiver).
async fn session() -> (
    Arc<State>,
    SessionId,
    mpsc::UnboundedReceiver<Event>,
    mpsc::UnboundedSender<Event>,
) {
    let state = Arc::new(
        State::new(test_config(), 4)
            .with_session_dir(std::env::temp_dir().join(crate::persist::new_session_id()))
            .with_models_path(temp_models_path()),
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let created = dispatch(
        Op::CreateSession {
            cwd: "/tmp".into(),
            model: String::new(),
        },
        &state,
        &tx,
    )
    .await;
    match created.first() {
        Some(Event::SessionCreated { session }) => (state, *session, rx, tx),
        other => panic!("expected SessionCreated, got {other:?}"),
    }
}

// 子进程独享假凭据，避免并行测试修改环境或读取用户密钥。
fn catalog_fixture_process(test: &str) -> bool {
    if std::env::var("MODU_CATALOG_TEST").as_deref() == Ok(test) {
        return false;
    }
    let home = std::env::temp_dir().join(crate::persist::new_session_id());
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        r#"{"tokens":{"access_token":"fake-token","account_id":"fake-account"}}"#,
    )
    .unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("MODU_CATALOG_TEST", test)
        .env("CODEX_HOME", &home)
        .env("MODU_CODEX_CLIENT_VERSION", "0.155.1")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

async fn delayed_catalog() -> (
    String,
    oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicU64>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (release, wait) = oneshot::channel();
    let requests = Arc::new(AtomicU64::new(0));
    let count = requests.clone();
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        count.fetch_add(1, Ordering::SeqCst);
        wait.await.unwrap();
        let body = r#"{"models":[{"slug":"gpt-fixture","visibility":"list","supported_in_api":true,"context_window":272000,"prefer_websockets":true}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        // 后续重复请求会被计数并失败，不能误把重新发现当作缓存命中。
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            count.fetch_add(1, Ordering::SeqCst);
            let _ = socket
                .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });
    (url, release, task, requests)
}

async fn save_catalog_profile(
    state: &Arc<State>,
    session: SessionId,
    tx: &mpsc::UnboundedSender<Event>,
    url: String,
) {
    let profile = modu_protocol::ModelProfileView {
        name: "fixture-subscription".into(),
        base_url: url,
        api_key: String::new(),
        model: "gpt-initial".into(),
        protocol: "responses".into(),
        context_window: 200000,
        auth_mode: "codex_subscription".into(),
    };
    let events = dispatch(Op::SaveModel { session, profile }, state, tx).await;
    assert!(
        matches!(events.first(), Some(Event::ModelInUse { .. })),
        "{events:?}"
    );
}

#[tokio::test]
async fn catalog_latency_warm_selection_never_fetches() {
    if catalog_fixture_process("server::tests::catalog_latency_warm_selection_never_fetches") {
        return;
    }
    let (state, session, mut events, tx) = session().await;
    let (url, release, task, requests) = delayed_catalog().await;
    save_catalog_profile(&state, session, &tx, url.clone()).await;
    let first = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        dispatch(Op::ListModels { session }, &state, &tx),
    )
    .await
    .expect("cold list must not wait for remote discovery");
    assert!(
        first
            .iter()
            .any(|event| matches!(event, Event::ModelsListed { .. }))
    );
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(Event::ModelsListed { rows, .. }) = events.recv().await
                && rows.iter().any(|row| row.name == "codex:gpt-fixture")
            {
                break;
            }
        }
    })
    .await
    .expect("background catalog should arrive");
    let agent = state
        .sessions
        .lock()
        .await
        .get(&session)
        .unwrap()
        .agent
        .clone();
    let busy = agent.lock().await;
    let busy_rows = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        dispatch(Op::ListModels { session }, &state, &tx),
    )
    .await
    .unwrap();
    assert!(busy_rows.iter().any(|event| matches!(event, Event::ModelsListed { rows, .. } if rows.iter().any(|row| row.name == "codex:gpt-fixture"))), "busy sessions must retain cached catalog rows");
    drop(busy);
    for _ in 0..3 {
        let selected = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            dispatch(
                Op::UseModel {
                    session,
                    name: "codex:gpt-fixture".into(),
                },
                &state,
                &tx,
            ),
        )
        .await
        .unwrap();
        assert!(
            matches!(selected.first(), Some(Event::ModelInUse { row, .. }) if row.model == "gpt-fixture" && row.context_window == 272000 && row.base_url == url),
            "{selected:?}"
        );
    }
    let mut store = crate::ModelStore::open(&state.models_path);
    let mut api = crate::models::PRESETS[2].to_profile("fake-key");
    api.name = "gpt-api-return".into();
    store.upsert(api);
    store.save().unwrap();
    let selected = dispatch(
        Op::UseModel {
            session,
            name: "gpt-api-return".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(selected.first(), Some(Event::ModelInUse { row, .. }) if row.auth_mode == "api_key")
    );
    let returned = dispatch(
        Op::UseModel {
            session,
            name: "codex:gpt-fixture".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(returned.first(), Some(Event::ModelInUse { row, .. }) if row.model == "gpt-fixture" && row.base_url == url),
        "cached remote must survive an API-profile round trip: {returned:?}"
    );
    dispatch(
        Op::UseModel {
            session,
            name: "gpt-api-return".into(),
        },
        &state,
        &tx,
    )
    .await;
    let config = agent.lock().await.config().clone();
    let store = crate::ModelStore::open(&state.models_path);
    let shown = state.model_catalog.rows(&store, Some(&config));
    let index = shown
        .iter()
        .position(|row| row.name == "codex-subscription")
        .unwrap();
    let numbered = dispatch(
        Op::UseModel {
            session,
            name: (index + 1).to_string(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(numbered.first(), Some(Event::ModelInUse { row, .. }) if row.name == shown[index].name),
        "numeric selection must match the displayed list: {numbered:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn catalog_latency_switch_refuses_contended_agent_without_waiting() {
    let (state, session, _events, tx) = session().await;
    let agent = state
        .sessions
        .lock()
        .await
        .get(&session)
        .unwrap()
        .agent
        .clone();
    let _held = agent.lock().await;
    let events = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        dispatch(
            Op::UseModel {
                session,
                name: "deepseek".into(),
            },
            &state,
            &tx,
        ),
    )
    .await
    .expect("a contended agent must not block the connection");
    assert!(
        matches!(events.first(), Some(Event::Error { message, .. }) if message.contains("busy"))
    );
}

#[tokio::test]
async fn catalog_latency_slow_refresh_keeps_controls_live() {
    if catalog_fixture_process("server::tests::catalog_latency_slow_refresh_keeps_controls_live") {
        return;
    }
    let (state, session, mut events, tx) = session().await;
    let (url, release, task, requests) = delayed_catalog().await;
    save_catalog_profile(&state, session, &tx, url).await;
    let mut store = crate::ModelStore::open(&state.models_path);
    let mut local = crate::models::PRESETS[2].to_profile("fake-key");
    local.name = "gpt-local".into();
    local.base_url = "http://127.0.0.1:1".into();
    store.upsert(local);
    store.save().unwrap();
    for _ in 0..2 {
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            dispatch(Op::ListModels { session }, &state, &tx),
        )
        .await
        .expect("slow catalog must not block control loop");
    }
    let selected = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        dispatch(
            Op::UseModel {
                session,
                name: "gpt-local".into(),
            },
            &state,
            &tx,
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(selected.first(), Some(Event::ModelInUse { row, .. }) if row.name == "gpt-local")
    );
    let deleted = dispatch(
        Op::DeleteModel {
            session,
            name: "fixture-subscription".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(deleted.first(), Some(Event::ModelDeleted { .. })));
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(Event::ModelsListed { rows, .. }) = events.recv().await {
                assert!(rows.iter().any(|row| row.name == "gpt-local" && row.active));
                assert!(!rows.iter().any(
                    |row| row.name == "fixture-subscription" || row.name == "codex:gpt-fixture"
                ));
                break;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn catalog_latency_failed_refresh_and_cold_selection_stay_local() {
    if catalog_fixture_process(
        "server::tests::catalog_latency_failed_refresh_and_cold_selection_stay_local",
    ) {
        return;
    }
    let (state, session, mut events, tx) = session().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
    });
    save_catalog_profile(&state, session, &tx, url).await;
    let cold = dispatch(
        Op::UseModel {
            session,
            name: "codex:gpt-unknown".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(cold.first(), Some(Event::Error { message, .. }) if message.contains("cached") && message.contains("/model"))
    );
    tokio::time::timeout(
        std::time::Duration::from_millis(200),
        dispatch(Op::ListModels { session }, &state, &tx),
    )
    .await
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            match events.recv().await.unwrap() {
                Event::Error { message, .. } => {
                    panic!("background discovery must not invalidate an unrelated pending model operation: {message}");
                }
                Event::ModelsListed { rows, .. } => {
                    assert!(
                        rows.iter()
                            .any(|row| row.name == "fixture-subscription" && row.active)
                    );
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    task.await.unwrap();
    let selected = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        dispatch(
            Op::UseModel {
                session,
                name: "fixture-subscription".into(),
            },
            &state,
            &tx,
        ),
    )
    .await
    .unwrap();
    assert!(matches!(selected.first(), Some(Event::ModelInUse { .. })));
}

#[tokio::test]
async fn catalog_latency_login_change_discards_inflight_response() {
    if catalog_fixture_process(
        "server::tests::catalog_latency_login_change_discards_inflight_response",
    ) {
        return;
    }
    let (state, session, mut events, tx) = session().await;
    let (url, release, task, requests) = delayed_catalog().await;
    save_catalog_profile(&state, session, &tx, url).await;
    dispatch(Op::ListModels { session }, &state, &tx).await;
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let auth = modu_provider::codex_auth_path();
    std::fs::write(
        &auth,
        r#"{"tokens":{"access_token":"fake-new-token","account_id":"fake-new-account"}}"#,
    )
    .unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Some(Event::ModelsListed { rows, .. }) = events.recv().await {
                assert!(!rows.iter().any(|row| row.name == "codex:gpt-fixture"));
                break;
            }
        }
    })
    .await
    .unwrap();
    let agent = state
        .sessions
        .lock()
        .await
        .get(&session)
        .unwrap()
        .agent
        .clone();
    let config = agent.lock().await.config().clone();
    assert!(state.model_catalog.cached(Some(&config)).is_empty());
    std::fs::write(
        &auth,
        r#"{"tokens":{"access_token":"fake-token","account_id":"fake-account"}}"#,
    )
    .unwrap();
    assert!(state.model_catalog.cached(Some(&config)).is_empty());
    task.abort();
    let _ = task.await;
}

struct SteeringProvider {
    result: Option<modu_provider::SteerResult>,
    steered: std::sync::Mutex<Vec<String>>,
    requests: AtomicU64,
}
impl modu_provider::Provider for SteeringProvider {
    fn steer<'a>(
        &'a self,
        _: &'a str,
        input: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<modu_provider::SteerResult, modu_provider::ClientError>,
                > + Send
                + 'a,
        >,
    > {
        self.steered.lock().unwrap().push(input.to_owned());
        Box::pin(async {
            self.result
                .clone()
                .ok_or_else(|| modu_provider::ClientError::Parse("acknowledgment lost".into()))
        })
    }
    fn stream<'a>(
        &'a self,
        _: &'a modu_provider::ChatRequest,
        _: modu_provider::Protocol,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                > + Send
                + 'a,
        >,
    > {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Err(modu_provider::ClientError::Parse(
                "fixture replacement stopped".into(),
            ))
        })
    }
}

#[tokio::test]
async fn native_interjection_acceptance_controls_restart_without_duplicates() {
    for result in [
        Some(modu_provider::SteerResult::Accepted {
            id: "input-1".into(),
        }),
        Some(modu_provider::SteerResult::Retained),
        None,
        Some(modu_provider::SteerResult::Unavailable),
        Some(modu_provider::SteerResult::Rejected {
            message: "unsupported update".into(),
        }),
    ] {
        let (state, session, mut events, tx) = session().await;
        let provider = Arc::new(SteeringProvider {
            result: result.clone(),
            steered: Default::default(),
            requests: AtomicU64::new(0),
        });
        let mut config = test_config();
        config.protocol = modu_provider::Protocol::Responses;
        config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
        config.responses_steering_mode = crate::config::NativeAsyncMode::On;
        let agent = Agent::with_provider(config, std::env::temp_dir(), provider.clone()).unwrap();
        let steering = agent.steering_handle();
        let agent = Arc::new(Mutex::new(agent));
        let (task, running) = {
            let mut sessions = state.sessions.lock().await;
            let handle = sessions.get_mut(&session).unwrap();
            handle.agent = agent.clone();
            handle.steering = Some(steering);
            (handle.task.clone(), handle.running.clone())
        };
        let (started_tx, started_rx) = oneshot::channel();
        let (drop_tx, mut drop_rx) = oneshot::channel::<()>();
        running.store(true, Ordering::SeqCst);
        *task.lock().await = Some(tokio::spawn(async move {
            let _guard = agent.lock().await;
            let _drop_signal = drop_tx;
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        }));
        started_rx.await.unwrap();
        while events.try_recv().is_ok() {}
        let response = dispatch(
            Op::Interject {
                session,
                text: "additional constraint".into(),
            },
            &state,
            &tx,
        )
        .await;
        if matches!(
            result,
            Some(
                modu_provider::SteerResult::Unavailable
                    | modu_provider::SteerResult::Rejected { .. }
            )
        ) {
            assert!(
                drop_rx.await.is_err(),
                "unsupported/rejected steering must stop the old task"
            );
            let replacement = task.lock().await.take().unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), replacement)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                provider.requests.load(Ordering::SeqCst),
                1,
                "fallback submits exactly one replacement request"
            );
            assert!(response.is_empty());
            assert!(matches!(events.try_recv(), Ok(Event::Interrupted { .. })));
            continue;
        }
        assert!(running.load(Ordering::SeqCst));
        assert!(matches!(
            drop_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert_eq!(
            provider.requests.load(Ordering::SeqCst),
            0,
            "accepted/uncertain input must not start another request"
        );
        assert_eq!(*provider.steered.lock().unwrap(), ["additional constraint"]);
        assert!(
            events.try_recv().is_err(),
            "continuing the task must not emit Interrupted"
        );
        if result == Some(modu_provider::SteerResult::Retained) {
            assert!(matches!(response.as_slice(),
                [Event::InterjectionContinuing { message: Some(message), .. }]
                    if message.contains("local recovery") && message.contains("no fallback")));
        } else if result.is_some() {
            assert!(matches!(
                response.as_slice(),
                [Event::InterjectionContinuing { message: None, .. }]
            ));
        } else {
            assert!(
                matches!(response.as_slice(), [Event::InterjectionContinuing { message: Some(message), .. }] if message.contains("not resent"))
            );
        }
        let handle = task.lock().await.take().unwrap();
        handle.abort();
        let _ = handle.await;
    }
}

#[tokio::test]
async fn history_page_busy_is_error_and_idle_is_real_page() {
    let (state, id, _, tx) = session().await;
    let agent = state.sessions.lock().await.get(&id).unwrap().agent.clone();
    let guard = agent.lock().await;
    let request = Op::GetHistoryPage {
        session: id,
        from: 0,
        len: 64,
    };
    let bytes = postcard::to_allocvec(&request).unwrap();
    let wire = encode_frame(FrameKind::Op, &bytes).unwrap();
    let (kind, payload) = decode_frame(&wire).unwrap();
    assert_eq!(kind, FrameKind::Op);
    let decoded = postcard::from_bytes(payload).unwrap();
    let response = dispatch(decoded, &state, &tx).await;
    assert!(
        matches!(&response[0], Event::Error { fatal: false, message, .. } if message.contains("busy"))
    );
    drop(guard);
    let running = state
        .sessions
        .lock()
        .await
        .get(&id)
        .unwrap()
        .running
        .clone();
    running.store(true, Ordering::SeqCst);
    let response = dispatch(request.clone(), &state, &tx).await;
    assert!(
        matches!(&response[0], Event::Error { fatal: false, message, .. } if message.contains("busy"))
    );
    running.store(false, Ordering::SeqCst);
    let response = dispatch(request, &state, &tx).await;
    assert!(matches!(response[0], Event::HistoryPage { session, .. } if session == id));
}

/// 一次"本来就该问"的审批（工作区外路径）。返回请求与决策的接收端。
fn askable(tool: &str) -> (ApprovalRequest, oneshot::Receiver<ApprovalDecision>) {
    let (tx, rx) = oneshot::channel();
    (
        ApprovalRequest {
            prompt: crate::approval::ApprovalPrompt {
                tool: tool.into(),
                preview: format!("{tool}(/etc/hosts)"),
                reason: "outside the workspace".into(),
                key: "write:/etc".into(),
                agent: None,
            },
            respond: tx,
        },
        rx,
    )
}

/// 一个**没有任何订阅者**的会话——无头部署在审批那一刻的样子。
///
/// 不能用 `session()`：`Op::CreateSession` 会把发起连接自动加进订阅者列表
/// （`subscribers: vec![tx.clone()]`），那样测的是"有人在"，审批会一直等。
async fn headless_session() -> (Arc<State>, SessionId) {
    let state = Arc::new(State::new(test_config(), 4));
    let session = state.create_session_for_test("/tmp").await;
    (state, session)
}

async fn approver(
    state: &Arc<State>,
    session: SessionId,
    policy: ApprovalPolicy,
) -> SocketApprover {
    let sessions = state.sessions.lock().await;
    let handle = sessions.get(&session).unwrap();
    SocketApprover {
        state: Arc::downgrade(state),
        session,
        permissions: handle.permissions.clone(),
        policy,
        subscribers: handle.subscribers.share(),
    }
}

#[tokio::test]
async fn an_approval_with_no_client_is_allowed_under_auto() {
    // 无头部署的常态：没有客户端订阅。默认策略下必须**放行**——
    // 否则任务看起来跑完了、实际什么都没做（这是这次要堵的洞）。
    let (state, session) = headless_session().await;
    let approver = approver(&state, session, ApprovalPolicy::Auto).await;
    let (req, rx) = askable("Bash");
    approver.request(req);
    assert_eq!(rx.await.unwrap(), ApprovalDecision::AllowOnce);
}

#[tokio::test]
async fn an_approval_with_no_client_is_denied_under_ask() {
    let (state, session) = headless_session().await;
    let approver = approver(&state, session, ApprovalPolicy::Ask).await;
    let (req, rx) = askable("Bash");
    approver.request(req);
    assert_eq!(rx.await.unwrap(), ApprovalDecision::Deny);
}

#[tokio::test]
async fn an_approval_with_a_subscriber_still_waits_for_the_answer() {
    // 有人在场就必须问：`serve` + `modu-tui` 的审批界面不能被这次改动废掉。
    let (state, session, _events, _tx) = session().await;
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    state
        .sessions
        .lock()
        .await
        .get_mut(&session)
        .unwrap()
        .subscribers
        .push(events_tx);
    let approver = approver(&state, session, ApprovalPolicy::Auto).await;

    let (req, mut rx) = askable("Bash");
    approver.request(req);
    assert!(rx.try_recv().is_err(), "有人订阅时不许替他决定");
    match events_rx.try_recv() {
        Ok(Event::ApprovalNeeded { tool, .. }) => assert_eq!(tool, "Bash"),
        other => panic!("expected ApprovalNeeded, got {other:?}"),
    }
}

#[tokio::test]
async fn creating_a_session_subscribes_the_connection_that_asked_for_it() {
    // 策略只对"一个订阅者都没有"的会话生效。而**发起创建的连接会被自动订阅**，
    // 所以一个建完会话就挂着的驱动，在审批那一刻是"有人在"——它会等到
    // `APPROVAL_TIMEOUT`（120s）然后被拒。无头驱动要么别订阅、要么自己应答，
    // 要么用 `Op::SetYolo`（这条语义必须写下来，它决定了策略什么时候生效）。
    let (state, session, _events, _tx) = session().await;
    let subscribers = state
        .sessions
        .lock()
        .await
        .get(&session)
        .unwrap()
        .subscribers
        .len();
    assert_eq!(subscribers, 1, "创建会话的连接应当在订阅者列表里");
}

#[tokio::test]
async fn deletion_routes_ack_then_list_and_refuses_active_or_busy() {
    let (state, session, _events, tx) = session().await;
    let mut store = crate::ModelStore::open(&state.models_path);
    store.upsert(crate::models::PRESETS[0].to_profile("secret"));
    store.upsert(crate::models::PRESETS[2].to_profile("other"));
    store.save().unwrap();
    let before = std::fs::read(&state.models_path).unwrap();
    for name in [crate::models::PRESETS[2].name, "missing"] {
        let events = dispatch(
            Op::DeleteModel {
                session,
                name: name.into(),
            },
            &state,
            &tx,
        )
        .await;
        assert!(matches!(&events[..], [Event::Error { fatal: false, .. }]));
        assert_eq!(std::fs::read(&state.models_path).unwrap(), before);
    }
    let agent = state
        .sessions
        .lock()
        .await
        .get(&session)
        .unwrap()
        .agent
        .clone();
    let held = agent.lock().await;
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        dispatch(
            Op::DeleteModel {
                session,
                name: "deepseek".into(),
            },
            &state,
            &tx,
        ),
    )
    .await
    .expect("must not wait for a busy agent");
    assert!(
        matches!(&events[..], [Event::Error { fatal: false, message, .. }] if message.contains("busy"))
    );
    drop(held);
    let events = dispatch(
        Op::DeleteModel {
            session,
            name: "DEEPSEEK".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(&events[..], [Event::ModelDeleted { name, .. }, Event::ModelsListed { rows, .. }]
        if name == "deepseek" && rows.iter().any(|row| row.name == "deepseek" && !row.saved))
    );
    assert!(
        crate::ModelStore::open(&state.models_path)
            .get("deepseek")
            .is_none()
    );
    let events = dispatch(
        Op::DeleteModel {
            session: u64::MAX,
            name: "missing".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(&events[..], [Event::Error { .. }]));
}

#[tokio::test]
async fn deletion_protects_another_sessions_live_profile() {
    let (state, session, _events, tx) = session().await;
    let created = dispatch(
        Op::CreateSession {
            cwd: "/tmp".into(),
            model: String::new(),
        },
        &state,
        &tx,
    )
    .await;
    let Event::SessionCreated { session: other } = created[0] else {
        panic!("missing session")
    };
    let profile = modu_protocol::ModelProfileView {
        name: "shared".into(),
        base_url: "http://127.0.0.1:2".into(),
        api_key: "test".into(),
        model: "live".into(),
        protocol: "anthropic".into(),
        context_window: 10_000,
        auth_mode: "api_key".into(),
    };
    dispatch(
        Op::SaveModel {
            session: other,
            profile,
        },
        &state,
        &tx,
    )
    .await;
    let mut store = crate::ModelStore::open(&state.models_path);
    store.upsert(crate::models::PRESETS[2].to_profile("other"));
    store.save().unwrap();
    let before = std::fs::read(&state.models_path).unwrap();
    let events = dispatch(
        Op::DeleteModel {
            session,
            name: "shared".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(&events[..], [Event::Error { fatal: false, message, .. }] if message.contains("active"))
    );
    assert_eq!(std::fs::read(&state.models_path).unwrap(), before);
}

#[tokio::test]
async fn saving_a_model_profile_writes_it_and_switches_the_session() {
    use modu_protocol::ModelProfileView;
    let (state, session, _events, tx) = session().await;
    let profile = ModelProfileView {
        name: "work".into(),
        base_url: "https://api.deepseek.com/anthropic".into(),
        api_key: "placeholder-server-test".into(),
        model: "deepseek-flash".into(),
        protocol: "anthropic".into(),
        context_window: 670_000,
        auth_mode: "api_key".into(),
    };
    let events = dispatch(Op::SaveModel { session, profile }, &state, &tx).await;
    match events.first() {
        Some(Event::ModelInUse { row, .. }) => {
            assert_eq!(row.name, "work");
            assert!(row.ready && row.saved && row.active);
        }
        other => panic!("expected ModelInUse, got {other:?}"),
    }
    // 同一批里还回一条水位：窗口跟着档走，不该等到下一轮才说新窗口。
    assert!(matches!(
        events.get(1),
        Some(Event::ContextUsage {
            window: 670_000,
            ..
        })
    ));

    // 真的写进了**指定的那份文件**（测试给的是临时路径），而且是 0600。
    let store = crate::ModelStore::open(&state.models_path);
    assert_eq!(store.active_name(), Some("work"));
    assert_eq!(store.active().unwrap().api_key, "placeholder-server-test");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state.models_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "这份文件里有密钥");
    }

    // 再列一次：它是在用的那一个。
    let listed = dispatch(Op::ListModels { session }, &state, &tx).await;
    match listed.first() {
        Some(Event::ModelsListed { rows, .. }) => {
            let row = rows
                .iter()
                .find(|r| r.name == "work")
                .expect("the saved profile");
            assert!(row.active, "刚切过去的档就是现在在用的那个");
        }
        other => panic!("expected ModelsListed, got {other:?}"),
    }
    let _ = std::fs::remove_file(&state.models_path);
}

#[tokio::test]
async fn using_a_saved_profile_by_name_switches_the_endpoint() {
    use modu_protocol::ModelProfileView;
    let (state, session, _events, tx) = session().await;
    let profile = ModelProfileView {
        name: "second".into(),
        base_url: "https://api.openai.com/v1".into(),
        api_key: "placeholder-two".into(),
        model: "gpt-4.1".into(),
        protocol: "openai".into(),
        context_window: 128_000,
        auth_mode: "api_key".into(),
    };
    dispatch(Op::SaveModel { session, profile }, &state, &tx).await;

    let events = dispatch(
        Op::UseModel {
            session,
            name: "second".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(events.first(), Some(Event::ModelInUse { row, .. }) if row.name == "second"));

    // 名字认不出来时回一句真话，而不是静默什么都不做。
    let events = dispatch(
        Op::UseModel {
            session,
            name: "nope".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(events.first(), Some(Event::Error { message, .. }) if message.contains("nope")),
        "{events:?}"
    );

    let _ = std::fs::remove_file(&state.models_path);
}

#[tokio::test]
async fn changing_models_mid_turn_is_refused_rather_than_half_applied() {
    // 端点是**每轮**才去取的，跑着的时候换等于在同一个回合中间换供应商。
    let (state, session, _events, tx) = session().await;
    if let Some(handle) = state.sessions.lock().await.get(&session) {
        handle.running.store(true, Ordering::SeqCst);
    }
    let events = dispatch(
        Op::UseModel {
            session,
            name: "whatever".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(events.first(), Some(Event::Error { message, .. }) if message.contains("still running")),
        "{events:?}"
    );
    // 表里也不是半换的：这一条根本没碰盘。
    assert!(!state.models_path.exists(), "被拒绝的请求不该写盘");
}

#[tokio::test]
async fn a_busy_session_map_no_longer_turns_an_approval_into_a_denial() {
    // 0.4.20: the approver reads the session's own subscriber list, so another
    // op holding the session map at that instant cannot make it auto-deny
    // (it used to `try_lock` the map and deny on contention).
    let (state, session, mut events, tx) = session().await;
    let approver = approver(&state, session, ApprovalPolicy::Auto).await;
    let (req, mut rx) = askable("Bash");
    let busy = state.sessions.lock().await;
    approver.request(req);
    assert!(rx.try_recv().is_err(), "the user decides, not the lock");
    assert!(matches!(
        events.try_recv(),
        Ok(Event::ApprovalNeeded { .. })
    ));
    drop(busy);
    let _ = tx;
}

#[tokio::test]
async fn a_decision_made_without_the_user_reaches_subscribers() {
    // yolo 下客户端在场时，今天客户端**什么都收不到**——工具被自动批准了，
    // 屏幕上却像没发生过。自动决策必须广播（这批事件就是它唯一的用处）。
    let (state, session, _events, _tx) = session().await;
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    {
        let mut sessions = state.sessions.lock().await;
        let handle = sessions.get_mut(&session).unwrap();
        handle.subscribers.push(events_tx);
        handle.permissions.set_yolo(true);
    }
    let approver = approver(&state, session, ApprovalPolicy::Auto).await;
    let (req, rx) = askable("Bash");
    approver.request(req);
    assert_eq!(rx.await.unwrap(), ApprovalDecision::AllowOnce);
    match events_rx.try_recv() {
        Ok(Event::ApprovalAuto { tool, approved, .. }) => {
            assert_eq!(tool, "Bash");
            assert!(approved, "yolo 下是自动批准");
        }
        other => panic!("expected ApprovalAuto, got {other:?}"),
    }
}

#[tokio::test]
async fn session_logs_use_the_injected_directory() {
    let (state, session, _events, tx) = session().await;
    assert_ne!(state.sessions_dir, crate::default_dir());
    assert_eq!(crate::persist::list(&state.sessions_dir).unwrap().len(), 1);
    dispatch(
        Op::ResetSession {
            session,
            model: String::new(),
        },
        &state,
        &tx,
    )
    .await;
    assert_eq!(crate::persist::list(&state.sessions_dir).unwrap().len(), 2);
}

#[tokio::test]
async fn resume_missing_model_reports_the_effective_model_to_tui() {
    let (state, session, mut events, tx) = session().await;
    let saved = crate::persist::SessionLog::open(
        &state.sessions_dir,
        crate::persist::SessionHeader::new(
            "missing-model-history",
            "/tmp",
            "removed-resume-model-for-test",
            "responses",
        ),
    )
    .unwrap();
    saved
        .append(&modu_core::Turn::user("Prior conversation"))
        .unwrap();
    dispatch(Op::Subscribe { session }, &state, &tx).await;
    while events.try_recv().is_ok() {}
    let result = dispatch(
        Op::ResumeSession {
            session,
            id: "missing-model-history".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(result.is_empty(), "resume must succeed: {result:?}");
    let event = events.try_recv().expect("resume event");
    assert!(matches!(event, Event::SessionResumed { model, .. } if model == state.config.model));
    assert!(matches!(
        events.try_recv().expect("restored context usage"),
        Event::ContextUsage { session: got, window, .. }
            if got == session && window == state.config.context_window
    ));
    assert!(matches!(
        events.try_recv().expect("continuation identity"),
        Event::SessionIdentity { session: got, id }
            if got == session && id != "missing-model-history"
    ));
    let handle = state
        .sessions
        .lock()
        .await
        .get(&session)
        .unwrap()
        .agent
        .clone();
    let agent = handle.lock().await;
    assert_eq!(agent.config().model, state.config.model);
    assert_eq!(agent.session().turns().count(), 2);
}

#[tokio::test]
async fn invalid_resume_keeps_the_running_task_alive() {
    let (state, session, _events, tx) = session().await;
    let (task, running) = {
        let sessions = state.sessions.lock().await;
        let h = sessions.get(&session).unwrap();
        (h.task.clone(), h.running.clone())
    };
    running.store(true, Ordering::SeqCst);
    *task.lock().await = Some(tokio::spawn(std::future::pending()));
    let events = dispatch(
        Op::ResumeSession {
            session,
            id: "../invalid".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(
        events.first(),
        Some(Event::Error { fatal: false, .. })
    ));
    assert!(running.load(Ordering::SeqCst));
    let mut task = task.lock().await;
    assert!(!task.as_ref().unwrap().is_finished());
    task.take().unwrap().abort();
}

#[tokio::test]
async fn yolo_changes_while_busy_and_resolves_only_its_session_approvals() {
    let (state, session, mut events, tx) = session().await;
    let (agent, policy) = {
        let sessions = state.sessions.lock().await;
        let handle = sessions.get(&session).unwrap();
        (handle.agent.clone(), handle.permissions.clone())
    };
    let _busy = agent.lock().await;
    let (respond, answer) = oneshot::channel();
    let (other_respond, mut other_answer) = oneshot::channel();
    {
        let mut pending = state.pending_approvals.lock().unwrap();
        pending.insert(90, (session, respond));
        pending.insert(91, (session + 100, other_respond));
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        dispatch(
            Op::SetYolo {
                session,
                enabled: true,
            },
            &state,
            &tx,
        ),
    )
    .await
    .unwrap();
    assert!(policy.is_yolo());
    assert_eq!(answer.await.unwrap(), ApprovalDecision::AllowOnce);
    assert!(matches!(
        other_answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(
        events.recv().await.unwrap(),
        Event::YoloSet {
            session,
            enabled: true
        }
    );
    dispatch(
        Op::SetYolo {
            session,
            enabled: false,
        },
        &state,
        &tx,
    )
    .await;
    assert!(!policy.is_yolo());
}

#[tokio::test]
async fn autocompact_applies_to_the_live_session_and_survives_a_busy_agent() {
    // `/autocompact 500K` 到后端：锁空闲就当场改，被一整轮占着就停到下一轮开头。
    // 事件走 `dispatch` 的返回值（与 `SetEffort` 一致）：这条 op 只回问它的那个连接。
    let (state, session, _events, tx) = session().await;
    let agent = {
        let sessions = state.sessions.lock().await;
        sessions.get(&session).unwrap().agent.clone()
    };

    let events = dispatch(
        Op::SetAutoCompact {
            session,
            limit: modu_protocol::AutoCompactLimit::Tokens(500_000),
        },
        &state,
        &tx,
    )
    .await;
    assert_eq!(
        events,
        vec![Event::AutoCompactSet {
            session,
            limit: modu_protocol::AutoCompactLimit::Tokens(500_000),
        }]
    );
    {
        let agent = agent.lock().await;
        assert_eq!(
            agent.session().soft_limit(),
            modu_core::SoftLimit::Tokens(500_000),
            "活着的会话马上就能用新阈值"
        );
        assert_eq!(
            agent.config().compaction.soft_limit,
            modu_core::SoftLimit::Tokens(500_000),
            "配置里也要记一份：重建 Session 时靠它"
        );
    }

    // 回合正跑着（agent 锁被占）：改动停在句柄上，不许丢，也不许在这里等锁。
    let busy = agent.lock().await;
    let events = dispatch(
        Op::SetAutoCompact {
            session,
            limit: modu_protocol::AutoCompactLimit::Off,
        },
        &state,
        &tx,
    )
    .await;
    assert_eq!(
        events,
        vec![Event::AutoCompactSet {
            session,
            limit: modu_protocol::AutoCompactLimit::Off,
        }]
    );
    {
        let sessions = state.sessions.lock().await;
        assert_eq!(
            sessions.get(&session).unwrap().pending_auto_compact,
            Some(modu_protocol::AutoCompactLimit::Off),
            "锁被占着时改动排队等下一轮"
        );
    }
    drop(busy);
    // 下一轮开头由 `start_turn` 取出来应用：真发一轮（端点不可达，回合很快失败），
    // 只要回合开过头，排队的那一档就必须落到会话与配置上。
    dispatch(
        Op::SendMessage {
            session,
            text: "go".into(),
        },
        &state,
        &tx,
    )
    .await;
    let running = {
        let sessions = state.sessions.lock().await;
        sessions.get(&session).unwrap().running.clone()
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while running.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn should end against an unreachable endpoint");
    {
        let sessions = state.sessions.lock().await;
        assert_eq!(
            sessions.get(&session).unwrap().pending_auto_compact,
            None,
            "下一轮开头取走了排队的改动"
        );
    }
    let agent = agent.lock().await;
    assert_eq!(agent.session().soft_limit(), modu_core::SoftLimit::Off);
    assert_eq!(
        agent.config().compaction.soft_limit,
        modu_core::SoftLimit::Off
    );
}

#[tokio::test]
async fn an_approval_response_cannot_answer_another_session() {
    let (state, session, _, tx) = session().await;
    let (respond, mut answer) = oneshot::channel();
    state
        .pending_approvals
        .lock()
        .unwrap()
        .insert(50, (session, respond));
    let result = dispatch(
        Op::ApprovalResponse {
            session: session + 1,
            request_id: 50,
            decision: ApprovalChoice::Always,
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(result.first(), Some(Event::Error { .. })));
    assert!(matches!(
        answer.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn questions_preserve_multiple_requests_validate_answers_and_cancel_on_close() {
    use crate::question::{QuestionRequest, Questioner};
    let (state, session, mut events, tx) = session().await;
    let questioner = SocketQuestioner {
        state: Arc::downgrade(&state),
        session,
        subscribers: state
            .sessions
            .lock()
            .await
            .get(&session)
            .unwrap()
            .subscribers
            .share(),
    };
    let prompt = crate::question::parse_prompt(r#"{"questions":[{"id":"q","question":"Choose","options":[{"label":"A"},{"label":"B"}],"multi_select":true}]}"#).unwrap();
    let (respond, mut first) = oneshot::channel();
    questioner.request(QuestionRequest {
        prompt: prompt.clone(),
        respond,
    });
    let Event::QuestionNeeded { request_id, .. } = events.recv().await.unwrap() else {
        panic!("missing question")
    };
    let (respond, second) = oneshot::channel();
    questioner.request(QuestionRequest { prompt, respond });
    assert!(matches!(
        events.recv().await.unwrap(),
        Event::QuestionNeeded { .. }
    ));
    let answer = modu_protocol::QuestionAnswer {
        selections: vec![vec![0, 1]],
        cancelled: false,
        texts: vec![],
    };
    let wrong_session = dispatch(
        Op::QuestionResponse {
            session: session + 1,
            request_id,
            answer: answer.clone(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(wrong_session.first(), Some(Event::Error { .. })));
    let invalid = dispatch(
        Op::QuestionResponse {
            session,
            request_id,
            answer: modu_protocol::QuestionAnswer {
                selections: vec![vec![9]],
                cancelled: false,
                texts: vec![],
            },
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(invalid.first(), Some(Event::Error { .. })));
    assert!(matches!(
        first.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    dispatch(
        Op::SetYolo {
            session,
            enabled: true,
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        matches!(first.try_recv(), Err(oneshot::error::TryRecvError::Empty)),
        "YOLO cannot choose preferences"
    );
    dispatch(
        Op::QuestionResponse {
            session,
            request_id,
            answer: answer.clone(),
        },
        &state,
        &tx,
    )
    .await;
    assert_eq!(first.await.unwrap(), answer);
    dispatch(Op::CloseSession { session }, &state, &tx).await;
    assert!(
        second.await.is_err(),
        "closing must release unanswered questions"
    );
}

#[tokio::test]
async fn interrupt_aborts_the_running_task_and_reset_applies_the_model() {
    let (state, session, mut events, tx) = session().await;
    let (agent, task, running) = {
        let sessions = state.sessions.lock().await;
        let handle = sessions.get(&session).unwrap();
        (
            handle.agent.clone(),
            handle.task.clone(),
            handle.running.clone(),
        )
    };
    let (started, ready) = oneshot::channel();
    let (dropped, drop_seen) = oneshot::channel::<()>();
    let worker_agent = agent.clone();
    running.store(true, Ordering::SeqCst);
    *task.lock().await = Some(tokio::spawn(async move {
        let _lock = worker_agent.lock().await;
        let _drop_signal = dropped;
        let _ = started.send(());
        std::future::pending::<()>().await;
    }));
    ready.await.unwrap();
    dispatch(Op::Interrupt { session }, &state, &tx).await;
    assert!(
        drop_seen.await.is_err(),
        "task future must have been dropped"
    );
    assert!(!running.load(Ordering::SeqCst));
    assert!(agent.try_lock().is_ok());
    assert_eq!(events.recv().await.unwrap(), Event::Interrupted { session });
    dispatch(
        Op::ResetSession {
            session,
            model: "new-model".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert_eq!(
        events.recv().await.unwrap(),
        Event::SessionReset { session }
    );
    let new_id = agent
        .lock()
        .await
        .persistent_session_id()
        .unwrap()
        .to_owned();
    assert!(matches!(
        events.recv().await.unwrap(),
        Event::SessionIdentity { session: got, id }
            if got == session && id == new_id
    ));
    assert_eq!(agent.lock().await.config().model, "new-model");
    assert_eq!(agent.lock().await.session().turns().count(), 0);
}

#[tokio::test]
async fn v048_cleanup_unknown_dispatch_never_emits_success_or_replaces_session() {
    // This injects a typed failure at the real caller boundary, not a real
    // collector failure. cli tests exercise the actual sticky owner fence.
    for branch in 0..5 {
        let (state, session, mut events, tx) = session().await;
        let agent = state.sessions.lock().await[&session].agent.clone();
        let id = agent
            .lock()
            .await
            .persistent_session_id()
            .unwrap()
            .to_owned();
        let model = agent.lock().await.config().model.clone();
        let (ready_tx, ready_rx) = oneshot::channel();
        let (drop_tx, drop_rx) = oneshot::channel::<()>();
        {
            let mut sessions = state.sessions.lock().await;
            let handle = sessions.get_mut(&session).unwrap();
            handle.steering = None;
            handle.running.store(true, Ordering::SeqCst);
            *handle.task.lock().await = Some(tokio::spawn(async move {
                let _drop = drop_tx;
                let _ = ready_tx.send(());
                std::future::pending::<()>().await;
            }));
        }
        ready_rx.await.unwrap();
        let op = match branch {
            0 => Op::Interrupt { session },
            1 => Op::ResetSession {
                session,
                model: "must-not-apply".into(),
            },
            2 => Op::ResumeSession {
                session,
                id: id.clone(),
            },
            3 => Op::CloseSession { session },
            _ => Op::Interject {
                session,
                text: "must-not-start".into(),
            },
        };
        let result = CLEANUP_BOUNDARY_FAILURE
            .scope(
                "cleanup_unverified: synthetic caller-boundary owner",
                dispatch(op, &state, &tx),
            )
            .await;
        assert!(
            matches!(&result[..],[Event::Error { message,fatal:false,.. }] if message.contains("cleanup_unverified")),
            "branch {branch}: {result:?}"
        );
        assert!(
            drop_rx.await.is_err(),
            "active turn must be dropped before the cleanup decision"
        );
        let sessions = state.sessions.lock().await;
        let handle = sessions
            .get(&session)
            .expect("unknown owner session must remain held");
        assert!(Arc::ptr_eq(&handle.agent, &agent));
        assert!(!handle.running.load(Ordering::SeqCst));
        assert!(handle.task.lock().await.is_none());
        drop(sessions);
        assert_eq!(agent.lock().await.config().model, model);
        assert_eq!(
            agent.lock().await.persistent_session_id(),
            Some(id.as_str())
        );
        assert!(
            events.try_recv().is_err(),
            "unknown must not send Interrupted, SessionReset, SessionResumed, or start a turn"
        );
        // The synthetic boundary failure is scoped to this call only.
        assert!(
            dispatch(Op::CloseSession { session }, &state, &tx)
                .await
                .is_empty()
        );
        assert!(!state.sessions.lock().await.contains_key(&session));
    }
}

struct InterruptedGoalProvider {
    calls: AtomicU64,
    started: tokio::sync::Notify,
    replies: modu_provider::Scripted,
}
impl modu_provider::Provider for InterruptedGoalProvider {
    fn stream<'a>(
        &'a self,
        request: &'a modu_provider::ChatRequest,
        protocol: modu_provider::Protocol,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.started.notify_one();
                return std::future::pending().await;
            }
            self.replies.stream(request, protocol).await
        })
    }
}

#[tokio::test]
async fn fallback_interjection_preserves_a_running_goal_but_does_not_restart_a_paused_goal() {
    for pause_first in [false, true] {
        let (state, session, mut events, tx) = session().await;
        let provider = Arc::new(InterruptedGoalProvider {
            calls: AtomicU64::new(0),
            started: tokio::sync::Notify::new(),
            replies: modu_provider::Scripted::new(
                [
                    "first calculation",
                    "GOAL_STATUS: INCOMPLETE",
                    "remaining calculation",
                    "GOAL_STATUS: COMPLETE",
                ]
                .into_iter()
                .map(|s| vec![modu_provider::StreamEvent::TextDelta(s.into())])
                .collect(),
            ),
        });
        let mut agent =
            Agent::with_provider(test_config(), std::env::temp_dir(), provider.clone()).unwrap();
        let log_dir = std::env::temp_dir().join(crate::persist::new_session_id());
        agent.start_persistent_session(&log_dir).unwrap();
        let agent = Arc::new(Mutex::new(agent));
        let task = {
            let mut sessions = state.sessions.lock().await;
            let handle = sessions.get_mut(&session).unwrap();
            handle.agent = agent.clone();
            handle.task.clone()
        };
        dispatch(
            Op::RunGoal {
                session,
                objective: "finish drawing quantities".into(),
                research: false,
            },
            &state,
            &tx,
        )
        .await;
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            provider.started.notified(),
        )
        .await
        .unwrap();
        if pause_first {
            dispatch(Op::Interrupt { session }, &state, &tx).await;
        }
        while events.try_recv().is_ok() {}
        dispatch(
            Op::Interject {
                session,
                text: "use the corrected drawings".into(),
            },
            &state,
            &tx,
        )
        .await;
        let worker = task.lock().await.take().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            if pause_first { 2 } else { 5 },
            "active goal must execute, independently review INCOMPLETE, continue, and review COMPLETE"
        );
        let agent = agent.lock().await;
        assert_eq!(agent.pending_goal().is_some(), pause_first);
        let input_count = agent.session().turns().flat_map(|t| t.blocks()).filter(|b|
            matches!(b, modu_core::Block::Text(s) if s.contains("use the corrected drawings"))).count();
        assert_eq!(input_count, 1, "interjection must only be delivered once");
        let mut cleared = false;
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, Event::TurnFailed { .. }), "{event:?}");
            cleared |= matches!(
                event,
                Event::GoalState {
                    objective: None,
                    ..
                }
            );
        }
        assert_eq!(cleared, !pause_first);
        std::fs::remove_dir_all(log_dir).unwrap();
    }
}

#[tokio::test]
async fn interrupting_a_goal_reports_cancelled_and_keeps_the_checkpoint() {
    let (state, session, mut events, tx) = session().await;
    let provider = Arc::new(InterruptedGoalProvider {
        calls: AtomicU64::new(0),
        started: tokio::sync::Notify::new(),
        replies: modu_provider::Scripted::new(vec![]),
    });
    let mut agent =
        Agent::with_provider(test_config(), std::env::temp_dir(), provider.clone()).unwrap();
    let log_dir = std::env::temp_dir().join(crate::persist::new_session_id());
    agent.start_persistent_session(&log_dir).unwrap();
    let agent = Arc::new(Mutex::new(agent));
    state.sessions.lock().await.get_mut(&session).unwrap().agent = agent.clone();
    dispatch(
        Op::RunGoal {
            session,
            objective: "finish drawing quantities".into(),
            research: false,
        },
        &state,
        &tx,
    )
    .await;
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        provider.started.notified(),
    )
    .await
    .unwrap();
    while events.try_recv().is_ok() {}
    dispatch(Op::Interrupt { session }, &state, &tx).await;

    let mut notice = false;
    let mut cleared = false;
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        match event {
            Event::Delta { text, .. } if text.contains("[Goal stopped: cancelled") => notice = true,
            Event::GoalState {
                objective: None, ..
            } => cleared = true,
            Event::Interrupted { .. } => break,
            _ => {}
        }
    }
    assert!(
        notice,
        "the user must be told the goal was cancelled, not just the turn"
    );
    assert!(cleared, "the goal marker must be cleared");
    let agent = agent.lock().await;
    assert_eq!(
        agent.pending_goal().as_deref(),
        Some("finish drawing quantities"),
        "a cancelled goal keeps its checkpoint for /goal resume"
    );
    assert!(agent.active_goal().is_none());
    drop(agent);
    std::fs::remove_dir_all(log_dir).unwrap();
}

#[tokio::test]
async fn interject_replaces_the_running_turn_and_delivers_the_message() {
    // 插队不是"排队等这一轮跑完"：它把手上那一轮**换掉**，然后立刻开跑。
    // 三件事一起验：旧的被丢掉、`Interrupted` 报了、消息真的进了会话。
    let (state, session, mut events, tx) = session().await;
    let (agent, task, running) = {
        let sessions = state.sessions.lock().await;
        let handle = sessions.get(&session).unwrap();
        (
            handle.agent.clone(),
            handle.task.clone(),
            handle.running.clone(),
        )
    };
    let (started, ready) = oneshot::channel();
    let (dropped, drop_seen) = oneshot::channel::<()>();
    let worker_agent = agent.clone();
    running.store(true, Ordering::SeqCst);
    *task.lock().await = Some(tokio::spawn(async move {
        let _lock = worker_agent.lock().await;
        let _drop_signal = dropped;
        let _ = started.send(());
        std::future::pending::<()>().await;
    }));
    ready.await.unwrap();
    while events.try_recv().is_ok() {} // 会话创建时的那几条先读掉

    dispatch(
        Op::Interject {
            session,
            text: "先别改那个，改成这个".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(drop_seen.await.is_err(), "插队要把正在跑的那一轮丢掉");
    assert_eq!(events.recv().await.unwrap(), Event::Interrupted { session });

    // 新一轮真的开起来了，而且是**带着插队抬头**进会话的：测试配置指向一个
    // 没人监听的端口，这一轮必然以失败收尾——这条断言只关心"消息送到了模型
    // 那一侧"，不关心后端能不能连上。
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Some(Event::TurnFailed { .. } | Event::TurnComplete { .. }) => break,
                Some(_) => continue,
                None => panic!("事件流断了，插队那一轮没有收尾"),
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "插队之后没有真的开一轮");

    let agent = agent.lock().await;
    let user_text: String = agent
        .session()
        .turns()
        .filter(|t| t.role() == modu_core::Role::User)
        .flat_map(|t| {
            t.blocks()
                .iter()
                .filter_map(|b| match b {
                    modu_core::Block::Text(s) => Some(s.to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(user_text.contains("先别改那个，改成这个"), "{user_text}");
    assert!(
        user_text.contains("interjected"),
        "抬头要跟着消息走: {user_text}"
    );
    assert!(!running.load(Ordering::SeqCst), "收尾之后要放开运行位");
}

#[tokio::test]
async fn subscribing_twice_delivers_each_event_once() {
    // The startup sequence, in order: the TUI creates a session (which
    // seeds the creating connection as a subscriber), then subscribes when
    // the tab opens. Both landed in the list.
    let (state, session, mut rx, tx) = session().await;

    dispatch(Op::Subscribe { session }, &state, &tx).await;
    dispatch(Op::Subscribe { session }, &state, &tx).await;

    let guard = state.sessions.lock().await;
    let subs = guard.get(&session).expect("session").subscribers.len();
    assert_eq!(
        subs, 1,
        "the same channel is in the fan-out list {subs} times"
    );
    let targets: Vec<_> = guard.get(&session).expect("session").subscribers.list();
    drop(guard);

    // And the delivery itself. This is the symptom, not the mechanism: one
    // event going into the fan-out must come out of the client's channel
    // once.
    while rx.try_recv().is_ok() {} // drop anything the create path sent
    let event = Event::Delta {
        session,
        text: "x".into(),
    };
    for t in &targets {
        let _ = t.send(event.clone());
    }
    let mut delivered = 0;
    while rx.try_recv().is_ok() {
        delivered += 1;
    }
    assert_eq!(
        delivered, 1,
        "one delta reached the client {delivered} times"
    );
}

#[tokio::test]
async fn subscribe_takes_the_shared_handle_when_it_exists() {
    // `Subscribers` deliberately has no `Clone`: copying the handle used to be
    // a way to share the list by accident. Take the existing handle explicitly.
    let subscribers = Subscribers::new(Vec::new());
    let copy = subscribers.share();
    drop(subscribers);
    let (tx, mut rx) = mpsc::unbounded_channel();
    copy.push(tx.clone());
    copy.list()[0]
        .send(Event::Interrupted { session: 1 })
        .unwrap();
    assert!(matches!(
        rx.try_recv(),
        Ok(Event::Interrupted { session: 1 })
    ));
    copy.remove(&tx);
    assert!(copy.is_empty());
}

#[tokio::test]
async fn unsubscribe_still_removes_the_subscription() {
    // The idempotence must not turn Subscribe into "can never unsubscribe".
    let (state, session, _rx, tx) = session().await;
    dispatch(Op::Subscribe { session }, &state, &tx).await;
    dispatch(Op::Unsubscribe { session }, &state, &tx).await;
    let guard = state.sessions.lock().await;
    assert_eq!(guard.get(&session).expect("session").subscribers.len(), 0);
}

fn quiet_state() -> Arc<State> {
    Arc::new(
        State::new(test_config(), 4)
            .with_session_dir(std::env::temp_dir().join(crate::persist::new_session_id()))
            .with_models_path(temp_models_path()),
    )
}

#[tokio::test]
async fn the_handshake_accepts_this_protocol_and_refuses_another() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let conn = Connection::new(quiet_state(), tx);
    assert!(
        conn.handle(Op::Hello {
            protocol: modu_protocol::PROTOCOL_VERSION,
            client: "modu-tui t".into()
        })
        .await
    );
    assert!(
        matches!(rx.try_recv(), Ok(Event::HelloAck { protocol, .. }) if protocol == modu_protocol::PROTOCOL_VERSION)
    );

    assert!(
        !conn
            .handle(Op::Hello {
                protocol: 5,
                client: "modu-tui 0.4.9".into()
            })
            .await,
        "another version closes the connection"
    );
    match rx.try_recv() {
        Ok(Event::Error {
            fatal: true,
            message,
            ..
        }) => {
            assert!(
                message.contains("protocol mismatch")
                    && message.contains("modu-tui 0.4.9 speaks protocol 5"),
                "{message}"
            );
        }
        other => panic!("{other:?}"),
    }
}

/// The in-process connection is the socket server's dispatch over channels:
/// several sessions (tabs), and closing one leaves the backend serving.
#[tokio::test]
async fn in_process_serves_several_sessions_and_survives_closing_one() {
    let (ops, mut events) = in_process(quiet_state());
    let created = |events: &mut mpsc::UnboundedReceiver<Event>| {
        let mut id = None;
        while let Ok(e) = events.try_recv() {
            if let Event::SessionCreated { session } = e {
                id = Some(session);
            }
        }
        id
    };
    let next = async |events: &mut mpsc::UnboundedReceiver<Event>| {
        for _ in 0..100 {
            if let Some(id) = created(events) {
                return id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no session created");
    };
    ops.send(Op::CreateSession {
        cwd: "/tmp".into(),
        model: String::new(),
    })
    .unwrap();
    let first = next(&mut events).await;
    ops.send(Op::CreateSession {
        cwd: "/tmp".into(),
        model: String::new(),
    })
    .unwrap();
    let second = next(&mut events).await;
    assert_ne!(first, second, "a second tab is a second session");

    ops.send(Op::CloseSession { session: first }).unwrap();
    ops.send(Op::GetWindow {
        session: second,
        from: 0,
        len: 10,
    })
    .unwrap();
    let mut window = false;
    for _ in 0..100 {
        while let Ok(e) = events.try_recv() {
            window |= matches!(e, Event::Window { session, .. } if session == second);
        }
        if window {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        window,
        "the other session still answers after one was closed"
    );
}

#[test]
fn goal_turns_replay_as_the_typed_command_and_internal_turns_are_hidden() {
    use modu_core::{GOAL_INTERNAL_PREFIX, GOAL_START_PREFIX, Turn};
    let start = Turn::user(format!(
        "{GOAL_START_PREFIX}\n/research why is the cache cold\n\n<goal_contract>\n…</goal_contract>\n\nplaybook…"
    ));
    let view = history_page::view(&start);
    assert_eq!(view.text, "/research why is the cache cold");
    assert_eq!(view.role, modu_protocol::RoleView::User);
    assert!(is_internal_todo_review_turn(&Turn::user(format!(
        "{GOAL_INTERNAL_PREFIX}\nContinue executing…"
    ))));
    assert!(is_internal_todo_review_turn(&Turn::user(
        modu_core::review_instruction("x")
    )));
    assert!(!is_internal_todo_review_turn(&Turn::user("a real message")));
}

// ───────────────────────── 0.4.19 sub-agents through the session layer ─────────────────────────

/// Answers by content: the parent delegates once, the child answers after a
/// gate opens (or never, for the cancel test), delivered results get a reply.
struct DelegatingProvider {
    parent_calls: AtomicU64,
    child_gate: tokio::sync::watch::Receiver<bool>,
}

fn stream_of(events: Vec<modu_provider::StreamEvent>) -> modu_provider::EventStream {
    Box::pin(futures::stream::iter(events.into_iter().map(Ok)))
}

fn reply(text: &str) -> modu_provider::EventStream {
    stream_of(vec![
        modu_provider::StreamEvent::TextDelta(text.into()),
        modu_provider::StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ])
}

fn request_text(req: &modu_provider::ChatRequest) -> String {
    req.messages
        .iter()
        .flat_map(|turn| &turn.blocks)
        .filter_map(|block| match block {
            modu_provider::ChatBlock::Text(t) => Some(t.to_string()),
            modu_provider::ChatBlock::ToolResult { content, .. } => Some(content.to_string()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl modu_provider::Provider for DelegatingProvider {
    fn stream<'a>(
        &'a self,
        req: &'a modu_provider::ChatRequest,
        _: modu_provider::Protocol,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<modu_provider::EventStream, modu_provider::ClientError>,
                > + Send
                + 'a,
        >,
    > {
        let body = request_text(req);
        let mut gate = self.child_gate.clone();
        Box::pin(async move {
            if body.contains("CHILD_WORK") && !body.contains("kick off") {
                // The child: wait for the test to let it finish.
                while !*gate.borrow() {
                    if gate.changed().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                return Ok(reply("CHILD_FINDINGS_9"));
            }
            if body.contains("[Background task result") {
                return Ok(reply("PARENT_READ_THE_RESULT"));
            }
            if self.parent_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(stream_of(vec![
                    modu_provider::StreamEvent::ToolUseStart {
                        id: "bg".into(),
                        name: "Task".into(),
                    },
                    modu_provider::StreamEvent::ToolInputDelta(
                        serde_json::json!({"prompt":"CHILD_WORK audit","subagent_type":"Explore","background":true})
                            .to_string(),
                    ),
                    modu_provider::StreamEvent::Done {
                        stop_reason: Some("tool_calls".into()),
                    },
                ]));
            }
            Ok(reply("I'll wait for the audit"))
        })
    }
}

async fn delegating_session() -> (
    Arc<State>,
    SessionId,
    mpsc::UnboundedReceiver<Event>,
    mpsc::UnboundedSender<Event>,
    tokio::sync::watch::Sender<bool>,
) {
    let (state, session, events, tx) = session().await;
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    let provider = Arc::new(DelegatingProvider {
        parent_calls: AtomicU64::new(0),
        child_gate: gate_rx,
    });
    let mut agent = Agent::with_provider(test_config(), std::env::temp_dir(), provider).unwrap();
    agent.set_background_handoff(true);
    agent.set_yolo(true);
    {
        let mut sessions = state.sessions.lock().await;
        let handle = sessions.get_mut(&session).unwrap();
        handle.cancels = agent.subagent_cancels();
        handle.swarm = agent.swarm();
        handle.agent = Arc::new(Mutex::new(agent));
        handle.subscribers.replace(vec![tx.clone()]);
    }
    (state, session, events, tx, gate_tx)
}

async fn next_matching(
    events: &mut mpsc::UnboundedReceiver<Event>,
    mut want: impl FnMut(&Event) -> bool,
) -> Event {
    loop {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("expected event did not arrive")
            .expect("event channel closed");
        if want(&event) {
            return event;
        }
    }
}

#[tokio::test]
async fn a_finished_background_agent_starts_a_turn_of_its_own() {
    let (state, session, mut events, tx, gate) = delegating_session().await;
    dispatch(
        Op::SendMessage {
            session,
            text: "kick off the audit".into(),
        },
        &state,
        &tx,
    )
    .await;
    let started = next_matching(&mut events, |e| {
        matches!(
            e,
            Event::Subagent {
                update: modu_protocol::SubagentUpdate::Started { .. },
                ..
            }
        )
    })
    .await;
    let Event::Subagent {
        update:
            modu_protocol::SubagentUpdate::Started {
                id,
                agent_type,
                background,
                ..
            },
        ..
    } = started
    else {
        unreachable!()
    };
    assert_eq!(agent_type, "Explore");
    assert!(background);
    // The user's turn ends while the child still runs.
    next_matching(&mut events, |e| matches!(e, Event::TurnComplete { .. })).await;
    gate.send(true).unwrap();
    let finished = next_matching(&mut events, |e| {
        matches!(
            e,
            Event::Subagent {
                update: modu_protocol::SubagentUpdate::Finished { .. },
                ..
            }
        )
    })
    .await;
    assert!(
        matches!(finished, Event::Subagent { update: modu_protocol::SubagentUpdate::Finished { id: done, ok: true, .. }, .. } if done == id)
    );
    next_matching(&mut events, |e| matches!(e, Event::AutoTurn { .. })).await;
    next_matching(
        &mut events,
        |e| matches!(e, Event::Delta { text, .. } if text.contains("PARENT_READ_THE_RESULT")),
    )
    .await;
    next_matching(&mut events, |e| matches!(e, Event::TurnComplete { .. })).await;
}

#[tokio::test]
async fn one_sub_agent_can_be_stopped_while_the_session_idles() {
    let (state, session, mut events, tx, _gate) = delegating_session().await;
    dispatch(
        Op::SendMessage {
            session,
            text: "kick off the audit".into(),
        },
        &state,
        &tx,
    )
    .await;
    let started = next_matching(&mut events, |e| {
        matches!(
            e,
            Event::Subagent {
                update: modu_protocol::SubagentUpdate::Started { .. },
                ..
            }
        )
    })
    .await;
    let Event::Subagent {
        update: modu_protocol::SubagentUpdate::Started { id, .. },
        ..
    } = started
    else {
        unreachable!()
    };
    next_matching(&mut events, |e| matches!(e, Event::TurnComplete { .. })).await;
    let reply = dispatch(Op::CancelSubagent { session, agent: id }, &state, &tx).await;
    assert!(reply.is_empty(), "{reply:?}");
    next_matching(&mut events, |e| {
        matches!(
            e,
            Event::Subagent {
                update: modu_protocol::SubagentUpdate::Finished { ok: false, .. },
                ..
            }
        )
    })
    .await;
    // The parent hears about it (and that the user did it) in its own turn.
    next_matching(&mut events, |e| matches!(e, Event::AutoTurn { .. })).await;
    next_matching(&mut events, |e| matches!(e, Event::TurnComplete { .. })).await;
    let again = dispatch(Op::CancelSubagent { session, agent: id }, &state, &tx).await;
    assert!(
        matches!(again.as_slice(), [Event::Error { fatal: false, .. }]),
        "{again:?}"
    );
}

#[tokio::test]
async fn list_agents_names_the_built_in_types() {
    let (state, session, _events, tx) = session().await;
    let reply = dispatch(Op::ListAgents { session }, &state, &tx).await;
    let Some(Event::AgentsListed { agents, .. }) = reply.first() else {
        panic!("{reply:?}");
    };
    let names: Vec<_> = agents.iter().map(|a| a.name.as_str()).collect();
    for name in ["general-purpose", "Explore", "Plan"] {
        assert!(names.contains(&name), "{names:?}");
    }
}

#[test]
fn background_results_replay_as_one_notice_line() {
    use modu_core::Turn;
    let turn = Turn::user(
        "[Background task results; inspect referenced artifacts when more detail is needed]\n{\"task_id\":3,\"status\":\"completed\"}\n{\"task_id\":5}",
    );
    let view = history_page::view(&turn);
    assert_eq!(view.role, modu_protocol::RoleView::System);
    assert_eq!(view.text, "[Background agents #3, #5 reported back]");
}
