//! Context-compaction decisions: when to compact, and where to cut.
//!
//! This module only decides; it does not summarize (summarization is I/O, provider layer).

use crate::turn::Turn;

/// Explicit estimates for an opt-in elapsed-time objective. These are not
/// provider measurements. Integer microseconds keep the configuration exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionLatencyEstimate {
    pub summary_ms: u64,
    pub input_us_per_token: u64,
    pub remaining_rounds: u32,
    pub cache_rebuild_ms: u64,
    pub summary_tokens: u64,
}

impl CompactionLatencyEstimate {
    /// Compare projected input work saved with the extra summary/cache work.
    /// Unknown/invalid estimates and arithmetic overflow fail conservatively.
    pub fn worthwhile(&self, tokens_to_summarize: u64) -> bool {
        if self.summary_ms == 0
            || self.input_us_per_token == 0
            || self.remaining_rounds == 0
            || self.summary_tokens == 0
        {
            return false;
        }
        let saved_tokens = tokens_to_summarize.saturating_sub(self.summary_tokens);
        let Some(saved_us) = u128::from(saved_tokens)
            .checked_mul(u128::from(self.input_us_per_token))
            .and_then(|per_round| per_round.checked_mul(u128::from(self.remaining_rounds)))
        else {
            return false;
        };
        let cost_us = (u128::from(self.summary_ms) + u128::from(self.cache_rebuild_ms)) * 1000;
        saved_us > cost_us
    }
}

/// Compaction policy parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionPolicy {
    /// Headroom below the window cap. Remaining space under this forces compact —
    /// the reserve is for "compaction itself" and "the next reply".
    pub reserve_tokens: u64,
    /// Recent tokens to keep after compaction.
    pub keep_recent_tokens: u64,
    /// Minimum turns between two compactions, to avoid jittery back-to-back compact.
    pub min_turns_between: u32,
    /// Minimum **effective** tokens worth compacting.
    ///
    /// The summary **itself costs one model request**. If it only frees tens of
    /// tokens, the compact is a net loss — we have seen "freed 3 tokens" billed
    /// as a full round-trip. This applies to proactive cost optimization;
    /// window pressure bypasses economic gates but still requires a legal cut.
    ///
    /// # Why "effective" instead of "raw"
    ///
    /// Token counts in the criterion are first scaled by cache hit rate (see
    /// [`crate::Session::observe_cache`]). Prefix cache prices cached content at
    /// **0.1×**, so dropping D tokens actually saves `(1 − 0.9h)·D` per turn:
    ///
    /// - hit rate 0: saving D is saving D;
    /// - hit rate 96%: dropping 1000 tokens saves 136 per turn.
    ///
    /// Comparing raw tokens to a fixed threshold is **assuming hit rate is always
    /// 0** — so on a well-cached long task it lets through a compact that "freed
    /// a lot of tokens" but is a net loss because it knocks the kept span out of
    /// cache: kept span K is paid at full price on the next request, while the
    /// per-turn saving is only 0.136·D.
    ///
    /// Unknown hit rate is treated as 0, matching behavior before this rule —
    /// conservative, without introducing new uncertainty.
    pub min_payoff_tokens: u64,
    /// Latency ceiling: compact once the context passes this many tokens,
    /// long before the window is full.
    ///
    /// Every request re-sends (and the server re-reads) the whole context, so
    /// the time to first token grows with it even when it is cached. With a
    /// 1M window and only window pressure as the trigger, a long session spent
    /// most of its life sending hundreds of thousands of tokens per round.
    pub soft_limit: SoftLimit,
}

/// See [`CompactionPolicy::soft_limit`].
///
/// Off by default. Measured on a session-cached provider (2026-11-29,
/// deepseek-v4.1-flash, 300k-token history): a cached 300k context answered
/// in 2–5s per round, about as fast as 33k, while one compaction cost 60–90s
/// and lost detail. Opt in where context is billed or slow uncached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SoftLimit {
    /// A quarter of the window, kept between 128k and 256k tokens; none for
    /// windows small enough that this would sit above 60% of them (those are
    /// served well by the window-pressure and growth triggers).
    Auto,
    #[default]
    Off,
    Tokens(u64),
}

impl SoftLimit {
    pub fn resolve(self, window: u64) -> Option<u64> {
        match self {
            SoftLimit::Off => None,
            SoftLimit::Tokens(n) => (n > 0).then_some(n),
            SoftLimit::Auto => {
                let soft = (window / 4).clamp(128_000, 256_000);
                (soft.saturating_mul(10) <= window.saturating_mul(6)).then_some(soft)
            }
        }
    }
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            reserve_tokens: 16_384,
            keep_recent_tokens: 20_000,
            min_turns_between: 10,
            min_payoff_tokens: 500,
            soft_limit: SoftLimit::Off,
        }
    }
}

impl CompactionPolicy {
    /// Passive trigger: context is already near the window cap.
    pub fn is_full(&self, used_tokens: u64, window: u64) -> bool {
        used_tokens.saturating_add(self.reserve_tokens) > window
    }

    /// Debounce: enough turns since last compaction?
    pub fn debounce_ok(&self, turns_since_last_compaction: u32) -> bool {
        turns_since_last_compaction >= self.min_turns_between
    }
}

/// Find the compaction cut.
///
/// Returns `idx`: `turns[..idx]` should be summarized, `turns[idx..]` kept as-is.
/// 0 means **nothing to summarize** (everything must be kept); the caller should
/// abandon this compact.
///
/// Two constraints; the second wins:
/// 1. The kept span should satisfy `keep_recent_tokens` as much as possible
/// 2. The cut **must not split a tool-call group** — a result turn and its
///    issuing turn must stay on the same side. Otherwise the summary side
///    leaves a dangling `tool_call` and the provider rejects the request
///    ("tool_call_id has no matching tool result").
pub fn find_cut_point(turns: &[&Turn], keep_recent_tokens: u64) -> usize {
    let mut acc = 0u64;
    let mut idx = turns.len();

    // Accumulate from the tail until the kept span has keep_recent_tokens
    while idx > 0 && acc < keep_recent_tokens {
        idx -= 1;
        acc += u64::from(turns[idx].tokens());
    }

    // If the first turn to the right of the cut is a tool result, its issuing
    // turn was left on the left — walk back to the group boundary.
    // get() not []: idx may equal len (kept span empty); then no walk-back.
    while idx > 0 && turns.get(idx).is_some_and(|t| t.is_tool_result()) {
        idx -= 1;
    }

    // Fallback consistency: every ToolResult in the kept span must find its
    // ToolCall **in the same span**. Odd sessions (interrupt, imported history,
    // upstream bug) may leave orphan result turns; any cut then makes the
    // provider reject. Incomplete pairing → abandon this compact entirely.
    if !retained_is_self_consistent(&turns[idx..]) {
        return 0;
    }

    idx
}

/// Emergency cut point used when [`CompactionTrigger::WindowPressure`] cannot
/// shrink the request via [`find_cut_point`] because an orphan `ToolResult`
/// sits inside the kept tail.
///
/// Walks forward from the normal tail boundary to the earliest self-consistent
/// suffix (so the orphan `ToolResult` is folded into the summarized prefix),
/// falling back to `turns.len()` if no non-empty suffix is self-consistent.
pub fn find_cut_point_emergency(turns: &[&Turn], keep_recent_tokens: u64) -> usize {
    if turns.is_empty() {
        return 0;
    }
    let normal = find_cut_point(turns, keep_recent_tokens);
    if normal > 0 {
        return normal;
    }

    let mut acc = 0u64;
    let mut start = turns.len();
    while start > 0 && acc < keep_recent_tokens {
        start -= 1;
        acc += u64::from(turns[start].tokens());
    }
    while start > 0 && turns.get(start).is_some_and(|t| t.is_tool_result()) {
        start -= 1;
    }
    // Only engage emergency recovery when an orphan ToolResult actually broke
    // consistency in the tail. When the tail is already self-consistent (e.g.
    // everything legitimately fits within keep_recent_tokens), return 0.
    if retained_is_self_consistent(&turns[start..]) {
        return 0;
    }

    // Try suffixes starting after `start` to find the earliest clean boundary
    // that folds the orphan `ToolResult` into the summarized prefix without
    // splitting any remaining tool-call group.
    for candidate in (start + 1)..turns.len() {
        if turns[candidate].is_tool_result() {
            continue;
        }
        if retained_is_self_consistent(&turns[candidate..]) {
            return candidate;
        }
    }
    // Still unrecoverable (e.g. the very last turn is an orphan ToolResult):
    // summarize everything so emergency WindowPressure can proceed.
    turns.len()
}

/// Whether the kept span is self-consistent: every tool result finds its call in-span.
fn retained_is_self_consistent(retained: &[&Turn]) -> bool {
    let mut calls: Vec<&str> = Vec::new();
    for t in retained {
        calls.extend(t.tool_call_ids());
    }
    retained
        .iter()
        .flat_map(|t| t.tool_result_call_ids())
        .all(|id| calls.contains(&id))
}

/// EWMA tracker of context growth, for **predictive** compact triggers.
///
/// Passive trigger's problem is compact always happens at the worst moment:
/// context is already full, per-turn cost is max, and compact itself issues
/// another LLM request. Predictive trigger lets compact happen while there is still headroom.
#[derive(Debug, Clone)]
pub struct GrowthTracker {
    ewma: f64,
    alpha: f64,
    samples: u32,
    min_samples: u32,
}

impl Default for GrowthTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl GrowthTracker {
    pub fn new() -> Self {
        Self {
            ewma: 0.0,
            alpha: 0.3,
            samples: 0,
            min_samples: 3,
        }
    }

    pub fn with_params(alpha: f64, min_samples: u32) -> Self {
        Self {
            ewma: 0.0,
            alpha,
            samples: 0,
            min_samples,
        }
    }

    /// Observe the token delta from one turn.
    pub fn observe(&mut self, delta_tokens: u64) -> &mut Self {
        let d = delta_tokens as f64;
        if self.samples == 0 {
            self.ewma = d; // first sample initializes directly, avoiding a slow climb from 0
        } else {
            self.ewma = self.alpha * d + (1.0 - self.alpha) * self.ewma;
        }
        self.samples += 1;
        self
    }

    /// Mean tokens per turn. `None` until `min_samples` — prefer "unknown"
    /// over an aggressive prediction from one sample.
    pub fn per_turn_tokens(&self) -> Option<f64> {
        (self.samples >= self.min_samples).then_some(self.ewma)
    }

    /// At the current growth rate, how many turns remaining space can still cover.
    pub fn turns_until_full(&self, remaining_tokens: u64) -> Option<f64> {
        let per_turn = self.per_turn_tokens()?;
        (per_turn > 0.0).then_some(remaining_tokens as f64 / per_turn)
    }

    /// Whether to compact early within `lookahead_turns`.
    pub fn should_compact_within(&self, remaining_tokens: u64, lookahead_turns: u32) -> bool {
        self.turns_until_full(remaining_tokens)
            .is_some_and(|turns| turns <= f64::from(lookahead_turns))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emergency_cut_recovers_from_orphan_tool_result() {
        let t0 = Turn::user("initial context ".repeat(40));
        let orphan = Turn::new(
            crate::Role::User,
            vec![crate::Block::ToolResult {
                call_id: "missing_call".into(),
                content: "stale result".into(),
                is_error: false,
            }],
            50,
        );
        let t2 = Turn::user("fresh question after orphan");
        let turns = [&t0, &orphan, &t2];
        // Normal cut refuses because orphan sits in the kept span.
        assert_eq!(find_cut_point(&turns, 60), 0);
        // Emergency cut folds the orphan into the summarized prefix and keeps `t2`.
        assert_eq!(find_cut_point_emergency(&turns, 60), 2);
    }
    use crate::{Block, Role};

    #[test]
    fn latency_estimate_uses_remaining_work_and_summary_size_not_token_price() {
        let estimate = CompactionLatencyEstimate {
            summary_ms: 10_000,
            input_us_per_token: 100,
            remaining_rounds: 2,
            cache_rebuild_ms: 2_000,
            summary_tokens: 1_000,
        };
        assert!(
            !estimate.worthwhile(61_000),
            "equal estimated time is not a gain"
        );
        assert!(estimate.worthwhile(61_001));
        assert!(
            !CompactionLatencyEstimate {
                remaining_rounds: 1,
                ..estimate
            }
            .worthwhile(61_001)
        );
        assert!(
            !estimate.worthwhile(500),
            "a larger summary cannot save input work"
        );
        assert!(
            !CompactionLatencyEstimate {
                input_us_per_token: 0,
                ..estimate
            }
            .worthwhile(100_000)
        );
        assert!(
            !CompactionLatencyEstimate {
                input_us_per_token: u64::MAX,
                remaining_rounds: u32::MAX,
                ..estimate
            }
            .worthwhile(u64::MAX)
        );
    }

    /// Build a plain turn with a given token count.
    fn t(tokens: u32) -> Turn {
        Turn::new(Role::Assistant, [Block::Text("x".into())], tokens)
    }

    /// Build a tool-result turn answering `call_id`.
    fn tool_result(call_id: &str, tokens: u32) -> Turn {
        Turn::new(
            Role::Tool,
            [Block::ToolResult {
                call_id: call_id.into(),
                content: "r".into(),
                is_error: false,
            }],
            tokens,
        )
    }

    /// Build an assistant turn that issues one tool call.
    fn tool_call(call_id: &str, tokens: u32) -> Turn {
        tool_calls(&[call_id], tokens)
    }

    /// Build an assistant turn that issues several calls (parallel tools).
    fn tool_calls(call_ids: &[&str], tokens: u32) -> Turn {
        let blocks: Vec<Block> = call_ids
            .iter()
            .map(|id| Block::ToolCall {
                id: (*id).into(),
                name: "read".into(),
                args: "{}".into(),
            })
            .collect();
        Turn::new(Role::Assistant, blocks, tokens)
    }

    #[test]
    fn empty_history_has_no_cut() {
        assert_eq!(find_cut_point(&[], 100), 0);
    }

    #[test]
    fn keeps_everything_when_recent_budget_exceeds_history() {
        let turns = [t(50), t(50)];
        let refs: Vec<&Turn> = turns.iter().collect();
        // Want to keep 1000 tokens, but only 100 exist → nothing to summarize
        assert_eq!(find_cut_point(&refs, 1000), 0);
    }

    #[test]
    fn cuts_at_turn_boundary_accumulating_from_the_tail() {
        let turns = [t(100), t(100), t(100)];
        let refs: Vec<&Turn> = turns.iter().collect();
        // Kept span needs ≥150: from the tail t2(100) is not enough, take t1 → 200, cut at idx=1
        assert_eq!(find_cut_point(&refs, 150), 1);
    }

    #[test]
    fn zero_recent_budget_keeps_nothing() {
        let turns = [t(100), t(100)];
        let refs: Vec<&Turn> = turns.iter().collect();
        // Kept span 0 → cut at the far right; everything can be summarized (no OOB panic)
        assert_eq!(find_cut_point(&refs, 0), 2);
    }

    #[test]
    fn does_not_split_a_tool_call_from_its_result() {
        // [user, assistant(tool_call), tool(result), assistant]
        let turns = [t(100), tool_call("c1", 100), tool_result("c1", 100), t(100)];
        let refs: Vec<&Turn> = turns.iter().collect();

        // From the tail: t3(100) < 150 → take t2(result) → 200 → candidate idx=2.
        // But turns[2] is a tool result; cutting there would put assistant(tool_call)
        // on the summary side. Walk back to idx=1 so the whole tool group stays kept.
        let cut = find_cut_point(&refs, 150);
        assert_eq!(cut, 1);
        assert!(refs[cut..].iter().any(|x| x.has_tool_call()));
        assert!(!refs[..cut].iter().any(|x| x.has_tool_call()));
    }

    #[test]
    fn walks_back_over_parallel_tool_results() {
        // One assistant turn issues two calls, producing two result turns
        let turns = [
            t(10),
            tool_calls(&["c1", "c2"], 10),
            tool_result("c1", 10),
            tool_result("c2", 10),
            t(10),
        ];
        let refs: Vec<&Turn> = turns.iter().collect();

        let cut = find_cut_point(&refs, 25);
        // Wherever the candidate lands, no dangling tool_call before the cut
        assert!(!refs[..cut].iter().any(|x| x.has_tool_call()));
        // And the kept side must hold both the issuing turn and the result turns
        if refs[cut..].iter().any(|x| x.has_tool_call()) {
            assert!(refs[cut..].iter().any(|x| x.is_tool_result()));
        }
    }

    #[test]
    fn cut_point_is_stable_when_history_is_all_tool_results() {
        // Degenerate: the whole span is orphan tool results (corrupt history). Abandon compact, no panic.
        let turns = [tool_result("c1", 10), tool_result("c2", 10)];
        let refs: Vec<&Turn> = turns.iter().collect();
        assert_eq!(find_cut_point(&refs, 5), 0);
    }

    #[test]
    fn keeps_a_complete_tool_group_when_the_cut_lands_right_before_it() {
        // Complete pairing must not be abandoned because of the consistency check
        let turns = [
            t(100),
            t(100),
            tool_call("c1", 100),
            tool_result("c1", 100),
            t(100),
        ];
        let refs: Vec<&Turn> = turns.iter().collect();
        let cut = find_cut_point(&refs, 150);
        // Kept span must be self-contained: both the issuing turn and the result turn
        assert!(refs[cut..].iter().any(|x| x.has_tool_call()));
        assert!(
            refs[cut..]
                .iter()
                .any(|x| x.tool_result_call_ids().count() > 0)
        );
    }

    #[test]
    fn abandons_compaction_when_a_retained_result_has_no_matching_call() {
        // Orphan result: its issuing turn was lost earlier (interrupt, imported history, upstream bug).
        // Any cut then leaves a dangling result; the provider will reject —
        // better to abandon this compact than send a request that must fail.
        let turns = [
            tool_call("c1", 10),
            tool_result("c1", 10),
            t(10),
            tool_result("orphan", 10), // no matching issuing turn
        ];
        let refs: Vec<&Turn> = turns.iter().collect();
        assert_eq!(find_cut_point(&refs, 10), 0);
    }

    #[test]
    fn self_consistency_check_passes_when_pairs_are_inside_the_retained_part() {
        // Both ends of the pair are in the kept span → consistent, must not abandon
        let turns = [t(1000), tool_call("c1", 10), tool_result("c1", 10)];
        let refs: Vec<&Turn> = turns.iter().collect();
        // Keep budget 20 = exactly the trailing issuing turn + result turn
        let cut = find_cut_point(&refs, 20);
        assert_eq!(cut, 1);
    }

    #[test]
    fn policy_triggers_only_near_the_window_limit() {
        let p = CompactionPolicy::default(); // reserve 16_384
        assert!(!p.is_full(100_000, 200_000));
        assert!(p.is_full(190_000, 200_000)); // 190k + 16k > 200k
        assert!(p.is_full(200_000, 200_000));
    }

    #[test]
    fn policy_debounces_rapid_recompaction() {
        let p = CompactionPolicy::default(); // min_turns_between 10
        assert!(!p.debounce_ok(0));
        assert!(!p.debounce_ok(9));
        assert!(p.debounce_ok(10));
    }

    #[test]
    fn growth_tracker_needs_minimum_samples_before_predicting() {
        let mut g = GrowthTracker::new(); // min_samples 3
        assert_eq!(g.per_turn_tokens(), None);
        g.observe(1000);
        assert_eq!(g.per_turn_tokens(), None);
        g.observe(1000);
        assert_eq!(g.per_turn_tokens(), None);
        g.observe(1000);
        assert_eq!(g.per_turn_tokens(), Some(1000.0));
    }

    #[test]
    fn growth_tracker_first_sample_initialises_directly() {
        // First sample should become ewma directly, not climb slowly from 0 (that badly underestimates growth)
        let mut g = GrowthTracker::with_params(0.3, 1);
        g.observe(5000);
        assert_eq!(g.per_turn_tokens(), Some(5000.0));
    }

    #[test]
    fn growth_tracker_weights_recent_samples_more() {
        let mut g = GrowthTracker::with_params(0.5, 1);
        g.observe(1000);
        g.observe(3000);
        // 0.5*3000 + 0.5*1000 = 2000
        assert_eq!(g.per_turn_tokens(), Some(2000.0));
    }

    #[test]
    fn predicts_turns_until_full() {
        let mut g = GrowthTracker::with_params(0.3, 1);
        g.observe(1000); // 1000 tokens per turn
        assert_eq!(g.turns_until_full(10_000), Some(10.0));
        assert!(g.should_compact_within(10_000, 15)); // full in 10 turns ≤ 15-turn lookahead
        assert!(!g.should_compact_within(10_000, 5)); // full in 10 turns > 5-turn lookahead
    }

    #[test]
    fn no_prediction_before_enough_samples() {
        let mut g = GrowthTracker::new(); // min_samples 3
        g.observe(1000);
        assert_eq!(g.turns_until_full(1000), None);
        // Not enough samples: stay conservative; do not fire predictive compact
        assert!(!g.should_compact_within(1000, 100));
    }
}
