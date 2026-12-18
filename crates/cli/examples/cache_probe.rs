//! Opt-in bounded live cache probe: eight read-only requests, no tool execution.
//! Credentials use the normal local configuration and are never printed.
use futures::StreamExt;
use modu_cli::{Config, ModelStore};
use modu_provider::{
    CachePolicy, ChatBlock, ChatRequest, ChatRole, ChatTurn, Client, StreamEvent, Usage,
};

#[tokio::main]
async fn main() {
    let store = ModelStore::open_default();
    let mut config = Config::from_env().expect("configuration");
    if !config.is_ready()
        && let Some(profile) = store.active()
    {
        config = profile.apply_to(&config);
    }
    if !config.is_ready() || !config.base_url.contains("deepseek") {
        println!("cache probe unavailable: no ready DeepSeek configuration selected");
        return;
    }
    let client = Client::new(&config.base_url, &config.api_key)
        .expect("client")
        .with_auth_mode(config.auth_mode())
        .with_max_retries(0);
    let mut req = ChatRequest::new(
        &config.model,
        "Review this Rust conversation data model. Answer each question in one short sentence. Do not invoke tools. Keep answers grounded in the supplied source.",
        CachePolicy::Off,
    );
    req.max_tokens = 512;
    req.effort = modu_core::Effort::Low;
    req.configure_endpoint(&config.base_url);
    // A stable read-only schema exercises the same thinking-context contract as a tool harness.
    req.tools.push(modu_core::ToolSpec::new(
        "read_source",
        "Read a source file (not needed: source supplied).",
        r#"{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}"#,
    ));
    let long = std::env::args().any(|a| a == "--long");
    let source = if long {
        format!(
            "turn.rs:\n{}\ncache.rs:\n{}\nsession.rs:\n{}",
            include_str!("../../core/src/turn.rs"),
            include_str!("../../core/src/cache.rs"),
            include_str!("../../core/src/session.rs")
        )
    } else {
        include_str!("../../core/src/turn.rs").to_string()
    };
    let questions = [
        "What is the purpose of Turn?",
        "Why use Arc for content?",
        "How are tool call IDs represented?",
        "What does is_tool_result check?",
        "How does user text get a token estimate?",
        "How is opaque reasoning represented?",
        "What must a compaction boundary preserve?",
        "Summarize the immutable-history benefit.",
    ];
    let mut rows = Vec::new();
    for (round, question) in questions.iter().enumerate() {
        let prompt = if round == 0 {
            format!("Source:\n{source}\nQuestion: {question}")
        } else {
            question.to_string()
        };
        req.push(ChatTurn::user(prompt));
        let result = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let mut stream = client.stream(&req, config.protocol).await.map_err(|_| ())?;
            let mut text = String::new();
            let mut reasoning = String::new();
            let mut usage = Usage::default();
            while let Some(event) = stream.next().await {
                match event.map_err(|_| ())? {
                    StreamEvent::TextDelta(t) => text.push_str(&t),
                    StreamEvent::ReasoningDelta(t) => reasoning.push_str(&t),
                    StreamEvent::Usage(u) => usage.merge(u),
                    StreamEvent::ProviderError { .. } | StreamEvent::ToolUseStart { .. } => {
                        return Err(());
                    }
                    _ => {}
                }
            }
            Ok((text, reasoning, usage))
        })
        .await;
        let Ok(Ok((text, reasoning, usage))) = result else {
            println!(
                "cache probe stopped on round {}; request failed or exceeded 60s (details suppressed)",
                round + 1
            );
            std::process::exit(1);
        };
        let mut blocks = Vec::new();
        if !reasoning.is_empty() {
            blocks.push(ChatBlock::Reasoning(reasoning.into()));
        }
        if !text.is_empty() {
            blocks.push(ChatBlock::Text(text.into()));
        }
        if blocks.is_empty() {
            println!("cache probe stopped: empty reply");
            std::process::exit(1);
        }
        req.push(ChatTurn {
            role: ChatRole::Assistant,
            blocks,
        });
        let prompt = usage.prompt_tokens();
        let row = serde_json::json!({"round":round+1,"prompt":prompt,"hit":usage.cache_read_input_tokens,"miss":usage.input_tokens,"output":usage.output_tokens,"hit_percent":if prompt > 0 {100.0*usage.cache_read_input_tokens as f64/prompt as f64} else {0.0}});
        println!("{row}");
        rows.push(row);
    }
    let report = serde_json::json!({"model":config.model,"requests":rows,"live":true,"max_output_per_request":512,"tools_executed":0,"long_context":long});
    if let Some(path) = std::env::args().nth(1) {
        std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap())
            .expect("write probe report");
    }
}
