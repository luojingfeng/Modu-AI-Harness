//! HTTP client: send requests, turn an SSE byte stream into a [`StreamEvent`] stream.

use std::fmt;
use std::pin::Pin;
use std::time::Duration;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::StreamEvent;
use crate::anthropic;
use crate::auth::{self, AuthMode, CodexCredentials};
use crate::body;
use crate::chat::ChatRequest;
use crate::openai;
use crate::responses;
use crate::sse::SseParser;
use crate::utf8::Utf8Buffer;

/// Model protocol.
///
/// Wire-format differences are absorbed by each adapter; callers pick one
/// enum value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// Anthropic Messages (`/v1/messages`).
    Anthropic,
    /// OpenAI Chat Completions (`/v1/chat/completions`).
    ///
    /// Broader coverage: official OpenAI, native DeepSeek, Moonshot, Tongyi,
    /// Ollama, vLLM, and most self-hosted gateways all speak this.
    OpenAi,
    /// OpenAI Responses, including the native Codex subscription endpoint.
    Responses,
}

impl Protocol {
    /// Strict parser returning `None` on unrecognized protocol names so config
    /// validation can surface typos instead of silently falling back.
    pub fn parse_strict(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "anthropic" | "messages" => Some(Protocol::Anthropic),
            "openai" | "open-ai" | "open_ai" | "chat-completions" | "completions" => {
                Some(Protocol::OpenAi)
            }
            "responses" | "openai-responses" | "codex" => Some(Protocol::Responses),
            _ => None,
        }
    }

    /// Parse from a config string. Unknown values fall back to Anthropic.
    pub fn parse(s: &str) -> Self {
        Self::parse_strict(s).unwrap_or(Protocol::Anthropic)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Anthropic => "anthropic",
            Protocol::OpenAi => "openai",
            Protocol::Responses => "responses",
        }
    }
}

/// 一条**新的**请求体流。重试要用新的一条，所以这里存的是"怎么造一条"，
/// 而不是一条具体的流（`Body::wrap_stream` 的流是一次性的）。
type BodyFactory = Box<
    dyn Fn() -> Pin<Box<dyn Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send>>
        + Send
        + Sync,
>;

#[derive(Debug)]
pub enum ClientError {
    Http(reqwest::Error),
    /// The selected credential channel is not usable locally.
    Auth(String),
    /// Provider returned a non-2xx. The body is kept as-is — details usually
    /// live only in the body.
    Status {
        code: u16,
        body: String,
    },
    Parse(String),
    /// A submitted response stream ended before its completion marker. Never
    /// replay the provider request; the agent may continue from known history.
    StreamInterrupted(String),
    /// Request body exceeded the configured cap and **was not sent**.
    ///
    /// Its own variant rather than reusing `Status`: this was stopped locally,
    /// retrying the same request will fail the same way, and the caller should
    /// compress context and resend rather than back off.
    RequestTooLarge {
        chars: usize,
        limit: usize,
    },
    /// A managed request failed. The provider owns its retry budget; callers
    /// must not multiply that budget by replaying the entire round.
    RequestFailed {
        source: Box<ClientError>,
        metrics: FailureMetrics,
    },
    /// CLI request-boundary context. Transparent to display and recovery policy.
    RequestContext {
        source: Box<ClientError>,
        purpose: RequestPurpose,
    },
    /// Server-supplied `Retry-After` header attached to an error. Transparent to
    /// display, root cause, and failure metrics.
    RetryAfter {
        source: Box<ClientError>,
        retry_after: Duration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStage {
    #[default]
    Admission,
    Prepare,
    Handshake,
    Connect,
    Response,
    Send,
    Stream,
}

impl RequestStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admission => "admission",
            Self::Prepare => "prepare",
            Self::Handshake => "handshake",
            Self::Connect => "connect",
            Self::Response => "response",
            Self::Send => "send",
            Self::Stream => "stream",
        }
    }
}

/// Sanitized measurements for failed requests, including failures before an
/// event stream exists. Unknown payload lengths stay unknown. `attempts`
/// includes WS handshakes and generation sends; `retries` counts resubmissions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FailureMetrics {
    #[serde(serialize_with = "serialize_transport")]
    pub transport: &'static str,
    pub stage: RequestStage,
    pub queue_wait_ms: u64,
    pub pacing_wait_ms: u64,
    pub request_bytes: Option<usize>,
    pub request_chars: Option<usize>,
    pub attempts: u32,
    pub handshake_attempts: u32,
    pub retries: u32,
    pub elapsed_ms: u64,
    /// Generation was submitted, or the network failed before its acceptance
    /// could be determined. Such requests must never be replayed automatically.
    pub submitted: bool,
}

/// Purpose comes from the actual CLI call boundary, never from error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    Execute,
    Review,
    Summary,
    Prewarm,
}
impl RequestPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Execute => "execute",
            Self::Review => "review",
            Self::Summary => "summary",
            Self::Prewarm => "prewarm",
        }
    }
}

fn serialize_transport<S: serde::Serializer>(
    value: &&str,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // Custom providers can supply arbitrary static strings. Never export them.
    match *value {
        "sse" | "websocket" => serializer.serialize_some(value),
        _ => serializer.serialize_none(),
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct HttpFailureClassification {
    pub builder: bool,
    pub redirect: bool,
    pub request: bool,
    pub timeout: bool,
    pub connect: bool,
    pub body: bool,
    pub decode: bool,
    pub status: bool,
}

/// Allowlisted diagnostics only. No URL, headers, body, credentials or cause text.
/// Absent measurements/classifications remain null, not inferred defaults.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct RequestFailureContext {
    pub request_purpose: RequestPurpose,
    pub metrics: Option<FailureMetrics>,
    pub http: Option<HttpFailureClassification>,
    pub status_code: Option<u16>,
}

/// A model advertised by the authenticated Codex subscription catalog.
///
/// This is deliberately smaller than Codex CLI's full model metadata. Modu
/// retains stable identifiers, limits, and transport/output capabilities.
/// Provider-specific prompt templates remain outside the wire adapter.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CodexModel {
    pub slug: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_codex_visibility")]
    pub visibility: String,
    #[serde(default = "default_supported_in_api")]
    pub supported_in_api: bool,
    #[serde(default)]
    pub priority: u32,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default)]
    pub max_context_window: u64,
    #[serde(default)]
    pub prefer_websockets: bool,
    #[serde(default)]
    pub support_verbosity: bool,
    #[serde(default)]
    pub default_verbosity: Option<String>,
    #[serde(default = "default_supported_in_api")]
    pub supports_parallel_tool_calls: bool,
}

fn default_codex_visibility() -> String {
    "list".to_string()
}

fn default_supported_in_api() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CodexModelsResponse {
    #[serde(default)]
    models: Vec<CodexModel>,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Http(e) => write!(f, "HTTP error: {e}"),
            ClientError::Auth(message) => write!(f, "authentication error: {message}"),
            ClientError::Status { code, body } => {
                // Bodies can be huge; truncate so we do not flood the screen.
                // Full text is in the logs for diagnosis.
                let preview: String = body.chars().take(500).collect();
                write!(f, "provider returned {code}: {preview}")
            }
            ClientError::Parse(e) => write!(f, "stream parse error: {e}"),
            ClientError::StreamInterrupted(e) => write!(f, "stream interrupted: {e}"),
            ClientError::RequestTooLarge { chars, limit } => write!(
                f,
                "request body is {chars} characters, over the {limit}-character limit; not sent. \
                 Compress the context or disable the explicitly configured request-body cap."
            ),
            ClientError::RequestFailed { source, .. }
            | ClientError::RequestContext { source, .. }
            | ClientError::RetryAfter { source, .. } => source.fmt(f),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RequestFailed { source, .. }
            | Self::RequestContext { source, .. }
            | Self::RetryAfter { source, .. } => Some(source.as_ref()),
            Self::Http(error) => Some(error),
            _ => None,
        }
    }
}

/// Encode a request into on-the-wire bytes.
///
/// # Why not go through `serde_json::Value`
///
/// That intermediate tree is not free: every `Value` node has its own
/// header, every string is its own heap allocation. A 3.6 MB body measured
/// at ~14 MB as a `Value`, whose only job is to be walked again by `to_vec`.
///
/// The savings need to be stated so the next person does not prioritise the
/// wrong number: this tree lives **only for the duration of one encode**,
/// and at most as many copies as cores currently encoding. At 100 concurrent
/// that measured **18 MB**. The real bulk is elsewhere — copying the whole
/// body while assembling the request, 367 MB (see the `ChatBlock` docs).
///
/// A reason that does not show up in memory: detouring through `Value`
/// **changes the on-the-wire bytes**. `serde_json::Map` defaults to BTreeMap,
/// so keys are reordered — and if tool arguments change byte-for-byte in the
/// body, that prefix's KV cache is invalidated.
///
/// A dedicated function so this path **can be measured**: `xtask`'s
/// `mem-probe` runs this real path and exits non-zero on overage (`cargo
/// test` cannot measure it accurately; see that tool).
/// 一次性编码。**生产路径不再走它**（请求体是流式发出去的，见 `body` 模块），
/// 留着是因为它是"字节长什么样"的基准实现：缓存前缀稳定性测试、探针、以及
/// 流式视图的等价性测试都拿它当基准（流式那条路必须与它逐字节相同）。
pub fn encode_body(req: &ChatRequest, protocol: Protocol) -> Result<Vec<u8>, ClientError> {
    match protocol {
        Protocol::Anthropic => serde_json::to_vec(&anthropic::to_wire(req)),
        Protocol::OpenAi => serde_json::to_vec(&openai::to_wire(req)),
        Protocol::Responses => serde_json::to_vec(&responses::to_wire(req)),
    }
    .map_err(|e| ClientError::Parse(e.to_string()))
}

/// 只数不编码：字节数、字符数，以及其中 ASCII 有多少。
///
/// 给"这段请求有多大"这类问题用（prewarm 量前缀大小），**一个字节都不落地**。
/// 生产路径（`Client::stream`）也走这里数长度，但它同时要拿 wire 树去流式发，
/// 所以那一步在 `stream` 里自己做。
pub fn count_body(
    req: &ChatRequest,
    protocol: Protocol,
) -> Result<crate::body::BodyLen, ClientError> {
    match protocol {
        Protocol::Anthropic => crate::body::count_body(&anthropic::AnthropicView::new(req)),
        Protocol::OpenAi => crate::body::count_body(&openai::OpenAiView::new(req)),
        Protocol::Responses => crate::body::count_body(&responses::to_wire(req)),
    }
}

/// Why a subscription / API endpoint failure should trigger automatic failover
/// to the next route in a configured subscription pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailoverReason {
    /// Billing, credit balance, or subscription quota is exhausted (e.g. HTTP 402,
    /// a subscription-limit message, insufficient_quota, weekly/daily/5-hour limit).
    QuotaExhausted,
    /// Endpoint is rate-limiting requests (HTTP 429 or stream rate_limit error).
    RateLimited,
    /// Subscription credentials or API key rejected (HTTP 401 or local auth error).
    AuthFailed,
}

impl FailoverReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota limit",
            Self::RateLimited => "rate limit",
            Self::AuthFailed => "auth error",
        }
    }
}

fn body_indicates_quota_exhausted(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("insufficient_quota")
        || lower.contains("insufficient balance")
        || lower.contains("balance is empty")
        || lower.contains("credit balance")
        || lower.contains("limit is used up")
        || lower.contains("quota exceeded")
        || lower.contains("quota_exceeded")
        || lower.contains("exceeded your current quota")
        || lower.contains("usage limit")
        || lower.contains("usage_limit_reached")
        || lower.contains("limit reached")
        || lower.contains("limit_reached")
        || lower.contains("weekly limit")
        || lower.contains("daily limit")
        || lower.contains("monthly limit")
        || lower.contains("5-hour limit")
        || lower.contains("plan limit")
        || lower.contains("subscription limit")
        || lower.contains("spending limit")
        || lower.contains("billing limit")
        || lower.contains("billing_hard_limit_reached")
        || lower.contains("billing_error")
        || lower.contains("out of credits")
        || lower.contains("credits exhausted")
        || lower.contains("no credits")
        || lower.contains("credit limit")
        || lower.contains("free tier limit")
        || lower.contains("token quota")
}

fn body_indicates_rate_limit(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("too_many_requests")
        || lower.contains("too many requests")
}

/// Extract an approximate retry / reset duration from a provider error body when
/// no `Retry-After` HTTP header was available (or after the status body is stored).
pub fn parse_retry_after_from_body(body: &str) -> Option<Duration> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let error = value.get("error").unwrap_or(&value);
        for key in [
            "retry_after",
            "retry_after_seconds",
            "resets_in_seconds",
            "reset_after",
        ] {
            if let Some(secs) = error.get(key).and_then(|v| v.as_u64()) {
                return Some(Duration::from_secs(secs.clamp(1, 86_400)));
            }
            if let Some(secs) = error.get(key).and_then(|v| v.as_f64())
                && secs.is_finite()
                && secs > 0.0
            {
                return Some(Duration::from_secs((secs.ceil() as u64).clamp(1, 86_400)));
            }
        }
    }
    let lower = body.to_ascii_lowercase();
    for marker in [
        "retry in ",
        "try again in ",
        "resets in ",
        "reset in ",
        "wait ",
    ] {
        if let Some(rest) = lower.split(marker).nth(1)
            && let Some(dur) = parse_human_duration_prefix(rest)
        {
            return Some(dur);
        }
    }
    None
}

fn parse_human_duration_prefix(input: &str) -> Option<Duration> {
    let mut total_secs: u64 = 0;
    let mut matched = false;
    let mut rest = input.trim_start();
    while !rest.is_empty() {
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len == 0 {
            break;
        }
        let num: u64 = rest[..digits_len].parse().ok()?;
        let after_num = rest[digits_len..].trim_start();
        let (unit_secs, consumed) = if let Some(r) = after_num.strip_prefix("hours") {
            (3600, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("hour") {
            (3600, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("hrs") {
            (3600, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("hr") {
            (3600, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix('h') {
            (3600, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("minutes") {
            (60, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("minute") {
            (60, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("mins") {
            (60, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("min") {
            (60, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("ms") {
            (1, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix('m') {
            (60, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("seconds") {
            (1, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("second") {
            (1, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("secs") {
            (1, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix("sec") {
            (1, after_num.len() - r.len())
        } else if let Some(r) = after_num.strip_prefix('s') {
            (1, after_num.len() - r.len())
        } else {
            break;
        };
        total_secs = total_secs.saturating_add(num.saturating_mul(unit_secs));
        matched = true;
        rest = after_num[consumed..].trim_start();
        if let Some(r) = rest.strip_prefix("and") {
            rest = r.trim_start();
        }
    }
    if matched && total_secs > 0 {
        Some(Duration::from_secs(total_secs.min(86_400)))
    } else {
        None
    }
}

impl ClientError {
    pub fn root_cause(&self) -> &Self {
        match self {
            Self::RequestFailed { source, .. }
            | Self::RequestContext { source, .. }
            | Self::RetryAfter { source, .. } => source.root_cause(),
            _ => self,
        }
    }

    /// Context rejection needs a smaller request, never a transport backoff.
    /// Managed HTTP failures wrap `Status`, so always inspect the root cause.
    pub fn is_context_limit(&self) -> bool {
        match self.root_cause() {
            Self::RequestTooLarge { .. } => true,
            Self::Status {
                code: 400 | 413 | 422,
                body,
            } => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
                    return false;
                };
                let error = value.get("error").unwrap_or(&value);
                let code = error.get("code").and_then(serde_json::Value::as_str);
                if matches!(
                    code,
                    Some("context_length_exceeded" | "context_window_exceeded" | "prompt_too_long")
                ) {
                    return true;
                }
                // DeepSeek reports only `invalid_request_error`; Anthropic uses
                // the same generic type with a specific prompt-length message.
                let message = error
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                (message.contains("maximum context length")
                    && (message.contains("requested") || message.contains("exceed")))
                    || message.contains("prompt is too long")
                    || message.contains("exceeds the context window")
            }
            _ => false,
        }
    }

    /// Account billing / balance / quota exhaustion (HTTP 402, or 403/429 whose
    /// body reports an exhausted balance/quota rather than a transient burst limit,
    /// or a streamed provider error indicating quota/balance exhaustion).
    /// Retrying the same key/endpoint cannot succeed; the user must top up, wait
    /// for a quota reset, or fail over to another subscription.
    pub fn is_billing_or_quota_exhausted(&self) -> bool {
        match self.root_cause() {
            Self::Status { code: 402, .. } => true,
            Self::Status {
                code: 403 | 429,
                body,
            } => body_indicates_quota_exhausted(body),
            Self::Parse(message) if message.starts_with("provider error [") => {
                body_indicates_quota_exhausted(message)
            }
            _ => false,
        }
    }

    /// Endpoint rate-limiting (HTTP 429 or in-stream rate-limit provider error).
    pub fn is_rate_limit(&self) -> bool {
        match self.root_cause() {
            Self::Status { code: 429, .. } => true,
            Self::Parse(message) if message.starts_with("provider error [") => {
                body_indicates_rate_limit(message)
            }
            _ => false,
        }
    }

    /// Authentication / credential rejection (HTTP 401 or local auth error).
    pub fn is_auth_failure(&self) -> bool {
        matches!(
            self.root_cause(),
            Self::Auth(_) | Self::Status { code: 401, .. }
        )
    }

    /// Whether this error should trigger automatic failover to another route in a
    /// configured subscription pool.
    pub fn failover_reason(&self) -> Option<FailoverReason> {
        if self.is_billing_or_quota_exhausted() {
            Some(FailoverReason::QuotaExhausted)
        } else if self.is_rate_limit() {
            Some(FailoverReason::RateLimited)
        } else if self.is_auth_failure() {
            Some(FailoverReason::AuthFailed)
        } else {
            None
        }
    }

    /// Best-effort cooldown duration extracted from `Retry-After` header or error payload.
    pub fn retry_after_hint(&self) -> Option<Duration> {
        match self {
            Self::RetryAfter { retry_after, .. } => Some(*retry_after),
            Self::RequestFailed { source, .. } | Self::RequestContext { source, .. } => {
                source.retry_after_hint()
            }
            Self::Status { body, .. } => parse_retry_after_from_body(body),
            Self::Parse(message) => parse_retry_after_from_body(message),
            _ => None,
        }
    }

    /// Network-class failure: the connection, the transport, or an upstream
    /// gateway broke — not the request itself.
    ///
    /// Unlike [`Self::is_retryable`], this ignores whether the provider has
    /// already spent its own retry budget or whether the request was submitted.
    /// It answers "is this a network problem?" for the agent's outer recovery,
    /// which decides on its own how to resume (replay a round that showed
    /// nothing, or continue an answer that was cut mid-way).
    ///
    /// Deliberately excluded: auth (401/403), invalid requests (400/404/422),
    /// rate limits / quota (429 — not a network problem, and an exhausted
    /// weekly quota would never recover by waiting), context-size rejections,
    /// and malformed payloads.
    pub fn is_network_failure(&self) -> bool {
        match self.root_cause() {
            Self::Http(e) => {
                !e.is_builder()
                    && !e.is_redirect()
                    && (e.is_timeout()
                        || e.is_connect()
                        || e.is_body()
                        || e.is_decode()
                        || e.is_request())
            }
            Self::Status { code, .. } => {
                matches!(code, 408 | 425 | 500 | 502 | 503 | 504 | 520..=524 | 529)
            }
            Self::StreamInterrupted(_) => true,
            Self::Parse(message) => message.contains("WebSocket send failed"),
            _ => false,
        }
    }

    pub fn failure_metrics(&self) -> Option<&FailureMetrics> {
        match self {
            Self::RequestFailed { metrics, .. } => Some(metrics),
            Self::RequestContext { source, .. } | Self::RetryAfter { source, .. } => {
                source.failure_metrics()
            }
            _ => None,
        }
    }

    /// Legacy/custom providers may return a raw transport error. Managed
    /// requests have already applied the provider's retry budget and are final.
    pub fn can_retry_round(&self) -> bool {
        match self {
            Self::RequestContext { source, .. } | Self::RetryAfter { source, .. } => {
                source.can_retry_round()
            }
            _ => matches!(self, Self::Http(error) if error.is_connect()),
        }
    }

    pub fn with_request_purpose(self, purpose: RequestPurpose) -> Self {
        Self::RequestContext {
            source: Box::new(self),
            purpose,
        }
    }

    pub fn failure_context(&self) -> Option<RequestFailureContext> {
        let Self::RequestContext { purpose, .. } = self else {
            return None;
        };
        let (http, status_code) = match self.root_cause() {
            Self::Http(e) => (
                Some(HttpFailureClassification {
                    builder: e.is_builder(),
                    redirect: e.is_redirect(),
                    request: e.is_request(),
                    timeout: e.is_timeout(),
                    connect: e.is_connect(),
                    body: e.is_body(),
                    decode: e.is_decode(),
                    status: e.is_status(),
                }),
                e.status().map(|status| status.as_u16()),
            ),
            Self::Status { code, .. } => (None, Some(*code)),
            _ => (None, None),
        };
        Some(RequestFailureContext {
            request_purpose: *purpose,
            metrics: self.failure_metrics().copied(),
            http,
            status_code,
        })
    }

    pub(crate) fn with_failure_metrics(self, metrics: FailureMetrics) -> Self {
        if let Self::RequestContext { source, purpose } = self {
            return source
                .with_failure_metrics(metrics)
                .with_request_purpose(purpose);
        }
        if matches!(
            self,
            Self::RequestTooLarge { .. } | Self::RequestFailed { .. }
        ) {
            self
        } else {
            Self::RequestFailed {
                source: Box::new(self),
                metrics,
            }
        }
    }

    /// Whether retrying this error once could succeed.
    ///
    /// **The decision must be deterministic**: putting a non-retryable error
    /// on the retry path wastes rounds at best and hangs forever at worst —
    /// 401 and quota exhaustion must be excluded from the wait path, or
    /// "wait for the network" becomes
    /// "wait forever". So this is an **allow-list**: only clearly transient
    /// failures pass; unrecognised ones are treated as non-retryable (fail
    /// fast is far better than hanging silently).
    pub fn is_retryable(&self) -> bool {
        match self {
            ClientError::Http(e) => {
                // Connect failure, read timeout, truncated body — all may be
                // transient. Builder errors (bad URL, illegal header) and
                // runaway redirects fail the same way no matter how often
                // you retry.
                e.is_timeout()
                    || e.is_connect()
                    || e.is_body()
                    || e.is_decode()
                    || (e.is_request() && !e.is_builder())
            }
            ClientError::Status { code, .. } => {
                if self.is_billing_or_quota_exhausted() {
                    return false;
                }
                // 429 rate limit, 5xx gateway jitter, Cloudflare 520-524, and
                // 529 overload are the classic transients. Other 4xx
                // (400/401/402/403/404/422) will fail the same way on resend.
                matches!(
                    code,
                    408 | 409 | 425 | 429 | 500 | 502 | 503 | 504 | 520..=524 | 529
                )
            }
            // The stream is already unparseable; resending the same request
            // is almost certainly still unparseable
            ClientError::Parse(_) => false,
            ClientError::StreamInterrupted(_) => false,
            ClientError::Auth(_) => false,
            // Stopped locally: the request never left, retrying the same
            // request will still be over the limit
            ClientError::RequestTooLarge { .. } => false,
            ClientError::RequestFailed { .. } => false,
            ClientError::RequestContext { source, .. } | ClientError::RetryAfter { source, .. } => {
                source.is_retryable()
            }
        }
    }
}

impl From<reqwest::Error> for ClientError {
    fn from(e: reqwest::Error) -> Self {
        ClientError::Http(e)
    }
}

/// Idle timeout for a streaming request.
///
/// **Do not set a timeout on the stream as a whole**: a long answer may last
/// minutes, and a total timeout would cut it in half. The real signal is
/// "how long since the last byte", so this is an idle timeout.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// Client for Anthropic-compatible protocols.
#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    auth_mode: AuthMode,
    /// Character cap on a single request body. `None` means unlimited.
    max_request_chars: Option<usize>,
    /// Max retries of a retryable failure. `0` means no retries.
    max_retries: u32,
    /// Optional tighter retry cap specifically for HTTP 429 when an outer
    /// subscription failover pool has healthy backups waiting.
    rate_limit_max_retries: Option<u32>,
    /// If set, HTTP 429 responses whose `Retry-After` exceeds this duration fail
    /// fast instead of sleeping, letting the subscription router switch immediately.
    fail_fast_retry_after: Option<Duration>,
    /// Delay between transient retries, unless the server supplies Retry-After.
    backoff_base: Duration,
    websocket: crate::websocket::Sessions,
    request_limits: crate::RequestLimits,
    /// Declarative custom HTTP headers attached to every request.
    custom_headers: Vec<(String, String)>,
    /// Optional header carrying the stable transport session ID for cache affinity,
    /// for gateways that route caches by such a header.
    session_affinity_header: Option<String>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("auth_mode", &self.auth_mode)
            .field("request_limits", &self.request_limits)
            .finish_non_exhaustive()
    }
}

/// Default retry count.
///
/// An explicit cap rather than "retry forever": a persistently failing
/// endpoint plus infinite retries looks like a task that neither ends nor
/// errors, which is much harder to diagnose than a straight failure.
const DEFAULT_MAX_RETRIES: u32 = 5;

/// Some gateways require a stable conversation ID for routing and caching.
/// Keep these headers scoped to that endpoint so other OpenAI-compatible APIs
/// never receive provider-specific metadata.
fn with_opencode_go_headers(
    builder: reqwest::RequestBuilder,
    base_url: &str,
    req: &ChatRequest,
) -> reqwest::RequestBuilder {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return builder;
    };
    if url.scheme() != "https"
        || url.host_str() != Some("opencode.ai")
        || !(url.path().starts_with("/zen/go/") || url.path().starts_with("/inference/go/"))
    {
        return builder;
    }
    let builder = builder.header("user-agent", concat!("modu/", env!("CARGO_PKG_VERSION")));
    if let Some(session) = req.responses_options.session_id.as_deref() {
        builder.header("x-opencode-session", session)
    } else {
        builder
    }
}

fn with_declarative_headers(
    mut builder: reqwest::RequestBuilder,
    custom_headers: &[(String, String)],
    session_affinity_header: Option<&str>,
    req: &ChatRequest,
) -> reqwest::RequestBuilder {
    for (k, v) in custom_headers {
        if !k.trim().is_empty() {
            builder = builder.header(k.as_str(), v.as_str());
        }
    }
    if let Some(header_name) = session_affinity_header.filter(|h| !h.trim().is_empty())
        && let Some(session) = req.responses_options.session_id.as_deref()
    {
        builder = builder.header(header_name, session);
    }
    builder
}

impl Client {
    /// Shared by all clients using the same endpoint and account. Configure
    /// consistently before issuing requests; conflicts fail without sending.
    pub fn with_request_limits(mut self, limits: crate::RequestLimits) -> Self {
        self.request_limits = limits;
        self
    }

    pub fn forget_session(&self, session_id: &str) {
        self.websocket.forget_session(session_id);
    }

    /// Route input only to an active opted-in native Responses WebSocket.
    pub async fn steer(
        &self,
        session_id: &str,
        input: &str,
    ) -> Result<crate::SteerResult, ClientError> {
        self.websocket.steer(session_id, input).await
    }

    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            // Deliberately no .timeout() (that covers the whole request and
            // would cut a long answer short). Use read_timeout instead — it
            // limits the gap between two reads, which is the "is the stream
            // still alive" signal itself.
            .read_timeout(STREAM_IDLE_TIMEOUT)
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_string(),
            api_key: api_key.into(),
            auth_mode: AuthMode::ApiKey,
            max_request_chars: None,
            max_retries: DEFAULT_MAX_RETRIES,
            rate_limit_max_retries: None,
            fail_fast_retry_after: None,
            backoff_base: Duration::from_secs(5),
            websocket: crate::websocket::Sessions::default(),
            request_limits: crate::RequestLimits::from_env(),
            custom_headers: Vec::new(),
            session_affinity_header: None,
        })
    }

    /// Attach declarative custom HTTP headers to every request.
    pub fn with_custom_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.custom_headers = headers;
        self
    }

    /// Configure a custom session-affinity header carrying `session_id`.
    pub fn with_session_affinity_header(mut self, header: Option<String>) -> Self {
        self.session_affinity_header = header.filter(|h| !h.trim().is_empty());
        self
    }

    /// Select the credential channel. Subscription credentials are loaded from
    /// the subscription cache only when a request is sent.
    pub fn with_auth_mode(mut self, mode: AuthMode) -> Self {
        self.auth_mode = mode;
        self
    }

    pub fn auth_mode(&self) -> AuthMode {
        self.auth_mode
    }

    /// Set the request-body character cap. `None` disables the guard.
    pub fn with_max_request_chars(mut self, limit: Option<usize>) -> Self {
        self.max_request_chars = limit;
        self
    }

    /// Set the max retries of a retryable failure. `0` disables retries.
    pub fn with_max_retries(mut self, n: u32) -> Self {
        self.max_retries = n;
        self
    }

    /// Cap HTTP 429 retries separately from network/5xx retries (used when a
    /// subscription failover pool has another healthy route ready).
    pub fn with_rate_limit_retries(mut self, n: Option<u32>) -> Self {
        self.rate_limit_max_retries = n;
        self
    }

    /// Fail fast on HTTP 429 if the server asks to wait longer than `max_wait`,
    /// so a subscription failover pool can switch immediately instead of sleeping.
    pub fn with_fail_fast_retry_after(mut self, max_wait: Option<Duration>) -> Self {
        self.fail_fast_retry_after = max_wait;
        self
    }

    pub fn max_retries(&self) -> u32 {
        self.max_retries
    }

    /// Delay between retries. Tests drop this to milliseconds to skip waiting.
    pub fn with_backoff_base(mut self, base: Duration) -> Self {
        self.backoff_base = base;
        self
    }

    /// Change WS capability cache policy (TTLs are capped at one hour). Zero
    /// disables that cache; changing values invalidates earlier decisions.
    pub fn with_websocket_negative_cache_ttls(
        mut self,
        unsupported: Duration,
        transient: Duration,
    ) -> Self {
        self.websocket
            .set_negative_cache_ttls(unsupported, transient);
        self
    }

    /// How long to wait before retry `attempt` (`attempt` starts at 1).
    ///
    /// Fixed 5-second default between retries. Retry-After takes precedence.
    fn backoff_for(&self, _attempt: u32) -> Duration {
        self.backoff_base
    }

    /// How long to wait before this retry.
    ///
    /// A dedicated function so this choice itself can be **asserted
    /// directly**: if we only tested `parse_retry_after`, swapping the loop
    /// to ignore it would not turn any test red (mutation testing caught
    /// this). Measuring with a real clock would wait a second, not worth it.
    fn wait_before_retry(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        // If the other side said when to come back, listen — `429` often
        // carries a `Retry-After` of seconds to minutes. Ignoring it and
        // slamming our own backoff table keeps burning quota, which is the
        // opposite of "you have already used too much"
        retry_after.unwrap_or_else(|| self.backoff_for(attempt))
    }

    pub fn max_request_chars(&self) -> Option<usize> {
        self.max_request_chars
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Fetch the models the currently authenticated ChatGPT account exposes
    /// to Codex. The catalog is account- and client-version-dependent, so it
    /// must not be replaced with a hardcoded model name.
    pub async fn list_codex_models(
        &self,
        client_version: &str,
    ) -> Result<Vec<CodexModel>, ClientError> {
        if self.auth_mode != AuthMode::CodexSubscription {
            return Err(ClientError::Auth(
                "Codex model discovery requires the Codex subscription auth channel".into(),
            ));
        }
        let credentials = auth::load_codex_credentials().map_err(ClientError::Auth)?;
        self.list_codex_models_with_credentials(client_version, &credentials)
            .await
    }

    async fn list_codex_models_with_credentials(
        &self,
        client_version: &str,
        credentials: &CodexCredentials,
    ) -> Result<Vec<CodexModel>, ClientError> {
        let version = client_version.trim();
        if version.is_empty() {
            return Err(ClientError::Parse(
                "Codex model discovery needs a client version".into(),
            ));
        }
        let url = format!("{}/models", self.base_url.trim_end_matches('/'));
        let mut request = self
            .http
            .get(url)
            .query(&[("client_version", version)])
            .timeout(Duration::from_secs(20))
            .header("accept", "application/json")
            .header("originator", "codex_cli_rs")
            .header(
                "authorization",
                format!("Bearer {}", credentials.access_token),
            );
        if let Some(account_id) = credentials.account_id.as_deref() {
            request = request.header("chatgpt-account-id", account_id);
        }
        let mut response = request.send().await?;
        if !response.status().is_success() {
            let code = response.status().as_u16();
            let body = read_error_body(response).await;
            return Err(ClientError::Status { code, body });
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len().saturating_add(chunk.len()) > MAX_CODEX_MODELS_BODY_BYTES {
                return Err(ClientError::Parse(format!(
                    "Codex model catalog is too large (over {} bytes)",
                    MAX_CODEX_MODELS_BODY_BYTES
                )));
            }
            body.extend_from_slice(&chunk);
        }
        parse_codex_models(&body)
    }

    /// Build the full endpoint.
    ///
    /// Most gateways' base_url has no version segment (`https://api.deepseek.com`),
    /// but plenty **already include** `/v1` (e.g. `https://gateway.example/v1`).
    /// Blindly appending produces `/v1/v1/...` and a 404 — that pit only
    /// shows up when switching endpoints, so we check for an existing version
    /// segment.
    fn endpoint(&self, suffix: &str) -> String {
        if self.base_url.ends_with("/v1") {
            format!("{}{suffix}", self.base_url)
        } else {
            format!("{}/v1{suffix}", self.base_url)
        }
    }

    fn responses_endpoint(&self) -> String {
        if self.base_url.ends_with("/responses") {
            return self.base_url.clone();
        }
        if self.base_url.ends_with("/v1") {
            format!("{}/responses", self.base_url.trim_end_matches('/'))
        } else if self.base_url.contains("api.openai.com") {
            format!("{}/v1/responses", self.base_url.trim_end_matches('/'))
        } else {
            format!("{}/responses", self.base_url.trim_end_matches('/'))
        }
    }

    /// Start a streaming request and return a normalized event stream.
    ///
    /// The two protocols split here: URL, auth headers, body, and parser all
    /// differ, but the outside only sees one `StreamEvent` stream.
    pub async fn stream(
        &self,
        req: &ChatRequest,
        protocol: Protocol,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<StreamEvent, ClientError>> + Send>>, ClientError>
    {
        let started = std::time::Instant::now();
        let mut failure_metrics = FailureMetrics {
            transport: "unknown",
            ..Default::default()
        };
        let credentials =
            if self.auth_mode == AuthMode::CodexSubscription {
                Some(auth::load_codex_credentials().map_err(|error| {
                    ClientError::Auth(error).with_failure_metrics(failure_metrics)
                })?)
            } else {
                None
            };
        let account = credentials.as_ref().and_then(|c| c.account_id.as_deref());
        let identity = if account.is_some() {
            ""
        } else {
            credentials
                .as_ref()
                .map(|c| c.access_token.as_str())
                .unwrap_or(&self.api_key)
        };
        let scheduler =
            crate::scheduler::shared(&self.base_url, identity, account, self.request_limits)
                .map_err(|error| error.with_failure_metrics(failure_metrics))?;
        let queue_started = std::time::Instant::now();
        let permit = scheduler.acquire_lane(req.lane).await;
        let queue_wait_ms = duration_ms(queue_started.elapsed());
        failure_metrics.queue_wait_ms = queue_wait_ms;
        let mut pacing_wait = Duration::ZERO;
        let stream = self
            .stream_admitted(
                req,
                protocol,
                credentials.as_ref(),
                &scheduler,
                &mut pacing_wait,
                &mut failure_metrics,
            )
            .await;
        failure_metrics.pacing_wait_ms += duration_ms(pacing_wait);
        failure_metrics.elapsed_ms = duration_ms(started.elapsed());
        let stream = stream.map_err(|error| error.with_failure_metrics(failure_metrics))?;
        let metrics = StreamEvent::AdmissionMetrics {
            queue_wait_ms,
            pacing_wait_ms: failure_metrics.pacing_wait_ms,
        };
        failure_metrics.stage = RequestStage::Stream;
        failure_metrics.submitted = true;
        let stream = stream.map(move |event| {
            match &event {
                Ok(StreamEvent::AdmissionMetrics {
                    queue_wait_ms,
                    pacing_wait_ms,
                }) => {
                    failure_metrics.queue_wait_ms += queue_wait_ms;
                    failure_metrics.pacing_wait_ms += pacing_wait_ms;
                }
                Ok(StreamEvent::RequestMetrics {
                    transport,
                    request_bytes,
                    request_chars,
                    retries,
                    ..
                }) => {
                    failure_metrics.transport = transport;
                    failure_metrics.request_bytes = Some(*request_bytes);
                    failure_metrics.request_chars = Some(*request_chars);
                    failure_metrics.attempts += retries.saturating_sub(failure_metrics.retries);
                    failure_metrics.retries = *retries;
                }
                _ => {}
            }
            event.map_err(|error| {
                failure_metrics.elapsed_ms = duration_ms(started.elapsed());
                error.with_failure_metrics(failure_metrics)
            })
        });
        let stream = Box::pin(futures::stream::once(async move { Ok(metrics) }).chain(stream));
        Ok(crate::scheduler::hold(stream, permit, scheduler))
    }

    async fn stream_admitted(
        &self,
        req: &ChatRequest,
        protocol: Protocol,
        credentials: Option<&CodexCredentials>,
        scheduler: &Arc<crate::scheduler::Scheduler>,
        pacing_wait: &mut Duration,
        failure_metrics: &mut FailureMetrics,
    ) -> Result<crate::EventStream, ClientError> {
        let started = std::time::Instant::now();
        failure_metrics.stage = RequestStage::Prepare;
        if protocol == Protocol::Responses
            && req.responses_options.transport == crate::ResponsesTransport::WebSocket
            && req.responses_options.session_id.is_some()
        {
            // Only connection/handshake failure can fall back. A transmitted
            // request may already be running and must never be silently replayed.
            let token = credentials
                .as_ref()
                .map(|c| c.access_token.as_str())
                .unwrap_or(&self.api_key);
            if let Some(stream) = self
                .websocket
                .stream_measured(
                    req,
                    &self.responses_endpoint(),
                    token,
                    credentials.as_ref().and_then(|c| c.account_id.as_deref()),
                    self.auth_mode == AuthMode::CodexSubscription,
                    self.max_request_chars,
                    scheduler,
                    failure_metrics,
                )
                .await?
            {
                return Ok(stream);
            }
        }
        failure_metrics.transport = "sse";
        failure_metrics.stage = RequestStage::Prepare;
        let url = match protocol {
            Protocol::Anthropic => self.endpoint("/messages"),
            Protocol::OpenAi => self.endpoint("/chat/completions"),
            Protocol::Responses => self.responses_endpoint(),
        };
        let is_anthropic = protocol == Protocol::Anthropic;

        // 编码分两步：先**数一遍**长度（一个字节都不落地），再在真正发送时
        // 流式写出去。两个理由写在 `body` 模块的头注释里——简言之：一份完整的
        // 字节体在"上传完 + 收到响应头"之前都得活着，100 个回合并发时那就是
        // 367 MB；而 HTTP 本来允许边算边发。
        //
        // 长度必须提前知道：本地假后端和真机探针都靠 `content-length` 读请求体，
        // 退化成 chunked 会把测试和探针一起打坏。
        // body 流必须 `'static`（`reqwest::Body::wrap_stream`），所以它得**拥有**
        // 请求。这里包一层 `Arc` 而不是深拷：`ChatRequest.messages` 是共享的
        // （见那里的注释——整份克隆实测 5.3 MB，100 并发就是 528 MB，
        // 比它想省掉的请求体还多）。
        let shared = Arc::new(req.clone());
        let (body_len, body) = match protocol {
            Protocol::Anthropic => {
                let len = body::count_body(&anthropic::AnthropicView::new(req))?;
                let make: BodyFactory = {
                    let shared = Arc::clone(&shared);
                    Box::new(move || {
                        let shared = Arc::clone(&shared);
                        Box::pin(body::stream_body(len.bytes, move |w| {
                            anthropic::AnthropicView::new(&shared).write_to(w)
                        }))
                    })
                };
                (len, make)
            }
            Protocol::OpenAi => {
                let len = body::count_body(&openai::OpenAiView::new(req))?;
                let make: BodyFactory = {
                    let shared = Arc::clone(&shared);
                    Box::new(move || {
                        let shared = Arc::clone(&shared);
                        Box::pin(body::stream_body(len.bytes, move |w| {
                            openai::OpenAiView::new(&shared).write_to(w)
                        }))
                    })
                };
                (len, make)
            }
            Protocol::Responses => {
                let len = body::count_body(&responses::to_wire(req))?;
                let make: BodyFactory = {
                    let shared = Arc::clone(&shared);
                    Box::new(move || {
                        let shared = Arc::clone(&shared);
                        Box::pin(body::stream_body(len.bytes, move |w| {
                            serde_json::to_writer(w, &responses::to_wire(&shared))
                        }))
                    })
                };
                (len, make)
            }
        };

        // Count **characters**, not bytes — the cap is given in characters,
        // and matching units avoids "a legal request is judged over limit".
        // Chinese UTF-8 is about 1.16–1.25 bytes/character; mixing units
        // would let a fully legal Chinese request be stopped by a byte guard.
        if let Some(limit) = self.max_request_chars
            && body_len.chars > limit
        {
            return Err(ClientError::RequestTooLarge {
                chars: body_len.chars,
                limit,
            });
        }

        failure_metrics.request_bytes = Some(body_len.bytes);
        failure_metrics.request_chars = Some(body_len.chars);

        // Connect failures, connection resets before response, and explicit
        // transient statuses can be retried. A timeout while awaiting headers
        // can mean generation is already running, even without visible output.
        let mut attempt: u32 = 0;
        let resp = loop {
            *pacing_wait += scheduler.start_measured().await;
            failure_metrics.attempts += 1;
            failure_metrics.retries = attempt;
            failure_metrics.stage = RequestStage::Connect;
            failure_metrics.submitted = false;
            let builder = self
                .http
                .post(&url)
                .header("content-type", "application/json")
                .header("content-length", body_len.bytes)
                // 每个重试都要一条**新**的 body：流是一次性的，上一次的已经被
                // HTTP 层消费掉了。重新流一遍的代价是再序列化一次（wire 树本身
                // 是 `Arc`，重试不重新组装），换来的是不再有一份 3.6 MB 的
                // 字节体压在整个上传窗口上。
                .body(reqwest::Body::wrap_stream(body()));

            let builder = if protocol == Protocol::Responses {
                builder.header("accept", "text/event-stream")
            } else {
                builder
            };
            let builder = with_opencode_go_headers(builder, &self.base_url, req);
            let builder = with_declarative_headers(
                builder,
                &self.custom_headers,
                self.session_affinity_header.as_deref(),
                req,
            );

            let builder = if is_anthropic {
                let b = builder
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01");
                // Without this header the 1-hour tier **silently degrades**
                // to 5 minutes — no error, just a wasted configuration.
                // The symptom only shows up as "on long tasks the cache still
                // dies every 5 minutes", so we attach it from the policy
                // rather than leaving the caller to remember.
                if req.cache.needs_extended_ttl_beta() {
                    b.header("anthropic-beta", anthropic::CACHE_TTL_BETA)
                } else {
                    b
                }
            } else if self.auth_mode == AuthMode::CodexSubscription {
                // Keep the admitted account identity stable throughout retries.
                // Fresh login credentials are picked up on the next stream.
                let credentials =
                    credentials.expect("subscription credentials loaded at admission");
                let builder = builder
                    .header(
                        "authorization",
                        format!("Bearer {}", credentials.access_token),
                    )
                    .header("originator", "codex_cli_rs");
                if let Some(account_id) = credentials.account_id.as_deref() {
                    builder.header("chatgpt-account-id", account_id)
                } else {
                    builder
                }
            } else {
                // Prefix cache on OpenAI-compatible endpoints is automatic;
                // there are no breakpoints and no beta header to send
                builder.header("authorization", format!("Bearer {}", self.api_key))
            };

            let (failure, retry_after, reset_before_response) = match builder.send().await {
                Ok(r) if r.status().is_success() => break r,
                Ok(r) => {
                    failure_metrics.stage = RequestStage::Response;
                    let code = r.status().as_u16();
                    // Take Retry-After before consuming the body — once the
                    // body is read, the headers are gone with it. Do not cool
                    // down the shared scheduler yet: quota exhaustion and
                    // fail-fast 429s must not poison sibling requests or
                    // double-penalize retryable responses.
                    let retry_after = parse_retry_after(r.headers());
                    let body = read_error_body(r).await;
                    (ClientError::Status { code, body }, retry_after, false)
                }
                Err(e) => {
                    // A reset while sending has no response or streamed tool
                    // events. Retrying may duplicate a billed generation, but
                    // cannot repeat a tool execution in this agent. Keep the
                    // timeout case excluded: a silent generation may still be
                    // running after the read timer fires.
                    let reset_before_response =
                        e.is_request() && !e.is_builder() && !e.is_timeout();
                    if !e.is_connect() {
                        failure_metrics.stage = RequestStage::Send;
                    }
                    failure_metrics.submitted = !e.is_connect() && !e.is_builder();
                    (ClientError::Http(e), None, reset_before_response)
                }
            };

            let retryable =
                failure.is_retryable() && (!failure_metrics.submitted || reset_before_response);
            let is_429 = matches!(failure.root_cause(), ClientError::Status { code: 429, .. });
            let effective_max_retries = if is_429 {
                self.rate_limit_max_retries
                    .map(|cap| cap.min(self.max_retries))
                    .unwrap_or(self.max_retries)
            } else {
                self.max_retries
            };
            let fail_fast_429 = is_429
                && self
                    .fail_fast_retry_after
                    .is_some_and(|max_wait| retry_after.is_some_and(|wait| wait > max_wait));
            if retryable && !fail_fast_429 {
                scheduler.cool_down(crate::scheduler::jitter(
                    self.wait_before_retry(attempt + 1, retry_after),
                ));
            }
            if !retryable || fail_fast_429 || attempt >= effective_max_retries {
                return Err(match retry_after {
                    Some(delay) => ClientError::RetryAfter {
                        source: Box::new(failure),
                        retry_after: delay,
                    },
                    None => failure,
                });
            }
            attempt += 1;
            // If the other side said when to come back, listen. `429` often
            // carries a `Retry-After` of seconds to minutes; ignoring it and
            // slamming our own backoff table keeps burning quota — which is
            // the opposite of "you have already used too much"
            let wait = self.wait_before_retry(attempt, retry_after);
            // 全屏 TUI 接管诊断时写入对话历史，禁止 stderr 绕过渲染器污染输入框。
            crate::diagnostics::emit(format!(
                "[retry {attempt}/{}, waiting {:.0}s{}] {failure}",
                self.max_retries,
                wait.as_secs_f64(),
                if retry_after.is_some() {
                    ", server-requested"
                } else {
                    ""
                }
            ));
            // Shared scheduler applies cooldown before the next attempt.
            let backoff_started = std::time::Instant::now();
            tokio::time::sleep(crate::scheduler::jitter(wait)).await;
            *pacing_wait += backoff_started.elapsed();
        };

        let headers_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;

        // Byte stream → (incremental UTF-8 decode) → (incremental SSE parse)
        // → event stream. Both buffers are required: the first keeps
        // multi-byte characters from being split, the second keeps an event
        // from being split by a TCP segment.
        // 看到终止标记了没有。放在 `Arc<AtomicBool>` 里而不是 scan 的状态里，
        // 是因为"流结束"这件事发生在 scan **之外**——body 读完时不会再有 chunk
        // 经过那个闭包，收尾只能靠链在后面的那一段。
        let saw_end = Arc::new(AtomicBool::new(false));

        let stream: Pin<Box<dyn Stream<Item = Result<StreamEvent, ClientError>> + Send>> =
            if is_anthropic {
                let end_flag = Arc::clone(&saw_end);
                Box::pin(
                    resp.bytes_stream()
                        .scan(
                            (Utf8Buffer::new(), SseParser::new(), end_flag),
                            |(buf, parser, end_flag), chunk| {
                                let mut out: Vec<Result<StreamEvent, ClientError>> = Vec::new();
                                match chunk {
                                    Ok(bytes) => {
                                        let text = buf.push(&bytes);
                                        for data in parser.push(&text) {
                                            push_parsed(&data, &mut out);
                                        }
                                    }
                                    Err(e) => out.push(Err(ClientError::Http(e))),
                                }
                                note_terminal(&out, end_flag);
                                futures::future::ready(Some(out))
                            },
                        )
                        .flat_map(futures::stream::iter)
                        .chain(incomplete_tail(saw_end)),
                )
            } else if protocol == Protocol::OpenAi {
                let end_flag = Arc::clone(&saw_end);
                Box::pin(
                    resp.bytes_stream()
                        .scan(
                            (
                                Utf8Buffer::new(),
                                SseParser::new(),
                                openai::StreamParser::new(),
                                end_flag,
                            ),
                            |(buf, parser, oai, end_flag), chunk| {
                                let mut out: Vec<Result<StreamEvent, ClientError>> = Vec::new();
                                match chunk {
                                    Ok(bytes) => {
                                        let text = buf.push(&bytes);
                                        for data in parser.push(&text) {
                                            match oai.parse(&data) {
                                                Ok(evs) => out.extend(evs.into_iter().map(Ok)),
                                                Err(e) => {
                                                    out.push(Err(ClientError::Parse(e.to_string())))
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => out.push(Err(ClientError::Http(e))),
                                }
                                note_terminal(&out, end_flag);
                                futures::future::ready(Some(out))
                            },
                        )
                        .flat_map(futures::stream::iter)
                        .chain(incomplete_tail(saw_end)),
                )
            } else {
                let end_flag = Arc::clone(&saw_end);
                Box::pin(
                    resp.bytes_stream()
                        .scan(
                            (
                                Utf8Buffer::new(),
                                SseParser::new(),
                                responses::StreamParser::new(),
                                end_flag,
                            ),
                            |(buf, parser, responses, end_flag), chunk| {
                                let mut out: Vec<Result<StreamEvent, ClientError>> = Vec::new();
                                match chunk {
                                    Ok(bytes) => {
                                        let text = buf.push(&bytes);
                                        for data in parser.push(&text) {
                                            match responses.parse(&data) {
                                                Ok(evs) => out.extend(evs.into_iter().map(Ok)),
                                                Err(e) => {
                                                    out.push(Err(ClientError::Parse(e.to_string())))
                                                }
                                            }
                                        }
                                    }
                                    Err(e) => out.push(Err(ClientError::Http(e))),
                                }
                                note_terminal(&out, end_flag);
                                futures::future::ready(Some(out))
                            },
                        )
                        .flat_map(futures::stream::iter)
                        .chain(incomplete_tail(saw_end)),
                )
            };

        let metrics = StreamEvent::RequestMetrics {
            transport: "sse",
            request_bytes: body_len.bytes,
            request_chars: body_len.chars,
            retries: attempt,
            headers_ms,
        };
        Ok(Box::pin(
            futures::stream::once(async move { Ok(metrics) }).chain(stream),
        ))
    }
}

pub(crate) fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

/// 记下"这一批里有终止事件"。
///
/// 只看 `Ok`：一次解析失败说明不出"收完了"。
fn note_terminal(events: &[Result<StreamEvent, ClientError>], flag: &AtomicBool) {
    if events
        .iter()
        .any(|e| matches!(e, Ok(StreamEvent::Done { .. })))
    {
        flag.store(true, Ordering::Relaxed);
    }
}

/// 流收尾：没看到终止标记，就补一个"断了"的信号。
///
/// 这是**唯一**能区分"模型说完了"和"连接在半路断了"的地方——两者的字节流
/// 长得一模一样。补出来的事件顶着 `Done` 走同一条路，上层不需要多一个分支。
fn incomplete_tail(
    saw_end: Arc<AtomicBool>,
) -> impl Stream<Item = Result<StreamEvent, ClientError>> + Send + 'static {
    futures::stream::once(async move {
        (!saw_end.load(Ordering::Relaxed)).then(|| {
            Ok(StreamEvent::Done {
                stop_reason: Some(STOP_STREAM_INCOMPLETE.to_string()),
            })
        })
    })
    .flat_map(futures::stream::iter)
}

/// Parse one data line and push into the output. Unknown event types are
/// skipped silently.
fn push_parsed(data: &str, out: &mut Vec<Result<StreamEvent, ClientError>>) {
    match anthropic::parse_event(data) {
        Ok(Some(ev)) => out.push(Ok(ev)),
        Ok(None) => {}
        Err(e) => out.push(Err(ClientError::Parse(e.to_string()))),
    }
}

/// Read an error response body, **bounded**.
///
/// This used to be `r.text().await` — unbounded. An error body is among the
/// least trustworthy inputs: it may be a whole HTML page, or **deliberately**
/// several GB to OOM you. A normal error message is a few hundred bytes;
/// extra bytes carry no information.
///
/// Same stance as the bounded read in `exec.rs`.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// Keep the response bounded before deserializing it. The real catalog is a
/// small JSON document, and an unexpectedly huge successful response should
/// not become an allocation vector.
const MAX_CODEX_MODELS_BODY_BYTES: usize = 4 * 1024 * 1024;

fn parse_codex_models(body: &[u8]) -> Result<Vec<CodexModel>, ClientError> {
    if body.len() > MAX_CODEX_MODELS_BODY_BYTES {
        return Err(ClientError::Parse(format!(
            "Codex model catalog is too large ({} bytes)",
            body.len()
        )));
    }
    let payload: CodexModelsResponse = serde_json::from_slice(body).map_err(|error| {
        ClientError::Parse(format!("failed to decode Codex model catalog: {error}"))
    })?;
    let mut models: Vec<CodexModel> = payload
        .models
        .into_iter()
        .filter(|model| {
            !model.slug.trim().is_empty()
                && model.supported_in_api
                && model.visibility.trim().eq_ignore_ascii_case("list")
        })
        .collect();
    models.sort_by_key(|model| model.priority);
    Ok(models)
}

/// 流在**结束标记之前**就断了（OpenAI 的 `[DONE]`、Anthropic 的 `message_stop`）。
///
/// 由 [`Client::stream`] 在 body 提前结束时合成出来，顶着 `Done` 的 `stop_reason`
/// 走同一条路，好让上层只需要认一个信号：**这次回答收完了没有**。
///
/// 为什么非要合成一个：`bytes_stream` 一结束，流就结束——被掐断和"模型说完了"
/// 在上层看起来完全一样。半句话会被当成最终答案存进会话，回合结束，屏幕上一个
/// 转着的空会话。真事故见 `docs/qa/session-truncation-2026-09-20/`。
pub const STOP_STREAM_INCOMPLETE: &str = "stream_incomplete";

// 流的两种坏法，以及它们各自的信号：
//
// - **断了**（连接被掐、网关重启）：字节流**结束**，但没有终止标记——
//   [`STOP_STREAM_INCOMPLETE`] 就是给这种情形合成的。
// - **停了**（连接还开着，但不再送数据）：由 reqwest 的
//   [`STREAM_IDLE_TIMEOUT`]（180 秒没有新字节）变成一条普通的传输错误
//   （[`ClientError::Http`]）。**别再自己加一道看门狗**：两道超时只会互相打架，
//   而且 reqwest 那道数的是**字节**，比"数事件"更准（Anthropic 的心跳是注释行，
//   本来就被丢掉，不算数据）。
//
// 两种在驱动器那里汇成同一条恢复路径：吐过东西就接着写，什么都没吐就整轮重发。

async fn read_error_body(mut resp: reqwest::Response) -> String {
    let mut out: Vec<u8> = Vec::new();
    while out.len() < MAX_ERROR_BODY_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let take = (MAX_ERROR_BODY_BYTES - out.len()).min(chunk.len());
                out.extend_from_slice(&chunk[..take]);
            }
            // Give up if we cannot read: this is already an error path and
            // must not throw another error
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse `Retry-After`.
///
/// Only the **delta-seconds** form (`Retry-After: 30`). The HTTP-date form
/// is rare, and parsing it means timezones and date formats — if we cannot
/// recognise it, treat it as absent and fall back to our own backoff table,
/// which is the safe default.
///
/// Honor both seconds and HTTP dates. Waiting remains cancellable.
pub(crate) fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    httpdate::parse_http_date(raw)
        .ok()?
        .duration_since(std::time::SystemTime::now())
        .ok()
}

#[cfg(test)]
mod request_context_tests {
    use super::*;

    #[test]
    fn request_context_is_transparent_and_allowlists_unknown_measurements() {
        let errors = vec![
            ClientError::Status {
                code: 503,
                body: "PRIVATE_BODY".into(),
            },
            ClientError::Auth("PRIVATE_CREDENTIAL".into()),
            ClientError::Parse("PRIVATE_CAUSE".into()),
            ClientError::StreamInterrupted("PRIVATE_STREAM".into()),
            ClientError::RequestTooLarge { chars: 2, limit: 1 },
            ClientError::RequestFailed {
                source: Box::new(ClientError::Status {
                    code: 503,
                    body: "PRIVATE_BODY".into(),
                }),
                metrics: FailureMetrics {
                    transport: "PRIVATE_TRANSPORT",
                    stage: RequestStage::Send,
                    attempts: 3,
                    retries: 2,
                    submitted: true,
                    ..Default::default()
                },
            },
        ];
        for error in errors {
            let display = error.to_string();
            let root = error.root_cause().to_string();
            let retry = error.is_retryable();
            let round = error.can_retry_round();
            let limit = error.is_context_limit();
            let metrics = error.failure_metrics().copied();
            assert!(error.failure_context().is_none());
            let wrapped = error.with_request_purpose(RequestPurpose::Summary);
            assert_eq!(wrapped.to_string(), display);
            assert_eq!(wrapped.root_cause().to_string(), root);
            assert_eq!(
                std::error::Error::source(&wrapped).unwrap().to_string(),
                display
            );
            assert_eq!(wrapped.is_retryable(), retry);
            assert_eq!(wrapped.can_retry_round(), round);
            assert_eq!(wrapped.is_context_limit(), limit);
            assert_eq!(wrapped.failure_metrics().copied(), metrics);
            let safe = serde_json::to_value(wrapped.failure_context()).unwrap();
            assert_eq!(safe["request_purpose"], "summary");
            assert!(!safe.to_string().contains("PRIVATE_"));
            assert!(safe["metrics"]["transport"].is_null());
            if metrics.is_none() {
                assert!(safe["metrics"].is_null());
            } else {
                assert_eq!(safe["metrics"]["attempts"], 3);
            }
        }
    }

    #[tokio::test]
    async fn request_context_preserves_real_http_decode_and_connect_classification() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\nshort")
                .await
                .unwrap();
        });
        let http = reqwest::Client::new()
            .get(format!("http://{address}/PRIVATE_PATH?token=PRIVATE_KEY"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap_err();
        server.await.unwrap();
        let original_decode = http.is_decode();
        let original_body = http.is_body();
        let error = ClientError::Http(http);
        let display = error.to_string();
        let retry = error.is_retryable();
        let wrapped = error
            .with_failure_metrics(FailureMetrics {
                transport: "sse",
                stage: RequestStage::Stream,
                submitted: true,
                attempts: 1,
                ..Default::default()
            })
            .with_request_purpose(RequestPurpose::Review);
        assert_eq!(wrapped.to_string(), display);
        assert!(!wrapped.can_retry_round());
        assert!(retry);
        assert!(!wrapped.is_retryable()); // managed retry budget is still final
        let safe = serde_json::to_value(wrapped.failure_context()).unwrap();
        assert_eq!(safe["http"]["decode"], original_decode);
        assert_eq!(safe["http"]["body"], original_body);
        assert_eq!(safe["metrics"]["stage"], "stream");
        assert!(safe["status_code"].is_null()); // a 200 response is not an error status
        assert!(!safe.to_string().contains("PRIVATE_"));

        // A raw legacy connect failure stays retryable; wrapping never grants
        // managed failures another outer budget.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap()
            .get(format!("http://{address}"))
            .send()
            .await
            .unwrap_err();
        assert!(http.is_connect());
        let wrapped = ClientError::Http(http).with_request_purpose(RequestPurpose::Execute);
        assert!(wrapped.can_retry_round());
        assert!(wrapped.is_retryable());
        assert!(wrapped.failure_context().unwrap().http.unwrap().connect);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type UpgradeServer = (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    );

    async fn upgrade_rejecting_server(upgrade_status: u16) -> UpgradeServer {
        upgrade_rejecting_server_with_delay(upgrade_status, Duration::ZERO).await
    }

    async fn upgrade_rejecting_server_with_delay(
        upgrade_status: u16,
        delay: Duration,
    ) -> UpgradeServer {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let upgrades = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let posts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counts = (upgrades.clone(), posts.clone());
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(end) = headers_end(&request)
                        && request.len() >= end + declared_length(&request)
                    {
                        break;
                    }
                }
                let (status, body) = if request.starts_with(b"GET ") {
                    counts.0.fetch_add(1, Ordering::SeqCst);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    (upgrade_status, "upgrade rejected")
                } else {
                    counts.1.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r1\",\"output\":[]}}\n\n",
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        (url, upgrades, posts, server)
    }

    async fn consume_responses(client: &Client) {
        let mut req = sample_request();
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some("negative-cache-test".into());
        let events = client
            .stream(&req, Protocol::Responses)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(events.iter().any(|event| matches!(event, StreamEvent::Done { stop_reason } if stop_reason.as_deref() != Some(STOP_STREAM_INCOMPLETE))));
    }

    #[tokio::test]
    async fn unsupported_websocket_is_probed_once_across_ten_rounds_and_clients() {
        for status in [200, 426] {
            let (url, upgrades, posts, server) = upgrade_rejecting_server(status).await;
            for _ in 0..10 {
                let client = Client::new(&url, "negative-account").unwrap();
                consume_responses(&client).await;
            }
            server.abort();
            assert_eq!(posts.load(Ordering::SeqCst), 10);
            assert_eq!(upgrades.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn websocket_negative_cache_local_latency_comparison() {
        let mut disabled_ms = Vec::new();
        let mut enabled_ms = Vec::new();
        for trial in 0..5 {
            let (url, upgrades, posts, server) =
                upgrade_rejecting_server_with_delay(426, Duration::from_millis(20)).await;
            let enabled = Client::new(&url, "latency-fixture").unwrap();
            let disabled = enabled
                .clone()
                .with_websocket_negative_cache_ttls(Duration::ZERO, Duration::ZERO);
            for cache_enabled in if trial % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let started = std::time::Instant::now();
                for _ in 0..10 {
                    consume_responses(if cache_enabled { &enabled } else { &disabled }).await;
                }
                let samples = if cache_enabled {
                    &mut enabled_ms
                } else {
                    &mut disabled_ms
                };
                samples.push(duration_ms(started.elapsed()));
            }
            assert_eq!(upgrades.load(Ordering::SeqCst), 11);
            assert_eq!(posts.load(Ordering::SeqCst), 20);
            server.abort();
        }
        // Raw local measurements, not a claim about model or whole-task latency.
        eprintln!(
            "WS_LOCAL_AB delay_ms=20 rounds=10 trials=5 disabled_ms={disabled_ms:?} enabled_ms={enabled_ms:?}"
        );
    }

    #[tokio::test]
    async fn websocket_negative_cache_expires_and_isolates_configuration_and_accounts() {
        let (url, upgrades, posts, server) = upgrade_rejecting_server(426).await;
        let client = Client::new(&url, "account-a")
            .unwrap()
            .with_websocket_negative_cache_ttls(
                Duration::from_millis(50),
                Duration::from_millis(20),
            );
        consume_responses(&client).await;
        consume_responses(&client).await;
        assert_eq!(upgrades.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(60)).await;
        consume_responses(&client).await;
        assert_eq!(
            upgrades.load(Ordering::SeqCst),
            2,
            "expired capabilities must be probed again"
        );
        consume_responses(
            &client
                .clone()
                .with_websocket_negative_cache_ttls(Duration::ZERO, Duration::ZERO),
        )
        .await;
        consume_responses(&Client::new(&url, "account-b").unwrap()).await;
        consume_responses(&Client::new(format!("{url}/another-endpoint"), "account-a").unwrap())
            .await;
        assert_eq!(upgrades.load(Ordering::SeqCst), 5);
        assert_eq!(posts.load(Ordering::SeqCst), 6);
        server.abort();
    }

    #[tokio::test]
    async fn transient_upgrade_failures_use_short_negative_cache_and_auth_does_not_fallback() {
        let (url, upgrades, _, server) = upgrade_rejecting_server(502).await;
        let client = Client::new(&url, "transient-account")
            .unwrap()
            .with_websocket_negative_cache_ttls(Duration::from_secs(5), Duration::from_millis(40));
        consume_responses(&client).await;
        consume_responses(&client).await;
        assert_eq!(upgrades.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(50)).await;
        consume_responses(&client).await;
        assert_eq!(upgrades.load(Ordering::SeqCst), 2);
        server.abort();

        let (url, upgrades, posts, server) = upgrade_rejecting_server(401).await;
        let client = Client::new(url, "unauthorized").unwrap();
        let mut req = sample_request();
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some("auth".into());
        let error = client
            .stream(&req, Protocol::Responses)
            .await
            .err()
            .unwrap();
        assert!(matches!(
            error.root_cause(),
            ClientError::Status { code: 401, .. }
        ));
        let metrics = error.failure_metrics().unwrap();
        assert_eq!(metrics.stage, RequestStage::Handshake);
        assert_eq!(metrics.attempts, 1);
        assert_eq!(metrics.handshake_attempts, 1);
        assert!(!metrics.submitted);
        assert!(!error.can_retry_round());
        assert_eq!(upgrades.load(Ordering::SeqCst), 1);
        assert_eq!(posts.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn exhausted_failures_retain_queue_pacing_and_retry_metrics() {
        let (url, seen) = scripted_server(vec![(200, OK_SSE), (503, "busy"), (503, "busy")]).await;
        let limits = crate::RequestLimits {
            max_concurrent: 1,
            requests_per_minute: None,
        };
        let client = Client::new(&url, "failure-metrics")
            .unwrap()
            .with_request_limits(limits)
            .with_max_retries(1)
            .with_backoff_base(Duration::from_millis(1));
        let req = sample_request();
        let first = client.stream(&req, Protocol::Anthropic).await.unwrap();
        let mut waiting = Box::pin(client.stream(&req, Protocol::OpenAi));
        assert!(futures::poll!(&mut waiting).is_pending());
        tokio::time::sleep(Duration::from_millis(35)).await;
        let scheduler = crate::scheduler::shared(&url, "failure-metrics", None, limits).unwrap();
        scheduler.cool_down(Duration::from_millis(35));
        drop(first);
        let error = waiting.await.err().unwrap();
        let metrics = error.failure_metrics().unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 3);
        assert_eq!(metrics.attempts, 2);
        assert_eq!(metrics.retries, 1);
        assert_eq!(metrics.stage, RequestStage::Response);
        assert!(metrics.queue_wait_ms >= 30, "{metrics:?}");
        assert!(metrics.pacing_wait_ms >= 30, "{metrics:?}");
        assert!(metrics.request_bytes.unwrap() > 0);
        assert!(metrics.elapsed_ms >= metrics.queue_wait_ms + metrics.pacing_wait_ms);
        assert!(!error.can_retry_round());
        assert!(
            !error.is_retryable(),
            "outer layers must not reset an exhausted budget"
        );
        assert!(matches!(
            error.root_cause(),
            ClientError::Status { code: 503, .. }
        ));
    }

    #[tokio::test]
    async fn transient_http_error_is_reported_only_after_five_retries() {
        let (url, seen) = scripted_server(vec![(503, "busy"); 6]).await;
        let client = retrying_client(url, 5);
        let error = client
            .stream(&sample_request(), Protocol::Anthropic)
            .await
            .err()
            .unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 6);
        let metrics = error.failure_metrics().unwrap();
        assert_eq!(metrics.attempts, 6);
        assert_eq!(metrics.retries, 5);
        assert!(matches!(
            error.root_cause(),
            ClientError::Status { code: 503, .. }
        ));
    }

    #[tokio::test]
    async fn submitted_request_timeout_is_not_replayed_without_response_headers() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = seen.clone();
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        request.extend_from_slice(&chunk[..n]);
                        if let Some(end) = headers_end(&request)
                            && request.len() >= end + declared_length(&request)
                        {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    drop(socket);
                });
            }
        });
        let mut client = retrying_client(url, 2);
        client.http = reqwest::Client::builder()
            .read_timeout(Duration::from_millis(40))
            .build()
            .unwrap();
        let error = client
            .stream(&sample_request(), Protocol::Anthropic)
            .await
            .err()
            .unwrap();
        assert_eq!(
            seen.load(Ordering::SeqCst),
            1,
            "missing headers do not prove a generation was not accepted"
        );
        let metrics = error.failure_metrics().unwrap();
        assert!(metrics.submitted);
        assert_eq!(metrics.attempts, 1);
        assert_eq!(metrics.retries, 0);
        assert!(!error.can_retry_round());
        server.abort();
    }

    #[tokio::test]
    async fn heartbeat_bytes_keep_long_sse_requests_alive() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 8192];
            let mut request = Vec::new();
            loop {
                let n = socket.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buffer[..n]);
                if let Some(end) = headers_end(&request)
                    && request.len() >= end + declared_length(&request)
                {
                    break;
                }
            }
            let body = format!("{}{}", ": heartbeat\n\n".repeat(8), OK_SSE);
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(15)).await;
                socket.write_all(b": heartbeat\n\n").await.unwrap();
            }
            socket.write_all(OK_SSE.as_bytes()).await.unwrap();
        });
        let mut client = retrying_client(url, 0);
        client.http = reqwest::Client::builder()
            .read_timeout(Duration::from_millis(60))
            .build()
            .unwrap();
        let before = std::time::Instant::now();
        let events = client
            .stream(&sample_request(), Protocol::Anthropic)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(before.elapsed() > Duration::from_millis(100));
        assert!(events.iter().any(|event| matches!(event, StreamEvent::Done { stop_reason } if stop_reason.as_deref() != Some(STOP_STREAM_INCOMPLETE))));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn websocket_failure_after_submission_has_metrics_and_never_falls_back() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.close(None).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(60), listener.accept())
                    .await
                    .is_err()
            );
        });
        let client = Client::new(url, "submitted-ws").unwrap();
        let mut req = sample_request();
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some("submitted-ws".into());
        let events = client
            .stream(&req, Protocol::Responses)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .unwrap();
        let metrics = error.failure_metrics().unwrap();
        assert_eq!(metrics.stage, RequestStage::Stream);
        assert_eq!(metrics.transport, "websocket");
        assert_eq!(metrics.handshake_attempts, 1);
        assert_eq!(metrics.attempts, 2);
        assert!(metrics.submitted);
        assert!(!error.can_retry_round());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn websocket_expiry_after_submission_is_recoverable_without_automatic_replay() {
        use futures::SinkExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.next().await.unwrap().unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                serde_json::json!({"type":"error","status":400,"error":{
                    "type":"invalid_request_error","code":"websocket_connection_limit_reached",
                    "message":"Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue."
                }}).to_string().into(),
            )).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(60), listener.accept())
                    .await
                    .is_err()
            );
        });
        let client = Client::new(url, "submitted-ws").unwrap();
        let mut req = sample_request();
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some("submitted-ws".into());
        let events = client
            .stream(&req, Protocol::Responses)
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .unwrap();
        assert!(
            matches!(error.root_cause(), ClientError::StreamInterrupted(_)),
            "{error}"
        );
        let metrics = error.failure_metrics().unwrap();
        assert_eq!(metrics.stage, RequestStage::Stream);
        assert_eq!(metrics.transport, "websocket");
        assert_eq!(metrics.handshake_attempts, 1);
        assert_eq!(metrics.attempts, 2);
        assert!(metrics.submitted);
        assert!(!error.can_retry_round());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connection_failure_budget_is_reported_and_cannot_be_reset_by_outer_retry() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = retrying_client(url, 2);
        let error = client
            .stream(&sample_request(), Protocol::OpenAi)
            .await
            .err()
            .unwrap();
        assert!(matches!(error.root_cause(), ClientError::Http(error) if error.is_connect()));
        let metrics = error.failure_metrics().unwrap();
        assert_eq!(metrics.stage, RequestStage::Connect);
        assert_eq!(metrics.attempts, 3);
        assert_eq!(metrics.retries, 2);
        assert!(!metrics.submitted);
        assert!(!error.can_retry_round());
    }

    #[tokio::test]
    async fn connection_reset_before_response_is_retried_five_times() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = seen.clone();
        let server = tokio::spawn(async move {
            for _ in 0..6 {
                let (socket, _) = listener.accept().await.unwrap();
                counted.fetch_add(1, Ordering::SeqCst);
                drop(socket);
            }
        });
        let client = retrying_client(url, 5);
        let error = client
            .stream(&sample_request(), Protocol::OpenAi)
            .await
            .err()
            .unwrap();
        let root = error.root_cause();
        let ClientError::Http(http) = root else {
            panic!("expected transport failure, got {root:?}");
        };
        assert!(http.is_request() && !http.is_timeout());
        assert_eq!(seen.load(Ordering::SeqCst), 6);
        assert_eq!(error.failure_metrics().unwrap().retries, 5);
        server.abort();
    }

    #[test]
    fn opencode_go_requests_identify_the_client_and_conversation() {
        let client = Client::new("https://opencode.ai/zen/go/v1", "key").unwrap();
        let mut request = sample_request();
        request.responses_options.session_id = Some("stable-conversation-42".into());
        let wire = with_opencode_go_headers(
            client
                .http
                .post("https://opencode.ai/zen/go/v1/chat/completions"),
            client.base_url(),
            &request,
        )
        .build()
        .unwrap();
        assert_eq!(
            wire.headers()["user-agent"],
            concat!("modu/", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(
            wire.headers()["x-opencode-session"],
            "stable-conversation-42"
        );

        let other = with_opencode_go_headers(
            client
                .http
                .post("https://api.deepseek.com/v1/chat/completions"),
            "https://api.deepseek.com",
            &request,
        )
        .build()
        .unwrap();
        assert!(other.headers().get("x-opencode-session").is_none());
    }

    #[test]
    fn default_transient_retry_policy_is_five_retries_five_seconds_apart() {
        let client = Client::new("https://example.com", "key").unwrap();
        assert_eq!(client.max_retries(), 5);
        for attempt in 1..=5 {
            assert_eq!(client.backoff_for(attempt), Duration::from_secs(5));
        }
    }

    #[tokio::test]
    async fn websocket_rate_limit_cools_same_account_sse_without_blocking_other_accounts() {
        let (url, upgrades, posts, server) = upgrade_rejecting_server(429).await;
        let client = Client::new(&url, "rate-limited").unwrap();
        let mut req = sample_request();
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some("rate-limit".into());
        let pending = tokio::spawn(async move { client.stream(&req, Protocol::Responses).await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while upgrades.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        // Wait for the locally returned 429 to update shared admission state.
        tokio::time::sleep(Duration::from_millis(10)).await;
        let same = Client::new(&url, "rate-limited").unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(30),
                same.stream(&sample_request(), Protocol::Responses)
            )
            .await
            .is_err()
        );
        let other = Client::new(&url, "other-account").unwrap();
        let events = tokio::time::timeout(
            Duration::from_millis(100),
            other.stream(&sample_request(), Protocol::Responses),
        )
        .await
        .unwrap()
        .unwrap()
        .collect::<Vec<_>>()
        .await;
        assert!(events.iter().all(Result::is_ok));
        assert_eq!(
            posts.load(Ordering::SeqCst),
            1,
            "neither fallback nor another same-account client may bypass cooldown"
        );
        pending.abort();
        server.abort();
    }

    #[tokio::test]
    async fn admission_metrics_measure_shared_cooldown_separately_from_slots() {
        let (url, _) = scripted_server(vec![(200, OK_SSE)]).await;
        let limits = crate::RequestLimits::default();
        let client = Client::new(&url, "pacing-metrics")
            .unwrap()
            .with_request_limits(limits);
        let scheduler = crate::scheduler::shared(&url, "pacing-metrics", None, limits).unwrap();
        scheduler.cool_down(Duration::from_millis(50));
        let mut stream = client
            .stream(&sample_request(), Protocol::Responses)
            .await
            .unwrap();
        let event = stream.next().await.unwrap().unwrap();
        assert!(
            matches!(event, StreamEvent::AdmissionMetrics { pacing_wait_ms, .. } if pacing_wait_ms >= 45),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn admission_metrics_measure_blocked_slot_wait_per_request() {
        let (url, _) = scripted_server(vec![(200, OK_SSE), (200, OK_SSE)]).await;
        let limits = crate::RequestLimits {
            max_concurrent: 1,
            requests_per_minute: None,
        };
        let client = Client::new(url, "admission-metrics")
            .unwrap()
            .with_request_limits(limits);
        let req = sample_request();
        let first = client.stream(&req, Protocol::Anthropic).await.unwrap();
        let mut waiting = Box::pin(client.stream(&req, Protocol::OpenAi));
        assert!(futures::poll!(&mut waiting).is_pending());
        tokio::time::sleep(Duration::from_millis(40)).await;
        drop(first);
        let mut second = waiting.await.unwrap();
        let event = second.next().await.unwrap().unwrap();
        assert!(
            matches!(event, StreamEvent::AdmissionMetrics { queue_wait_ms, .. } if queue_wait_ms >= 35),
            "{event:?}"
        );
    }

    #[tokio::test]
    async fn equivalent_v1_base_urls_share_request_capacity() {
        let (url, seen) = scripted_server(vec![(200, OK_SSE)]).await;
        let limits = crate::RequestLimits {
            max_concurrent: 1,
            requests_per_minute: None,
        };
        let a = Client::new(&url, "alias-a")
            .unwrap()
            .with_request_limits(limits)
            .with_max_retries(0);
        let b = Client::new(format!("{url}/v1"), "alias-a")
            .unwrap()
            .with_request_limits(limits)
            .with_max_retries(0);
        assert_eq!(a.endpoint("/messages"), b.endpoint("/messages"));
        let req = sample_request();
        let first = a.stream(&req, Protocol::Anthropic).await.unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(30),
                b.stream(&req, Protocol::Anthropic)
            )
            .await
            .is_err()
        );
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        drop(first);
    }

    #[tokio::test]
    async fn websocket_stream_uses_the_same_public_admission_as_http() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.next().await.unwrap().unwrap(); // response.create
            // No response yet: generation still owns its permit.
            while ws.next().await.is_some() {}
        });
        let limits = crate::RequestLimits {
            max_concurrent: 1,
            requests_per_minute: None,
        };
        let a = Client::new(&url, "ws-account")
            .unwrap()
            .with_request_limits(limits);
        let b = Client::new(&url, "ws-account")
            .unwrap()
            .with_request_limits(limits);
        let mut req = sample_request();
        req.responses_options.transport = crate::ResponsesTransport::WebSocket;
        req.responses_options.session_id = Some("admission-ws".into());
        let stream = a.stream(&req, Protocol::Responses).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), b.stream(&req, Protocol::OpenAi))
                .await
                .is_err()
        );
        let scheduler = crate::scheduler::shared(&url, "ws-account", None, limits).unwrap();
        drop(stream);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), scheduler.acquire())
                .await
                .is_ok()
        );
        server.abort();
    }

    #[tokio::test]
    async fn exhausted_retry_still_cools_other_clients_without_affecting_other_accounts() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = seen.clone();
        let server = tokio::spawn(async move {
            for status in [429, 200] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..n]);
                    if let Some(end) = headers_end(&request)
                        && request.len() >= end + declared_length(&request)
                    {
                        break;
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let body = if status == 429 { "busy" } else { OK_SSE };
                socket.write_all(format!("HTTP/1.1 {status} X\r\nRetry-After: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let a = Client::new(&url, "cool-a").unwrap().with_max_retries(0);
        let b = Client::new(format!("{url}/v1"), "cool-a").unwrap();
        let other = Client::new(&url, "cool-b").unwrap();
        let req = sample_request();
        assert!(matches!(
            a.stream(&req, Protocol::Anthropic)
                .await
                .err()
                .unwrap()
                .root_cause(),
            ClientError::Status { code: 429, .. }
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(60), b.stream(&req, Protocol::OpenAi))
                .await
                .is_err()
        );
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        drop(other.stream(&req, Protocol::Responses).await.unwrap());
        server.await.unwrap();
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        assert!(!format!("{a:?}").contains("cool-a"));
    }

    #[tokio::test]
    async fn public_stream_admission_shared_across_clients_and_protocols() {
        let (url, seen) = scripted_server(vec![(200, OK_SSE), (200, OK_SSE), (200, OK_SSE)]).await;
        let limits = crate::RequestLimits {
            max_concurrent: 1,
            requests_per_minute: None,
        };
        let a = Client::new(&url, "account-a")
            .unwrap()
            .with_request_limits(limits);
        let b = Client::new(&url, "account-a")
            .unwrap()
            .with_request_limits(limits);
        let other = Client::new(&url, "account-b")
            .unwrap()
            .with_request_limits(limits);
        let req = sample_request();
        let first = a.stream(&req, Protocol::Anthropic).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(25), b.stream(&req, Protocol::OpenAi))
                .await
                .is_err()
        );
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        drop(other.stream(&req, Protocol::Responses).await.unwrap());
        drop(first);
        let mut next = b.stream(&req, Protocol::OpenAi).await.unwrap();
        while next.next().await.is_some() {}
        assert_eq!(seen.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn the_loop_actually_uses_retry_after() {
        // Pairs with the test below: that one tests parsing, this one tests
        // **whether it is used**. If we only tested parsing, swapping the
        // loop to ignore it would not turn any test red.
        let c = retrying_client("http://x".into(), 4);
        assert_eq!(
            c.wait_before_retry(1, Some(Duration::from_secs(30))),
            Duration::from_secs(30),
            "if the server sent Retry-After, use it instead of our backoff table"
        );
        // With none, still follow the backoff table (attempt=1 → base × 1)
        assert_eq!(c.wait_before_retry(1, None), c.backoff_base);
    }

    #[test]
    fn retry_after_seconds_and_dates_are_honoured() {
        use reqwest::header::{HeaderMap, HeaderValue, RETRY_AFTER};
        let mut h = HeaderMap::new();
        assert_eq!(
            parse_retry_after(&h),
            None,
            "no such header should return None"
        );

        h.insert(RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(30)));

        // Server cooldown must not be shortened to the client backoff cap.
        h.insert(RETRY_AFTER, HeaderValue::from_static("3600"));
        assert_eq!(parse_retry_after(&h), Some(Duration::from_secs(3600)));

        let date = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(90));
        h.insert(RETRY_AFTER, HeaderValue::from_str(&date).unwrap());
        let delay = parse_retry_after(&h).unwrap();
        assert!(delay >= Duration::from_secs(88) && delay <= Duration::from_secs(90));

        // Illegal values likewise must not panic
        h.insert(RETRY_AFTER, HeaderValue::from_static("-5"));
        assert_eq!(parse_retry_after(&h), None);
    }
    use modu_core::prompt::ToolSpec;

    /// Take the error from `stream`. The returned stream is not `Debug`, so
    /// `unwrap_err` is unusable.
    fn stream_error(c: &Client, req: &ChatRequest) -> ClientError {
        let rt = tokio::runtime::Runtime::new().unwrap();
        match rt.block_on(c.stream(req, Protocol::Anthropic)) {
            Ok(_) => panic!("should have failed"),
            Err(e) => e,
        }
    }

    fn sample_request() -> ChatRequest {
        let mut r = ChatRequest::new("deepseek-flash", "sys", crate::chat::CachePolicy::Off);
        r.max_tokens = 1024;
        r.push(crate::chat::ChatTurn::user("hi"));
        r.tools = vec![ToolSpec::new("read", "read", "{}")];
        r
    }

    #[test]
    fn endpoint_appends_v1_when_absent() {
        let c = Client::new("https://api.deepseek.com", "k").unwrap();
        assert_eq!(
            c.endpoint("/chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
        assert_eq!(
            c.endpoint("/messages"),
            "https://api.deepseek.com/v1/messages"
        );
    }

    #[test]
    fn endpoint_does_not_double_the_version_segment() {
        // Easiest pit when switching this kind of gateway: /v1/v1/... 404s
        // with an opaque error
        let c = Client::new("https://opencode.ai/zen/go/v1", "k").unwrap();
        assert_eq!(
            c.endpoint("/chat/completions"),
            "https://opencode.ai/zen/go/v1/chat/completions"
        );
    }

    #[test]
    fn responses_endpoint_matches_native_codex_and_openai_roots() {
        let codex = Client::new("https://chatgpt.com/backend-api/codex", "").unwrap();
        assert_eq!(
            codex.responses_endpoint(),
            "https://chatgpt.com/backend-api/codex/responses"
        );
        let openai = Client::new("https://api.openai.com", "k").unwrap();
        assert_eq!(
            openai.responses_endpoint(),
            "https://api.openai.com/v1/responses"
        );
        let explicit = Client::new("https://gateway.example/v1/responses", "k").unwrap();
        assert_eq!(
            explicit.responses_endpoint(),
            "https://gateway.example/v1/responses"
        );
    }

    #[test]
    fn codex_model_catalog_keeps_only_visible_api_models() {
        let body = br#"{
          "models": [
            {"slug":"gpt-5.6-sol","display_name":"GPT-5.6-Sol","visibility":"list","supported_in_api":true,"priority":4,"context_window":272000,"max_context_window":872000},
            {"slug":"gpt-reserve","display_name":"GPT-Reserve","visibility":"hide","supported_in_api":true,"priority":5,"context_window":272000},
            {"slug":"legacy","display_name":"Legacy","visibility":"list","supported_in_api":false,"priority":6,"context_window":128000}
          ]
        }"#;
        let models = parse_codex_models(body).expect("catalog parses");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].slug, "gpt-5.6-sol");
        assert_eq!(models[0].context_window, 272_000);
    }

    #[test]
    fn codex_model_discovery_uses_the_subscription_endpoint_and_headers() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let body = r#"{"models":[{"slug":"gpt-5.6-sol","visibility":"list","supported_in_api":true,"context_window":272000}]}"#;
            let (url, seen) = capturing_server(body).await;
            let client = Client::new(url, "")
                .unwrap()
                .with_auth_mode(AuthMode::CodexSubscription);
            let models = client
                .list_codex_models_with_credentials(
                    "0.155.1",
                    &CodexCredentials { access_token: "test-token".into(), account_id: Some("acct".into()) },
                )
                .await
                .expect("model catalog request");
            assert_eq!(models[0].slug, "gpt-5.6-sol");
            let request = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
            assert!(request.starts_with("GET /models?client_version=0.155.1 HTTP/1.1"), "{request}");
            assert!(request.to_ascii_lowercase().contains("authorization: bearer test-token"), "{request}");
            assert!(request.to_ascii_lowercase().contains("chatgpt-account-id: acct"), "{request}");
            assert!(request.to_ascii_lowercase().contains("originator: codex_cli_rs"), "{request}");
        });
    }

    #[test]
    fn base_url_trailing_slash_is_normalised() {
        // Otherwise we would build `//v1/messages`, which some gateways 404
        let c = Client::new("https://api.example.com/", "k").unwrap();
        assert_eq!(c.base_url(), "https://api.example.com");
    }

    #[test]
    fn anthropic_body_is_valid_with_stream_enabled() {
        let body = serde_json::to_value(anthropic::to_wire(&sample_request())).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["model"], "deepseek-flash");
        assert_eq!(body["tools"][0]["name"], "read");
    }

    #[test]
    fn openai_body_uses_the_function_envelope_and_stream_options() {
        let body = serde_json::to_value(openai::to_wire(&sample_request())).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn protocol_parsing_accepts_common_spellings() {
        assert_eq!(Protocol::parse("openai"), Protocol::OpenAi);
        assert_eq!(Protocol::parse("OpenAI"), Protocol::OpenAi);
        assert_eq!(Protocol::parse(" open-ai "), Protocol::OpenAi);
        assert_eq!(Protocol::parse("anthropic"), Protocol::Anthropic);
        assert_eq!(Protocol::parse("codex"), Protocol::Responses);
        assert_eq!(Protocol::Responses.as_str(), "responses");
        // Unknown values fall back safely rather than panic
        assert_eq!(Protocol::parse("whatever"), Protocol::Anthropic);
        assert_eq!(Protocol::parse(""), Protocol::Anthropic);
    }

    #[test]
    fn a_body_over_the_limit_is_refused_before_it_is_sent() {
        // Stopped locally, and the **unit is characters**
        let c = Client::new("https://api.example.com", "k")
            .unwrap()
            .with_max_request_chars(Some(10));
        let mut req = sample_request();
        Arc::make_mut(&mut req.messages).clear();
        req.system = "x".repeat(1000).into();

        let err = stream_error(&c, &req);
        match err {
            ClientError::RequestTooLarge { chars, limit } => {
                assert!(chars > limit);
                assert_eq!(limit, 10);
            }
            other => panic!("expected RequestTooLarge, got {other:?}"),
        }
    }

    #[test]
    fn the_limit_counts_characters_not_bytes() {
        // Chinese UTF-8 is about 3 bytes/character. Counting bytes would
        // stop a 400-character Chinese request under a 1000 cap — the pit
        // MODU hit in production.
        let mut req = sample_request();
        Arc::make_mut(&mut req.messages).clear();
        // 3500 Chinese characters ≈ 10.5KB. Character count is under the
        // cap, byte count is over — that is the line we must distinguish
        req.system = "中".repeat(3500).into();
        let body = serde_json::to_string(&anthropic::to_wire(&req)).unwrap();
        let chars = body.chars().count();
        let bytes = body.len();
        assert!(
            chars < 10_000,
            "character count should be under the cap (got {chars})"
        );
        assert!(
            bytes > 10_000,
            "byte count would be mis-judged over the cap (got {bytes})"
        );
        assert_eq!(
            String::from_utf8_lossy(body.as_bytes()).chars().count(),
            chars
        );
    }

    #[test]
    fn the_limit_can_be_disabled() {
        let c = Client::new("https://api.example.com", "k")
            .unwrap()
            .with_max_request_chars(None);
        assert_eq!(c.max_request_chars(), None);
        // 所有协议默认不设本地请求长度上限。
        assert!(
            Client::new("https://api.example.com", "k")
                .unwrap()
                .max_request_chars()
                .is_none()
        );
    }

    #[test]
    fn an_ordinary_request_passes_the_default_limit() {
        // Disable retries: this test is the size guard, not network
        // resilience. Left on, it fails to connect to api.example.com and
        // walks 1+2+4+8s of backoff before erroring — fifteen wasted seconds
        // on the whole suite. That wait is **intentional** at runtime (see
        // DEFAULT_MAX_RETRIES); a test unrelated to the network should not
        // pay it.
        let c = Client::new("https://api.example.com", "k")
            .unwrap()
            .with_max_retries(0);
        // Will fail because it cannot connect, but **must not** be RequestTooLarge
        let err = stream_error(&c, &sample_request());
        assert!(!matches!(err, ClientError::RequestTooLarge { .. }));
    }

    #[test]
    fn status_error_keeps_body_for_diagnosis() {
        let e = ClientError::Status {
            code: 429,
            body: r#"{"error":{"message":"rate limited"}}"#.into(),
        };
        let text = e.to_string();
        assert!(text.contains("429"));
        assert!(text.contains("rate limited"));
    }

    #[test]
    fn context_limit_classification_handles_codes_messages_and_managed_wrappers() {
        for body in [
            r#"{"error":{"code":"context_length_exceeded","message":null}}"#,
            r#"{"error":{"code":"invalid_request_error","message":"This model's maximum context length is 1048576 tokens. However, you requested 1048677 tokens (1048677 in the messages, 0 in the completion)."}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 1048679 tokens > 1048576 maximum"}}"#,
        ] {
            let error = ClientError::Status {
                code: 400,
                body: body.into(),
            };
            assert!(error.is_context_limit());
            assert!(
                !error.is_retryable(),
                "must not blindly retry an unchanged request"
            );
            let wrapped = error.with_failure_metrics(FailureMetrics::default());
            assert!(wrapped.is_context_limit());
        }
        assert!(ClientError::RequestTooLarge { chars: 2, limit: 1 }.is_context_limit());
    }

    #[test]
    fn context_limit_classification_excludes_unrelated_bad_requests_and_auth() {
        for body in [
            r#"{"error":{"code":"invalid_request_error","message":"unsupported model"}}"#,
            r#"{"error":{"message":"image is too large"}}"#,
            r#"{"error":{"message":"bad tool","metadata":"prompt is too long"}}"#,
            "<html>maximum context length exceeded</html>",
        ] {
            assert!(
                !ClientError::Status {
                    code: 400,
                    body: body.into()
                }
                .is_context_limit()
            );
        }
        for code in [401, 403, 429, 500] {
            assert!(
                !ClientError::Status {
                    code,
                    body: r#"{"error":{"code":"context_length_exceeded"}}"#.into(),
                }
                .is_context_limit()
            );
        }
    }

    #[test]
    fn billing_and_quota_exhaustion_is_detected_and_never_retried() {
        let e402 = ClientError::Status {
            code: 402,
            body: r#"{"error":{"message":"Your OpenCode Go limit is used up. Use balance is on, but your balance is empty."}}"#.into(),
        };
        assert!(e402.is_billing_or_quota_exhausted());
        assert!(!e402.is_retryable());
        assert!(!e402.is_network_failure());
        assert!(
            e402.with_failure_metrics(FailureMetrics::default())
                .is_billing_or_quota_exhausted()
        );

        let e429_quota = ClientError::Status {
            code: 429,
            body: r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#.into(),
        };
        assert!(e429_quota.is_billing_or_quota_exhausted());
        assert!(!e429_quota.is_retryable());

        let e429_burst = ClientError::Status {
            code: 429,
            body: r#"{"error":{"message":"rate limit exceeded, please retry in 1s"}}"#.into(),
        };
        assert!(!e429_burst.is_billing_or_quota_exhausted());
        assert!(e429_burst.is_retryable());
        assert_eq!(
            e429_burst.failover_reason(),
            Some(FailoverReason::RateLimited)
        );
        assert_eq!(e429_burst.retry_after_hint(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn failover_classification_covers_quota_rate_limit_auth_stream_and_retry_after() {
        let go_402 = ClientError::Status {
            code: 402,
            body: r#"{"error":{"message":"Your OpenCode Go limit is used up."}}"#.into(),
        };
        assert_eq!(
            go_402.failover_reason(),
            Some(FailoverReason::QuotaExhausted)
        );

        let weekly_429 = ClientError::Status {
            code: 429,
            body: r#"{"error":{"message":"Weekly limit reached. Resets in 2h 30m"}}"#.into(),
        };
        assert_eq!(
            weekly_429.failover_reason(),
            Some(FailoverReason::QuotaExhausted)
        );
        assert_eq!(
            weekly_429.retry_after_hint(),
            Some(Duration::from_secs(9000))
        );

        let stream_quota = ClientError::Parse(
            "provider error [usage_limit_reached]: Your 5-hour limit has been reached".into(),
        );
        assert_eq!(
            stream_quota.failover_reason(),
            Some(FailoverReason::QuotaExhausted)
        );

        let wrapped_retry_after = ClientError::RetryAfter {
            source: Box::new(ClientError::Status {
                code: 429,
                body: "too many requests".into(),
            }),
            retry_after: Duration::from_secs(300),
        };
        assert_eq!(
            wrapped_retry_after.failover_reason(),
            Some(FailoverReason::RateLimited)
        );
        assert_eq!(
            wrapped_retry_after.retry_after_hint(),
            Some(Duration::from_secs(300))
        );

        let auth_401 = ClientError::Status {
            code: 401,
            body: "invalid api key".into(),
        };
        assert_eq!(auth_401.failover_reason(), Some(FailoverReason::AuthFailed));

        // Deterministic request bugs and 5xx network glitches must NOT trigger subscription failover.
        for code in [400, 404, 422, 500, 503] {
            let err = ClientError::Status {
                code,
                body: "generic error".into(),
            };
            assert_eq!(err.failover_reason(), None, "code {code}");
        }
    }

    #[test]
    fn long_error_body_is_truncated_in_display() {
        // Error details may be a whole HTML page; do not dump it as-is
        let e = ClientError::Status {
            code: 502,
            body: "x".repeat(10_000),
        };
        assert!(e.to_string().len() < 1000);
    }

    #[test]
    fn parses_a_well_formed_data_line() {
        let mut out = Vec::new();
        push_parsed(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].as_ref().unwrap(),
            &StreamEvent::TextDelta("ok".into())
        );
    }

    #[test]
    fn unknown_event_types_are_skipped_silently() {
        let mut out = Vec::new();
        push_parsed(r#"{"type":"ping"}"#, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn malformed_data_becomes_an_error_item_not_a_panic() {
        let mut out = Vec::new();
        push_parsed("{ not json", &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].is_err());
    }

    // ── retry classification ──

    #[test]
    fn only_transient_failures_are_classified_as_retryable() {
        for code in [408, 429, 500, 502, 503, 504, 529] {
            assert!(
                ClientError::Status {
                    code,
                    body: String::new()
                }
                .is_retryable(),
                "{code} is a classic transient failure and should be retryable"
            );
        }
        // Especially 401: not excluding it retries a bad key against the
        // auth endpoint forever, and "wait for the network" degrades into
        // "wait forever"
        for code in [400, 401, 403, 404, 422] {
            assert!(
                !ClientError::Status {
                    code,
                    body: String::new()
                }
                .is_retryable(),
                "{code} will fail the same way on resend and must not be retried"
            );
        }
        // Allow-list, not deny-list: unrecognised codes are non-retryable
        assert!(
            !ClientError::Status {
                code: 418,
                body: String::new()
            }
            .is_retryable()
        );
        assert!(!ClientError::RequestTooLarge { chars: 1, limit: 1 }.is_retryable());
        assert!(!ClientError::Parse("x".into()).is_retryable());
    }

    #[test]
    fn retry_delay_is_fixed_until_server_requests_a_different_wait() {
        let c = Client::new("https://x.example.com", "k")
            .unwrap()
            .with_backoff_base(Duration::from_secs(1));
        assert_eq!(c.backoff_for(1), Duration::from_secs(1));
        assert_eq!(c.backoff_for(2), Duration::from_secs(1));
        assert_eq!(c.backoff_for(30), Duration::from_secs(1));
    }

    /// A successful streaming response (enough to parse events).
    const OK_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":\
        {\"id\":\"m\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n\
        event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

    /// 一个**被掐断**的 OpenAI 流：有内容，没有 `[DONE]`。
    const TRUNCATED_OAI_SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":\
        {\"content\":\"半句\"}}]}\n\n";

    /// 收一个请求，把**原文**（请求头 + 请求体）交回来，然后按脚本回。
    ///
    /// 与 `scripted_server` 的区别：那个把收到的字节丢掉，这个留下来——
    /// "线上到底发了什么字节"只能这么验。
    async fn capturing_server(
        response: &'static str,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<u8>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();

        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            loop {
                let Ok(n) = sock.read(&mut tmp).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(end) = headers_end(&buf)
                    && buf.len() >= end + declared_length(&buf)
                {
                    break;
                }
            }
            *sink.lock().unwrap() = buf.clone();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n",
                response.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(response.as_bytes()).await;
        });

        (format!("http://{addr}"), captured)
    }

    #[test]
    fn default_client_sends_large_requests_for_every_protocol() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for protocol in [Protocol::Anthropic, Protocol::OpenAi, Protocol::Responses] {
                for chars in [471_000, 4_100_000] {
                    let (url, captured) = capturing_server(OK_SSE).await;
                    let client = Client::new(url, "k").unwrap().with_max_retries(0);
                    let mut request = sample_request();
                    request.system = "中".repeat(chars).into();
                    let expected = encode_body(&request, protocol).unwrap();
                    let mut stream = client
                        .stream(&request, protocol)
                        .await
                        .expect("large requests must reach the provider without a local cap");
                    while stream.next().await.is_some() {}
                    let raw = captured.lock().unwrap();
                    let end = headers_end(&raw).unwrap();
                    assert_eq!(&raw[end..], expected.as_slice(), "{protocol:?}: {chars}");
                }
            }
        });
    }

    #[test]
    fn the_body_reaches_the_wire_byte_identical_and_with_a_content_length() {
        // 流式编码这件事的三条命根子，一条测试钉住：
        //  1) 线上字节 == 旧实现 `encode_body` 的字节——前缀缓存全靠"上一回合
        //     发过什么、这一回合还发什么"，差一个字节就是静默失效；
        //  2) 带 `content-length`——本地假后端和真机探针都靠它读请求体；
        //  3) 没有退化成 `transfer-encoding: chunked`。
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for protocol in [Protocol::Anthropic, Protocol::OpenAi] {
                let (url, captured) = capturing_server(OK_SSE).await;
                let client = Client::new(url, "k").unwrap();
                let request = sample_request();
                let expected = encode_body(&request, protocol).unwrap();

                let mut s = client
                    .stream(&request, protocol)
                    .await
                    .expect("request must go out");
                while let Some(ev) = s.next().await {
                    let _ = ev;
                }

                let raw = captured.lock().unwrap().clone();
                let end = headers_end(&raw).unwrap();
                let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                assert!(
                    head.contains(&format!("content-length: {}", expected.len())),
                    "必须按已知长度发（{protocol:?}）：{head}"
                );
                assert!(
                    !head.contains("transfer-encoding"),
                    "不许退化成 chunked（假后端与探针都靠 content-length 读体）：{head}"
                );
                assert_eq!(
                    &raw[end..],
                    &expected[..],
                    "线上字节必须与一次性编码逐字节相同（{protocol:?}）"
                );
            }
        });
    }

    #[test]
    fn a_stream_cut_before_the_end_marker_is_reported_as_incomplete() {
        // 网关或连接在回答中途断了。以前这跟"模型说完了"长得一模一样：body 一结束
        // 流就结束，半句话被当成最终答案存进会话，回合就此结束，屏幕上只剩一个
        // 转不停却什么也没干的会话（真实事故：`…现在继续第 2` 就断在这儿）。
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (url, _seen) = scripted_server(vec![(200, TRUNCATED_OAI_SSE)]).await;
            let c = Client::new(url, "k").unwrap();
            let mut s = c.stream(&sample_request(), Protocol::OpenAi).await.unwrap();
            let mut evs = Vec::new();
            while let Some(ev) = s.next().await {
                evs.push(ev.unwrap());
            }
            assert_eq!(
                evs.last(),
                Some(&StreamEvent::Done {
                    stop_reason: Some(STOP_STREAM_INCOMPLETE.to_string())
                }),
                "断流必须留下痕迹：{evs:?}"
            );
            assert!(
                evs.iter()
                    .any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "半句")),
                "半句话本身要留着：{evs:?}"
            );
        });
    }

    #[test]
    fn a_stream_that_ends_properly_is_not_marked_incomplete() {
        // 反向对照：正常收尾的流不许被扣上"断了"的帽子，否则每一轮都会自动续写
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            for (protocol, body) in [
                (Protocol::Anthropic, OK_SSE),
                (Protocol::OpenAi, "data: [DONE]\n\n"),
            ] {
                let (url, _seen) = scripted_server(vec![(200, body)]).await;
                let c = Client::new(url, "k").unwrap();
                let mut s = c.stream(&sample_request(), protocol).await.unwrap();
                let mut evs = Vec::new();
                while let Some(ev) = s.next().await {
                    evs.push(ev.unwrap());
                }
                assert!(
                    !evs.iter()
                        .any(|e| matches!(e, StreamEvent::Done { stop_reason: Some(r) }
                        if r == STOP_STREAM_INCOMPLETE)),
                    "{protocol:?} 正常收尾不该被判为断流：{evs:?}"
                );
                assert!(
                    evs.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
                    "{protocol:?} 该有一个终止事件：{evs:?}"
                );
            }
        });
    }

    /// A minimal HTTP server that answers from a script.
    ///
    /// No third-party server crate: we only need to emit a few hardcoded
    /// responses in order, and hand-written HTTP makes "what the n-th
    /// request received" obvious.
    async fn scripted_server(
        script: Vec<(u16, &'static str)>,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(AtomicUsize::new(0));
        let counter = seen.clone();

        tokio::spawn(async move {
            // Once the script is exhausted, stop accepting: extra client
            // requests are caught by the assertion first, which is easier
            // to locate than a server that keeps repeating the last response
            for (status, body) in script {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    // Drain the request body before replying, or the client
                    // may see a connection reset
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let Ok(n) = sock.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(end) = headers_end(&buf)
                            && buf.len() >= end + declared_length(&buf)
                        {
                            break;
                        }
                    }
                    let head = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: text/event-stream\r\n\
                         content-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(body.as_bytes()).await;
                });
            }
        });

        (format!("http://{addr}"), seen)
    }

    fn headers_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
    }

    fn declared_length(buf: &[u8]) -> usize {
        let head = String::from_utf8_lossy(&buf[..buf.len().min(2048)]).to_lowercase();
        head.lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(0)
    }

    fn retrying_client(url: String, max_retries: u32) -> Client {
        Client::new(url, "k")
            .unwrap()
            .with_max_retries(max_retries)
            // Millisecond backoff: we are testing "did it retry", not the curve
            .with_backoff_base(Duration::from_millis(1))
    }

    #[tokio::test]
    async fn retry_diagnostics_go_to_the_tui_channel_instead_of_the_terminal() {
        let (_guard, mut diagnostics) = crate::diagnostics::capture().unwrap();
        assert!(crate::diagnostics::capture().is_err());
        let (url, seen) =
            scripted_server(vec![(503, "diagnostic-fixture-marker"), (200, OK_SSE)]).await;
        let client = retrying_client(url, 1);
        let mut stream = client
            .stream(&sample_request(), Protocol::Anthropic)
            .await
            .unwrap();
        while let Some(event) = stream.next().await {
            event.unwrap();
        }
        assert_eq!(seen.load(std::sync::atomic::Ordering::SeqCst), 2);
        let message = tokio::time::timeout(Duration::from_millis(200), async {
            loop {
                let message = diagnostics.recv().await.unwrap();
                if message.contains("diagnostic-fixture-marker") {
                    break message;
                }
            }
        })
        .await
        .expect("retry warning must be routed into conversation diagnostics");
        assert!(message.contains("retry 1/1"));
    }

    #[test]
    fn a_transient_gateway_error_is_retried_until_it_succeeds() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (url, seen) =
                scripted_server(vec![(503, "busy"), (503, "busy"), (200, OK_SSE)]).await;
            let c = retrying_client(url, 4);

            let mut s = c
                .stream(&sample_request(), Protocol::Anthropic)
                .await
                .expect("should succeed after two 503s");
            let mut events = 0;
            while let Some(ev) = s.next().await {
                ev.unwrap();
                events += 1;
            }
            assert!(
                events > 0,
                "should emit events as usual after a successful retry"
            );
            assert_eq!(
                seen.load(std::sync::atomic::Ordering::SeqCst),
                3,
                "should succeed on the third attempt"
            );
        });
    }

    #[test]
    fn a_huge_error_body_is_capped_before_it_reaches_memory() {
        // An error body is among the least trustworthy inputs: it may
        // **deliberately** dump several GB to OOM you. This used to be
        // unbounded `r.text().await`.
        //
        // Build a body far over the cap and assert two things: the error
        // text we get is truncated near the cap, **not** the whole body.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            const HUGE: usize = 4 * 1024 * 1024;
            let big: &'static str = Box::leak("x".repeat(HUGE).into_boxed_str());
            let (url, _seen) = scripted_server(vec![(500, big)]).await;
            let c = retrying_client(url, 0);

            // match rather than expect_err: EventStream does not implement Debug
            let err = match c.stream(&sample_request(), Protocol::Anthropic).await {
                Ok(_) => panic!("500 should fail"),
                Err(e) => e,
            };
            let ClientError::Status { body, .. } = err.root_cause() else {
                panic!("expected Status, got {err:?}");
            };
            assert!(
                body.len() <= MAX_ERROR_BODY_BYTES,
                "error body was read in full: {} bytes (cap {MAX_ERROR_BODY_BYTES})",
                body.len()
            );
            // But must not be truncated to empty — that throws away the clue
            assert!(
                body.len() > MAX_ERROR_BODY_BYTES / 2,
                "kept too little: {}",
                body.len()
            );
        });
    }

    #[test]
    fn a_definitive_failure_is_not_retried_at_all() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (url, seen) = scripted_server(vec![(401, "bad key")]).await;
            let c = retrying_client(url, 4);

            // The stream is not Debug, so unwrap_err is unusable
            let err = match c.stream(&sample_request(), Protocol::Anthropic).await {
                Ok(_) => panic!("401 should fail"),
                Err(e) => e,
            };
            assert!(
                matches!(err.root_cause(), ClientError::Status { code: 401, .. }),
                "got {err:?}"
            );
            assert_eq!(
                seen.load(std::sync::atomic::Ordering::SeqCst),
                1,
                "401 must not be retried even once"
            );
        });
    }

    #[test]
    fn retries_stop_at_the_configured_cap() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let (url, seen) =
                scripted_server(vec![(500, "boom"), (500, "boom"), (500, "boom")]).await;
            let c = retrying_client(url, 2);

            assert!(
                c.stream(&sample_request(), Protocol::Anthropic)
                    .await
                    .is_err()
            );
            assert_eq!(
                seen.load(std::sync::atomic::Ordering::SeqCst),
                3,
                "should be the first attempt + 2 retries, not infinite retries"
            );
        });
    }
}
