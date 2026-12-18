//! Tool definition and call model.
//!
//! Core only describes the **shape** of a tool; it implements none of them —
//! execution involves I/O, processes, and the filesystem, which belong above.
//! That way prefix stability of the tool table can be tested as pure logic.

use std::sync::Arc;

use crate::prompt::ToolSpec;
use crate::turn::Turn;

/// One tool-call request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub id: Arc<str>,
    pub name: Arc<str>,
    /// Raw JSON argument string. Kept as a string because arguments may arrive
    /// in fragments, and malformed input from different providers should fail
    /// at the boundary, not inside core.
    pub arguments: Arc<str>,
}

/// Tool execution result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub call_id: Arc<str>,
    pub content: Arc<str>,
    pub is_error: bool,
    /// 这次工具调用**给模型看的图**（base64）。空 = 纯文本结果。
    ///
    /// 为什么结果里能带图：`Read` 一个截图/设计稿时，模型要的是**那张图**，
    /// 不是"这是一个二进制文件"的报错。此前只有用户手动拖进 TUI 的图进得了上下文——
    /// 按路径读图也是同类实现对图片输入的标准做法。
    pub images: Vec<ToolImage>,
}

/// 一张随工具结果回给模型的图。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolImage {
    /// `image/png` 这种。形状与 `Block::Image` 一致，省的转来转去。
    pub media_type: String,
    /// base64（不含 data URI 前缀）。
    pub data: Arc<str>,
}

impl ToolOutcome {
    pub fn ok(call_id: impl Into<Arc<str>>, content: impl Into<Arc<str>>) -> Self {
        Self {
            call_id: call_id.into(),
            content: content.into(),
            is_error: false,
            images: Vec::new(),
        }
    }

    pub fn error(call_id: impl Into<Arc<str>>, content: impl Into<Arc<str>>) -> Self {
        Self {
            call_id: call_id.into(),
            content: content.into(),
            is_error: true,
            images: Vec::new(),
        }
    }

    /// 附一张图（可连缀）。
    pub fn with_image(mut self, media_type: impl Into<String>, data: impl Into<Arc<str>>) -> Self {
        self.images.push(ToolImage {
            media_type: media_type.into(),
            data: data.into(),
        });
        self
    }
}

/// Output truncation policy.
///
/// # Why truncation is required
///
/// A `cargo build` log easily hits megabytes; `cat` of a log file can be hundreds
/// of megabytes. Stuffing that into context as-is: memory blows up, tokens blow
/// up, and the model cannot read it anyway. Keep **head + tail**, not head only —
/// the error is almost always at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TruncationPolicy {
    /// Head bytes to keep.
    pub head_bytes: usize,
    /// Tail bytes to keep.
    pub tail_bytes: usize,
}

impl Default for TruncationPolicy {
    fn default() -> Self {
        Self {
            head_bytes: 8 * 1024,
            tail_bytes: 4 * 1024,
        }
    }
}

impl TruncationPolicy {
    /// Truncate per policy; return `(content, was_truncated)`.
    ///
    /// Cuts on `char` boundaries; never produces invalid UTF-8.
    pub fn apply(&self, content: &str) -> (String, bool) {
        let limit = self.head_bytes + self.tail_bytes;
        if content.len() <= limit {
            return (content.to_string(), false);
        }

        let head = floor_char_boundary(content, self.head_bytes);
        let tail_start = ceil_char_boundary(content, content.len() - self.tail_bytes);
        let omitted = content.len() - head - (content.len() - tail_start);

        let mut out = String::with_capacity(limit + 64);
        out.push_str(&content[..head]);
        out.push_str(&format!(
            "\n\n⋯ omitted {omitted} bytes (over the limit) ⋯\n\n"
        ));
        out.push_str(&content[tail_start..]);
        (out, true)
    }
}

/// Largest char boundary not above `index`.
fn floor_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Smallest char boundary not below `index`.
fn ceil_char_boundary(s: &str, index: usize) -> usize {
    if index >= s.len() {
        return s.len();
    }
    let mut i = index;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// How tool-call / result pairing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingError {
    /// Assistant issued calls but got no results.
    MissingResults { call_ids: Vec<String> },
    /// A result with no matching call.
    OrphanResult { call_id: String },
    /// Result count does not match call count.
    CountMismatch { calls: usize, results: usize },
}

impl std::fmt::Display for PairingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairingError::MissingResults { call_ids } => write!(
                f,
                "These tool calls have no results: {}. The provider will reject the request.",
                call_ids.join(", ")
            ),
            PairingError::OrphanResult { call_id } => {
                write!(f, "Result {call_id} has no matching tool call")
            }
            PairingError::CountMismatch { calls, results } => {
                write!(
                    f,
                    "Call count {calls} does not match result count {results}"
                )
            }
        }
    }
}

impl std::error::Error for PairingError {}

/// Check whether history can be assembled into a legal message sequence.
///
/// # Rules
///
/// Anthropic Messages requires: **every `tool_use` in one assistant message
/// must be answered by every `tool_result` in the immediately following
/// message.** Missing one, extra one, or splitting across two messages
/// rejects the whole request.
///
/// Easy to violate — the typical mistake is pushing each tool result as its
/// own turn, which feels natural but makes the second result start a new
/// message. So this is a pure function you can self-check before send,
/// instead of waiting for a provider 400.
/// Drop trailing turns that "issued a tool call but have no result"; return
/// how many were dropped.
///
/// # Why it is needed
///
/// Crashes are most likely **while a tool is running** — the assistant turn
/// is already on disk, the result is not. The log therefore ends with a
/// `tool_use` and no `tool_result`. Restore as-is and the next request goes
/// out with an unanswered `tool_use`; the provider 400s, and its message
/// index does not match local turns, so debugging is painful.
///
/// # Why drop instead of inventing a result
///
/// Inventing an "interrupted last time" result looks gentler, but that is
/// **fake evidence** in context: the model will treat it as real and think
/// the work already happened. After a drop, the model re-issues the call —
/// which is what actually happened.
///
/// Keep dropping from the tail until pairing is valid: one crash can truncate
/// several turns at once.
pub fn truncate_to_valid_pairing(turns: &mut Vec<Turn>) -> usize {
    let before = turns.len();
    while !turns.is_empty() {
        let refs: Vec<&Turn> = turns.iter().collect();
        if validate_tool_pairing(&refs).is_ok() {
            break;
        }
        turns.pop();
    }
    before - turns.len()
}

pub fn validate_tool_pairing(turns: &[&Turn]) -> Result<(), PairingError> {
    let mut pending: Vec<&str> = Vec::new();

    for turn in turns {
        let calls: Vec<&str> = turn.tool_call_ids().collect();
        let results: Vec<&str> = turn.tool_result_call_ids().collect();

        if !calls.is_empty() {
            // Previous batch still unanswered, and a new call is issued
            if !pending.is_empty() {
                return Err(PairingError::MissingResults {
                    call_ids: pending.iter().map(|s| (*s).to_string()).collect(),
                });
            }
            pending = calls;
        }

        if !results.is_empty() {
            if pending.is_empty() {
                return Err(PairingError::OrphanResult {
                    call_id: results[0].to_string(),
                });
            }
            if results.len() != pending.len() {
                return Err(PairingError::CountMismatch {
                    calls: pending.len(),
                    results: results.len(),
                });
            }
            for r in &results {
                if !pending.contains(r) {
                    return Err(PairingError::OrphanResult {
                        call_id: (*r).to_string(),
                    });
                }
            }
            pending.clear();
        }
    }

    if !pending.is_empty() {
        return Err(PairingError::MissingResults {
            call_ids: pending.iter().map(|s| (*s).to_string()).collect(),
        });
    }
    Ok(())
}

/// Tool registry: name → definition.
///
/// Built once at session start, then shared as an immutable snapshot — that
/// saves memory and keeps the tool prefix **byte-stable** within a session
/// (the cache-hit premise).
#[derive(Debug, Clone, Default)]
pub struct ToolRegistry {
    specs: Vec<ToolSpec>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a tool. Same name overwrites the old definition.
    pub fn register(&mut self, spec: ToolSpec) {
        match self.specs.iter_mut().find(|s| s.name == spec.name) {
            Some(slot) => *slot = spec,
            None => self.specs.push(spec),
        }
    }

    pub fn get(&self, name: &str) -> Option<&ToolSpec> {
        self.specs.iter().find(|s| s.name.as_ref() == name)
    }

    pub fn len(&self) -> usize {
        self.specs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// Remove a tool from the registry.
    ///
    /// Note: this changes the tool prefix and invalidates the KV cache. Call only at a session boundary.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.specs.len();
        self.specs.retain(|s| s.name.as_ref() != name);
        self.specs.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Block, Role};

    fn spec(name: &str) -> ToolSpec {
        ToolSpec::new(name, "description", "{}")
    }

    #[test]
    fn registry_registers_and_looks_up() {
        let mut r = ToolRegistry::new();
        r.register(spec("read"));
        r.register(spec("write"));
        assert_eq!(r.len(), 2);
        assert!(r.get("read").is_some());
        assert!(r.get("nope").is_none());
    }

    #[test]
    fn re_registering_overwrites_instead_of_duplicating() {
        let mut r = ToolRegistry::new();
        r.register(spec("read"));
        r.register(ToolSpec::new("read", "new description", "{}"));
        assert_eq!(r.len(), 1);
        assert_eq!(
            r.get("read").unwrap().description.as_ref(),
            "new description"
        );
    }

    #[test]
    fn registry_order_is_insertion_order_not_sorted() {
        // Registry keeps insertion order; sorting happens at render (see prompt::render_tool_block).
        // That split decouples "register order" from "on-the-wire bytes".
        let mut r = ToolRegistry::new();
        r.register(spec("zebra"));
        r.register(spec("alpha"));
        assert_eq!(r.specs()[0].name.as_ref(), "zebra");
    }

    #[test]
    fn remove_reports_whether_anything_was_removed() {
        let mut r = ToolRegistry::new();
        r.register(spec("read"));
        assert!(r.remove("read"));
        assert!(!r.remove("read"));
        assert!(r.is_empty());
    }

    #[test]
    fn short_content_is_not_truncated() {
        let p = TruncationPolicy::default();
        let (out, truncated) = p.apply("hello");
        assert_eq!(out, "hello");
        assert!(!truncated);
    }

    #[test]
    fn long_content_keeps_head_and_tail() {
        let p = TruncationPolicy {
            head_bytes: 10,
            tail_bytes: 10,
        };
        let content = format!("{}{}{}", "A".repeat(100), "MIDDLE", "Z".repeat(100));
        let (out, truncated) = p.apply(&content);
        assert!(truncated);
        assert!(out.starts_with("AAAAAAAAAA"));
        assert!(out.ends_with("ZZZZZZZZZZ"));
        assert!(out.contains("omitted"));
        assert!(out.len() < content.len());
    }

    #[test]
    fn truncation_never_splits_a_multibyte_character() {
        // Chinese and emoji must cut on char boundaries, or you get invalid UTF-8 / garbage
        let p = TruncationPolicy {
            head_bytes: 7,
            tail_bytes: 7,
        };
        let content = "中文内容🎯".repeat(50);
        let (out, truncated) = p.apply(&content);
        assert!(truncated);
        // Parsing back as &str is itself proof the cut did not split a character
        assert!(out.contains("omitted"));
    }

    #[test]
    fn truncation_boundary_exactly_at_limit() {
        let p = TruncationPolicy {
            head_bytes: 5,
            tail_bytes: 5,
        };
        let (_, truncated) = p.apply(&"x".repeat(10));
        assert!(!truncated, "exactly at the limit must not truncate");
        let (_, truncated) = p.apply(&"x".repeat(11));
        assert!(truncated);
    }

    #[test]
    fn outcome_helpers_set_the_error_flag() {
        assert!(!ToolOutcome::ok("c1", "fine").is_error);
        assert!(ToolOutcome::error("c1", "boom").is_error);
    }

    // ── Message-assembly legality ──

    fn call_turn(ids: &[&str]) -> Turn {
        let blocks: Vec<Block> = ids
            .iter()
            .map(|id| Block::ToolCall {
                id: (*id).into(),
                name: "t".into(),
                args: "{}".into(),
            })
            .collect();
        Turn::new(Role::Assistant, blocks, 1)
    }

    fn result_turn(ids: &[&str]) -> Turn {
        let blocks: Vec<Block> = ids
            .iter()
            .map(|id| Block::ToolResult {
                call_id: (*id).into(),
                content: "ok".into(),
                is_error: false,
            })
            .collect();
        Turn::new(Role::Tool, blocks, 1)
    }

    #[test]
    fn valid_single_pairing_passes() {
        let turns = [call_turn(&["c1"]), result_turn(&["c1"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert_eq!(validate_tool_pairing(&refs), Ok(()));
    }

    #[test]
    fn valid_parallel_pairing_passes_when_results_share_one_turn() {
        // Correct shape: two calls + two results in the same message
        let turns = [call_turn(&["c1", "c2"]), result_turn(&["c1", "c2"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert_eq!(validate_tool_pairing(&refs), Ok(()));
    }

    #[test]
    fn results_split_across_turns_are_rejected() {
        // This is the 400 the end-to-end test hit:
        // two calls, two results, but results split across two messages
        let turns = [
            call_turn(&["c1", "c2"]),
            result_turn(&["c1"]),
            result_turn(&["c2"]),
        ];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert!(matches!(
            validate_tool_pairing(&refs),
            Err(PairingError::CountMismatch {
                calls: 2,
                results: 1
            })
        ));
    }

    #[test]
    fn missing_result_is_rejected() {
        let turns = [call_turn(&["c1", "c2"]), result_turn(&["c1"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert!(validate_tool_pairing(&refs).is_err());
    }

    #[test]
    fn orphan_result_is_rejected() {
        let turns = [call_turn(&["c1"]), result_turn(&["c2"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert_eq!(
            validate_tool_pairing(&refs),
            Err(PairingError::OrphanResult {
                call_id: "c2".into()
            })
        );
    }

    #[test]
    fn result_without_any_preceding_call_is_rejected() {
        let turns = [result_turn(&["c1"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert!(matches!(
            validate_tool_pairing(&refs),
            Err(PairingError::OrphanResult { .. })
        ));
    }

    #[test]
    fn new_calls_before_answering_the_previous_batch_are_rejected() {
        let turns = [call_turn(&["c1"]), call_turn(&["c2"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert!(matches!(
            validate_tool_pairing(&refs),
            Err(PairingError::MissingResults { .. })
        ));
    }

    #[test]
    fn dangling_call_at_the_end_is_rejected() {
        let turns = [call_turn(&["c1"])];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert_eq!(
            validate_tool_pairing(&refs),
            Err(PairingError::MissingResults {
                call_ids: vec!["c1".into()]
            })
        );
    }

    #[test]
    fn plain_conversation_without_tools_passes() {
        let turns = [crate::Turn::user("hi"), crate::Turn::assistant("hello")];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert_eq!(validate_tool_pairing(&refs), Ok(()));
    }

    #[test]
    fn sequential_tool_batches_are_allowed() {
        // Answering one batch, then issuing the next, is legal
        let turns = [
            call_turn(&["c1"]),
            result_turn(&["c1"]),
            call_turn(&["c2"]),
            result_turn(&["c2"]),
        ];
        let refs: Vec<&crate::Turn> = turns.iter().collect();
        assert_eq!(validate_tool_pairing(&refs), Ok(()));
    }

    #[test]
    fn empty_history_is_valid() {
        assert_eq!(validate_tool_pairing(&[]), Ok(()));
    }
}
