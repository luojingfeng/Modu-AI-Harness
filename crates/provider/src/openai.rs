//! OpenAI Chat Completions protocol adapter.
//!
//! Broader coverage than the Anthropic protocol: official OpenAI, native
//! DeepSeek API, Moonshot, Tongyi, Ollama, vLLM, and the vast majority of
//! self-hosted gateways all expose this interface.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::ser::{SerializeSeq, SerializeStruct};
use serde::{Deserialize, Deserializer, Serialize};

use crate::StreamEvent;
use crate::anthropic::Usage;
use crate::chat::{ChatBlock, ChatRequest, ChatRole, ChatTurn};

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Request body.
#[derive(Debug, Clone, Serialize)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<WireTool>,
    #[serde(skip_serializing_if = "is_zero")]
    pub max_tokens: u32,
    pub stream: bool,
    /// Must be requested explicitly, or a streaming response omits `usage` —
    /// and without usage there is no cache-hit count, so cache optimisation
    /// loses its metric.
    pub stream_options: StreamOptions,
    /// Cache routing key. When `None` the **field is omitted from the wire**.
    ///
    /// `skip_serializing_if` rather than sending `null`: strict gateways may
    /// reject both "unknown field" and "known field with null", and `None`
    /// means "this endpoint does not recognise it, do not mention it". One
    /// fewer field is one fewer chance of a rejection.
    /// Reasoning intensity: `"none"`, `"low"`, …, `"max"`.
    ///
    /// Always sent, unlike [`Self::prompt_cache_key`] — and the difference is
    /// deliberate. That field is an optimisation the user never asked for, so
    /// omitting it costs nothing. This one is an instruction they *did* give:
    /// dropping it silently would leave a control that reports a level the
    /// model never received, which is the defect this whole change removes.
    ///
    /// A gateway that does not know a value answers 400 and **names the levels
    /// it accepts** (this is how the ladder here was confirmed against
    /// DeepSeek), which is a better failure than a setting that quietly does
    /// nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Thinking>,
    /// Kept **last**: adding it must leave every other byte of the body
    /// untouched (see `the_routing_key_does_not_disturb_the_rest_of_the_body`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
}

/// The OpenAI family's spelling of each level.
///
/// Same ladder as [`modu_core::Effort`], one different word: this vocabulary
/// says `none` where ours says `off`. Translating here rather than renaming the
/// enum keeps `off` — the word the picker shows and the command line accepts —
/// from being a special case in the UI.
fn effort_wire(e: modu_core::Effort) -> &'static str {
    match e {
        modu_core::Effort::Off => "none",
        other => other.as_str(),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Thinking {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamOptions {
    pub include_usage: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireMessage {
    pub role: String,
    /// Assistant messages that only contain tool calls may have null content.
    ///
    /// Typed as [`WireContent`] rather than `String`: messages with images
    /// must use the parts-array form.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<WireContent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<WireToolCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<Arc<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<Arc<str>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireToolCall {
    pub id: Arc<str>,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: WireFunction,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireFunction {
    pub name: Arc<str>,
    /// Arguments are a **JSON string**, not an object — another shape
    /// difference between OpenAI and Anthropic.
    pub arguments: Arc<str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireTool {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: WireToolDef,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireToolDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Translate a protocol-agnostic request into OpenAI wire format.
pub fn to_wire(req: &ChatRequest) -> ChatCompletionRequest {
    let mut messages = Vec::with_capacity(req.messages.len() + 1);

    // OpenAI treats system as the first message
    if !req.system.is_empty() {
        messages.push(system_message(&req.system));
    }

    let require_reasoning = requires_thinking_history(req);
    let last_user_idx = req
        .strip_prior_reasoning
        .then(|| req.messages.iter().rposition(|t| t.role == ChatRole::User))
        .flatten();
    for (idx, turn) in req.messages.iter().enumerate() {
        let strip_reasoning = last_user_idx.is_some_and(|cut| idx < cut);
        wire_messages_with_reasoning_opts(turn, &mut messages, require_reasoning, strip_reasoning);
    }

    ChatCompletionRequest {
        model: req.model.clone(),
        messages,
        tools: wire_tools(req),
        max_tokens: req.max_tokens,
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
        reasoning_effort: (req.deepseek_thinking != Some(false))
            .then(|| effort_wire(req.effort).to_string()),
        thinking: req.deepseek_thinking.map(|enabled| Thinking {
            kind: if enabled { "enabled" } else { "disabled" },
        }),
        prompt_cache_key: req.cache_key.as_ref().map(|k| k.to_string()),
    }
}

/// 流式序列化视图：**不建整棵请求的树**，一条消息一棵小树、写完就丢。
///
/// 理由与 Anthropic 侧同一份（见 `anthropic::AnthropicView` 的注释）：一次性
/// `to_wire` 出来的那棵树比请求体本身还大，而流式发送时它要活满整个上传窗口。
/// 字段顺序与 `skip_serializing_if` 必须和 [`ChatCompletionRequest`] 逐条一致——
/// `prompt_cache_key` 更是**必须最后**（`the_routing_key_does_not_disturb_the_rest_of_the_body`
/// 就是钉这件事的）。
pub struct OpenAiView<'a> {
    req: &'a ChatRequest,
    tools: Vec<WireTool>,
    reasoning_effort: Option<String>,
    thinking: Option<Thinking>,
    prompt_cache_key: Option<String>,
}

impl<'a> OpenAiView<'a> {
    pub fn new(req: &'a ChatRequest) -> Self {
        Self {
            tools: wire_tools(req),
            reasoning_effort: (req.deepseek_thinking != Some(false))
                .then(|| effort_wire(req.effort).to_string()),
            thinking: req.deepseek_thinking.map(|enabled| Thinking {
                kind: if enabled { "enabled" } else { "disabled" },
            }),
            prompt_cache_key: req.cache_key.as_ref().map(|k| k.to_string()),
            req,
        }
    }

    pub fn write_to(&self, w: &mut dyn std::io::Write) -> serde_json::Result<()> {
        serde_json::to_writer(w, self)
    }
}

impl Serialize for OpenAiView<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_struct("ChatCompletionRequest", 8)?;
        map.serialize_field("model", self.req.model.as_str())?;
        map.serialize_field("messages", &OpenAiMessagesView { req: self.req })?;
        if !self.tools.is_empty() {
            map.serialize_field("tools", &self.tools)?;
        }
        if self.req.max_tokens != 0 {
            map.serialize_field("max_tokens", &self.req.max_tokens)?;
        }
        map.serialize_field("stream", &true)?;
        map.serialize_field(
            "stream_options",
            &StreamOptions {
                include_usage: true,
            },
        )?;
        if let Some(effort) = &self.reasoning_effort {
            map.serialize_field("reasoning_effort", effort)?;
        }
        if let Some(thinking) = &self.thinking {
            map.serialize_field("thinking", thinking)?;
        }
        if let Some(key) = &self.prompt_cache_key {
            map.serialize_field("prompt_cache_key", key)?;
        }
        map.end()
    }
}

/// `messages` 数组：逐条 turn 展开、逐条序列化，**同一时刻只有一条 turn 的消息**。
struct OpenAiMessagesView<'a> {
    req: &'a ChatRequest,
}

impl Serialize for OpenAiMessagesView<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let system = (!self.req.system.is_empty()).then(|| system_message(&self.req.system));
        let count = self.req.messages.len() + usize::from(system.is_some());
        let mut seq = s.serialize_seq(Some(count))?;
        if let Some(message) = &system {
            seq.serialize_element(message)?;
        }
        // 一条 turn 可以展开成好几条消息（工具结果各自成条、图片另起一条），
        // 所以这里得有个小缓冲——只装得下"当前这一条 turn"，下一轮就清掉。
        let mut expanded: Vec<WireMessage> = Vec::with_capacity(2);
        let require_reasoning = requires_thinking_history(self.req);
        let last_user_idx = self
            .req
            .strip_prior_reasoning
            .then(|| {
                self.req
                    .messages
                    .iter()
                    .rposition(|t| t.role == ChatRole::User)
            })
            .flatten();
        for (idx, turn) in self.req.messages.iter().enumerate() {
            expanded.clear();
            let strip_reasoning = last_user_idx.is_some_and(|cut| idx < cut);
            wire_messages_with_reasoning_opts(
                turn,
                &mut expanded,
                require_reasoning,
                strip_reasoning,
            );
            for message in &expanded {
                seq.serialize_element(message)?;
            }
        }
        seq.end()
    }
}

/// system 在 OpenAI 这边是**第一条消息**。
fn system_message(system: &Arc<str>) -> WireMessage {
    WireMessage {
        role: "system".into(),
        content: Some(WireContent::Text(Arc::clone(system))),
        tool_calls: Vec::new(),
        tool_call_id: None,
        reasoning_content: None,
    }
}

/// 工具表 → wire。两条路共用。
fn wire_tools(req: &ChatRequest) -> Vec<WireTool> {
    req.tools
        .iter()
        .map(|t| WireTool {
            kind: "function".into(),
            function: WireToolDef {
                name: t.name.to_string(),
                description: t.description.to_string(),
                parameters: serde_json::from_str(&t.schema)
                    .unwrap_or_else(|_| serde_json::json!({"type": "object"})),
            },
        })
        .collect()
}

/// 一条 `ChatTurn` → **0..n 条** wire 消息，追加到 `out`。
///
/// 一条 turn 可以展开成好几条：工具结果在 OpenAI 这边各自成条（Anthropic 是把它们
/// 折进同一条 user 消息里），工具返回的图片还要再起一条 user 消息——因为 `tool`
/// 消息只能带文本。
///
/// **两条路共用这一个转换**：一次性 `to_wire`（基准实现）与流式视图（生产路径）。
/// 共用是刻意的——前缀缓存对字节敏感，两条路漂开不会报错，只会让命中率悄悄归零。
pub fn wire_messages(turn: &ChatTurn, out: &mut Vec<WireMessage>) {
    wire_messages_with_reasoning(turn, out, false);
}

/// DeepSeek thinking requests carrying tools require the field on every
/// assistant, including host-generated calls and older plain-text answers.
/// Some gateways identify the model without the native toggle.
fn requires_thinking_history(req: &ChatRequest) -> bool {
    !req.tools.is_empty()
        && match req.deepseek_thinking {
            Some(enabled) => enabled,
            None => {
                req.effort != modu_core::Effort::Off
                    && req
                        .model
                        .rsplit('/')
                        .next()
                        .is_some_and(|model| model == "deepseek" || model.starts_with("deepseek-"))
            }
        }
}

fn wire_messages_with_reasoning(
    turn: &ChatTurn,
    out: &mut Vec<WireMessage>,
    require_reasoning: bool,
) {
    wire_messages_with_reasoning_opts(turn, out, require_reasoning, false);
}

fn wire_messages_with_reasoning_opts(
    turn: &ChatTurn,
    out: &mut Vec<WireMessage>,
    require_reasoning: bool,
    strip_reasoning: bool,
) {
    match turn.role {
        ChatRole::User => {
            out.push(WireMessage {
                role: "user".into(),
                content: user_content(&turn.blocks),
                tool_calls: Vec::new(),
                tool_call_id: None,
                reasoning_content: None,
            });
        }
        ChatRole::Assistant => {
            let text = join_text(&turn.blocks);
            let calls: Vec<WireToolCall> = turn
                .blocks
                .iter()
                .filter_map(|b| match b {
                    ChatBlock::ToolCall { id, name, args } => Some(WireToolCall {
                        id: Arc::clone(id),
                        kind: "function".into(),
                        function: WireFunction {
                            name: Arc::clone(name),
                            arguments: Arc::clone(args),
                        },
                    }),
                    _ => None,
                })
                .collect();
            // 截断或旧会话可能只剩 reasoning；它不满足 assistant 的正文/工具要求。
            // 在两种序列化路径共用的边界过滤，不修改原始历史。
            if text.as_ref().is_none_or(|text| text.is_empty()) && calls.is_empty() {
                return;
            }
            out.push(WireMessage {
                // Content must be null when there are only tool calls;
                // an empty string is rejected by some gateways
                content: text.map(WireContent::Text),
                role: "assistant".into(),
                tool_calls: calls,
                tool_call_id: None,
                // Preserve every known opaque byte. A missing block means no
                // recorded reasoning; an empty wire field adds no invented text
                // and does not rewrite the session or its native response items.
                reasoning_content: if strip_reasoning {
                    require_reasoning.then(|| Arc::<str>::from(""))
                } else {
                    join_reasoning(&turn.blocks)
                        .or_else(|| require_reasoning.then(|| Arc::<str>::from("")))
                },
            });
        }
        ChatRole::Tool => {
            // OpenAI gives each tool result its own message (Anthropic
            // folds them into one user message). This expansion is
            // required, or the gateway reports a parameter error.
            for block in &turn.blocks {
                if let ChatBlock::ToolResult {
                    call_id, content, ..
                } = block
                {
                    out.push(WireMessage {
                        role: "tool".into(),
                        content: Some(WireContent::Text(Arc::clone(content))),
                        tool_calls: Vec::new(),
                        tool_call_id: Some(Arc::clone(call_id)),
                        reasoning_content: None,
                    });
                }
            }
            // Images returned by a tool (Read on a screenshot). A `tool`
            // message can only carry text, so they follow as a user
            // message — the same split Anthropic avoids by putting
            // blocks in one turn. Without this they are dropped silently
            // and the model sees a tool result that mentions an image it
            // cannot look at.
            let images: Vec<&ChatBlock> = turn
                .blocks
                .iter()
                .filter(|b| matches!(b, ChatBlock::Image { .. }))
                .collect();
            if !images.is_empty() {
                let mut parts = vec![WirePart::Text {
                    text: Arc::from(TOOL_IMAGE_NOTE),
                }];
                for block in images {
                    if let ChatBlock::Image { media_type, data } = block {
                        parts.push(WirePart::ImageUrl {
                            image_url: WireImageUrl {
                                url: format!("data:{media_type};base64,{data}"),
                            },
                        });
                    }
                }
                out.push(WireMessage {
                    role: "user".into(),
                    content: Some(WireContent::Parts(parts)),
                    tool_calls: Vec::new(),
                    tool_call_id: None,
                    reasoning_content: None,
                });
            }
        }
    }
}

/// Message content. Plain text is a string; with images it is a parts array.
///
/// This is not a style choice: OpenAI **requires** the array form for
/// messages that contain images; stuffing a string is rejected outright.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WireContent {
    Text(Arc<str>),
    Parts(Vec<WirePart>),
}

impl WireContent {
    /// Take the plain-text form. A parts array (including images) returns
    /// `None`.
    pub fn as_text(&self) -> Option<&str> {
        match self {
            WireContent::Text(t) => Some(t),
            WireContent::Parts(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WirePart {
    Text { text: Arc<str> },
    ImageUrl { image_url: WireImageUrl },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireImageUrl {
    /// A data URI of the form `data:<mime>;base64,<payload>`.
    pub url: String,
}

/// Says what a tool-attached image is, so the picture does not show up as an
/// unexplained message.
const TOOL_IMAGE_NOTE: &str = "[image returned by the tool call above]";

/// Render a user turn's blocks into OpenAI content.
fn user_content(blocks: &[ChatBlock]) -> Option<WireContent> {
    let has_image = blocks.iter().any(|b| matches!(b, ChatBlock::Image { .. }));
    if !has_image {
        return join_text(blocks).map(WireContent::Text);
    }
    let parts: Vec<WirePart> = blocks
        .iter()
        .filter_map(|b| match b {
            ChatBlock::Text(t) => Some(WirePart::Text {
                text: Arc::clone(t),
            }),
            ChatBlock::Image { media_type, data } => Some(WirePart::ImageUrl {
                image_url: WireImageUrl {
                    url: format!("data:{media_type};base64,{data}"),
                },
            }),
            _ => None,
        })
        .collect();
    Some(WireContent::Parts(parts))
}

/// Join several text blocks into one.
///
/// A single block is the common case (a message usually has one), and then
/// we share the reference — OpenAI requires content to be a string, but it
/// does not require that string to be a fresh allocation. Allocate only when
/// we actually need to concatenate.
fn join_reasoning(blocks: &[ChatBlock]) -> Option<Arc<str>> {
    let mut chunks = blocks.iter().filter_map(|b| match b {
        ChatBlock::Reasoning(t) => Some(t),
        _ => None,
    });
    let first = chunks.next()?;
    let Some(second) = chunks.next() else {
        return Some(Arc::clone(first));
    };
    let mut joined = String::with_capacity(first.len() + second.len());
    joined.push_str(first);
    joined.push_str(second);
    for chunk in chunks {
        joined.push_str(chunk);
    }
    Some(joined.into())
}

fn join_text(blocks: &[ChatBlock]) -> Option<Arc<str>> {
    let mut texts = blocks.iter().filter_map(|b| match b {
        ChatBlock::Text(t) => Some(t),
        _ => None,
    });
    let first = texts.next()?;
    let Some(second) = texts.next() else {
        return Some(Arc::clone(first));
    };
    let mut out = String::with_capacity(first.len() + second.len());
    out.push_str(first);
    out.push_str(second);
    for t in texts {
        out.push_str(t);
    }
    Some(out.into())
}

// ── stream parsing ──

/// Compatible gateways may send explicit null for an empty optional array.
/// Keep missing/null equivalent to [], while rejecting other malformed shapes.
fn deserialize_nullable_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<Vec<T>>::deserialize(deserializer).map(Option::unwrap_or_default)
}

#[derive(Debug, Deserialize)]
struct Chunk {
    #[serde(default, deserialize_with = "deserialize_nullable_vec")]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<WireUsage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable_vec")]
    tool_calls: Vec<ToolCallDelta>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: u32,
    /// Present only on the first fragment.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct FunctionDelta {
    /// Present only on the first fragment.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct WireUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    /// Native DeepSeek field.
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    /// The other half from DeepSeek: **missed** input, complementary to hit
    /// (measured `hit + miss == prompt_tokens`), so it is not an independent
    /// third quantity.
    ///
    /// The field is kept so this struct matches the on-the-wire shape and
    /// gives the "why we do not map it" explanation below a place to land;
    /// its value is deliberately discarded during normalisation.
    #[serde(default)]
    #[allow(dead_code)]
    prompt_cache_miss_tokens: Option<u64>,
    /// Official OpenAI field.
    #[serde(default)]
    prompt_tokens_details: Option<PromptDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

impl WireUsage {
    /// Normalise onto our [`Usage`].
    ///
    /// **The key difference**: OpenAI's `prompt_tokens` **includes** the
    /// cache-hit portion, while Anthropic's `input_tokens` does not (they
    /// report them separately). Failing to subtract over-counts input and
    /// under-counts the cache hit rate.
    fn normalize(&self) -> Usage {
        let cache_read = self
            .prompt_cache_hit_tokens
            .or_else(|| self.prompt_tokens_details.as_ref().map(|d| d.cached_tokens))
            .unwrap_or(0);

        Usage {
            input_tokens: self.prompt_tokens.saturating_sub(cache_read),
            output_tokens: self.completion_tokens,
            cache_read_input_tokens: cache_read,
            // `prompt_cache_miss_tokens` **must not** map onto cache_creation.
            // It is complementary to hit (measured hit + miss == prompt_tokens),
            // and `input_tokens` above is already `prompt - hit` — recording
            // the same quantity twice makes `Usage::prompt_tokens()` count the
            // uncached part twice: at a 61% hit rate input is inflated 39% and
            // the hit rate displays as 44%. Besides, OpenAI-compatible
            // endpoints have no "write to cache" billing line; a miss is
            // ordinary input, already recorded in input_tokens.
            cache_creation_input_tokens: 0,
            model_ms: 0,
        }
    }
}

/// Incremental parser for OpenAI streaming responses.
///
/// State is required: a tool call's `id` and `name` appear only on the first
/// fragment; later fragments carry only `arguments` pieces. To know "when to
/// emit ToolUseStart" we must remember which indexes have already started.
#[derive(Debug, Default)]
pub struct StreamParser {
    started: HashSet<u32>,
    tool_ids: HashMap<u32, String>,
    active: Option<u32>,
    saw_done: bool,
}

impl StreamParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn saw_done(&self) -> bool {
        self.saw_done
    }

    /// Parse one `data:` line and return the events it produces.
    ///
    /// One fragment may produce several events (e.g. text and a tool call
    /// together).
    pub fn parse(&mut self, data: &str) -> Result<Vec<StreamEvent>, serde_json::Error> {
        let trimmed = data.trim();

        // OpenAI marks stream end with the literal [DONE], not a structured event
        if trimmed == "[DONE]" {
            self.saw_done = true;
            return Ok(vec![StreamEvent::Done { stop_reason: None }]);
        }

        let chunk: Chunk = serde_json::from_str(trimmed)?;
        let mut events = Vec::new();

        // usage usually appears on the last fragment, which may have no choices
        if let Some(u) = &chunk.usage {
            events.push(StreamEvent::Usage(u.normalize()));
        }

        for choice in &chunk.choices {
            if let Some(reasoning) = &choice.delta.reasoning_content
                && !reasoning.is_empty()
            {
                events.push(StreamEvent::ReasoningDelta(reasoning.clone()));
            }
            if let Some(text) = &choice.delta.content
                && !text.is_empty()
            {
                events.push(StreamEvent::TextDelta(text.clone()));
            }

            for call in &choice.delta.tool_calls {
                if self.started.insert(call.index) {
                    // First fragment: id and function name
                    let id = call
                        .id
                        .clone()
                        .unwrap_or_else(|| format!("call_{}", call.index));
                    self.tool_ids.insert(call.index, id.clone());
                    events.push(StreamEvent::ToolUseStart {
                        id,
                        name: call
                            .function
                            .as_ref()
                            .and_then(|f| f.name.clone())
                            .unwrap_or_default(),
                    });
                } else if self.active != Some(call.index) {
                    events.push(StreamEvent::ToolUseSelect {
                        id: self.tool_ids[&call.index].clone(),
                    });
                }
                self.active = Some(call.index);
                if let Some(args) = call.function.as_ref().and_then(|f| f.arguments.clone())
                    && !args.is_empty()
                {
                    events.push(StreamEvent::ToolInputDelta(args));
                }
            }

            if let Some(reason) = &choice.finish_reason {
                events.push(StreamEvent::Done {
                    stop_reason: Some(reason.clone()),
                });
            }
        }

        Ok(events)
    }
}

/// Extract from an OpenAI tool_calls argument string — for tests and debugging.
pub fn tool_call_id_of(block: &ChatBlock) -> Option<&str> {
    match block {
        ChatBlock::ToolCall { id, .. } => Some(id),
        _ => None,
    }
}

/// For upper layers constructing an assistant turn.
pub fn assistant_with_tool_calls(text: &str, calls: Vec<ChatBlock>) -> ChatTurn {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(ChatBlock::Text(text.into()));
    }
    blocks.extend(calls);
    ChatTurn {
        role: ChatRole::Assistant,
        blocks,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn deepseek_adapter_does_not_leak_responses_only_capabilities() {
        let mut req = crate::ChatRequest::new("deepseek-flash", "sys", crate::CachePolicy::Off);
        req.effort = modu_core::Effort::Medium;
        req.configure_endpoint("https://api.deepseek.com/v1");
        req.tools = vec![modu_core::prompt::ToolSpec::new(
            "Read",
            "read",
            r#"{"type":"object"}"#,
        )];
        req.responses_options.async_tool_calls = true;
        req.responses_options.steering = true;
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.service_tier = Some("priority".into());
        req.responses_options.verbosity = Some("low".into());
        let body = serde_json::to_value(to_wire(&req)).unwrap();
        for field in [
            "async",
            "steering",
            "service_tier",
            "verbosity",
            "previous_response_id",
        ] {
            assert!(body.get(field).is_none(), "unexpected field {field}");
            assert!(
                body["tools"][0].get(field).is_none(),
                "unexpected tool field {field}"
            );
        }
        assert!(body.get("thinking").is_some());
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "medium");
        let mut encoded = Vec::new();
        OpenAiView::new(&req).write_to(&mut encoded).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&encoded).unwrap(),
            body
        );
    }

    #[test]
    fn native_deepseek_off_disables_thinking_without_leaking_to_other_hosts() {
        for (endpoint, native) in [
            ("https://api.deepseek.com/v1", true),
            ("https://api.openai.com/v1", false),
            ("https://api.deepseek.com.example.org/v1", false),
            ("https://gateway.example.org/deepseek", false),
        ] {
            let mut req = ChatRequest::new("m", "sys", CachePolicy::Off);
            req.effort = modu_core::Effort::Off;
            req.configure_endpoint(endpoint);
            let body = serde_json::to_value(to_wire(&req)).unwrap();
            if native {
                assert_eq!(body["thinking"]["type"], "disabled");
                assert!(body.get("reasoning_effort").is_none());
            } else {
                assert!(body.get("thinking").is_none());
                assert_eq!(body["reasoning_effort"], "none");
            }
        }
    }

    #[test]
    fn deepseek_reasoning_delta_is_not_discarded() {
        let events = StreamParser::new()
            .parse(r#"{"choices":[{"delta":{"reasoning_content":"retained opaque reasoning"}}]}"#)
            .unwrap();
        assert_eq!(
            events.len(),
            1,
            "reasoning is required for tool-loop prefix continuity"
        );
    }

    #[test]
    fn nullable_stream_tool_calls_keep_text_and_stop() {
        for tool_calls in ["null", "[]"] {
            let mut parser = StreamParser::new();
            let events = parser
                .parse(&format!(
                    r#"{{"choices":[{{"delta":{{"content":"OK","tool_calls":{tool_calls}}},"finish_reason":"stop"}}]}}"#
                ))
                .expect("an empty optional tool-call collection must not end the request");
            assert_eq!(events.len(), 2);
            assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "OK"));
            assert!(
                matches!(&events[1], StreamEvent::Done { stop_reason: Some(reason) } if reason == "stop")
            );
            assert!(!parser.saw_done());
            parser.parse("[DONE]").unwrap();
            assert!(parser.saw_done());
        }
    }

    #[test]
    fn nullable_stream_choices_keep_usage() {
        let events = StreamParser::new()
            .parse(r#"{"choices":null,"usage":{"prompt_tokens":17,"completion_tokens":2,"prompt_cache_hit_tokens":3}}"#)
            .expect("a usage-only fragment may have no choices");
        assert_eq!(events.len(), 1);
        let StreamEvent::Usage(usage) = &events[0] else {
            panic!("expected the usage event");
        };
        assert_eq!(usage.input_tokens, 14);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.cache_read_input_tokens, 3);
    }

    #[test]
    fn nullable_stream_tool_calls_keep_fragmented_input() {
        let mut parser = StreamParser::new();
        let start = parser
            .parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_read","function":{"name":"Read","arguments":"{\"path\":"}}]}}]}"#)
            .unwrap();
        assert!(
            matches!(&start[0], StreamEvent::ToolUseStart { id, name } if id == "call_read" && name == "Read")
        );
        assert!(
            parser
                .parse(r#"{"choices":[{"delta":{"tool_calls":null}}]}"#)
                .unwrap()
                .is_empty()
        );
        let continuation = parser
            .parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"file.md\"}"}}]},"finish_reason":"tool_calls"}]}"#)
            .unwrap();
        assert_eq!(continuation.len(), 2);
        let mut arguments = String::new();
        for event in start.iter().chain(&continuation) {
            if let StreamEvent::ToolInputDelta(text) = event {
                arguments.push_str(text);
            }
        }
        assert_eq!(arguments, r#"{"path":"file.md"}"#);
        assert!(
            matches!(&continuation[1], StreamEvent::Done { stop_reason: Some(reason) } if reason == "tool_calls")
        );
    }

    #[test]
    fn nullable_stream_collections_reject_wrong_shapes() {
        for data in [
            r#"{"choices":{}}"#,
            r#"{"choices":"invalid"}"#,
            r#"{"choices":[null]}"#,
            r#"{"choices":[{"delta":{"tool_calls":{}}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":true}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[null]}}]}"#,
        ] {
            assert!(StreamParser::new().parse(data).is_err(), "accepted {data}");
        }
    }

    #[test]
    fn a_user_message_with_an_image_becomes_a_parts_array() {
        // OpenAI **requires** the array form for messages with images;
        // stuffing a string is rejected outright
        let mut req = ChatRequest::new("m", "sys", CachePolicy::Off);
        let mut turn = ChatTurn::user("look at this image");
        turn.blocks.push(ChatBlock::image("image/png", &[1, 2, 3]));
        Arc::make_mut(&mut req.messages).push(turn);

        let wire = to_wire(&req);
        let body = serde_json::to_value(&wire).unwrap();
        let content = &body["messages"][1]["content"];
        assert!(
            content.is_array(),
            "must be an array when an image is present: {content}"
        );
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert!(
            content[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,"),
            "must be a data URI"
        );
    }

    #[test]
    fn a_text_only_message_keeps_the_plain_string_form() {
        // Do not introduce the array form for text-only messages — that
        // would reshape every existing request
        let mut req = ChatRequest::new("m", "sys", CachePolicy::Off);
        Arc::make_mut(&mut req.messages).push(ChatTurn::user("just text"));
        let body = serde_json::to_value(to_wire(&req)).unwrap();
        assert!(body["messages"][1]["content"].is_string());
    }

    #[test]
    fn image_base64_is_standard_alphabet() {
        // The URL-safe alphabet is judged illegal base64 by gateways
        let block = ChatBlock::image("image/png", &[0xfb, 0xff, 0xbf]);
        let ChatBlock::Image { data, .. } = block else {
            panic!("expected an image block")
        };
        // Standard base64 of these bytes is `+/+/`; the URL-safe alphabet
        // would give `-_+/`. The wrong alphabet yields a vague "illegal
        // base64" from the gateway, which is hard to diagnose.
        assert_eq!(&*data, "+/+/");
    }

    use super::*;
    // Tests only: production code does not consume cache policy (prefix
    // cache on OpenAI-compatible endpoints is automatic, with no
    // breakpoints to set), so the import lives in the test module rather
    // than at the file top.
    use crate::chat::CachePolicy;
    use modu_core::prompt::ToolSpec;

    /// Take plain-text content. `WireContent` may be a parts array, so
    /// `as_deref` is unusable.
    fn text_of(c: &Option<WireContent>) -> Option<&str> {
        c.as_ref().and_then(|c| c.as_text())
    }

    fn sample() -> ChatRequest {
        let mut r = ChatRequest::new("deepseek-chat", "you are an assistant", CachePolicy::Off);
        r.push(ChatTurn::user("hello"));
        r
    }

    #[test]
    fn automatic_output_limit_is_omitted_in_both_wire_paths() {
        let mut req = sample();
        req.max_tokens = 0;
        let expected = serde_json::to_value(to_wire(&req)).unwrap();
        assert!(expected.get("max_tokens").is_none());
        let mut bytes = Vec::new();
        OpenAiView::new(&req).write_to(&mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            expected
        );
    }

    #[test]
    fn reasoning_only_history_is_omitted_in_both_request_paths() {
        for blocks in [
            vec![],
            vec![ChatBlock::Reasoning("unfinished thought".into())],
            vec![
                ChatBlock::Text("".into()),
                ChatBlock::Reasoning("thought".into()),
            ],
        ] {
            let mut req = sample();
            req.push(ChatTurn {
                role: ChatRole::Assistant,
                blocks,
            });
            req.push(ChatTurn::user("continue"));
            let value = serde_json::to_value(to_wire(&req)).unwrap();
            assert_eq!(value["messages"].as_array().unwrap().len(), 3);
            let mut bytes = Vec::new();
            OpenAiView::new(&req).write_to(&mut bytes).unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                value
            );
        }
    }

    #[test]
    fn system_becomes_the_first_message() {
        // OpenAI has no top-level system field
        let wire = to_wire(&sample());
        assert_eq!(wire.messages[0].role, "system");
        assert_eq!(
            text_of(&wire.messages[0].content),
            Some("you are an assistant")
        );
        assert_eq!(wire.messages[1].role, "user");
    }

    #[test]
    fn empty_system_is_omitted() {
        let mut r = sample();
        r.system = "".into();
        let wire = to_wire(&r);
        assert_eq!(wire.messages.len(), 1);
        assert_eq!(wire.messages[0].role, "user");
    }

    // ── reasoning effort ──

    /// 每一种形状各来一条：纯文本、工具调用、工具结果（各自成条）、工具返回的
    /// 图片（要另起一条 user 消息）、图片块、reasoning、缓存路由 key。
    fn shaped_request(cache_key: Option<&str>) -> ChatRequest {
        let mut req = ChatRequest::new("deepseek-flash", "你是助手", CachePolicy::Off);
        req.max_tokens = 8192;
        req.cache_key = cache_key.map(Arc::from);
        req.tools = vec![
            ToolSpec::new("read", "读取文件", r#"{"type":"object"}"#),
            ToolSpec::new("write", "写文件", r#"{"type":"object"}"#),
        ];
        req.push(ChatTurn::user("看看 /tmp/中文 目录"));
        req.push(ChatTurn {
            role: ChatRole::Assistant,
            blocks: vec![
                ChatBlock::Reasoning(Arc::from("先读文件")),
                ChatBlock::Text(Arc::from("我来读一下。")),
                ChatBlock::ToolCall {
                    id: Arc::from("call_1"),
                    name: Arc::from("read"),
                    args: Arc::from(r#"{"path":"/tmp/中文/a.rs"}"#),
                },
            ],
        });
        req.push(ChatTurn {
            role: ChatRole::Tool,
            blocks: vec![
                ChatBlock::ToolResult {
                    call_id: Arc::from("call_1"),
                    content: Arc::from("fn main() { println!(\"你好\"); }"),
                    is_error: false,
                },
                // 第二个结果：必须各自成条（OpenAI 的展开规则）
                ChatBlock::ToolResult {
                    call_id: Arc::from("call_2"),
                    content: Arc::from("第二个结果"),
                    is_error: true,
                },
                ChatBlock::Image {
                    media_type: "image/png".into(),
                    data: Arc::from("iVBORw0KGgoAAAANSUhEUg=="),
                },
            ],
        });
        req.push(ChatTurn::user("继续"));
        req
    }

    #[test]
    fn the_streaming_view_is_byte_identical_to_to_wire() {
        // 前缀缓存靠这条：流式（生产路径）的字节必须和 `to_wire` + `to_vec` 一字不差。
        // `prompt_cache_key` 必须在**最后**、且只在存在时出现——那条最严的
        // 前缀比较测试就钉在这上面，这里两种都过一遍。
        for key in [None, Some("route-42")] {
            for (system, tool_count) in [("你是助手", 2usize), ("", 2), ("你是助手", 0)] {
                let mut req = shaped_request(key);
                req.system = Arc::from(system);
                req.tools.truncate(tool_count);
                let expected = serde_json::to_vec(&to_wire(&req)).unwrap();
                let mut got = Vec::new();
                OpenAiView::new(&req).write_to(&mut got).unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&got),
                    String::from_utf8_lossy(&expected),
                    "cache_key={key:?} system={system:?} tools={tool_count}"
                );
            }
        }
    }

    #[test]
    fn every_level_reaches_the_wire_under_its_own_name() {
        // The point of the whole change: the picker's choice must arrive, and
        // arrive as the thing the user picked. DeepSeek validates these exact
        // spellings — its 422 for an unknown one lists
        // `none, minimal, low, medium, high, xhigh, max`.
        for (level, want) in [
            (modu_core::Effort::Off, "none"),
            (modu_core::Effort::Low, "low"),
            (modu_core::Effort::Medium, "medium"),
            (modu_core::Effort::High, "high"),
            (modu_core::Effort::XHigh, "xhigh"),
            (modu_core::Effort::Max, "max"),
        ] {
            let mut r = ChatRequest::new("m", "system", CachePolicy::Off);
            r.effort = level;
            let body = serde_json::to_value(to_wire(&r)).unwrap();
            assert_eq!(body["reasoning_effort"], want, "{level:?}");
        }
    }

    #[test]
    fn the_default_level_is_high_not_absent() {
        // `Effort::default()` is what an untouched client sends. It has to be
        // present: omitting the field means "backend default", which is how
        // the setting silently stopped working before.
        let r = ChatRequest::new("m", "system", CachePolicy::Off);
        let body = serde_json::to_value(to_wire(&r)).unwrap();
        assert_eq!(body["reasoning_effort"], "high");
    }

    // ── cache routing key ──

    /// A minimal usable request; `cache_key` is supplied by the caller.
    fn req_with_key(key: Option<&str>) -> ChatRequest {
        let mut r = ChatRequest::new("m", "system", CachePolicy::Off);
        Arc::make_mut(&mut r.messages).push(ChatTurn {
            role: ChatRole::User,
            blocks: vec![ChatBlock::Text("hello".into())],
        });
        r.cache_key = key.map(Arc::from);
        r
    }

    #[test]
    fn no_routing_key_means_no_field_at_all() {
        // Not sending null — the **entire field is absent**. Strict gateways
        // may reject both "unknown field" and "known field with null", and
        // `None` means "this endpoint does not recognise it, do not mention it"
        let body = serde_json::to_string(&to_wire(&req_with_key(None))).unwrap();
        assert!(
            !body.contains("prompt_cache_key"),
            "this field should be absent: {body}"
        );
    }

    #[test]
    fn a_routing_key_is_sent_verbatim_when_present() {
        let body = serde_json::to_string(&to_wire(&req_with_key(Some("s-42")))).unwrap();
        assert!(body.contains(r#""prompt_cache_key":"s-42""#), "{body}");
    }

    #[test]
    fn the_routing_key_does_not_disturb_the_rest_of_the_body() {
        // It only adds one field. The rest of the prefix/suffix must be
        // byte-identical — otherwise this optimisation knocks out the cache
        // itself, which is not worth it
        let a = serde_json::to_string(&to_wire(&req_with_key(None))).unwrap();
        let b = serde_json::to_string(&to_wire(&req_with_key(Some("s-42")))).unwrap();
        assert!(
            a.len() < b.len(),
            "the body should be longer after attaching the key"
        );
        assert!(
            b.contains(a.trim_end_matches('}')),
            "should be identical except for the new field"
        );
    }

    #[test]
    fn the_anthropic_wire_never_carries_a_routing_key() {
        // That protocol uses explicit breakpoints, not "routing". Carrying
        // the OpenAI field over is an unknown field, with the same 400 as
        // above
        let mut r = req_with_key(Some("s-42"));
        r.cache = CachePolicy::Long;
        let body = serde_json::to_string(&crate::anthropic::to_wire(&r)).unwrap();
        assert!(!body.contains("prompt_cache_key"), "{body}");
    }

    #[test]
    fn stream_options_always_request_usage() {
        // Without usage there is no cache-hit count, so cache optimisation
        // loses its metric
        let wire = to_wire(&sample());
        assert!(wire.stream);
        assert!(wire.stream_options.include_usage);
    }

    #[test]
    fn assistant_tool_calls_use_function_shape() {
        let mut r = sample();
        r.push(assistant_with_tool_calls(
            "",
            vec![ChatBlock::ToolCall {
                id: "call_1".into(),
                name: "read".into(),
                args: r#"{"path":"a.rs"}"#.into(),
            }],
        ));
        let wire = to_wire(&r);
        // Find by role, not index: to_wire inserts a system message at the front
        let msg = wire
            .messages
            .iter()
            .find(|m| m.role == "assistant")
            .expect("should have an assistant message");
        assert_eq!(msg.role, "assistant");
        assert!(
            msg.content.is_none(),
            "content should be null when there are only tool calls"
        );
        assert_eq!(msg.tool_calls[0].kind, "function");
        assert_eq!(msg.tool_calls[0].function.name.as_ref(), "read");
        // Arguments are a JSON string, not an object
        assert!(msg.tool_calls[0].function.arguments.starts_with('{'));
    }

    #[test]
    fn assistant_with_both_text_and_calls_keeps_the_text() {
        let mut r = sample();
        r.push(assistant_with_tool_calls(
            "let me look that up",
            vec![ChatBlock::ToolCall {
                id: "c".into(),
                name: "read".into(),
                args: "{}".into(),
            }],
        ));
        let wire = to_wire(&r);
        let msg = wire
            .messages
            .iter()
            .find(|m| m.role == "assistant")
            .expect("should have an assistant message");
        assert_eq!(text_of(&msg.content), Some("let me look that up"));
    }

    #[test]
    fn tool_results_expand_into_separate_messages() {
        // Anthropic folds several results into one user message; OpenAI wants
        // each independent
        let mut r = sample();
        r.push(ChatTurn::tool_results(vec![
            ChatBlock::ToolResult {
                call_id: "c1".into(),
                content: "a".into(),
                is_error: false,
            },
            ChatBlock::ToolResult {
                call_id: "c2".into(),
                content: "b".into(),
                is_error: false,
            },
        ]));
        let wire = to_wire(&r);
        let tools: Vec<&WireMessage> = wire.messages.iter().filter(|m| m.role == "tool").collect();
        assert_eq!(tools.len(), 2, "each result should occupy its own message");
        assert_eq!(tools[0].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(tools[1].tool_call_id.as_deref(), Some("c2"));
    }

    #[test]
    fn an_image_from_a_tool_result_reaches_the_model() {
        // `Read` on a screenshot returns a tool result **plus** an image.
        // A `tool` message can only hold text, so the image follows as a
        // user message; dropping it would leave the model reading a caption
        // for a picture it never got (this used to be exactly what happened).
        let mut r = sample();
        r.push(ChatTurn::tool_results(vec![
            ChatBlock::ToolResult {
                call_id: "c1".into(),
                content: "read shot.png (12 KB, image/png)".into(),
                is_error: false,
            },
            ChatBlock::image("image/png", &[1, 2, 3]),
        ]));
        let wire = to_wire(&r);

        let tool = wire
            .messages
            .iter()
            .find(|m| m.role == "tool")
            .expect("the text result still gets its own message");
        assert_eq!(tool.tool_call_id.as_deref(), Some("c1"));

        let carrier = wire
            .messages
            .iter()
            .rev()
            .find(|m| m.tool_call_id.is_none() && m.role == "user")
            .expect("the image needs a user message to travel in");
        let Some(WireContent::Parts(parts)) = &carrier.content else {
            panic!("images require the parts array, got {:?}", carrier.content);
        };
        assert_eq!(parts.len(), 2, "a note plus the image: {parts:?}");
        assert!(matches!(&parts[0], WirePart::Text { .. }));
        match &parts[1] {
            WirePart::ImageUrl { image_url } => assert!(
                image_url.url.starts_with("data:image/png;base64,"),
                "must be a data URI: {}",
                image_url.url
            ),
            other => panic!("expected an image part, got {other:?}"),
        }
    }

    #[test]
    fn a_tool_turn_without_images_adds_nothing_extra() {
        // Negative control for the test above: text-only tool results must
        // stay one message each, with no trailing carrier message.
        let mut r = sample();
        r.push(ChatTurn::tool_results(vec![ChatBlock::ToolResult {
            call_id: "c1".into(),
            content: "plain text".into(),
            is_error: false,
        }]));
        let wire = to_wire(&r);
        let after_tools = wire.messages.iter().filter(|m| m.role == "user").count();
        assert_eq!(
            after_tools, 1,
            "only the original user turn: {:?}",
            wire.messages
        );
    }

    #[test]
    fn tools_are_wrapped_in_the_function_envelope() {
        let mut r = sample();
        r.tools = vec![ToolSpec::new(
            "read",
            "read a file",
            r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
        )];
        let wire = to_wire(&r);
        assert_eq!(wire.tools[0].kind, "function");
        assert_eq!(wire.tools[0].function.name, "read");
        assert_eq!(
            wire.tools[0].function.parameters["properties"]["path"]["type"],
            "string"
        );
    }

    #[test]
    fn invalid_tool_schema_degrades_instead_of_failing() {
        let mut r = sample();
        r.tools = vec![ToolSpec::new("broken", "bad schema", "{ this is not JSON")];
        let wire = to_wire(&r);
        assert_eq!(wire.tools[0].function.parameters["type"], "object");
    }

    // ── stream parsing ──

    #[test]
    fn parses_a_text_delta() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[{"delta":{"content":"你好"}}]}"#)
            .unwrap();
        assert_eq!(ev, vec![StreamEvent::TextDelta("你好".into())]);
    }

    #[test]
    fn ignores_empty_content_deltas() {
        // On a tool-call round content is often null or empty; must not emit
        // an empty text event
        let mut p = StreamParser::new();
        assert!(
            p.parse(r#"{"choices":[{"delta":{"content":""}}]}"#)
                .unwrap()
                .is_empty()
        );
        assert!(p.parse(r#"{"choices":[{"delta":{}}]}"#).unwrap().is_empty());
    }

    #[test]
    fn emits_tool_use_start_once_per_index() {
        // id and name appear only on the first fragment; later ones must not
        // re-emit Start
        let mut p = StreamParser::new();
        let first = p
            .parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":""}}]}}]}"#)
            .unwrap();
        assert_eq!(
            first,
            vec![StreamEvent::ToolUseStart {
                id: "call_1".into(),
                name: "read".into()
            }]
        );

        let second = p
            .parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"pa"}}]}}]}"#)
            .unwrap();
        assert_eq!(second, vec![StreamEvent::ToolInputDelta("{\"pa".into())]);
    }

    #[test]
    fn reassembled_arguments_are_valid_json() {
        let mut p = StreamParser::new();
        p.parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"read","arguments":""}}]}}]}"#).unwrap();
        let mut args = String::new();
        for frag in [r#"{"path":"#, r#""src/main.rs""#, "}"] {
            let data = format!(
                r#"{{"choices":[{{"delta":{{"tool_calls":[{{"index":0,"function":{{"arguments":{}}}}}]}}}}]}}"#,
                serde_json::to_string(frag).unwrap()
            );
            for ev in p.parse(&data).unwrap() {
                if let StreamEvent::ToolInputDelta(f) = ev {
                    args.push_str(&f);
                }
            }
        }
        let v: serde_json::Value = serde_json::from_str(&args).unwrap();
        assert_eq!(v["path"], "src/main.rs");
    }

    #[test]
    fn interleaved_arguments_reconstruct_independent_calls() {
        let mut parser = StreamParser::new();
        let mut events = parser.parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"Read","arguments":""}},{"index":1,"id":"b","function":{"name":"Read","arguments":""}}]}}]}"#).unwrap();
        for (index, fragment) in [
            (0, r#"{"path":"#),
            (1, r#"{"path":"#),
            (0, r#""one"}"#),
            (1, r#""two"}"#),
        ] {
            events.extend(parser.parse(&serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":index,"function":{"arguments":fragment}}]}}]}).to_string()).unwrap());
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
    }

    #[test]
    fn tracks_multiple_parallel_tool_calls() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(
                r#"{"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"c0","function":{"name":"read","arguments":""}},
                {"index":1,"id":"c1","function":{"name":"write","arguments":""}}
            ]}}]}"#,
            )
            .unwrap();
        assert_eq!(
            ev,
            vec![
                StreamEvent::ToolUseStart {
                    id: "c0".into(),
                    name: "read".into()
                },
                StreamEvent::ToolUseStart {
                    id: "c1".into(),
                    name: "write".into()
                },
            ]
        );
    }

    #[test]
    fn missing_tool_id_gets_a_synthetic_one() {
        // A few gateways omit id; a placeholder is better than failing the round
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[{"delta":{"tool_calls":[{"index":3,"function":{"name":"read"}}]}}]}"#)
            .unwrap();
        assert_eq!(
            ev,
            vec![StreamEvent::ToolUseStart {
                id: "call_3".into(),
                name: "read".into()
            }]
        );
    }

    #[test]
    fn parses_finish_reason() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#)
            .unwrap();
        assert_eq!(
            ev,
            vec![StreamEvent::Done {
                stop_reason: Some("tool_calls".into())
            }]
        );
    }

    #[test]
    fn recognizes_the_done_sentinel() {
        let mut p = StreamParser::new();
        let ev = p.parse("[DONE]").unwrap();
        assert_eq!(ev, vec![StreamEvent::Done { stop_reason: None }]);
        assert!(p.saw_done());
    }

    #[test]
    fn parses_usage_with_deepseek_cache_fields() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":20,"prompt_cache_hit_tokens":800,"prompt_cache_miss_tokens":200}}"#)
            .unwrap();
        match &ev[0] {
            StreamEvent::Usage(u) => {
                assert_eq!(u.cache_read_input_tokens, 800);
                // Key: prompt_tokens includes the cached part; input must subtract it
                assert_eq!(u.input_tokens, 200);
                assert_eq!(u.output_tokens, 20);
                // The three fields are mutually exclusive; they add back to
                // the real 1000. Recording miss(200) into cache_creation as
                // well would make this 1200.
                assert_eq!(
                    u.prompt_tokens(),
                    1000,
                    "the uncached part was counted a second time"
                );
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn parses_usage_with_openai_official_cache_fields() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[],"usage":{"prompt_tokens":500,"completion_tokens":10,"prompt_tokens_details":{"cached_tokens":400}}}"#)
            .unwrap();
        match &ev[0] {
            StreamEvent::Usage(u) => {
                assert_eq!(u.cache_read_input_tokens, 400);
                assert_eq!(u.input_tokens, 100);
                assert_eq!(u.prompt_tokens(), 500);
                assert_eq!(
                    u.cache_creation_input_tokens, 0,
                    "OpenAI-compatible endpoints have no 'write to cache' billing line"
                );
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn the_uncached_part_of_the_prompt_is_counted_exactly_once() {
        // DeepSeek hit and miss are complementary (measured hit + miss ==
        // prompt_tokens), so miss is not an independent third quantity — it
        // is the part input_tokens already recorded. Mapping miss onto
        // cache_creation as well inflated prompt_tokens() by one "miss
        // amount": at a 61% hit rate input was inflated 39% and the hit rate
        // displayed as 44%.
        let u = WireUsage {
            prompt_tokens: 626,
            completion_tokens: 12,
            prompt_cache_hit_tokens: Some(384),
            prompt_cache_miss_tokens: Some(242),
            prompt_tokens_details: None,
        }
        .normalize();

        assert_eq!(u.input_tokens, 242);
        assert_eq!(u.cache_read_input_tokens, 384);
        assert_eq!(u.cache_creation_input_tokens, 0);
        assert_eq!(u.prompt_tokens(), 626, "the inflated 242 is exactly miss");
    }

    #[test]
    fn usage_without_cache_info_is_fully_uncached() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[],"usage":{"prompt_tokens":300,"completion_tokens":5}}"#)
            .unwrap();
        match &ev[0] {
            StreamEvent::Usage(u) => {
                assert_eq!(u.cache_read_input_tokens, 0);
                assert_eq!(
                    u.input_tokens, 300,
                    "without cache info, input is prompt_tokens"
                );
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        let mut p = StreamParser::new();
        assert!(p.parse("{ not json").is_err());
        assert!(p.parse("").is_err());
    }

    #[test]
    fn handles_a_chunk_with_both_text_and_tool_call() {
        let mut p = StreamParser::new();
        let ev = p
            .parse(r#"{"choices":[{"delta":{"content":"我来查","tool_calls":[{"index":0,"id":"c","function":{"name":"read","arguments":""}}]}}]}"#)
            .unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0], StreamEvent::TextDelta("我来查".into()));
        assert!(matches!(ev[1], StreamEvent::ToolUseStart { .. }));
    }
}

#[cfg(test)]
#[path = "openai_history_tests.rs"]
mod openai_history_tests;
