//! Regressions for resuming a history larger than the current model window.
use super::*;
use std::sync::Mutex;

struct WindowProvider {
    window: u64,
    requests: Mutex<Vec<ChatRequest>>,
}

impl Provider for WindowProvider {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        _: modu_provider::Protocol,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<modu_provider::EventStream, modu_provider::ClientError>>
                + Send
                + 'a,
        >,
    > {
        let input = req
            .messages
            .iter()
            .flat_map(|t| &t.blocks)
            .filter_map(|b| {
                if let ChatBlock::Text(s) = b {
                    Some(s.as_ref())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let tokens = u64::from(modu_core::estimate_tokens(&input))
            + u64::from(modu_core::estimate_tokens(&req.system));
        self.requests.lock().unwrap().push(req.clone());
        let result = if tokens > self.window {
            Err(modu_provider::ClientError::Parse(
                "context_length_exceeded".into(),
            ))
        } else {
            let facts = ["FIRST_FACT", "LAST_FACT"]
                .into_iter()
                .filter(|fact| input.contains(fact))
                .collect::<Vec<_>>()
                .join(" ");
            let events = vec![
                Ok(StreamEvent::TextDelta(format!("Summary {facts}"))),
                Ok(StreamEvent::Done {
                    stop_reason: Some("stop".into()),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)) as modu_provider::EventStream)
        };
        Box::pin(async move { result })
    }
}

fn fixture() -> (Agent, Arc<WindowProvider>) {
    let provider = Arc::new(WindowProvider {
        window: 4096,
        requests: Mutex::new(vec![]),
    });
    let mut config = Config::from_lookup(|key| match key {
        "MODU_API_KEY" => Some("offline-fixture".into()),
        "MODU_BASE_URL" => Some("https://example.test".into()),
        "MODU_MODEL" => Some("offline-window-model".into()),
        _ => None,
    })
    .unwrap();
    config.context_window = 4096;
    config.compaction.keep_recent_tokens = 64;
    config.compaction.reserve_tokens = 64;
    (
        Agent::with_provider(config, std::env::temp_dir(), provider.clone()).unwrap(),
        provider,
    )
}

#[tokio::test]
async fn legacy_resume_compacts_large_history_with_bounded_chronological_requests() {
    let (mut agent, provider) = fixture();
    agent.restore_turns(vec![Turn::user(
        "FIRST_FACT: original 194 sheets /15153 rows",
    )]);
    for number in 0..80 {
        agent.restore_turns(vec![Turn::assistant(format!(
            "Part {number}: {}",
            "中🙂 abc ".repeat(120)
        ))]);
    }
    agent.restore_turns(vec![Turn::assistant(
        "LAST_FACT: preserve failed CAD attempt",
    )]);
    agent.restore_turns(vec![Turn::user("Continue actual quantity calculations")]);
    assert!(agent.session.used_tokens() > agent.config.context_window);
    let before = agent.session.turns().count();
    let result = agent
        .compact_now(CompactionTrigger::WindowPressure, &mut |_| {})
        .await;
    assert!(result.unwrap(), "legacy oversized history did not compact");
    assert!(agent.session.used_tokens() < agent.config.context_window);
    let joined = agent
        .session
        .turns()
        .flat_map(|t| t.blocks())
        .filter_map(|b| {
            if let Block::Text(s) = b {
                Some(s.as_ref())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("FIRST_FACT") && joined.contains("LAST_FACT"));
    assert!(agent.session.turns().count() < before);
    let requests = provider.requests.lock().unwrap();
    assert!(
        requests.len() > 1,
        "must split the oversized legacy transcript"
    );
    let all_inputs = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .flat_map(|m| &m.blocks)
        .filter_map(|b| {
            if let ChatBlock::Text(s) = b {
                Some(s.as_ref())
            } else {
                None
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    for number in 0..80 {
        let fact = format!("Part {number}:");
        assert!(
            all_inputs.contains(&fact) || joined.contains(&fact),
            "transcript part {number} was neither summarized nor retained"
        );
    }
}

#[test]
fn context_checkpoint_preserves_native_images_and_tool_pairing() {
    let dir = std::env::temp_dir().join(crate::persist::new_session_id());
    let log = crate::persist::SessionLog::open(
        &dir,
        crate::persist::SessionHeader::new("context", "/tmp", "model", "responses"),
    )
    .unwrap();
    let context = vec![
        Turn::user("Original scope"),
        Turn::new(
            Role::Assistant,
            [
                Block::NativeResponse("{\"encrypted_content\":\"offline-opaque\"}".into()),
                Block::ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    args: "{}".into(),
                },
            ],
            100,
        ),
        Turn::new(
            Role::Tool,
            [Block::ToolResult {
                call_id: "c1".into(),
                content: "source evidence".into(),
                is_error: false,
            }],
            20,
        ),
        Turn::new(
            Role::User,
            [Block::Image {
                media_type: "image/png".into(),
                data: "aGVsbG8=".into(),
            }],
            1024,
        ),
    ];
    for turn in &context {
        log.append(turn).unwrap();
    }
    log.save_context(context.iter()).unwrap();
    assert_eq!(log.load_context().unwrap().unwrap(), context);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn resume_refuses_invalid_context_checkpoint_without_touching_source() {
    let (mut agent, _) = fixture();
    let dir = std::env::temp_dir().join(crate::persist::new_session_id());
    let log = crate::persist::SessionLog::open(
        &dir,
        crate::persist::SessionHeader::new(
            "context",
            std::env::temp_dir().to_string_lossy(),
            &agent.config.model,
            agent.config.protocol.as_str(),
        ),
    )
    .unwrap();
    log.append(&Turn::user("Original scope")).unwrap();
    log.save_context([Turn::user("Summary")].iter()).unwrap();
    let path = log.path().with_extension("context.json");
    let original = std::fs::read(log.path()).unwrap();
    let checkpoint: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for (field, bad) in [
        ("version", serde_json::json!(999)),
        ("session_id", serde_json::json!("other-session")),
        ("archive_bytes", serde_json::json!(original.len() + 1)),
        ("archive_bytes", serde_json::json!(1)),
        ("turns", serde_json::json!(["not-json"])),
        ("turns", serde_json::json!([])),
    ] {
        let mut changed = checkpoint.clone();
        changed[field] = bad;
        std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(
            agent.resume_session(&dir, "context").is_err(),
            "accepted invalid {field}"
        );
        assert_eq!(std::fs::read(log.path()).unwrap(), original);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn empty_partial_summary_preserves_entire_history_and_archive() {
    let (mut agent, _) = fixture();
    agent.provider = Arc::new(modu_provider::Scripted::new(vec![
        vec![
            StreamEvent::TextDelta("First facts".into()),
            StreamEvent::Done {
                stop_reason: Some("stop".into()),
            },
        ],
        vec![
            StreamEvent::TextDelta("  ".into()),
            StreamEvent::Done {
                stop_reason: Some("stop".into()),
            },
        ],
    ]));
    for _ in 0..20 {
        agent.restore_turns(vec![Turn::assistant("Important evidence ".repeat(150))]);
    }
    let before = agent.session.turns().cloned().collect::<Vec<_>>();
    assert!(
        !agent
            .compact_now(CompactionTrigger::WindowPressure, &mut |_| {})
            .await
            .unwrap()
    );
    assert_eq!(agent.session.turns().cloned().collect::<Vec<_>>(), before);
}

#[tokio::test]
#[ignore = "requires MODU_RESUME_ARCHIVE_FIXTURE; offline provider, never a live model"]
async fn preserved_real_legacy_archive_compacts_with_bounded_requests() {
    let path = std::path::PathBuf::from(
        std::env::var_os("MODU_RESUME_ARCHIVE_FIXTURE").expect("fixture path required"),
    );
    let source = crate::persist::SessionLog::open_existing(
        path.parent().unwrap(),
        path.file_stem().unwrap().to_str().unwrap(),
    )
    .unwrap();
    let before = std::fs::read(&path).unwrap();
    let restored = source.load_all().unwrap();
    assert_eq!(restored.skipped, 0);
    assert!(restored.turns.len() > 4000);
    let provider = Arc::new(WindowProvider {
        window: 272_000,
        requests: Mutex::new(vec![]),
    });
    let (mut agent, _) = fixture();
    agent.provider = provider.clone();
    agent.config.context_window = 272_000;
    agent.config.compaction.keep_recent_tokens = 20_000;
    agent.session = Session::new(272_000).with_policy(agent.config.compaction);
    agent.restore_turns(restored.turns);
    assert!(agent.session.used_tokens() > 272_000);
    assert!(
        agent
            .compact_now(CompactionTrigger::WindowPressure, &mut |_| {})
            .await
            .unwrap()
    );
    assert!(agent.session.used_tokens() < 272_000);
    assert!(provider.requests.lock().unwrap().len() > 1);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[tokio::test]
async fn resume_restores_compacted_context_and_later_tail_without_replaying_archive() {
    let (mut agent, _) = fixture();
    let dir = std::env::temp_dir().join(crate::persist::new_session_id());
    let log = crate::persist::SessionLog::open(
        &dir,
        crate::persist::SessionHeader::new(
            "history",
            std::env::temp_dir().to_string_lossy(),
            &agent.config.model,
            agent.config.protocol.as_str(),
        ),
    )
    .unwrap();
    agent.enable_log(log.clone());
    agent.push_turn(Turn::user("FIRST_FACT: deliver all 194 sheets /15153 rows"));
    for _ in 0..3 {
        agent.push_turn(Turn::new(
            Role::Assistant,
            [Block::Text("Old evidence".into())],
            3000,
        ));
    }
    agent.push_turn(Turn::user("Continue"));
    let before = std::fs::read(log.path()).unwrap();
    assert!(
        agent
            .compact_now(CompactionTrigger::WindowPressure, &mut |_| {})
            .await
            .unwrap()
    );
    assert_eq!(
        std::fs::read(log.path()).unwrap(),
        before,
        "archive must remain unchanged"
    );
    agent.push_turn(Turn::user("LATE_CORRECTION preserve source revision B"));
    let expected = agent.session.turns().cloned().collect::<Vec<_>>();
    let archive = std::fs::read(log.path()).unwrap();
    agent.resume_session(&dir, "history").unwrap();
    assert_eq!(agent.session.turns().cloned().collect::<Vec<_>>(), expected);
    assert_eq!(std::fs::read(log.path()).unwrap(), archive);
    assert_eq!(
        agent.log.as_ref().unwrap().load_all().unwrap().turns.len(),
        6
    );
    let review = agent.build_review_request();
    assert!(
        review.system.contains("15153")
            || review
                .messages
                .iter()
                .flat_map(|t| &t.blocks)
                .any(|b| matches!(b, ChatBlock::Text(t) if t.contains("15153")))
    );
    let resumed_id = agent.log.as_ref().unwrap().id().to_string();
    agent.resume_session(&dir, &resumed_id).unwrap();
    assert_eq!(
        agent.session.turns().cloned().collect::<Vec<_>>(),
        expected,
        "a second resume must keep the same active context"
    );
    std::fs::remove_dir_all(dir).unwrap();
}
