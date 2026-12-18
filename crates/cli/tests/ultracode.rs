//! Ultracode: session flag + prompt keyword, substantial tasks fan out,
//! chat/small jobs stay on one agent. Driven through real `Agent::send`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use modu_cli::{Agent, Config};
use modu_provider::client::ClientError;
use modu_provider::{ChatRequest, EventStream, Protocol, Provider, StreamEvent, Usage};

struct Recorder {
    replies: Mutex<VecDeque<Vec<StreamEvent>>>,
    seen: Mutex<Vec<Seen>>,
    calls: AtomicUsize,
}

#[derive(Clone)]
struct Seen {
    ask: String,
    system: String,
}

impl Recorder {
    fn new(replies: Vec<Vec<StreamEvent>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("lock").clone()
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
                        modu_provider::ChatBlock::Text(s) => Some(s.to_string()),
                        _ => None,
                    })
                    .collect::<String>()
            })
            .unwrap_or_default();
        self.seen.lock().expect("lock").push(Seen {
            ask,
            system: req.system.to_string(),
        });
        let reply = self.replies.lock().expect("lock").pop_front();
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
    .expect("test config")
}

fn tmp_cwd(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "modu-ultracode-{tag}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(p.join(".git")).unwrap();
    p
}

fn agent_in(cwd: &Path, cfg: Config, provider: Arc<Recorder>) -> Agent {
    Agent::with_provider(cfg, cwd.to_path_buf(), provider).unwrap()
}

async fn drive(agent: &mut Agent, text: &str) {
    let mut sink = String::new();
    agent
        .send(text, &mut |t: &str| sink.push_str(t))
        .await
        .expect("drive");
}

#[tokio::test]
async fn a_ultracode_keyword_injects_the_hint_without_touching_the_system_prompt() {
    let cwd = tmp_cwd("keyword");
    let provider = Arc::new(Recorder::new(vec![reply("ok")]));
    let mut agent = agent_in(&cwd, config_with(&[]), provider.clone());

    drive(
        &mut agent,
        "ultracode: implement a workflow orchestrator with phase barriers",
    )
    .await;

    let seen = provider.seen();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].ask.contains("orchestration mode"),
        "keyword must inject the hint into the user turn: {}",
        seen[0].ask
    );
    assert!(
        seen[0].ask.contains("implement a workflow orchestrator"),
        "{}",
        seen[0].ask
    );
    assert!(
        !seen[0].system.contains("orchestration mode"),
        "system prompt must stay frozen: {}",
        seen[0].system
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn chat_is_not_forced_into_a_workflow() {
    let cwd = tmp_cwd("chat");
    let provider = Arc::new(Recorder::new(vec![reply("hi")]));
    let mut agent = agent_in(&cwd, config_with(&[]), provider.clone());
    agent.set_orchestrate(true);

    drive(&mut agent, "hello").await;

    let seen = provider.seen();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0].ask.contains("orchestration mode"),
        "chat must stay single-agent: {}",
        seen[0].ask
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn a_runtime_override_injects_only_for_substantial_tasks() {
    let cwd = tmp_cwd("override");
    let provider = Arc::new(Recorder::new(vec![reply("ok")]));
    let mut agent = agent_in(&cwd, config_with(&[]), provider.clone());
    agent.set_orchestrate(true);

    drive(
        &mut agent,
        "implement a workflow orchestrator with phase barriers and concurrent fan-out",
    )
    .await;

    let seen = provider.seen();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].ask.contains("orchestration mode"),
        "{}",
        seen[0].ask
    );
    assert!(seen[0].ask.contains("RunWorkflow"), "{}", seen[0].ask);
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn a_session_flag_freezes_the_hint_in_the_system_prefix() {
    let cwd = tmp_cwd("flag");
    let provider = Arc::new(Recorder::new(vec![reply("one"), reply("two")]));
    let mut agent = agent_in(
        &cwd,
        config_with(&[("MODU_ORCHESTRATE", "ultracode")]),
        provider.clone(),
    );

    drive(&mut agent, "hello").await;
    drive(&mut agent, "still chat").await;

    let seen = provider.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[0].system.contains("orchestration mode"),
        "{}",
        seen[0].system
    );
    assert_eq!(
        seen[0].system, seen[1].system,
        "frozen system prefix must be byte-identical across turns"
    );
    assert!(
        !seen[0].ask.contains("orchestration mode"),
        "do not re-inject into the user turn when the system already has it: {}",
        seen[0].ask
    );
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn a_substantial_ultracode_task_fans_out_inside_a_phase() {
    let cwd = tmp_cwd("fanout");
    let phases =
        r#"[{"title":"parallel","tasks":[{"prompt":"lane-alpha"},{"prompt":"lane-beta"}]}]"#;
    let provider = Arc::new(Recorder::new(vec![
        workflow_call("fan", phases),
        reply("alpha done"),
        reply("beta done"),
        reply("wrap"),
    ]));
    let mut agent = agent_in(
        &cwd,
        config_with(&[("MODU_ORCHESTRATE", "1")]),
        provider.clone(),
    );

    drive(
        &mut agent,
        "implement a workflow orchestrator with phase barriers",
    )
    .await;

    let asks: Vec<String> = provider.seen().into_iter().map(|s| s.ask).collect();
    assert!(
        asks.iter().any(|a| a.trim_end().ends_with("lane-alpha")),
        "lane-alpha must be dispatched: {asks:?}"
    );
    assert!(
        asks.iter().any(|a| a.trim_end().ends_with("lane-beta")),
        "lane-beta must be dispatched: {asks:?}"
    );
    let _ = std::fs::remove_dir_all(&cwd);
}
