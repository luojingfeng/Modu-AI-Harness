//! Public agent regression against DeepSeek's documented strict history contract.
//! The live gateway may tolerate omissions; this mock intentionally rejects them.
use crate::{Agent, Config, config::ReviewPolicy};
use modu_core::{Block, Role, Turn};
use modu_provider::{ChatRequest, ClientError, EventStream, Protocol, Provider, StreamEvent};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

struct StrictThinkingProvider(Mutex<Vec<serde_json::Value>>);
impl Provider for StrictThinkingProvider {
    fn stream<'a>(
        &'a self,
        req: &'a ChatRequest,
        protocol: Protocol,
    ) -> Pin<Box<dyn Future<Output = Result<EventStream, ClientError>> + Send + 'a>> {
        assert_eq!(protocol, Protocol::OpenAi);
        assert_eq!(req.model, "deepseek-v4.1-flash");
        assert_eq!(req.deepseek_thinking, None, "gateway has no native toggle");
        let mut bytes = Vec::new();
        modu_provider::openai::OpenAiView::new(req)
            .write_to(&mut bytes)
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let missing = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["role"] == "assistant" && !m["reasoning_content"].is_string());
        let mut requests = self.0.lock().unwrap();
        let count = requests.len();
        requests.push(body);
        drop(requests);
        Box::pin(async move {
            if missing {
                return Err(ClientError::Status { code: 400,
                body: "The `reasoning_content` in the thinking mode must be passed back to the API.".into() });
            }
            let scripted = if count == 0 {
                vec![
                    StreamEvent::ReasoningDelta("SYNTHETIC opaque\n测🚧 ".into()),
                    StreamEvent::ToolUseStart {
                        id: "model_read".into(),
                        name: "Read".into(),
                    },
                    StreamEvent::ToolInputDelta(r#"{"path":"app/fixture.py"}"#.into()),
                    StreamEvent::Done {
                        stop_reason: Some("tool_calls".into()),
                    },
                ]
            } else {
                vec![
                    StreamEvent::ReasoningDelta("SYNTHETIC final opaque\n".into()),
                    StreamEvent::TextDelta(
                        if count == 1 {
                            "FIRST_OK"
                        } else {
                            "FOLLOWUP_OK"
                        }
                        .into(),
                    ),
                    StreamEvent::Done {
                        stop_reason: Some("stop".into()),
                    },
                ]
            };
            let stream: EventStream = Box::pin(futures::stream::iter(scripted.into_iter().map(Ok)));
            Ok(stream)
        })
    }
}

#[tokio::test]
async fn opencode_host_prefetch_and_reused_followup_obey_thinking_history_contract() {
    let dir = std::env::temp_dir().join(format!(
        "modu-opencode-history-{}",
        crate::persist::new_session_id()
    ));
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    std::fs::write(dir.join("app/fixture.py"), "SYNTHETIC_SOURCE_EVIDENCE\n").unwrap();
    std::fs::write(dir.join("docs/policy.md"), "Synthetic timeout policy.\n").unwrap();
    let provider = Arc::new(StrictThinkingProvider(Mutex::new(Vec::new())));
    let mut config = Config::from_lookup(|key| match key {
        "MODU_API_KEY" => Some("synthetic-key".into()),
        "MODU_BASE_URL" => Some("https://opencode.ai/zen/go/v1".into()),
        "MODU_MODEL" => Some("deepseek-v4.1-flash".into()),
        _ => None,
    })
    .unwrap();
    config.protocol = Protocol::OpenAi;
    config.effort = modu_core::Effort::Max;
    config.review_policy = ReviewPolicy::OnMutation;
    let mut agent = Agent::with_provider(config, dir, provider.clone()).unwrap();
    agent.set_yolo(true);
    // Legacy/plain assistant history and later host prefetch both lack Reasoning.
    agent.restore_turns(vec![
        Turn::user("Earlier fixture inspection"),
        Turn::new(
            Role::Assistant,
            [Block::Text("Synthetic previous plain answer".into())],
            5,
        ),
    ]);
    let first = agent
        .send_and_collect(
            "用 ReadMany 同时读取 app/fixture.py 和 docs/policy.md，读取后返回结果。",
            &mut |_| {},
        )
        .await;
    assert_eq!(
        first
            .expect("host prefetch must survive strict provider validation")
            .final_text,
        "FIRST_OK"
    );
    let followup = agent
        .send_and_collect(
            "用 ReadMany 同时读取 app/fixture.py 和 docs/policy.md，继续既有任务。",
            &mut |_| {},
        )
        .await;
    assert_eq!(followup.unwrap().final_text, "FOLLOWUP_OK");
    let requests = provider.0.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let messages = requests[0]["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| {
        m["role"] == "assistant"
            && m["tool_calls"]
                .as_array()
                .is_some_and(|calls| calls.iter().any(|c| c["function"]["name"] == "ReadMany"))
    }));
    assert!(messages.iter().any(|m| {
        m["role"] == "tool"
            && m["content"]
                .as_str()
                .is_some_and(|s| s.contains("SYNTHETIC_SOURCE_EVIDENCE"))
    }));
    assert!(
        requests[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["reasoning_content"] == "SYNTHETIC opaque\n测🚧 ")
    );
}
