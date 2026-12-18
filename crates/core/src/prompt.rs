//! Prompt segments and cache fingerprints.
//!
//! # Why prefix stability is a cache prerequisite
//!
//! DeepSeek and Anthropic prefix caches **match by byte prefix**: one different
//! byte at the start of the request makes everything after that position a miss,
//! at roughly a 10× price difference.
//!
//! So "the same logical content" must produce "the same bytes". The most hidden
//! breaker is **collection iteration order**: `HashMap` order changes per process,
//! so the same tool set serializes to different bytes across requests, the cache
//! silently misses, and it is extremely hard to debug. This module makes every
//! prefix-affecting render deterministic.
//!
//! # Layers
//!
//! | Layer | Content | How often it changes |
//! |-------|---------|----------------------|
//! | L0 System | system prompt + skill catalog | stable within a session |
//! | L1 Tools | tool definitions | stable within a session (dynamic MCP attach breaks it) |
//! | L2 Project | CLAUDE.md, git status | may change each turn |
//! | L3 Conversation | conversation messages | grows naturally (prefix still hits) |

use std::sync::Arc;

/// The four prompt layers. Used for fingerprint attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Segment {
    /// L0: system prompt and skill catalog.
    System,
    /// L1: tool definitions.
    Tools,
    /// L2: project context.
    Project,
    /// L3: conversation messages.
    Conversation,
}

impl Segment {
    /// Stable short name for logs and alerts.
    pub fn as_str(self) -> &'static str {
        match self {
            Segment::System => "L0.system",
            Segment::Tools => "L1.tools",
            Segment::Project => "L2.project",
            Segment::Conversation => "L3.conversation",
        }
    }
}

/// Tool definition. Schema stays a pre-serialized string — core does not touch serde.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: Arc<str>,
    pub description: Arc<str>,
    pub schema: Arc<str>,
}

impl ToolSpec {
    pub fn new(
        name: impl Into<Arc<str>>,
        description: impl Into<Arc<str>>,
        schema: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            schema: schema.into(),
        }
    }
}

/// Deterministically render the tool-definition block.
///
/// **Sort by name** is a hard requirement, not a style preference: the slice
/// order from the caller may come from registry walk, MCP handshake, or
/// concurrent attach completion — none of them are stable. Sorting normalizes
/// "the same tool set" into "the same byte string".
pub fn render_tool_block(tools: &[ToolSpec]) -> String {
    let mut sorted: Vec<&ToolSpec> = tools.iter().collect();
    sorted.sort_by(|a, b| a.name.as_ref().cmp(b.name.as_ref()));

    let mut out = String::with_capacity(
        sorted
            .iter()
            .map(|t| t.name.len() + t.description.len() + t.schema.len() + 3)
            .sum(),
    );
    for t in sorted {
        out.push_str(&t.name);
        out.push('\n');
        out.push_str(&t.description);
        out.push('\n');
        out.push_str(&t.schema);
        out.push('\n');
    }
    out
}

/// FNV-1a 64-bit hash.
///
/// Deliberately not `std`'s `DefaultHasher`: that algorithm is not promised
/// stable across Rust versions, and cache fingerprints must stay comparable
/// after process restart and version upgrade — change the hash and every
/// historical baseline dies, so attribution is gone.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Fingerprints of prefix segments. Used to find who caused a cache miss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefixFingerprint {
    pub system: u64,
    pub tools: u64,
    pub project: u64,
}

impl PrefixFingerprint {
    pub fn of(system: &str, tools: &str, project: &str) -> Self {
        Self {
            system: fnv1a(system.as_bytes()),
            tools: fnv1a(tools.as_bytes()),
            project: fnv1a(project.as_bytes()),
        }
    }

    /// Compare with the previous round; return the **first** segment that changed.
    ///
    /// Check L0 → L1 → L2 because an earlier segment change invalidates more
    /// suffix and costs more. That attribution is far more useful than a bare
    /// "cache miss": it points at which layer to fix.
    pub fn first_divergence(&self, prev: &Self) -> Option<Segment> {
        if self.system != prev.system {
            return Some(Segment::System);
        }
        if self.tools != prev.tools {
            return Some(Segment::Tools);
        }
        if self.project != prev.project {
            return Some(Segment::Project);
        }
        None
    }
}

/// Frozen stable prefix (L0 + L1).
///
/// Render once, reuse via `Arc`: the tool block can be tens of thousands of
/// tokens, and re-sorting/concatenating every turn is wasted CPU; more
/// importantly, reusing the same `Arc<str>` is what guarantees identical bytes.
#[derive(Debug, Clone)]
pub struct FrozenPrefix {
    system: Arc<str>,
    tools: Arc<str>,
}

impl FrozenPrefix {
    /// Build from tool definitions; rendering is deterministic.
    pub fn new(system: impl Into<Arc<str>>, tools: &[ToolSpec]) -> Self {
        Self {
            system: system.into(),
            tools: Arc::from(render_tool_block(tools)),
        }
    }

    pub fn system(&self) -> &str {
        &self.system
    }

    pub fn tools(&self) -> &str {
        &self.tools
    }

    /// Concatenate the stable prefix actually sent in the request.
    pub fn render(&self) -> String {
        let mut out = String::with_capacity(self.system.len() + self.tools.len() + 1);
        out.push_str(&self.system);
        out.push('\n');
        out.push_str(&self.tools);
        out
    }
}

/// One prefix-cache effectiveness observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheObservation {
    /// Total prompt tokens in this request.
    pub prompt_tokens: u64,
    /// Of those, the portion that hit cache.
    pub cache_read_tokens: u64,
}

impl CacheObservation {
    /// Tokens that missed cache.
    ///
    /// Bound by `min(prev prompt, this prompt)`: prefix cache can cover at most
    /// the shared length of two rounds; counting beyond that inflates miss.
    pub fn missed(&self, prev_prompt_tokens: u64) -> u64 {
        let cacheable = prev_prompt_tokens.min(self.prompt_tokens);
        cacheable.saturating_sub(self.cache_read_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools(ordered: &[(&str, &str)]) -> Vec<ToolSpec> {
        ordered
            .iter()
            .map(|(n, d)| ToolSpec::new(*n, *d, "{}"))
            .collect()
    }

    #[test]
    fn tool_rendering_is_order_independent() {
        // Cache-hit premise: the same tool set must emit the same bytes regardless of register order
        let a = tools(&[
            ("read", "read a file"),
            ("write", "write a file"),
            ("bash", "run a command"),
        ]);
        let b = tools(&[
            ("bash", "run a command"),
            ("read", "read a file"),
            ("write", "write a file"),
        ]);
        let c = tools(&[
            ("write", "write a file"),
            ("bash", "run a command"),
            ("read", "read a file"),
        ]);

        assert_eq!(render_tool_block(&a), render_tool_block(&b));
        assert_eq!(render_tool_block(&b), render_tool_block(&c));
    }

    #[test]
    fn tool_rendering_distinguishes_different_sets() {
        let a = tools(&[("read", "read a file")]);
        let b = tools(&[("read", "read a file"), ("write", "write a file")]);
        assert_ne!(render_tool_block(&a), render_tool_block(&b));
    }

    #[test]
    fn tool_rendering_notices_metadata_changes() {
        // A description change must change the prefix — that is why "edit one tool
        // description invalidates the whole cache", and what attribution should point at
        let a = tools(&[("read", "read a file")]);
        let b = tools(&[("read", "read file contents")]);
        assert_ne!(render_tool_block(&a), render_tool_block(&b));
    }

    #[test]
    fn empty_tool_list_renders_empty() {
        assert_eq!(render_tool_block(&[]), "");
    }

    #[test]
    fn fnv1a_is_deterministic_and_distinguishes_inputs() {
        assert_eq!(fnv1a(b"hello"), fnv1a(b"hello"));
        assert_ne!(fnv1a(b"hello"), fnv1a(b"hellp"));
        assert_ne!(fnv1a(b""), fnv1a(b"\0"));
    }

    #[test]
    fn fnv1a_has_known_reference_value() {
        // Pin the algorithm: this magic is FNV-1a 64 of the empty string.
        // If someone swaps the hash, this fails so historical fingerprints do not silently rot.
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn fingerprint_reports_no_divergence_for_identical_prefix() {
        let a = PrefixFingerprint::of("sys", "tools", "proj");
        let b = PrefixFingerprint::of("sys", "tools", "proj");
        assert_eq!(a.first_divergence(&b), None);
    }

    #[test]
    fn fingerprint_locates_the_changed_layer() {
        let base = PrefixFingerprint::of("sys", "tools", "proj");

        let sys_changed = PrefixFingerprint::of("SYS", "tools", "proj");
        assert_eq!(sys_changed.first_divergence(&base), Some(Segment::System));

        let tools_changed = PrefixFingerprint::of("sys", "TOOLS", "proj");
        assert_eq!(tools_changed.first_divergence(&base), Some(Segment::Tools));

        let proj_changed = PrefixFingerprint::of("sys", "tools", "PROJ");
        assert_eq!(proj_changed.first_divergence(&base), Some(Segment::Project));
    }

    #[test]
    fn fingerprint_reports_the_earliest_changed_layer() {
        // When several layers change at once, point at the earliest — it invalidates the most suffix
        let base = PrefixFingerprint::of("sys", "tools", "proj");
        let both = PrefixFingerprint::of("sys", "TOOLS", "PROJ");
        assert_eq!(both.first_divergence(&base), Some(Segment::Tools));
    }

    #[test]
    fn frozen_prefix_keeps_bytes_stable_across_renders() {
        let p = FrozenPrefix::new("system", &tools(&[("b", "B"), ("a", "A")]));
        assert_eq!(p.render(), p.render());
        // Bytes match a prefix built from a different register order
        let q = FrozenPrefix::new("system", &tools(&[("a", "A"), ("b", "B")]));
        assert_eq!(p.render(), q.render());
    }

    #[test]
    fn cache_observation_counts_only_cacheable_tokens_as_missed() {
        // Prev 1000, this 1500, hit 800 → cacheable span is only 1000,
        // so miss = 1000 - 800 = 200, not 1500 - 800 = 700
        let obs = CacheObservation {
            prompt_tokens: 1500,
            cache_read_tokens: 800,
        };
        assert_eq!(obs.missed(1000), 200);
    }

    #[test]
    fn cache_observation_never_underflows() {
        // Hits above the cacheable span (provider accounting drift or jitter) must not panic
        let obs = CacheObservation {
            prompt_tokens: 500,
            cache_read_tokens: 900,
        };
        assert_eq!(obs.missed(1000), 0);
    }

    #[test]
    fn full_cache_hit_reports_zero_missed() {
        let obs = CacheObservation {
            prompt_tokens: 1000,
            cache_read_tokens: 1000,
        };
        assert_eq!(obs.missed(1000), 0);
    }
}
