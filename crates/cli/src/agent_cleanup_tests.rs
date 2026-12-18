//! Regression tests for cancellation ownership and multi-intent approvals.
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

struct NoRequests;
impl Provider for NoRequests {
    fn stream<'a>(
        &'a self,
        _: &'a ChatRequest,
        _: modu_provider::Protocol,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<modu_provider::EventStream, modu_provider::ClientError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async { panic!("cleanup/approval tests must not request a model") })
    }
}
fn agent() -> Agent {
    let config = Config::from_lookup(|key| match key {
        "MODU_API_KEY" => Some("test-key".into()),
        "MODU_BASE_URL" => Some("https://example.invalid".into()),
        "MODU_MODEL" => Some("test-model".into()),
        _ => None,
    })
    .unwrap();
    Agent::with_provider(config, std::env::temp_dir(), Arc::new(NoRequests)).unwrap()
}
struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn interrupt_retains_process_handles_until_cleanup_is_joined() {
    let mut agent = agent();
    let cleaned = Arc::new(AtomicBool::new(false));
    let guard = Dropped(cleaned.clone());
    let (tx, rx) = tokio::sync::oneshot::channel();
    agent
        .ctx
        .processes
        .start(async move {
            let _guard = guard;
            let _ = tx.send(());
            std::future::pending::<ToolOutcome>().await
        })
        .await
        .unwrap();
    rx.await.unwrap();
    agent.interrupt_turn();
    assert!(
        !agent.ctx.processes.pending_ids().is_empty(),
        "abort must preserve join ownership"
    );
    agent.ctx.processes.cancel_all().await.result().unwrap();
    assert!(
        cleaned.load(Ordering::SeqCst),
        "cleanup must finish before reuse/export"
    );
    assert!(agent.ctx.processes.pending_ids().is_empty());
}

fn verify_call() -> ToolCall {
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let args = serde_json::json!({"command":"echo verified", "inputs":[home.join(".ssh/modu-missing-intent-one"),home.join(".ssh/modu-missing-intent-two")],"toolchain":["/bin/sh"]});
    ToolCall {
        id: "verify-approval".into(),
        name: "Verify".into(),
        arguments: args.to_string().into(),
    }
}
#[tokio::test]
async fn verify_approves_each_intent_once_and_revokes_all_keys() {
    let mut agent = agent();
    let scripted = Arc::new(crate::approval::Scripted::new([
        ApprovalDecision::AllowOnce,
        ApprovalDecision::AllowOnce,
    ]));
    agent.approver = scripted.clone();
    let call = verify_call();
    let gate = agent
        .request_approval(&call, "Verify two input paths")
        .await;
    assert!(gate.denied.is_none());
    assert_eq!(scripted.seen().len(), 2);
    assert_eq!(gate.granted.len(), 2);
    assert!(matches!(
        modu_tools::check_call(&call.name, &call.arguments, &agent.ctx),
        modu_core::Verdict::Allow
    ));
    let guard = ScopedGrants {
        agent: &agent,
        keys: gate.granted,
    };
    drop(guard);
    assert!(matches!(
        modu_tools::check_call(&call.name, &call.arguments, &agent.ctx),
        modu_core::Verdict::Ask { .. }
    ));
}
struct ChannelApprover(tokio::sync::mpsc::UnboundedSender<crate::approval::ApprovalRequest>);
impl crate::approval::Approver for ChannelApprover {
    fn request(&self, request: crate::approval::ApprovalRequest) {
        self.0.send(request).unwrap();
    }
}
#[tokio::test]
async fn cancel_during_second_verify_approval_revokes_first_allow_once() {
    let mut agent = agent();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent.approver = Arc::new(ChannelApprover(tx));
    let call = verify_call();
    let permissions = agent.ctx.permissions.clone();
    let work = tokio::spawn(async move { agent.request_approval(&call, "Verify").await });
    let first = rx.recv().await.unwrap();
    let key = first.prompt.key.clone();
    first.respond.send(ApprovalDecision::AllowOnce).unwrap();
    let second = rx.recv().await.unwrap();
    work.abort();
    let _ = work.await;
    drop(second);
    let first_path = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
        .join(".ssh/modu-missing-intent-two");
    assert!(
        matches!(permissions.check_read(&first_path),modu_core::Verdict::Ask{key:pending,..} if pending==key)
    );
}

struct PendingRequests {
    requests: tokio::sync::mpsc::UnboundedSender<
        tokio::sync::oneshot::Sender<modu_provider::EventStream>,
    >,
    active: Arc<std::sync::atomic::AtomicUsize>,
}
struct ActiveRequest(Arc<std::sync::atomic::AtomicUsize>);
impl Drop for ActiveRequest {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Provider for PendingRequests {
    fn stream<'a>(
        &'a self,
        _: &'a ChatRequest,
        _: modu_provider::Protocol,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<modu_provider::EventStream, modu_provider::ClientError>>
                + Send
                + 'a,
        >,
    > {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.active.fetch_add(1, Ordering::SeqCst);
        let guard = ActiveRequest(self.active.clone());
        self.requests.send(tx).unwrap();
        Box::pin(async move {
            let _guard = guard;
            rx.await
                .map_err(|_| modu_provider::ClientError::Parse("test request closed".into()))
        })
    }
}

#[tokio::test]
async fn frontend_interrupt_boundary_settles_process_and_nested_agents_before_reset() {
    let mut agent = agent();
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (requests, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    agent.provider = Arc::new(PendingRequests {
        requests,
        active: active.clone(),
    });
    let cleaned = Arc::new(AtomicBool::new(false));
    let guard = Dropped(cleaned.clone());
    let (started, ready) = tokio::sync::oneshot::channel();
    agent
        .ctx
        .processes
        .start(async move {
            let _guard = guard;
            let _ = started.send(());
            std::future::pending::<ToolOutcome>().await
        })
        .await
        .unwrap();
    ready.await.unwrap();
    let receipt = agent
        .launch_child(
            serde_json::json!({"prompt":"child with nested worker","background":true}),
            &mut String::new(),
        )
        .await
        .unwrap();
    let id = serde_json::from_str::<serde_json::Value>(&receipt).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let nested = ToolCall {
        id: "nested".into(),
        name: "Task".into(),
        arguments: r#"{"prompt":"grandchild waits","background":true}"#.into(),
    };
    let events = vec![
        StreamEvent::ToolUseStart {
            id: nested.id.to_string(),
            name: nested.name.to_string(),
        },
        StreamEvent::ToolInputDelta(nested.arguments.to_string()),
        StreamEvent::BlockStop,
        StreamEvent::Done {
            stop_reason: Some("tool_use".into()),
        },
    ];
    first
        .send(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
        .ok()
        .unwrap();
    // Both the child continuation and grandchild must be active before cancel.
    let _child = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let _grandchild = tokio::time::timeout(std::time::Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 2);
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        agent.interrupt_and_settle(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(cleaned.load(Ordering::SeqCst));
    assert_eq!(
        active.load(Ordering::SeqCst),
        0,
        "nested request still alive at acknowledgement boundary"
    );
    assert!(agent.background.status(id).unwrap().settled);
    assert!(agent.background.running_ids().is_empty());
    assert!(agent.ctx.processes.pending_ids().is_empty());
    agent.reset_session().unwrap();
    assert_eq!(active.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn v048_unknown_bulk_cleanup_cannot_reset_session() {
    let mut agent = agent();
    let (tx, rx) = tokio::sync::oneshot::channel();
    agent
        .ctx
        .processes
        .start(async move {
            let _ = tx.send(());
            panic!("synthetic job join panic");
        })
        .await
        .unwrap();
    rx.await.unwrap();
    tokio::task::yield_now().await;
    assert!(agent.interrupt_and_settle().await.is_err());
    assert!(
        agent.reset_session().is_err(),
        "reset must not replace a registry whose cancellation cleanup is unknown"
    );
    let turns = agent.session.turns().count();
    assert!(agent.send("new request", &mut |_| {}).await.is_err());
    assert!(agent.interject("new request", &mut |_| {}).await.is_err());
    assert!(agent.run_goal("new goal", &mut |_| {}).await.is_err());
    agent.active_goal = Some("retained goal".into());
    assert!(agent.interrupt_for_interjection().await.is_err());
    assert_eq!(agent.active_goal.as_deref(), Some("retained goal"));
    assert!(
        agent
            .interject_with_goal("new request", Some("goal"), &mut |_| {})
            .await
            .is_err()
    );
    assert!(agent.resume_goal(&mut |_| {}).await.is_err());
    assert!(agent.drive_inner(&mut |_| {}).await.is_err());
    assert!(agent.review_once(&mut |_| {}).await.is_err());
    assert!(
        agent
            .resume_session(&std::env::temp_dir(), "not-a-real-session")
            .is_err()
    );
    assert_eq!(agent.session.turns().count(), turns);
    assert!(
        agent
            .launch_child(
                serde_json::json!({"prompt":"new child","background":true}),
                &mut String::new()
            )
            .await
            .is_err()
    );
    let target = std::env::temp_dir().join(crate::persist::new_session_id());
    let call = ToolCall {
        id: "write".into(),
        name: "Write".into(),
        arguments: serde_json::json!({"file_path":target,"content":"must not write"})
            .to_string()
            .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(outcome.is_error && outcome.content.contains("cleanup_unverified"));
    assert!(!target.exists());
}

#[tokio::test]
async fn v048_unknown_descendant_blocks_parent_reuse_and_workflow() {
    let mut agent = agent();
    agent
        .background
        .start_with_cleanup(
            700,
            |_| async { Ok("logical work finished".into()) },
            false,
            std::future::ready(crate::background::CleanupOutcome::unverified(
                "synthetic descendant unknown",
            )),
        )
        .unwrap();
    let snapshot = agent
        .background
        .wait(700, std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert!(snapshot.settled);
    let receipt: serde_json::Value =
        serde_json::from_str(&agent.task_receipt(&snapshot, true, 0, 1000)).unwrap();
    assert_eq!(receipt["cleanup_confirmed"], false);
    assert_eq!(receipt["reusable_session"], false);
    assert!(agent.interrupt_and_settle().await.is_err());
    assert!(agent.reset_session().is_err());
    let workflow = ToolCall {
        id: "wf".into(),
        name: "RunWorkflow".into(),
        arguments: serde_json::json!({"tasks":[{"id":"next","prompt":"must not start"}]})
            .to_string()
            .into(),
    };
    let outcome = agent.execute_tool(&workflow, &mut String::new()).await;
    assert!(
        outcome.is_error,
        "unknown descendants must not become completed workflow evidence: {}",
        outcome.content
    );
}

#[tokio::test]
async fn v048_observed_cleanup_deadline_remains_sticky_after_late_monitor_completion() {
    let mut agent = agent();
    let (tx, rx) = tokio::sync::oneshot::channel();
    agent
        .background
        .start_with_cleanup(
            900,
            |_| async { std::future::pending().await },
            false,
            async {
                let _ = rx.await;
                crate::background::CleanupOutcome::confirmed()
            },
        )
        .unwrap();
    assert!(agent.interrupt_and_settle().await.is_err());
    tx.send(()).unwrap();
    let snapshot = agent
        .background
        .wait(900, std::time::Duration::from_secs(1))
        .await
        .unwrap();
    assert!(snapshot.settled && snapshot.cleanup.result().is_err());
    assert!(
        agent.reset_session().is_err(),
        "an observed unknown deadline cannot silently reopen the original session"
    );
}
