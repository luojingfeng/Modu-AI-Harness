use super::*;
use crate::CachePolicy;
use modu_core::{Effort, prompt::ToolSpec};

fn request(model: &str) -> ChatRequest {
    let mut req = ChatRequest::new(model, "synthetic fixture", CachePolicy::Off);
    req.effort = Effort::Max;
    req.configure_endpoint("https://opencode.ai/zen/go/v1");
    req.tools = vec![ToolSpec::new(
        "Read",
        "Read fixture",
        r#"{"type":"object"}"#,
    )];
    req.push(ChatTurn::user("Read fixture.txt, then reply OK."));
    req.push(ChatTurn {
        role: ChatRole::Assistant,
        blocks: vec![ChatBlock::ToolCall {
            id: "call_read".into(),
            name: "Read".into(),
            args: r#"{"path":"fixture.txt"}"#.into(),
        }],
    });
    req.push(ChatTurn::tool_results(vec![ChatBlock::ToolResult {
        call_id: "call_read".into(),
        content: "TEST".into(),
        is_error: false,
    }]));
    req.push(ChatTurn::assistant("The fixture contains TEST."));
    req.push(ChatTurn::user("Continue from the same history."));
    req
}

fn body(req: &ChatRequest) -> serde_json::Value {
    let reference = serde_json::to_vec(&to_wire(req)).unwrap();
    let mut streamed = Vec::new();
    OpenAiView::new(req).write_to(&mut streamed).unwrap();
    assert_eq!(
        streamed, reference,
        "production and reference wire must agree byte for byte"
    );
    serde_json::from_slice(&streamed).unwrap()
}

#[test]
fn thinking_tool_history_has_reasoning_for_host_and_text_assistants() {
    for (model, endpoint) in [
        ("deepseek-v4.1-flash", "https://opencode.ai/zen/go/v1"),
        ("deepseek/deepseek-v4.1-flash", "https://gateway.example/v1"),
        ("custom-alias", "https://api.deepseek.com/v1"),
    ] {
        let mut req = request(model);
        req.configure_endpoint(endpoint);
        let json = body(&req);
        let assistants: Vec<_> = json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .collect();
        assert_eq!(assistants.len(), 2);
        for message in assistants {
            assert_eq!(
                message.get("reasoning_content"),
                Some(&serde_json::json!("")),
                "thinking tool history must include reasoning_content for {model}: {message}"
            );
        }
        assert!(
            json["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] != "assistant")
                .all(|m| m.get("reasoning_content").is_none())
        );
        assert!(
            req.messages.iter().all(|turn| turn
                .blocks
                .iter()
                .all(|block| !matches!(block, ChatBlock::Reasoning(_)))),
            "wire compatibility must not invent persisted reasoning"
        );
    }
}

#[test]
fn thinking_history_keeps_all_existing_opaque_bytes() {
    let mut req = request("deepseek-v4.1-flash");
    let first = "SYNTHETIC opaque\n\t测🚧 ".repeat(4096);
    let second = "\n trailing whitespace  ";
    let turns = Arc::make_mut(&mut req.messages);
    turns[1]
        .blocks
        .insert(0, ChatBlock::Reasoning(first.clone().into()));
    turns[1].blocks.push(ChatBlock::Reasoning(second.into()));
    turns[3].blocks.insert(
        0,
        ChatBlock::Reasoning("SYNTHETIC text-turn opaque\n".into()),
    );
    let expected = format!("{first}{second}");
    let json = body(&req);
    let assistants: Vec<_> = json["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(
        assistants[0]["reasoning_content"].as_str(),
        Some(expected.as_str())
    );
    assert_eq!(
        assistants[1]["reasoning_content"],
        "SYNTHETIC text-turn opaque\n"
    );
    for (model, effort, with_tools) in [
        ("deepseek-v4.1-flash", Effort::Off, true),
        ("deepseek-v4.1-flash", Effort::Max, false),
        ("gpt-example", Effort::Max, true),
    ] {
        let mut control = req.clone();
        control.model = model.into();
        control.effort = effort;
        if !with_tools {
            control.tools.clear();
        }
        control.configure_endpoint("https://gateway.example/v1");
        let json = body(&control);
        assert_eq!(
            json["messages"][2]["reasoning_content"].as_str(),
            Some(expected.as_str()),
            "existing opaque reasoning must survive inactive compatibility: {model}"
        );
    }
}

#[test]
fn missing_reasoning_compatibility_is_limited_to_thinking_deepseek_with_tools() {
    for (model, endpoint, effort, with_tools) in [
        (
            "gpt-example",
            "https://api.openai.com/v1",
            Effort::Max,
            true,
        ),
        (
            "not-deepseek-v4.1",
            "https://gateway.example/v1",
            Effort::Max,
            true,
        ),
        (
            "deepseekish",
            "https://gateway.example/v1",
            Effort::Max,
            true,
        ),
        (
            "deepseek-v4.1-flash",
            "https://opencode.ai/zen/go/v1",
            Effort::Off,
            true,
        ),
        (
            "deepseek-v4.1-flash",
            "https://api.deepseek.com/v1",
            Effort::Off,
            true,
        ),
        (
            "deepseek-v4.1-flash",
            "https://opencode.ai/zen/go/v1",
            Effort::Max,
            false,
        ),
    ] {
        let mut req = request(model);
        req.effort = effort;
        req.configure_endpoint(endpoint);
        if !with_tools {
            req.tools.clear();
        }
        assert!(
            body(&req)["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|m| m.get("reasoning_content").is_none()),
            "unexpected field: {model}"
        );
    }
    let mut req = request("deepseek-v4.1-flash");
    req.deepseek_thinking = Some(false);
    assert!(
        body(&req)["messages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m.get("reasoning_content").is_none())
    );
}

#[test]
fn reasoning_only_history_remains_filtered_without_dropping_valid_calls() {
    let mut req = request("deepseek-v4.1-flash");
    req.push(ChatTurn {
        role: ChatRole::Assistant,
        blocks: vec![ChatBlock::Reasoning("SYNTHETIC no answer".into())],
    });
    req.push(ChatTurn::assistant(""));
    let json = body(&req);
    assert_eq!(
        json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "assistant")
            .count(),
        2
    );
    assert_eq!(json["messages"][2]["tool_calls"][0]["id"], "call_read");
    assert_eq!(
        json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .count(),
        1
    );
}

#[test]
fn strip_prior_reasoning_clears_completed_user_turns_but_keeps_active_tool_loop() {
    let mut req = request("deepseek-v4.1-flash");
    req.strip_prior_reasoning = true;
    {
        let turns = Arc::make_mut(&mut req.messages);
        // Prior completed user turn's assistant turns (indices 1 and 3, before last User at index 4)
        turns[1]
            .blocks
            .insert(0, ChatBlock::Reasoning("OLD_TURN_REASONING_1".into()));
        turns[3]
            .blocks
            .insert(0, ChatBlock::Reasoning("OLD_TURN_REASONING_2".into()));
        // Active tool-call loop AFTER the last User turn (index 5)
        turns.push(ChatTurn {
            role: ChatRole::Assistant,
            blocks: vec![
                ChatBlock::Reasoning("ACTIVE_TURN_REASONING".into()),
                ChatBlock::ToolCall {
                    id: "call_active".into(),
                    name: "Read".into(),
                    args: r#"{"path":"b.txt"}"#.into(),
                },
            ],
        });
        turns.push(ChatTurn::tool_results(vec![ChatBlock::ToolResult {
            call_id: "call_active".into(),
            content: "B".into(),
            is_error: false,
        }]));
    }
    let json = body(&req);
    let assistants: Vec<_> = json["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(assistants.len(), 3);
    // Strict thinking-tool endpoint keeps empty string for prior completed turns
    assert_eq!(assistants[0]["reasoning_content"], "");
    assert_eq!(assistants[1]["reasoning_content"], "");
    // Active tool loop keeps full reasoning
    assert_eq!(assistants[2]["reasoning_content"], "ACTIVE_TURN_REASONING");
}
