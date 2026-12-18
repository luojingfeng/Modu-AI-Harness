//! OpenAI Responses wire adapter, including the native Codex stream shape.

use std::collections::{HashMap, HashSet};

use serde::Serialize;
use serde_json::Value;

use crate::StreamEvent;
use crate::anthropic::Usage;
use crate::chat::{ChatBlock, ChatRequest, ChatRole, ChatTurn};

#[derive(Debug, Clone, Serialize)]
pub struct ResponsesRequest {
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    pub input: Vec<InputItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<FunctionTool>,
    pub tool_choice: &'static str,
    pub parallel_tool_calls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
    pub store: bool,
    pub stream: bool,
    pub include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum InputItem {
    #[serde(rename = "message")]
    Message {
        role: &'static str,
        content: Vec<ContentPart>,
    },
    #[serde(rename = "function_call")]
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    #[serde(rename = "function_call_output")]
    FunctionCallOutput { call_id: String, output: String },
    #[serde(untagged)]
    Native(Value),
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum ContentPart {
    #[serde(rename = "input_text")]
    InputText { text: String },
    #[serde(rename = "output_text")]
    OutputText { text: String },
    #[serde(rename = "input_image")]
    InputImage {
        image_url: String,
        detail: &'static str,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionTool {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// Keep protocol-neutral optional fields optional instead of server normalization.
    pub strict: bool,
    #[serde(rename = "async", skip_serializing_if = "Option::is_none")]
    pub asynchronous: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReasoningConfig {
    pub effort: String,
    pub summary: &'static str,
}

/// Tool names whose existing runtime contracts are explicitly read-only.
/// The runtime still checks approval, ordering barriers, and enabled capabilities.
pub fn async_tool_safe(name: &str) -> bool {
    matches!(
        name,
        "Read" | "ReadMany" | "Skill" | "WebFetch" | "WebSearch" | "Search" | "Glob"
    )
}

/// Translate the protocol-neutral request into Responses format.
pub fn to_wire(req: &ChatRequest) -> ResponsesRequest {
    let mut input = Vec::new();
    for turn in req.messages.iter() {
        input.extend(input_items(turn));
    }
    ResponsesRequest {
        model: req.model.clone(),
        service_tier: req.responses_options.service_tier.clone(),
        instructions: req.system.to_string(),
        input,
        tools: req
            .tools
            .iter()
            .map(|tool| FunctionTool {
                kind: "function",
                strict: false,
                asynchronous: (req.responses_options.async_tool_calls
                    && async_tool_safe(&tool.name))
                .then_some(true),
                name: tool.name.to_string(),
                description: tool.description.to_string(),
                parameters: serde_json::from_str(&tool.schema)
                    .unwrap_or_else(|_| serde_json::json!({"type":"object"})),
            })
            .collect(),
        tool_choice: req.responses_options.tool_choice.as_str(),
        parallel_tool_calls: req.responses_options.parallel_tool_calls,
        reasoning: (req.effort != modu_core::Effort::Off).then(|| ReasoningConfig {
            effort: req.effort.as_str().to_string(),
            summary: "auto",
        }),
        store: false,
        stream: true,
        include: vec!["reasoning.encrypted_content"],
        prompt_cache_key: req.cache_key.as_ref().map(ToString::to_string),
        text: req
            .responses_options
            .verbosity
            .as_ref()
            .map(|v| serde_json::json!({"verbosity": v})),
    }
}

fn input_items(turn: &ChatTurn) -> Vec<InputItem> {
    // Native items are authoritative only for the content they represent.
    // Some gateways send encrypted reasoning items but only generic text/tool
    // deltas for the rest. Keep that uncovered content rather than losing calls.
    if turn.role == ChatRole::Assistant {
        let native: Vec<Value> = turn
            .blocks
            .iter()
            .filter_map(|block| match block {
                ChatBlock::NativeResponse(raw) => serde_json::from_str::<Value>(raw)
                    .ok()
                    .filter(valid_native_item),
                _ => None,
            })
            .collect();
        if !native.is_empty() {
            let represented_calls: HashSet<&str> = native
                .iter()
                .filter(|item| item["type"] == "function_call")
                .filter_map(|item| item["call_id"].as_str())
                .collect();
            let mut remaining_text: String = turn
                .blocks
                .iter()
                .filter_map(|block| match block {
                    ChatBlock::Text(text) => Some(text.as_ref()),
                    _ => None,
                })
                .collect();
            // Generic text is an aggregate of streamed deltas with no item IDs.
            // Remove each represented text span once, in native item order.
            let mut cursor = 0;
            for item in &native {
                if item["type"] != "message" {
                    continue;
                }
                if let Some(content) = item["content"].as_array() {
                    for part in content {
                        if part["type"] != "output_text" {
                            continue;
                        }
                        if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty())
                            && let Some(at) = remaining_text[cursor..].find(text)
                        {
                            let at = cursor + at;
                            remaining_text.replace_range(at..at + text.len(), "");
                            cursor = at;
                        }
                    }
                }
            }
            let mut missing = Vec::new();
            if !remaining_text.is_empty() {
                missing.push(InputItem::Message {
                    role: "assistant",
                    content: vec![ContentPart::OutputText {
                        text: remaining_text,
                    }],
                });
            }
            for block in &turn.blocks {
                if let ChatBlock::ToolCall { id, name, args } = block
                    && !represented_calls.contains(id.as_ref())
                {
                    missing.push(InputItem::FunctionCall {
                        call_id: id.to_string(),
                        name: name.to_string(),
                        arguments: args.to_string(),
                    });
                }
            }
            let mut out: Vec<_> = native.into_iter().map(InputItem::Native).collect();
            out.extend(missing);
            return out;
        }
    }

    match turn.role {
        ChatRole::User => {
            let content = turn
                .blocks
                .iter()
                .filter_map(content_part_input)
                .collect::<Vec<_>>();
            (!content.is_empty())
                .then_some(InputItem::Message {
                    role: "user",
                    content,
                })
                .into_iter()
                .collect()
        }
        ChatRole::Assistant => {
            let mut out = Vec::new();
            let content = turn
                .blocks
                .iter()
                .filter_map(content_part_output)
                .collect::<Vec<_>>();
            if !content.is_empty() {
                out.push(InputItem::Message {
                    role: "assistant",
                    content,
                });
            }
            for block in &turn.blocks {
                if let ChatBlock::ToolCall { id, name, args } = block {
                    out.push(InputItem::FunctionCall {
                        call_id: id.to_string(),
                        name: name.to_string(),
                        arguments: args.to_string(),
                    });
                }
            }
            out
        }
        ChatRole::Tool => turn
            .blocks
            .iter()
            .filter_map(|block| match block {
                ChatBlock::ToolResult {
                    call_id,
                    content,
                    is_error,
                } => Some(InputItem::FunctionCallOutput {
                    call_id: call_id.to_string(),
                    output: if *is_error {
                        format!("[tool error]\n{content}")
                    } else {
                        content.to_string()
                    },
                }),
                ChatBlock::Image { media_type, data } => Some(InputItem::Message {
                    role: "user",
                    content: vec![ContentPart::InputImage {
                        image_url: format!("data:{media_type};base64,{data}"),
                        detail: "high",
                    }],
                }),
                _ => None,
            })
            .collect(),
    }
}

fn content_part_input(block: &ChatBlock) -> Option<ContentPart> {
    match block {
        ChatBlock::Text(text) => Some(ContentPart::InputText {
            text: text.to_string(),
        }),
        ChatBlock::Image { media_type, data } => Some(ContentPart::InputImage {
            image_url: format!("data:{media_type};base64,{data}"),
            detail: "high",
        }),
        _ => None,
    }
}

fn content_part_output(block: &ChatBlock) -> Option<ContentPart> {
    match block {
        ChatBlock::Text(text) => Some(ContentPart::OutputText {
            text: text.to_string(),
        }),
        _ => None,
    }
}

/// Streaming Responses parser. Tool arguments are assembled across deltas in
/// the same way as the Chat Completions parser, but the event names are richer.
#[derive(Debug, Default)]
pub struct StreamParser {
    names: HashMap<String, String>,
    /// Responses events use an `item_id` (for the output item) on argument
    /// deltas and a `call_id` on the item itself. Keep the alias so one tool
    /// call cannot turn into two starts in Modu's normalized stream.
    item_to_call: HashMap<String, String>,
    started: HashSet<String>,
    active: Option<String>,
    saw_args: HashSet<String>,
    saw_done: bool,
    native_seen: HashSet<String>,
    finished_calls: HashSet<String>,
    async_emitted: HashSet<String>,
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn saw_done(&self) -> bool {
        self.saw_done
    }

    pub fn parse(&mut self, data: &str) -> Result<Vec<StreamEvent>, serde_json::Error> {
        let trimmed = data.trim();
        // Some Responses-compatible gateways retain the Chat Completions
        // sentinel in addition to `response.completed`.
        if trimmed == "[DONE]" {
            self.saw_done = true;
            return Ok(vec![StreamEvent::Done { stop_reason: None }]);
        }
        let value: Value = serde_json::from_str(trimmed)?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut events = Vec::new();
        match kind {
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    events.push(StreamEvent::TextDelta(delta.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    events.push(StreamEvent::ReasoningDelta(delta.to_string()));
                }
            }
            "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    events.push(StreamEvent::ReasoningDelta(delta.to_string()));
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.output_item(item, &mut events, kind.ends_with(".done"));
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let raw_id = value
                    .get("call_id")
                    .or_else(|| value.get("item_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("response-call");
                let id = value
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| self.item_to_call.get(raw_id).cloned())
                    .unwrap_or_else(|| raw_id.to_string());
                self.ensure_started(&id, "", &mut events);
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.saw_args.insert(id);
                    events.push(StreamEvent::ToolInputDelta(delta.to_string()));
                }
            }
            "response.completed" => {
                if let Some(response) = value.get("response") {
                    if let Some(items) = response.get("output").and_then(Value::as_array) {
                        for item in items {
                            self.output_item(item, &mut events, true);
                        }
                    }
                    if let Some(id) = response.get("id").and_then(Value::as_str) {
                        events.push(StreamEvent::ResponseId(id.to_owned()));
                    }
                }

                if let Some(usage) = value
                    .get("response")
                    .and_then(|r| r.get("usage"))
                    .map(normalize_usage)
                {
                    events.push(StreamEvent::Usage(usage));
                }
                self.saw_done = true;
                events.push(StreamEvent::Done { stop_reason: None });
            }
            "response.incomplete" => {
                if let Some(response) = value.get("response") {
                    if let Some(items) = response.get("output").and_then(Value::as_array) {
                        for item in items {
                            self.output_item(item, &mut events, true);
                        }
                    }
                    if let Some(id) = response.get("id").and_then(Value::as_str) {
                        events.push(StreamEvent::ResponseId(id.to_owned()));
                    }
                    if let Some(usage) = response.get("usage") {
                        events.push(StreamEvent::Usage(normalize_usage(usage)));
                    }
                }
                self.saw_done = true;
                let reason = value
                    .get("response")
                    .and_then(|r| r.get("incomplete_details"))
                    .and_then(|r| r.get("reason"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                events.push(StreamEvent::Done {
                    stop_reason: reason,
                });
            }
            "error" => {
                let error = value.get("error").unwrap_or(&value);
                events.push(StreamEvent::ProviderError {
                    kind: error
                        .get("code")
                        .or_else(|| error.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("response_error")
                        .to_owned(),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Responses request failed")
                        .to_owned(),
                });
            }
            "response.failed" => {
                let error = value.get("response").and_then(|r| r.get("error"));
                let kind = error
                    .and_then(|e| e.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or("response_failed")
                    .to_string();
                let message = error
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Responses request failed")
                    .to_string();
                events.push(StreamEvent::ProviderError { kind, message });
            }
            _ => {}
        }
        Ok(events)
    }

    fn native_item(&mut self, item: &Value, events: &mut Vec<StreamEvent>) {
        if valid_native_item(item) {
            let raw = item.to_string();
            let key = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(&raw)
                .to_owned();
            if self.native_seen.insert(key) {
                events.push(StreamEvent::NativeResponseItem(raw));
            }
        }
    }

    fn output_item(&mut self, item: &Value, events: &mut Vec<StreamEvent>, done: bool) {
        if done {
            self.native_item(item, events);
        }
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("response-call")
            .to_string();
        if let Some(item_id) = item.get("id").and_then(Value::as_str) {
            self.item_to_call.insert(item_id.to_string(), id.clone());
        }
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        if done && self.finished_calls.contains(&id) {
            return;
        }
        self.ensure_started(&id, name, events);
        if !name.is_empty() {
            self.names.insert(id.clone(), name.to_string());
        }
        if done
            && !self.saw_args.contains(&id)
            && let Some(arguments) = item.get("arguments").and_then(Value::as_str)
            && !arguments.is_empty()
        {
            events.push(StreamEvent::ToolInputDelta(arguments.to_string()));
        }
        if done
            && item.get("async").and_then(Value::as_bool) == Some(true)
            && !id.is_empty()
            && !name.is_empty()
            && let Some(arguments) = item.get("arguments").and_then(Value::as_str)
            && serde_json::from_str::<Value>(arguments).is_ok_and(|v| v.is_object())
            && self.async_emitted.insert(id.clone())
        {
            events.push(StreamEvent::AsyncToolCall {
                id: id.clone(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            });
        }
        if done {
            self.finished_calls.insert(id);
            events.push(StreamEvent::BlockStop);
        }
    }

    fn ensure_started(&mut self, id: &str, name: &str, events: &mut Vec<StreamEvent>) {
        if !name.is_empty() {
            self.names.insert(id.to_string(), name.to_string());
        }
        if self.started.insert(id.to_string()) {
            events.push(StreamEvent::ToolUseStart {
                id: id.to_string(),
                name: self.names.get(id).cloned().unwrap_or_default(),
            });
        } else if self.active.as_deref() != Some(id) {
            events.push(StreamEvent::ToolUseSelect { id: id.to_string() });
        }
        self.active = Some(id.to_string());
    }
}

fn valid_native_item(item: &Value) -> bool {
    match item.get("type").and_then(Value::as_str) {
        Some("reasoning") => item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some(),
        Some("message") => {
            matches!(
                item.get("role").and_then(Value::as_str),
                Some("assistant" | "user")
            ) && item.get("content").and_then(Value::as_array).is_some()
        }
        Some("function_call") => ["call_id", "name", "arguments"]
            .iter()
            .all(|key| item.get(key).and_then(Value::as_str).is_some()),
        _ => false,
    }
}

fn normalize_usage(value: &Value) -> Usage {
    let input = value
        .get("input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = value
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Usage {
        input_tokens: input.saturating_sub(cached),
        output_tokens: value
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_input_tokens: cached,
        cache_creation_input_tokens: 0,
        model_ms: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chat::{CachePolicy, ChatTurn, ResponsesToolChoice};
    use modu_core::prompt::ToolSpec;

    fn request() -> ChatRequest {
        let mut request = ChatRequest::new("gpt-5.3-codex", "You are helpful", CachePolicy::Off);
        request.push(ChatTurn::user("inspect this"));
        request.tools = vec![ToolSpec::new("read", "read a file", r#"{"type":"object"}"#)];
        request
    }

    #[test]
    fn no_tool_choice_keeps_definitions_for_cached_review_prefix() {
        let mut req = request();
        let original = serde_json::to_value(to_wire(&req)).unwrap();
        assert_eq!(original["tool_choice"], "auto");
        let original_tools = original["tools"].clone();
        req.responses_options.tool_choice = ResponsesToolChoice::None;
        let wire = serde_json::to_value(to_wire(&req)).unwrap();
        assert_eq!(wire["tool_choice"], "none");
        assert_eq!(wire["tools"], original_tools);
    }

    #[test]
    fn completed_response_preserves_native_items_and_response_id() {
        let mut parser = StreamParser::new();
        let events = parser.parse(r#"{"type":"response.completed","response":{"id":"resp_1","output":[{"type":"reasoning","id":"rs_1","encrypted_content":"opaque","summary":[]},{"type":"message","id":"msg_1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"working"}]}]}}"#).unwrap();
        assert!(format!("{events:?}").contains("opaque"));
        assert!(format!("{events:?}").contains("commentary"));
        assert!(format!("{events:?}").contains("resp_1"));
    }

    #[test]
    fn native_items_roundtrip_without_duplicating_generic_blocks() {
        let reasoning = serde_json::json!({"type":"reasoning","id":"rs1","encrypted_content":"opaque","summary":[]});
        let message = serde_json::json!({"type":"message","id":"msg1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"working","annotations":[]}]});
        let tool = serde_json::json!({"type":"function_call","id":"fc1","call_id":"c1","name":"read","arguments":"{}"});
        let mut req = request();
        req.push(ChatTurn {
            role: ChatRole::Assistant,
            blocks: vec![
                ChatBlock::Reasoning("summary".into()),
                ChatBlock::Text("working".into()),
                ChatBlock::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    args: "{}".into(),
                },
                ChatBlock::NativeResponse(reasoning.to_string().into()),
                ChatBlock::NativeResponse(message.to_string().into()),
                ChatBlock::NativeResponse(tool.to_string().into()),
            ],
        });
        let wire = serde_json::to_value(to_wire(&req)).unwrap();
        assert_eq!(wire["input"].as_array().unwrap().len(), 4);
        assert_eq!(wire["input"][1], reasoning);
        assert_eq!(wire["input"][2], message);
        assert_eq!(wire["input"][3], tool);
    }

    #[test]
    fn partial_native_reasoning_keeps_generic_message_and_tool_call() {
        let mut req = request();
        req.push(ChatTurn {
            role: ChatRole::Assistant,
            blocks: vec![
                ChatBlock::NativeResponse(
                    r#"{"type":"reasoning","id":"r1","encrypted_content":"opaque","summary":[]}"#
                        .into(),
                ),
                ChatBlock::Text("reading".into()),
                ChatBlock::ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    args: "{}".into(),
                },
            ],
        });
        let wire = serde_json::to_value(to_wire(&req)).unwrap();
        assert_eq!(wire["input"].as_array().unwrap().len(), 4);
        assert_eq!(wire["input"][1]["encrypted_content"], "opaque");
        assert_eq!(wire["input"][2]["content"][0]["text"], "reading");
        assert_eq!(wire["input"][3]["call_id"], "c1");
    }

    #[test]
    fn partial_native_message_preserves_phase_and_unrepresented_text() {
        let mut req = request();
        req.push(ChatTurn { role: ChatRole::Assistant, blocks: vec![
            ChatBlock::NativeResponse(r#"{"type":"message","id":"m1","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"working"}]}"#.into()),
            ChatBlock::Text("working then finished".into()),
        ] });
        let wire = serde_json::to_value(to_wire(&req)).unwrap();
        assert_eq!(wire["input"].as_array().unwrap().len(), 3);
        assert_eq!(wire["input"][1]["phase"], "commentary");
        assert_eq!(wire["input"][2]["content"][0]["text"], " then finished");
    }

    #[test]
    fn native_done_items_are_not_duplicated_by_completed_event() {
        let mut parser = StreamParser::new();
        let item = serde_json::json!({"type":"reasoning","id":"r1","encrypted_content":"opaque","summary":[]});
        let first = parser
            .parse(&serde_json::json!({"type":"response.output_item.done","item":item}).to_string())
            .unwrap();
        let last = parser
            .parse(
                &serde_json::json!({"type":"response.completed","response":{"output":[item]}})
                    .to_string(),
            )
            .unwrap();
        assert_eq!(
            first
                .iter()
                .chain(&last)
                .filter(|e| matches!(e, StreamEvent::NativeResponseItem(_)))
                .count(),
            1
        );
    }

    #[test]
    fn interleaved_arguments_reconstruct_independent_calls() {
        let mut parser = StreamParser::new();
        let mut events = Vec::new();
        for id in ["a", "b"] {
            events.extend(parser.parse(&serde_json::json!({"type":"response.output_item.added","item":{"id":format!("item_{id}"),"type":"function_call","call_id":id,"name":"Read","arguments":""}}).to_string()).unwrap());
        }
        for (id, fragment) in [
            ("a", r#"{"path":"#),
            ("b", r#"{"path":"#),
            ("a", r#""one"}"#),
            ("b", r#""two"}"#),
        ] {
            events.extend(parser.parse(&serde_json::json!({"type":"response.function_call_arguments.delta","item_id":format!("item_{id}"),"delta":fragment}).to_string()).unwrap());
        }
        let mut active = String::new();
        let mut args = std::collections::HashMap::<String, String>::new();
        for event in events {
            match event {
                StreamEvent::ToolUseStart { id, .. } | StreamEvent::ToolUseSelect { id } => {
                    active = id
                }
                StreamEvent::ToolInputDelta(fragment) => {
                    args.entry(active.clone()).or_default().push_str(&fragment)
                }
                _ => {}
            }
        }
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(args.get("a").expect("first call retained"))
                .unwrap(),
            serde_json::json!({"path":"one"})
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(args.get("b").unwrap()).unwrap(),
            serde_json::json!({"path":"two"})
        );
        let done = parser.parse(r#"{"type":"response.output_item.done","item":{"id":"item_a","type":"function_call","call_id":"a","name":"Read","arguments":"{\"path\":\"one\"}"}}"#).unwrap();
        assert!(
            done.iter()
                .any(|event| matches!(event, StreamEvent::ToolUseSelect { id } if id == "a"))
        );
    }

    #[test]
    fn async_read_tools_are_explicitly_enabled_but_mutations_are_not() {
        let mut req = request();
        req.tools = [
            "Read",
            "ReadMany",
            "Skill",
            "WebFetch",
            "WebSearch",
            "Search",
            "Glob",
            "Bash",
            "Edit",
            "Task",
        ]
        .iter()
        .map(|name| ToolSpec::new(*name, "tool", r#"{"type":"object"}"#))
        .collect();
        let default = serde_json::to_value(to_wire(&req)).unwrap();
        assert!(
            default["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t.get("async").is_none())
        );
        assert!(default.get("service_tier").is_none());
        req.responses_options.async_tool_calls = true;
        req.responses_options.service_tier = Some("priority".into());
        let enabled = serde_json::to_value(to_wire(&req)).unwrap();
        for (index, tool) in enabled["tools"].as_array().unwrap().iter().enumerate() {
            assert_eq!(
                tool.get("async").and_then(Value::as_bool),
                (index < 7).then_some(true)
            );
        }
        assert_eq!(enabled["service_tier"], "priority");
    }

    #[test]
    fn complete_async_call_is_emitted_before_response_end_exactly_once() {
        let mut parser = StreamParser::new();
        let item = serde_json::json!({"type":"function_call","id":"fc1","call_id":"c1","name":"Read","arguments":"{\"path\":\"a\"}","async":true});
        assert!(
            !parser
                .parse(
                    &serde_json::json!({"type":"response.output_item.added","item":item})
                        .to_string()
                )
                .unwrap()
                .iter()
                .any(|event| matches!(event, StreamEvent::AsyncToolCall { .. }))
        );
        let events = parser
            .parse(&serde_json::json!({"type":"response.output_item.done","item":item}).to_string())
            .unwrap();
        assert!(events.iter().any(|event| matches!(event, StreamEvent::AsyncToolCall { id, name, arguments } if id == "c1" && name == "Read" && arguments == r#"{"path":"a"}"#)));
        let delta = events
            .iter()
            .position(|e| matches!(e, StreamEvent::ToolInputDelta(_)))
            .unwrap();
        let ready = events
            .iter()
            .position(|e| matches!(e, StreamEvent::AsyncToolCall { .. }))
            .unwrap();
        assert!(
            delta < ready,
            "fallback arguments must be normalized before complete async notification"
        );
        assert!(!parser.saw_done());
        let last = parser.parse(&serde_json::json!({"type":"response.completed","response":{"id":"r1","output":[item]}}).to_string()).unwrap();
        assert!(!last.iter().any(|event| matches!(
            event,
            StreamEvent::AsyncToolCall { .. } | StreamEvent::ToolInputDelta(_)
        )));
    }

    #[test]
    fn incomplete_or_unmarked_calls_are_not_dispatched_as_async() {
        for (arguments, marked) in [("{", true), ("[]", true), ("{}", false)] {
            let mut parser = StreamParser::new();
            let events = parser.parse(&serde_json::json!({"type":"response.output_item.done","item":{"type":"function_call","id":"fc1","call_id":"c1","name":"Read","arguments":arguments,"async":marked}}).to_string()).unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, StreamEvent::AsyncToolCall { .. }))
            );
        }
    }

    #[test]
    fn codex_request_uses_responses_items_and_native_tool_shape() {
        let value = serde_json::to_value(to_wire(&request())).unwrap();
        assert_eq!(value["stream"], true);
        assert_eq!(value["store"], false);
        assert_eq!(value["input"][0]["type"], "message");
        assert_eq!(value["tools"][0]["type"], "function");
        assert_eq!(value["tools"][0]["name"], "read");
        assert!(value["tools"][0].get("function").is_none());
    }

    #[test]
    fn response_events_preserve_text_reasoning_tools_and_usage() {
        let mut parser = StreamParser::new();
        assert_eq!(
            parser
                .parse(r#"{"type":"response.output_text.delta","delta":"hello"}"#)
                .unwrap(),
            vec![StreamEvent::TextDelta("hello".into())]
        );
        assert_eq!(
            parser
                .parse(r#"{"type":"response.reasoning_summary_text.delta","delta":"plan"}"#)
                .unwrap(),
            vec![StreamEvent::ReasoningDelta("plan".into())]
        );
        let start = parser
            .parse(r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc1","call_id":"call1","name":"read","arguments":""}}"#)
            .unwrap();
        assert_eq!(
            start,
            vec![StreamEvent::ToolUseStart {
                id: "call1".into(),
                name: "read".into()
            }]
        );
        assert_eq!(
            parser
                .parse(r#"{"type":"response.function_call_arguments.delta","call_id":"call1","delta":"{\"path\":\"a\"}"}"#)
                .unwrap(),
            vec![StreamEvent::ToolInputDelta(r#"{"path":"a"}"#.into())]
        );
        assert_eq!(
            parser
                .parse(r#"{"type":"response.function_call_arguments.delta","item_id":"fc1","delta":"}"}"#)
                .unwrap(),
            vec![StreamEvent::ToolInputDelta("}".into())],
            "item_id-only argument deltas must reuse the call id from output_item.added"
        );
        let completed = parser
            .parse(r#"{"type":"response.completed","response":{"usage":{"input_tokens":120,"input_tokens_details":{"cached_tokens":80},"output_tokens":12}}}"#)
            .unwrap();
        assert_eq!(
            completed,
            vec![
                StreamEvent::Usage(Usage {
                    input_tokens: 40,
                    output_tokens: 12,
                    cache_read_input_tokens: 80,
                    cache_creation_input_tokens: 0,
                    model_ms: 0,
                }),
                StreamEvent::Done { stop_reason: None },
            ]
        );
        assert!(parser.saw_done());
    }
    #[test]
    fn wire_explicitly_preserves_optional_function_arguments() {
        let mut req = request();
        let schema = serde_json::json!({"type":"object","properties":{"prompt":{"type":"string"},"reuse_agent_id":{"type":["integer","null"],"minimum":0}},"required":["prompt"]});
        req.tools = vec![ToolSpec::new("Task", "new or reuse", schema.to_string())];
        let wire = serde_json::to_value(to_wire(&req)).unwrap();
        assert_eq!(
            wire["tools"][0]["strict"], false,
            "Responses must not silently normalize optional fields into required fields"
        );
        assert_eq!(wire["tools"][0]["parameters"], schema);
    }
}
