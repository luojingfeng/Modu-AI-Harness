//! Session history: immutable prefix + mutable tail.
//!
//! Split into two parts so two opposite needs can both be cheap:
//! - **Cheap append** → tail is a `Vec`, amortized O(1)
//! - **Cheap share and compact** → prefix is `Arc<[Turn]>`; clone and wholesale replace are O(1)
//!
//! Compaction **does not mutate** the old prefix; it replaces it with a new `Arc`.
//! A forked subagent can keep holding the old prefix safely — that is structural sharing.
//!
//! Token counts are cached (not summed on every walk) because compaction decisions
//! query them often, and history can be hundreds of thousands of tokens.

use std::sync::Arc;

use crate::turn::Turn;

/// Session history snapshot.
#[derive(Debug, Clone, Default)]
pub struct History {
    prefix: Arc<[Turn]>,
    prefix_tokens: u64,
    recent: Vec<Arc<Turn>>,
    recent_tokens: u64,
}

impl History {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current turn count (prefix + tail).
    pub fn len(&self) -> usize {
        self.prefix.len() + self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.prefix.is_empty() && self.recent.is_empty()
    }

    /// Sum of tokens across all turns. O(1) — compaction triggers ask every turn, so this cannot walk.
    pub fn total_tokens(&self) -> u64 {
        self.prefix_tokens + self.recent_tokens
    }

    pub fn prefix_tokens(&self) -> u64 {
        self.prefix_tokens
    }

    pub fn recent_tokens(&self) -> u64 {
        self.recent_tokens
    }

    /// Compacted stable prefix. Cloning it is O(1); share it with a subagent as-is.
    pub fn prefix(&self) -> &Arc<[Turn]> {
        &self.prefix
    }

    /// Inherit another history's prefix.
    ///
    /// Used when forking a sub-agent: clone one `Arc`, **copy no message bytes**.
    /// That is why a sub-agent's memory cost is negligible — ten children share
    /// the same parent context; the only extra is each child's own tail.
    ///
    /// Token counts must be recomputed: `Arc<[Turn]>` shares the allocation, not the count.
    pub fn inherit_prefix(&mut self, prefix: Arc<[Turn]>) {
        self.prefix_tokens = prefix.iter().map(|t| u64::from(t.tokens())).sum();
        self.prefix = prefix;
    }

    /// Append a turn to the tail.
    pub fn push(&mut self, turn: Turn) {
        self.recent_tokens += u64::from(turn.tokens());
        self.recent.push(Arc::new(turn));
    }

    /// Walk all turns in order: prefix first, then tail.
    pub fn iter(&self) -> impl Iterator<Item = &Turn> {
        self.prefix
            .iter()
            .chain(self.recent.iter().map(|t| t.as_ref()))
    }

    /// Apply one compaction.
    ///
    /// `keep_from` is an index **over all turns** (prefix + tail): turns before it
    /// are replaced by `new_prefix`, turns after it are kept as-is. Pass
    /// [`crate::find_cut_point`]'s return value directly — an earlier version made
    /// the caller subtract prefix length, which was easy to get wrong and silently
    /// dropped data when it was.
    ///
    /// Caller must ensure `keep_from` is a legal cut (summarized side does not
    /// split a tool-call group). Out-of-range values are clamped, never panic.
    pub fn compact(&mut self, new_prefix: Arc<[Turn]>, keep_from: usize) {
        // Cut lands inside the old prefix (keep_from < prefix len) → keep the whole tail
        let drop = keep_from
            .saturating_sub(self.prefix.len())
            .min(self.recent.len());
        let dropped: u64 = self.recent[..drop]
            .iter()
            .map(|t| u64::from(t.tokens()))
            .sum();
        self.recent.drain(..drop);
        self.recent_tokens -= dropped;

        self.prefix_tokens = new_prefix.iter().map(|t| u64::from(t.tokens())).sum();
        self.prefix = new_prefix;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_of(tokens: u32) -> Turn {
        // Explicit token counts so estimate logic does not interfere with history-structure tests
        Turn::new(crate::Role::User, [crate::Block::Text("x".into())], tokens)
    }

    #[test]
    fn new_history_is_empty() {
        let h = History::new();
        assert!(h.is_empty());
        assert_eq!(h.len(), 0);
        assert_eq!(h.total_tokens(), 0);
    }

    #[test]
    fn push_accumulates_tokens() {
        let mut h = History::new();
        h.push(turn_of(100));
        h.push(turn_of(50));
        assert_eq!(h.len(), 2);
        assert_eq!(h.total_tokens(), 150);
        assert_eq!(h.recent_tokens(), 150);
        assert_eq!(h.prefix_tokens(), 0);
    }

    #[test]
    fn iter_preserves_order_across_prefix_and_recent() {
        let mut h = History::new();
        h.push(Turn::user("first"));
        h.push(Turn::assistant("second"));
        // Compact the first two turns into the prefix; tail is empty
        let prefix: Arc<[Turn]> = Arc::from([turn_of(10), turn_of(20)]);
        h.compact(prefix, 2);
        h.push(Turn::user("third"));

        let texts: Vec<String> = h
            .iter()
            .map(|t| match &t.blocks()[0] {
                crate::Block::Text(s) => s.to_string(),
                _ => String::new(),
            })
            .collect();
        assert_eq!(texts.len(), 3);
        assert_eq!(texts[2], "third");
    }

    #[test]
    fn compact_replaces_prefix_and_drops_recent_head() {
        let mut h = History::new();
        for _ in 0..5 {
            h.push(turn_of(100));
        }
        assert_eq!(h.total_tokens(), 500);

        // Summarize 3 turns (300 tokens) into the prefix; keep 2 tail turns
        let prefix: Arc<[Turn]> = Arc::from([turn_of(30), turn_of(40)]); // 70 tokens after summary
        h.compact(prefix, 3);

        assert_eq!(h.len(), 2 + 2); // 2 prefix turns + 2 tail turns
        assert_eq!(h.prefix_tokens(), 70);
        assert_eq!(h.recent_tokens(), 200);
        assert_eq!(h.total_tokens(), 270);
    }

    #[test]
    fn compact_beyond_recent_len_is_clamped_not_panicking() {
        let mut h = History::new();
        h.push(turn_of(100));
        let prefix: Arc<[Turn]> = Arc::from([turn_of(10)]);
        h.compact(prefix, 99); // out of range: empty the tail, do not panic
        assert_eq!(h.recent_tokens(), 0);
        assert_eq!(h.total_tokens(), 10);
    }

    #[test]
    fn prefix_clone_shares_the_same_allocation() {
        // Structural-sharing guarantee: cloned history and prefix point at the same
        // allocation — the premise that a subagent fork copies nothing.
        let mut h = History::new();
        for _ in 0..3 {
            h.push(turn_of(10));
        }
        let prefix: Arc<[Turn]> = Arc::from([turn_of(1)]);
        h.compact(prefix, 3);

        let forked = h.clone();
        assert!(Arc::ptr_eq(h.prefix(), forked.prefix()));
    }

    #[test]
    fn compacting_one_history_does_not_affect_a_fork() {
        // After a fork, parent keeps compacting; the child's old prefix must stay intact.
        let mut parent = History::new();
        for _ in 0..4 {
            parent.push(turn_of(100));
        }
        let parent_prefix: Arc<[Turn]> = Arc::from([turn_of(10)]);
        parent.compact(parent_prefix, 4); // summarize all 4 turns

        let fork = parent.clone();
        let fork_tokens_before = fork.total_tokens();
        let fork_len_before = fork.len();

        // Parent keeps evolving
        let newer_prefix: Arc<[Turn]> = Arc::from([turn_of(5), turn_of(5)]);
        parent.compact(newer_prefix, 2);

        assert_eq!(fork.total_tokens(), fork_tokens_before);
        assert_eq!(fork.len(), fork_len_before);
    }

    #[test]
    fn cut_point_inside_existing_prefix_leaves_the_tail_intact() {
        // keep_from inside the old prefix (summary range shrinks) must not delete the tail —
        // that is why saturating_sub exists; getting it wrong silently drops conversation data.
        let mut h = History::new();
        h.push(turn_of(100));
        h.push(turn_of(200));
        h.push(turn_of(300));

        // Summarize turn 0; tail is r1 + r2
        let first: Arc<[Turn]> = Arc::from([turn_of(10), turn_of(10), turn_of(10)]);
        h.compact(first, 1);
        assert_eq!(h.recent_tokens(), 500);

        // Compact again, but the cut (1) is inside the old prefix (3 turns) → tail must stay
        let second: Arc<[Turn]> = Arc::from([turn_of(5)]);
        h.compact(second, 1);

        assert_eq!(h.recent_tokens(), 500);
        assert_eq!(h.prefix_tokens(), 5);
    }

    #[test]
    fn inherited_prefix_shares_the_parents_allocation() {
        // Core fork guarantee: the child "sees" the parent's context without copying a byte
        let mut parent = History::new();
        let prefix: Arc<[Turn]> = Arc::from([turn_of(100), turn_of(200)]);
        parent.compact(prefix, 0);

        let mut child = History::new();
        child.inherit_prefix(parent.prefix().clone());

        assert!(Arc::ptr_eq(parent.prefix(), child.prefix()));
        // Token count must be recomputed (Arc shares the allocation, not the count)
        assert_eq!(child.total_tokens(), 300);
        assert_eq!(child.prefix_tokens(), 300);
    }

    #[test]
    fn child_keeps_its_inherited_prefix_after_the_parent_recompacts() {
        // When the parent keeps compacting, the prefix the child already inherited must stay —
        // that is the point of producing a new prefix instead of mutating the old one
        let mut parent = History::new();
        let first: Arc<[Turn]> = Arc::from([turn_of(100)]);
        parent.compact(first, 0);

        let mut child = History::new();
        child.inherit_prefix(parent.prefix().clone());
        let child_tokens_before = child.total_tokens();

        let second: Arc<[Turn]> = Arc::from([turn_of(7), turn_of(8)]);
        parent.compact(second, 0);

        assert_eq!(child.total_tokens(), child_tokens_before);
        assert_eq!(
            child.prefix_tokens(),
            100,
            "child should still see the parent's old prefix"
        );
    }

    #[test]
    fn child_can_extend_its_own_tail_without_touching_the_parent() {
        let mut parent = History::new();
        let prefix: Arc<[Turn]> = Arc::from([turn_of(50)]);
        parent.compact(prefix, 0);

        let mut child = History::new();
        child.inherit_prefix(parent.prefix().clone());
        child.push(turn_of(30));

        assert_eq!(child.total_tokens(), 80);
        assert_eq!(
            parent.total_tokens(),
            50,
            "parent must not be affected by the child's append"
        );
    }

    #[test]
    fn cloned_turn_inside_recent_shares_allocation() {
        let mut h = History::new();
        h.push(turn_of(42));
        let snapshot = h.clone();
        // Tail elements are Arc<Turn>; cloning history must not copy turn contents
        assert_eq!(snapshot.recent[0].tokens(), 42);
        assert!(Arc::ptr_eq(&h.recent[0], &snapshot.recent[0]));
    }
}
