//! Protocol-agnostic conversation representation.
//!
//! # Why this layer exists
//!
//! Anthropic and OpenAI wire formats differ more than they look:
//!
//! | | Anthropic | OpenAI |
//! |---|---|---|
//! | system | top-level field | a message in `messages` |
//! | tool defs | `{name, description, input_schema}` | `{type:"function", function:{...}}` |
//! | tool results | `tool_result` blocks in a `user` message | standalone `role:"tool"` messages |
//! | stream end | `message_stop` event | `data: [DONE]` |
//!
//! The **semantics are the same thing**. Upper layers (Agent) build once;
//! each protocol adapter translates into its own wire format — otherwise
//! every new protocol adds another branch inside Agent.

use std::sync::Arc;

use modu_core::Effort;
use modu_core::prompt::ToolSpec;

/// Prompt-cache TTL tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheTtl {
    /// 5-minute default tier: write 1.25×, read 0.1×.
    Short,
    /// 1-hour tier: write 2×, read 0.1×, and the beta header is **required**.
    Long,
}

impl CacheTtl {
    /// Lifetime of this tier.
    ///
    /// Used to decide whether **an already-written entry is still there**:
    /// after it expires the next request is treated as a miss and **rewritten**,
    /// and writes carry a premium.
    pub fn lifetime(self) -> std::time::Duration {
        match self {
            CacheTtl::Short => std::time::Duration::from_secs(5 * 60),
            CacheTtl::Long => std::time::Duration::from_secs(60 * 60),
        }
    }

    /// Value written into `cache_control.ttl`.
    ///
    /// 5 minutes is the protocol default, so **omit the field** — writing it
    /// explicitly does nothing except require an extra beta header.
    pub fn as_wire(self) -> Option<&'static str> {
        match self {
            CacheTtl::Short => None,
            CacheTtl::Long => Some("1h"),
        }
    }
}

/// Prompt-cache policy.
///
/// # Why an enum, not two independent "stable-prefix TTL" / "tail TTL" fields
///
/// Anthropic walks breakpoints globally in `tools → system → messages` order
/// and requires **every `ttl="1h"` marker to precede every 5m marker**, or
/// the whole request is rejected:
///
/// ```text
/// a ttl='1h' cache_control block must not come after a ttl='5m' cache_control block.
/// ```
///
/// Modu's breakpoint layout is naturally "stable prefix first, tail last", so
/// "stable prefix is never shorter than the tail" is always legal. Two
/// independent fields would allow `stable=5m, tail=1h`, which is 400 the
/// moment it is constructed — the enum kills that illegal state in the type
/// instead of leaving it for a runtime check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CachePolicy {
    /// No breakpoints. Wire format is byte-identical to pre-cache days.
    #[default]
    Off,
    /// Stable prefix at the 1-hour tier, tail at 5 minutes. **Recommended
    /// for long tasks.**
    ///
    /// Tool rounds often exceed 5 minutes (external converters, builds,
    /// QCAD); the 5-minute tier dies between rounds. The tail changes every
    /// round, so giving it the 1-hour tier is paying a 2× write premium for
    /// nothing.
    Long,
    /// Both stable prefix and tail at the 5-minute tier. Fits fast rounds
    /// with short gaps.
    Short,
    /// Cache only the stable prefix (tool table + system prompt); no tail
    /// breakpoint.
    StableOnly,
}

impl CachePolicy {
    /// Which tier the stable prefix uses. `None` means no breakpoint.
    pub fn stable_ttl(self) -> Option<CacheTtl> {
        match self {
            CachePolicy::Off => None,
            CachePolicy::Long => Some(CacheTtl::Long),
            CachePolicy::Short | CachePolicy::StableOnly => Some(CacheTtl::Short),
        }
    }

    /// Which tier the tail uses. `None` means no breakpoint.
    pub fn tail_ttl(self) -> Option<CacheTtl> {
        match self {
            CachePolicy::Off | CachePolicy::StableOnly => None,
            // The tail changes every round; a 1-hour write is a wasted 2× premium
            CachePolicy::Long | CachePolicy::Short => Some(CacheTtl::Short),
        }
    }

    /// Which tier history-ladder breakpoints use. `None` means none.
    ///
    /// # Why only `Long` has a ladder
    ///
    /// The ladder is the fallback after the tail expires. The tail is on the
    /// 5-minute tier, so the ladder **must use a longer one**, or both are
    /// written together and expire together — that is not a fallback, just
    /// two extra slots used up.
    ///
    /// # Why a ladder is needed
    ///
    /// With only "stable prefix" and "tail", once the tail expires (and Modu's
    /// own workload is "tool rounds often exceed 5 minutes") the fallback
    /// lands on the stable prefix — **the entire middle of the conversation
    /// is rewritten at write price**. The ladder shrinks that fallback to a
    /// few messages.
    pub fn anchor_ttl(self) -> Option<CacheTtl> {
        match self {
            CachePolicy::Long => Some(CacheTtl::Long),
            _ => None,
        }
    }

    /// Whether the `extended-cache-ttl` beta header is required.
    ///
    /// Without it the 1-hour tier **silently degrades** to 5 minutes — no
    /// error, just a wasted configuration.
    pub fn needs_extended_ttl_beta(self) -> bool {
        matches!(self.stable_ttl(), Some(CacheTtl::Long))
            || matches!(self.anchor_ttl(), Some(CacheTtl::Long))
    }

    /// Parse from a config string. Unrecognised values return `None`; the
    /// caller decides how to report — we do not quietly fall back to a
    /// default, or a typo becomes "cache mysteriously does nothing".
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" | "false" => Some(CachePolicy::Off),
            "long" | "1h" => Some(CachePolicy::Long),
            "short" | "5m" => Some(CachePolicy::Short),
            "stable" | "stable-only" => Some(CachePolicy::StableOnly),
            _ => None,
        }
    }
}

/// One model request.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatRequest {
    pub model: String,
    /// System prompt. Each protocol decides where it lives.
    ///
    /// `Arc<str>` rather than `String`: frozen once at session start, then
    /// attached to every request. `Arc` makes "attach" a refcount bump —
    /// the system prompt holds project instructions (default cap 32 KB),
    /// and copying it once per round across 100 tasks is pure waste.
    pub system: Arc<str>,
    /// 对话历史。**共享的**（`Arc<Vec<..>>`）而不是裸 `Vec`。
    ///
    /// 理由只有一个但很硬：请求体是流式发出去的，而 body 流必须 `'static`
    /// （`reqwest::Body::wrap_stream`），所以它得**拥有**这份历史。实测把整个
    /// `ChatRequest` 克隆一份要 **5.3 MB**（7882 条 turn、每条一个 `Vec<ChatBlock>`，
    /// 一个 670k token 的会话）——100 个回合并发就是 528 MB，比它想省掉的
    /// 请求体（367 MB）还多。共享之后克隆只是加一次引用计数。
    ///
    /// 用 `Arc<Vec<_>>` 而不是 `Arc<[_]>`：前者 `Arc::make_mut` 能就地改（写时复制），
    /// 请求在组装阶段确实是逐条 `push` 的。
    pub messages: Arc<Vec<ChatTurn>>,
    pub tools: Vec<ToolSpec>,
    /// Admission queue (see [`crate::RequestLane`]).
    pub lane: crate::RequestLane,
    /// Positive output cap; 0 omits it on Chat Completions. Anthropic requires a positive cap.
    pub max_tokens: u32,
    /// Prompt-cache policy. Anthropic only — prefix cache on OpenAI-compatible
    /// endpoints is automatic, with no writable breakpoints, so this field
    /// is ignored there.
    ///
    /// Deliberately **no default**: omitting it silently loses caching, and
    /// forcing every construction site to pick a value is cheaper than
    /// debugging "why is the hit rate 0" later.
    pub cache: CachePolicy,
    /// Server-side cache routing key (OpenAI family's `prompt_cache_key`).
    ///
    /// OpenAI routes by hashing the first ~256 tokens onto a machine; a hit
    /// depends on **whether that machine has** the prefix. This key is
    /// added to that hash to **stick** related requests on the same machine.
    ///
    /// **Default `None`, and the caller must opt in per endpoint**: not
    /// every OpenAI-compatible endpoint accepts the field, and strict
    /// validators **400 immediately** (observed errors look like
    /// `extra_forbidden ... prompt_cache_key`,
    /// `json: unknown field "prompt_cache_key"`). Sending it can fail the
    /// whole request; omitting it only skips an optimisation — so the
    /// decision must be conservative, see
    /// [`Config::allows_cache_routing_key`](crate::Config).
    ///
    /// Anthropic ignores it: that protocol uses explicit breakpoints, not
    /// routing.
    pub cache_key: Option<Arc<str>>,
    /// How hard to ask the model to think, per turn.
    ///
    /// Both protocols carry it, differently: Anthropic takes
    /// `output_config.effort` (and spells "off" as `thinking.type = disabled`),
    /// the OpenAI family takes `reasoning_effort`.
    ///
    /// **Sent as-is rather than omitted when unrecognised**, unlike
    /// [`Self::cache_key`]. That field is an optimisation the user never asked
    /// for, so silence is free; this one is an explicit instruction, and
    /// dropping it silently would leave the user with a control that reports a
    /// level the model never received — the exact defect this field exists to
    /// remove. A gateway that rejects a level answers 400 and names the levels
    /// it accepts.
    pub effort: Effort,
    /// Native DeepSeek explicit thinking toggle; absent on other endpoints.
    pub deepseek_thinking: Option<bool>,
    /// Strip historical `reasoning_content` from assistant turns strictly before
    /// the last `User` turn on OpenAI-compatible wire formats (retaining active
    /// tool-loop reasoning after the last `User` turn). Off by default to keep
    /// byte-identical interactive prefix caching; enabled across `/goal` rounds
    /// (or via `MODU_STRIP_PRIOR_REASONING=1`) to avoid resending stale thinking.
    pub strip_prior_reasoning: bool,
    pub responses_options: ResponsesOptions,
}

/// Explicit provider capabilities: optional features are never sent to arbitrary gateways.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponsesOptions {
    pub transport: ResponsesTransport,
    /// Unique per conversation/agent; never reuse a cache routing key here.
    pub session_id: Option<Arc<str>>,
    pub verbosity: Option<String>,
    pub parallel_tool_calls: bool,
    /// Keep the tool table stable for cache reuse while forbidding calls in review requests.
    pub tool_choice: ResponsesToolChoice,
    pub async_tool_calls: bool,
    pub steering: bool,
    pub service_tier: Option<String>,
}

impl Default for ResponsesOptions {
    fn default() -> Self {
        Self {
            transport: ResponsesTransport::Sse,
            session_id: None,
            verbosity: None,
            parallel_tool_calls: true,
            tool_choice: ResponsesToolChoice::Auto,
            async_tool_calls: false,
            steering: false,
            service_tier: None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResponsesToolChoice {
    #[default]
    Auto,
    None,
}

impl ResponsesToolChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResponsesTransport {
    #[default]
    Sse,
    WebSocket,
}

/// One conversation turn.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTurn {
    pub role: ChatRole,
    pub blocks: Vec<ChatBlock>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    User,
    Assistant,
    /// Tool results. Anthropic folds them into a user message; OpenAI gives
    /// them their own role.
    Tool,
}

/// A content block.
///
/// # Why the fields are `Arc<str>` rather than `String`
///
/// Session history (`modu_core::Block`) already holds `Arc<str>`. If assembly
/// copied into `String` here, the same conversation would exist twice at
/// send time: once in history, once in the request — and the request **lives
/// for the whole round**.
///
/// Measured at 100 tasks × 670k tokens: assembling 100 requests dropped
/// from **453 MB to 86 MB**. That is the largest single item in the
/// "100 concurrent ≤ 1 GB" budget (see `xtask`'s `mem-probe`).
///
/// `Arc<str>` makes assembly and translation a refcount bump; the cost is
/// an explicit `.into()` at construction (`From<&str> for Arc<str>` exists).
#[derive(Debug, Clone, PartialEq)]
pub enum ChatBlock {
    Text(Arc<str>),
    /// Opaque reasoning returned by an OpenAI-compatible provider.
    Reasoning(Arc<str>),
    /// Complete native Responses output item, retained alongside generic display blocks.
    NativeResponse(Arc<str>),
    /// An image. `data` is the raw bytes **base64-encoded**.
    ///
    /// Both protocols accept base64, wrapped differently; keeping the encoded
    /// form avoids decode-then-re-encode in every adapter.
    ///
    /// `Arc<str>` again: one image can be tens of MB after base64, and every
    /// round must carry it — copying instead of sharing multiplies memory
    /// for a single image-bearing conversation.
    Image {
        media_type: String,
        data: Arc<str>,
    },
    ToolCall {
        id: Arc<str>,
        name: Arc<str>,
        args: Arc<str>,
    },
    ToolResult {
        call_id: Arc<str>,
        content: Arc<str>,
        is_error: bool,
    },
}

impl ChatBlock {
    /// Build an image block from raw bytes.
    pub fn image(media_type: impl Into<String>, raw: &[u8]) -> Self {
        use base64::Engine as _;
        ChatBlock::Image {
            media_type: media_type.into(),
            data: base64::engine::general_purpose::STANDARD.encode(raw).into(),
        }
    }

    /// Image types that may be inlined.
    ///
    /// **Allow-list, not deny-list**: unknown types are always rejected,
    /// because sending them produces a vague 400 from the model and the
    /// caller spends a long time learning it was a format problem.
    pub fn is_supported_image(media_type: &str) -> bool {
        matches!(
            media_type,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        )
    }
}

impl ChatRequest {
    /// `cache` is **required**: omitting it does not error, it just lets the
    /// session quietly miss every cache discount, and that failure only
    /// shows up on the bill.
    pub fn new(model: impl Into<String>, system: impl Into<Arc<str>>, cache: CachePolicy) -> Self {
        Self {
            model: model.into(),
            system: system.into(),
            messages: Arc::new(Vec::new()),
            tools: Vec::new(),
            lane: crate::RequestLane::Foreground,
            max_tokens: 8192,
            cache,
            cache_key: None,
            effort: Effort::default(),
            deepseek_thinking: None,
            strip_prior_reasoning: false,
            responses_options: ResponsesOptions::default(),
        }
    }

    pub fn configure_endpoint(&mut self, endpoint: &str) {
        self.deepseek_thinking = reqwest::Url::parse(endpoint)
            .ok()
            .filter(|url| url.host_str() == Some("api.deepseek.com"))
            .map(|_| self.effort != Effort::Off);
    }

    pub fn push(&mut self, turn: ChatTurn) {
        // 写时复制：组装阶段这份历史是独占的（`make_mut` 原地推），一旦被
        // 请求体共享出去（发送中），再改才会真的复制一份。
        Arc::make_mut(&mut self.messages).push(turn);
    }
}

impl ChatTurn {
    pub fn user(text: impl Into<Arc<str>>) -> Self {
        Self {
            role: ChatRole::User,
            blocks: vec![ChatBlock::Text(text.into())],
        }
    }

    pub fn assistant(text: impl Into<Arc<str>>) -> Self {
        Self {
            role: ChatRole::Assistant,
            blocks: vec![ChatBlock::Text(text.into())],
        }
    }

    pub fn tool_results(results: Vec<ChatBlock>) -> Self {
        Self {
            role: ChatRole::Tool,
            blocks: results,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_request_has_expected_defaults() {
        let r = ChatRequest::new("m", "sys", CachePolicy::Off);
        assert_eq!(r.model, "m");
        assert_eq!(&*r.system, "sys");
        assert!(r.messages.is_empty());
        assert!(r.tools.is_empty());
        assert!(r.max_tokens > 0);
    }

    #[test]
    fn helpers_build_the_expected_shapes() {
        assert_eq!(ChatTurn::user("hi").role, ChatRole::User);
        assert_eq!(ChatTurn::assistant("yo").role, ChatRole::Assistant);
        assert_eq!(
            ChatTurn::tool_results(vec![ChatBlock::ToolResult {
                call_id: "c1".into(),
                content: "ok".into(),
                is_error: false,
            }])
            .role,
            ChatRole::Tool
        );
    }

    #[test]
    fn push_appends_in_order() {
        let mut r = ChatRequest::new("m", "s", CachePolicy::Off);
        r.push(ChatTurn::user("1"));
        r.push(ChatTurn::assistant("2"));
        assert_eq!(r.messages.len(), 2);
        assert_eq!(r.messages[0].blocks[0], ChatBlock::Text("1".into()));
    }
}
