//! Real Task dispatch, readable result receipts and TaskResult file-scope regressions.
use super::*;
use std::path::Path;

enum OutputMutation {
    Retarget {
        original: PathBuf,
        moved: PathBuf,
        target: PathBuf,
    },
    Create {
        file: PathBuf,
    },
}
struct FileResultProvider {
    text: String,
    mutation: Mutex<Option<OutputMutation>>,
}
impl Provider for FileResultProvider {
    fn stream<'a>(
        &'a self,
        _: &'a modu_provider::ChatRequest,
        _: modu_provider::Protocol,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<modu_provider::EventStream, modu_provider::ClientError>>
                + Send
                + 'a,
        >,
    > {
        let text = self.text.clone();
        if let Some(mutation) = self.mutation.lock().unwrap().take() {
            match mutation {
                OutputMutation::Retarget {
                    original,
                    moved,
                    target,
                } => {
                    std::fs::rename(&original, moved).unwrap();
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(target, original).unwrap();
                }
                OutputMutation::Create { file } => {
                    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                    std::fs::write(file, "{}\n").unwrap();
                }
            }
        }
        Box::pin(async move {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(modu_provider::StreamEvent::TextDelta(text)),
                Ok(modu_provider::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                }),
            ])) as modu_provider::EventStream)
        })
    }
}

struct ScopeFixture {
    base: PathBuf,
    launch: PathBuf,
    owned: PathBuf,
    peer: PathBuf,
}
impl ScopeFixture {
    fn new() -> Self {
        let base = std::env::temp_dir().join(crate::persist::new_session_id());
        let launch = base.join("launch workspace");
        let owned = base.join("external 项目");
        let peer = base.join("external 项目-other");
        for path in [&launch, &owned, &peer] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(owned.join("result.json"), "{}\n").unwrap();
        std::fs::write(peer.join("result.json"), "{}\n").unwrap();
        Self {
            base,
            launch,
            owned,
            peer,
        }
    }
    fn agent(&self, file: &Path, yolo: bool) -> Agent {
        self.agent_with_mutation(file, yolo, None)
    }
    fn agent_with_mutation(
        &self,
        file: &Path,
        yolo: bool,
        mutation: Option<OutputMutation>,
    ) -> Agent {
        let config = Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("test".into()),
            "MODU_BASE_URL" => Some("https://example.invalid".into()),
            "MODU_MODEL" => Some("test".into()),
            _ => None,
        })
        .unwrap();
        let text = serde_json::json!({"version":1,"conclusion":"delivered","files":[file],
            "evidence":[],"verification":[],"artifacts":[],"unfinished":[]})
        .to_string();
        let agent = Agent::with_provider(
            config,
            self.launch.clone(),
            Arc::new(FileResultProvider {
                text,
                mutation: Mutex::new(mutation),
            }),
        )
        .unwrap();
        agent.set_yolo(yolo);
        agent
    }
    fn task(&self) -> serde_json::Value {
        serde_json::json!({"prompt":"Report the existing owned result file.","context":"fresh",
            "isolation":"none","owned_paths":[self.owned],"result_format":"task_result"})
    }
}
impl Drop for ScopeFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

enum ReceiptReply {
    Pending,
    Text(String),
}
struct ReceiptProvider {
    entered: tokio::sync::Notify,
    replies: Mutex<std::collections::VecDeque<ReceiptReply>>,
}
impl Provider for ReceiptProvider {
    fn stream<'a>(
        &'a self,
        _: &'a modu_provider::ChatRequest,
        _: modu_provider::Protocol,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<modu_provider::EventStream, modu_provider::ClientError>>
                + Send
                + 'a,
        >,
    > {
        let reply = self.replies.lock().unwrap().pop_front().unwrap();
        Box::pin(async move {
            self.entered.notify_one();
            let ReceiptReply::Text(text) = reply else {
                return futures::future::pending().await;
            };
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(modu_provider::StreamEvent::TextDelta(text)),
                Ok(modu_provider::StreamEvent::Done {
                    stop_reason: Some("end_turn".into()),
                }),
            ])) as modu_provider::EventStream)
        })
    }
}
fn receipt_agent(fixture: &ScopeFixture, provider: Arc<ReceiptProvider>) -> Agent {
    let config = Config::from_lookup(|key| match key {
        "MODU_API_KEY" => Some("test".into()),
        "MODU_BASE_URL" => Some("https://example.invalid".into()),
        "MODU_MODEL" => Some("test".into()),
        _ => None,
    })
    .unwrap();
    let agent = Agent::with_provider(config, fixture.launch.clone(), provider).unwrap();
    agent.set_yolo(true);
    agent
}
async fn receipt_control(agent: &Agent, args: serde_json::Value) -> serde_json::Value {
    let outcome = agent
        .task_control(&ToolCall {
            id: "receipt-control".into(),
            name: "TaskControl".into(),
            arguments: args.to_string().into(),
        })
        .await;
    assert!(!outcome.is_error, "{}", outcome.content);
    serde_json::from_str(&outcome.content).unwrap()
}
async fn receipt_pending_job(fixture: &ScopeFixture) -> (Agent, u64) {
    let provider = Arc::new(ReceiptProvider {
        entered: tokio::sync::Notify::new(),
        replies: Mutex::new([ReceiptReply::Pending].into_iter().collect()),
    });
    let agent = receipt_agent(fixture, provider.clone());
    let launched = agent
        .launch_child(
            serde_json::json!({"prompt":"Wait for assigned work.","background":true,
                "read_only":true,"context":"fresh","isolation":"none"}),
            &mut String::new(),
        )
        .await
        .unwrap();
    let launched: serde_json::Value = serde_json::from_str(&launched).unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        provider.entered.notified(),
    )
    .await
    .expect("child provider did not start");
    (agent, launched["task_id"].as_u64().unwrap())
}

#[tokio::test]
async fn task_result_receipt_running_job_does_not_publish_unreadable_handle() {
    let fixture = ScopeFixture::new();
    let (agent, id) = receipt_pending_job(&fixture).await;
    let running =
        receipt_control(&agent, serde_json::json!({"action":"status","task_id":id})).await;
    receipt_control(&agent, serde_json::json!({"action":"cancel","task_id":id})).await;
    assert_eq!(running["status"], "running");
    assert_eq!(running["settled"], false);
    assert!(running["result_id"].is_null(), "{running}");
    assert!(running["next"].as_str().unwrap().contains("wait_any"));
}

#[tokio::test]
async fn task_result_receipt_canceled_job_does_not_publish_unreadable_handle_or_read_hint() {
    let fixture = ScopeFixture::new();
    let (agent, id) = receipt_pending_job(&fixture).await;
    let canceled =
        receipt_control(&agent, serde_json::json!({"action":"cancel","task_id":id})).await;
    assert_eq!(canceled["status"], "canceled");
    assert_eq!(canceled["settled"], true);
    assert_eq!(canceled["reusable_session"], false);
    assert!(canceled["result_id"].is_null(), "{canceled}");
    let hint = canceled["next"].as_str().unwrap();
    assert!(!hint.contains("Use result for details"), "{hint}");
    assert!(hint.contains("omit reuse_agent_id"), "{hint}");
    let status = receipt_control(&agent, serde_json::json!({"action":"status"})).await;
    assert!(status["tasks"][0]["result_id"].is_null(), "{status}");
}

#[tokio::test]
async fn task_result_receipt_failed_job_keeps_readable_original_handle() {
    let fixture = ScopeFixture::new();
    let agent = fixture.agent(&fixture.peer.join("result.json"), true);
    let failed = agent
        .launch_child(fixture.task(), &mut String::new())
        .await
        .unwrap_err();
    let failed: serde_json::Value = serde_json::from_str(&failed).unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["settled"], true);
    assert_eq!(failed["reusable_session"], true);
    let handle = failed["result_id"].as_str().unwrap();
    let read = receipt_control(
        &agent,
        serde_json::json!({"action":"result","artifact_id":handle,"limit":65536}),
    )
    .await;
    assert_eq!(read["artifact_id"], handle);
    assert!(
        read["output"]
            .as_str()
            .unwrap()
            .contains("Subagent failed:")
    );
    assert!(
        read["output"]
            .as_str()
            .unwrap()
            .contains("Original result:")
    );
}

#[tokio::test]
async fn task_result_receipt_completed_job_preserves_historical_handle_after_reuse() {
    let fixture = ScopeFixture::new();
    let provider = Arc::new(ReceiptProvider {
        entered: tokio::sync::Notify::new(),
        replies: Mutex::new(
            [
                ReceiptReply::Text("first résultat α".into()),
                ReceiptReply::Text("second outcome β".into()),
            ]
            .into_iter()
            .collect(),
        ),
    });
    let agent = receipt_agent(&fixture, provider);
    let args = serde_json::json!({"prompt":"Return this result.","read_only":true,
        "context":"fresh","isolation":"none"});
    let first = agent
        .launch_child(args.clone(), &mut String::new())
        .await
        .unwrap();
    let first: serde_json::Value = serde_json::from_str(&first).unwrap();
    let old_handle = first["result_id"].as_str().unwrap().to_owned();
    let mut reused = args;
    reused["reuse_agent_id"] = first["task_id"].clone();
    reused["new_workspace"] = true.into();
    let second = agent
        .launch_child(reused, &mut String::new())
        .await
        .unwrap();
    let second: serde_json::Value = serde_json::from_str(&second).unwrap();
    assert_eq!(first["status"], "completed");
    assert_eq!(first["task_id"], second["task_id"]);
    assert_ne!(first["revision"], second["revision"]);
    assert_ne!(first["result_id"], second["result_id"]);
    let old = receipt_control(
        &agent,
        serde_json::json!({"action":"result","artifact_id":old_handle}),
    )
    .await;
    let new = receipt_control(
        &agent,
        serde_json::json!({"action":"result","artifact_id":second["result_id"]}),
    )
    .await;
    assert_eq!(old["output"], "first résultat α");
    assert_eq!(new["output"], "second outcome β");
    let page = receipt_control(
        &agent,
        serde_json::json!({"action":"result","artifact_id":old_handle,"offset":6,"limit":8}),
    )
    .await;
    assert_eq!(page["output"], "résultat");
    assert_eq!(page["total_chars"], 16);
    let other = receipt_agent(
        &fixture,
        Arc::new(ReceiptProvider {
            entered: tokio::sync::Notify::new(),
            replies: Mutex::new(Default::default()),
        }),
    );
    let denied = other
        .task_control(&ToolCall {
            id: "other-parent-read".into(),
            name: "TaskControl".into(),
            arguments: serde_json::json!({"action":"result","artifact_id":old_handle})
                .to_string()
                .into(),
        })
        .await;
    assert!(denied.is_error);
    assert!(
        denied
            .content
            .contains("unknown artifact in this parent session")
    );
}

#[tokio::test]
async fn task_result_receipt_missing_saved_result_preserves_reusable_session_guidance() {
    let fixture = ScopeFixture::new();
    let provider = Arc::new(ReceiptProvider {
        entered: tokio::sync::Notify::new(),
        replies: Mutex::new(
            [ReceiptReply::Text("completed outcome".into())]
                .into_iter()
                .collect(),
        ),
    });
    let agent = receipt_agent(&fixture, provider);
    let finished = agent
        .launch_child(
            serde_json::json!({"prompt":"Return this result.","read_only":true,
                "context":"fresh","isolation":"none"}),
            &mut String::new(),
        )
        .await
        .unwrap();
    let finished: serde_json::Value = serde_json::from_str(&finished).unwrap();
    // 保留真实已停驻会话，只模拟完整结果登记丢失。
    assert!(
        agent
            .task_pool
            .results
            .lock()
            .unwrap()
            .remove(finished["result_id"].as_str().unwrap())
            .is_some()
    );
    let status = receipt_control(
        &agent,
        serde_json::json!({"action":"status",
        "task_id":finished["task_id"]}),
    )
    .await;
    assert_eq!(status["status"], "completed");
    assert_eq!(status["settled"], true);
    assert_eq!(status["reusable_session"], true);
    assert!(status["result_id"].is_null(), "{status}");
    let hint = status["next"].as_str().unwrap();
    assert!(hint.contains("followup"), "{hint}");
    assert!(!hint.contains("Use result"), "{hint}");
    assert!(!hint.contains("omit reuse_agent_id"), "{hint}");
}

#[tokio::test]
async fn task_output_scope_retains_authorized_external_owned_files() {
    for relative in [false, true] {
        let fixture = ScopeFixture::new();
        let file = if relative {
            PathBuf::from("../external 项目/result.json")
        } else {
            fixture.owned.join("result.json")
        };
        let agent = fixture.agent(&file, true);
        let result = agent.launch_child(fixture.task(), &mut String::new()).await;
        assert!(result.is_ok(), "{}", result.unwrap_err());
        let receipt: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
        assert_eq!(receipt["status"], "completed");
        assert_eq!(
            receipt["result_contract"]["files"],
            serde_json::json!([file])
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn task_output_scope_preserves_permissions_ownership_symlinks_and_isolation() {
    for case in ["unowned", "no-write-grant", "symlink-escape", "isolated"] {
        let fixture = ScopeFixture::new();
        let file = match case {
            "unowned" => fixture.peer.join("result.json"),
            "symlink-escape" => {
                let alias = fixture.owned.join("escaped.json");
                std::os::unix::fs::symlink(fixture.peer.join("result.json"), &alias).unwrap();
                alias
            }
            _ => fixture.owned.join("result.json"),
        };
        let agent = fixture.agent(&file, case != "no-write-grant");
        let mut task = fixture.task();
        if case == "isolated" {
            let run = |args: &[&str]| {
                let output = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&fixture.launch)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            std::fs::write(fixture.launch.join("input.txt"), "input\n").unwrap();
            run(&["init", "-q"]);
            run(&["add", "input.txt"]);
            run(&[
                "-c",
                "user.name=Scope Test",
                "-c",
                "user.email=scope@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ]);
            task["isolation"] = "worktree".into();
        }
        let result = agent.launch_child(task, &mut String::new()).await;
        assert!(
            result.is_err(),
            "{case}: outside output unexpectedly accepted: {result:?}"
        );
        assert!(
            result.unwrap_err().contains("TaskResult file"),
            "{case}: must fail the file boundary, not the fixture"
        );
        if case == "no-write-grant" {
            assert!(
                !agent.ctx.permissions.check_write(&file).is_allowed(),
                "ownership must not grant write permission"
            );
        }
    }
}

#[tokio::test]
async fn task_output_scope_followup_does_not_keep_previous_owned_paths() {
    let fixture = ScopeFixture::new();
    let agent = fixture.agent(&fixture.owned.join("result.json"), true);
    let result = agent
        .launch_child(fixture.task(), &mut String::new())
        .await
        .unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&result).unwrap();
    let mut next = fixture.task();
    next["reuse_agent_id"] = receipt["task_id"].clone();
    next["owned_paths"] = serde_json::json!([fixture.peer]);
    let result = agent.launch_child(next, &mut String::new()).await;
    assert!(
        result.is_err(),
        "a followup may not publish files from its previous ownership scope"
    );
    assert!(result.unwrap_err().contains("TaskResult file"));
}

#[tokio::test]
async fn task_output_scope_workflow_hands_off_declared_external_outputs() {
    let fixture = ScopeFixture::new();
    let file = fixture.owned.join("result.json");
    let agent = fixture.agent(&file, true);
    let mut node = fixture.task();
    node["id"] = "external-delivery".into();
    let call = ToolCall {
        id: "scope-workflow".into(),
        name: "RunWorkflow".into(),
        arguments: serde_json::json!({"tasks":[node]}).to_string().into(),
    };
    let result = agent.run_dag_workflow(&call, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let receipt: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(
        receipt["tasks"][0]["result_contract"]["files"],
        serde_json::json!([file]),
        "{}",
        result.content
    );
}

#[cfg(unix)]
#[tokio::test]
async fn task_output_scope_freezes_root_and_ancestor_before_worker_runs() {
    for ancestor in [false, true] {
        let fixture = ScopeFixture::new();
        let relative = if ancestor {
            "subdir/result.json"
        } else {
            "result.json"
        };
        for root in [&fixture.owned, &fixture.peer] {
            std::fs::create_dir_all(root.join("subdir")).unwrap();
            std::fs::write(root.join(relative), "{}\n").unwrap();
        }
        let file = fixture.owned.join(relative);
        let agent = fixture.agent_with_mutation(
            &file,
            true,
            Some(OutputMutation::Retarget {
                original: fixture.owned.clone(),
                moved: fixture.base.join("original-owned"),
                target: fixture.peer.clone(),
            }),
        );
        let mut task = fixture.task();
        if ancestor {
            task["owned_paths"] = serde_json::json!([fixture.owned.join("subdir")]);
        }
        let result = agent.launch_child(task, &mut String::new()).await;
        assert!(
            result.is_err(),
            "retargeted ownership must not publish an undeclared file: {result:?}"
        );
        assert!(result.unwrap_err().contains("TaskResult file"));
    }
}

#[tokio::test]
async fn task_output_scope_accepts_output_directory_created_during_job() {
    let fixture = ScopeFixture::new();
    let root = fixture.owned.join("new output/nested");
    let file = root.join("result.json");
    assert!(!root.exists());
    let agent = fixture.agent_with_mutation(
        &file,
        true,
        Some(OutputMutation::Create { file: file.clone() }),
    );
    let mut task = fixture.task();
    task["owned_paths"] = serde_json::json!([root]);
    let result = agent.launch_child(task, &mut String::new()).await.unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        receipt["result_contract"]["files"],
        serde_json::json!([file])
    );
}

#[cfg(unix)]
#[tokio::test]
async fn task_output_scope_does_not_gate_plain_text_ownership_on_file_existence() {
    let fixture = ScopeFixture::new();
    let dangling = fixture.owned.join("dangling-output");
    std::os::unix::fs::symlink(fixture.base.join("missing-target"), &dangling).unwrap();
    let agent = fixture.agent(&fixture.owned.join("result.json"), true);
    let mut task = fixture.task();
    task["result_format"] = "text".into();
    task["owned_paths"] = serde_json::json!([dangling]);
    let result = agent.launch_child(task, &mut String::new()).await.unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(receipt["status"], "completed");
    assert!(receipt["result_contract"].is_null());
}

#[cfg(unix)]
#[tokio::test]
async fn task_output_scope_unresolved_ownership_keeps_checkout_result_boundary() {
    let fixture = ScopeFixture::new();
    let dangling = fixture.launch.join("dangling-output");
    std::os::unix::fs::symlink(fixture.base.join("missing-target"), &dangling).unwrap();
    let file = fixture.launch.join("result.json");
    std::fs::write(&file, "{}\n").unwrap();
    let agent = fixture.agent(&file, true);
    let mut task = fixture.task();
    task["owned_paths"] = serde_json::json!([dangling]);
    let result = agent.launch_child(task, &mut String::new()).await.unwrap();
    let receipt: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(
        receipt["result_contract"]["files"],
        serde_json::json!([file])
    );
}

#[cfg(unix)]
#[tokio::test]
async fn task_output_scope_unresolved_external_root_grants_no_extension() {
    let fixture = ScopeFixture::new();
    let missing = fixture.base.join("missing-target");
    let alias = fixture.owned.join("dangling-output");
    std::os::unix::fs::symlink(&missing, &alias).unwrap();
    let file = alias.join("result.json");
    let agent = fixture.agent_with_mutation(
        &file,
        true,
        Some(OutputMutation::Create {
            file: missing.join("result.json"),
        }),
    );
    let mut task = fixture.task();
    task["owned_paths"] = serde_json::json!([alias]);
    let result = agent.launch_child(task, &mut String::new()).await;
    assert!(
        result.is_err(),
        "an initially unknown physical target may not widen output scope: {result:?}"
    );
    assert!(result.unwrap_err().contains("TaskResult file"));
}
