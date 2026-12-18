//! Model provider: request assembly, stream parsing, usage accounting.
//!
//! Two protocols are supported:
//! - **Anthropic Messages** (`/v1/messages`) — Claude and DeepSeek-compatible endpoints
//! - **OpenAI Chat Completions** (`/v1/chat/completions`) — OpenAI,
//!   native DeepSeek, Moonshot, Tongyi, Ollama, vLLM, and most self-hosted gateways
//! - **OpenAI Responses** (`/responses`) — native Codex/ChatGPT subscription access
//!
//! Upper layers build one protocol-agnostic [`ChatRequest`]; each adapter
//! translates it into its own wire format.

pub mod anthropic;
pub mod auth;
pub mod body;
pub mod chat;
pub mod client;
pub mod diagnostics;
pub mod openai;
pub mod provider;
pub mod responses;
mod scheduler;
pub mod sse;
pub mod utf8;
mod websocket;
pub use scheduler::{RequestLane, RequestLimits};

pub use anthropic::{MessagesRequest, Usage, WireBlock, WireMessage, WireTool};
pub use auth::{AuthMode, CodexCredentials, codex_auth_path, load_codex_credentials};
pub use chat::{
    CachePolicy, CacheTtl, ChatBlock, ChatRequest, ChatRole, ChatTurn, ResponsesOptions,
    ResponsesToolChoice, ResponsesTransport,
};
pub use client::{
    Client, ClientError, CodexModel, FailoverReason, FailureMetrics, HttpFailureClassification,
    Protocol, RequestFailureContext, RequestPurpose, RequestStage, STOP_STREAM_INCOMPLETE,
};
pub use openai::StreamParser as OpenAiParser;
pub use provider::{EventStream, Provider, Scripted, SteerResult};
pub use sse::SseParser;
pub use utf8::Utf8Buffer;

/// Normalized stream events. Both protocols parse into this shape.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    /// A text increment.
    TextDelta(String),
    /// Opaque provider reasoning, retained for subsequent tool requests.
    ReasoningDelta(String),
    SteeringAccepted {
        id: String,
        input: String,
    },
    SteeringApplied {
        id: String,
        input: String,
    },
    SteeringFailed {
        id: String,
        input: String,
        message: String,
    },
    /// Complete provider-native output item; not user-visible text.
    NativeResponseItem(String),
    /// Completed response identifier for diagnostics and native continuation.
    ResponseId(String),
    /// Incremental actual admission waits for this request (not wall time).
    /// Initial report precedes model events; native recovery may add increments.
    AdmissionMetrics {
        queue_wait_ms: u64,
        pacing_wait_ms: u64,
    },
    /// Sanitized transport measurements. Contains no endpoint, headers or body.
    RequestMetrics {
        transport: &'static str,
        request_bytes: usize,
        request_chars: usize,
        retries: u32,
        headers_ms: u64,
    },
    /// A tool call has started.
    ToolUseStart {
        id: String,
        name: String,
    },
    /// Resume an already-started call before interleaved argument deltas.
    ToolUseSelect {
        id: String,
    },
    /// Complete async call, eligible for runtime dispatch before response end.
    AsyncToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    /// Tool-call argument increment (JSON fragment; accumulate, then parse).
    ToolInputDelta(String),
    /// A content block has ended.
    BlockStop,
    /// A usage update.
    Usage(Usage),
    /// Clean completion.
    Done {
        stop_reason: Option<String>,
    },
    /// An error reported by the provider.
    ProviderError {
        kind: String,
        message: String,
    },
}
