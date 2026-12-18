//! Conversation-turn data model.
//!
//! Memory: text is always `Arc<str>`, never `String`. Cloning a turn is a
//! refcount bump, not a byte copy — the basis of cross-session, cross-subagent
//! structural sharing.

use std::sync::Arc;

use crate::token::estimate_tokens;

/// One conversation turn. Immutable after construction.
///
/// Immutability is what makes zero-cost sharing possible: compaction produces
/// a new prefix instead of mutating in place, so a forked subagent still holds
/// the old prefix safely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    role: Role,
    blocks: Arc<[Block]>,
    tokens: u32,
}

impl Turn {
    /// Explicit token count. Used when the provider already has an exact `usage` value.
    pub fn new(role: Role, blocks: impl Into<Arc<[Block]>>, tokens: u32) -> Self {
        Self {
            role,
            blocks: blocks.into(),
            tokens,
        }
    }

    /// Build from plain text; token count uses the heuristic estimate.
    pub fn text(role: Role, text: impl Into<Arc<str>>) -> Self {
        let text: Arc<str> = text.into();
        let tokens = estimate_tokens(&text);
        Self {
            role,
            blocks: Arc::from([Block::Text(text)]),
            tokens,
        }
    }

    pub fn user(text: impl Into<Arc<str>>) -> Self {
        Self::text(Role::User, text)
    }

    pub fn assistant(text: impl Into<Arc<str>>) -> Self {
        Self::text(Role::Assistant, text)
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn blocks(&self) -> &[Block] {
        &self.blocks
    }

    /// Token count charged to this turn.
    pub fn tokens(&self) -> u32 {
        self.tokens
    }

    /// Whether this turn issued tool calls.
    pub fn has_tool_call(&self) -> bool {
        self.blocks
            .iter()
            .any(|b| matches!(b, Block::ToolCall { .. }))
    }

    /// Whether this turn is a tool result. A compaction cut must not split it from its call.
    pub fn is_tool_result(&self) -> bool {
        self.role.is_tool_result()
    }

    /// Tool-call ids issued by this turn.
    pub fn tool_call_ids(&self) -> impl Iterator<Item = &str> {
        self.blocks.iter().filter_map(|b| match b {
            Block::ToolCall { id, .. } => Some(id.as_ref()),
            _ => None,
        })
    }

    /// Tool-call ids this turn answers as results.
    pub fn tool_result_call_ids(&self) -> impl Iterator<Item = &str> {
        self.blocks.iter().filter_map(|b| match b {
            Block::ToolResult { call_id, .. } => Some(call_id.as_ref()),
            _ => None,
        })
    }
}

/// Content block. Text and tool payloads use `Arc<str>` to avoid copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Text(Arc<str>),
    /// Provider-returned opaque reasoning; replayed without displaying it.
    Reasoning(Arc<str>),
    /// Complete provider-native Responses item. Never render opaque state to users.
    NativeResponse(Arc<str>),
    /// Immutable image payload, shared across requests and forks.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    /// Tool-result turn. It must sit on the same side of a compaction cut as its call.
    pub fn is_tool_result(self) -> bool {
        matches!(self, Role::Tool)
    }
}
