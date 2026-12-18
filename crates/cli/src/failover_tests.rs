//! End-to-end tests for automatic subscription failover and user-configurable
//! API + model combinations across Agent turns, tool loops, mid-stream cuts,
//! `/goal` loops, subagents, persistence, and session protocol ops.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use modu_protocol::{Event, GroupRouteView, ModelGroupView, Op};
use modu_provider::{ClientError, FailoverReason, Provider, Scripted, StreamEvent, Usage};
use tokio::sync::mpsc;

use crate::agent::{Agent, AgentError, FailoverEvent};
use crate::config::{Config, NetworkRetry};
use crate::failover::{FailoverRouter, ProviderFactory, ResolvedRoute};
use crate::models::{FailoverStrategy, GroupRoute, ModelGroup, ModelProfile, ModelStore};
use crate::session::{State, dispatch};

fn base_config() -> Config {
    let mut cfg = Config::from_lookup(|_| None).unwrap();
    cfg.base_url = "https://opencode.ai/zen/go/v1".into();
    cfg.api_key = "key-initial".into();
    cfg.model = "deepseek-v4.1-flash".into();
    cfg.protocol = modu_provider::Protocol::OpenAi;
    cfg.context_window = 1_000_000;
    cfg.retry_max = 0;
    cfg.network_retry = NetworkRetry::disabled();
    cfg
}

fn make_profile(
    name: &str,
    base_url: &str,
    api_key: &str,
    model: &str,
    protocol: &str,
    window: u64,
) -> ModelProfile {
    ModelProfile {
        name: name.into(),
        base_url: base_url.into(),
        api_key: api_key.into(),
        model: model.into(),
        protocol: protocol.into(),
        context_window: window,
        auth_mode: "api_key".into(),
        responses_capabilities: None,
        ..Default::default()
    }
}

fn text_reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.into()),
        StreamEvent::Usage(Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..Default::default()
        }),
        StreamEvent::Done {
            stop_reason: Some("end_turn".into()),
        },
    ]
}

fn tool_call_reply(id: &str, name: &str, args: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolUseStart {
            id: id.into(),
            name: name.into(),
        },
        StreamEvent::ToolInputDelta(args.into()),
        StreamEvent::BlockStop,
        StreamEvent::Usage(Usage {
            input_tokens: 100,
            output_tokens: 15,
            ..Default::default()
        }),
        StreamEvent::Done {
            stop_reason: Some("tool_use".into()),
        },
    ]
}

fn opencode_go_exhausted() -> ClientError {
    ClientError::Status {
        code: 402,
        body: r#"{"error":{"message":"Your OpenCode Go limit is used up. Use balance is on, but your balance is empty."}}"#
            .into(),
    }
}

fn keyed_factory(map: HashMap<String, Arc<dyn Provider>>) -> ProviderFactory {
    Arc::new(move |cfg: &Config, _has_backup: bool| {
        map.get(&cfg.api_key).cloned().ok_or_else(|| {
            AgentError::Refused(format!("no test provider for key `{}`", cfg.api_key))
        })
    })
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "modu-failover-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn opencode_go_quota_exhaustion_mid_tool_loop_switches_subscriptions_without_interrupting_task()
 {
    let dir = temp_dir("tool-loop");
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello from disk").unwrap();

    // Subscription 1 succeeds on round 1 (calls Read), then hits a quota 402 on round 2.
    let sub1 = Arc::new(Scripted::new(vec![tool_call_reply(
        "call_1",
        "Read",
        &serde_json::json!({ "file_path": file.to_string_lossy() }).to_string(),
    )]));
    sub1.push_error(opencode_go_exhausted());

    // Subscription 2 seamlessly picks up round 2 with the full tool result in history.
    let sub2 = Arc::new(Scripted::new(vec![text_reply(
        "Read succeeded: hello from disk",
    )]));

    let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
    providers.insert("key-go-1".into(), sub1.clone());
    providers.insert("key-go-2".into(), sub2.clone());

    let p1 = make_profile(
        "opencode-go-1",
        "https://opencode.ai/zen/go/v1",
        "key-go-1",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let p2 = make_profile(
        "opencode-go-2",
        "https://opencode.ai/zen/go/v1",
        "key-go-2",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );

    let router = Arc::new(
        FailoverRouter::new(
            "opencode-go-pool",
            vec![
                ResolvedRoute::from_profile(p1, None),
                ResolvedRoute::from_profile(p2, None),
            ],
            Duration::from_secs(1800),
            FailoverStrategy::Sticky,
        )
        .unwrap()
        .with_provider_factory(keyed_factory(providers)),
    );

    let events: Arc<Mutex<Vec<FailoverEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sink = Arc::clone(&events);

    let mut agent = Agent::with_provider(base_config(), dir.clone(), sub1.clone()).unwrap();
    agent.set_failover_reporter(Arc::new(move |ev| {
        events_sink.lock().unwrap().push(ev);
    }));
    agent.apply_failover_group(Arc::clone(&router)).unwrap();

    let mut output = String::new();
    let stats = agent
        .send("Read note.txt and tell me what it says", &mut |chunk| {
            output.push_str(chunk);
        })
        .await
        .expect("task must complete seamlessly after failover");

    assert_eq!(sub1.calls(), 2, "sub1 runs round 1 + hits 402 on round 2");
    assert_eq!(sub2.calls(), 1, "sub2 completes round 2");
    assert!(output.contains("subscription failover (opencode-go-pool)"));
    assert!(output.contains("opencode-go-2"));
    assert!(output.contains("Read succeeded: hello from disk"));
    assert_eq!(stats.tool_calls, 1);
    assert_eq!(agent.config().api_key, "key-go-2");
    assert_eq!(router.switches(), 1);

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].group, "opencode-go-pool");
    assert_eq!(recorded[0].from, "opencode-go-1");
    assert_eq!(recorded[0].to, "opencode-go-2");
    assert_eq!(recorded[0].reason, FailoverReason::QuotaExhausted.label());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cross_model_and_protocol_combo_failover_updates_model_protocol_and_context_window() {
    let dir = temp_dir("cross-model");

    // Route 1 (OpenAI protocol, 1M window) returns 429 rate limit.
    let sub1 = Arc::new(Scripted::new(vec![]));
    sub1.push_error(ClientError::Status {
        code: 429,
        body: r#"{"error":{"message":"rate limit exceeded, try again in 120s"}}"#.into(),
    });

    // Route 2: Anthropic-protocol DeepSeek (670K window, different model id).
    let sub2 = Arc::new(Scripted::new(vec![text_reply(
        "Answered by deepseek-flash",
    )]));

    let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
    providers.insert("key-go-1".into(), sub1.clone());
    providers.insert("key-ds".into(), sub2.clone());

    let p1 = make_profile(
        "opencode-go-1",
        "https://opencode.ai/zen/go/v1",
        "key-go-1",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let p2 = make_profile(
        "deepseek-anthropic",
        "https://api.deepseek.com/anthropic",
        "key-ds",
        "deepseek-flash",
        "anthropic",
        670_000,
    );

    let router = Arc::new(
        FailoverRouter::new(
            "mixed-combo",
            vec![
                ResolvedRoute::from_profile(p1, None),
                ResolvedRoute::from_profile(p2, Some("deepseek-v4-pro")),
            ],
            Duration::from_secs(1800),
            FailoverStrategy::Sticky,
        )
        .unwrap()
        .with_provider_factory(keyed_factory(providers)),
    );

    let mut agent = Agent::with_provider(base_config(), dir.clone(), sub1.clone()).unwrap();
    agent.apply_failover_group(Arc::clone(&router)).unwrap();
    assert_eq!(agent.config().protocol, modu_provider::Protocol::OpenAi);
    assert_eq!(agent.session().window(), 1_000_000);

    let mut output = String::new();
    agent
        .send("ping", &mut |chunk| output.push_str(chunk))
        .await
        .expect("should switch to anthropic route and succeed");

    assert!(output.contains("Answered by deepseek-flash"));
    assert_eq!(agent.config().model, "deepseek-v4-pro");
    assert_eq!(agent.config().protocol, modu_provider::Protocol::Anthropic);
    assert_eq!(agent.session().window(), 670_000);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mid_stream_quota_provider_error_switches_route_and_continues_answer() {
    let dir = temp_dir("mid-stream");

    let sub1 = Arc::new(Scripted::new(vec![vec![
        StreamEvent::TextDelta("First half ".into()),
        StreamEvent::ProviderError {
            kind: "usage_limit_reached".into(),
            message: "Your OpenCode Go limit is used up".into(),
        },
    ]]));
    let sub2 = Arc::new(Scripted::new(vec![text_reply("and second half.")]));

    let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
    providers.insert("key-1".into(), sub1.clone());
    providers.insert("key-2".into(), sub2.clone());

    let p1 = make_profile(
        "go-1",
        "https://opencode.ai/zen/go/v1",
        "key-1",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let p2 = make_profile(
        "go-2",
        "https://opencode.ai/zen/go/v1",
        "key-2",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let router = Arc::new(
        FailoverRouter::new(
            "go-pool",
            vec![
                ResolvedRoute::from_profile(p1, None),
                ResolvedRoute::from_profile(p2, None),
            ],
            Duration::from_secs(1800),
            FailoverStrategy::Sticky,
        )
        .unwrap()
        .with_provider_factory(keyed_factory(providers)),
    );

    let mut agent = Agent::with_provider(base_config(), dir.clone(), sub1.clone()).unwrap();
    agent.apply_failover_group(router).unwrap();

    let mut output = String::new();
    agent
        .send("write two halves", &mut |chunk| output.push_str(chunk))
        .await
        .expect("mid-stream quota failure should fail over and continue");

    assert!(output.contains("First half "));
    assert!(output.contains("and second half."));
    assert_eq!(sub1.calls(), 1);
    assert_eq!(sub2.calls(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn all_subscriptions_exhausted_stops_cleanly_without_looping() {
    let dir = temp_dir("all-exhausted");

    let sub1 = Arc::new(Scripted::new(vec![]));
    sub1.push_error(opencode_go_exhausted());
    let sub2 = Arc::new(Scripted::new(vec![]));
    sub2.push_error(opencode_go_exhausted());

    let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
    providers.insert("key-1".into(), sub1.clone());
    providers.insert("key-2".into(), sub2.clone());

    let p1 = make_profile(
        "go-1",
        "https://opencode.ai/zen/go/v1",
        "key-1",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let p2 = make_profile(
        "go-2",
        "https://opencode.ai/zen/go/v1",
        "key-2",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let router = Arc::new(
        FailoverRouter::new(
            "go-pool",
            vec![
                ResolvedRoute::from_profile(p1, None),
                ResolvedRoute::from_profile(p2, None),
            ],
            Duration::from_secs(1800),
            FailoverStrategy::Sticky,
        )
        .unwrap()
        .with_provider_factory(keyed_factory(providers)),
    );

    let mut agent = Agent::with_provider(base_config(), dir.clone(), sub1.clone()).unwrap();
    agent.apply_failover_group(router).unwrap();

    let err = agent.send("hello", &mut |_| {}).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("go-pool"), "{msg}");
    assert!(msg.contains("go-1") && msg.contains("go-2"), "{msg}");
    assert_eq!(sub1.calls(), 1, "must try sub1 only once");
    assert_eq!(sub2.calls(), 1, "must try sub2 only once");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shared_router_rotates_parent_after_subagent_discovers_quota_limit() {
    let dir = temp_dir("shared-subagent");

    // Round 1 (parent): spawns a foreground subagent via Task tool.
    // Subagent's call on sub1 hits 402 -> fails over to sub2 and finishes.
    // Parent's round 2 syncs to shared router and goes straight to sub2 without hitting sub1 again!
    let sub1 = Arc::new(Scripted::new(vec![tool_call_reply(
        "task_1",
        "Task",
        r#"{"description":"check repo","prompt":"say hi"}"#,
    )]));
    sub1.push_error(opencode_go_exhausted()); // hit by subagent

    let sub2 = Arc::new(Scripted::new(vec![
        text_reply("subagent done on sub2"),
        text_reply("parent finished on sub2"),
    ]));

    let mut providers: HashMap<String, Arc<dyn Provider>> = HashMap::new();
    providers.insert("key-1".into(), sub1.clone());
    providers.insert("key-2".into(), sub2.clone());

    let p1 = make_profile(
        "go-1",
        "https://opencode.ai/zen/go/v1",
        "key-1",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let p2 = make_profile(
        "go-2",
        "https://opencode.ai/zen/go/v1",
        "key-2",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    );
    let router = Arc::new(
        FailoverRouter::new(
            "go-pool",
            vec![
                ResolvedRoute::from_profile(p1, None),
                ResolvedRoute::from_profile(p2, None),
            ],
            Duration::from_secs(1800),
            FailoverStrategy::Sticky,
        )
        .unwrap()
        .with_provider_factory(keyed_factory(providers)),
    );

    let mut agent = Agent::with_provider(base_config(), dir.clone(), sub1.clone()).unwrap();
    agent.apply_failover_group(Arc::clone(&router)).unwrap();

    let mut output = String::new();
    agent
        .send("delegate to a helper", &mut |chunk| output.push_str(chunk))
        .await
        .expect("parent and child should share failover state");

    assert_eq!(
        sub1.calls(),
        2,
        "parent round 1 + child 402; parent round 2 skipped sub1"
    );
    assert_eq!(
        sub2.calls(),
        2,
        "child succeeded on sub2 + parent round 2 ran on sub2"
    );
    assert!(output.contains("parent finished on sub2"));
    assert_eq!(agent.config().api_key, "key-2");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn model_store_persists_groups_and_deserializes_shorthand_and_full_routes() {
    let dir = temp_dir("store-json");
    let path = dir.join("models.json");
    let raw = r#"{
      "active": "opencode-go-pool",
      "profiles": [
        {
          "name": "go-1",
          "base_url": "https://opencode.ai/zen/go/v1",
          "api_key": "k1",
          "model": "deepseek-v4.1-flash",
          "protocol": "openai",
          "context_window": 1000000,
          "auth_mode": "api_key"
        },
        {
          "name": "go-2",
          "base_url": "https://opencode.ai/zen/go/v1",
          "api_key": "k2",
          "model": "deepseek-v4.1-flash",
          "protocol": "openai",
          "context_window": 1000000,
          "auth_mode": "api_key"
        }
      ],
      "groups": [
        {
          "name": "opencode-go-pool",
          "routes": [
            "go-1",
            "go-2@glm-5",
            { "profile": "go-2", "model": "deepseek-v4.1-flash" }
          ],
          "cooldown_secs": 900,
          "strategy": "priority"
        }
      ]
    }"#;
    std::fs::write(&path, raw).unwrap();

    let store = ModelStore::open(&path);
    let group = store.active_group().expect("active group loaded");
    assert_eq!(group.name, "opencode-go-pool");
    assert_eq!(group.cooldown_secs, 900);
    assert_eq!(group.strategy, FailoverStrategy::Priority);
    assert_eq!(group.routes.len(), 3);
    assert_eq!(
        group.routes[0],
        GroupRoute {
            profile: "go-1".into(),
            model: None
        }
    );
    assert_eq!(
        group.routes[1],
        GroupRoute {
            profile: "go-2".into(),
            model: Some("glm-5".into()),
        }
    );

    let resolved = store.resolve_group_routes(group);
    assert_eq!(resolved.len(), 3);
    assert_eq!(resolved[0].label, "go-1");
    assert_eq!(resolved[1].label, "go-2@glm-5");
    assert_eq!(resolved[1].profile.model, "glm-5");
    assert_eq!(resolved[2].label, "go-2");

    // Save & reopen preserves everything cleanly.
    store.save().unwrap();
    let reopened = ModelStore::open(&path);
    assert_eq!(reopened.groups(), store.groups());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn session_ops_save_list_use_rotate_and_delete_subscription_pools() {
    let dir = temp_dir("session-ops");
    let models_path = dir.join("models.json");
    let sessions_dir = dir.join("sessions");

    let mut store = ModelStore::open(&models_path);
    store.upsert(make_profile(
        "go-1",
        "https://opencode.ai/zen/go/v1",
        "k1",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    ));
    store.upsert(make_profile(
        "go-2",
        "https://opencode.ai/zen/go/v1",
        "k2",
        "deepseek-v4.1-flash",
        "openai",
        1_000_000,
    ));
    store.save().unwrap();

    let state = Arc::new(
        State::try_new(base_config(), 4)
            .unwrap()
            .with_session_dir(&sessions_dir)
            .with_models_path(&models_path),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    let created = dispatch(
        Op::CreateSession {
            cwd: dir.display().to_string(),
            model: String::new(),
        },
        &state,
        &tx,
    )
    .await;
    let session = match created.first() {
        Some(Event::SessionCreated { session }) => *session,
        other => panic!("expected SessionCreated, got {other:?}"),
    };

    // Save and activate a subscription pool with API + model override.
    let saved_events = dispatch(
        Op::SaveModelGroup {
            session,
            group: ModelGroupView {
                name: "go-pool".into(),
                routes: vec![
                    GroupRouteView {
                        profile: "go-1".into(),
                        model: None,
                    },
                    GroupRouteView {
                        profile: "go-2".into(),
                        model: Some("glm-5".into()),
                    },
                ],
                cooldown_secs: 1200,
                strategy: "sticky".into(),
                active: false,
                ready_count: 0,
                total_count: 0,
                switches: 0,
                runtime_routes: Vec::new(),
            },
            activate: true,
        },
        &state,
        &tx,
    )
    .await;
    assert!(saved_events.iter().any(|e| matches!(
        e,
        Event::ModelGroupSaved { group, .. } if group.name == "go-pool" && group.active && group.ready_count == 2
    )));
    assert!(saved_events.iter().any(|e| matches!(
        e,
        Event::ModelInUse { row, .. } if row.name.contains("go-pool") && row.model == "deepseek-v4.1-flash"
    )));

    // Manual rotate advances from go-1 to go-2@glm-5.
    let rotated = dispatch(
        Op::RotateModelGroup {
            session,
            reset_cooldowns: false,
        },
        &state,
        &tx,
    )
    .await;
    assert!(rotated.iter().any(|e| matches!(
        e,
        Event::ModelInUse { row, .. } if row.name.contains("go-2@glm-5") && row.model == "glm-5"
    )));

    // Active pool cannot be deleted until switched away.
    let denied = dispatch(
        Op::DeleteModelGroup {
            session,
            name: "go-pool".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(matches!(denied.first(), Some(Event::Error { .. })));

    // Switch to a single profile, then delete succeeds.
    let switched = dispatch(
        Op::UseModel {
            session,
            name: "go-1".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(
        switched
            .iter()
            .any(|e| matches!(e, Event::ModelInUse { .. }))
    );

    let deleted = dispatch(
        Op::DeleteModelGroup {
            session,
            name: "go-pool".into(),
        },
        &state,
        &tx,
    )
    .await;
    assert!(deleted.iter().any(|e| matches!(
        e,
        Event::ModelGroupDeleted { name, .. } if name == "go-pool"
    )));
    assert!(ModelStore::open(&models_path).groups().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn group_model_serialization_skips_empty_groups_for_backwards_compatibility() {
    let dir = temp_dir("compat");
    let path = dir.join("models.json");
    let mut store = ModelStore::open(&path);
    store.upsert(make_profile(
        "deepseek",
        "https://api.deepseek.com",
        "k",
        "deepseek-flash",
        "openai",
        1_000_000,
    ));
    store.save().unwrap();
    let json = std::fs::read_to_string(&path).unwrap();
    assert!(!json.contains("\"groups\""), "{json}");

    let _ = ModelGroup {
        name: "x".into(),
        routes: vec![],
        cooldown_secs: 60,
        strategy: FailoverStrategy::Sticky,
    };
    let _ = std::fs::remove_dir_all(&dir);
}
