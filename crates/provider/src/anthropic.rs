//! Anthropic Messages protocol: request assembly and stream event parsing.
//!
//! Providers such as DeepSeek and Moonshot expose Anthropic-compatible
//! endpoints, so this one implementation covers most of those cases.

use serde::ser::{SerializeSeq, SerializeStruct};
use serde::{Deserialize, Serialize};

use std::sync::Arc;

use modu_core::prompt::ToolSpec;

use crate::chat::{ChatBlock, ChatRequest, ChatRole, ChatTurn};

/// Beta header required by the 1-hour cache tier.
///
/// **Omitting it does not error; it silently degrades to 5 minutes** — the
/// symptom is "config clearly says 1h, yet on long tasks the cache still
/// dies every 5 minutes".
pub const CACHE_TTL_BETA: &str = "extended-cache-ttl-2025-04-11";

/// One cache breakpoint.
///
/// Anthropic prefix cache is **cumulative**: a breakpoint caches everything
/// up to the block it sits on. So the breakpoint must land on the **last**
/// block of its kind; putting it in the middle excludes what follows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: String,
    /// Omitting this field means the 5-minute default tier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

impl CacheControl {
    pub fn for_ttl(ttl: crate::chat::CacheTtl) -> Self {
        Self {
            kind: "ephemeral".into(),
            ttl: ttl.as_wire().map(str::to_string),
        }
    }
}

/// Two shapes of the top-level `system` field.
///
/// With no breakpoint, keep a string — the wire format is **byte-identical**
/// to pre-cache days, so we do not stuff `cache_control` at a compatible
/// gateway that does not support it. With a breakpoint it must be a block
/// array: breakpoints can only hang on blocks.
// Likewise no `PartialEq` derive — it contains `WireBlock`; see the note there.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WireSystem {
    Text(Arc<str>),
    Blocks(Vec<WireBlock>),
}

/// Request body.
#[derive(Debug, Clone, Serialize)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u32,
    /// Anthropic puts system at the top level, not as a message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<WireSystem>,
    pub messages: Vec<WireMessage>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<WireTool>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// The **off** spelling. Measured: `{type: "disabled"}` returns no thinking
    /// block at all, while *omitting* the field leaves thinking on (this
    /// endpoint reasons by default). So "off" has to be said explicitly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<WireThinking>,
    /// The **everything-else** spelling: `{"effort": "low"|…|"max"}`.
    ///
    /// Chosen over the older `thinking.budget_tokens` because its value set is
    /// the effort ladder itself — no budget arithmetic, and nothing that
    /// depends on `max_tokens`. That matters here: `budget_tokens` must stay
    /// under `max_tokens`, and this repo issues real requests at `max_tokens`
    /// 16 and 64 (`acp.rs`, the server's test config), where every level would
    /// collapse onto a single budget. It also keeps the prewarm body — which
    /// rewrites `max_tokens` to 1 afterwards — identical to a real request,
    /// which the caching contract on `to_wire` requires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<WireOutputConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireThinking {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct WireOutputConfig {
    pub effort: &'static str,
}

/// The two request fields that carry [`modu_core::Effort`].
///
/// At most one is ever `Some`: "off" is a different request *shape*, not a low
/// effort value — the endpoint rejects `{"effort": "none"}` with 422, and
/// treats a missing field as "think anyway".
fn effort_wire(effort: modu_core::Effort) -> (Option<WireThinking>, Option<WireOutputConfig>) {
    match effort {
        modu_core::Effort::Off => (Some(WireThinking { kind: "disabled" }), None),
        other => (
            None,
            Some(WireOutputConfig {
                effort: other.as_str(),
            }),
        ),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireMessage {
    pub role: String,
    pub content: Vec<WireBlock>,
}

/// Anthropic image source. `type` is currently only `base64`.
///
/// `data` is `Arc<str>` rather than `String`: it is reassembled **every
/// round**, and one image can be tens of MB after base64 — copying instead
/// of sharing multiplies memory for a single image-bearing conversation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WireImageSource {
    #[serde(rename = "type")]
    pub kind: String,
    pub media_type: String,
    pub data: Arc<str>,
}

// Deliberately no `PartialEq` derive: `RawValue` does not implement it, and
// whether tool arguments are "equal" should not be answered by comparing
// wire-format bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireBlock {
    Text {
        text: Arc<str>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolUse {
        id: Arc<str>,
        name: Arc<str>,
        /// Tool arguments.
        ///
        /// [`serde_json::value::RawValue`] rather than `Value`: Anthropic
        /// wants a JSON **object**, and the model already gave us a JSON
        /// text. Parsing into `Value` and serialising the tree back inflates
        /// the content fivefold just to pass it through — every `Value` node
        /// has its own header, every string its own heap allocation. The
        /// measured wire-format addition was 120% of the body, almost all
        /// of it here.
        ///
        /// `RawValue` lets the text enter the output as-is, with one
        /// validity check.
        input: Box<serde_json::value::RawValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    ToolResult {
        tool_use_id: Arc<str>,
        content: Arc<str>,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: WireImageSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

impl WireBlock {
    /// Hang a breakpoint on this block. Other shapes are returned as-is.
    ///
    /// Covers all four block kinds — "wanted a breakpoint but the block
    /// does not support one" would quietly degrade to no cache, and that
    /// failure only shows up on the bill.
    fn with_cache_control(self, cc: CacheControl) -> Self {
        match self {
            WireBlock::Text { text, .. } => WireBlock::Text {
                text,
                cache_control: Some(cc),
            },
            WireBlock::ToolUse {
                id, name, input, ..
            } => WireBlock::ToolUse {
                id,
                name,
                input,
                cache_control: Some(cc),
            },
            WireBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => WireBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                cache_control: Some(cc),
            },
            WireBlock::Image { source, .. } => WireBlock::Image {
                source,
                cache_control: Some(cc),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct WireTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    /// The breakpoint hangs only on the **last** tool: prefix cache is
    /// cumulative, hanging it in the middle excludes later tool defs from
    /// the cache.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl From<ToolSpec> for WireTool {
    fn from(spec: ToolSpec) -> Self {
        WireTool::from(&spec)
    }
}

impl From<&ToolSpec> for WireTool {
    fn from(spec: &ToolSpec) -> Self {
        // schema stays a string at the core layer; on parse failure degrade
        // to an empty object schema so the request can still go out (the
        // tool fails on illegal arguments rather than the whole conversation)
        let input_schema = serde_json::from_str(&spec.schema)
            .unwrap_or_else(|_| serde_json::json!({"type": "object"}));
        Self {
            name: spec.name.to_string(),
            description: spec.description.to_string(),
            input_schema,
            // Breakpoints are hung uniformly by to_wire from the policy;
            // construction always leaves this empty
            cache_control: None,
        }
    }
}

/// Wrap tool-argument text as a JSON object value that can be passed through as-is.
///
/// Arguments are model-generated and **may be malformed or non-object JSON**
/// (e.g. `[]`, `"x"`, `123`, `null`). Anthropic `/v1/messages` strictly
/// requires `tool_use.input` to be a JSON object; attempt deterministic JSON
/// repair before degrading any unrecoverable payload to `{}`.
fn raw_args(args: &str) -> Box<serde_json::value::RawValue> {
    let trimmed = args.trim();
    if trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && let Ok(raw) = serde_json::value::RawValue::from_string(trimmed.to_string())
    {
        return raw;
    }
    if let Some(repaired) = modu_core::json_repair::repair_json_object(trimmed)
        && let Ok(raw) = serde_json::value::RawValue::from_string(repaired)
    {
        return raw;
    }
    serde_json::value::RawValue::from_string("{}".into()).expect("{} is valid JSON")
}

/// Which messages ladder breakpoints land on (0-based indexes).
///
/// # Why the spacing is 6 messages
///
/// Anthropic breakpoints only **look back 20 positions** for an existing
/// cache entry; beyond that is a miss — and a miss **silently rewrites the
/// whole prefix**: not a byte has changed, `cache_creation_input_tokens`
/// spikes.
///
/// A "position" is counted per content block, and **a contiguous run of
/// `tool_use` counts as one position**. One Modu round (question + tool-call
/// answer + tool results) is about 4 positions, so 6 messages is about 8
/// positions — more than a 2× margin under the 20 cap, so a long tool round
/// still does not break the chain.
const ANCHOR_STRIDE: usize = 6;

/// Cap on the number of ladder breakpoints.
///
/// Of 4 breakpoint slots, stable prefix and tail take one each; two remain
/// for the ladder.
const MAX_ANCHORS: usize = 2;

/// The property "an anchor never lands on the last message" is **guaranteed
/// by the stride alone**.
///
/// Anchor indexes are `total - back`; the first round's `back` is
/// [`ANCHOR_STRIDE`], so `idx + 1 <= total - 5 < total` — the last message
/// is always the tail breakpoint's. There used to be an `idx + 1 >= total`
/// check that **could never fire** (it would need `back <= 1`); dead code:
/// mutation testing deleted it and every test still passed.
///
/// Replaced with an assertion that can actually be violated. If the stride
/// is ever changed to 1, an anchor would land on the tail, and **compile**
/// would stop here, forcing a revisit of the sentence above.
const _: () = assert!(
    ANCHOR_STRIDE >= 2,
    "stride < 2 would land an anchor on the last message, colliding with the tail breakpoint"
);

fn anchor_indices(total: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut back = ANCHOR_STRIDE;
    while out.len() < MAX_ANCHORS {
        let Some(idx) = total.checked_sub(back) else {
            break;
        };
        // Index 0 sits next to the stable-prefix breakpoint; another one
        // there wastes a slot
        if idx == 0 {
            break;
        }
        out.push(idx);
        back += ANCHOR_STRIDE;
    }
    out
}

/// Translate a protocol-agnostic request into Anthropic wire format.
///
/// The two main differences from OpenAI show up here: system is lifted to
/// the top level; tool results are folded into a `user` message rather than
/// a standalone role.
/// 一条 `ChatTurn` → 一条 wire 消息。
///
/// **两条路共用这一个转换**：一次性 `to_wire`（基准实现，测试拿它当基准）和
/// 流式视图（生产路径，见 [`MessagesView`]）。共用是刻意的——前缀缓存对字节敏感，
/// 两条路一旦漂开不会报错，只会让命中率悄悄归零，而那种症状要查很久。
pub fn wire_message(turn: &ChatTurn) -> WireMessage {
    let role = match turn.role {
        ChatRole::Assistant => "assistant",
        // Tool results belong to the user role in Anthropic
        ChatRole::User | ChatRole::Tool => "user",
    };
    let content = turn
        .blocks
        .iter()
        .filter(|b| !matches!(b, ChatBlock::Reasoning(_) | ChatBlock::NativeResponse(_)))
        .map(|b| match b {
            ChatBlock::Reasoning(_) | ChatBlock::NativeResponse(_) => {
                unreachable!("filtered opaque reasoning")
            }
            // Always `Arc::clone`: assembly **must not** copy any
            // body text. Session text is already `Arc<str>`, shared
            // all the way to serialisation.
            ChatBlock::Text(text) => WireBlock::Text {
                text: Arc::clone(text),
                cache_control: None,
            },
            ChatBlock::Image { media_type, data } => WireBlock::Image {
                source: WireImageSource {
                    kind: "base64".into(),
                    media_type: media_type.clone(),
                    data: Arc::clone(data),
                },
                cache_control: None,
            },
            ChatBlock::ToolCall { id, name, args } => WireBlock::ToolUse {
                id: Arc::clone(id),
                name: Arc::clone(name),
                input: raw_args(args),
                cache_control: None,
            },
            ChatBlock::ToolResult {
                call_id,
                content,
                is_error,
            } => WireBlock::ToolResult {
                tool_use_id: Arc::clone(call_id),
                content: Arc::clone(content),
                is_error: *is_error,
                cache_control: None,
            },
        })
        .collect();
    WireMessage {
        role: role.to_string(),
        content,
    }
}

/// 给一条消息的**最后一个块**挂上缓存断点（`to_wire` 里的锚点与尾巴都这么做：
/// 先 pop 再 push 带 cc 的那份）。消息没有块时什么也不做。
fn apply_cache_control(message: &mut WireMessage, cc: Option<CacheControl>) {
    if let Some(cc) = cc
        && let Some(block) = message.content.pop()
    {
        message.content.push(block.with_cache_control(cc));
    }
}

pub fn to_wire(req: &ChatRequest) -> MessagesRequest {
    let (thinking, output_config) = effort_wire(req.effort);
    let stable_cc = req.cache.stable_ttl().map(CacheControl::for_ttl);
    let anchor_cc = req.cache.anchor_ttl().map(CacheControl::for_ttl);
    let tail_cc = req.cache.tail_ttl().map(CacheControl::for_ttl);

    // Breakpoints land only on the **system prompt**, not a separate one on
    // the tool table.
    //
    // This is not laziness; it fixes a wasted slot: cache reads the
    // **longest matching prefix**, and what a tool-table breakpoint writes
    // (tool defs only) is a **strict prefix** of what a system-prompt
    // breakpoint writes (tool table + system prompt). Same TTL, written
    // together, expire together — so the tool-table entry **is never hit
    // on its own**, yet occupies 1 of 4 slots.
    //
    // Wire order is tools → system → messages, so a breakpoint on system
    // naturally covers the tool table.
    let tools: Vec<WireTool> = req.tools.iter().map(WireTool::from).collect();

    let system = if req.system.is_empty() {
        None
    } else {
        Some(match stable_cc {
            // Breakpoints can only hang on blocks, so system must become an
            // array when we want a breakpoint
            Some(cc) => WireSystem::Blocks(vec![WireBlock::Text {
                text: Arc::clone(&req.system),
                cache_control: Some(cc),
            }]),
            None => WireSystem::Text(Arc::clone(&req.system)),
        })
    };

    let mut messages: Vec<WireMessage> = req.messages.iter().map(wire_message).collect();

    // Ladder breakpoints: place a few 1-hour anchors at a fixed stride
    // through history.
    //
    // They are **not read in the common case** — the tail's 5-minute
    // breakpoint is the per-round read point. Their value is cashed in when
    // the tail expires: the fallback then becomes "a few messages ago"
    // instead of "the stable prefix", so the middle of the conversation need
    // not be rewritten at write price.
    if let Some(cc) = anchor_cc.clone() {
        for idx in anchor_indices(messages.len()) {
            apply_cache_control(&mut messages[idx], Some(cc.clone()));
        }
    }

    // The tail breakpoint hangs on the **last block of the last message**.
    //
    // A different trade-off, worth recording: it anchors on the
    // most recent assistant message because a prompt that rewrites the user
    // turn in place would knock the tail breakpoint off.
    // Modu history is append-only — tool results and review instructions are
    // pushed; already-sent turns do not change — so a breakpoint on the last
    // message is necessarily read on the next round, and it covers the bulky
    // tool-result stretch. That premise is pinned by
    // `the_tail_breakpoint_lands_where_an_appended_turn_will_reuse_it`.
    if let (Some(cc), Some(last_msg)) = (tail_cc, messages.last_mut()) {
        apply_cache_control(last_msg, Some(cc));
    }

    MessagesRequest {
        model: req.model.clone(),
        max_tokens: req.max_tokens,
        system,
        messages,
        tools,
        stream: true,
        temperature: None,
        thinking,
        output_config,
    }
}

/// 流式序列化视图：**不建整棵请求的树**，一条消息一棵小树、写完就丢。
///
/// # 为什么不是直接用 `to_wire`
///
/// 那棵树在一个 670k token 的会话上是 **8.75 MB**（实测：7,882 条消息 / 10,509 个块
/// / 2,627 个工具调用），比请求体本身（3.6 MB）还大。一次性编码时它是瞬时的、
/// 只活一次序列化；而**流式发送时它得活满整个上传窗口**——100 个回合并发就是
/// 875 MB，比"先编码成字节体再发"（367 MB）更差。这是 `xtask mem-probe` 抓到的
/// （第一版流式改造就栽在这儿，数字见 `docs/qa/`）。
///
/// 所以这里按消息流式：序列化到第 i 条时，堆上只有第 i 条那棵树。
///
/// # 字节必须与 `to_wire` 完全一致
///
/// 字段顺序、`skip_serializing_if`、每个值的写法都要和 [`MessagesRequest`] 逐条对齐
/// ——前缀缓存靠"上一回合发过什么字节、这一回合还发什么"，漂开不会报错，只会让
/// 命中率悄悄归零。分隔符交给 serde_json 自己发（`serialize_struct` 管逗号），
/// 手写 JSON 骨架正是最容易漂的地方。
pub struct AnthropicView<'a> {
    req: &'a ChatRequest,
    thinking: Option<WireThinking>,
    output_config: Option<WireOutputConfig>,
    system: Option<WireSystem>,
    tools: Vec<WireTool>,
    anchor_cc: Option<CacheControl>,
    tail_cc: Option<CacheControl>,
}

impl<'a> AnthropicView<'a> {
    pub fn new(req: &'a ChatRequest) -> Self {
        let (thinking, output_config) = effort_wire(req.effort);
        let stable_cc = req.cache.stable_ttl().map(CacheControl::for_ttl);
        let anchor_cc = req.cache.anchor_ttl().map(CacheControl::for_ttl);
        let tail_cc = req.cache.tail_ttl().map(CacheControl::for_ttl);
        let tools: Vec<WireTool> = req.tools.iter().map(WireTool::from).collect();
        // 与 `to_wire` 同一套规则：system 只在非空时出现；要挂稳定前缀断点时
        // 必须变成数组（断点只能挂在块上）。
        let system = if req.system.is_empty() {
            None
        } else {
            Some(match stable_cc {
                Some(cc) => WireSystem::Blocks(vec![WireBlock::Text {
                    text: Arc::clone(&req.system),
                    cache_control: Some(cc),
                }]),
                None => WireSystem::Text(Arc::clone(&req.system)),
            })
        };
        Self {
            req,
            thinking,
            output_config,
            system,
            tools,
            anchor_cc,
            tail_cc,
        }
    }

    /// 序列化整份请求（生产路径：计数与流式发送都走它）。
    pub fn write_to(&self, w: &mut dyn std::io::Write) -> serde_json::Result<()> {
        serde_json::to_writer(w, self)
    }
}

impl Serialize for AnthropicView<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // 字段顺序照抄 `MessagesRequest` 的声明顺序（model, max_tokens, system,
        // messages, tools, stream, temperature, thinking, output_config）。
        // `temperature` 恒为 None —— 它永远被跳过，所以这里根本不发。
        let mut map = s.serialize_struct("MessagesRequest", 9)?;
        map.serialize_field("model", self.req.model.as_str())?;
        map.serialize_field("max_tokens", &self.req.max_tokens)?;
        if let Some(system) = &self.system {
            map.serialize_field("system", system)?;
        }
        map.serialize_field(
            "messages",
            &MessagesView {
                messages: &self.req.messages,
                anchor_cc: self.anchor_cc.clone(),
                tail_cc: self.tail_cc.clone(),
            },
        )?;
        if !self.tools.is_empty() {
            map.serialize_field("tools", &self.tools)?;
        }
        map.serialize_field("stream", &true)?;
        if let Some(thinking) = &self.thinking {
            map.serialize_field("thinking", thinking)?;
        }
        if let Some(config) = &self.output_config {
            map.serialize_field("output_config", config)?;
        }
        map.end()
    }
}

/// `messages` 数组：逐条转换、逐条序列化，**同一时刻只有一条消息的树**。
struct MessagesView<'a> {
    messages: &'a [ChatTurn],
    anchor_cc: Option<CacheControl>,
    tail_cc: Option<CacheControl>,
}

impl Serialize for MessagesView<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let anchors = anchor_indices(self.messages.len());
        let last = self.messages.len().saturating_sub(1);
        let mut seq = s.serialize_seq(Some(self.messages.len()))?;
        for (index, turn) in self.messages.iter().enumerate() {
            let mut message = wire_message(turn);
            // 与 `to_wire` 同序：先铺锚点，尾巴**最后**盖在最后一条上——但它只在
            // 真的存在时才盖（`StableOnly` 没有尾巴，那一条上的锚点要留着）。
            let cc = if index == last && self.tail_cc.is_some() {
                self.tail_cc.clone()
            } else if anchors.contains(&index) {
                self.anchor_cc.clone()
            } else {
                None
            };
            apply_cache_control(&mut message, cc);
            seq.serialize_element(&message)?;
            // message 到这里就 drop：下一轮循环里它已经不存在了
        }
        seq.end()
    }
}

/// Usage. Field names align with Anthropic's `usage` object.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    /// Input tokens that hit the prefix cache. **The only authoritative
    /// source for cache-optimisation effect.**
    ///
    /// Some providers expose the same thing under another name, so we accept
    /// those too.
    #[serde(default, alias = "prompt_cache_hit_tokens")]
    pub cache_read_input_tokens: u64,
    /// Input tokens written into the cache.
    #[serde(default, alias = "prompt_cache_miss_tokens")]
    pub cache_creation_input_tokens: u64,
    /// 本次模型请求的实际耗时（毫秒），由 agent 层测量，不来自 provider 报文。
    /// 只覆盖模型请求本身（扣除排队 / 限流等待），不包含本地工具执行。
    #[serde(skip)]
    pub model_ms: u64,
}

impl Usage {
    /// Merge one report.
    ///
    /// Protocol usage is split across two events: `message_start` carries the
    /// input side (including cache hits), `message_delta` the output side.
    /// The fields complement rather than add, so this overwrites per field
    /// rather than summing — summing would double `output_tokens`.
    ///
    /// Zeros do not overwrite: some providers omit input-side fields on later
    /// events; overwriting with zero would wipe a cache-hit count already
    /// obtained.
    pub fn merge(&mut self, other: Self) {
        if other.input_tokens > 0 {
            self.input_tokens = other.input_tokens;
        }
        if other.output_tokens > 0 {
            self.output_tokens = other.output_tokens;
        }
        if other.cache_read_input_tokens > 0 {
            self.cache_read_input_tokens = other.cache_read_input_tokens;
        }
        if other.cache_creation_input_tokens > 0 {
            self.cache_creation_input_tokens = other.cache_creation_input_tokens;
        }
    }

    /// Accumulate across rounds.
    ///
    /// The difference from [`merge`](Self::merge) is essential; they must
    /// not be mixed:
    ///
    /// - `merge` combines **two halves of the same report** — Anthropic puts
    ///   the input side on `message_start` and the output side on
    ///   `message_delta`; the fields complement, and summing would double
    ///   `output_tokens`;
    /// - `accumulate` adds **each request's report inside the tool loop**.
    ///   Every round is real spend; overwriting would leave only the last
    ///   round and badly under-count the goal budget.
    pub fn accumulate(&mut self, other: Self) {
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_input_tokens += other.cache_read_input_tokens;
        self.cache_creation_input_tokens += other.cache_creation_input_tokens;
        self.model_ms = self.model_ms.saturating_add(other.model_ms);
    }

    /// Total prompt-side input tokens (including the cached portion).
    ///
    /// The three fields are **mutually exclusive**: `input_tokens` is the
    /// part not covered by cache, `cache_read` the prefix-cache hit, and
    /// `cache_creation` what this request wrote into the cache. So they add
    /// to the total — provided they really are exclusive; each provider's
    /// normalisation must hold that (see `normalize` in `openai.rs`).
    pub fn prompt_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_input_tokens + self.cache_creation_input_tokens
    }
}

use crate::StreamEvent;

/// Deserialisation target for a raw event.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawEvent {
    MessageStart {
        message: RawMessageStart,
    },
    ContentBlockStart {
        content_block: RawContentBlock,
    },
    ContentBlockDelta {
        delta: RawDelta,
    },
    ContentBlockStop {},
    MessageDelta {
        #[serde(default)]
        delta: RawMessageDelta,
        #[serde(default)]
        usage: Option<Usage>,
    },
    MessageStop {},
    Ping {},
    Error {
        error: RawError,
    },
    /// Unknown types are swallowed, for forward compatibility: a new event
    /// type from the provider must not crash us, only be ignored.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
struct RawMessageStart {
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawContentBlock {
    Text {},
    ToolUse {
        id: String,
        name: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum RawDelta {
    TextDelta {
        text: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Default, Deserialize)]
struct RawMessageDelta {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawError {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    message: String,
}

/// Parse one SSE data line.
///
/// `Ok(None)` means the event need not be exposed to the caller (heartbeat,
/// unknown type, etc.).
pub fn parse_event(data: &str) -> Result<Option<StreamEvent>, serde_json::Error> {
    let raw: RawEvent = serde_json::from_str(data)?;
    let ev = match raw {
        RawEvent::MessageStart { message } => message.usage.map(StreamEvent::Usage),
        RawEvent::ContentBlockStart { content_block } => match content_block {
            RawContentBlock::ToolUse { id, name } => Some(StreamEvent::ToolUseStart { id, name }),
            _ => None,
        },
        RawEvent::ContentBlockDelta { delta } => match delta {
            RawDelta::TextDelta { text } => Some(StreamEvent::TextDelta(text)),
            RawDelta::InputJsonDelta { partial_json } => {
                Some(StreamEvent::ToolInputDelta(partial_json))
            }
            RawDelta::Other => None,
        },
        RawEvent::ContentBlockStop {} => Some(StreamEvent::BlockStop),
        RawEvent::MessageDelta { delta, usage } => {
            // message_delta carries both stop_reason and output_tokens;
            // both must be kept, so emit Usage first and let the caller
            // finish on Done.
            usage.map(StreamEvent::Usage).or_else(|| {
                delta.stop_reason.map(|r| StreamEvent::Done {
                    stop_reason: Some(r),
                })
            })
        }
        RawEvent::MessageStop {} => Some(StreamEvent::Done { stop_reason: None }),
        RawEvent::Ping {} | RawEvent::Unknown => None,
        RawEvent::Error { error } => Some(StreamEvent::ProviderError {
            kind: error.kind,
            message: error.message,
        }),
    };
    Ok(ev)
}

/// Extract `message_delta`'s stop_reason from a raw data line.
///
/// [`parse_event`] prefers usage when both usage and stop_reason are present;
/// the caller uses this to recover the stop reason.
pub fn parse_stop_reason(data: &str) -> Option<String> {
    let raw: RawEvent = serde_json::from_str(data).ok()?;
    match raw {
        RawEvent::MessageDelta { delta, .. } => delta.stop_reason,
        _ => None,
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
        assert_eq!(body["output_config"]["effort"], "medium");
        let mut encoded = Vec::new();
        AnthropicView::new(&req).write_to(&mut encoded).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&encoded).unwrap(),
            body
        );
    }

    use super::*;
    use crate::chat::CachePolicy;

    #[test]
    fn parses_message_start_usage_including_cache_hit() {
        // cache_read_input_tokens is the only authoritative source for cache
        // optimisation effect; it must be parsed out
        let data = r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":1000,"output_tokens":1,"cache_read_input_tokens":800,"cache_creation_input_tokens":50}}}"#;
        let ev = parse_event(data).unwrap().unwrap();
        assert_eq!(
            ev,
            StreamEvent::Usage(Usage {
                input_tokens: 1000,
                output_tokens: 1,
                cache_read_input_tokens: 800,
                cache_creation_input_tokens: 50,
                model_ms: 0,
            })
        );
    }

    #[test]
    fn accumulate_sums_across_tool_rounds() {
        // Every round in the tool loop is real spend. Overwrite semantics
        // would leave only the last round and under-count the goal budget —
        // the pit agent.rs previously hit.
        let mut total = Usage {
            input_tokens: 100,
            output_tokens: 10,
            cache_read_input_tokens: 900,
            cache_creation_input_tokens: 50,
            model_ms: 120,
        };
        total.accumulate(Usage {
            input_tokens: 30,
            output_tokens: 5,
            cache_read_input_tokens: 950,
            cache_creation_input_tokens: 20,
            model_ms: 80,
        });

        assert_eq!(total.input_tokens, 130);
        assert_eq!(total.output_tokens, 15);
        assert_eq!(total.cache_read_input_tokens, 1850);
        assert_eq!(total.cache_creation_input_tokens, 70);
        assert_eq!(
            total.model_ms, 200,
            "model time accumulates with token usage"
        );
        assert_eq!(total.prompt_tokens(), 2050);
    }

    #[test]
    fn merge_overwrites_instead_of_summing() {
        // merge is for something else: Anthropic puts the input side on
        // message_start and the output side on message_delta; the two halves
        // complement. Summing would double output.
        let mut u = Usage {
            input_tokens: 1000,
            output_tokens: 1,
            cache_read_input_tokens: 800,
            cache_creation_input_tokens: 50,
            model_ms: 0,
        };
        u.merge(Usage {
            input_tokens: 0,
            output_tokens: 37,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            model_ms: 0,
        });

        assert_eq!(
            u.output_tokens, 37,
            "output side is provided by message_delta"
        );
        assert_eq!(
            u.input_tokens, 1000,
            "zeros must not wipe message_start's input side"
        );
        assert_eq!(u.cache_read_input_tokens, 800);
        assert_eq!(
            u.prompt_tokens(),
            1850,
            "output is not counted on the prompt side"
        );
    }

    #[test]
    fn accepts_alternate_cache_field_names() {
        // Some providers keep OpenAI-style names
        let data = r#"{"type":"message_start","message":{"usage":{"input_tokens":10,"prompt_cache_hit_tokens":7,"prompt_cache_miss_tokens":3}}}"#;
        let ev = parse_event(data).unwrap().unwrap();
        match ev {
            StreamEvent::Usage(u) => {
                assert_eq!(u.cache_read_input_tokens, 7);
                assert_eq!(u.cache_creation_input_tokens, 3);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn missing_usage_fields_default_to_zero() {
        let data = r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#;
        match parse_event(data).unwrap().unwrap() {
            StreamEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 5);
                assert_eq!(u.cache_read_input_tokens, 0);
                assert_eq!(u.output_tokens, 0);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
    }

    #[test]
    fn parses_text_delta() {
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}"#;
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::TextDelta("你好".into())
        );
    }

    #[test]
    fn parses_tool_use_start() {
        let data = r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#;
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::ToolUseStart {
                id: "toolu_1".into(),
                name: "read".into()
            }
        );
    }

    #[test]
    fn parses_partial_json_for_tool_input() {
        // Tool arguments arrive as streamed fragments and must be passed through as-is
        let data = r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#;
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::ToolInputDelta("{\"path\":".into())
        );
    }

    #[test]
    fn reassembled_partial_json_is_valid() {
        // Joining the fragments must yield legal JSON
        let parts = [
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"src/main.rs\"}"}}"#,
        ];
        let mut joined = String::new();
        for p in parts {
            if let StreamEvent::ToolInputDelta(frag) = parse_event(p).unwrap().unwrap() {
                joined.push_str(&frag);
            }
        }
        let v: serde_json::Value = serde_json::from_str(&joined).unwrap();
        assert_eq!(v["path"], "src/main.rs");
    }

    #[test]
    fn parses_message_delta_with_usage_and_stop_reason() {
        let data = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}"#;
        // Prefer returning usage
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::Usage(Usage {
                input_tokens: 0,
                output_tokens: 42,
                ..Default::default()
            })
        );
        // Recover stop_reason
        assert_eq!(parse_stop_reason(data), Some("end_turn".into()));
    }

    #[test]
    fn parses_message_delta_with_only_stop_reason() {
        let data = r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#;
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::Done {
                stop_reason: Some("tool_use".into())
            }
        );
    }

    #[test]
    fn parses_message_stop() {
        let data = r#"{"type":"message_stop"}"#;
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::Done { stop_reason: None }
        );
    }

    #[test]
    fn swallows_ping_and_unknown_events() {
        // Forward compatible: a new event type from the provider must not crash
        assert_eq!(parse_event(r#"{"type":"ping"}"#).unwrap(), None);
        assert_eq!(
            parse_event(r#"{"type":"some_future_event","payload":123}"#).unwrap(),
            None
        );
    }

    #[test]
    fn swallows_unknown_content_block_and_delta_kinds() {
        // e.g. a future thinking block
        let data =
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking"}}"#;
        assert_eq!(parse_event(data).unwrap(), None);
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"..."}}"#;
        assert_eq!(parse_event(data).unwrap(), None);
    }

    #[test]
    fn parses_provider_error() {
        let data = r#"{"type":"error","error":{"type":"overloaded_error","message":"服务器繁忙"}}"#;
        assert_eq!(
            parse_event(data).unwrap().unwrap(),
            StreamEvent::ProviderError {
                kind: "overloaded_error".into(),
                message: "服务器繁忙".into()
            }
        );
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        assert!(parse_event("not json at all").is_err());
        assert!(parse_event(r#"{"type":"#).is_err());
    }

    #[test]
    fn empty_data_line_is_an_error() {
        assert!(parse_event("").is_err());
    }

    /// 一份"什么形状都有"的请求：系统提示、工具表、文本/reasoning/图片/工具调用/
    /// 工具结果、多轮、以及长历史（锚点断点要落在第 6 条之后才有意义）。
    fn rich_request(cache: CachePolicy) -> ChatRequest {
        let mut req = ChatRequest::new("deepseek-flash", "你是助手", cache);
        req.max_tokens = 8192;
        req.tools = vec![
            ToolSpec::new("read", "读取文件", r#"{"type":"object"}"#),
            ToolSpec::new("write", "写文件", r#"{"type":"object"}"#),
        ];
        for i in 0..9 {
            req.push(ChatTurn::user(
                format!("第 {i} 轮：看看 /tmp/中文 目录").as_str(),
            ));
            req.push(ChatTurn {
                role: ChatRole::Assistant,
                blocks: vec![
                    ChatBlock::Reasoning(Arc::from("先读文件\n再决定")),
                    ChatBlock::Text(Arc::from("我来读一下。")),
                    ChatBlock::ToolCall {
                        id: Arc::from(format!("call_{i}").as_str()),
                        name: Arc::from("read"),
                        args: Arc::from(r#"{"path":"/tmp/中文/a.rs"}"#),
                    },
                ],
            });
            req.push(ChatTurn {
                role: ChatRole::Tool,
                blocks: vec![ChatBlock::ToolResult {
                    call_id: Arc::from(format!("call_{i}").as_str()),
                    content: Arc::from("fn main() { println!(\"你好\"); }"),
                    is_error: i % 4 == 0,
                }],
            });
        }
        // 图片块（base64 形状）也要在两种编码下一致
        req.push(ChatTurn {
            role: ChatRole::User,
            blocks: vec![ChatBlock::Image {
                media_type: "image/png".into(),
                data: Arc::from("iVBORw0KGgoAAAANSUhEUg=="),
            }],
        });
        req
    }

    #[test]
    fn the_streaming_view_is_byte_identical_to_to_wire() {
        // 前缀缓存靠这条：流式（生产路径）发出去的字节必须和 `to_wire` + `to_vec`
        // 一字不差。四种缓存策略各验一遍——断点挂在哪一条上最容易漂。
        for cache in [
            CachePolicy::Off,
            CachePolicy::Short,
            CachePolicy::Long,
            CachePolicy::StableOnly,
        ] {
            for mut req in [
                rich_request(cache),
                {
                    let mut r = rich_request(cache);
                    r.system = Arc::from("");
                    r
                },
                {
                    let mut r = rich_request(cache);
                    r.tools.clear();
                    r
                },
            ] {
                req.cache = cache;
                let expected = serde_json::to_vec(&to_wire(&req)).unwrap();
                let mut got = Vec::new();
                AnthropicView::new(&req).write_to(&mut got).unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&got),
                    String::from_utf8_lossy(&expected),
                    "缓存策略 {cache:?} 下流式视图与 to_wire 漂了"
                );
            }
        }
    }

    #[test]
    fn request_serialises_with_anthropic_field_names() {
        let req = MessagesRequest {
            thinking: None,
            output_config: None,
            model: "deepseek-flash".into(),
            max_tokens: 8192,
            system: Some(WireSystem::Text("you are an assistant".into())),
            messages: vec![WireMessage {
                role: "user".into(),
                content: vec![WireBlock::Text {
                    text: "hello".into(),
                    cache_control: None,
                }],
            }],
            tools: vec![],
            stream: true,
            temperature: None,
        };
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["max_tokens"], 8192);
        assert_eq!(v["system"], "you are an assistant");
        assert_eq!(v["stream"], true);
        // Empty tools and None temperature must not appear on the wire
        assert!(v.get("tools").is_none());
        assert!(v.get("temperature").is_none());
        assert_eq!(v["messages"][0]["content"][0]["type"], "text");
    }

    #[test]
    fn tool_blocks_serialise_with_snake_case_tags() {
        let blocks = [
            WireBlock::ToolUse {
                id: "t1".into(),
                name: "read".into(),
                input: raw_args(r#"{"path":"a.rs"}"#),
                cache_control: None,
            },
            WireBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: "ok".into(),
                is_error: false,
                cache_control: None,
            },
        ];
        let v = serde_json::to_value(&blocks).unwrap();
        assert_eq!(v[0]["type"], "tool_use");
        assert_eq!(v[0]["input"]["path"], "a.rs");
        assert_eq!(v[1]["type"], "tool_result");
        assert_eq!(v[1]["tool_use_id"], "t1");
    }

    #[test]
    fn tool_spec_converts_to_wire_format() {
        let spec = ToolSpec::new(
            "read",
            "read a file",
            r#"{"type":"object","properties":{"path":{"type":"string"}}}"#,
        );
        let wire = WireTool::from(&spec);
        assert_eq!(wire.name, "read");
        assert_eq!(wire.input_schema["properties"]["path"]["type"], "string");
    }

    #[test]
    fn invalid_schema_degrades_instead_of_failing_the_request() {
        // schema is a string and may come from hand-writing or a third-party
        // MCP; parse failure must not fail the whole conversation
        let spec = ToolSpec::new("broken", "bad schema", "{ this is not JSON");
        let wire = WireTool::from(&spec);
        assert_eq!(wire.input_schema["type"], "object");
    }
}

#[cfg(test)]
mod wire_tests {
    use super::*;
    use crate::chat::{CachePolicy, CacheTtl, ChatTurn};

    /// A request with cache off — most wire tests only care about protocol shape.
    fn req(system: &str) -> ChatRequest {
        ChatRequest::new("m", system, CachePolicy::Off)
    }

    #[test]
    fn system_is_lifted_to_the_top_level() {
        let mut r = req("you are an assistant");
        r.push(ChatTurn::user("hello"));
        let wire = to_wire(&r);
        match wire.system {
            Some(WireSystem::Text(s)) => assert_eq!(s.as_ref(), "you are an assistant"),
            other => panic!("system should be a plain string with no blocks, got {other:?}"),
        }
        assert_eq!(wire.messages.len(), 1, "system must not occupy a message");
        assert_eq!(wire.messages[0].role, "user");
    }

    #[test]
    fn empty_system_is_omitted_entirely() {
        assert!(to_wire(&req("")).system.is_none());
    }

    // ── prompt-cache breakpoints ──

    /// A request with a tool table, system prompt, and three turns — all
    /// three breakpoint sites are present.
    fn cacheable_req(policy: CachePolicy) -> ChatRequest {
        let mut r = ChatRequest::new("m", "you are an assistant", policy);
        r.tools = vec![
            ToolSpec::new("read", "read", r#"{"type":"object"}"#),
            ToolSpec::new("write", "write", r#"{"type":"object"}"#),
        ];
        r.push(ChatTurn::user("hello"));
        r.push(ChatTurn::assistant("here"));
        r.push(ChatTurn::tool_results(vec![ChatBlock::ToolResult {
            call_id: "c1".into(),
            content: "file contents".into(),
            is_error: false,
        }]));
        r
    }

    /// Collect every breakpoint in **`tools` → `system` → `messages`** order.
    ///
    /// That order is not arbitrary — it is the order Anthropic walks when
    /// checking TTL order. `None` means the breakpoint omitted the `ttl`
    /// field, i.e. the 5-minute default.
    fn breakpoints(v: &serde_json::Value) -> Vec<Option<String>> {
        fn take(block: &serde_json::Value, out: &mut Vec<Option<String>>) {
            if let Some(cc) = block.get("cache_control") {
                out.push(cc.get("ttl").and_then(|t| t.as_str()).map(str::to_string));
            }
        }
        let mut out = Vec::new();
        for t in v
            .get("tools")
            .and_then(|t| t.as_array())
            .into_iter()
            .flatten()
        {
            take(t, &mut out);
        }
        if let Some(serde_json::Value::Array(blocks)) = v.get("system") {
            for b in blocks {
                take(b, &mut out);
            }
        }
        for m in v
            .get("messages")
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
        {
            for b in m
                .get("content")
                .and_then(|c| c.as_array())
                .into_iter()
                .flatten()
            {
                take(b, &mut out);
            }
        }
        out
    }

    fn wire_json(policy: CachePolicy) -> serde_json::Value {
        serde_json::to_value(to_wire(&cacheable_req(policy))).unwrap()
    }

    #[test]
    fn no_breakpoints_are_emitted_when_the_policy_is_off() {
        // When off, the wire format must be **byte-identical** to pre-cache
        // days: many Anthropic-compatible gateways have never seen
        // cache_control, and stuffing it in is gambling with a live request
        let v = wire_json(CachePolicy::Off);
        assert!(breakpoints(&v).is_empty());
        assert_eq!(
            v["system"], "you are an assistant",
            "with cache off, system stays a string"
        );
        assert!(!v.to_string().contains("cache_control"));
    }

    #[test]
    fn the_stable_prefix_gets_exactly_one_breakpoint() {
        // The stable prefix (tool table + system prompt) gets **exactly one**
        // breakpoint, on the system prompt.
        //
        // A second one on the tool table once looked more "complete", but it
        // wasted a slot: cache reads the **longest matching prefix**, and
        // what a tool-table breakpoint writes (tool defs only) is a strict
        // prefix of the system-prompt breakpoint (tool defs + system prompt).
        // Same TTL, written together, expire together — that entry is never
        // hit on its own.
        //
        // Wire order is tools → system → messages, so a breakpoint on system
        // naturally covers the tool table.
        let v = wire_json(CachePolicy::Short);

        let tools = v["tools"].as_array().unwrap();
        assert!(
            tools.iter().all(|t| t.get("cache_control").is_none()),
            "the tool table must not have its own breakpoint — it is covered by the one on system"
        );
        assert!(
            v["system"].is_array(),
            "with a breakpoint, system must become a block array — breakpoints only hang on blocks"
        );
        assert!(
            v["system"][0].get("cache_control").is_some(),
            "the stable-prefix breakpoint must land on the system prompt"
        );
        // Across the whole request, exactly one breakpoint covers the stable prefix
        assert_eq!(
            breakpoints(&v).len(),
            2,
            "Short tier should be 'one on the stable prefix + one on the tail'"
        );
    }

    #[test]
    fn a_long_stable_ttl_is_written_before_the_short_tail_ttl() {
        // Anthropic hard rule: walk globally, **every ttl="1h" must precede
        // every 5m**, or the whole round is rejected —
        // `a ttl='1h' cache_control block must not come after a ttl='5m' ...`
        // This is the entire reason CachePolicy is an enum (not two
        // independent TTL fields), so we verify wire order here, not just
        // the two field values
        let long = breakpoints(&wire_json(CachePolicy::Long));
        assert!(
            long.contains(&Some("1h".to_string())),
            "stable prefix should be the 1-hour tier"
        );
        assert!(long.contains(&None), "tail should be the 5-minute tier");

        // Check **every** policy, not only Long: if someone later changes
        // tail_ttl so a policy has "short before long", this must break
        // immediately rather than wait for a live 400
        for p in [
            CachePolicy::Off,
            CachePolicy::Short,
            CachePolicy::Long,
            CachePolicy::StableOnly,
        ] {
            let ttls = breakpoints(&wire_json(p));
            let first_short = ttls.iter().position(Option::is_none);
            let last_long = ttls.iter().rposition(Option::is_some);
            if let (Some(short), Some(long)) = (first_short, last_long) {
                assert!(
                    long < short,
                    "{p:?} 1h markers must all precede 5m, actual order: {ttls:?}"
                );
            }
        }
    }

    #[test]
    fn the_five_minute_tier_omits_the_ttl_field() {
        // 5 minutes is the protocol default. Writing it explicitly does
        // nothing except require an extra beta header, so omit it — this
        // also guarantees Short will not accidentally trigger the beta
        for p in [CachePolicy::Short, CachePolicy::StableOnly] {
            let v = wire_json(p);
            assert!(
                !v.to_string().contains("\"ttl\""),
                "{p:?} must not write a ttl field: {v}"
            );
            assert!(!p.needs_extended_ttl_beta());
        }
    }

    #[test]
    fn only_the_one_hour_tier_asks_for_the_beta_header() {
        // Without this header the 1-hour tier **silently degrades** to 5
        // minutes: no error, just a wasted configuration
        assert!(CachePolicy::Long.needs_extended_ttl_beta());
        assert!(!CachePolicy::Short.needs_extended_ttl_beta());
        assert!(!CachePolicy::StableOnly.needs_extended_ttl_beta());
        assert!(!CachePolicy::Off.needs_extended_ttl_beta());
    }

    #[test]
    fn at_most_four_breakpoints_are_emitted() {
        // Anthropic allows at most 4 breakpoints per request; more is a
        // straight 400. Modu's layout uses at most 3 (last tool, system, last
        // message), leaving one slot for possible future automatic cache
        for p in [
            CachePolicy::Off,
            CachePolicy::Short,
            CachePolicy::Long,
            CachePolicy::StableOnly,
        ] {
            let n = breakpoints(&wire_json(p)).len();
            assert!(n <= 4, "{p:?} emitted {n} breakpoints, over the cap of 4");
        }
    }

    #[test]
    fn the_tail_breakpoint_lands_where_an_appended_turn_will_reuse_it() {
        // This pins the **premise**, not the behaviour: Modu history is
        // append-only (tool results and review instructions are pushed;
        // already-sent turns do not change), so a breakpoint on the **last
        // message** becomes part of the prefix on the next round, is
        // necessarily read, and covers the bulky tool-result stretch.
        //
        // Anchoring on the most recent assistant message is the alternative
        // choice, made when a prompt rewrites the user turn in place.
        // If someone later introduces in-place rewrite in Modu,
        // this test will fail first — the right fix then is to anchor on
        // assistant, not to delete the test.
        let v = wire_json(CachePolicy::Short);
        let messages = v["messages"].as_array().unwrap();
        let last = messages.last().unwrap();
        let blocks = last["content"].as_array().unwrap();
        assert!(
            blocks.last().unwrap().get("cache_control").is_some(),
            "the breakpoint should be on the last block of the last message"
        );
        // Earlier messages must have none
        for m in &messages[..messages.len() - 1] {
            for b in m["content"].as_array().unwrap() {
                assert!(
                    b.get("cache_control").is_none(),
                    "the breakpoint is in one place, not scattered"
                );
            }
        }
    }

    #[test]
    fn stable_only_leaves_the_tail_uncached() {
        let v = wire_json(CachePolicy::StableOnly);
        let messages = v["messages"].as_array().unwrap();
        let last_blocks = messages.last().unwrap()["content"].as_array().unwrap();
        assert!(last_blocks.last().unwrap().get("cache_control").is_none());
        // But the stable prefix is still cached
        assert!(v["system"][0].get("cache_control").is_some());
    }

    #[test]
    fn an_empty_conversation_still_caches_the_stable_prefix() {
        // The first request has no messages, so there is nowhere to put a
        // tail breakpoint — but the tool table and system are the most
        // valuable part of the session and must not be dropped with it
        let mut r = ChatRequest::new("m", "you are an assistant", CachePolicy::Short);
        r.tools = vec![ToolSpec::new("read", "read", r#"{"type":"object"}"#)];
        let v = serde_json::to_value(to_wire(&r)).unwrap();
        assert_eq!(
            breakpoints(&v).len(),
            1,
            "the stable prefix occupies one slot — the leftover is for the history ladder"
        );
    }

    // ── history-ladder breakpoints ──

    #[test]
    fn anchor_positions_walk_back_from_the_end() {
        // A long conversation should have 2 anchors, at a fixed stride back
        // from the end
        let a = anchor_indices(30);
        assert_eq!(a, vec![30 - 6, 30 - 12]);

        // Anchors must be ordered **near-to-far from the tail** (hanging
        // them is order-independent, but a reader should not trip on order)
        assert!(a[0] > a[1], "anchors should start nearest the tail");
    }

    #[test]
    fn a_short_conversation_gets_no_anchors() {
        // Forcing anchors when there are too few messages crowds them near
        // the start — those positions are already covered by the
        // stable-prefix breakpoint, so two extra ones just waste slots
        assert!(anchor_indices(0).is_empty());
        assert!(anchor_indices(5).is_empty());
        assert!(
            anchor_indices(6).is_empty(),
            "at exactly 6 the first anchor would land on index 0"
        );
        assert_eq!(
            anchor_indices(7),
            vec![1],
            "one more message and there is room"
        );
    }

    #[test]
    fn anchors_never_land_on_the_tail_or_the_first_message() {
        // The last message is the tail breakpoint's seat; index 0 sits next
        // to the stable prefix. Landing on either wastes a slot
        for total in 1..200usize {
            for idx in anchor_indices(total) {
                assert!(idx > 0, "with {total} messages an anchor landed on index 0");
                assert!(
                    idx + 1 < total,
                    "with {total} messages an anchor landed on the last message"
                );
            }
        }
    }

    #[test]
    fn anchors_stay_within_the_lookback_window() {
        // Anthropic breakpoints only look back 20 positions for existing
        // cache. Over that spacing is a miss — and a miss **silently
        // rewrites** the whole prefix, not a byte changed.
        //
        // One Modu round (question + tool-call answer + tool results) is about
        // 4 positions, so 6 messages is about 8. This assertion pins "the
        // stride in positions is still under the cap"; changing
        // ANCHOR_STRIDE will fire immediately.
        const POSITIONS_PER_MESSAGE: usize = 2; // conservative: at most 2 positions per message
        const LOOKBACK_LIMIT: usize = 20;

        let stride_positions = ANCHOR_STRIDE * POSITIONS_PER_MESSAGE;
        assert!(
            stride_positions < LOOKBACK_LIMIT,
            "anchor stride of {stride_positions} positions already hits the lookback cap {LOOKBACK_LIMIT}"
        );
    }

    #[test]
    fn only_the_long_policy_pays_for_anchors() {
        // The ladder is the fallback after the tail's 5-minute tier expires.
        // When the tail itself is 5 minutes, the ladder must be a longer
        // tier, or they expire together — that just uses extra slots
        assert_eq!(CachePolicy::Long.anchor_ttl(), Some(CacheTtl::Long));
        assert_eq!(CachePolicy::Short.anchor_ttl(), None);
        assert_eq!(CachePolicy::StableOnly.anchor_ttl(), None);
        assert_eq!(CachePolicy::Off.anchor_ttl(), None);
    }

    #[test]
    fn a_long_conversation_uses_all_four_breakpoint_slots() {
        // 4 slots: stable prefix 1 + ladder 2 + tail 1
        //
        // Use `Long` rather than the default `Off` — the ladder exists only
        // on the long TTL tier, a direct consequence of "the fallback must
        // outlive the tail"
        let mut r = ChatRequest::new("m", "you are an assistant", CachePolicy::Long);
        r.tools = vec![ToolSpec::new("read", "read", r#"{"type":"object"}"#)];
        for i in 0..20 {
            r.push(ChatTurn::user(format!("turn {i}")));
        }
        let v = serde_json::to_value(to_wire(&r)).unwrap();
        let ttls = breakpoints(&v);
        assert_eq!(
            ttls.len(),
            4,
            "a long conversation should use all 4 slots, got {ttls:?}"
        );
        assert_eq!(
            ttls,
            vec![
                Some("1h".to_string()),
                Some("1h".to_string()),
                Some("1h".to_string()),
                None
            ],
            "three 1h first, 5m tail last — reversed TTL order rejects the whole request"
        );
    }

    #[test]
    fn anchors_are_one_hour_so_they_outlive_the_tail() {
        // This is the entire reason the ladder exists: after the tail's
        // 5-minute tier expires, the fallback must be an anchor that **has
        // not expired yet**, not a drop all the way to the stable prefix
        let mut r = ChatRequest::new("m", "you are an assistant", CachePolicy::Long);
        r.tools = vec![ToolSpec::new("read", "read", r#"{"type":"object"}"#)];
        for i in 0..20 {
            r.push(ChatTurn::user(format!("turn {i}")));
        }
        let v = serde_json::to_value(to_wire(&r)).unwrap();

        // Count breakpoints on messages: 2 anchors (1h) + 1 tail (5m)
        let mut on_messages = Vec::new();
        for m in v["messages"].as_array().unwrap() {
            if let Some(blocks) = m["content"].as_array() {
                for b in blocks {
                    if let Some(cc) = b.get("cache_control") {
                        on_messages
                            .push(cc.get("ttl").and_then(|t| t.as_str()).map(str::to_string));
                    }
                }
            }
        }
        assert_eq!(
            on_messages.len(),
            3,
            "messages should hold 2 anchors + 1 tail"
        );
        assert_eq!(
            on_messages[..2]
                .iter()
                .filter(|t| t.as_deref() == Some("1h"))
                .count(),
            2,
            "both anchors must be the 1-hour tier"
        );
        assert_eq!(
            on_messages[2], None,
            "the tail is the 5-minute tier (ttl field omitted)"
        );
    }

    #[test]
    fn a_request_with_no_system_and_no_tools_does_not_panic() {
        let r = ChatRequest::new("m", "", CachePolicy::Long);
        let v = serde_json::to_value(to_wire(&r)).unwrap();
        assert!(breakpoints(&v).is_empty());
    }

    #[test]
    fn the_tail_breakpoint_rides_a_tool_result_block_too() {
        // In the tool loop the last message is usually a user message holding
        // tool results. Recognising only text blocks would silently lose the
        // tail breakpoint on the most common round
        let v = wire_json(CachePolicy::Short);
        let last = v["messages"].as_array().unwrap().last().unwrap().clone();
        let block = last["content"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(block["type"], "tool_result");
        assert!(block.get("cache_control").is_some());
    }

    #[test]
    fn cache_policy_parses_the_documented_spellings() {
        assert_eq!(CachePolicy::parse("off"), Some(CachePolicy::Off));
        assert_eq!(CachePolicy::parse("LONG"), Some(CachePolicy::Long));
        assert_eq!(CachePolicy::parse(" 1h "), Some(CachePolicy::Long));
        assert_eq!(CachePolicy::parse("5m"), Some(CachePolicy::Short));
        assert_eq!(CachePolicy::parse("stable"), Some(CachePolicy::StableOnly));
        // Unrecognised stays unrecognised — do not quietly fall back to a
        // tier, or a typo becomes "cache mysteriously does nothing"
        assert_eq!(CachePolicy::parse("forever"), None);
    }

    #[test]
    fn tool_results_are_folded_into_a_user_message() {
        // The opposite of OpenAI's expansion: Anthropic requires them in one message
        let mut r = req("");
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
        assert_eq!(
            wire.messages.len(),
            1,
            "two results should fold into one message"
        );
        assert_eq!(wire.messages[0].role, "user");
        assert_eq!(wire.messages[0].content.len(), 2);
    }

    #[test]
    fn an_image_from_a_tool_result_stays_in_the_same_turn() {
        // Anthropic wants the picture *next to* the tool result it belongs
        // to, in the same user message — the opposite of OpenAI's split.
        let mut r = req("");
        r.push(ChatTurn::tool_results(vec![
            ChatBlock::ToolResult {
                call_id: "c1".into(),
                content: "read shot.png".into(),
                is_error: false,
            },
            ChatBlock::image("image/png", &[1, 2, 3]),
        ]));
        let wire = to_wire(&r);
        assert_eq!(wire.messages.len(), 1, "still one turn");
        assert_eq!(
            wire.messages[0].content.len(),
            2,
            "result + image, nothing dropped"
        );
        assert!(
            matches!(&wire.messages[0].content[1], WireBlock::Image { source, .. }
            if source.media_type == "image/png" && source.kind == "base64")
        );
    }

    #[test]
    fn tool_calls_become_tool_use_blocks_with_parsed_input() {
        let mut r = req("");
        r.push(ChatTurn {
            role: crate::chat::ChatRole::Assistant,
            blocks: vec![ChatBlock::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                args: r#"{"path":"a.rs"}"#.into(),
            }],
        });
        let wire = to_wire(&r);
        assert_eq!(wire.messages[0].role, "assistant");
        match &wire.messages[0].content[0] {
            WireBlock::ToolUse { name, input, .. } => {
                assert_eq!(name.as_ref(), "read");
                // Anthropic wants an object, not a JSON string:
                // the on-the-wire bytes must not contain escaped quotes
                assert_eq!(input.get(), r#"{"path":"a.rs"}"#);
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn malformed_tool_arguments_degrade_instead_of_failing() {
        let mut r = req("");
        r.push(ChatTurn {
            role: crate::chat::ChatRole::Assistant,
            blocks: vec![ChatBlock::ToolCall {
                id: "c1".into(),
                name: "read".into(),
                args: "{ bad JSON".into(),
            }],
        });
        let wire = to_wire(&r);
        match &wire.messages[0].content[0] {
            WireBlock::ToolUse { input, .. } => {
                assert_eq!(
                    input.get(),
                    "{}",
                    "malformed arguments should degrade to an empty object rather than go out as-is"
                )
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    // ── effort ──

    fn req_at(effort: modu_core::Effort) -> ChatRequest {
        let mut r = ChatRequest::new("m", "system", CachePolicy::Off);
        Arc::make_mut(&mut r.messages).push(crate::chat::ChatTurn {
            role: crate::chat::ChatRole::User,
            blocks: vec![crate::chat::ChatBlock::Text("hello".into())],
        });
        r.effort = effort;
        r
    }

    #[test]
    fn levels_ride_on_output_config_and_off_is_a_different_shape() {
        for level in [
            modu_core::Effort::Low,
            modu_core::Effort::Medium,
            modu_core::Effort::High,
            modu_core::Effort::XHigh,
            modu_core::Effort::Max,
        ] {
            let body = serde_json::to_value(to_wire(&req_at(level))).unwrap();
            assert_eq!(body["output_config"]["effort"], level.as_str(), "{level:?}");
            assert!(body.get("thinking").is_none(), "{level:?} must not disable");
        }

        // "Off" is not a low effort value: the endpoint 422s on
        // `{"effort": "none"}`, and a *missing* field leaves thinking on. It
        // has to be said as a disable.
        let off = serde_json::to_value(to_wire(&req_at(modu_core::Effort::Off))).unwrap();
        assert_eq!(off["thinking"]["type"], "disabled");
        assert!(off.get("output_config").is_none());
    }

    #[test]
    fn effort_does_not_depend_on_max_tokens() {
        // `thinking.budget_tokens` would have to stay under `max_tokens`, so at
        // the small limits this repo really uses (16 in `acp.rs`, 64 in the
        // server's test config) every level would collapse onto one budget.
        // `output_config` has no such coupling — including for prewarm, which
        // rewrites `max_tokens` to 1 after the body is built and relies on the
        // body otherwise matching a real request.
        for max_tokens in [1u32, 16, 64, 8192] {
            let mut r = req_at(modu_core::Effort::Max);
            r.max_tokens = max_tokens;
            let body = serde_json::to_value(to_wire(&r)).unwrap();
            assert_eq!(
                body["output_config"]["effort"], "max",
                "max_tokens={max_tokens}"
            );
        }
    }
}
