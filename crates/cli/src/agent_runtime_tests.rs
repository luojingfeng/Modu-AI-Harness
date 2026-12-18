//! Runtime regressions at the real agent/provider boundary; no live model requests.
use super::*;
use modu_provider::{ClientError, EventStream, Protocol};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

type Request = (ChatRequest, oneshot::Sender<EventStream>);
struct ControlledProvider(mpsc::UnboundedSender<Request>);
impl Provider for ControlledProvider {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        _: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        let (tx, rx) = oneshot::channel();
        self.0.send((req.clone(), tx)).unwrap();
        Box::pin(async move {
            rx.await
                .map_err(|_| ClientError::Parse("test response channel closed".into()))
        })
    }
}
fn controlled() -> (Agent, mpsc::UnboundedReceiver<Request>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (agent(Arc::new(ControlledProvider(tx))), rx)
}
fn agent(provider: Arc<dyn Provider>) -> Agent {
    let mut config = Config::from_lookup(|key| match key {
        "MODU_API_KEY" => Some("runtime-test-key".into()),
        "MODU_BASE_URL" => Some("https://api.example.test".into()),
        "MODU_MODEL" => Some("runtime-test-model".into()),
        _ => None,
    })
    .unwrap();
    config.review_policy = crate::config::ReviewPolicy::OnMutation;
    // Fast, finite outer recovery so tests exercise the policy without sleeping.
    config.network_retry = crate::config::NetworkRetry {
        max_attempts: Some(2),
        base: Duration::ZERO,
        cap: Duration::ZERO,
    };
    let agent = Agent::with_provider(config, std::env::temp_dir(), provider).unwrap();
    agent.set_yolo(true);
    agent
}
fn events(events: Vec<StreamEvent>) -> EventStream {
    Box::pin(futures::stream::iter(events.into_iter().map(Ok)))
}
fn answer(text: &str) -> EventStream {
    events(vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ])
}
fn text(req: &ChatRequest) -> String {
    req.messages
        .iter()
        .flat_map(|turn| &turn.blocks)
        .filter_map(|block| match block {
            ChatBlock::Text(text) => Some(text.as_ref()),
            ChatBlock::ToolResult { content, .. } => Some(content.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn task_call() -> ToolCall {
    ToolCall {
        id: "spawn-background".into(),
        name: "Task".into(),
        arguments:
            r#"{"prompt":"CHILD_OBJECTIVE inspect only","background":true,"isolation":"none"}"#
                .into(),
    }
}
fn control(id: u64, action: &str) -> ToolCall {
    ToolCall {
        id: "control-background".into(),
        name: "TaskControl".into(),
        arguments: serde_json::json!({"task_id":id,"action":action})
            .to_string()
            .into(),
    }
}
async fn request(rx: &mut mpsc::UnboundedReceiver<Request>) -> Request {
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("agent made no expected request")
        .unwrap()
}
fn assert_pairing(agent: &Agent) {
    let turns: Vec<_> = agent.session.turns().collect();
    modu_core::validate_tool_pairing(&turns).unwrap();
}

struct ContextLimitProvider {
    failures: std::sync::Mutex<std::collections::VecDeque<ClientError>>,
    requests: std::sync::Mutex<Vec<ChatRequest>>,
    replies: modu_provider::Scripted,
}
impl Provider for ContextLimitProvider {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        self.requests.lock().unwrap().push(req.clone());
        if req.system.as_ref() != SUMMARY_SYSTEM_PROMPT
            && let Some(error) = self.failures.lock().unwrap().pop_front()
        {
            return Box::pin(async move { Err(error) });
        }
        self.replies.stream(req, protocol)
    }
}
fn context_error(wrapped: bool) -> ClientError {
    let error = ClientError::Status {
        code: 400,
        body: serde_json::json!({"error": {
            "message": "This model's maximum context length is 1048576 tokens. However, you requested 1048677 tokens (1048677 in the messages, 0 in the completion). Please reduce the length of the messages or completion.",
            "type": "invalid_request_error", "param": null, "code": "invalid_request_error"
        }}).to_string(),
    };
    if wrapped {
        ClientError::RequestFailed {
            source: Box::new(error),
            metrics: Default::default(),
        }
    } else {
        error
    }
}
fn context_limit_agent(errors: Vec<ClientError>) -> (Agent, Arc<ContextLimitProvider>) {
    let provider = Arc::new(ContextLimitProvider {
        failures: std::sync::Mutex::new(errors.into()),
        requests: Default::default(),
        replies: modu_provider::Scripted::new(vec![
            vec![
                StreamEvent::TextDelta(
                    "Old evidence reviewed; continue the outstanding calculation.".into(),
                ),
                StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                },
            ],
            vec![
                StreamEvent::TextDelta("Recovered".into()),
                StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                },
            ],
            vec![
                StreamEvent::TextDelta(
                    "TODO_STATUS: blocked - outstanding calculation still needs evidence".into(),
                ),
                StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                },
            ],
        ]),
    });
    let mut agent = agent(provider.clone());
    agent.config.context_window = 1_048_576;
    agent.session =
        Session::new(agent.config.context_window).with_policy(modu_core::CompactionPolicy {
            min_turns_between: 100,
            ..Default::default()
        });
    agent.push_turn(Turn::user("Calculate every BOQ row from the drawings."));
    agent.push_turn(Turn::new(
        Role::Assistant,
        [Block::Text("Old source evidence A".into())],
        395_400,
    ));
    agent.push_turn(Turn::new(
        Role::Assistant,
        [Block::Text("Old source evidence B".into())],
        395_400,
    ));
    agent.restore_plan(
        Plan::validate(vec![PlanItem {
            step: "Finish remaining BOQ rows".into(),
            status: PlanStatus::InProgress,
        }])
        .unwrap(),
    );
    assert_eq!(
        agent.session.decide(None),
        None,
        "reproduce the 79% local estimate"
    );
    (agent, provider)
}

#[tokio::test]
async fn context_limit_400_compacts_and_retries_preserving_latest_input_and_todo() {
    for wrapped in [false, true] {
        let (mut agent, provider) = context_limit_agent(vec![context_error(wrapped)]);
        let mut shown = String::new();
        let result = agent
            .send("Continue the remaining BOQ work", &mut |s| {
                shown.push_str(s)
            })
            .await;
        assert!(
            result.is_ok(),
            "context rejection was not recovered: {result:?}"
        );
        let requests = provider.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            4,
            "one failed execution, one summary, one recovered execution, one TODO review"
        );
        assert_eq!(requests[1].system.as_ref(), SUMMARY_SYSTEM_PROMPT);
        assert!(requests[2].messages.len() < requests[0].messages.len());
        assert!(text(&requests[2]).contains("Continue the remaining BOQ work"));
        assert!(shown.contains("context compacted"));
        assert!(shown.contains("Recovered"));
        assert!(
            agent
                .plan()
                .unwrap()
                .render()
                .contains("Finish remaining BOQ rows")
        );
        assert_pairing(&agent);
    }
}

#[tokio::test]
async fn context_limit_local_body_guard_still_compacts_and_retries() {
    let (mut agent, provider) = context_limit_agent(vec![ClientError::RequestTooLarge {
        chars: 2000,
        limit: 1000,
    }]);
    assert!(agent.send("Continue", &mut |_| {}).await.is_ok());
    assert_eq!(provider.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn context_limit_recovery_is_bounded_when_the_smaller_request_is_rejected() {
    let (mut agent, provider) = context_limit_agent(vec![context_error(true), context_error(true)]);
    let result = agent.send("Continue", &mut |_| {}).await;
    assert!(result.is_err());
    assert_eq!(
        provider.requests.lock().unwrap().len(),
        3,
        "must not loop on repeated rejections"
    );
}

#[tokio::test]
async fn context_usage_counts_actual_prompt_and_output_once_not_the_cumulative_bill() {
    let usage = Usage {
        input_tokens: 1000,
        cache_read_input_tokens: 4000,
        output_tokens: 500,
        ..Default::default()
    };
    let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
        StreamEvent::TextDelta("ok".into()),
        StreamEvent::Usage(usage),
        StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ]]));
    let mut agent = agent(provider);
    let result = agent.send("short question", &mut |_| {}).await.unwrap();
    assert_eq!(result.usage.prompt_tokens(), 5000);
    assert_eq!(
        agent.session.used_tokens(),
        5500,
        "actual prompt plus actual output, each exactly once"
    );
}

#[tokio::test]
async fn unrelated_400_does_not_compact_or_retry() {
    let (mut agent, provider) = context_limit_agent(vec![ClientError::Status {
        code: 400,
        body: r#"{"error":{"message":"unsupported model","code":"invalid_request_error"}}"#.into(),
    }]);
    assert!(agent.send("Continue", &mut |_| {}).await.is_err());
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn context_limit_without_a_safe_cut_returns_the_original_error() {
    let (mut agent, provider) = context_limit_agent(vec![context_error(true)]);
    agent.session = Session::new(agent.config.context_window);
    let error = agent.send("Continue", &mut |_| {}).await.unwrap_err();
    assert!(error.to_string().contains("1048677"));
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn todo_review_preserves_user_scope_when_compaction_keeps_only_a_draft_summary() {
    let (mut agent, mut rx) = controlled();
    let original =
        "Calculate all 63 steel BOQ items from drawings; reference quantities are comparison only.";
    agent.restore_turns(vec![
        Turn::user(original),
        Turn::new(
            Role::Assistant,
            [Block::Text("Source inspection evidence".into())],
            30_000,
        ),
        Turn::new(
            Role::Assistant,
            [Block::Text(
                "Prepared candidate ledger; actual quantities remain blank.".into(),
            )],
            30_000,
        ),
    ]);
    let summarize = async {
        let (req, tx) = request(&mut rx).await;
        assert!(text(&req).contains(original));
        tx.send(answer(
            "Candidate ledger and blank draft workbook created; next verify their structure.",
        ))
        .ok()
        .unwrap();
    };
    let mut progress = |_: &str| {};
    let (compacted, ()) = tokio::join!(
        agent.compact_now(CompactionTrigger::WindowPressure, &mut progress),
        summarize
    );
    assert!(compacted.unwrap());
    agent.push_turn(Turn::user(format!("{TODO_REVIEW_INTERNAL_PREFIX}\nCurrent TODO candidate: verify the candidate ledger and draft workbook.")));
    let review = agent.build_review_request();
    assert!(
        text(&review).contains(original),
        "completion review lost the user's calculation scope after the summary narrowed it to a draft"
    );
}

#[test]
fn todo_review_keeps_accepted_scope_updates_across_rotation_without_polluting_execution() {
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    agent.push_turn(Turn::user(
        "Calculate all 63 source rows, not reference quantities.",
    ));
    agent.record_steering_inputs(&[
        "Exclude canceled row 63; use revision B for the remaining 62 rows.".into(),
    ]);
    agent.restore_plan(
        Plan::validate(vec![PlanItem {
            step: "Calculate remaining source rows".into(),
            status: PlanStatus::InProgress,
        }])
        .unwrap(),
    );
    assert!(agent.rotate_worker("Continue takeoff"));
    let execution = text(&agent.build_request());
    assert!(!execution.contains("[Completion review: preserved request evidence]"));
    let review = text(&agent.build_review_request());
    assert!(review.contains("Calculate all 63 source rows, not reference quantities."));
    assert!(review.contains("Exclude canceled row 63; use revision B for the remaining 62 rows."));
    assert!(review.contains("Later user corrections or cancellation take precedence"));
}

#[test]
fn todo_review_scope_is_rebuilt_on_disk_resume_and_cleared_for_a_new_session_or_child_job() {
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    let dir = std::env::temp_dir().join(crate::persist::new_session_id());
    let source = crate::persist::SessionLog::open(
        &dir,
        crate::persist::SessionHeader::new(
            "review-scope",
            std::env::temp_dir().to_string_lossy(),
            &agent.config.model,
            agent.config.protocol.as_str(),
        ),
    )
    .unwrap();
    source
        .append(&Turn::user(
            "Original source quantities must be calculated.",
        ))
        .unwrap();
    source
        .append(&Turn::user(format!(
            "{TODO_REVIEW_INTERNAL_PREFIX}\nCheck draft only."
        )))
        .unwrap();
    agent.resume_session(&dir, "review-scope").unwrap();
    assert!(
        agent
            .review_scope
            .render()
            .unwrap()
            .contains("Original source quantities must be calculated.")
    );
    assert!(
        !agent
            .review_scope
            .render()
            .unwrap()
            .contains("Check draft only.")
    );
    let child = agent.make_child("New independent task", None).unwrap();
    assert!(child.review_scope.render().is_none());
    agent.begin_child_job().unwrap();
    assert!(agent.review_scope.render().is_none());
    agent.push_turn(Turn::user("New job requirements"));
    assert!(
        agent
            .review_scope
            .render()
            .unwrap()
            .contains("New job requirements")
    );
    agent.reset_session().unwrap();
    assert!(agent.review_scope.render().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn todo_review_cannot_certify_scope_known_to_exceed_the_archive_budget() {
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![vec![
        StreamEvent::TextDelta("TODO_STATUS: complete".into()),
        StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ]])));
    agent.push_turn(Turn::user("Required outcome. ".repeat(5000)));
    let mut output = String::new();
    let (verdict, _) = agent
        .review_once(&mut |s| output.push_str(s))
        .await
        .unwrap();
    assert_eq!(
        parse_todo_review(&verdict),
        Some(TodoReviewVerdict::Blocked)
    );
    assert!(output.contains("completion remains unverified"));
    // Keep the model's original answer for audit, separately from the host's coverage decision.
    assert!(agent.session.turns().any(|t| {
        t.role() == Role::Assistant
            && t.blocks()
                .iter()
                .any(|b| matches!(b, Block::Text(s) if s.contains("TODO_STATUS: complete")))
    }));
}

fn assert_goal_execution_request(req: &ChatRequest, objective: &str) {
    let last = req
        .messages
        .last()
        .expect("execution has a current instruction");
    assert_eq!(
        last.role,
        ChatRole::User,
        "review verdict cannot remain the execution prompt"
    );
    let instruction = last
        .blocks
        .iter()
        .filter_map(|block| match block {
            ChatBlock::Text(text) => Some(text.as_ref()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        instruction.contains(objective),
        "original goal must survive: {instruction}"
    );
    assert!(
        !instruction.contains("Output exactly one verdict line"),
        "execution inherited review-only instructions"
    );
    assert!(!req.tools.is_empty(), "execution must retain tools");
    assert_ne!(
        req.responses_options.tool_choice,
        modu_provider::ResponsesToolChoice::None
    );
}

async fn goal_review_continuation_case(protocol: Protocol, verdict: &str) {
    let (mut agent, mut rx) = controlled();
    agent.config.protocol = protocol;
    let file = std::env::temp_dir().join(crate::persist::new_session_id());
    let objective = "Finish the remaining calculation and write its result";
    let task = tokio::spawn(async move {
        let result = agent.run_goal(objective, &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("Calculation still needs an output file"))
        .ok()
        .unwrap();
    // The reviewer is a separate read-only agent: fresh context (only its
    // briefing), the goal, the executor's summary marked as a claim, and
    // tools that can look but not change anything.
    let (review, tx) = request(&mut rx).await;
    let brief = text(&review);
    assert!(brief.contains("independent reviewer"), "{brief}");
    assert!(brief.contains(objective), "{brief}");
    assert!(brief.contains("a claim, not evidence"), "{brief}");
    assert!(
        brief.contains("Calculation still needs an output file"),
        "{brief}"
    );
    assert_eq!(
        review
            .messages
            .iter()
            .filter(|m| m.role == ChatRole::User)
            .count(),
        1,
        "the reviewer does not inherit the executor's history"
    );
    let tools: Vec<&str> = review.tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(
        !tools.is_empty()
            && tools
                .iter()
                .all(|t| ["Read", "ReadMany", "Search", "Glob"].contains(t)),
        "{tools:?}"
    );
    tx.send(answer(verdict)).ok().unwrap();
    let (execution, tx) = request(&mut rx).await;
    assert_goal_execution_request(&execution, objective);
    if let Some(reason) = verdict.split_once(" - ").map(|(_, r)| r) {
        assert!(
            text(&execution).contains(reason),
            "the next execution round carries the reviewer's finding"
        );
    }
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "remaining-calculation".into(),
            name: "Write".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"path":file,"content":"2 * 3 = 6\n"}).to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (_, tx) = request(&mut rx).await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "2 * 3 = 6\n");
    tx.send(answer("The remaining result is written"))
        .ok()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("GOAL_STATUS: complete")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    let outcome = result.unwrap();
    assert_eq!(outcome.stop, StopKind::Complete);
    assert_eq!(outcome.iterations, 2);
    assert_pairing(&agent);
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
async fn goal_incomplete_review_resumes_actual_execution() {
    for protocol in [Protocol::OpenAi, Protocol::Responses] {
        goal_review_continuation_case(
            protocol,
            "GOAL_STATUS: incomplete - write the remaining result",
        )
        .await;
    }
}

#[tokio::test]
async fn goal_unparseable_review_resumes_execution_without_claiming_completion() {
    for protocol in [Protocol::OpenAi, Protocol::Responses] {
        goal_review_continuation_case(protocol, "Need more evidence before deciding").await;
    }
}

#[tokio::test]
async fn goal_resume_checkpoint_restores_execution_after_review_history() {
    for completed_rounds in [0, 4] {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        let objective = "Finish every required sheet and workbook";
        let log = crate::persist::SessionLog::open(
            &dir,
            crate::persist::SessionHeader::new(
                "review-resume",
                "/tmp",
                "runtime-test-model",
                "openai",
            ),
        )
        .unwrap();
        log.append(&Turn::user(review_instruction(objective)))
            .unwrap();
        log.append(&Turn::assistant("GOAL_STATUS: incomplete - work remains"))
            .unwrap();
        log.save_goal(&crate::persist::GoalCheckpoint::new(
            objective,
            completed_rounds,
        ))
        .unwrap();
        let (mut agent, mut rx) = controlled();
        let provider = Arc::clone(&agent.provider);
        agent.resume_session(&dir, "review-resume").unwrap();
        agent.provider = provider;
        let task = tokio::spawn(async move {
            let result = agent.resume_goal(&mut |_| {}).await;
            (agent, result)
        });
        let (execution, tx) = request(&mut rx).await;
        assert_goal_execution_request(&execution, objective);
        tx.send(answer("Finished the remaining work")).ok().unwrap();
        let (_, tx) = request(&mut rx).await;
        tx.send(answer("GOAL_STATUS: complete")).ok().unwrap();
        let (_, result) = task.await.unwrap();
        let outcome = result.unwrap().unwrap();
        assert_eq!(outcome.stop, StopKind::Complete);
        assert_eq!(outcome.iterations, completed_rounds + 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn transient_stream_server_error_retries_the_unanswered_round() {
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        vec![StreamEvent::ProviderError {
            kind: "server_error".into(),
            message: "temporary failure".into(),
        }],
        vec![
            StreamEvent::TextDelta("recovered".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ],
    ]));
    let mut agent = agent(provider.clone());
    // The retry waits the policy's backoff before resending.
    agent.config.network_retry.base = Duration::from_millis(50);
    agent.config.network_retry.cap = Duration::from_millis(50);
    let started = std::time::Instant::now();
    let result = agent.send("answer briefly", &mut |_| {}).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(provider.calls(), 2);
    assert!(started.elapsed() >= Duration::from_millis(50));
}

#[tokio::test]
async fn permanent_stream_provider_error_is_not_retried() {
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        vec![StreamEvent::ProviderError {
            kind: "invalid_request".into(),
            message: "bad arguments".into(),
        }],
        vec![StreamEvent::TextDelta("unexpected".into())],
    ]));
    let mut agent = agent(provider.clone());
    assert!(agent.send("answer briefly", &mut |_| {}).await.is_err());
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn transient_server_error_after_partial_output_continues_without_replaying_it() {
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        vec![
            StreamEvent::TextDelta("partial".into()),
            StreamEvent::ProviderError {
                kind: "server_error".into(),
                message: "temporary failure".into(),
            },
        ],
        vec![
            StreamEvent::TextDelta("rest".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ],
    ]));
    let mut agent = agent(provider.clone());
    let mut shown = String::new();
    let result = agent
        .send("answer briefly", &mut |s| shown.push_str(s))
        .await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(provider.calls(), 2);
    assert_eq!(shown.matches("partial").count(), 1);
    assert!(shown.contains("rest"));
}

#[tokio::test]
async fn transient_server_error_respects_configured_retry_cap() {
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        vec![StreamEvent::ProviderError {
            kind: "server_error".into(),
            message: "first".into(),
        }],
        vec![StreamEvent::ProviderError {
            kind: "server_error".into(),
            message: "second".into(),
        }],
    ]));
    let mut agent = agent(provider.clone());
    agent.config.network_retry.max_attempts = Some(1);
    assert!(agent.send("answer briefly", &mut |_| {}).await.is_err());
    assert_eq!(provider.calls(), 2);
}

#[tokio::test]
async fn explicit_workflow_request_has_its_schema_in_the_first_model_request() {
    let (mut agent, mut rx) = controlled();
    agent.tool_catalog =
        crate::tool_catalog::ToolCatalog::new(crate::tool_catalog::CatalogMode::On, 1, 1);
    let task = tokio::spawn(async move {
        let result = agent
            .send("必须实际调用RunWorkflow完成这个DAG", &mut |_| {})
            .await;
        (agent, result)
    });
    let (first, tx) = request(&mut rx).await;
    assert!(
        first
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "RunWorkflow")
    );
    tx.send(answer("complete")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_pairing(&agent);
}

#[tokio::test]
async fn unique_parameter_signature_loads_specialist_before_first_model_request() {
    let (mut agent, mut rx) = controlled();
    agent.tool_catalog =
        crate::tool_catalog::ToolCatalog::new(crate::tool_catalog::CatalogMode::On, 1, 1);
    let task = tokio::spawn(async move {
        agent
            .send(
                "Use the built-in reusable check: command='python -m unittest', inputs=['app'], outputs=[], toolchain=['python']",
                &mut |_| {},
            )
            .await
    });
    let (first, tx) = request(&mut rx).await;
    assert!(
        first
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "Verify")
    );
    tx.send(answer("complete")).ok().unwrap();
    assert!(task.await.unwrap().is_ok());
}

#[tokio::test]
async fn two_unique_schema_fields_load_specialist_before_first_model_request() {
    let (mut agent, mut rx) = controlled();
    agent.tool_catalog =
        crate::tool_catalog::ToolCatalog::new(crate::tool_catalog::CatalogMode::On, 1, 1);
    let task = tokio::spawn(async move {
        agent
            .send(
                "Run the reusable check for input tests: inputs=['app'], toolchain=['python']",
                &mut |_| {},
            )
            .await
    });
    let (first, tx) = request(&mut rx).await;
    assert!(
        first
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "Verify")
    );
    tx.send(answer("complete")).ok().unwrap();
    assert!(task.await.unwrap().is_ok());
}

#[tokio::test]
async fn child_direct_verify_preload_does_not_expand_parent_embedded_tool_request() {
    let (mut parent, mut parent_rx) = controlled();
    parent.tool_catalog =
        crate::tool_catalog::ToolCatalog::new(crate::tool_catalog::CatalogMode::On, 1, 1);
    let parent_task = tokio::spawn(async move {
        let result = parent
            .send(
                "必须实际调用RunWorkflow，子任务prompt：用Verify执行输入校验",
                &mut |_| {},
            )
            .await;
        (parent, result)
    });
    let (first, tx) = request(&mut parent_rx).await;
    assert!(
        first
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "RunWorkflow")
    );
    assert!(
        !first
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "Verify")
    );
    tx.send(answer("complete")).ok().unwrap();
    let (parent, result) = parent_task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_pairing(&parent);

    let (mut child, mut child_rx) = controlled();
    child.tool_catalog =
        crate::tool_catalog::ToolCatalog::new(crate::tool_catalog::CatalogMode::On, 1, 1);
    let child_task = tokio::spawn(async move {
        let result = child
            .send_and_collect("用Verify执行输入校验", &mut |_| {})
            .await;
        (child, result)
    });
    let (first, tx) = request(&mut child_rx).await;
    assert!(
        first
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "Verify")
    );
    tx.send(answer("complete")).ok().unwrap();
    let (child, result) = child_task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_pairing(&child);
}

#[tokio::test]
async fn submitted_stream_transport_failure_preserves_partial_answer_and_continues() {
    let (mut agent, mut rx) = controlled();
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nshort")
            .await
            .unwrap();
    });
    let failure = reqwest::Client::new()
        .get(format!("http://{address}"))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .expect_err("a truncated response body must fail decoding");
    server.await.unwrap();
    assert!(failure.is_body() || failure.is_decode(), "{failure}");
    let interrupted = ClientError::RequestFailed {
        source: Box::new(ClientError::Http(failure)),
        metrics: modu_provider::FailureMetrics {
            transport: "sse",
            stage: modu_provider::RequestStage::Stream,
            submitted: true,
            ..Default::default()
        },
    };
    let task = tokio::spawn(async move {
        let result = agent.send("finish this answer", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::TextDelta("partial result".into())),
        Err(interrupted),
    ])))
    .ok()
    .unwrap();

    let (continuation, tx) = request(&mut rx).await;
    let context = text(&continuation);
    assert!(context.contains("partial result"), "{context}");
    assert!(context.contains("answer cut off"), "{context}");
    tx.send(answer(" completed")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_pairing(&agent);
}

#[tokio::test]
async fn submitted_websocket_interruption_without_text_continues_without_replaying_tools() {
    let (mut agent, mut rx) = controlled();
    let task = tokio::spawn(async move {
        let result = agent.send("complete the report", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    let interrupted = ClientError::RequestFailed {
        source: Box::new(ClientError::StreamInterrupted(
            "Responses WebSocket interrupted before completion; request was not replayed".into(),
        )),
        metrics: modu_provider::FailureMetrics {
            transport: "websocket",
            stage: modu_provider::RequestStage::Stream,
            submitted: true,
            ..Default::default()
        },
    };
    tx.send(Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::ReasoningDelta("unfinished reasoning".into())),
        Err(interrupted),
    ])))
    .ok()
    .unwrap();
    let (continuation, tx) = request(&mut rx).await;
    assert!(text(&continuation).contains("answer cut off"));
    tx.send(answer("Report complete.")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_pairing(&agent);
}

fn steering_transport_failure() -> ClientError {
    ClientError::RequestFailed {
        source: Box::new(ClientError::StreamInterrupted(
            "Responses WebSocket interrupted before completion; request was not replayed".into(),
        )),
        metrics: modu_provider::FailureMetrics {
            transport: "websocket",
            stage: modu_provider::RequestStage::Stream,
            submitted: true,
            ..Default::default()
        },
    }
}

fn assert_user_update(req: &ChatRequest, input: &str, count: usize) {
    assert_eq!(
        req.messages
            .iter()
            .filter(|turn| turn.role == ChatRole::User)
            .flat_map(|turn| &turn.blocks)
            .filter(|block| matches!(block, ChatBlock::Text(value) if value.as_ref() == input))
            .count(),
        count,
        "用户更新必须保留准确次数: {}",
        text(req)
    );
}

#[tokio::test]
async fn steering_transport_continuation_keeps_accepted_and_unconfirmed_updates_once() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (updates, mut updates_rx) = mpsc::unbounded_channel();
    let mut agent = agent(Arc::new(ControlledSteering {
        requests: ControlledProvider(tx),
        updates,
    }));
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
    agent.config.responses_steering_mode = crate::config::NativeAsyncMode::On;
    let handle = agent.steering_handle();
    let task = tokio::spawn(async move {
        let result = agent
            .send_and_collect("finish the report", &mut |_| {})
            .await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    let accepted = tokio::spawn({
        let handle = handle.clone();
        async move { handle.steer("accepted update").await }
    });
    let (input, ack) = updates_rx.recv().await.unwrap();
    assert_eq!(input, "accepted update");
    ack.send(modu_provider::SteerResult::Accepted { id: "s1".into() })
        .unwrap();
    assert!(matches!(
        accepted.await.unwrap().unwrap(),
        modu_provider::SteerResult::Accepted { .. }
    ));
    let pending = tokio::spawn(async move { handle.steer("unconfirmed update").await });
    let (input, ack) = updates_rx.recv().await.unwrap();
    assert_eq!(input, "unconfirmed update");
    drop(ack);
    assert!(pending.await.unwrap().is_err());
    tx.send(Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::SteeringAccepted {
            id: "s1".into(),
            input: "accepted update".into(),
        }),
        Ok(StreamEvent::TextDelta("partial report".into())),
        Err(steering_transport_failure()),
        Ok(StreamEvent::SteeringFailed {
            id: "s1".into(),
            input: "accepted update".into(),
            message: "transport closed".into(),
        }),
    ])))
    .ok()
    .unwrap();
    let (continuation, tx) = request(&mut rx).await;
    assert_user_update(&continuation, "accepted update", 1);
    assert_user_update(&continuation, "unconfirmed update", 1);
    assert!(text(&continuation).contains("partial report"));
    assert!(text(&continuation).contains("answer cut off"));
    tx.send(answer("report complete")).ok().unwrap();
    let (mut agent, result) = task.await.unwrap();
    assert_eq!(result.unwrap().final_text, "report complete");
    assert!(agent.steering_journal.lock().unwrap().is_empty());
    agent.interrupt_turn();
    assert_user_update(&agent.build_request(), "accepted update", 1);
    assert_user_update(&agent.build_request(), "unconfirmed update", 1);
    assert!(updates_rx.try_recv().is_err(), "不得重放原生追加请求");
    assert_pairing(&agent);
}

#[tokio::test]
async fn steering_recovery_owns_updates_before_unpolled_unavailable_and_rejected_ack() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (updates, mut updates_rx) = mpsc::unbounded_channel();
    let mut agent = agent(Arc::new(ControlledSteering {
        requests: ControlledProvider(tx),
        updates,
    }));
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
    agent.config.responses_steering_mode = crate::config::NativeAsyncMode::On;
    let handle = agent.steering_handle();
    let journal = agent.steering_journal.clone();
    let task = tokio::spawn(async move {
        let result = agent.send("finish the task", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    let input = "two distinct updates with identical text";
    let mut unavailable = Box::pin(handle.steer(input));
    let mut rejected = Box::pin(handle.steer(input));
    assert!(futures::poll!(&mut unavailable).is_pending());
    assert!(futures::poll!(&mut rejected).is_pending());
    {
        let entries = journal.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert_ne!(entries[0].0, entries[1].0);
    }
    let (_, ack) = updates_rx.recv().await.unwrap();
    ack.send(modu_provider::SteerResult::Unavailable).unwrap();
    let (_, ack) = updates_rx.recv().await.unwrap();
    ack.send(modu_provider::SteerResult::Rejected {
        message: "not submitted".into(),
    })
    .unwrap();
    // ACK 已就绪，但故意不再 poll 两个 steer future，让恢复分支先原子取走日志。
    assert_eq!(journal.lock().unwrap().len(), 2);
    tx.send(Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::TextDelta("partial answer".into())),
        Err(steering_transport_failure()),
    ])))
    .ok()
    .unwrap();
    let (continuation, tx) = request(&mut rx).await;
    assert!(journal.lock().unwrap().is_empty());
    assert_user_update(&continuation, input, 2);
    assert!(text(&continuation).contains("partial answer"));
    for delivery in [unavailable.await.unwrap(), rejected.await.unwrap()] {
        assert!(
            !matches!(
                delivery,
                modu_provider::SteerResult::Unavailable
                    | modu_provider::SteerResult::Rejected { .. }
            ),
            "恢复已接管的输入不能再次触发 fallback: {delivery:?}"
        );
        assert!(
            !matches!(delivery, modu_provider::SteerResult::Accepted { .. }),
            "本地保留不能冒充远端接受"
        );
    }
    tx.send(answer("completed")).ok().unwrap();
    let (mut agent, result) = task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    agent.interrupt_turn();
    assert_user_update(&agent.build_request(), input, 2);
    assert!(journal.lock().unwrap().is_empty());
    assert!(updates_rx.try_recv().is_err());
    assert_pairing(&agent);
}

#[tokio::test]
async fn steering_fallback_owns_only_its_key_when_it_wins_before_recovery() {
    for fallback in [
        modu_provider::SteerResult::Unavailable,
        modu_provider::SteerResult::Rejected {
            message: "not submitted".into(),
        },
    ] {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (updates, mut updates_rx) = mpsc::unbounded_channel();
        let mut agent = agent(Arc::new(ControlledSteering {
            requests: ControlledProvider(tx),
            updates,
        }));
        agent.config.protocol = Protocol::Responses;
        agent.config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
        agent.config.responses_steering_mode = crate::config::NativeAsyncMode::On;
        let handle = agent.steering_handle();
        let input = "same text, different ownership";
        let mut pending = Box::pin(handle.steer(input));
        let mut fallback_first = Box::pin(handle.steer(input));
        assert!(futures::poll!(&mut pending).is_pending());
        assert!(futures::poll!(&mut fallback_first).is_pending());
        let (_, pending_ack) = updates_rx.recv().await.unwrap();
        let (_, fallback_ack) = updates_rx.recv().await.unwrap();
        let retained_key = agent.steering_journal.lock().unwrap()[0].0.clone();
        fallback_ack.send(fallback.clone()).unwrap();
        assert_eq!(fallback_first.await.unwrap(), fallback);
        assert_eq!(
            agent.steering_journal.lock().unwrap().as_slice(),
            &[(retained_key, input.into())]
        );
        agent.preserve_pending_steering();
        pending_ack
            .send(modu_provider::SteerResult::Unavailable)
            .unwrap();
        let delivery = pending.await.unwrap();
        assert!(
            !matches!(
                delivery,
                modu_provider::SteerResult::Unavailable
                    | modu_provider::SteerResult::Rejected { .. }
                    | modu_provider::SteerResult::Accepted { .. }
            ),
            "另一 key 的恢复归属必须独立: {delivery:?}"
        );
        agent.preserve_pending_steering();
        assert_user_update(&agent.build_request(), input, 1);
        assert!(agent.steering_journal.lock().unwrap().is_empty());
        assert_pairing(&agent);
    }
}

#[tokio::test]
async fn steering_transport_continuation_preserves_tools_and_applied_updates_without_reexecution() {
    let (mut agent, mut rx) = controlled();
    let counter = std::env::temp_dir().join(format!(
        "steering-executions-{}",
        crate::persist::new_session_id()
    ));
    agent.steering_journal.lock().unwrap().extend([
        ("applied".into(), "same update".into()),
        ("pending".into(), "same update".into()),
    ]);
    let task = tokio::spawn(async move {
        let result = agent
            .send_and_collect("run the tool once", &mut |_| {})
            .await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::SteeringApplied {
            id: "s1".into(),
            input: "same update".into(),
        }),
        Ok(StreamEvent::TextDelta("partial tool answer".into())),
        Ok(StreamEvent::ToolUseStart {
            id: "only-once".into(),
            name: "Bash".into(),
        }),
        Ok(StreamEvent::ToolInputDelta(
            serde_json::json!({"command":format!("printf x >> '{}'", counter.display())})
                .to_string(),
        )),
        Err(steering_transport_failure()),
    ])))
    .ok()
    .unwrap();
    let (continuation, tx) = request(&mut rx).await;
    assert_user_update(&continuation, "same update", 2);
    assert!(text(&continuation).contains("partial tool answer"));
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");
    let result_turn = continuation.messages.iter().position(|turn| turn.blocks.iter().any(|block| matches!(block, ChatBlock::ToolResult { call_id, .. } if call_id.as_ref() == "only-once"))).unwrap();
    let update_turn = continuation.messages.iter().position(|turn| turn.role == ChatRole::User && turn.blocks.iter().any(|block| matches!(block, ChatBlock::Text(value) if value.as_ref() == "same update"))).unwrap();
    assert!(result_turn < update_turn);
    tx.send(Box::pin(futures::stream::iter(vec![Err(
        steering_transport_failure(),
    )])))
    .ok()
    .unwrap();
    let (continuation, tx) = request(&mut rx).await;
    assert_user_update(&continuation, "same update", 2);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");
    tx.send(answer("finished")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "x");
    assert!(agent.steering_journal.lock().unwrap().is_empty());
    assert_pairing(&agent);
}

#[tokio::test]
async fn steering_transport_continuation_stops_at_budget_and_retains_last_update() {
    let (mut agent, mut rx) = controlled();
    let journal = agent.steering_journal.clone();
    let task = tokio::spawn(async move {
        let mut output = String::new();
        let result = agent
            .send("finish safely", &mut |text| output.push_str(text))
            .await;
        (agent, result, output)
    });
    for round in 0..=MAX_CUT_CONTINUES {
        let (req, tx) = request(&mut rx).await;
        for previous in 0..round {
            assert_user_update(&req, &format!("update-{previous}"), 1);
        }
        journal
            .lock()
            .unwrap()
            .push((format!("s{round}"), format!("update-{round}")));
        tx.send(Box::pin(futures::stream::iter(vec![Err(
            steering_transport_failure(),
        )])))
        .ok()
        .unwrap();
    }
    let (mut agent, result, output) = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert!(
        output.contains("stopping after 2 automatic recoveries"),
        "{output}"
    );
    assert!(journal.lock().unwrap().is_empty());
    assert_user_update(
        &agent.build_request(),
        &format!("update-{MAX_CUT_CONTINUES}"),
        1,
    );
    agent.interrupt_turn();
    for round in 0..=MAX_CUT_CONTINUES {
        assert_user_update(&agent.build_request(), &format!("update-{round}"), 1);
    }
    assert!(journal.lock().unwrap().is_empty());
    assert!(rx.try_recv().is_err());
    assert_pairing(&agent);
}

#[tokio::test]
async fn steering_transport_continuation_with_tools_also_obeys_failure_budget() {
    let (mut agent, mut rx) = controlled();
    let journal = agent.steering_journal.clone();
    let task = tokio::spawn(async move {
        let mut output = String::new();
        let result = agent
            .send("read evidence", &mut |text| output.push_str(text))
            .await;
        (agent, result, output)
    });
    for round in 0..=MAX_CUT_CONTINUES {
        let (_, tx) = request(&mut rx).await;
        journal
            .lock()
            .unwrap()
            .push((format!("s{round}"), format!("tool-update-{round}")));
        tx.send(Box::pin(futures::stream::iter(vec![
            Ok(StreamEvent::ToolUseStart {
                id: format!("read-{round}"),
                name: "Read".into(),
            }),
            Ok(StreamEvent::ToolInputDelta(
                r#"{"path":"no-such-steering-fixture"}"#.into(),
            )),
            Err(steering_transport_failure()),
        ])))
        .ok()
        .unwrap();
    }
    let (agent, result, output) = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("工具回合的连续断流也必须受预算限制")
        .unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert!(
        output.contains("stopping after 2 automatic recoveries"),
        "{output}"
    );
    assert!(journal.lock().unwrap().is_empty());
    for round in 0..=MAX_CUT_CONTINUES {
        assert_user_update(&agent.build_request(), &format!("tool-update-{round}"), 1);
    }
    assert!(rx.try_recv().is_err());
    assert_pairing(&agent);
}

#[tokio::test]
async fn steering_transport_continuation_does_not_retry_explicit_rejection() {
    let (mut agent, mut rx) = controlled();
    agent
        .steering_journal
        .lock()
        .unwrap()
        .push(("s1".into(), "retain rejected update".into()));
    let task = tokio::spawn(async move {
        let result = agent.send("original task", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::SteeringFailed {
            id: "s1".into(),
            input: "retain rejected update".into(),
            message: "permission denied".into(),
        }),
        Err(steering_transport_failure()),
    ])))
    .ok()
    .unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(matches!(result, Err(AgentError::Refused(_))));
    assert_user_update(&agent.build_request(), "retain rejected update", 1);
    assert!(rx.try_recv().is_err());
    assert_pairing(&agent);
}

#[tokio::test]
async fn dependency_result_handle_is_readable_by_the_receiving_child() {
    let (agent, mut rx) = controlled();
    let first = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&first.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("DEPENDENCY_FULL_EVIDENCE")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let handle = format!("result:{id}:1");
    let child = ToolCall { id:"consumer".into(),name:"Task".into(),arguments:serde_json::json!({"prompt":"inspect dependency","result_ids":[handle],"background":true,"read_only":true}).to_string().into() };
    assert!(
        !agent
            .run_subagent(&child, &mut String::new())
            .await
            .is_error
    );
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "full-result".into(),
            name: "TaskControl".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"action":"result","artifact_id":handle}).to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("DEPENDENCY_FULL_EVIDENCE"));
    tx.send(answer("dependency inspected")).ok().unwrap();
    for id in agent.background.running_ids() {
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn three_readonly_jobs_overlap_and_parent_mutation_proceeds() {
    let (agent, mut rx) = controlled();
    let mut replies = Vec::new();
    for n in 0..3 {
        let call = ToolCall {
            id: format!("reader-{n}").into(),
            name: "Task".into(),
            arguments: serde_json::json!({"prompt":"inspect","read_only":true,"background":true})
                .to_string()
                .into(),
        };
        let out = agent.run_subagent(&call, &mut String::new()).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            serde_json::from_str::<serde_json::Value>(&out.content).unwrap()["worktree"].is_null()
        );
        replies.push(request(&mut rx).await.1);
    }
    let call = ToolCall {
        id: "mutation".into(),
        name: "Bash".into(),
        arguments: r#"{"command":"printf mutation_done"}"#.into(),
    };
    let mut sink = String::new();
    // Read-only children hold `ToolProfile::JobReadOnly` (no Bash/Write/Edit/Verify, inherited
    // by their descendants), so they cannot write and must not block a parent mutation:
    // waiting on them cost hours of wall clock in real takeoff runs.
    let result = tokio::time::timeout(Duration::from_secs(2), agent.execute_tool(&call, &mut sink))
        .await
        .expect("a parent mutation must not wait for read-only children");
    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("mutation_done"));
    assert!(
        agent.background.running_ids().len() >= 3,
        "the readers must still be in flight while the parent writes"
    );
    for tx in replies {
        tx.send(answer("read complete")).ok().unwrap();
    }
}

#[tokio::test]
async fn latency_request_view_keeps_raw_history_and_retrievable_tool_evidence() {
    let (mut agent, _) = controlled();
    agent.config.compaction_latency = Some(modu_core::CompactionLatencyEstimate {
        summary_ms: 1000,
        input_us_per_token: 1,
        remaining_rounds: 2,
        cache_rebuild_ms: 0,
        summary_tokens: 100,
    });
    let call = ToolCall {
        id: "large-read".into(),
        name: "Read".into(),
        arguments: r#"{"file_path":"fixture"}"#.into(),
    };
    agent.record_assistant("", "", &[call]);
    let full = format!("HEAD_EVIDENCE{}TAIL_EVIDENCE", "正文".repeat(20_000));
    agent.record_tool_outcomes(&[ToolOutcome::ok("large-read", full.clone())]);
    let req = agent.build_request();
    let view = text(&req);
    assert!(view.len() < full.len() / 2);
    assert!(view.contains("HEAD_EVIDENCE") && view.contains("TAIL_EVIDENCE"));
    assert!(agent.session.turns().any(|t| {
        t.blocks()
            .iter()
            .any(|b| matches!(b, Block::ToolResult {content,..} if content.as_ref()==full))
    }));
    let handle = view
        .split("artifact_id=")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let result = agent.task_control(&ToolCall { id:"page".into(),name:"TaskControl".into(),arguments:
        serde_json::json!({"action":"result","artifact_id":handle,"offset":20_000,"limit":40}).to_string().into() }).await;
    assert!(!result.is_error, "{}", result.content);
    let page: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(
        page["output"],
        full.chars().skip(20_000).take(40).collect::<String>()
    );
    assert_pairing(&agent);
}

#[tokio::test]
async fn structured_child_result_rejects_invalid_schema_and_preserves_full_result() {
    let (agent, mut rx) = controlled();
    let call = ToolCall { id:"contract".into(),name:"Task".into(),arguments:
        serde_json::json!({"prompt":"return evidence","result_format":"task_result","background":true}).to_string().into() };
    let output = agent.run_subagent(&call, &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer(r#"{"complete":true}"#)).ok().unwrap();
    let (repair, tx) = request(&mut rx).await;
    assert!(text(&repair).contains("failed the TaskResult contract"));
    tx.send(answer(r#"{"complete":true}"#)).ok().unwrap();
    let status = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(status.status, crate::background::TaskStatus::Failed);
    let result = agent.task_control(&control(id, "result")).await;
    assert!(result.content.contains("invalid TaskResult"));
    assert!(result.content.contains("workspace"));
}

#[tokio::test]
async fn structured_child_repairs_one_invalid_final_answer() {
    let (agent, mut rx) = controlled();
    let call = ToolCall { id:"contract-repair".into(),name:"Task".into(),arguments:
        serde_json::json!({"prompt":"inspect evidence","result_format":"task_result","background":true}).to_string().into() };
    let output = agent.run_subagent(&call, &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("Here is the result:\n```json\n{\"version\":1,\"conclusion\":\"done\",\"files\":[],\"evidence\":[],\"verification\":[],\"artifacts\":[],\"unfinished\":[]}\n```"))
        .ok().unwrap();
    let (repair, tx) = request(&mut rx).await;
    assert!(text(&repair).contains("return only one bare JSON object"));
    tx.send(answer(r#"{"version":1,"conclusion":"done","files":[],"evidence":[],"verification":[],"artifacts":[],"unfinished":[]}"#))
        .ok().unwrap();
    let status = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(status.status, crate::background::TaskStatus::Completed);
}

#[tokio::test]
async fn structured_child_accepts_quoted_version_without_bypassing_validation() {
    for invalid_field in [
        None,
        Some("unfinished"),
        Some("artifacts"),
        Some("verification"),
    ] {
        let (agent, mut rx) = controlled();
        let call = ToolCall {
            id: "quoted-result-version".into(),
            name: "Task".into(),
            arguments: serde_json::json!({"prompt":"independently review candidate quantities",
                "result_format":"task_result", "background":true})
            .to_string()
            .into(),
        };
        let output = agent.run_subagent(&call, &mut String::new()).await;
        let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
            .as_u64()
            .unwrap();
        let (_, tx) = request(&mut rx).await;
        let mut result = serde_json::json!({"version":"1","conclusion":"review complete; quantities not approved",
            "files":[],"evidence":["source remains partial"],"verification":[],"artifacts":[],"unfinished":[]});
        let expected_error = match invalid_field {
            Some("unfinished") => {
                result["unfinished"] = serde_json::json!(["requested review still incomplete"]);
                "TaskResult contains unfinished work"
            }
            Some("artifacts") => {
                result["artifacts"] = serde_json::json!(["invented-artifact"]);
                "TaskResult cites an unknown artifact"
            }
            Some("verification") => {
                result["verification"] =
                    serde_json::json!([{"id":"a".repeat(64),"input_version":"a".repeat(64)}]);
                "TaskResult cites an unknown or unsuccessful verification"
            }
            _ => "",
        };
        tx.send(answer(&result.to_string())).ok().unwrap();
        if invalid_field.is_some() {
            let (repair, tx) = request(&mut rx).await;
            assert!(text(&repair).contains(expected_error), "{}", text(&repair));
            tx.send(answer(&result.to_string())).ok().unwrap();
        }
        let settled = agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap();
        let receipt = agent.task_control(&control(id, "result")).await;
        let receipt: serde_json::Value = serde_json::from_str(&receipt.content).unwrap();
        if invalid_field.is_none() {
            assert_eq!(settled.status, crate::background::TaskStatus::Completed);
            assert_eq!(receipt["result_contract"]["version"], 1);
            assert_eq!(
                receipt["result_contract"]["conclusion"],
                result["conclusion"]
            );
            assert!(rx.try_recv().is_err(), "no format-only retry needed");
        } else {
            assert_eq!(settled.status, crate::background::TaskStatus::Failed);
            assert!(receipt["result_contract"].is_null());
            assert!(receipt["output"].as_str().unwrap().contains(expected_error));
        }
    }
}

#[tokio::test]
async fn structured_child_contract_fields_require_explicit_correction() {
    for (invalid_field, correct_result) in [
        ("artifacts", true),
        ("artifacts", false),
        ("evidence", true),
        ("evidence", false),
        ("unfinished", false),
    ] {
        let (mut agent, mut rx) = controlled();
        let dir = PlanWorkDir::new();
        std::fs::write(
            dir.path().join("quantity.json"),
            "{\"status\":\"partial\"}\n",
        )
        .unwrap();
        agent.ctx = build_tool_context(dir.path().to_path_buf());
        let call = ToolCall {
            id: "artifact-guidance".into(),
            name: "Task".into(),
            arguments: serde_json::json!({"prompt":"report the partial calculation",
                "result_format":"task_result", "background":true})
            .to_string()
            .into(),
        };
        let output = agent.run_subagent(&call, &mut String::new()).await;
        let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
            .as_u64()
            .unwrap();
        let (initial, tx) = request(&mut rx).await;
        let path_and_hash = format!("quantity.json — SHA256 {}", "a".repeat(64));
        let mut result = serde_json::json!({"version":1,"conclusion":"partial calculation recorded",
            "files":["quantity.json"],"evidence":[],"verification":[],
            "artifacts":[path_and_hash],"unfinished":[]});
        if invalid_field == "evidence" {
            result["artifacts"] = serde_json::json!([]);
            result["evidence"] =
                serde_json::json!([{"claim":"partial quantity", "details":"not approved"}]);
        }
        if invalid_field == "unfinished" {
            result["artifacts"] = serde_json::json!([]);
            result["unfinished"] = serde_json::json!(["native drawing review remains incomplete"]);
        }
        let expected_error = match invalid_field {
            "artifacts" => "TaskResult cites an unknown artifact",
            "evidence" => "invalid TaskResult: invalid type: map, expected a string",
            _ => "TaskResult contains unfinished work",
        };
        tx.send(answer(&result.to_string())).ok().unwrap();
        let (repair, tx) = request(&mut rx).await;
        let guidance = repair
            .messages
            .iter()
            .flat_map(|turn| &turn.blocks)
            .find_map(|block| match block {
                ChatBlock::Text(value) if value.contains("Your previous final answer failed") => {
                    Some(value.as_ref())
                }
                _ => None,
            })
            .expect("contract repair instruction");
        assert!(guidance.contains(expected_error));
        if invalid_field == "evidence" {
            assert!(
                guidance.contains("evidence, artifacts, and unfinished must be arrays of strings"),
                "{guidance}"
            );
        }
        assert!(guidance.contains("file paths in files"), "{guidance}");
        assert!(guidance.contains("hashes in evidence"), "{guidance}");
        assert!(guidance.contains("artifacts:[]"), "{guidance}");
        assert!(guidance.contains("Do not drop real unfinished work"));
        assert!(text(&initial).contains("host-issued artifact IDs"));
        if correct_result {
            result["artifacts"] = serde_json::json!([]);
            result["evidence"] = serde_json::json!([path_and_hash]);
        }
        tx.send(answer(&result.to_string())).ok().unwrap();
        let settled = agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap();
        let receipt = agent.task_control(&control(id, "result")).await;
        let receipt: serde_json::Value = serde_json::from_str(&receipt.content).unwrap();
        if correct_result {
            assert_eq!(settled.status, crate::background::TaskStatus::Completed);
            assert_eq!(
                receipt["result_contract"]["artifacts"],
                serde_json::json!([])
            );
            assert_eq!(
                receipt["result_contract"]["files"],
                serde_json::json!(["quantity.json"])
            );
            assert_eq!(
                receipt["result_contract"]["evidence"],
                serde_json::json!([path_and_hash])
            );
        } else {
            assert_eq!(settled.status, crate::background::TaskStatus::Failed);
            assert!(receipt["result_contract"].is_null());
            let failure = receipt["output"].as_str().unwrap();
            assert!(failure.contains(expected_error));
            assert!(failure.contains("file paths in files"));
            assert!(failure.contains("Original result:"));
            assert!(failure.contains("quantity.json"));
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("quantity.json")).unwrap(),
            "{\"status\":\"partial\"}\n"
        );
    }
}

#[tokio::test]
async fn structured_child_repairs_invalid_host_verification_evidence() {
    let (agent, mut rx) = controlled();
    let call = ToolCall { id:"evidence-repair".into(),name:"Task".into(),arguments:
        serde_json::json!({"prompt":"inspect evidence","result_format":"task_result","background":true}).to_string().into() };
    let output = agent.run_subagent(&call, &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    let missing = "0".repeat(64);
    let invalid = serde_json::json!({"version":1,"conclusion":"done","files":[],"evidence":[],
        "verification":[{"id":missing,"input_version":missing}],"artifacts":[],"unfinished":[]});
    tx.send(answer(&invalid.to_string())).ok().unwrap();
    let (repair, tx) = request(&mut rx).await;
    assert!(text(&repair).contains("unknown or unsuccessful verification"));
    tx.send(answer(r#"{"version":1,"conclusion":"done","files":[],"evidence":[],"verification":[],"artifacts":[],"unfinished":[]}"#))
        .ok().unwrap();
    let status = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(status.status, crate::background::TaskStatus::Completed);
}

#[tokio::test]
async fn structured_child_repairs_verify_receipt_stale_after_output_change() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    std::fs::write(dir.path().join("input.txt"), "input\n").unwrap();
    std::fs::create_dir(dir.path().join("reports")).unwrap();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall { id:"stale-receipt".into(),name:"Task".into(),arguments:
        serde_json::json!({"prompt":"verify and report","result_format":"task_result","background":true}).to_string().into() };
    let output = agent.run_subagent(&call, &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "verify-input".into(),
            name: "Verify".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"command":"cat input.txt > reports/result.txt",
            "inputs":["input.txt"],"outputs":["reports"],"toolchain":["/bin/sh"]})
            .to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (verified, tx) = request(&mut rx).await;
    let receipt = text(&verified);
    assert!(receipt.contains("reusable=true"), "{receipt}");
    let fingerprint = receipt
        .split("[verification ")
        .nth(1)
        .unwrap()
        .chars()
        .take(64)
        .collect::<String>();
    assert_eq!(fingerprint.len(), 64);
    std::fs::write(
        dir.path().join("reports/result.txt"),
        "changed after Verify\n",
    )
    .unwrap();
    let stale = serde_json::json!({"version":1,"conclusion":"done","files":["reports/result.txt"],
        "evidence":[],"verification":[{"id":fingerprint,"input_version":fingerprint}],
        "artifacts":[],"unfinished":[]});
    tx.send(answer(&stale.to_string())).ok().unwrap();
    let (repair, tx) = request(&mut rx).await;
    assert!(text(&repair).contains("verification is stale"));
    tx.send(answer(r#"{"version":1,"conclusion":"done","files":["reports/result.txt"],"evidence":[],"verification":[],"artifacts":[],"unfinished":[]}"#))
        .ok().unwrap();
    let status = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(status.status, crate::background::TaskStatus::Completed);
    let receipt: serde_json::Value =
        serde_json::from_str(&agent.task_receipt(&status, true, 0, 8192)).unwrap();
    assert_eq!(receipt["verification_receipt"]["current"], false);
    assert!(
        receipt["verification_receipt"]["output"]
            .as_str()
            .unwrap()
            .contains("[verification ")
    );
}

#[tokio::test]
async fn settled_child_exposes_current_verify_receipt_to_parent() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    std::fs::write(dir.path().join("input.txt"), "input\n").unwrap();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "verify-child".into(),
        name: "Task".into(),
        arguments: serde_json::json!({"prompt":"verify input", "background":true})
            .to_string()
            .into(),
    };
    let spawned = agent.run_subagent(&call, &mut String::new()).await;
    assert!(!spawned.is_error, "{}", spawned.content);
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "verify-input".into(),
            name: "Verify".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"command":"cat input.txt", "inputs":["input.txt"],
                "toolchain":["/bin/sh"]})
            .to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (verified, tx) = request(&mut rx).await;
    assert!(text(&verified).contains("[verification "));
    tx.send(answer("input verified")).ok().unwrap();
    let status = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(status.status, crate::background::TaskStatus::Completed);
    let receipt: serde_json::Value =
        serde_json::from_str(&agent.task_receipt(&status, true, 0, 8192)).unwrap();
    let verified = &receipt["verification_receipt"];
    assert_eq!(verified["current"], true);
    assert_eq!(verified["truncated"], false);
    assert!(verified["output"].as_str().unwrap().contains("input\n"));
    assert_eq!(verified["id"].as_str().unwrap().len(), 64);
}

#[tokio::test]
async fn successful_verify_with_missing_output_directory_is_historical() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    std::fs::write(dir.path().join("input.txt"), "input\n").unwrap();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "historical-verify".into(),
        name: "Task".into(),
        arguments: serde_json::json!({"prompt":"verify input once", "background":true})
            .to_string()
            .into(),
    };
    let spawned = agent.run_subagent(&call, &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "verify-input".into(),
            name: "Verify".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"command":"cat input.txt", "inputs":["input.txt"],
                "outputs":["missing_reports"], "toolchain":["/bin/sh"]})
            .to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (verified, tx) = request(&mut rx).await;
    assert!(text(&verified).contains("reusable=false"));
    tx.send(answer("input verified")).ok().unwrap();
    let status = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let receipt: serde_json::Value =
        serde_json::from_str(&agent.task_receipt(&status, true, 0, 8192)).unwrap();
    assert_eq!(receipt["verification_receipt"]["current"], false);
    assert!(
        receipt["verification_receipt"]["output"]
            .as_str()
            .unwrap()
            .contains("input\n")
    );
}

#[tokio::test]
async fn task_control_status_lists_owned_tasks_and_accepts_decimal_string_id() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, finish) = request(&mut rx).await;
    let status = agent
        .task_control(&ToolCall {
            id: "all-status".into(),
            name: "TaskControl".into(),
            arguments: r#"{"action":"status"}"#.into(),
        })
        .await;
    assert!(!status.is_error, "{}", status.content);
    let all: serde_json::Value = serde_json::from_str(&status.content).unwrap();
    assert_eq!(all["tasks"][0]["task_id"], id);
    let status = agent
        .task_control(&ToolCall {
            id: "selected-status".into(),
            name: "TaskControl".into(),
            arguments: serde_json::json!({"action":"status","task_ids":[id,999999]})
                .to_string()
                .into(),
        })
        .await;
    assert!(!status.is_error, "{}", status.content);
    let selected: serde_json::Value = serde_json::from_str(&status.content).unwrap();
    assert_eq!(selected["tasks"][0]["task_id"], id);
    assert!(selected["tasks"][1]["error"].is_string());
    finish.send(answer("done")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let result = agent
        .task_control(&ToolCall {
            id: "string-id".into(),
            name: "TaskControl".into(),
            arguments: serde_json::json!({"action":"result","task_id":id.to_string()})
                .to_string()
                .into(),
        })
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert!(result.content.contains("done"));
}

#[tokio::test]
async fn task_control_wait_defaults_to_a_useful_background_wait() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, finish) = request(&mut rx).await;
    let immediate = agent
        .task_control(&ToolCall {
            id: "explicit-short-wait".into(),
            name: "TaskControl".into(),
            arguments: serde_json::json!({"task_id":id,"action":"wait","wait_ms":0})
                .to_string()
                .into(),
        })
        .await;
    assert!(!immediate.is_error, "{}", immediate.content);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&immediate.content).unwrap()["status"],
        "running"
    );
    let call = control(id, "wait");
    let wait = agent.task_control(&call);
    let complete = async {
        // A normal child may need more than the old ten-second default.
        tokio::time::sleep(Duration::from_millis(10_600)).await;
        assert!(finish.send(answer("done")).is_ok());
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(14), async {
        tokio::join!(wait, complete)
    })
    .await
    .unwrap();
    assert!(!result.is_error, "{}", result.content);
    let receipt: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(receipt["status"], "completed");
    assert_eq!(receipt["output"], "done");
}

#[tokio::test]
async fn readonly_child_may_use_isolated_worktree_without_write_tools() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    std::fs::write(dir.path().join("source.txt"), "source\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "source.txt"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
    }
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall { id:"isolated-reader".into(), name:"Task".into(), arguments:
        serde_json::json!({"prompt":"inspect source","read_only":true,"isolation":"worktree","background":true})
            .to_string().into() };
    let spawned = agent.run_subagent(&call, &mut String::new()).await;
    assert!(!spawned.is_error, "{}", spawned.content);
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (request, finish) = request(&mut rx).await;
    assert!(
        !request
            .tools
            .iter()
            .any(|tool| tool.name.as_ref() == "Bash")
    );
    assert!(text(&request).contains("Bash, Verify, Write, Edit and Process are unavailable"));
    finish.send(answer("inspected")).ok().unwrap();
    assert_eq!(
        agent
            .background
            .wait(id, Duration::from_secs(3))
            .await
            .unwrap()
            .status,
        crate::background::TaskStatus::Completed
    );
}

#[tokio::test]
async fn readonly_child_enforces_capabilities_and_followup_cannot_escalate() {
    let (agent, mut rx) = controlled();
    let call = ToolCall {
        id: "readonly".into(),
        name: "Task".into(),
        arguments: serde_json::json!({"prompt":"inspect","read_only":true,"background":true})
            .to_string()
            .into(),
    };
    let output = agent.run_subagent(&call, &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&output.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (req, tx) = request(&mut rx).await;
    for name in [
        "Write",
        "Edit",
        "Bash",
        "Verify",
        "CodeIntel",
        "Process",
        "RunWorkflow",
    ] {
        assert!(
            !req.tools.iter().any(|t| t.name.as_ref() == name),
            "readonly exposed {name}"
        );
    }
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "forbidden".into(),
            name: "Bash".into(),
        },
        StreamEvent::ToolInputDelta(r#"{"command":"echo ESCALATED"}"#.into()),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("is not available in this session"));
    tx.send(answer("inspection complete")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let escalate = ToolCall { id:"escalate".into(), name:"Task".into(), arguments:
        serde_json::json!({"prompt":"write now","reuse_agent_id":id,"read_only":false,"background":true}).to_string().into() };
    let output = agent.run_subagent(&escalate, &mut String::new()).await;
    assert!(
        output.is_error,
        "followup must not silently acquire write capabilities"
    );
}

#[tokio::test]
async fn reused_worker_new_job_starts_fresh_without_spending_an_identity() {
    let (agent, mut rx) = controlled();
    // The lifetime budget (job protocol): reuse must not spend an identity.
    // Under the interactive concurrent quota a running reuse holds a slot.
    agent.set_subagent_quota_mode(modu_core::QuotaMode::Lifetime);
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (first, tx) = request(&mut rx).await;
    tx.send(answer("FIRST_JOB_PRIVATE_EVIDENCE")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let remaining = agent.swarm.lock().unwrap().remaining_for(None);
    let next = ToolCall {
        id: "next-job".into(),
        name: "Task".into(),
        arguments: serde_json::json!({"prompt":"SECOND_INDEPENDENT_JOB", "reuse_agent_id":id,
            "new_workspace":true,"context":"fresh","background":true})
        .to_string()
        .into(),
    };
    let result = agent.run_subagent(&next, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let (second, tx) = request(&mut rx).await;
    assert!(
        !text(&second).contains("FIRST_JOB_PRIVATE_EVIDENCE"),
        "new job inherited unrelated history"
    );
    assert!(!text(&second).contains("CHILD_OBJECTIVE"));
    assert!(text(&second).contains("SECOND_INDEPENDENT_JOB"));
    assert_ne!(
        first.responses_options.session_id,
        second.responses_options.session_id
    );
    assert_eq!(agent.swarm.lock().unwrap().remaining_for(None), remaining);
    tx.send(answer("SECOND_DONE")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
}

#[tokio::test]
async fn summary_inherits_explicit_request_policy_with_an_independent_session() {
    let (mut agent, mut rx) = controlled();
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
    agent.config.responses_verbosity = Some("low".into());
    agent.config.responses_service_tier = Some("default".into());
    let main_session = agent.transport_session.clone();
    let effort = agent.config.effort;
    let work = tokio::spawn(async move { agent.complete("Summarize", "Previous evidence").await });
    let (req, tx) = request(&mut rx).await;
    assert_eq!(
        req.responses_options.transport,
        modu_provider::ResponsesTransport::WebSocket
    );
    assert_eq!(req.responses_options.verbosity.as_deref(), Some("low"));
    assert_eq!(
        req.responses_options.service_tier.as_deref(),
        Some("default")
    );
    assert!(req.responses_options.session_id.is_some());
    assert_ne!(
        req.responses_options.session_id.as_ref(),
        Some(&main_session)
    );
    assert_eq!(req.effort, effort);
    assert!(req.tools.is_empty());
    assert!(!req.responses_options.async_tool_calls && !req.responses_options.steering);
    tx.send(answer("Summary evidence")).ok().unwrap();
    assert_eq!(work.await.unwrap().unwrap(), "Summary evidence");
}

#[tokio::test]
async fn cancel_parent_task_settles_running_grandchildren_before_returning() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "grand-task".into(),
            name: "Task".into(),
        },
        StreamEvent::ToolInputDelta(
            r#"{"prompt":"GRAND_OBJECTIVE inspect","background":true}"#.into(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (_, child) = request(&mut rx).await;
    let (_, grandchild) = request(&mut rx).await;
    assert_eq!(agent.active_subagents(), 2);
    let canceled = agent.control_subagent(&control(id, "cancel")).await;
    assert!(!canceled.is_error, "{}", canceled.content);
    assert!(agent.background.status(id).unwrap().settled);
    assert!(child.is_closed() && grandchild.is_closed());
    assert_eq!(agent.active_subagents(), 0);
}

#[tokio::test]
async fn task_receipt_reuse_guidance_matches_the_available_child_session() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let canceled_id =
        serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
            .as_u64()
            .unwrap();
    let (_, pending) = request(&mut rx).await;
    let running = agent
        .control_subagent(&control(canceled_id, "status"))
        .await;
    let running: serde_json::Value = serde_json::from_str(&running.content).unwrap();
    assert!(running["next"].as_str().unwrap().contains("wait_any"));

    let canceled = agent
        .control_subagent(&control(canceled_id, "cancel"))
        .await;
    assert!(!canceled.is_error, "{}", canceled.content);
    let canceled: serde_json::Value = serde_json::from_str(&canceled.content).unwrap();
    assert_eq!(canceled["status"], "canceled");
    assert!(
        canceled["next"]
            .as_str()
            .unwrap()
            .contains("omit reuse_agent_id")
    );
    assert_eq!(running["reusable_session"], false);
    assert_eq!(canceled["reusable_session"], false);
    assert!(pending.is_closed());
    let invalid_reuse = ToolCall {
        id: "canceled-followup".into(),
        name: "TaskControl".into(),
        arguments: serde_json::json!({"action":"followup", "task_id":canceled_id,
            "message":"continue canceled work"})
        .to_string()
        .into(),
    };
    assert!(agent.control_subagent(&invalid_reuse).await.is_error);

    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let completed_id =
        serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
            .as_u64()
            .unwrap();
    let (_, response) = request(&mut rx).await;
    response.send(answer("FIRST_RESULT")).ok().unwrap();
    let completed = agent.control_subagent(&control(completed_id, "wait")).await;
    assert!(!completed.is_error, "{}", completed.content);
    let completed: serde_json::Value = serde_json::from_str(&completed.content).unwrap();
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["reusable_session"], true);
    assert!(completed["next"].as_str().unwrap().contains("followup"));

    let followup = ToolCall {
        id: "completed-followup".into(),
        name: "TaskControl".into(),
        arguments: serde_json::json!({"action":"followup", "task_id":completed_id,
            "message":"continue completed work"})
        .to_string()
        .into(),
    };
    let reused = agent.control_subagent(&followup).await;
    assert!(!reused.is_error, "{}", reused.content);
    let (_, response) = request(&mut rx).await;
    let running = agent
        .control_subagent(&control(completed_id, "status"))
        .await;
    let running: serde_json::Value = serde_json::from_str(&running.content).unwrap();
    assert_eq!(running["revision"], 2);
    assert_eq!(running["reusable_session"], false);
    response.send(answer("SECOND_RESULT")).ok().unwrap();
    agent
        .background
        .wait(completed_id, Duration::from_secs(2))
        .await
        .unwrap();
}

#[tokio::test]
async fn task_receipt_reuse_remains_available_after_a_settled_provider_failure() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, response) = request(&mut rx).await;
    response
        .send(events(vec![StreamEvent::ProviderError {
            kind: "invalid_request".into(),
            message: "test provider failure".into(),
        }]))
        .ok()
        .unwrap();
    let failed = agent.control_subagent(&control(id, "wait")).await;
    let failed: serde_json::Value = serde_json::from_str(&failed.content).unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["reusable_session"], true);
    let batch = ToolCall {
        id: "batch-status".into(),
        name: "TaskControl".into(),
        arguments: serde_json::json!({"action":"status", "task_ids":[id]})
            .to_string()
            .into(),
    };
    let status = agent.control_subagent(&batch).await;
    let status: serde_json::Value = serde_json::from_str(&status.content).unwrap();
    assert_eq!(status["tasks"][0]["reusable_session"], true);
    let followup = ToolCall {
        id: "failed-followup".into(),
        name: "TaskControl".into(),
        arguments: serde_json::json!({"action":"followup", "task_id":id,
            "message":"retry after the provider failure"})
        .to_string()
        .into(),
    };
    let reused = agent.control_subagent(&followup).await;
    assert!(!reused.is_error, "{}", reused.content);
    let (_, response) = request(&mut rx).await;
    response.send(answer("RECOVERED")).ok().unwrap();
    let settled = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(settled.status, crate::background::TaskStatus::Completed);
}

#[tokio::test]
async fn followup_reuses_identity_and_restores_earlier_history() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("FIRST_EVIDENCE")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let follow = ToolCall {
        id: "follow".into(),
        name: "TaskControl".into(),
        arguments:
            serde_json::json!({"task_id":id,"action":"followup","message":"SECOND_OBJECTIVE"})
                .to_string()
                .into(),
    };
    let result = agent.control_subagent(&follow).await;
    assert!(!result.is_error, "{}", result.content);
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("FIRST_EVIDENCE"));
    assert!(text(&req).contains("SECOND_OBJECTIVE"));
    tx.send(answer("SECOND_EVIDENCE")).ok().unwrap();
    let done = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(done.revision, 2);
    assert_eq!(agent.swarm.lock().unwrap().total_spawned(), 1);
}

#[tokio::test]
async fn queued_child_message_does_not_cancel_current_request() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    agent
        .background
        .send(id, "QUEUED_FOLLOWUP".into())
        .await
        .unwrap();
    tokio::task::yield_now().await;
    assert!(
        !tx.is_closed(),
        "ordinary message canceled an in-flight model request"
    );
    tx.send(answer("FIRST_WORK_COMPLETED")).ok().unwrap();
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("FIRST_WORK_COMPLETED"));
    assert!(text(&req).contains("QUEUED_FOLLOWUP"));
    tx.send(answer("QUEUE_COMPLETED")).ok().unwrap();
    assert_eq!(
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap()
            .status,
        crate::background::TaskStatus::Completed
    );
}

#[tokio::test]
async fn background_child_allows_parent_progress_and_is_collected_before_final() {
    let (mut agent, mut rx) = controlled();
    let driver = async {
        let (first, tx) = request(&mut rx).await;
        assert!(text(&first).contains("PARENT_OBJECTIVE"));
        let call = task_call();
        tx.send(events(vec![
            StreamEvent::ToolUseStart {
                id: call.id.to_string(),
                name: call.name.to_string(),
            },
            StreamEvent::ToolInputDelta(call.arguments.to_string()),
            StreamEvent::Done {
                stop_reason: Some("tool_calls".into()),
            },
        ]))
        .ok()
        .unwrap();
        let mut child = None;
        let mut parent = None;
        for _ in 0..2 {
            let (req, tx) = request(&mut rx).await;
            if req.messages.first().is_some_and(|t| {
                t.blocks
                    .iter()
                    .any(|b| matches!(b, ChatBlock::Text(s) if s.contains("CHILD_OBJECTIVE")))
            }) {
                child = Some(tx);
            } else {
                parent = Some(tx);
            }
        }
        // Both requests exist while the child has not received any response yet.
        parent
            .unwrap()
            .send(answer("Parent independent work finished"))
            .ok()
            .unwrap();
        child
            .unwrap()
            .send(answer("CHILD_RESULT verified"))
            .ok()
            .unwrap();
        let (req, tx) = request(&mut rx).await;
        assert!(text(&req).contains("CHILD_RESULT verified"));
        tx.send(answer("FINAL with child evidence")).ok().unwrap();
    };
    let work = async {
        agent
            .send_and_collect(
                "PARENT_OBJECTIVE perform independent work and collect child",
                &mut |_| {},
            )
            .await
            .unwrap()
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, driver) })
            .await
            .unwrap();
    assert_eq!(result.final_text, "FINAL with child evidence");
    assert!(!agent.has_pending_work());
    assert_eq!(agent.active_subagents(), 0);
    assert_pairing(&agent);
}

#[tokio::test]
async fn canceled_background_request_keeps_already_reported_billing() {
    let (agent, mut rx) = controlled();
    let result = agent.run_subagent(&task_call(), &mut String::new()).await;
    assert!(!result.is_error);
    let id = *agent
        .pending_background
        .lock()
        .unwrap()
        .iter()
        .next()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    let (seen_tx, seen_rx) = oneshot::channel();
    let stream = futures::stream::iter(vec![Ok(StreamEvent::Usage(Usage {
        input_tokens: 120,
        output_tokens: 13,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        model_ms: 0,
    }))])
    .chain(futures::stream::once(async move {
        let _ = seen_tx.send(());
        std::future::pending::<Result<StreamEvent, ClientError>>().await
    }));
    tx.send(Box::pin(stream)).ok().unwrap();
    tokio::time::timeout(Duration::from_secs(2), seen_rx)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !agent
            .control_subagent(&control(id, "cancel"))
            .await
            .is_error
    );
    assert!(
        agent.background.status(id).unwrap().settled,
        "TaskControl.cancel must await child cleanup before returning"
    );
    let usage = agent.take_subagent_usage();
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.output_tokens, 13);
    assert_eq!(
        agent.take_subagent_usage().input_tokens,
        0,
        "billing must drain exactly once"
    );
}

#[test]
fn native_state_persists_but_is_filtered_after_account_or_model_change() {
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    let raw: Arc<str> =
        r#"{"type":"reasoning","id":"r1","encrypted_content":"opaque-state","summary":[]}"#.into();
    agent.record_assistant_native("visible", "", &[], &[raw], 2);
    let turn = agent.session.turns().last().unwrap();
    let encoded = crate::persist::encode_turn(turn);
    assert!(
        !encoded.contains("runtime-test-key"),
        "origin binding must not persist credentials"
    );
    let parsed = crate::persist::parse_line(&encoded).unwrap();
    let crate::persist::Entry::Turn(restored) = parsed else {
        panic!("turn lost");
    };
    let mut resumed = self::agent(Arc::new(modu_provider::Scripted::new(vec![])));
    resumed.push_turn(restored);
    let count = |agent: &Agent| {
        agent
            .build_request()
            .messages
            .iter()
            .flat_map(|t| &t.blocks)
            .filter(|b| matches!(b, ChatBlock::NativeResponse(_)))
            .count()
    };
    assert_eq!(count(&resumed), 1);
    let req = resumed.build_request();
    for block in req.messages.iter().flat_map(|t| &t.blocks) {
        if let ChatBlock::NativeResponse(raw) = block {
            assert!(!raw.contains("_modu_origin"));
        }
    }
    resumed.config.api_key = "different-account-key".into();
    assert_eq!(count(&resumed), 0);
    resumed.config.api_key = agent.config.api_key.clone();
    resumed.config.model = "different-model".into();
    assert_eq!(count(&resumed), 0);
    resumed.config.model = agent.config.model.clone();
    resumed.config.base_url = "https://different-provider.test".into();
    assert_eq!(count(&resumed), 0);
    assert!(text(&resumed.build_request()).contains("visible"));
}

#[tokio::test]
async fn reset_prevents_old_child_cleanup_from_finishing_reused_id() {
    let (mut agent, mut rx) = controlled();
    assert!(
        !agent
            .run_subagent(&task_call(), &mut String::new())
            .await
            .is_error
    );
    let (_, old_reply) = request(&mut rx).await;
    let old_id = *agent
        .pending_background
        .lock()
        .unwrap()
        .iter()
        .next()
        .unwrap();
    // reset 只接受已结清的会话（与 `session` 的 ResetSession 一致：先 interrupt_and_settle）。
    // 旧子代理的 reply 仍握在手里，之后再 drop——它不许把复用 ID 的新子代理记成完成。
    agent.interrupt_and_settle().await.unwrap();
    agent.reset_session().unwrap();
    assert!(
        !agent
            .run_subagent(&task_call(), &mut String::new())
            .await
            .is_error
    );
    let new_id = *agent
        .pending_background
        .lock()
        .unwrap()
        .iter()
        .next()
        .unwrap();
    assert_eq!(old_id, new_id, "fixture must exercise reused swarm IDs");
    drop(old_reply);
    let (_, new_reply) = request(&mut rx).await;
    assert_eq!(
        agent.active_subagents(),
        1,
        "old canceled child must not finish new child slot"
    );
    new_reply.send(answer("new child completed")).ok().unwrap();
    let snapshot = agent
        .background
        .wait(new_id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(snapshot.status, crate::background::TaskStatus::Completed);
    assert_eq!(agent.active_subagents(), 0);
}

#[tokio::test]
async fn explicit_interrupt_preserves_original_objective_and_completed_tool_pair() {
    let (agent, mut rx) = controlled();
    assert!(
        !agent
            .run_subagent(&task_call(), &mut String::new())
            .await
            .is_error
    );
    let id = *agent
        .pending_background
        .lock()
        .unwrap()
        .iter()
        .next()
        .unwrap();
    let (_, first_reply) = request(&mut rx).await;
    first_reply
        .send(events(vec![
            StreamEvent::ToolUseStart {
                id: "read-before-interjection".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"path":"missing-interjection-fixture.txt"}"#.into()),
            StreamEvent::Done {
                stop_reason: Some("tool_calls".into()),
            },
        ]))
        .ok()
        .unwrap();
    let (before, pending_reply) = request(&mut rx).await;
    assert!(before.messages.iter().flat_map(|t| &t.blocks).any(|b| matches!(b, ChatBlock::ToolResult { call_id, .. } if call_id.as_ref() == "read-before-interjection")));
    let mut send = control(id, "send");
    send.arguments = serde_json::json!({"task_id":id,"action":"send","mode":"interrupt","message":"ADDITIONAL_CONSTRAINT summarize concisely"}).to_string().into();
    assert!(!agent.control_subagent(&send).await.is_error);
    let (after, resumed_reply) = request(&mut rx).await;
    assert!(text(&after).contains("CHILD_OBJECTIVE inspect only"));
    assert!(text(&after).contains("ADDITIONAL_CONSTRAINT"));
    let calls: Vec<_> = after
        .messages
        .iter()
        .flat_map(|t| &t.blocks)
        .filter_map(|b| match b {
            ChatBlock::ToolCall { id, .. } => Some(id.as_ref()),
            _ => None,
        })
        .collect();
    let results: Vec<_> = after
        .messages
        .iter()
        .flat_map(|t| &t.blocks)
        .filter_map(|b| match b {
            ChatBlock::ToolResult { call_id, .. } => Some(call_id.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, ["read-before-interjection"]);
    assert_eq!(results, calls);
    // The interrupted provider future no longer owns its response receiver.
    assert!(pending_reply.send(answer("stale result")).is_err());
    resumed_reply
        .send(answer("updated child result"))
        .ok()
        .unwrap();
    let result = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(result.output.as_deref(), Some("updated child result"));
}

#[tokio::test]
async fn native_async_read_finishes_before_model_stream_ends_and_is_not_repeated() {
    let (mut agent, mut rx) = controlled();
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_async_mode = crate::config::NativeAsyncMode::On;
    let file =
        std::env::temp_dir().join(format!("modu-async-{}", crate::persist::new_session_id()));
    std::fs::write(&file, "EARLY_RESULT").unwrap();
    let args = serde_json::json!({"path":file}).to_string();
    let seen = agent.ctx.seen.clone().unwrap();
    let work = async {
        agent
            .send_and_collect("Read the file and use the result", &mut |_| {})
            .await
            .unwrap()
    };
    let driver = async {
        let (_, tx) = request(&mut rx).await;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        tx.send(Box::pin(futures::stream::unfold(
            event_rx,
            |mut rx| async move { rx.recv().await.map(|e| (e, rx)) },
        )))
        .ok()
        .unwrap();
        event_tx
            .send(Ok(StreamEvent::ToolUseStart {
                id: "early".into(),
                name: "Read".into(),
            }))
            .unwrap();
        event_tx
            .send(Ok(StreamEvent::ToolInputDelta(args.clone())))
            .unwrap();
        event_tx
            .send(Ok(StreamEvent::AsyncToolCall {
                id: "early".into(),
                name: "Read".into(),
                arguments: args,
            }))
            .unwrap();
        // Observe actual tool completion while the provider deliberately keeps its stream open.
        tokio::time::timeout(Duration::from_secs(2), async {
            while seen.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("native async tool never executed while model stream remained open");
        std::fs::write(&file, "LATE_RESULT").unwrap();
        event_tx
            .send(Ok(StreamEvent::TextDelta("Independent model work".into())))
            .unwrap();
        event_tx
            .send(Ok(StreamEvent::Done {
                stop_reason: Some("tool_calls".into()),
            }))
            .unwrap();
        drop(event_tx);
        let (next, tx) = request(&mut rx).await;
        assert!(
            text(&next).contains("EARLY_RESULT"),
            "tool must execute before stream ends"
        );
        assert!(
            !text(&next).contains("LATE_RESULT"),
            "tool must not execute twice"
        );
        tx.send(answer("FINAL read evidence")).ok().unwrap();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(work, driver) })
            .await
            .unwrap();
    std::fs::remove_file(file).unwrap();
    assert_eq!(result.final_text, "FINAL read evidence");
    assert_pairing(&agent);
}

#[tokio::test]
async fn native_async_does_not_cross_mutation_or_run_when_disabled() {
    for enabled in [false, true] {
        let scripted = Arc::new(modu_provider::Scripted::new(vec![vec![
            StreamEvent::ToolUseStart {
                id: "write".into(),
                name: "Write".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"path":"must-not-be-written","content":"x"}"#.into()),
            StreamEvent::ToolUseStart {
                id: "read".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"path":"must-not-be-written"}"#.into()),
            StreamEvent::AsyncToolCall {
                id: "read".into(),
                name: "Read".into(),
                arguments: r#"{"path":"must-not-be-written"}"#.into(),
            },
            StreamEvent::Done {
                stop_reason: Some("tool_calls".into()),
            },
        ]]));
        let mut agent = agent(scripted);
        agent.config.protocol = Protocol::Responses;
        agent.config.responses_async_mode = if enabled {
            crate::config::NativeAsyncMode::On
        } else {
            crate::config::NativeAsyncMode::Off
        };
        let reply = agent.stream_once(&mut |_| {}).await.unwrap();
        assert!(reply.early_outcomes.is_empty());
        assert!(agent.ctx.seen.as_ref().unwrap().is_empty());
        assert_eq!(reply.tool_calls.len(), 2);
    }
}

#[tokio::test]
async fn unsupported_models_use_same_batched_tools_without_native_flags() {
    for model in [
        "deepseek-chat",
        "deepseek-reasoner",
        "qwen3-coder",
        "kimi-k2",
    ] {
        let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.config.model = model.into();
        agent.config.protocol = Protocol::OpenAi;
        let req = agent.build_request();
        assert!(!req.responses_options.async_tool_calls);
        assert!(!req.responses_options.steering);
        for name in ["ReadMany", "Search", "Glob", "TaskControl", "Process"] {
            assert!(
                req.tools.iter().any(|t| t.name.as_ref() == name),
                "{model}: {name}"
            );
        }
        let calls: Vec<_> = ["Search", "Glob", "ReadMany"]
            .into_iter()
            .enumerate()
            .map(|(id, name)| ToolCall {
                id: id.to_string().into(),
                name: name.into(),
                arguments: "{}".into(),
            })
            .collect();
        assert_eq!(tool_batch_groups(&calls).len(), 1);
    }
}

#[tokio::test]
async fn applied_steering_is_archived_without_polluting_final_answer() {
    let input = "Keep all original requirements and also support DeepSeek";
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![vec![
        StreamEvent::SteeringApplied {id:"steer-1".into(),input:input.into()},
        StreamEvent::NativeResponseItem(serde_json::json!({"type":"message","role":"user","content":[{"type":"input_text","text":input}]}).to_string()),
        StreamEvent::TextDelta("DONE".into()),
        StreamEvent::Done {stop_reason:Some("stop".into())},
    ]])));
    agent
        .steering_journal
        .lock()
        .unwrap()
        .push(("local-1".into(), input.into()));
    let result = agent
        .send_and_collect("Original requirements", &mut |_| {})
        .await
        .unwrap();
    assert_eq!(result.final_text, "DONE");
    assert!(agent.steering_journal.lock().unwrap().is_empty());
    assert!(text(&agent.build_request()).contains(input));
    agent
        .steering_journal
        .lock()
        .unwrap()
        .push(("local-2".into(), "Accepted but interrupted update".into()));
    agent.interrupt_turn();
    agent.interrupt_turn();
    assert_eq!(
        text(&agent.build_request())
            .matches("Accepted but interrupted update")
            .count(),
        1
    );
}

#[tokio::test]
async fn failed_accepted_steering_is_retained_instead_of_reporting_completion() {
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![vec![
        StreamEvent::SteeringFailed {
            id: "steer-1".into(),
            input: "Also support DeepSeek".into(),
            message: "cannot apply".into(),
        },
        StreamEvent::TextDelta("incorrect success".into()),
        StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ]])));
    agent
        .steering_journal
        .lock()
        .unwrap()
        .push(("local".into(), "Also support DeepSeek".into()));
    assert!(
        agent
            .send_and_collect("Implement original request", &mut |_| {})
            .await
            .is_err()
    );
    assert!(text(&agent.build_request()).contains("Also support DeepSeek"));
    assert!(agent.steering_journal.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_async_disabled_alone_never_executes_early_read() {
    let file = std::env::temp_dir().join(format!(
        "modu-disabled-async-{}",
        crate::persist::new_session_id()
    ));
    std::fs::write(&file, "must remain unread while streaming").unwrap();
    let arguments = serde_json::json!({"path":file}).to_string();
    let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
        StreamEvent::ToolUseStart {
            id: "only-read".into(),
            name: "Read".into(),
        },
        StreamEvent::ToolInputDelta(arguments.clone()),
        StreamEvent::AsyncToolCall {
            id: "only-read".into(),
            name: "Read".into(),
            arguments,
        },
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]]));
    let mut agent = agent(provider);
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_async_mode = crate::config::NativeAsyncMode::Off;
    let reply = agent.stream_once(&mut |_| {}).await.unwrap();
    assert_eq!(reply.tool_calls.len(), 1);
    assert!(
        reply.early_outcomes.is_empty(),
        "no mutation barrier exists; only Off may prevent early work"
    );
    assert!(agent.ctx.seen.as_ref().unwrap().is_empty());
    std::fs::remove_file(file).unwrap();
}

fn archive_steering(agent: &mut Agent, input: &str) {
    let native = serde_json::json!({"type":"message","role":"user","content":[{"type":"input_text","text":input}]}).to_string();
    agent.record_assistant_native("Updated response", "", &[], &[native.into()], 10);
    agent.record_steering_inputs(&[input.to_owned()]);
}

fn response_wire(agent: &Agent) -> serde_json::Value {
    serde_json::to_value(modu_provider::responses::to_wire(&agent.build_request())).unwrap()
}

fn count_wire_user_text(wire: &serde_json::Value, input: &str) -> usize {
    wire["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| {
            item["role"] == "user"
                && item["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|part| part["text"] == input))
        })
        .count()
}

#[test]
fn steering_retains_user_role_after_model_switch_without_duplicate_native_replay() {
    let input = "Keep the DeepSeek requirements";
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    agent.config.protocol = Protocol::Responses;
    archive_steering(&mut agent, input);
    let wire = response_wire(&agent);
    assert_eq!(
        count_wire_user_text(&wire, input),
        1,
        "native user plus fallback must not duplicate input"
    );
    assert!(!wire.to_string().contains("_modu_steering_copy"));
    assert!(!wire.to_string().contains("_modu_origin"));

    // A restored session must retain both representations and choose at send time.
    let saved: Vec<_> = agent
        .session
        .turns()
        .map(crate::persist::encode_turn)
        .collect();
    agent.session = Session::new(agent.config.context_window);
    for line in saved {
        let crate::persist::Entry::Turn(turn) = crate::persist::parse_line(&line).unwrap() else {
            panic!("missing restored turn")
        };
        agent.push_turn(turn);
    }
    assert_eq!(count_wire_user_text(&response_wire(&agent), input), 1);
    agent.config.model = "different-gpt-model".into();
    assert_eq!(
        count_wire_user_text(&response_wire(&agent), input),
        1,
        "origin change restores User copy"
    );
    agent.config.model = "deepseek-flash".into();
    agent.config.protocol = Protocol::OpenAi;
    let req = agent.build_request();
    assert_eq!(
        req.messages
            .iter()
            .filter(|turn| turn.role == ChatRole::User
                && turn
                    .blocks
                    .iter()
                    .any(|block| matches!(block, ChatBlock::Text(text) if text.as_ref() == input)))
            .count(),
        1
    );
    let wire = serde_json::to_value(modu_provider::openai::to_wire(&req)).unwrap();
    assert_eq!(
        wire["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user"
                && message["content"].to_string().contains(input))
            .count(),
        1
    );
    assert!(!wire.to_string().contains("_modu_steering_copy"));
}

#[test]
fn compaction_restores_user_copy_when_native_steering_item_is_removed() {
    let input = "Preserve the original scope";
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    agent.config.protocol = Protocol::Responses;
    archive_steering(&mut agent, input);
    agent.session.apply(
        &modu_core::CompactionPlan {
            keep_from: 1,
            tokens_to_summarize: 10,
            trigger: CompactionTrigger::WindowPressure,
        },
        Arc::from([Turn::user("Summary of earlier work")]),
    );
    assert_eq!(count_wire_user_text(&response_wire(&agent), input), 1);
    assert!(agent.build_request().messages.iter().any(|turn| {
        turn.role == ChatRole::User
            && turn
                .blocks
                .iter()
                .any(|block| matches!(block, ChatBlock::Text(text) if text.as_ref() == input))
    }));
}

#[test]
fn compaction_does_not_confuse_distinct_steering_events_with_identical_text() {
    let input = "Run the test again";
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    agent.config.protocol = Protocol::Responses;
    archive_steering(&mut agent, input);
    archive_steering(&mut agent, input);
    assert_eq!(count_wire_user_text(&response_wire(&agent), input), 2);
    agent.session.apply(
        &modu_core::CompactionPlan {
            keep_from: 1,
            tokens_to_summarize: 10,
            trigger: CompactionTrigger::WindowPressure,
        },
        Arc::from([Turn::user("Summary of first response")]),
    );
    assert_eq!(
        count_wire_user_text(&response_wire(&agent), input),
        2,
        "first retained User copy must not be suppressed by the second event's identical native text"
    );
}

#[tokio::test]
async fn steering_user_copy_follows_all_tool_results_before_next_request() {
    let input = "Keep this extra user requirement";
    let file = std::env::temp_dir().join(format!(
        "modu-steer-pairing-{}",
        crate::persist::new_session_id()
    ));
    std::fs::write(&file, "read evidence").unwrap();
    let args = serde_json::json!({"path":file}).to_string();
    let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
        StreamEvent::NativeResponseItem(serde_json::json!({"type":"message","role":"user","content":[{"type":"input_text","text":input}]}).to_string()),
        StreamEvent::SteeringApplied {id:"steer-tool".into(),input:input.into()},
        StreamEvent::ToolUseStart {id:"read-steered".into(),name:"Read".into()},
        StreamEvent::ToolInputDelta(args.clone()),
        StreamEvent::NativeResponseItem(serde_json::json!({"type":"function_call","call_id":"read-steered","name":"Read","arguments":args}).to_string()),
        StreamEvent::Done {stop_reason:Some("tool_calls".into())},
    ],vec![
        StreamEvent::TextDelta("FINAL".into()),
        StreamEvent::Done {stop_reason:Some("stop".into())},
    ]]));
    let mut agent = agent(provider);
    agent.config.protocol = Protocol::Responses;
    let result = agent
        .send_and_collect("Read and follow updates", &mut |_| {})
        .await
        .unwrap();
    assert_eq!(result.final_text, "FINAL");
    assert_pairing(&agent);
    let turns: Vec<_> = agent.session.turns().collect();
    let issuing = turns
        .iter()
        .position(|turn| turn.tool_call_ids().any(|id| id == "read-steered"))
        .unwrap();
    let result = turns
        .iter()
        .position(|turn| turn.tool_result_call_ids().any(|id| id == "read-steered"))
        .unwrap();
    let user = turns
        .iter()
        .position(|turn| {
            turn.role() == Role::User
                && turn
                    .blocks()
                    .iter()
                    .any(|block| matches!(block,Block::Text(t) if t.as_ref()==input))
        })
        .unwrap();
    assert!(issuing < result && result < user);
    assert_eq!(count_wire_user_text(&response_wire(&agent), input), 1);
    std::fs::remove_file(file).unwrap();
}

#[tokio::test]
async fn queued_second_turn_accepts_further_updates() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    agent
        .background
        .send(id, "SECOND_OBJECTIVE".into())
        .await
        .unwrap();
    tx.send(answer("FIRST_DONE")).ok().unwrap();
    let (second, tx) = request(&mut rx).await;
    assert!(text(&second).contains("SECOND_OBJECTIVE"));
    agent
        .background
        .send(id, "THIRD_OBJECTIVE".into())
        .await
        .unwrap();
    assert!(!tx.is_closed());
    tx.send(answer("SECOND_DONE")).ok().unwrap();
    let (third, tx) = request(&mut rx).await;
    assert!(text(&third).contains("SECOND_DONE"));
    assert!(text(&third).contains("THIRD_OBJECTIVE"));
    tx.send(answer("THIRD_DONE")).ok().unwrap();
    let done = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(done.settled);
    assert_eq!(done.status, crate::background::TaskStatus::Completed);
}

type SteerRequest = (String, oneshot::Sender<modu_provider::SteerResult>);
struct ControlledSteering {
    requests: ControlledProvider,
    updates: mpsc::UnboundedSender<SteerRequest>,
}
impl Provider for ControlledSteering {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        self.requests.stream(req, protocol)
    }
    fn steer<'a>(
        &'a self,
        _: &'a str,
        input: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<modu_provider::SteerResult, ClientError>> + Send + 'a>>
    {
        let (tx, rx) = oneshot::channel();
        self.updates.send((input.into(), tx)).unwrap();
        Box::pin(async move {
            rx.await
                .map_err(|_| ClientError::Parse("ACK dropped".into()))
        })
    }
}

#[tokio::test]
async fn native_child_steering_keeps_polling_stream_while_waiting_for_ack() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let (updates, mut updates_rx) = mpsc::unbounded_channel::<SteerRequest>();
    let mut agent = agent(Arc::new(ControlledSteering {
        requests: ControlledProvider(tx),
        updates,
    }));
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
    agent.config.responses_steering_mode = crate::config::NativeAsyncMode::On;
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, response) = request(&mut requests).await;
    // Like the WS adapter, ACK delivery needs the response stream to be polled.
    let ack_stream = futures::stream::once(async move {
        let (input, ack) = updates_rx.recv().await.unwrap();
        assert_eq!(input, "NATIVE_UPDATE");
        ack.send(modu_provider::SteerResult::Accepted { id: "ack-1".into() })
            .unwrap();
        Ok(StreamEvent::SteeringApplied {
            id: "ack-1".into(),
            input,
        })
    })
    .chain(answer("NATIVE_DONE"));
    response.send(Box::pin(ack_stream)).ok().unwrap();
    agent
        .background
        .deliver(
            id,
            "NATIVE_UPDATE".into(),
            crate::background::DeliveryMode::Steer,
        )
        .await
        .unwrap();
    let done = agent
        .background
        .wait(id, Duration::from_millis(500))
        .await
        .unwrap();
    assert!(done.settled, "ACK wait suspended the stream consumer");
    assert_eq!(done.status, crate::background::TaskStatus::Completed);
    assert!(
        requests.try_recv().is_err(),
        "accepted native input was redundantly sent in another request"
    );
}

#[tokio::test]
async fn tool_search_activates_definition_in_next_request_with_stable_system_prefix() {
    let mut agent = agent(Arc::new(modu_provider::Scripted::new(vec![])));
    agent.tool_catalog =
        crate::tool_catalog::ToolCatalog::new(crate::tool_catalog::CatalogMode::On, 1, 1);
    let before = agent.build_request();
    assert!(!before.tools.iter().any(|t| t.name.as_ref() == "CodeIntel"));
    let call = ToolCall {
        id: "discover".into(),
        name: "ToolSearch".into(),
        arguments: r#"{"query":"CodeIntel"}"#.into(),
    };
    let result = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let after = agent.build_request();
    assert!(after.tools.iter().any(|t| t.name.as_ref() == "CodeIntel"));
    assert_eq!(before.system, after.system);
}

#[test]
fn same_process_polls_are_ordered_but_distinct_handles_overlap() {
    let calls: Vec<_> = ["a", "b", "a"]
        .into_iter()
        .enumerate()
        .map(|(id, handle)| ToolCall {
            id: id.to_string().into(),
            name: "Process".into(),
            arguments: serde_json::json!({"action":"poll", "session_id":handle})
                .to_string()
                .into(),
        })
        .collect();
    assert_eq!(
        tool_batch_groups(&calls)
            .iter()
            .map(|g| g.len())
            .collect::<Vec<_>>(),
        vec![2, 1]
    );
}

#[tokio::test]
async fn child_finishing_before_steering_ack_reports_unconfirmed_instead_of_success() {
    let (tx, mut requests) = mpsc::unbounded_channel();
    let (updates, mut updates_rx) = mpsc::unbounded_channel::<SteerRequest>();
    let mut agent = agent(Arc::new(ControlledSteering {
        requests: ControlledProvider(tx),
        updates,
    }));
    agent.config.protocol = Protocol::Responses;
    agent.config.responses_transport = modu_provider::ResponsesTransport::WebSocket;
    agent.config.responses_steering_mode = crate::config::NativeAsyncMode::On;
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, response) = request(&mut requests).await;
    let withheld = Arc::new(Mutex::new(None));
    let keep_ack = withheld.clone();
    let stream = futures::stream::once(async move {
        let (_, ack) = updates_rx.recv().await.unwrap();
        *keep_ack.lock().unwrap() = Some(ack);
        Ok(StreamEvent::TextDelta("ANSWER_BEFORE_UPDATE".into()))
    })
    .chain(events(vec![StreamEvent::Done {
        stop_reason: Some("stop".into()),
    }]));
    response.send(Box::pin(stream)).ok().unwrap();
    agent
        .background
        .deliver(
            id,
            "UNCONFIRMED_UPDATE".into(),
            crate::background::DeliveryMode::Steer,
        )
        .await
        .unwrap();
    let done = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(done.settled);
    assert_eq!(done.status, crate::background::TaskStatus::Failed);
    assert!(
        done.output
            .unwrap()
            .contains("steering completion is unconfirmed")
    );
    assert!(
        requests.try_recv().is_err(),
        "unknown native submission must not be automatically resent"
    );
    let follow = ToolCall { id: "inspect".into(), name: "TaskControl".into(), arguments: serde_json::json!({"task_id":id,"action":"followup","message":"Explicitly inspect the retained update"}).to_string().into() };
    assert!(!agent.control_subagent(&follow).await.is_error);
    let (req, tx) = request(&mut requests).await;
    assert!(text(&req).contains("UNCONFIRMED_UPDATE"));
    tx.send(answer("INSPECTED")).ok().unwrap();
    assert!(
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap()
            .settled
    );
}

#[tokio::test]
async fn reused_shared_child_cannot_claim_worktree_isolation_without_replacing_workspace() {
    let (agent, mut rx) = controlled();
    let spawned = agent.run_subagent(&task_call(), &mut String::new()).await;
    let id = serde_json::from_str::<serde_json::Value>(&spawned.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("SHARED_DONE")).ok().unwrap();
    assert!(
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap()
            .settled
    );
    let call = ToolCall { id: "isolated-reuse".into(), name: "Task".into(), arguments: serde_json::json!({"prompt":"ISOLATED_EDIT", "reuse_agent_id":id,"isolation":"worktree","background":true}).to_string().into() };
    let rejected = agent.run_subagent(&call, &mut String::new()).await;
    assert!(rejected.is_error);
    assert!(rejected.content.contains("new_workspace:true"));
    assert!(rx.try_recv().is_err());
    let follow = ToolCall {
        id: "valid-reuse".into(),
        name: "TaskControl".into(),
        arguments:
            serde_json::json!({"task_id":id,"action":"followup","message":"CONTINUE_SHARED"})
                .to_string()
                .into(),
    };
    assert!(!agent.control_subagent(&follow).await.is_error);
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("STILL_REUSABLE")).ok().unwrap();
    assert!(
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap()
            .settled
    );
}

#[tokio::test]
async fn standalone_task_validates_and_hands_off_owned_paths() {
    let (agent, mut rx) = controlled();
    let invalid = serde_json::json!({"prompt":"TASK_WITH_OWNERSHIP", "background":true, "owned_paths":["../other-project"]});
    assert!(
        agent
            .launch_child(invalid, &mut String::new())
            .await
            .is_err()
    );
    assert_eq!(agent.swarm.lock().unwrap().total_spawned(), 0);
    let valid = serde_json::json!({"prompt":"TASK_WITH_OWNERSHIP", "background":true, "owned_paths":["src/runtime.rs"]});
    let spawned = agent.launch_child(valid, &mut String::new()).await.unwrap();
    let id = serde_json::from_str::<serde_json::Value>(&spawned).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("Owned paths: src/runtime.rs"));
    assert!(text(&req).contains("Only change owned paths"));
    assert!(text(&req).contains("Isolation: none (existing workspace)"));
    assert!(text(&req).contains("a Git repository or worktree is not a prerequisite"));
    assert!(!text(&req).contains("does not replace worktree isolation"));
    tx.send(answer("OWNERSHIP_ACKNOWLEDGED")).ok().unwrap();
    assert!(
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap()
            .settled
    );
}

#[tokio::test]
async fn task_creation_accepts_missing_null_zero_and_only_positive_ids_reuse() {
    let (agent, mut rx) = controlled();
    let mut ids = Vec::new();
    for value in [
        None,
        Some(serde_json::Value::Null),
        Some(serde_json::json!(0)),
    ] {
        let mut args = serde_json::json!({"prompt":"NEW_CHILD", "background":true});
        if let Some(value) = value {
            args["reuse_agent_id"] = value;
        }
        let call = ToolCall {
            id: "creation".into(),
            name: "Task".into(),
            arguments: args.to_string().into(),
        };
        let out = agent.run_subagent(&call, &mut String::new()).await;
        assert!(!out.is_error, "{}", out.content);
        let id = serde_json::from_str::<serde_json::Value>(&out.content).unwrap()["task_id"]
            .as_u64()
            .unwrap();
        assert!(
            id > 0,
            "zero is reserved for the root, never a child identity"
        );
        assert!(!ids.contains(&id));
        ids.push(id);
        let (_, tx) = request(&mut rx).await;
        tx.send(answer("CHILD_HISTORY")).ok().unwrap();
        assert!(
            agent
                .background
                .wait(id, Duration::from_secs(2))
                .await
                .unwrap()
                .settled
        );
    }
    let args =
        serde_json::json!({"prompt":"REUSE_CHILD","background":true,"reuse_agent_id":ids[0]});
    let call = ToolCall {
        id: "reuse".into(),
        name: "Task".into(),
        arguments: args.to_string().into(),
    };
    let reused = agent.run_subagent(&call, &mut String::new()).await;
    assert!(!reused.is_error, "{}", reused.content);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&reused.content).unwrap()["task_id"].as_u64(),
        Some(ids[0])
    );
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("CHILD_HISTORY"));
    tx.send(answer("REUSED_DONE")).ok().unwrap();
    agent
        .background
        .wait(ids[0], Duration::from_secs(2))
        .await
        .unwrap();
    let unknown = ToolCall {
        id: "unknown".into(),
        name: "Task".into(),
        arguments: r#"{"prompt":"new","background":true,"reuse_agent_id":999999}"#.into(),
    };
    let out = agent.run_subagent(&unknown, &mut String::new()).await;
    assert!(out.is_error);
    assert!(
        out.content.contains("999999") && out.content.contains("omit reuse_agent_id"),
        "{}",
        out.content
    );
    assert_eq!(
        agent.swarm.lock().unwrap().total_spawned(),
        3,
        "reuse and invalid IDs cannot allocate hidden child identities"
    );
}

#[tokio::test]
async fn independent_review_reused_reader_worktree_writer_does_not_block_parent() {
    let workspace = std::env::temp_dir().join(format!(
        "modu-review-reused-reader-{}",
        crate::persist::new_session_id()
    ));
    std::fs::create_dir(&workspace).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(workspace.clone());
    std::fs::write(workspace.join("source.txt"), "protected source\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "source.txt"],
        vec![
            "-c",
            "user.name=Review Test",
            "-c",
            "user.email=review@example.invalid",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&workspace)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let (mut agent, mut rx) = controlled();
    agent.ctx = build_tool_context(workspace.clone());
    agent.set_yolo(true);
    let start = ToolCall {
        id: "shared-reader".into(),
        name: "Task".into(),
        arguments:
            serde_json::json!({"prompt":"inspect source", "read_only":true, "background":true})
                .to_string()
                .into(),
    };
    let result = agent.run_subagent(&start, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let id = serde_json::from_str::<serde_json::Value>(&result.content).unwrap()["task_id"]
        .as_u64()
        .unwrap();
    let (_, finish_reader) = request(&mut rx).await;
    finish_reader.send(answer("inspected")).ok().unwrap();
    assert!(
        agent
            .background
            .wait(id, Duration::from_secs(2))
            .await
            .unwrap()
            .settled
    );
    let reuse = ToolCall {
        id: "isolated-writer".into(),
        name: "Task".into(),
        arguments:
            serde_json::json!({"prompt":"edit only your isolated checkout", "reuse_agent_id":id,
            "new_workspace":true, "isolation":"worktree", "read_only":false, "background":true})
            .to_string()
            .into(),
    };
    let result = agent.run_subagent(&reuse, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let (req, finish_writer) = request(&mut rx).await;
    assert!(req.tools.iter().any(|tool| tool.name.as_ref() == "Bash"));
    let mutation = ToolCall {
        id: "parent-work".into(),
        name: "Bash".into(),
        arguments: r#"{"command":"printf independent-parent > parent.txt"}"#.into(),
    };
    let mut sink = String::new();
    let outcome = tokio::time::timeout(Duration::from_secs(1), agent.execute_tool(&mutation, &mut sink)).await
        .expect("an old shared-reader record must not block parent writes while the reused worker is isolated");
    assert!(!outcome.is_error, "{}", outcome.content);
    assert_eq!(
        std::fs::read_to_string(workspace.join("parent.txt")).unwrap(),
        "independent-parent"
    );
    finish_writer
        .send(answer("isolated work done"))
        .ok()
        .unwrap();
    assert!(
        agent
            .background
            .wait(id, Duration::from_secs(3))
            .await
            .unwrap()
            .settled
    );
}

#[tokio::test]
async fn parent_mutation_waits_for_shared_writable_child() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    agent.set_yolo(true);
    let child = ToolCall {
        id: "shared-writer".into(),
        name: "Task".into(),
        arguments: serde_json::json!({"prompt":"produce a report", "background":true})
            .to_string()
            .into(),
    };
    let result = agent.run_subagent(&child, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let (_, finish_child) = request(&mut rx).await;
    let parent_write = ToolCall {
        id: "parent-write".into(),
        name: "Write".into(),
        arguments: r#"{"path":"parent.txt","content":"parent work"}"#.into(),
    };
    let mut sink = String::new();
    let write = agent.execute_tool(&parent_write, &mut sink);
    tokio::pin!(write);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut write)
            .await
            .is_err(),
        "parent write must wait while a shared child can write"
    );
    finish_child.send(answer("report ready")).ok().unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(3), write)
        .await
        .unwrap();
    assert!(!outcome.is_error, "{}", outcome.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("parent.txt")).unwrap(),
        "parent work"
    );
}

fn plan_actions(status: &str, actions: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "plan-work".into(),
        name: "UpdatePlan".into(),
        arguments:
            serde_json::json!({"plan":[{"step":"Deliver files","status":status}],"actions":actions})
                .to_string()
                .into(),
    }
}

#[tokio::test]
async fn plan_actions_write_then_read_in_one_dispatch_without_bypassing_review() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = plan_actions(
        "completed",
        serde_json::json!([
            {"tool":"Write","args":{"path":"out/a.txt","content":"first\n"}},
            {"tool":"Write","args":{"path":"out/b.txt","content":"second\n"}},
            {"tool":"ReadMany","args":{"files":[{"path":"out/a.txt"},{"path":"out/b.txt"}]}}
        ]),
    );
    let result = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("out/b.txt")).unwrap(),
        "second\n"
    );
    assert!(result.content.contains("first") && result.content.contains("second"));
    assert!(agent.pending_completed_plan().is_some());
    assert!(!agent.plan_for_display().is_some_and(|p| p.is_complete()));
    assert!(
        agent
            .mutation_seen
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[tokio::test]
async fn plan_actions_verify_runs_through_the_normal_evidence_path() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    std::fs::write(dir.path().join("input.txt"), "verified input\n").unwrap();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = plan_actions(
        "in_progress",
        serde_json::json!([
            {"tool":"Verify","args":{"command":"cat input.txt", "inputs":["input.txt"], "toolchain":["/bin/sh"]}},
            {"tool":"Read","args":{"path":"input.txt"}}
        ]),
    );
    let result = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!result.is_error, "{}", result.content);
    let body: serde_json::Value = serde_json::from_str(&result.content).unwrap();
    let actions = body["actions"].as_array().unwrap();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0]["tool"], "Verify");
    assert_eq!(actions[0]["status"], "success");
    assert!(
        actions[0]["content"]
            .as_str()
            .unwrap()
            .contains("[verification ")
    );
    assert_eq!(actions[1]["tool"], "Read");
    assert!(
        actions[1]["content"]
            .as_str()
            .unwrap()
            .contains("verified input")
    );
}

#[tokio::test]
async fn plan_actions_reject_invalid_or_unavailable_actions_before_any_effect() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    for bad in [
        serde_json::json!({"tool":"UpdatePlan","args":{}}),
        serde_json::json!({"tool":"Verify","args":{}}),
        serde_json::json!({"tool":"Write","args":"invalid"}),
    ] {
        let call = plan_actions(
            "completed",
            serde_json::json!([{"tool":"Write","args":{"path":"must-not-exist","content":"bad"}},bad]),
        );
        assert!(agent.execute_tool(&call, &mut String::new()).await.is_error);
        assert!(!dir.path().join("must-not-exist").exists());
        assert!(agent.pending_completed_plan().is_none());
    }
    agent.tools.remove("Write");
    let call = plan_actions(
        "completed",
        serde_json::json!([{"tool":"Write","args":{"path":"must-not-exist","content":"bad"}}]),
    );
    assert!(agent.execute_tool(&call, &mut String::new()).await.is_error);
    assert!(!dir.path().join("must-not-exist").exists());
}

#[tokio::test]
async fn plan_actions_stop_on_error_and_do_not_commit_completion() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = plan_actions(
        "completed",
        serde_json::json!([
            {"tool":"Write","args":{"path":"kept","content":"valid"}},
            {"tool":"Read","args":{"path":"missing"}},
            {"tool":"Write","args":{"path":"skipped","content":"bad"}}
        ]),
    );
    let result = agent.execute_tool(&call, &mut String::new()).await;
    assert!(result.is_error, "{}", result.content);
    assert!(dir.path().join("kept").exists());
    assert!(!dir.path().join("skipped").exists());
    assert!(result.content.contains("skipped"));
    assert!(agent.pending_completed_plan().is_none());
}

#[tokio::test]
async fn known_final_check_can_follow_writes_in_the_same_batch() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "write-then-check".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[{"step":"Deliver and verify","status":"in_progress"}],
            "complete_after_success":true,
            "actions":[
                {"tool":"Write","args":{"path":"report.txt","content":"checked"}},
                {"tool":"Bash","args":{"command":"test \"$(cat report.txt)\" = checked"}}
            ]
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
    assert_eq!(receipt["actions"][0]["status"], "success");
    assert_eq!(receipt["actions"][1]["status"], "success");
    assert_eq!(receipt["completion_review_pending"], true);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("report.txt")).unwrap(),
        "checked"
    );
}

#[tokio::test]
async fn successful_write_and_check_can_complete_the_remaining_plan_suffix() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "remaining-suffix".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[
                {"step":"Read sources","status":"completed"},
                {"step":"Write report","status":"in_progress"},
                {"step":"Check report","status":"pending"}
            ],
            "complete_after_success":true,
            "actions":[
                {"tool":"Write","args":{"path":"report.txt","content":"checked"}},
                {"tool":"Bash","args":{"command":"test \"$(cat report.txt)\" = checked"}}
            ]
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    let receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
    assert_eq!(receipt["actions"][0]["status"], "success");
    assert_eq!(receipt["actions"][1]["status"], "success");
    assert_eq!(receipt["completion_review_pending"], true);
    assert!(agent.pending_completed_plan().is_some());
    assert!(!agent.plan_for_display().unwrap().is_complete());
}

#[tokio::test]
async fn failed_check_never_completes_the_remaining_plan_suffix() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "failed-suffix".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[
                {"step":"Read sources","status":"completed"},
                {"step":"Write report","status":"in_progress"},
                {"step":"Check report","status":"pending"}
            ],
            "complete_after_success":true,
            "actions":[
                {"tool":"Write","args":{"path":"report.txt","content":"checked"}},
                {"tool":"Bash","args":{"command":"exit 17"}}
            ]
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(outcome.is_error, "{}", outcome.content);
    let receipt: serde_json::Value = serde_json::from_str(&outcome.content).unwrap();
    assert_eq!(receipt["actions"][0]["status"], "success");
    assert_eq!(receipt["actions"][1]["status"], "error");
    assert_eq!(receipt["completion_review_pending"], false);
    assert!(agent.pending_completed_plan().is_none());
    assert!(!agent.plan_for_display().unwrap().is_complete());
}

struct PlanWorkDir(std::path::PathBuf);
impl PlanWorkDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "modu-plan-work-{}",
            crate::persist::new_session_id()
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for PlanWorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn plan_actions_reject_yielded_bash_before_any_effect() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = plan_actions(
        "completed",
        serde_json::json!([
            {"tool":"Bash","args":{"command":"sleep 0.02","yield_time_ms":1}},
            {"tool":"Write","args":{"path":"must-not-exist","content":"bad"}}
        ]),
    );
    let result = agent.execute_tool(&call, &mut String::new()).await;
    assert!(result.is_error, "{}", result.content);
    assert!(!dir.path().join("must-not-exist").exists());
    assert!(agent.pending_completed_plan().is_none());
}

#[test]
fn plan_actions_reject_malformed_read_many_before_any_effect() {
    let malformed = plan_actions(
        "in_progress",
        serde_json::json!([
            {"tool":"Write","args":{"path":"never","content":"bad"}},
            {"tool":"ReadMany","args":{"files":["one.txt","two.txt"]}}
        ]),
    );
    let error = parse_plan_actions(&malformed).unwrap_err();
    assert!(error.contains("ReadMany.files"), "{error}");
}

#[tokio::test]
async fn plan_actions_stop_after_bash_before_unobserved_write() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let result = agent
        .execute_tool(
            &plan_actions(
                "completed",
                serde_json::json!([
                    {"tool":"Bash","args":{"command":"printf 235.00"}},
                    {"tool":"Write","args":{"path":"report.json","content":"{\"amount\":195.00}"}}
                ]),
            ),
            &mut String::new(),
        )
        .await;
    assert!(result.is_error, "{}", result.content);
    assert!(result.content.contains("235.00"), "{}", result.content);
    assert!(
        result.content.contains("phase barrier"),
        "{}",
        result.content
    );
    assert!(!dir.path().join("report.json").exists());
    assert!(agent.pending_completed_plan().is_none());
}

#[tokio::test]
async fn plan_actions_stop_after_verify_before_unobserved_write() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    std::fs::write(dir.path().join("input.txt"), "actual\n").unwrap();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let result = agent
        .execute_tool(
            &plan_actions(
                "completed",
                serde_json::json!([
                    {"tool":"Verify","args":{"command":"cat input.txt", "inputs":["input.txt"], "toolchain":["/bin/sh"]}},
                    {"tool":"Write","args":{"path":"report.txt","content":"predicted"}}
                ]),
            ),
            &mut String::new(),
        )
        .await;
    assert!(result.is_error, "{}", result.content);
    assert!(
        result.content.contains("[verification "),
        "{}",
        result.content
    );
    assert!(
        result.content.contains("phase barrier"),
        "{}",
        result.content
    );
    assert!(!dir.path().join("report.txt").exists());
    assert!(agent.pending_completed_plan().is_none());
}

#[test]
fn rejected_plan_actions_are_counted_as_work_attempts() {
    let bad = plan_actions(
        "completed",
        serde_json::json!([{"tool":"Bash","args":{"command":"true","yield_time_ms":1}}]),
    );
    let names = response_tool_names("UpdatePlan", &bad.arguments);
    assert_ne!(names, vec!["UpdatePlan"]);
}

#[tokio::test]
async fn rejected_completion_candidate_gets_one_reconciliation_before_delivery() {
    let (mut agent, mut rx) = controlled();
    agent.update_plan(
        &plan_actions("in_progress", serde_json::json!([])),
        &mut String::new(),
    );
    agent
        .mutation_seen
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let task = tokio::spawn(async move {
        let result = agent.send("finish the existing work", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    let rejected = plan_actions(
        "completed",
        serde_json::json!([{"tool":"Bash","args":{"command":"true","yield_time_ms":1}}]),
    );
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: rejected.id.to_string(),
            name: "UpdatePlan".into(),
        },
        StreamEvent::ToolInputDelta(rejected.arguments.to_string()),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("All work finished.")).ok().unwrap();
    let (reconcile, tx) = tokio::time::timeout(Duration::from_secs(1), request(&mut rx))
        .await
        .expect("rejected completion must request plan reconciliation");
    assert!(text(&reconcile).to_ascii_lowercase().contains("reconcile"));
    let completed = plan_actions("completed", serde_json::json!([]));
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: completed.id.to_string(),
            name: "UpdatePlan".into(),
        },
        StreamEvent::ToolInputDelta(completed.arguments.to_string()),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("All work finished.")).ok().unwrap();
    let (review, tx) = request(&mut rx).await;
    assert!(text(&review).contains("TODO review gate"));
    tx.send(answer("TODO_STATUS: complete")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok());
    assert!(agent.plan_for_display().unwrap().is_complete());
}

#[tokio::test]
async fn plan_actions_keep_one_protocol_pair_and_real_completion_review() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let trace_path = dir.path().join("trace.jsonl");
    agent.trace = Some(crate::telemetry::Trace::open(&trace_path).unwrap());
    let call = plan_actions(
        "completed",
        serde_json::json!([
            {"tool":"Write","args":{"path":"file.txt","content":"original"}},
            {"tool":"Edit","args":{"path":"file.txt","old_string":"original","new_string":"changed"}},
            {"tool":"Read","args":{"path":"file.txt"}}
        ]),
    );
    let task = tokio::spawn(async move {
        let result = agent.send("deliver and verify", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: call.id.to_string(),
            name: "UpdatePlan".into(),
        },
        StreamEvent::ToolInputDelta(call.arguments.to_string()),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (req, tx) = request(&mut rx).await;
    let results = req
        .messages
        .iter()
        .flat_map(|t| &t.blocks)
        .filter_map(|b| {
            if let ChatBlock::ToolResult {
                call_id, content, ..
            } = b
            {
                Some((call_id, content))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results.len(),
        1,
        "nested protocol results must not become orphan blocks"
    );
    assert_eq!(results[0].0.as_ref(), "plan-work");
    assert!(results[0].1.contains("changed"));
    tx.send(answer("delivered")).ok().unwrap();
    let (review, tx) = request(&mut rx).await;
    assert!(text(&review).contains("TODO review gate"));
    tx.send(answer("TODO_STATUS: complete")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok());
    assert!(agent.plan_for_display().unwrap().is_complete());
    let rows = std::fs::read_to_string(trace_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .collect::<Vec<_>>();
    assert!(rows.iter().any(|r| r["kind"] == "model"
        && r["response_class"] == "work"
        && r["tools"] == serde_json::json!(["UpdatePlan", "Write", "Edit", "Read"])));
}

#[tokio::test]
async fn final_plan_actions_can_submit_completion_without_an_extra_work_round() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "final-check".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[{"step":"Deliver files","status":"completed"},
                    {"step":"Check the final output","status":"in_progress"}],
            "complete_after_success":true,
            "actions":[{"tool":"Write","args":{"path":"report.txt","content":"checked\n"}},
                       {"tool":"Read","args":{"path":"report.txt"}}]
        })
        .to_string()
        .into(),
    };
    let task = tokio::spawn(async move {
        let result = agent.send("deliver and check", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: call.id.to_string(),
            name: "UpdatePlan".into(),
        },
        StreamEvent::ToolInputDelta(call.arguments.to_string()),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (after_actions, tx) = request(&mut rx).await;
    let receipt = after_actions
        .messages
        .iter()
        .flat_map(|t| &t.blocks)
        .filter_map(|b| {
            if let ChatBlock::ToolResult { content, .. } = b {
                Some(content.as_ref())
            } else {
                None
            }
        })
        .next_back()
        .unwrap();
    assert!(
        receipt.contains("\"completion_review_pending\":true"),
        "{receipt}"
    );
    tx.send(answer("The checked report is ready."))
        .ok()
        .unwrap();
    let (review, tx) = tokio::time::timeout(Duration::from_secs(1), request(&mut rx))
        .await
        .expect("successful final actions should go directly to independent review");
    assert!(text(&review).contains("TODO review gate"));
    tx.send(answer("TODO_STATUS: complete")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.is_ok());
    assert!(agent.plan_for_display().unwrap().is_complete());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("report.txt")).unwrap(),
        "checked\n"
    );
}

#[tokio::test]
async fn completed_plan_accepts_redundant_after_success_flag_without_skipping_actions() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "completed-with-flag".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[{"step":"Deliver and check","status":"completed"}],
            "actions":[{"tool":"Write","args":{"path":"report.txt","content":"done\n"}}],
            "complete_after_success":true
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    assert!(
        outcome
            .content
            .contains("\"completion_review_pending\":true")
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("report.txt")).unwrap(),
        "done\n"
    );
    assert!(agent.pending_completed_plan().is_some());
    assert!(
        !agent
            .plan_for_display()
            .is_some_and(|plan| plan.is_complete())
    );
}

#[tokio::test]
async fn failed_completed_plan_action_with_redundant_flag_stays_uncommitted() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "failed-completed-with-flag".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[{"step":"Check","status":"completed"}],
            "actions":[{"tool":"Bash","args":{"command":"exit 17"}}],
            "complete_after_success":true
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(outcome.is_error, "{}", outcome.content);
    assert!(outcome.content.contains("\"status\":\"error\""));
    assert!(agent.pending_completed_plan().is_none());
    assert!(
        !agent
            .plan_for_display()
            .is_some_and(|plan| plan.is_complete())
    );
}

#[tokio::test]
async fn final_plan_actions_require_one_last_active_step_and_actual_actions() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    for (plan, actions) in [
        (
            serde_json::json!([{"step":"Check","status":"pending"}]),
            serde_json::json!([{"tool":"Write","args":{"path":"invalid","content":"x"}}]),
        ),
        (
            serde_json::json!([{"step":"Check","status":"in_progress"}]),
            serde_json::json!([]),
        ),
    ] {
        let call = ToolCall {
            id: "invalid-final".into(),
            name: "UpdatePlan".into(),
            arguments:
                serde_json::json!({"plan":plan,"actions":actions,"complete_after_success":true})
                    .to_string()
                    .into(),
        };
        let outcome = agent.execute_tool(&call, &mut String::new()).await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(!dir.path().join("invalid").exists());
        assert!(agent.pending_completed_plan().is_none());
    }
    let invalid_type = ToolCall { id:"invalid-type".into(), name:"UpdatePlan".into(),
        arguments:serde_json::json!({"plan":[{"step":"Check","status":"in_progress"}],
            "complete_after_success":"yes", "actions":[{"tool":"Write","args":{"path":"invalid","content":"x"}}]}).to_string().into() };
    let outcome = agent.execute_tool(&invalid_type, &mut String::new()).await;
    assert!(
        outcome.is_error && outcome.content.contains("must be a boolean"),
        "{}",
        outcome.content
    );
    assert!(!dir.path().join("invalid").exists());
}

#[tokio::test]
async fn failed_final_action_never_submits_a_completion_candidate() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "failed-final".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[{"step":"Check","status":"in_progress"}],
            "complete_after_success":true,
            "actions":[{"tool":"Bash","args":{"command":"exit 17"}}]
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(outcome.is_error, "{}", outcome.content);
    assert!(agent.pending_completed_plan().is_none());
    assert!(!agent.plan_for_display().unwrap().is_complete());
}

#[tokio::test]
async fn final_nested_plan_completion_reuses_the_after_success_gate() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "nested-final-plan".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[
                {"step":"Inspect", "status":"completed"},
                {"step":"Deliver and check", "status":"in_progress"}
            ],
            "actions":[
                {"tool":"Write", "args":{"path":"report.txt", "content":"checked\n"}},
                {"tool":"Bash", "args":{"command":"test -s report.txt"}},
                {"tool":"UpdatePlan", "args":{
                    "plan":[
                        {"step":"Inspect", "status":"completed"},
                        {"step":"Deliver and check", "status":"completed"}
                    ],
                    "complete_after_success":true
                }}
            ]
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("report.txt")).unwrap(),
        "checked\n"
    );
    assert!(
        outcome
            .content
            .contains("\"completion_review_pending\":true")
    );
    assert!(
        outcome
            .content
            .contains("\"recovered_final_plan_action\":true")
    );
    assert!(agent.pending_completed_plan().is_some());
    assert!(
        !agent
            .plan_for_display()
            .is_some_and(|plan| plan.is_complete())
    );
}

#[tokio::test]
async fn final_nested_plan_without_flag_reuses_the_after_success_gate() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let call = ToolCall {
        id: "nested-final-plan-without-flag".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({
            "plan":[
                {"step":"Inspect", "status":"completed"},
                {"step":"Deliver and check", "status":"in_progress"}
            ],
            "actions":[
                {"tool":"Bash", "args":{"command":"printf checked > report.txt"}},
                {"tool":"UpdatePlan", "args":{
                    "plan":[
                        {"step":"Inspect", "status":"completed"},
                        {"step":"Deliver and check", "status":"completed"}
                    ]
                }}
            ]
        })
        .to_string()
        .into(),
    };
    let outcome = agent.execute_tool(&call, &mut String::new()).await;
    assert!(!outcome.is_error, "{}", outcome.content);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("report.txt")).unwrap(),
        "checked"
    );
    assert!(
        outcome
            .content
            .contains("\"completion_review_pending\":true")
    );
    assert!(agent.pending_completed_plan().is_some());
    assert!(
        !agent
            .plan_for_display()
            .is_some_and(|plan| plan.is_complete())
    );
}

#[tokio::test]
async fn untrusted_nested_plan_shapes_still_fail_before_any_action() {
    for inner_args in [
        serde_json::json!({
            "plan":[{"step":"Deliver", "status":"completed"}],
            "complete_after_success":false
        }),
        serde_json::json!({
            "plan":[{"step":"Different", "status":"completed"}]
        }),
    ] {
        let (mut agent, _) = controlled();
        let dir = PlanWorkDir::new();
        agent.ctx = build_tool_context(dir.path().to_path_buf());
        let call = ToolCall {
            id: "untrusted-nested-plan".into(),
            name: "UpdatePlan".into(),
            arguments: serde_json::json!({
                "plan":[{"step":"Deliver", "status":"in_progress"}],
                "actions":[
                    {"tool":"Bash", "args":{"command":"touch forbidden"}},
                    {"tool":"UpdatePlan", "args":inner_args}
                ]
            })
            .to_string()
            .into(),
        };
        let outcome = agent.execute_tool(&call, &mut String::new()).await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(!dir.path().join("forbidden").exists());
        assert!(agent.pending_completed_plan().is_none());
    }
}

#[tokio::test]
async fn nested_plan_completion_never_bypasses_failed_or_mismatched_actions() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    for (inner_step, check) in [("Deliver", "exit 17"), ("Different", "touch forbidden")] {
        let call = ToolCall {
            id: "nested-plan-guard".into(),
            name: "UpdatePlan".into(),
            arguments: serde_json::json!({
                "plan":[{"step":"Deliver", "status":"in_progress"}],
                "actions":[
                    {"tool":"Bash", "args":{"command":check}},
                    {"tool":"UpdatePlan", "args":{
                        "plan":[{"step":inner_step, "status":"completed"}],
                        "complete_after_success":true
                    }}
                ]
            })
            .to_string()
            .into(),
        };
        let outcome = agent.execute_tool(&call, &mut String::new()).await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert!(agent.pending_completed_plan().is_none());
        assert!(
            !agent
                .plan_for_display()
                .is_some_and(|plan| plan.is_complete())
        );
    }
    assert!(!dir.path().join("forbidden").exists());
}

#[tokio::test]
async fn plan_actions_denial_and_cancellation_never_submit_completed_candidate() {
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    agent.set_yolo(false);
    agent.set_approver(Arc::new(crate::approval::DenyAll));
    let outside = PlanWorkDir::new();
    let denied_path = outside.path().join("denied.txt");
    let denied_args = serde_json::json!({"path":denied_path,"content":"must not write"});
    assert!(modu_tools::check_call("Write", &denied_args.to_string(), &agent.ctx).needs_approval());
    let denied = plan_actions(
        "completed",
        serde_json::json!([
            {"tool":"Write","args":denied_args},
            {"tool":"Write","args":{"path":"skipped","content":"bad"}}
        ]),
    );
    let result = agent.execute_tool(&denied, &mut String::new()).await;
    assert!(
        result.is_error && result.content.contains("user denied"),
        "{}",
        result.content
    );
    assert!(!denied_path.exists());
    assert!(!dir.path().join("skipped").exists());
    assert!(agent.pending_completed_plan().is_none());
    let canceled = plan_actions(
        "completed",
        serde_json::json!([{"tool":"Bash","args":{"command":"sleep 5"}}]),
    );
    let mut sink = String::new();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(40),
            agent.execute_tool(&canceled, &mut sink)
        )
        .await
        .is_err()
    );
    assert!(agent.pending_completed_plan().is_none());
}

#[test]
fn plan_actions_bounds_and_python_detection_are_explicit() {
    let too_many = plan_actions(
        "in_progress",
        serde_json::json!(vec![
            serde_json::json!({"tool":"Read","args":{"path":"a"}});
            9
        ]),
    );
    assert!(parse_plan_actions(&too_many).is_err());
    let empty = plan_actions("in_progress", serde_json::json!([]));
    assert!(parse_plan_actions(&empty).unwrap().is_empty());
    let dir = PlanWorkDir::new();
    assert!(executable_from_path("python3", dir.path().as_os_str(), dir.path()).is_none());
    let executable = dir.path().join(if cfg!(windows) {
        "python3.exe"
    } else {
        "python3"
    });
    std::fs::write(&executable, "placeholder").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_eq!(
        executable_from_path("python3", dir.path().as_os_str(), dir.path()),
        Some(executable)
    );
}

#[tokio::test]
async fn plan_actions_preserve_image_payload() {
    use base64::Engine as _;
    let (mut agent, _) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let encoded = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    std::fs::write(
        dir.path().join("image.png"),
        base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap(),
    )
    .unwrap();
    let result = agent
        .execute_tool(
            &plan_actions(
                "in_progress",
                serde_json::json!([
                    {"tool":"Read","args":{"path":"image.png"}}
                ]),
            ),
            &mut String::new(),
        )
        .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.images.len(), 1);
    assert_eq!(result.images[0].media_type, "image/png");
    assert_eq!(result.images[0].data.as_ref(), encoded);
}

#[tokio::test]
async fn request_failure_context_tracks_summary_review_and_next_request_without_trace() {
    use modu_provider::{FailureMetrics, RequestPurpose, RequestStage};
    let provider = Arc::new(modu_provider::Scripted::new(vec![]));
    for stage in [
        RequestStage::Prepare,
        RequestStage::Response,
        RequestStage::Connect,
        RequestStage::Send,
    ] {
        provider.push_error(ClientError::RequestFailed {
            source: Box::new(ClientError::Status {
                code: 403,
                body: "private cause".into(),
            }),
            metrics: FailureMetrics {
                transport: "sse",
                stage,
                attempts: 1,
                ..Default::default()
            },
        });
    }
    let mut agent = agent(provider.clone());
    agent.trace = None;
    let summary = agent
        .complete_with_limit("summary", "source", None)
        .await
        .unwrap_err();
    assert_eq!(
        summary.failure_context().unwrap().request_purpose,
        RequestPurpose::Summary
    );
    assert_eq!(
        summary.failure_context().unwrap().metrics.unwrap().stage,
        RequestStage::Prepare
    );
    let review = agent.review_once(&mut |_| {}).await.unwrap_err();
    assert_eq!(
        review.failure_context().unwrap().request_purpose,
        RequestPurpose::Review
    );
    assert_eq!(
        review.failure_context().unwrap().metrics.unwrap().stage,
        RequestStage::Response
    );
    // Discarding a nonfatal prewarm failure must not attach it to the next error.
    let prewarm = agent
        .stream_prepared_for(agent.build_request(), &mut |_| {}, RequestPurpose::Prewarm)
        .await
        .err()
        .expect("prewarm must fail");
    assert_eq!(
        prewarm.failure_context().unwrap().request_purpose,
        RequestPurpose::Prewarm
    );
    let execute = agent.send("next request", &mut |_| {}).await.unwrap_err();
    assert_eq!(
        execute.failure_context().unwrap().request_purpose,
        RequestPurpose::Execute
    );
    assert_eq!(
        execute.failure_context().unwrap().metrics.unwrap().stage,
        RequestStage::Send
    );
    assert!(
        AgentError::Refused("unrelated later failure".into())
            .failure_context()
            .is_none()
    );
    assert_eq!(provider.calls(), 4);
}

#[tokio::test]
async fn request_failure_context_summary_failure_inside_review_and_fatal_stream_keep_inner_purpose()
{
    use modu_provider::{FailureMetrics, RequestPurpose, RequestStage};
    let provider = Arc::new(modu_provider::Scripted::new(vec![]));
    provider.push_error(ClientError::Status {
        code: 403,
        body: "summary rejected".into(),
    });
    let mut agent = agent(provider.clone());
    agent.trace = None;
    agent.session = Session::new(1_048_576);
    agent.push_turn(Turn::user("preserve original scope"));
    for text in ["old source A", "old source B", "old source C"] {
        agent.push_turn(Turn::new(
            Role::Assistant,
            [Block::Text(text.into())],
            500_000,
        ));
    }
    let error = agent.review_once(&mut |_| {}).await.unwrap_err();
    assert_eq!(provider.calls(), 1);
    assert_eq!(
        error.failure_context().unwrap().request_purpose,
        RequestPurpose::Summary
    );
    assert!(error.failure_context().unwrap().metrics.is_none());

    let (mut stream_agent, mut rx) = controlled();
    stream_agent.trace = None;
    // Only the failure context is under test here, not the (now unlimited-by-default) recovery.
    stream_agent.config.network_retry = crate::config::NetworkRetry::disabled();
    let task = tokio::spawn(async move { stream_agent.complete("summary", "source").await });
    let (_, tx) = request(&mut rx).await;
    tx.send(Box::pin(futures::stream::iter(vec![Err(
        ClientError::RequestFailed {
            source: Box::new(ClientError::StreamInterrupted("private stream".into())),
            metrics: FailureMetrics {
                transport: "websocket",
                stage: RequestStage::Stream,
                submitted: true,
                attempts: 1,
                ..Default::default()
            },
        },
    )])))
    .ok()
    .unwrap();
    let error = task.await.unwrap().unwrap_err();
    let context = error.failure_context().unwrap();
    assert_eq!(context.request_purpose, RequestPurpose::Summary);
    assert_eq!(context.metrics.unwrap().stage, RequestStage::Stream);
    assert!(context.metrics.unwrap().submitted);
}

// Summary recovery shares the existing ControlledProvider and real Agent::send
// boundary. No model endpoint is contacted. One loopback HTTP fixture below is
// used only to construct reqwest's otherwise-private typed Decode error.
struct SummaryRecoveryHistory {
    turns: Vec<Turn>,
    archive: std::path::PathBuf,
    archive_bytes: Vec<u8>,
    checkpoint_bytes: Option<Vec<u8>>,
}

fn summary_recovery_history(
    agent: &mut Agent,
    dir: &PlanWorkDir,
    multi_chunk: bool,
) -> SummaryRecoveryHistory {
    agent.config.context_window = 4096;
    agent.config.network_retry.max_attempts = Some(1); // at most one additional tool-free generation
    agent.config.compaction = modu_core::CompactionPolicy {
        reserve_tokens: 64,
        keep_recent_tokens: 64,
        min_turns_between: 100,
        min_payoff_tokens: 0,
        soft_limit: modu_core::SoftLimit::Off,
    };
    agent.session = Session::new(4096).with_policy(agent.config.compaction);
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    let log = crate::persist::SessionLog::open(
        dir.path(),
        crate::persist::SessionHeader::new(
            "summary-recovery",
            dir.path().to_string_lossy(),
            "offline-summary",
            "openai",
        ),
    )
    .unwrap();
    let archive = log.path().to_path_buf();
    agent.enable_log(log);
    agent.push_turn(Turn::user(
        "ORIGINAL_SCOPE FIRST_FACT_ALPHA; preserve every supplied drawing",
    ));
    if multi_chunk {
        // render_for_summary clips each individual block to4000 characters.
        // Several complete, shorter turns must exceed the summary window;
        // one huge block would only exercise that clipping, not chunking.
        for index in 0..12 {
            let original = format!(
                "ORIGINAL_SEGMENT_{index} {} {}",
                "PRESERVED_SOURCE_EVIDENCE ".repeat(100),
                if index == 11 {
                    "LAST_FACT_OMEGA"
                } else {
                    "CONTINUING_FACTS"
                }
            );
            assert!(original.chars().count() < 4000);
            agent.push_turn(Turn::new(
                Role::Assistant,
                [Block::Text(original.into())],
                2000,
            ));
        }
    } else {
        agent.push_turn(Turn::new(Role::Assistant, [Block::Text(
            "FIRST_FACT_ALPHA LAST_FACT_OMEGA; completed work and original scope remain authoritative".into()
        )], 8000));
    }
    agent.push_turn(Turn::assistant("KEEP_RECENT_SCOPE ".repeat(32)));
    assert_eq!(
        agent.session.decide(None),
        Some(CompactionTrigger::WindowPressure)
    );
    SummaryRecoveryHistory {
        turns: agent.session.turns().cloned().collect(),
        archive_bytes: std::fs::read(&archive).unwrap(),
        checkpoint_bytes: std::fs::read(archive.with_extension("context.json")).ok(),
        archive,
    }
}

fn assert_summary_original_history(agent: &Agent, history: &SummaryRecoveryHistory) {
    let turns = agent.session.turns().cloned().collect::<Vec<_>>();
    assert_eq!(
        turns.len(),
        history.turns.len() + 1,
        "only the latest user input may have been appended"
    );
    assert_eq!(
        &turns[..history.turns.len()],
        history.turns.as_slice(),
        "failed summary replaced original history"
    );
    assert!(
        std::fs::read(&history.archive)
            .unwrap()
            .starts_with(&history.archive_bytes)
    );
    assert_eq!(
        std::fs::read(history.archive.with_extension("context.json")).ok(),
        history.checkpoint_bytes
    );
    assert_pairing(agent);
}

fn start_summary_public_send(
    mut agent: Agent,
) -> tokio::task::JoinHandle<(Agent, Result<TurnStats, AgentError>, String)> {
    tokio::spawn(async move {
        let mut shown = String::new();
        let result = agent
            .send(
                "Continue current work without replaying completed tools",
                &mut |s| shown.push_str(s),
            )
            .await;
        (agent, result, shown)
    })
}

async fn summary_recovery_request(rx: &mut mpsc::UnboundedReceiver<Request>) -> Request {
    tokio::time::timeout(Duration::from_secs(8), rx.recv())
        .await
        .expect("bounded auxiliary recovery made no request within the fixture deadline")
        .expect("summary recovery terminated before the expected request")
}

async fn submitted_summary_decode_error() -> ClientError {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0 && request.len() < 16_384);
            request.extend_from_slice(&buffer[..count]);
        }
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 1\r\nConnection: close\r\n\r\n!").await.unwrap();
        socket.shutdown().await.unwrap();
    });
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{address}/offline-decode-fixture"))
        .send()
        .await
        .unwrap();
    let error = response.json::<serde_json::Value>().await.unwrap_err();
    server.await.unwrap();
    assert!(
        error.is_decode(),
        "fixture must exercise the actual typed decode predicate"
    );
    ClientError::RequestFailed {
        source: Box::new(ClientError::Http(error)),
        metrics: modu_provider::FailureMetrics {
            transport: "sse",
            stage: modu_provider::RequestStage::Stream,
            attempts: 1,
            submitted: true,
            ..Default::default()
        },
    }
}

fn failed_summary_stream(error: ClientError) -> EventStream {
    Box::pin(futures::stream::iter(vec![
        Ok(StreamEvent::TextDelta("UNCOMMITTED_PARTIAL_SUMMARY".into())),
        Err(error),
    ]))
}

#[tokio::test]
async fn summary_recovery_decode_then_complete_applies_one_summary_through_public_send() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    let history = summary_recovery_history(&mut agent, &dir, false);
    let error = submitted_summary_decode_error().await;
    let work = start_summary_public_send(agent);
    let (first, tx) = summary_recovery_request(&mut rx).await;
    assert_eq!(first.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert!(first.tools.is_empty());
    tx.send(failed_summary_stream(error)).ok().unwrap();
    let (retry, tx) = summary_recovery_request(&mut rx).await;
    assert_eq!(retry.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert_eq!(
        text(&retry),
        text(&first),
        "regenerate from unchanged original input, never from the failed partial summary"
    );
    assert!(retry.tools.is_empty() && !retry.responses_options.async_tool_calls);
    tx.send(answer("VALID_SUMMARY FIRST_FACT_ALPHA LAST_FACT_OMEGA"))
        .ok()
        .unwrap();
    let (execution, tx) = summary_recovery_request(&mut rx).await;
    assert_ne!(execution.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert!(text(&execution).contains("VALID_SUMMARY FIRST_FACT_ALPHA LAST_FACT_OMEGA"));
    assert!(!text(&execution).contains("UNCOMMITTED_PARTIAL_SUMMARY"));
    tx.send(answer("EXECUTION_COMPLETE")).ok().unwrap();
    let (agent, result, shown) = work.await.unwrap();
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(shown.matches("[context compacted:").count(), 1);
    let summaries = agent
        .session
        .turns()
        .flat_map(Turn::blocks)
        .filter(|block| matches!(block, Block::Text(value) if value.contains("VALID_SUMMARY")))
        .count();
    assert_eq!(summaries, 1);
    assert!(
        std::fs::read(&history.archive)
            .unwrap()
            .starts_with(&history.archive_bytes)
    );
    assert_pairing(&agent);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn summary_recovery_exhaustion_keeps_original_history_and_archive() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    let history = summary_recovery_history(&mut agent, &dir, false);
    let errors = [
        submitted_summary_decode_error().await,
        submitted_summary_decode_error().await,
    ];
    let work = start_summary_public_send(agent);
    for error in errors {
        let (req, tx) = summary_recovery_request(&mut rx).await;
        assert_eq!(req.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
        tx.send(failed_summary_stream(error)).ok().unwrap();
    }
    let (agent, result, _) = tokio::time::timeout(Duration::from_secs(8), work)
        .await
        .unwrap()
        .unwrap();
    let error = result.unwrap_err();
    assert_eq!(
        error.failure_context().unwrap().request_purpose,
        modu_provider::RequestPurpose::Summary
    );
    assert_summary_original_history(&agent, &history);
    assert!(
        rx.try_recv().is_err(),
        "exhaustion must not reset the auxiliary budget"
    );
}

#[tokio::test]
async fn summary_recovery_eof_and_length_never_apply_partial_history() {
    for reason in [
        modu_provider::STOP_STREAM_INCOMPLETE,
        "length",
        "max_tokens",
    ] {
        let (mut agent, mut rx) = controlled();
        let dir = PlanWorkDir::new();
        let history = summary_recovery_history(&mut agent, &dir, false);
        let mut work = start_summary_public_send(agent);
        let (req, tx) = summary_recovery_request(&mut rx).await;
        assert_eq!(req.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
        // This is the normalized EOF marker produced by provider::incomplete_tail,
        // not a made-up successful final answer.
        tx.send(events(vec![
            StreamEvent::TextDelta("UNCOMMITTED_PARTIAL_SUMMARY".into()),
            StreamEvent::Done {
                stop_reason: Some(reason.into()),
            },
        ]))
        .ok()
        .unwrap();
        let (agent, result, _) = tokio::select! {
            done = &mut work => done.unwrap(),
            next = rx.recv() => {
                let (retry, tx) = next.expect("agent exited without settling its task");
                if retry.system.as_ref() != SUMMARY_SYSTEM_PROMPT {
                    work.abort();
                    panic!("a truncated {reason} summary was applied and execution resumed");
                }
                tx.send(events(vec![StreamEvent::TextDelta("UNCOMMITTED_PARTIAL_SUMMARY".into()),
                    StreamEvent::Done { stop_reason: Some(reason.into()) }])).ok().unwrap();
                tokio::time::timeout(Duration::from_secs(8), &mut work).await.unwrap().unwrap()
            }
        };
        assert!(
            result.is_err(),
            "truncated {reason} summary must never commit"
        );
        assert_summary_original_history(&agent, &history);
        assert!(rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn summary_recovery_nonrecoverable_errors_do_not_retry_or_change_history() {
    for source in [
        ClientError::Auth("offline auth failure".into()),
        ClientError::Parse("offline malformed payload".into()),
        ClientError::Status {
            code: 403,
            body: "offline forbidden".into(),
        },
        context_error(true),
    ] {
        let (mut agent, mut rx) = controlled();
        let dir = PlanWorkDir::new();
        let history = summary_recovery_history(&mut agent, &dir, false);
        let work = start_summary_public_send(agent);
        let (_, tx) = summary_recovery_request(&mut rx).await;
        tx.send(failed_summary_stream(source)).ok().unwrap();
        let (agent, result, _) = tokio::time::timeout(Duration::from_secs(2), work)
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_err());
        assert_summary_original_history(&agent, &history);
        assert!(
            rx.try_recv().is_err(),
            "deterministic errors must not start another request"
        );
    }
}

#[tokio::test]
async fn summary_recovery_cancellation_drops_inflight_summary_without_retry_or_checkpoint() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    let history = summary_recovery_history(&mut agent, &dir, false);
    let work = start_summary_public_send(agent);
    let (_, tx) = summary_recovery_request(&mut rx).await;
    tx.send(Box::pin(
        futures::stream::iter(vec![Ok(StreamEvent::TextDelta(
            "UNCOMMITTED_PARTIAL_SUMMARY".into(),
        ))])
        .chain(futures::stream::pending()),
    ))
    .ok()
    .unwrap();
    tokio::task::yield_now().await;
    work.abort();
    let cancelled = match work.await {
        Err(error) => error,
        Ok(_) => panic!("summary task completed instead of observing cancellation"),
    };
    assert!(cancelled.is_cancelled());
    assert!(
        std::fs::read(&history.archive)
            .unwrap()
            .starts_with(&history.archive_bytes)
    );
    assert_eq!(
        std::fs::read(history.archive.with_extension("context.json")).ok(),
        history.checkpoint_bytes
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn summary_recovery_later_chunk_failure_preserves_entire_original_transcript() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    let history = summary_recovery_history(&mut agent, &dir, true);
    let errors = [
        submitted_summary_decode_error().await,
        submitted_summary_decode_error().await,
    ];
    let work = start_summary_public_send(agent);
    let (first, tx) = summary_recovery_request(&mut rx).await;
    assert_eq!(first.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert!(history.turns.len() > 8);
    assert!(text(&first).contains("ORIGINAL_SEGMENT_0"));
    assert!(
        !text(&first).contains("LAST_FACT_OMEGA"),
        "fixture must actually need a later chronological chunk"
    );
    tx.send(answer("COMPLETED_FIRST_CHUNK")).ok().unwrap();
    let mut failed_chunk = None;
    for error in errors {
        let (req, tx) = summary_recovery_request(&mut rx).await;
        assert_eq!(req.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
        assert!(text(&req).contains("COMPLETED_FIRST_CHUNK"));
        if let Some(previous) = &failed_chunk {
            assert_eq!(&text(&req), previous);
        }
        failed_chunk = Some(text(&req));
        tx.send(failed_summary_stream(error)).ok().unwrap();
    }
    let (agent, result, _) = tokio::time::timeout(Duration::from_secs(8), work)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    assert_summary_original_history(&agent, &history);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn summary_recovery_does_not_replay_an_already_executed_write_tool() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    agent.ctx = build_tool_context(dir.path().to_path_buf());
    agent.config.context_window = 4096;
    agent.config.network_retry.max_attempts = Some(1);
    agent.config.compaction = modu_core::CompactionPolicy {
        reserve_tokens: 64,
        keep_recent_tokens: 64,
        min_turns_between: 100,
        min_payoff_tokens: 0,
        soft_limit: modu_core::SoftLimit::Off,
    };
    agent.session = Session::new(4096).with_policy(agent.config.compaction);
    agent.push_turn(Turn::new(
        Role::Assistant,
        [Block::Text("COMPLETED_OLD_FACTS".into())],
        3000,
    ));
    assert_eq!(agent.session.decide(None), None);
    let decode = submitted_summary_decode_error().await;
    let work = start_summary_public_send(agent);
    let (initial, tx) = summary_recovery_request(&mut rx).await;
    assert_ne!(initial.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    let content = "WRITE_ONCE_EVIDENCE\n".repeat(400);
    tx.send(events(vec![
        StreamEvent::ToolUseStart {
            id: "write-once".into(),
            name: "Write".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"path":"once.txt","content":content}).to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ]))
    .ok()
    .unwrap();
    let (summary, tx) = summary_recovery_request(&mut rx).await;
    assert_eq!(summary.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("once.txt")).unwrap(),
        content
    );
    let modified = std::fs::metadata(dir.path().join("once.txt"))
        .unwrap()
        .modified()
        .unwrap();
    tx.send(failed_summary_stream(decode)).ok().unwrap();
    let (retry, tx) = summary_recovery_request(&mut rx).await;
    assert_eq!(retry.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert_eq!(text(&retry), text(&summary));
    assert!(retry.tools.is_empty());
    tx.send(answer("VALID_SUMMARY COMPLETED_OLD_FACTS"))
        .ok()
        .unwrap();
    let (next, tx) = summary_recovery_request(&mut rx).await;
    assert_ne!(next.system.as_ref(), SUMMARY_SYSTEM_PROMPT);
    assert_eq!(next.messages.iter().flat_map(|t| &t.blocks)
        .filter(|b| matches!(b, ChatBlock::ToolResult { call_id, .. } if call_id.as_ref() == "write-once")).count(), 1);
    tx.send(answer("EXECUTION_COMPLETE")).ok().unwrap();
    let (agent, result, _) = work.await.unwrap();
    assert_eq!(result.unwrap().tool_calls, 1);
    assert_eq!(
        std::fs::metadata(dir.path().join("once.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("once.txt")).unwrap(),
        content
    );
    assert_pairing(&agent);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn summary_recovery_zero_retry_budget_does_not_resubmit() {
    let (mut agent, mut rx) = controlled();
    let dir = PlanWorkDir::new();
    let history = summary_recovery_history(&mut agent, &dir, false);
    agent.config.network_retry = crate::config::NetworkRetry::disabled();
    let decode = submitted_summary_decode_error().await;
    let work = start_summary_public_send(agent);
    let (_, tx) = summary_recovery_request(&mut rx).await;
    tx.send(failed_summary_stream(decode)).ok().unwrap();
    let (agent, result, _) = tokio::time::timeout(Duration::from_secs(2), work)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    assert_summary_original_history(&agent, &history);
    assert!(rx.try_recv().is_err());
}

// ---- Network-failure recovery (MODU_NETWORK_RETRY_*) -------------------------------------
// A scripted provider whose calls can fail before a stream exists (the shape a
// request takes after the provider's own retry budget is spent).
struct NetworkScript {
    replies: std::sync::Mutex<std::collections::VecDeque<Result<Vec<StreamEvent>, ClientError>>>,
    calls: std::sync::atomic::AtomicUsize,
}
impl NetworkScript {
    fn new(replies: Vec<Result<Vec<StreamEvent>, ClientError>>) -> Arc<Self> {
        Arc::new(Self {
            replies: std::sync::Mutex::new(replies.into()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }
    fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}
impl Provider for NetworkScript {
    fn stream<'a>(
        &'a self,
        _: &'a ChatRequest,
        _: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let next = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(ClientError::Parse("network script exhausted".into())));
        Box::pin(async move { next.map(events) })
    }
}
fn exhausted(code: u16) -> ClientError {
    ClientError::RequestFailed {
        source: Box::new(ClientError::Status {
            code,
            body: "upstream".into(),
        }),
        metrics: modu_provider::FailureMetrics {
            retries: 5,
            ..Default::default()
        },
    }
}
fn cut(text: &str) -> Result<Vec<StreamEvent>, ClientError> {
    Ok(vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::Done {
            stop_reason: Some(modu_provider::STOP_STREAM_INCOMPLETE.into()),
        },
    ])
}
fn unlimited(agent: &mut Agent) {
    agent.config.network_retry = crate::config::NetworkRetry {
        max_attempts: None,
        base: Duration::ZERO,
        cap: Duration::ZERO,
    };
}

#[tokio::test]
async fn gateway_errors_after_the_provider_budget_are_retried_until_the_network_recovers() {
    let provider = NetworkScript::new(vec![
        Err(exhausted(503)),
        Err(exhausted(502)),
        Err(exhausted(504)),
        Err(ClientError::StreamInterrupted(
            "ws closed before output".into(),
        )),
        Err(exhausted(529)),
        Ok(vec![
            StreamEvent::TextDelta("recovered".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ]),
    ]);
    let mut agent = agent(provider.clone());
    unlimited(&mut agent);
    let mut shown = String::new();
    let result = agent.send("answer", &mut |s| shown.push_str(s)).await;
    assert!(result.is_ok(), "{result:?}\n{shown}");
    assert_eq!(provider.calls(), 6);
    assert_eq!(
        shown.matches("network error before any output").count(),
        5,
        "{shown}"
    );
    assert!(
        shown.contains("recovered") && !shown.contains("stopping"),
        "{shown}"
    );
}

#[tokio::test]
async fn repeated_mid_answer_stream_cuts_keep_continuing_instead_of_stopping() {
    let mut replies: Vec<_> = (0..6).map(|i| cut(&format!("part{i};"))).collect();
    replies.push(Ok(vec![
        StreamEvent::TextDelta("done".into()),
        StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
        },
    ]));
    let provider = NetworkScript::new(replies);
    let mut agent = agent(provider.clone());
    unlimited(&mut agent);
    let mut shown = String::new();
    let result = agent.send("long answer", &mut |s| shown.push_str(s)).await;
    assert!(result.is_ok(), "{result:?}\n{shown}");
    assert_eq!(
        provider.calls(),
        7,
        "old behaviour stopped after 2 continuations"
    );
    for i in 0..6 {
        assert_eq!(shown.matches(&format!("part{i};")).count(), 1, "{shown}");
    }
    assert!(
        shown.contains("done") && !shown.contains("stopping"),
        "{shown}"
    );
    assert_pairing(&agent);
}

#[tokio::test]
async fn network_failure_budget_resets_after_every_completed_round() {
    let read = |id: &str| {
        Ok(vec![
            StreamEvent::ToolUseStart {
                id: id.into(),
                name: "Read".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"path":"no-such-network-fixture"}"#.into()),
            StreamEvent::Done {
                stop_reason: Some("tool_calls".into()),
            },
        ])
    };
    let provider = NetworkScript::new(vec![
        Err(exhausted(503)),
        Err(exhausted(503)),
        read("r1"),
        Err(exhausted(502)),
        Err(exhausted(502)),
        Ok(vec![
            StreamEvent::TextDelta("finished".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ]),
    ]);
    let mut agent = agent(provider.clone());
    unlimited(&mut agent);
    agent.config.network_retry.max_attempts = Some(2);
    let result = agent.send("read then answer", &mut |_| {}).await;
    // Four failures in one request, but never more than two in a row.
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(provider.calls(), 6);
    assert_pairing(&agent);
}

#[tokio::test]
async fn non_network_failures_still_fail_fast() {
    for code in [401, 403, 400, 429] {
        let provider = NetworkScript::new(vec![
            Err(exhausted(code)),
            Ok(vec![StreamEvent::TextDelta("unexpected".into())]),
        ]);
        let mut agent = agent(provider.clone());
        unlimited(&mut agent);
        assert!(agent.send("answer", &mut |_| {}).await.is_err(), "{code}");
        assert_eq!(
            provider.calls(),
            1,
            "{code} must not be retried by the network policy"
        );
    }
}

#[tokio::test]
async fn explicit_network_retry_cap_still_stops_with_a_clear_message() {
    let provider = NetworkScript::new(vec![
        Err(exhausted(503)),
        Err(exhausted(503)),
        Err(exhausted(503)),
    ]);
    let mut agent = agent(provider.clone());
    unlimited(&mut agent);
    agent.config.network_retry.max_attempts = Some(2);
    let mut shown = String::new();
    assert!(
        agent
            .send("answer", &mut |s| shown.push_str(s))
            .await
            .is_err()
    );
    assert_eq!(provider.calls(), 3);
    assert!(shown.contains("MODU_NETWORK_RETRY_MAX"), "{shown}");
}

fn scripted_goal_agent(
    responses: Vec<Vec<StreamEvent>>,
) -> (Agent, Arc<modu_provider::Scripted>, std::path::PathBuf) {
    let provider = Arc::new(modu_provider::Scripted::new(responses));
    let mut agent = agent(provider.clone());
    let dir = std::env::temp_dir().join(crate::persist::new_session_id());
    agent.start_persistent_session(&dir).unwrap();
    (agent, provider, dir)
}

fn said(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::Done {
            stop_reason: Some("stop".into()),
        },
    ]
}

#[tokio::test]
async fn a_goal_that_makes_no_progress_stops_as_blocked_and_keeps_its_checkpoint() {
    let same = "GOAL_STATUS: incomplete - write the final report file";
    let (mut agent, _, dir) = scripted_goal_agent(vec![
        said("Looking at it."),
        said(same),
        said("Still thinking about the report."),
        said("GOAL_STATUS: incomplete - the final report file still needs writing"),
        said("I will write it next."),
        said(same),
    ]);
    agent.config.goal_limits.stall_rounds = Some(2);
    let mut out = String::new();
    let outcome = agent
        .run_goal("Write the final report", &mut |t| out.push_str(t))
        .await
        .unwrap();
    assert_eq!(outcome.stop, StopKind::Blocked, "{out}");
    assert_eq!(outcome.iterations, 3);
    assert!(out.contains("no progress in 2 consecutive rounds"), "{out}");
    assert!(
        out.contains("[Review: incomplete — write the final report file]"),
        "{out}"
    );
    assert_eq!(
        agent.pending_goal().as_deref(),
        Some("Write the final report"),
        "checkpoint kept"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn a_bold_verdict_finishes_the_goal() {
    let (mut agent, _, dir) = scripted_goal_agent(vec![
        said("Done: the file is written."),
        said("Checked the evidence.\n\n**GOAL_STATUS: complete**"),
    ]);
    let mut out = String::new();
    let outcome = agent
        .run_goal("Write it", &mut |t| out.push_str(t))
        .await
        .unwrap();
    assert_eq!(outcome.stop, StopKind::Complete, "{out}");
    assert_eq!(outcome.iterations, 1);
    assert!(out.contains("[Goal finished: complete]"), "{out}");
    assert!(
        !out.contains("Checked the evidence"),
        "the review is not streamed as an answer: {out}"
    );
    assert!(agent.pending_goal().is_none());
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn a_failed_request_says_the_goal_can_be_resumed() {
    let (mut agent, provider, dir) = scripted_goal_agent(vec![]);
    provider.push_error(ClientError::Status {
        code: 400,
        body: "bad request".into(),
    });
    let mut out = String::new();
    let result = agent.run_goal("Ship it", &mut |t| out.push_str(t)).await;
    assert!(result.is_err());
    assert!(out.contains("[Goal stopped: error"), "{out}");
    assert!(out.contains("/goal resume"), "{out}");
    assert_eq!(agent.pending_goal().as_deref(), Some("Ship it"));
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn a_new_goal_says_it_replaces_an_unfinished_one_and_discard_drops_it() {
    let (mut agent, _, dir) =
        scripted_goal_agent(vec![said("Done."), said("GOAL_STATUS: complete")]);
    agent.save_goal(&crate::persist::GoalCheckpoint::new("old goal", 2));
    assert_eq!(agent.pending_goal().as_deref(), Some("old goal"));
    let mut out = String::new();
    agent
        .run_goal("new goal", &mut |t| out.push_str(t))
        .await
        .unwrap();
    assert!(
        out.contains("[Goal replaced: the unfinished goal “old goal” (2 round(s)) was discarded]"),
        "{out}"
    );

    agent.save_goal(&crate::persist::GoalCheckpoint::new("again", 4));
    assert_eq!(agent.discard_goal(), Some(("again".to_string(), 4)));
    assert!(agent.pending_goal().is_none());
    assert_eq!(agent.discard_goal(), None);
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn the_goal_start_turn_carries_the_command_and_later_turns_are_internal() {
    let (mut agent, _, dir) = scripted_goal_agent(vec![
        said("Working."),
        said("GOAL_STATUS: incomplete - add the tests"),
        said("Added them."),
        said("GOAL_STATUS: complete"),
    ]);
    agent
        .run_goal("Finish the parser", &mut |_| {})
        .await
        .unwrap();
    let users: Vec<String> = agent
        .session
        .turns()
        .filter(|t| t.role() == Role::User)
        .filter_map(|t| match t.blocks().first() {
            Some(Block::Text(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert!(
        users[0].starts_with(&format!(
            "{}\n/goal Finish the parser\n\n<goal_contract>",
            modu_core::GOAL_START_PREFIX
        )),
        "{}",
        users[0]
    );
    assert!(
        users[1..]
            .iter()
            .all(|u| u.starts_with(modu_core::GOAL_INTERNAL_PREFIX)),
        "every later user-role turn is the harness's own: {users:?}"
    );
    assert!(
        users[1].contains("still needed — add the tests"),
        "{}",
        users[1]
    );
    std::fs::remove_dir_all(dir).ok();
}

#[test]
fn goal_usage_keeps_cache_traffic_and_budgets_without_cache_reads() {
    let mut run = super::GoalRun::default();
    let billed = run.add(&Usage {
        input_tokens: 100,
        cache_read_input_tokens: 9_000,
        cache_creation_input_tokens: 50,
        output_tokens: 20,
        model_ms: 1_500,
    });
    assert_eq!(
        billed, 170,
        "cache reads do not count against the goal budget"
    );
    let o = run.outcome(StopKind::Complete, 1);
    assert_eq!(
        (o.input_tokens, o.cache_read_tokens, o.cache_write_tokens),
        (9_150, 9_000, 50)
    );
    assert_eq!(o.model_ms, 1_500, "goal keeps model time for TPS");
}

// ───────────────────────── 0.4.19 sub-agent gaps ─────────────────────────

fn tool_use(id: &str, name: &str, args: serde_json::Value) -> EventStream {
    events(vec![
        StreamEvent::ToolUseStart {
            id: id.into(),
            name: name.into(),
        },
        StreamEvent::ToolInputDelta(args.to_string()),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ])
}

fn task_with(args: serde_json::Value) -> ToolCall {
    ToolCall {
        id: "typed-task".into(),
        name: "Task".into(),
        arguments: args.to_string().into(),
    }
}

fn spawned_id(outcome: &ToolOutcome) -> u64 {
    serde_json::from_str::<serde_json::Value>(&outcome.content).unwrap()["task_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("no task id in {}", outcome.content))
}

#[tokio::test]
async fn explore_type_child_is_read_only_and_carries_standing_instructions() {
    let (agent, mut rx) = controlled();
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"FIND_THE_PARSER","subagent_type":"Explore","background":true})),
            &mut String::new(),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let (req, tx) = request(&mut rx).await;
    let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_ref()).collect();
    for forbidden in ["Bash", "Write", "Edit", "Verify"] {
        assert!(
            !names.contains(&forbidden),
            "{forbidden} offered to Explore: {names:?}"
        );
    }
    let body = text(&req);
    assert!(body.contains("[Agent type: Explore]"), "{body}");
    assert!(body.contains("FIND_THE_PARSER"));
    tx.send(answer("found it")).ok().unwrap();
    let id = spawned_id(&out);
    let done = agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(done.settled);
}

#[tokio::test]
async fn unknown_subagent_type_is_refused_with_the_list() {
    let (agent, _rx) = controlled();
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"x","subagent_type":"nope"})),
            &mut String::new(),
        )
        .await;
    assert!(out.is_error);
    assert!(
        out.content.contains("general-purpose") && out.content.contains("Explore"),
        "{}",
        out.content
    );
}

#[tokio::test]
async fn task_tool_advertises_types_model_and_effort() {
    let (agent, _rx) = controlled();
    let task = agent.tools.get("Task").unwrap();
    assert!(task.description.contains("- Explore:"));
    let schema: serde_json::Value = serde_json::from_str(&task.schema).unwrap();
    for key in ["subagent_type", "model", "effort"] {
        assert!(schema["properties"].get(key).is_some(), "missing {key}");
    }
}

#[tokio::test]
async fn model_argument_runs_the_child_on_that_model() {
    let (agent, mut rx) = controlled();
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"cheap search","model":"runtime-test-small","background":true})),
            &mut String::new(),
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let (req, tx) = request(&mut rx).await;
    assert_eq!(req.model.to_string(), "runtime-test-small");
    tx.send(answer("ok")).ok().unwrap();
    agent
        .background
        .wait(spawned_id(&out), Duration::from_secs(2))
        .await
        .unwrap();
}

#[tokio::test]
async fn structured_reporter_receives_the_child_lifecycle() {
    let (mut agent, mut rx) = controlled();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let copy = seen.clone();
    agent.set_subagent_reporter(Arc::new(move |e| copy.lock().unwrap().push(e)));
    let mut sink = String::new();
    let out = agent
        .run_subagent(
            &task_with(
                serde_json::json!({"prompt":"PLAN_IT","subagent_type":"Plan","background":true}),
            ),
            &mut sink,
        )
        .await;
    assert!(!out.is_error, "{}", out.content);
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("the plan")).ok().unwrap();
    let id = spawned_id(&out);
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let events = seen.lock().unwrap().clone();
    assert!(
        matches!(events.first(), Some(SubagentEvent::Started { agent_type, background: true, .. }) if agent_type == "Plan"),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, SubagentEvent::Text { text, .. } if text.contains("the plan")))
    );
    assert!(
        matches!(
            events.last(),
            Some(SubagentEvent::Finished { ok: true, .. })
        ),
        "{events:?}"
    );
    // Structured frontends get no legacy marker text.
    assert!(!sink.contains("[subagent #"), "{sink}");
}

/// The parent's turn ends while a background child still runs; the result is
/// handed over by a later, harness-started turn.
#[tokio::test]
async fn interactive_turn_hands_off_background_children_and_delivers_later() {
    let (mut agent, mut rx) = controlled();
    agent.set_background_handoff(true);
    let turn = tokio::spawn(async move {
        let result = agent.send("delegate the audit", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(tool_use(
        "bg",
        "Task",
        serde_json::json!({"prompt":"CHILD_AUDIT_TASK","background":true}),
    ))
    .ok()
    .unwrap();
    // Parent's follow-up and the child's first request, in either order.
    let mut child_tx = None;
    for _ in 0..2 {
        let (req, tx) = request(&mut rx).await;
        if text(&req).contains("CHILD_AUDIT_TASK") && !text(&req).contains("delegate the audit") {
            child_tx = Some(tx);
        } else {
            tx.send(answer("I'll report when the audit is back"))
                .ok()
                .unwrap();
        }
    }
    let (mut agent, result) = tokio::time::timeout(Duration::from_secs(2), turn)
        .await
        .expect("the turn must not wait for the background child")
        .unwrap();
    result.unwrap();
    assert_eq!(agent.background_pending(), 1);
    assert!(!agent.background_ready());
    // Esc during a later turn keeps the handed-off child.
    agent.interrupt_keeping_background().await.unwrap();
    assert_eq!(agent.background_pending(), 1);
    child_tx
        .unwrap()
        .send(answer("AUDIT_RESULT_7"))
        .ok()
        .unwrap();
    let signal = agent.background_signal();
    for _ in 0..50 {
        if agent.background_ready() {
            break;
        }
        signal.wait_past(0, Duration::from_millis(50)).await;
    }
    assert!(agent.background_ready());
    let delivery = tokio::spawn(async move {
        let result = agent.deliver_background(&mut |_| {}).await;
        (agent, result)
    });
    let (req, tx) = request(&mut rx).await;
    let body = text(&req);
    assert!(body.contains("[Background task result"), "{body}");
    assert!(body.contains("AUDIT_RESULT_7"), "{body}");
    tx.send(answer("audit is in")).ok().unwrap();
    let (agent, result) = delivery.await.unwrap();
    assert!(result.unwrap().is_some());
    assert_eq!(agent.background_pending(), 0);
}

#[tokio::test]
async fn without_handoff_the_turn_still_collects_background_children() {
    let (agent, mut rx) = controlled();
    let turn = tokio::spawn(async move {
        let mut agent = agent;
        let result = agent.send("delegate", &mut |_| {}).await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(tool_use(
        "bg",
        "Task",
        serde_json::json!({"prompt":"CHILD_X","background":true}),
    ))
    .ok()
    .unwrap();
    let mut pending = Vec::new();
    for _ in 0..2 {
        let (req, tx) = request(&mut rx).await;
        if text(&req).contains("CHILD_X") && !text(&req).contains("delegate") {
            pending.push(tx);
        } else {
            tx.send(answer("waiting")).ok().unwrap();
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !turn.is_finished(),
        "job/REPL turns wait for their children"
    );
    pending
        .pop()
        .unwrap()
        .send(answer("child done"))
        .ok()
        .unwrap();
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("all done")).ok().unwrap();
    let (_, result) = turn.await.unwrap();
    result.unwrap();
}

#[tokio::test]
async fn children_persist_and_come_back_reusable_after_resume() {
    let dir = std::env::temp_dir().join(format!(
        "modu-children-{}",
        crate::persist::new_session_id()
    ));
    let (mut agent, mut rx) = controlled();
    agent.set_persist_children(true);
    agent.start_persistent_session(&dir).unwrap();
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"REMEMBER_THIS","subagent_type":"Explore","background":true})),
            &mut String::new(),
        )
        .await;
    let id = spawned_id(&out);
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("CHILD_MEMORY_42")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let session = agent.persistent_session_id().unwrap().to_owned();
    let record = dir.join(&session).join("children").join(id.to_string());
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(record.join("meta.json")).unwrap()).unwrap();
    assert_eq!(meta["agent_type"], "Explore");
    assert_eq!(meta["ok"], true);
    assert!(
        std::fs::read_to_string(record.join("transcript.txt"))
            .unwrap()
            .contains("CHILD_MEMORY_42")
    );

    let (mut resumed, mut rx) = controlled();
    resumed.set_persist_children(true);
    let provider = Arc::clone(&resumed.provider);
    resumed.resume_session(&dir, &session).unwrap();
    resumed.provider = Arc::clone(&provider);
    resumed.set_idle_providers(provider);
    let restored = resumed.take_restored_subagents();
    assert!(
        matches!(restored.as_slice(), [modu_protocol::SubagentUpdate::Restored { ok: true, agent_type, transcript, .. }]
            if agent_type == "Explore" && transcript.contains("CHILD_MEMORY_42")),
        "{restored:?}"
    );
    let again = resumed
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"WHAT_DID_YOU_SAY","reuse_agent_id":id,"background":true})),
            &mut String::new(),
        )
        .await;
    assert!(!again.is_error, "{}", again.content);
    let (req, tx) = request(&mut rx).await;
    let body = text(&req);
    assert!(
        body.contains("CHILD_MEMORY_42") && body.contains("WHAT_DID_YOU_SAY"),
        "{body}"
    );
    tx.send(answer("I said it")).ok().unwrap();
    resumed
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn stop_hook_sends_the_child_back_once_then_lets_it_finish() {
    let (mut agent, mut rx) = controlled();
    agent.hooks = Arc::new(
        crate::hooks::Hooks::parse(
            r#"{"SubagentStop":[{"command":"grep -q CHECKED || { echo cite the line numbers >&2; exit 2; }"}]}"#,
        )
        .unwrap(),
    );
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"audit","background":true})),
            &mut String::new(),
        )
        .await;
    let id = spawned_id(&out);
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("looks fine")).ok().unwrap();
    let (req, tx) = request(&mut rx).await;
    assert!(
        text(&req).contains("cite the line numbers"),
        "{}",
        text(&req)
    );
    tx.send(answer("CHECKED: a.rs:3")).ok().unwrap();
    let done = agent
        .background
        .wait(id, Duration::from_secs(5))
        .await
        .unwrap();
    assert!(done.settled);
    assert!(done.output.unwrap_or_default().contains("CHECKED"));
}

#[tokio::test]
async fn start_hook_can_refuse_a_child() {
    let (mut agent, _rx) = controlled();
    agent.hooks = Arc::new(
        crate::hooks::Hooks::parse(r#"{"SubagentStart":[{"matcher":"Plan","command":"echo planning is frozen >&2; exit 2"}]}"#)
            .unwrap(),
    );
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"p","subagent_type":"Plan"})),
            &mut String::new(),
        )
        .await;
    assert!(
        out.is_error && out.content.contains("planning is frozen"),
        "{}",
        out.content
    );
}

#[tokio::test]
async fn interactive_quota_counts_running_children_not_spawned_ones() {
    let (agent, mut rx) = controlled();
    for round in 0..5 {
        let out = agent
            .run_subagent(
                &task_with(
                    serde_json::json!({"prompt":format!("serial {round}"),"background":true}),
                ),
                &mut String::new(),
            )
            .await;
        assert!(!out.is_error, "round {round}: {}", out.content);
        let (_, tx) = request(&mut rx).await;
        tx.send(answer("done")).ok().unwrap();
        agent
            .background
            .wait(spawned_id(&out), Duration::from_secs(2))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn one_goal_reviewer_serves_every_round_and_only_sees_whats_new() {
    let (mut agent, provider, dir) = scripted_goal_agent(vec![
        said("GOAL_STATUS: incomplete - write b.txt"),
        said("GOAL_STATUS: complete"),
    ]);
    let ran = |agent: &mut Agent, id: &str, path: &str| {
        let call = ToolCall {
            id: id.into(),
            name: "Write".into(),
            arguments: serde_json::json!({"path": path, "content": "x"})
                .to_string()
                .into(),
        };
        agent.record_assistant("", "", std::slice::from_ref(&call));
        agent.record_tool_outcomes(&[ToolOutcome::ok(id, format!("wrote {path}"))]);
    };
    ran(&mut agent, "w1", "a.txt");
    let (first, _) = agent
        .verify_goal_review("make a and b", "made a")
        .await
        .unwrap()
        .unwrap();
    assert!(first.contains("incomplete"));
    assert_eq!(provider.calls(), 1);
    // Nothing new: the verdict stands without a request.
    let (same, usage) = agent
        .verify_goal_review("make a and b", "made a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(same, first);
    assert_eq!(usage.output_tokens, 0);
    assert_eq!(provider.calls(), 1);
    // New work: the same reviewer gets only the delta.
    ran(&mut agent, "w2", "b.txt");
    let (second, _) = agent
        .verify_goal_review("make a and b", "made b")
        .await
        .unwrap()
        .unwrap();
    assert!(second.contains("complete"));
    assert_eq!(provider.calls(), 2);
    let reviewer = agent.goal_reviewer.as_ref().unwrap();
    let briefs: Vec<String> = reviewer
        .agent
        .session
        .turns()
        .filter(|t| t.role() == Role::User)
        .filter_map(|t| match t.blocks().first() {
            Some(Block::Text(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(briefs.len(), 2, "one reviewer, two briefs");
    assert!(briefs[1].starts_with("The executor ran another round"));
    assert!(
        briefs[1].contains("b.txt") && !briefs[1].contains("wrote a.txt"),
        "{}",
        briefs[1]
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn background_children_wait_in_the_background_lane() {
    let (agent, mut rx) = controlled();
    let bg = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"BG_CHILD","background":true})),
            &mut String::new(),
        )
        .await;
    let (req, tx) = request(&mut rx).await;
    assert_eq!(req.lane, modu_provider::RequestLane::Background);
    tx.send(answer("done")).ok().unwrap();
    agent
        .background
        .wait(spawned_id(&bg), Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        agent.build_request().lane,
        modu_provider::RequestLane::Foreground
    );
}

#[tokio::test]
async fn a_reused_persistent_child_extends_its_snapshot_instead_of_rewriting_it() {
    let dir =
        std::env::temp_dir().join(format!("modu-append-{}", crate::persist::new_session_id()));
    let (mut agent, mut rx) = controlled();
    agent.set_persist_children(true);
    agent.start_persistent_session(&dir).unwrap();
    let out = agent
        .run_subagent(
            &task_with(serde_json::json!({"prompt":"FIRST_JOB","background":true})),
            &mut String::new(),
        )
        .await;
    let id = spawned_id(&out);
    let (_, tx) = request(&mut rx).await;
    tx.send(answer("FIRST_ANSWER")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    let child_dir = dir
        .join(agent.persistent_session_id().unwrap())
        .join("children")
        .join(id.to_string());
    let snaps = |d: &std::path::Path| -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("snap-")
            })
            .collect();
        v.sort();
        v
    };
    let first = snaps(&child_dir);
    assert_eq!(first.len(), 1);
    let again = agent
        .run_subagent(
            &task_with(
                serde_json::json!({"prompt":"SECOND_JOB","reuse_agent_id":id,"background":true}),
            ),
            &mut String::new(),
        )
        .await;
    assert!(!again.is_error, "{}", again.content);
    let (req, tx) = request(&mut rx).await;
    assert!(text(&req).contains("FIRST_ANSWER"));
    tx.send(answer("SECOND_ANSWER")).ok().unwrap();
    agent
        .background
        .wait(id, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(snaps(&child_dir), first, "same snapshot, extended in place");
    let log: String = std::fs::read_dir(&first[0])
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    assert!(log.contains("FIRST_ANSWER") && log.contains("SECOND_ANSWER"));
    let _ = std::fs::remove_dir_all(dir);
}

fn compactable_agent() -> (Agent, mpsc::UnboundedReceiver<Request>) {
    let (mut agent, rx) = controlled();
    agent.config.compaction = modu_core::CompactionPolicy {
        keep_recent_tokens: 64,
        min_turns_between: 0,
        min_payoff_tokens: 0,
        soft_limit: modu_core::SoftLimit::Tokens(1_000),
        ..Default::default()
    };
    agent.session = Session::new(100_000).with_policy(agent.config.compaction);
    for i in 0..4 {
        agent.push_turn(Turn::new(
            Role::User,
            [Block::Text(format!("QUESTION_{i}").into())],
            400,
        ));
        agent.push_turn(Turn::new(
            Role::Assistant,
            [Block::Text(format!("ANSWER_{i}").into())],
            400,
        ));
    }
    (agent, rx)
}

#[tokio::test]
async fn compaction_summarizes_inside_the_cached_conversation() {
    let (mut agent, mut rx) = compactable_agent();
    let normal = agent.build_request();
    let task = tokio::spawn(async move {
        let result = agent.compact_if_due().await;
        (agent, result)
    });
    let (req, tx) = request(&mut rx).await;
    // Same system prompt and tools as every other request…
    assert_eq!(req.system, normal.system);
    assert_eq!(req.tools.len(), normal.tools.len());
    // …and the history it summarizes is a byte-identical prefix of it: every
    // message but the last, and the last one's own blocks, come first.
    let n = req.messages.len() - 1;
    assert_eq!(req.messages[..n], normal.messages[..n]);
    let last = &req.messages[n];
    let tail = last.blocks.last().unwrap();
    assert!(matches!(tail, ChatBlock::Text(t) if t.contains("[Context compaction]")));
    assert_eq!(
        last.blocks[..last.blocks.len() - 1],
        normal.messages[n].blocks[..]
    );
    assert!(req.max_tokens <= 4_096);
    // The conversation's session id (gateways route their cache by it) and
    // a low reasoning effort.
    assert_eq!(
        req.responses_options.session_id,
        normal.responses_options.session_id
    );
    assert_eq!(req.effort, modu_core::Effort::Low);
    tx.send(answer("SUMMARY_OF_EARLY_QUESTIONS")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    let (kept_from, freed) = result.unwrap().expect("compacted");
    assert!(kept_from > 0 && freed > 0);
    let first = agent.session.turns().next().unwrap();
    assert!(
        matches!(first.blocks().first(), Some(Block::Text(t)) if t.contains("SUMMARY_OF_EARLY_QUESTIONS"))
    );
}

#[tokio::test]
async fn compaction_falls_back_when_the_model_reaches_for_a_tool() {
    let (mut agent, mut rx) = compactable_agent();
    let task = tokio::spawn(async move {
        let result = agent.compact_if_due().await;
        (agent, result)
    });
    let (_, tx) = request(&mut rx).await;
    tx.send(tool_use("t", "Read", serde_json::json!({"path":"x"})))
        .ok()
        .unwrap();
    let (fallback, tx) = request(&mut rx).await;
    assert!(
        fallback
            .system
            .contains("compacting an agent session history")
    );
    tx.send(answer("FALLBACK_SUMMARY")).ok().unwrap();
    let (agent, result) = task.await.unwrap();
    assert!(result.unwrap().is_some());
    let first = agent.session.turns().next().unwrap();
    assert!(
        matches!(first.blocks().first(), Some(Block::Text(t)) if t.contains("FALLBACK_SUMMARY"))
    );
}

#[tokio::test]
async fn worker_rotation_resets_reviewer_seen_and_persists_context_checkpoint() {
    let (mut agent, provider, dir) = scripted_goal_agent(vec![
        said("GOAL_STATUS: incomplete - write c.txt"),
        said("GOAL_STATUS: complete"),
    ]);
    agent.restore_plan(
        Plan::validate(vec![PlanItem {
            step: "Write c.txt".into(),
            status: PlanStatus::InProgress,
        }])
        .unwrap(),
    );
    let ran = |agent: &mut Agent, id: &str, path: &str| {
        let call = ToolCall {
            id: id.into(),
            name: "Write".into(),
            arguments: serde_json::json!({"path": path, "content": "x"})
                .to_string()
                .into(),
        };
        agent.record_assistant("", "", std::slice::from_ref(&call));
        agent.record_tool_outcomes(&[ToolOutcome::ok(id, format!("wrote {path}"))]);
    };
    ran(&mut agent, "w1", "a.txt");
    ran(&mut agent, "w2", "b.txt");
    let (first, _) = agent
        .verify_goal_review("make a, b, c", "made a and b")
        .await
        .unwrap()
        .unwrap();
    assert!(first.contains("incomplete"));
    assert_eq!(agent.goal_reviewer.as_ref().unwrap().seen, 2);

    assert!(agent.rotate_worker_with_findings("make a, b, c", Some("write c.txt")));
    assert_eq!(
        agent.goal_reviewer.as_ref().unwrap().seen,
        0,
        "rotation must reset reviewer.seen to match the fresh session"
    );
    let saved_ctx = agent
        .log
        .as_ref()
        .unwrap()
        .load_context()
        .expect("context checkpoint should load")
        .expect("rotation must persist context checkpoint");
    assert_eq!(saved_ctx.len(), 1);
    assert!(matches!(
        saved_ctx[0].blocks().first(),
        Some(Block::Text(t)) if t.contains("[Worker session rotation]") && t.contains("write c.txt")
    ));

    ran(&mut agent, "w3", "c.txt");
    let (second, _) = agent
        .verify_goal_review("make a, b, c", "made c")
        .await
        .unwrap()
        .unwrap();
    assert!(second.contains("complete"));
    assert_eq!(provider.calls(), 2);
    let reviewer = agent.goal_reviewer.as_ref().unwrap();
    let briefs: Vec<String> = reviewer
        .agent
        .session
        .turns()
        .filter(|t| t.role() == Role::User)
        .filter_map(|t| match t.blocks().first() {
            Some(Block::Text(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(briefs.len(), 2);
    assert!(
        briefs[1].contains("wrote c.txt") && !briefs[1].contains("(no tool was called)"),
        "post-rotation review must receive the new tool output: {}",
        briefs[1]
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn goal_reviewer_rotates_when_its_own_context_exceeds_threshold() {
    let (mut agent, provider, dir) = scripted_goal_agent(vec![
        said("GOAL_STATUS: incomplete - finish b.txt"),
        said("GOAL_STATUS: complete"),
    ]);
    let ran = |agent: &mut Agent, id: &str, path: &str| {
        let call = ToolCall {
            id: id.into(),
            name: "Write".into(),
            arguments: serde_json::json!({"path": path, "content": "x"})
                .to_string()
                .into(),
        };
        agent.record_assistant("", "", std::slice::from_ref(&call));
        agent.record_tool_outcomes(&[ToolOutcome::ok(id, format!("wrote {path}"))]);
    };
    ran(&mut agent, "w1", "a.txt");
    agent
        .verify_goal_review("make a and b", "made a")
        .await
        .unwrap()
        .unwrap();
    let first_reviewer_id = agent
        .goal_reviewer
        .as_ref()
        .unwrap()
        .agent
        .swarm_id
        .unwrap();

    // Push reviewer context past WORKER_ROTATE_THRESHOLD (62.5%).
    {
        let reviewer = agent.goal_reviewer.as_mut().unwrap();
        let window = reviewer.agent.session.window();
        let big = (window as f64 * 0.70) as u32;
        reviewer.agent.session.push(Turn::new(
            Role::User,
            vec![Block::Text("large prior review history".into())],
            big,
        ));
    }

    ran(&mut agent, "w2", "b.txt");
    let (second, _) = agent
        .verify_goal_review("make a and b", "made b")
        .await
        .unwrap()
        .unwrap();
    assert!(second.contains("complete"));
    assert_eq!(provider.calls(), 2);
    let second_reviewer_id = agent
        .goal_reviewer
        .as_ref()
        .unwrap()
        .agent
        .swarm_id
        .unwrap();
    assert_ne!(
        first_reviewer_id, second_reviewer_id,
        "an over-threshold reviewer must be rotated to a fresh child"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn read_only_bash_does_not_defeat_goal_stall_detection() {
    let same = "GOAL_STATUS: incomplete - write the final report file";
    let read_only_bash = |id: &str| {
        vec![
            StreamEvent::ToolUseStart {
                id: id.into(),
                name: "Bash".into(),
            },
            StreamEvent::ToolInputDelta(serde_json::json!({"command": "pwd && ls"}).to_string()),
            StreamEvent::Done {
                stop_reason: Some("tool_calls".into()),
            },
        ]
    };
    let (mut agent, _, dir) = scripted_goal_agent(vec![
        read_only_bash("b1"),
        said("Checked directory."),
        said(same),
        read_only_bash("b2"),
        said("Checked directory again."),
        said(same),
        read_only_bash("b3"),
        said("Still checking."),
        said(same),
    ]);
    agent.config.goal_limits.stall_rounds = Some(2);
    let mut out = String::new();
    let outcome = agent
        .run_goal("Write the final report", &mut |t| out.push_str(t))
        .await
        .unwrap();
    assert_eq!(outcome.stop, StopKind::Blocked, "{out}");
    assert_eq!(outcome.iterations, 3);
    assert!(out.contains("no progress in 2 consecutive rounds"), "{out}");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn billing_or_quota_exhaustion_402_gives_model_switch_guidance() {
    let (mut agent, provider, dir) = scripted_goal_agent(vec![]);
    provider.push_error(ClientError::Status {
        code: 402,
        body: r#"{"error":{"type":"invalid_request_error","message":"Your OpenCode Go limit is used up. Use balance is on, but your balance is empty."}}"#.into(),
    });
    let mut out = String::new();
    let result = agent
        .run_goal("Finish BIM model", &mut |t| out.push_str(t))
        .await;
    assert!(result.is_err());
    assert!(out.contains("[Goal stopped: error"), "{out}");
    assert!(out.contains("provider balance or quota exhausted"), "{out}");
    assert!(out.contains("/model"), "{out}");
    assert!(out.contains("/goal resume"), "{out}");
    assert_eq!(agent.pending_goal().as_deref(), Some("Finish BIM model"));
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn goal_review_prompts_cover_human_blockers_and_checkpoint_preserves_last_reason() {
    let brief = super::goal_review_brief("build BIM", None, "(none)", "waiting on client");
    assert!(
        brief.contains("Return `blocked` (not `incomplete`)"),
        "{brief}"
    );
    let followup = super::goal_review_followup(None, "(none)", "waiting on client");
    assert!(
        followup.contains("output `blocked` instead of `incomplete`"),
        "{followup}"
    );

    let (mut agent, _, dir) = scripted_goal_agent(vec![
        said("Finished core modeling."),
        said("GOAL_STATUS: blocked - waiting for client sign-off on opening storey rule"),
        said("Client confirmed; wrapped up."),
        said("GOAL_STATUS: complete"),
    ]);
    let first = agent.run_goal("build BIM", &mut |_| {}).await.unwrap();
    assert_eq!(first.stop, StopKind::Blocked);
    let saved = agent.log.as_ref().unwrap().load_goal().unwrap();
    assert_eq!(
        saved.last_reason.as_deref(),
        Some("waiting for client sign-off on opening storey rule")
    );

    let resumed = agent.resume_goal(&mut |_| {}).await.unwrap().unwrap();
    assert_eq!(resumed.stop, StopKind::Complete);
    let resume_turns: Vec<String> = agent
        .session
        .turns()
        .filter(|t| t.role() == Role::User)
        .filter_map(|t| match t.blocks().first() {
            Some(Block::Text(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert!(
        resume_turns
            .iter()
            .any(|t| t.contains("waiting for client sign-off on opening storey rule")),
        "resume turn must carry persisted last_reason: {resume_turns:?}"
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn goal_execution_turn_carries_context_budget_full_feedback_and_strips_prior_reasoning() {
    let long_reason = "需完成：".to_string() + &"①核实具体问题；".repeat(55);
    let review_with_notes = format!(
        "Checked report.md:260 vs :262 — mismatch found.\nGOAL_STATUS: incomplete - {long_reason}"
    );
    let (mut agent, _, dir) = scripted_goal_agent(vec![
        said("Round 1 done."),
        said(&review_with_notes),
        said("Round 2 fixed everything."),
        said("GOAL_STATUS: complete"),
    ]);
    // Outside /goal, strip_prior_reasoning defaults to false (keeps interactive prefix cache).
    assert!(!agent.build_request().strip_prior_reasoning);

    let outcome = agent.run_goal("Deliver report", &mut |_| {}).await.unwrap();
    assert_eq!(outcome.stop, StopKind::Complete);

    let users: Vec<String> = agent
        .session
        .turns()
        .filter(|t| t.role() == Role::User)
        .filter_map(|t| match t.blocks().first() {
            Some(Block::Text(s)) => Some(s.to_string()),
            _ => None,
        })
        .collect();
    assert!(users.len() >= 2);
    assert!(
        users[1].contains("Context usage:")
            && users[1].contains("automatic worker rotation triggers at"),
        "execution nudge must ground context usage: {}",
        users[1]
    );
    assert!(
        users[1].contains(&long_reason),
        "reason over 300 chars must not be truncated: {}",
        users[1]
    );
    assert!(
        users[1].contains("Checked report.md:260 vs :262"),
        "pre-verdict reviewer notes must reach next round: {}",
        users[1]
    );

    // Audit events must be recorded in .jsonl without polluting restored turns.
    let raw = std::fs::read_to_string(agent.log.as_ref().unwrap().path()).unwrap();
    assert!(raw.contains("\"event\":\"goal_review\""), "{raw}");
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn goal_reviewer_uses_concise_prompt_and_caps_max_effort_or_respects_overrides() {
    let (mut agent, _, dir) = scripted_goal_agent(vec![said("GOAL_STATUS: complete")]);
    agent.config.effort = modu_core::Effort::Max;
    agent.config.goal_limits.reviewer_model = Some("cheap-reviewer-model".into());
    agent
        .verify_goal_review("verify it", "done")
        .await
        .unwrap()
        .unwrap();
    let reviewer = agent.goal_reviewer.as_ref().unwrap();
    assert_eq!(reviewer.agent.config.effort, modu_core::Effort::High);
    assert_eq!(reviewer.agent.config.model, "cheap-reviewer-model");
    assert!(
        reviewer
            .agent
            .system_prompt
            .contains("independent, read-only verifier"),
        "{}",
        reviewer.agent.system_prompt
    );
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn deterministic_verify_cmd_skips_llm_reviewer_on_failure_and_passes_into_review_on_success()
{
    let dir = std::env::temp_dir().join(format!(
        "modu-verify-gate-{}",
        crate::persist::new_session_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let flag = dir.join("ready.flag");
    let flag_str = flag.to_string_lossy().to_string();

    let create_flag = vec![
        StreamEvent::ToolUseStart {
            id: "w1".into(),
            name: "Write".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({"path": flag_str, "content": "ok"}).to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ];
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        // Round 1: executor does not create ready.flag -> verify_cmd fails -> LLM reviewer skipped!
        said("First try without flag."),
        // Round 2: executor writes ready.flag -> verify_cmd passes -> LLM reviewer runs and completes!
        create_flag,
        said("Created ready.flag."),
        said("GOAL_STATUS: complete"),
    ]));
    let mut agent = agent(provider.clone());
    agent.start_persistent_session(&dir).unwrap();
    agent.config.goal_limits.verify_cmd = Some(format!("test -f '{}'", flag.display()));

    let mut out = String::new();
    let outcome = agent
        .run_goal("Create ready.flag", &mut |t| out.push_str(t))
        .await
        .unwrap();
    assert_eq!(outcome.stop, StopKind::Complete, "{out}");
    assert_eq!(outcome.iterations, 2);
    // 4 calls total: round 1 exec (1) + round 2 exec tool+text (2) + round 2 LLM review (1).
    // Round 1's LLM review was skipped by the deterministic verify gate!
    assert_eq!(provider.calls(), 4);
    assert!(out.contains("deterministic verify gate failed"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn render_goal_evidence_collapses_poll_noise_and_reports_omitted_earlier_calls() {
    let mut entries = Vec::new();
    for i in 1..=45 {
        entries.push(format!("### Bash(step {i})\nstatus: ok\noutput {i}"));
    }
    entries.push("### Process(poll sid=4)\nstatus: ok\nsession_id: 4\n\n[command running; use Process(action=\"wait\") to wait for completion, or poll/cancel]".into());
    entries.push("### Process(poll sid=4)\nstatus: ok\nsession_id: 4\n\n[command running; use Process(action=\"wait\") to wait for completion, or poll/cancel]".into());

    let rendered = super::render_goal_evidence(&entries);
    assert!(
        rendered.contains("5 earlier tool call(s) omitted"),
        "{rendered}"
    );
    assert!(
        rendered.contains("2 still-running Process poll(s) collapsed"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Bash(step 1)"),
        "omitted summary should list dropped headlines: {rendered}"
    );
    assert!(rendered.contains("output 45"), "{rendered}");
    assert!(
        !rendered.contains("[command running; use Process"),
        "{rendered}"
    );
}

#[tokio::test]
async fn update_plan_hints_to_consolidate_when_many_completed_items_accumulate() {
    let (agent, _, dir) = scripted_goal_agent(vec![]);
    let mut items = Vec::new();
    for i in 1..=16 {
        items.push(serde_json::json!({"step": format!("done {i}"), "status": "completed"}));
    }
    items.push(serde_json::json!({"step": "next step", "status": "pending"}));
    let call = ToolCall {
        id: "p1".into(),
        name: "UpdatePlan".into(),
        arguments: serde_json::json!({"plan": items}).to_string().into(),
    };
    let mut sink = String::new();
    let out = agent.update_plan(&call, &mut sink);
    assert!(!out.is_error);
    assert!(
        out.content
            .contains("16 completed items — consider merging older finished milestones"),
        "{}",
        out.content
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn standing_auto_continue_executes_unexecuted_next_steps_automatically() {
    let dir = std::env::temp_dir().join(format!(
        "modu-auto-continue-exec-{}",
        crate::persist::new_session_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let done_file = dir.join("steel_done.txt");
    let write_call = vec![
        StreamEvent::ToolUseStart {
            id: "w1".into(),
            name: "Write".into(),
        },
        StreamEvent::ToolInputDelta(
            serde_json::json!({
                "path": done_file.to_string_lossy(),
                "content": "coverage=95%"
            })
            .to_string(),
        ),
        StreamEvent::Done {
            stop_reason: Some("tool_calls".into()),
        },
    ];
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        // Round 1: model reproduces the exact premature-stop bug from the 西安算量 session.
        said(
            "## 阶段结果\n当前覆盖率 41.3%。\n\n### 自动继续的下一步（无需再确认）\n1. 大块拆解并重跑，目标覆盖 ≥90%。",
        ),
        // Round 2: after automatic nudge, model executes the tool call.
        write_call,
        // Round 3: model reports verified completion with no remaining next steps.
        said("已完成大块拆解与重跑，覆盖率 95%，结果已写入 `steel_done.txt`。"),
    ]));
    let mut agent = agent(provider.clone());
    agent.start_persistent_session(&dir).unwrap();

    let mut out = String::new();
    let stats = agent
        .send(
            "后续不需要我授权 至少返回结论有建议的下一步  就自动执行",
            &mut |t| out.push_str(t),
        )
        .await
        .unwrap();
    assert_eq!(
        provider.calls(),
        3,
        "must auto-continue and execute tool: {out}"
    );
    assert_eq!(stats.tool_calls, 1, "{out}");
    assert!(
        out.contains("[auto-continue (1/"),
        "expected visible auto-continue notice: {out}"
    );
    assert!(
        done_file.exists(),
        "auto-continued tool call must have executed"
    );
    assert!(out.contains("覆盖率 95%"), "{out}");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn auto_continue_circuit_breaker_stops_when_model_emits_no_tool_calls() {
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        said("### 建议的下一步\n1. 步骤 A"),
        said("### 建议的下一步\n1. 步骤 B"),
        said("### 建议的下一步\n1. 步骤 C"),
        said("### 建议的下一步\n1. 步骤 D"),
    ]));
    let mut agent = agent(provider.clone());
    let mut out = String::new();
    let _ = agent
        .send(
            "后续有建议的下一步就自动执行，不需要我授权",
            &mut |t| out.push_str(t),
        )
        .await
        .unwrap();
    // Initial reply + at most 2 consecutive zero-tool nudges = 3 provider calls, then stops!
    assert_eq!(
        provider.calls(),
        3,
        "circuit breaker must cap zero-tool loops: {out}"
    );
    assert!(
        out.contains("模型连续未调用工具，停止自动续跑"),
        "expected circuit breaker notice: {out}"
    );
}

#[test]
fn standing_auto_continue_directive_survives_restore_and_clears_on_reset() {
    let provider = Arc::new(modu_provider::Scripted::new(vec![]));
    let mut a = agent(provider);
    a.restore_turns(vec![
        Turn::user("后续不需要我授权 至少返回结论有建议的下一步 就自动执行"),
        Turn::assistant("收到"),
    ]);
    assert!(a.directives.auto_continue_active());
    a.restore_turns(vec![Turn::user("先停一下，别自动执行了")]);
    assert!(!a.directives.auto_continue_active());
}

#[tokio::test]
async fn stale_todo_auto_clears_after_consecutive_manual_user_turns_and_on_fresh_goal() {
    let dir = std::env::temp_dir().join(format!(
        "modu-todo-stale-{}",
        crate::persist::new_session_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        said("turn 1 done"),
        said("TODO_STATUS: incomplete"),
        said("turn 2 done"),
        said("TODO_STATUS: incomplete"),
        // Turn 3 auto-clears the stale plan before driving -> no review call needed!
        said("turn 3 done"),
    ]));
    let mut a = agent(provider);
    a.start_persistent_session(&dir).unwrap();
    let plan = Plan::validate(vec![
        modu_core::PlanItem {
            step: "old completed".into(),
            status: PlanStatus::Completed,
        },
        modu_core::PlanItem {
            step: "old pending".into(),
            status: PlanStatus::Pending,
        },
    ])
    .unwrap();
    a.restore_plan(plan.clone());
    a.persist_plan();
    assert!(a.plan().is_some());

    // Turn 1 & 2: plan stays alive (counter = 1, 2).
    let mut out1 = String::new();
    a.send("manual 1", &mut |t| out1.push_str(t)).await.unwrap();
    assert!(a.plan().is_some());
    let mut out2 = String::new();
    a.send("manual 2", &mut |t| out2.push_str(t)).await.unwrap();
    assert!(a.plan().is_some());

    // Turn 3: stale threshold (default 3) reached -> auto-cleared in memory and on disk!
    let mut out3 = String::new();
    a.send("manual 3", &mut |t| out3.push_str(t)).await.unwrap();
    assert!(a.plan().is_none(), "stale plan must auto-clear: {out3}");
    assert!(a.plan_for_display().is_none());
    assert!(
        out3.contains("已自动清理"),
        "expected auto-clear notice: {out3}"
    );
    assert!(
        a.log.as_ref().unwrap().load_plan().is_none(),
        "disk .plan.json must be deleted on auto-clear"
    );

    // Prune completed vs clear_plan directly.
    a.restore_plan(plan);
    a.persist_plan();
    let (removed, remaining) = a.prune_completed_plan();
    assert_eq!((removed, remaining), (1, 1));
    assert_eq!(a.plan().unwrap().items().len(), 1);
    assert_eq!(a.clear_plan(), 1);
    assert!(a.plan().is_none());
    assert!(a.log.as_ref().unwrap().load_plan().is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn internal_goal_reviewer_never_emits_phantom_subagent_usage_events() {
    let dir = std::env::temp_dir().join(format!(
        "modu-reviewer-no-ghost-{}",
        crate::persist::new_session_id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let provider = Arc::new(modu_provider::Scripted::new(vec![
        // Executor finishes
        said("All done."),
        // Internal read-only goal reviewer finishes
        said("GOAL_STATUS: complete"),
    ]));
    let mut a = agent(provider);
    a.start_persistent_session(&dir).unwrap();
    let events = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&events);
    a.set_subagent_reporter(Arc::new(move |ev| {
        sink.lock().unwrap().push(format!("{ev:?}"));
    }));
    let mut out = String::new();
    let outcome = a
        .run_goal("Simple verification", &mut |t| out.push_str(t))
        .await
        .unwrap();
    assert_eq!(outcome.stop, StopKind::Complete);
    assert!(
        events.lock().unwrap().is_empty(),
        "internal goal reviewer must not leak subagent events: {:?}",
        events.lock().unwrap()
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// 两个模型请求各延迟 40ms；中间的 Bash `sleep 0.15` 是本地工具时间。
struct DelayedModelProvider {
    calls: std::sync::atomic::AtomicUsize,
}

impl Provider for DelayedModelProvider {
    fn stream<'a>(
        &'a self,
        _req: &'a ChatRequest,
        _: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            let events = if call == 0 {
                vec![
                    StreamEvent::ToolUseStart {
                        id: "slow-bash".into(),
                        name: "Bash".into(),
                    },
                    StreamEvent::ToolInputDelta(r#"{"command":"sleep 0.15"}"#.into()),
                    StreamEvent::Usage(Usage {
                        output_tokens: 10,
                        ..Usage::default()
                    }),
                    StreamEvent::Done {
                        stop_reason: Some("tool_use".into()),
                    },
                ]
            } else {
                vec![
                    StreamEvent::TextDelta("done".into()),
                    StreamEvent::Usage(Usage {
                        output_tokens: 90,
                        ..Usage::default()
                    }),
                    StreamEvent::Done {
                        stop_reason: Some("end_turn".into()),
                    },
                ]
            };
            let stream = futures::stream::unfold(
                (events.into_iter(), true),
                |(mut events, first)| async move {
                    if first {
                        tokio::time::sleep(Duration::from_millis(40)).await;
                    }
                    events.next().map(|event| (Ok(event), (events, false)))
                },
            );
            Ok(Box::pin(stream) as EventStream)
        })
    }
}

#[tokio::test]
async fn average_tps_denominator_excludes_local_tool_execution_time() {
    let provider = Arc::new(DelayedModelProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut a = agent(provider);
    // A plain answer: no mutation-review round should add a third model call.
    a.config.review_policy = crate::config::ReviewPolicy::OnMutation;
    let started = std::time::Instant::now();
    let stats = a.send("run the slow command", &mut |_| {}).await.unwrap();
    let wall_ms = started.elapsed().as_millis() as u64;
    assert_eq!(stats.usage.output_tokens, 100);
    assert!(
        stats.usage.model_ms >= 60,
        "two delayed model streams must be measured: {}ms",
        stats.usage.model_ms
    );
    assert!(
        wall_ms >= stats.usage.model_ms + 120,
        "local Bash execution must not be counted as model time: wall={wall_ms}ms model={}ms",
        stats.usage.model_ms
    );
}
