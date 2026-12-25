//! Session state: history + growth tracking + compaction decisions combined.
//!
//! This module folds "when to compact, where to cut, what state after compact"
//! into a set of pure-function decisions, so they can be exhaustively tested —
//! compaction is the easiest place in a session for silent data corruption;
//! making it testable with no I/O is a deliberate design choice.

use std::sync::Arc;

use crate::cache::{CacheBill, CacheRates};
use crate::compact::{
    CompactionLatencyEstimate, CompactionPolicy, GrowthTracker, SoftLimit, find_cut_point,
};
use crate::history::History;
use crate::turn::Turn;

/// Why compaction triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    /// Passive: context is already near the window cap.
    ///
    /// Highest priority and **ignores debounce** — hitting the window makes the
    /// next request fail outright, and debounce is only a cost optimization;
    /// they are not the same order of magnitude.
    WindowPressure,
    /// Active: at the current growth rate, the cap will be hit within the lookahead turns.
    PredictedGrowth,
    /// Active: topic has drifted; old content is unrelated to the current task, compact payoff is high.
    TopicShift,
    /// Active: the context passed the latency ceiling
    /// ([`crate::CompactionPolicy::soft_limit`]).
    SoftLimit,
}

/// Execution plan for one compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionPlan {
    /// Global cut: turns before this index should be summarized; after it, kept as-is.
    pub keep_from: usize,
    /// Tokens that will be summarized, for cost estimate and logs.
    pub tokens_to_summarize: u64,
    pub trigger: CompactionTrigger,
}

/// Session runtime state.
#[derive(Debug, Clone)]
pub struct Session {
    history: History,
    /// Latest actual prompt tokens and the matching pre-response history estimate.
    /// Includes system/tools and cached input, which the history ledger alone misses.
    prompt_observation: Option<(u64, u64)>,
    growth: GrowthTracker,
    policy: CompactionPolicy,
    latency_compaction: Option<CompactionLatencyEstimate>,
    window: u64,
    lookahead_turns: u32,
    topic_shift_threshold: f64,
    proactive_floor_ratio: f64,
    turns_since_compaction: u32,
    /// Prefix-cache hit rate of the most recent request. `None` means not yet known.
    ///
    /// Compaction uses it: the higher the hit rate, the cheaper already-cached
    /// content actually is, so compact "dropping old content" saves less. See
    /// [`CompactionPolicy::min_payoff_tokens`].
    cache_hit_rate: Option<f64>,
    /// The other side's cache pricing. Default [`CacheRates::NONE`] — see
    /// [`Self::with_cache_rates`].
    rates: CacheRates,
    /// Observed request rounds, consecutive zero-hit count, cumulative read/write.
    ///
    /// One ratio cannot answer "why no hit": the first round **must** miss
    /// (there is no prefix to reuse yet); only later can it be a real problem.
    /// Mixing both into one number sends people debugging a normal cold start.
    cache_rounds: u32,
    cache_miss_streak: u32,
    cache_read_total: u64,
    cache_write_total: u64,
    cache_fresh_total: u64,
    cache_output_total: u64,
    compactions: u64,
}

/// How many consecutive zero-hit rounds should raise an alert.
///
/// The first round must miss; the second should already hit (even if only the
/// stable prefix). 3 leaves one spare: mid-session compact, or a just-rotated
/// worker, really does start the prefix over.
pub const NEVER_HITS_ROUNDS: u32 = 3;

/// Cache health.
///
/// Exists so **both lines can be verified working**: explicit-breakpoint
/// (Anthropic) and server-automatic (DeepSeek / OpenAI). Failure is silent —
/// no error, no fallback, just every round billed at full price.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheHealth {
    /// Not enough samples (no request observed yet).
    Unknown,
    /// There are hits; normal.
    Working,
    /// Cache was written, but several consecutive rounds never read it. Prefix
    /// is jittering, or the breakpoint sits on a span that is never reused.
    NeverReads { rounds: u32 },
    /// Several consecutive rounds with zero hits, and **nothing was ever written**.
    ///
    /// Split from [`Self::NeverReads`] because **the two are fixed differently**:
    /// that one needs breakpoint layout; this one means breakpoints never reached
    /// the wire — cache policy is off, the endpoint was not recognized, or the
    /// prefix is shorter than the model's cacheable minimum. Merging them into
    /// "zero hits" sends people to debug a place that was already correct.
    ///
    /// This split only applies on lines **where writes carry a premium**:
    /// automatic-prefix-cache families (DeepSeek / OpenAI) do not report write
    /// volume by protocol, so it is always 0; treating that as evidence would
    /// diagnose a normal config as a fault.
    NothingCached { rounds: u32 },
}

impl CacheHealth {
    /// Whether the user should be alerted.
    pub fn needs_attention(self) -> bool {
        matches!(
            self,
            CacheHealth::NeverReads { .. } | CacheHealth::NothingCached { .. }
        )
    }
}

impl std::fmt::Display for CacheHealth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheHealth::Unknown => write!(f, "not enough samples"),
            CacheHealth::Working => write!(f, "working"),
            CacheHealth::NeverReads { rounds } => write!(
                f,
                "{rounds} consecutive rounds with zero hits — the prefix is jittering, \
                 or the breakpoint sits on a span that is never reused. \
                 This is silent: every round is billed at full price"
            ),
            CacheHealth::NothingCached { rounds } => write!(
                f,
                "{rounds} consecutive rounds with zero hits, and **nothing was ever written** — \
                 breakpoints never reached the wire. Check: MODU_CACHE_TTL=off, unrecognized endpoint, \
                 or prefix shorter than the model's cacheable minimum (the server skips silently). \
                 Layout is fine; do not move breakpoints. Every round is billed at full price"
            ),
        }
    }
}

impl Session {
    pub fn new(window: u64) -> Self {
        Self {
            history: History::new(),
            growth: GrowthTracker::new(),
            policy: CompactionPolicy::default(),
            latency_compaction: None,
            window,
            // Defaults: 15-turn lookahead, proactive compact floor at 40% occupancy
            lookahead_turns: 15,
            topic_shift_threshold: 0.45,
            proactive_floor_ratio: 0.40,
            turns_since_compaction: 0,
            cache_hit_rate: None,
            rates: CacheRates::NONE,
            cache_rounds: 0,
            cache_miss_streak: 0,
            cache_read_total: 0,
            cache_write_total: 0,
            cache_fresh_total: 0,
            cache_output_total: 0,
            prompt_observation: None,
            compactions: 0,
        }
    }

    /// How many times this session's history was rewritten by compaction.
    /// Unchanged means every earlier turn is still in place, so a log of
    /// them can be extended instead of rewritten.
    pub fn compactions(&self) -> u64 {
        self.compactions
    }

    /// Tell it the other side's cache pricing.
    ///
    /// # Why the default is "no cache" rather than some provider's real rates
    ///
    /// Guessing the rates wrong is **silent**: compact will allow or block under
    /// the wrong cost model, and the only symptom is the bill, visible much later.
    /// Default [`CacheRates::NONE`] exactly reproduces the criterion from before
    /// this accounting existed, i.e. "not configured = behavior unchanged", not
    /// "not configured = use some guessed rates".
    pub fn with_cache_rates(mut self, rates: CacheRates) -> Self {
        self.rates = rates;
        self
    }

    /// Update cache pricing after the session already exists (endpoint switch).
    pub fn set_cache_rates(&mut self, rates: CacheRates) {
        self.rates = rates;
    }

    /// Reset cross-provider cache telemetry and health counters on endpoint switch.
    ///
    /// Keeps conversation history and token budget intact while preventing prior
    /// provider usage from being billed under the new provider's [`CacheRates`]
    /// or falsely triggering [`CacheHealth::NothingCached`].
    pub fn reset_cache_telemetry(&mut self) {
        self.cache_hit_rate = None;
        self.cache_rounds = 0;
        self.cache_miss_streak = 0;
        self.cache_read_total = 0;
        self.cache_write_total = 0;
        self.cache_fresh_total = 0;
        self.cache_output_total = 0;
    }

    pub fn cache_rates(&self) -> CacheRates {
        self.rates
    }

    pub fn with_policy(mut self, policy: CompactionPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_latency_compaction(mut self, estimate: Option<CompactionLatencyEstimate>) -> Self {
        self.latency_compaction = estimate;
        self
    }

    pub fn set_latency_compaction(&mut self, estimate: Option<CompactionLatencyEstimate>) {
        self.latency_compaction = estimate;
    }

    pub fn with_lookahead(mut self, turns: u32) -> Self {
        self.lookahead_turns = turns;
        self
    }

    pub fn with_topic_shift_threshold(mut self, threshold: f64) -> Self {
        self.topic_shift_threshold = threshold;
        self
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    pub fn window(&self) -> u64 {
        self.window
    }

    /// 换一个上下文窗口上限（换到另一个模型/端点时）。
    ///
    /// 不重置历史或本地 token 账本；换模型后的判据立即使用新窗口。
    /// 旧端点的实际 prompt 测量失效，即便新模型的窗口大小相同也要清除。
    ///
    /// 不减半、不夹取：一个比当前占用还小的窗口是**允许**的（换到一个 128k 的端点，
    /// 手里已经握着 200k 的上下文），此时下一次判据就会要求压缩——这正是该发生的事。
    pub fn set_window(&mut self, window: u64) {
        self.window = window;
        self.prompt_observation = None;
    }

    pub fn policy(&self) -> &CompactionPolicy {
        &self.policy
    }

    /// 换掉"上下文到多大就压"的上限（`/autocompact 500K`）。
    ///
    /// 只动这一项：其余阈值是保守的默认值，用户没有要求改。下一次
    /// [`Session::decide`] 就用新值，所以命令在回合中间敲下也照样生效。
    pub fn set_soft_limit(&mut self, soft: SoftLimit) {
        self.policy.soft_limit = soft;
    }

    /// 当前的自动压缩上限。`Off` 表示只靠窗口压力触发。
    pub fn soft_limit(&self) -> SoftLimit {
        self.policy.soft_limit
    }

    pub fn turns_since_compaction(&self) -> u32 {
        self.turns_since_compaction
    }

    pub fn used_tokens(&self) -> u64 {
        let estimated = self.history.total_tokens();
        self.prompt_observation
            .map_or(estimated, |(prompt, at_request)| {
                // The response and later user/tool turns enter history after observation.
                // Add that growth exactly once; missing usage must not erase the last measurement.
                estimated.max(prompt.saturating_add(estimated.saturating_sub(at_request)))
            })
    }

    /// Append a turn and fold it into growth stats automatically.
    pub fn push(&mut self, turn: Turn) {
        self.growth.observe(u64::from(turn.tokens()));
        self.history.push(turn);
        self.turns_since_compaction = self.turns_since_compaction.saturating_add(1);
    }

    /// Whether to compact now.
    ///
    /// `topic_similarity` is computed by the caller (semantic similarity needs
    /// embeddings, which is I/O): `1.0` means the same topic as last turn,
    /// `None` means do not participate in the decision.
    pub fn decide(&self, topic_similarity: Option<f64>) -> Option<CompactionTrigger> {
        let used = self.used_tokens();

        // 1. Window pressure first, ignoring debounce and occupancy floor
        if self.policy.is_full(used, self.window) {
            return Some(CompactionTrigger::WindowPressure);
        }

        // 2. Latency ceiling: independent of the occupancy floor (a 1M window's
        //    40% floor is 400k tokens — far past where every round is slow),
        //    but debounced like the other active triggers.
        if let Some(soft) = self.policy.soft_limit.resolve(self.window)
            && used > soft
            && self.policy.debounce_ok(self.turns_since_compaction)
        {
            return Some(CompactionTrigger::SoftLimit);
        }

        // 3. Before the other active triggers, pass the occupancy floor: when context is
        //    still empty, the summary itself costs more than it saves
        let floor = (self.window as f64 * self.proactive_floor_ratio) as u64;
        if used < floor {
            return None;
        }

        // 3. Debounce: suppress active triggers if last compact was too recent
        if !self.policy.debounce_ok(self.turns_since_compaction) {
            return None;
        }

        // 4. Topic shift — old content is unrelated; compact payoff is highest
        if topic_similarity.is_some_and(|sim| sim < self.topic_shift_threshold) {
            return Some(CompactionTrigger::TopicShift);
        }

        // 5. Predictive: at the current growth rate, the cap is inside the lookahead window
        let remaining = self.window.saturating_sub(used);
        if self
            .growth
            .should_compact_within(remaining, self.lookahead_turns)
        {
            return Some(CompactionTrigger::PredictedGrowth);
        }

        None
    }

    /// Build a compaction plan. `None` means nothing to summarize right now.
    pub fn plan(&self, trigger: CompactionTrigger) -> Option<CompactionPlan> {
        let turns: Vec<&Turn> = self.history.iter().collect();
        let mut keep_from = find_cut_point(&turns, self.policy.keep_recent_tokens);
        if keep_from == 0 && trigger == CompactionTrigger::WindowPressure {
            keep_from =
                crate::compact::find_cut_point_emergency(&turns, self.policy.keep_recent_tokens);
        }
        if keep_from == 0 {
            return None; // everything must be kept; compacting would be a no-op
        }
        let tokens_to_summarize = turns[..keep_from]
            .iter()
            .map(|t| u64::from(t.tokens()))
            .sum();
        // A summary costs one model request; if it frees no space it is a net loss.
        //
        // Compare **effective** tokens, not raw: hit rate prices already-cached
        // content at the read rate, so dropping D saves (1 − (1−read_rate)·h)·D
        // per turn. Comparing raw values assumes hit rate is always 0, and on a
        // well-cached long task lets through a compact that is a net loss.
        //
        // Conversely, compact itself also pays once to **invalidate cache** (see
        // `invalidation_cost`) — counting only the gain makes compact look
        // cheaper than it is when cache is hot, which is exactly when you
        // should not touch the prefix.
        let kept: u64 = turns[keep_from..]
            .iter()
            .map(|t| u64::from(t.tokens()))
            .sum();
        let payoff = self
            .effective_payoff(tokens_to_summarize)
            .saturating_sub(self.invalidation_cost(kept));
        // Window pressure (including a local request-size rejection) needs a
        // legal smaller request regardless of projected price or time payoff.
        if trigger != CompactionTrigger::WindowPressure {
            let worthwhile = self
                .latency_compaction
                .map_or(payoff >= self.policy.min_payoff_tokens, |estimate| {
                    estimate.worthwhile(tokens_to_summarize)
                });
            if !worthwhile {
                return None;
            }
        }
        Some(CompactionPlan {
            keep_from,
            tokens_to_summarize,
            trigger,
        })
    }

    /// Record cache-hit stats from the most recent request.
    ///
    /// `read` is tokens that hit prefix cache; `prompt` is all input tokens this
    /// request. Both come from the provider (after Modu's accounting fix, `prompt`
    /// is accurate).
    ///
    /// `prompt` of 0 **does not update** the known value, rather than recording
    /// 0% — that would turn a missing-data request into a false "cache fully
    /// dead" signal and push the compact criterion back to the most conservative side.
    pub fn observe_cache(&mut self, fresh: u64, read: u64, write: u64) {
        self.observe_cache_with_output(fresh, read, write, 0);
    }

    /// Same as [`Self::observe_cache`], but also records output into the total bill.
    ///
    /// Output is recorded separately because its multiplier differs from input
    /// (Anthropic is 5×). Without it, "how much saved" would count output money
    /// as saved too, inflating a large chunk.
    pub fn observe_cache_with_output(&mut self, fresh: u64, read: u64, write: u64, output: u64) {
        let prompt = fresh.saturating_add(read).saturating_add(write);
        if prompt == 0 {
            return;
        }
        // Call before recording this response. The history anchor must match
        // the request whose usage is being observed, not a cumulative turn bill.
        self.prompt_observation = Some((prompt, self.history.total_tokens()));
        self.cache_fresh_total = self.cache_fresh_total.saturating_add(fresh);
        self.cache_output_total = self.cache_output_total.saturating_add(output);
        let rate = (read as f64 / prompt as f64).clamp(0.0, 1.0);
        self.cache_hit_rate = Some(rate);

        self.cache_rounds = self.cache_rounds.saturating_add(1);
        self.cache_read_total = self.cache_read_total.saturating_add(read);
        self.cache_write_total = self.cache_write_total.saturating_add(write);
        if read == 0 {
            self.cache_miss_streak = self.cache_miss_streak.saturating_add(1);
        } else {
            self.cache_miss_streak = 0;
        }
    }

    pub fn cache_hit_rate(&self) -> Option<f64> {
        self.cache_hit_rate
    }

    /// Whether cache is actually working.
    ///
    /// Unlike hit rate, **it knows what to compare against**: a first-round zero
    /// hit is normal (no prefix to reuse); a third-round zero hit is not.
    pub fn cache_health(&self) -> CacheHealth {
        if self.cache_rounds == 0 {
            return CacheHealth::Unknown;
        }
        if self.cache_miss_streak >= NEVER_HITS_ROUNDS {
            // Consecutive zero hits is only the symptom; next we must tell **which kind** —
            // "wrote and never read back" vs "never wrote" are fixed in opposite ways.
            //
            // The criterion only applies on lines where writes carry a premium:
            // automatic-prefix-cache families do not report write volume by protocol
            // (a miss is ordinary input), so write is always 0 there; treating that
            // as evidence would diagnose every normal config as a fault.
            return if self.rates.can_lose_money() && self.cache_write_total == 0 {
                CacheHealth::NothingCached {
                    rounds: self.cache_miss_streak,
                }
            } else {
                CacheHealth::NeverReads {
                    rounds: self.cache_miss_streak,
                }
            };
        }
        CacheHealth::Working
    }

    /// Cumulative cache-read tokens.
    pub fn cache_read_total(&self) -> u64 {
        self.cache_read_total
    }

    /// Cumulative cache-write tokens.
    pub fn cache_write_total(&self) -> u64 {
        self.cache_write_total
    }

    /// Observed request rounds.
    pub fn cache_rounds(&self) -> u32 {
        self.cache_rounds
    }

    /// Whole-session cache bill.
    ///
    /// Separate from the per-round bill: a single round is affected by "is this
    /// the first round after compact"; the total answers "was cache worth it
    /// for this whole session" — the only number comparable across sessions
    /// and the only one worth changing config over.
    pub fn cache_report(&self) -> CacheBill {
        CacheBill::new(
            self.cache_fresh_total,
            self.cache_read_total,
            self.cache_write_total,
            self.cache_output_total,
            self.rates,
        )
    }

    /// Convert "drop `dropped` tokens" into effective tokens actually saved per turn.
    ///
    /// Coefficient is `1 − (1 − read_rate)·h`: hit rate h prices h of it at the
    /// read rate (Anthropic 0.1×, OpenAI 0.5×); the remaining `1−h` was already full price.
    ///
    /// The read rate must be **this provider's real one**: a hardcoded 0.9
    /// assumes every provider's cache discount is the same, while the OpenAI
    /// family is only half off — that would systematically overestimate compact
    /// payoff on OpenAI.
    ///
    /// Unknown hit rate is 0; unknown rates use [`CacheRates::NONE`] (read 1.0);
    /// both degrade to "save as much as you drop" — identical to before this rule.
    fn effective_payoff(&self, dropped: u64) -> u64 {
        let h = self.cache_hit_rate.unwrap_or(0.0);
        let discount = 1.0 - self.rates.read;
        (dropped as f64 * (1.0 - discount * h)).round() as u64
    }

    /// One-time cost compact pays: **it invalidates the live prefix's cache.**
    ///
    /// Compact replaces the summarized span with a summary; the **position** of
    /// the surviving part shifts — on-the-wire bytes change from the start, so
    /// no cache entry matches. The next request must recache the surviving span
    /// at the **write price**.
    ///
    /// That cost and "how much dropping D saves per turn" are different units:
    /// the former is once, the latter is every turn. Folding them into one
    /// criterion means "this cut must save more than it destroys".
    ///
    /// Automatic-prefix-cache families (write price = 1.0) are **0** here —
    /// they have no write premium, so invalidating cache costs nothing extra.
    /// So this correction **only applies to explicit-breakpoint providers**,
    /// which is exactly where a dedicated adapter is needed.
    fn invalidation_cost(&self, kept: u64) -> u64 {
        let premium = (self.rates.write - 1.0).max(0.0);
        (kept as f64 * premium).round() as u64
    }

    /// Apply a compaction. `new_prefix` is the prefix the summary produced.
    pub fn apply(&mut self, plan: &CompactionPlan, new_prefix: Arc<[Turn]>) {
        self.compactions = self.compactions.wrapping_add(1);
        self.history.compact(new_prefix, plan.keep_from);
        self.prompt_observation = None;
        self.turns_since_compaction = 0;
    }

    /// Inherit the parent's compacted prefix (fork mode).
    ///
    /// Clones one `Arc`, so the sub-agent can "see" the parent's full context
    /// without copying any message. Later parent compaction does not affect the
    /// child — because compact produces a new prefix rather than mutating the old one.
    pub fn inherit_prefix(&mut self, parent: &Session) {
        self.history.inherit_prefix(parent.history.prefix().clone());
        self.prompt_observation = None;
    }

    /// Inherit the prefix, then also take the parent's last `n` turns.
    ///
    /// Take the **most recent** n, not the first n: the sub-agent wants the
    /// scene (what just happened), not the earliest chat — that is already in
    /// the compacted-prefix summary.
    ///
    /// These turns are **copied into** the child and independent of later parent
    /// changes: the parent continuing to run does not affect the snapshot the
    /// child already has.
    pub fn inherit_recent(&mut self, parent: &Session, n: usize) {
        self.inherit_recent_bounded(
            parent,
            n,
            self.window.saturating_div(2).min(64_000),
            256 * 1024,
        );
    }

    /// Copy whole, paired exchanges within total prefix + recent budgets.
    /// Never truncate JSON, images or tool output mid-block. An oversized exchange
    /// is omitted as a unit; an in-flight trailing call is not inherited.
    pub fn inherit_recent_bounded(
        &mut self,
        parent: &Session,
        n: usize,
        max_tokens: u64,
        max_bytes: usize,
    ) {
        self.prompt_observation = None;
        let prefix = parent.history.prefix();
        let prefix_tokens: u64 = prefix.iter().map(|t| u64::from(t.tokens())).sum();
        let prefix_bytes: usize = prefix
            .iter()
            .map(turn_payload_bytes)
            .fold(0, usize::saturating_add);
        let prefix_refs: Vec<_> = prefix.iter().collect();
        let inherit_prefix = prefix_tokens <= max_tokens
            && prefix_bytes <= max_bytes
            && crate::validate_tool_pairing(&prefix_refs).is_ok();
        if inherit_prefix {
            self.history.inherit_prefix(prefix.clone());
        } else {
            self.history.inherit_prefix(Arc::from([]));
        }
        let mut tokens = if inherit_prefix { prefix_tokens } else { 0 };
        let mut bytes = if inherit_prefix { prefix_bytes } else { 0 };
        if n == 0 {
            return;
        }
        // The prefix is already inherited; never duplicate it in the recent tail.
        let recent: Vec<_> = parent.history.iter().skip(prefix.len()).collect();
        let desired = recent.len().saturating_sub(n);
        let mut groups = Vec::new();
        let mut start = 0;
        let mut pending = std::collections::HashSet::new();
        for (i, turn) in recent.iter().enumerate() {
            pending.extend(turn.tool_call_ids());
            for id in turn.tool_result_call_ids() {
                pending.remove(id);
            }
            if pending.is_empty() {
                if i + 1 > desired && crate::validate_tool_pairing(&recent[start..=i]).is_ok() {
                    groups.push((start, i + 1));
                }
                start = i + 1;
            }
        }
        let mut selected = Vec::new();
        for (start, end) in groups.into_iter().rev() {
            let group = &recent[start..end];
            let group_tokens: u64 = group.iter().map(|t| u64::from(t.tokens())).sum();
            let group_bytes = group
                .iter()
                .map(|t| turn_payload_bytes(t))
                .fold(0, usize::saturating_add);
            if tokens.saturating_add(group_tokens) > max_tokens
                || bytes.saturating_add(group_bytes) > max_bytes
            {
                break;
            }
            tokens += group_tokens;
            bytes += group_bytes;
            selected.push((start, end));
        }
        for (start, end) in selected.into_iter().rev() {
            for turn in &recent[start..end] {
                self.push((*turn).clone());
            }
        }
    }

    /// For the render layer to read all turns in order.
    pub fn turns(&self) -> impl Iterator<Item = &Turn> {
        self.history.iter()
    }
}

/// Payload bytes are bounded independently from model token estimates (notably images).
fn turn_payload_bytes(turn: &Turn) -> usize {
    use crate::Block;
    turn.blocks()
        .iter()
        .map(|b| match b {
            Block::Text(s) | Block::Reasoning(s) | Block::NativeResponse(s) => s.len(),
            Block::Image { media_type, data } => media_type.len().saturating_add(data.len()),
            Block::ToolCall { id, name, args } => id
                .len()
                .saturating_add(name.len())
                .saturating_add(args.len()),
            Block::ToolResult {
                call_id, content, ..
            } => call_id.len().saturating_add(content.len()),
        })
        .fold(0, usize::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Block, Role};

    fn t(tokens: u32) -> Turn {
        Turn::new(Role::Assistant, [Block::Text("x".into())], tokens)
    }

    /// A session with a 100_000 window: proactive compact floor 40% = 40_000
    fn session() -> Session {
        Session::new(100_000)
    }

    #[test]
    fn fresh_session_does_not_compact() {
        let s = session();
        assert_eq!(s.used_tokens(), 0);
        assert_eq!(s.decide(None), None);
    }

    #[test]
    fn actual_prompt_usage_corrects_underestimated_context_and_includes_cache() {
        let mut s = Session::new(1_048_576);
        s.push(t(790_800));
        assert_eq!(s.decide(None), None);
        s.observe_cache_with_output(110_000, 900_000, 30_000, 0);
        assert_eq!(s.used_tokens(), 1_040_000);
        assert_eq!(s.decide(None), Some(CompactionTrigger::WindowPressure));
        s.push(t(101));
        assert_eq!(s.used_tokens(), 1_040_101);
        s.observe_cache(0, 0, 0);
        assert_eq!(
            s.used_tokens(),
            1_040_101,
            "missing usage must not erase the measurement"
        );
    }

    #[test]
    fn actual_prompt_usage_is_cleared_after_compaction() {
        let mut s = session().with_policy(CompactionPolicy {
            keep_recent_tokens: 100,
            ..Default::default()
        });
        s.push(t(30_000));
        s.push(t(30_000));
        s.push(t(100));
        s.observe_cache(90_000, 0, 0);
        let plan = s.plan(CompactionTrigger::WindowPressure).unwrap();
        s.apply(&plan, Arc::from(vec![t(50)]));
        assert_eq!(s.used_tokens(), 150);
        assert_eq!(s.decide(None), None);
    }

    #[test]
    fn actual_prompt_usage_never_lowers_the_local_estimate() {
        let mut s = session();
        s.push(t(10_000));
        s.observe_cache(5_000, 0, 0);
        assert_eq!(s.used_tokens(), 10_000);
    }

    #[test]
    fn actual_prompt_usage_is_invalidated_on_endpoint_and_history_changes() {
        let parent = session();
        for bounded in [false, true] {
            let mut s = session();
            s.push(t(1000));
            s.observe_cache(90_000, 0, 0);
            if bounded {
                s.inherit_recent_bounded(&parent, 0, 1000, 1000);
            } else {
                s.inherit_prefix(&parent);
            }
            assert_eq!(s.used_tokens(), 1000);
        }
        let mut s = session();
        s.push(t(1000));
        s.observe_cache(90_000, 0, 0);
        s.set_window(100_000); // Same-size endpoint can use a different tokenizer/prefix.
        assert_eq!(s.used_tokens(), 1000);
    }

    #[test]
    fn actual_prompt_usage_saturates_instead_of_overflowing() {
        let mut s = session();
        s.observe_cache(u64::MAX, 1, 1);
        s.push(t(10));
        assert_eq!(s.used_tokens(), u64::MAX);
        assert_eq!(s.decide(None), Some(CompactionTrigger::WindowPressure));
    }

    #[test]
    fn stays_quiet_below_the_proactive_floor() {
        let mut s = session();
        // Fill to 30% occupancy, still under the 40% floor
        for _ in 0..30 {
            s.push(t(1000));
        }
        assert_eq!(s.used_tokens(), 30_000);
        // Even with a full topic shift (similarity 0), must not compact at low occupancy
        assert_eq!(s.decide(Some(0.0)), None);
    }

    #[test]
    fn window_pressure_overrides_debounce_and_floor() {
        let mut s = session();
        s.push(t(90_000)); // 90k + reserve 16k > 100k
        // Just compacted (turns_since_compaction = 1); debounce would otherwise suppress
        assert_eq!(s.decide(None), Some(CompactionTrigger::WindowPressure));
    }

    #[test]
    fn debounce_suppresses_proactive_triggers() {
        let mut s = session();
        for _ in 0..50 {
            s.push(t(1000)); // 50% occupancy, over the floor
        }
        // Only 50 turns since "last compact"? — min_turns_between is 10, already met
        assert!(s.decide(Some(0.0)).is_some());

        // Build a just-compacted state
        let plan = s.plan(CompactionTrigger::TopicShift).unwrap();
        s.apply(&plan, Arc::from([t(100)]));
        assert_eq!(s.turns_since_compaction, 0);

        // Fill again **past the occupancy floor** (exclude floor interference), but not
        // enough turns for debounce — that actually tests debounce, not the floor
        for _ in 0..8 {
            s.push(t(5000)); // occupancy 60_100, turns_since = 8 < 10
        }
        assert!(
            s.used_tokens() > 40_000,
            "precondition: already over the proactive floor"
        );
        assert_eq!(
            s.decide(Some(0.0)),
            None,
            "debounce should suppress active triggers"
        );
    }

    #[test]
    fn topic_shift_triggers_above_the_floor() {
        let mut s = session();
        for _ in 0..50 {
            s.push(t(1000));
        }
        // Similarity 0.2 < threshold 0.45 → fire
        assert_eq!(s.decide(Some(0.2)), Some(CompactionTrigger::TopicShift));
        // Similarity 0.9 → same topic, do not fire for drift
        assert_ne!(s.decide(Some(0.9)), Some(CompactionTrigger::TopicShift));
    }

    #[test]
    fn predicted_growth_fires_before_window_pressure() {
        // Predictive trigger is only useful if it fires before the passive one, which needs:
        //     lookahead × per-turn delta > reserve
        // otherwise window pressure fires first and the predicted branch is never reached.
        // Here 15 × 2000 = 30_000 > reserve 16_384 ✓
        let mut s = Session::new(100_000).with_lookahead(15);

        // First 10 turns build prediction samples (min_samples = 3), still under the floor
        for _ in 0..10 {
            s.push(t(2000)); // 20_000
        }
        assert_eq!(
            s.decide(Some(1.0)),
            None,
            "below the proactive floor should stay quiet"
        );

        for _ in 0..20 {
            s.push(t(2000)); // 60_000
        }
        // Remaining 40_000, at 2000/turn lasts 20 turns > 15 → not yet time to compact early
        assert_eq!(s.decide(Some(1.0)), None);

        for _ in 0..5 {
            s.push(t(2000)); // 70_000
        }
        // Remaining 30_000 lasts only 15 turns ≤ 15-turn lookahead → fire early;
        // 70_000 + 16_384 = 86_384 < 100_000, window pressure has not arrived yet
        assert_eq!(
            s.decide(Some(1.0)),
            Some(CompactionTrigger::PredictedGrowth)
        );
    }

    #[test]
    fn plan_respects_keep_recent_budget() {
        let mut s = session();
        for _ in 0..10 {
            s.push(t(1000)); // 10_000 tokens total
        }
        // Default keep_recent_tokens = 20_000 > total → nothing to summarize
        assert_eq!(s.plan(CompactionTrigger::WindowPressure), None);

        for _ in 0..40 {
            s.push(t(1000)); // 50_000 total
        }
        let plan = s.plan(CompactionTrigger::WindowPressure).unwrap();
        // Keep ≥20_000, accumulate 20 turns from the tail → cut at turn 30
        assert_eq!(plan.keep_from, 30);
        assert_eq!(plan.tokens_to_summarize, 30_000);
    }

    #[test]
    fn apply_rewrites_prefix_and_resets_debounce_counter() {
        let mut s = session();
        for _ in 0..50 {
            s.push(t(1000));
        }
        let plan = s.plan(CompactionTrigger::WindowPressure).unwrap();
        let before = s.used_tokens();

        // Summary output: assume the summary is 500 tokens
        s.apply(&plan, Arc::from([t(500)]));

        assert!(s.used_tokens() < before);
        assert_eq!(s.used_tokens(), 500 + (before - plan.tokens_to_summarize));
        assert_eq!(s.turns_since_compaction, 0);
    }

    #[test]
    fn compaction_never_drops_the_recent_tail() {
        // End-to-end guard: after compact, keep_recent_tokens worth of context
        // must still be there, or the model "forgets" — the worst silent failure.
        let mut s = session();
        for _ in 0..100 {
            s.push(t(1000)); // 100_000 tokens
        }
        let plan = s.plan(CompactionTrigger::WindowPressure).unwrap();
        s.apply(&plan, Arc::from([t(1000)]));

        let retained = s.used_tokens() - 1000; // subtract the summary itself
        assert!(
            retained >= s.policy.keep_recent_tokens,
            "after compact, retained ({retained}) is less than the policy requires ({})",
            s.policy.keep_recent_tokens
        );
    }

    // ── Effect of cache hit rate on the compact criterion ──

    /// A session whose droppable amount sits right on the threshold.
    fn session_with_droppable(dropped: u64) -> Session {
        let mut s = session();
        s.policy.keep_recent_tokens = 1000;
        s.policy.min_payoff_tokens = 500;
        // Droppable first, then the part to keep
        s.push(t(dropped as u32));
        s.push(t(1000));
        s
    }

    #[test]
    fn necessary_window_compaction_is_not_blocked_by_price_estimates() {
        let mut session = session_with_droppable(600).with_cache_rates(CacheRates::ANTHROPIC);
        session.observe_cache(40, 960, 0);
        assert!(session.plan(CompactionTrigger::WindowPressure).is_some());
    }

    #[test]
    fn latency_policy_only_controls_proactive_compaction() {
        let estimate = CompactionLatencyEstimate {
            summary_ms: 10_000,
            input_us_per_token: 10,
            remaining_rounds: 1,
            cache_rebuild_ms: 1000,
            summary_tokens: 100,
        };
        let mut session = session_with_droppable(10_000).with_latency_compaction(Some(estimate));
        assert!(session.plan(CompactionTrigger::PredictedGrowth).is_none());
        assert!(session.plan(CompactionTrigger::TopicShift).is_none());
        assert!(session.plan(CompactionTrigger::WindowPressure).is_some());
        session.set_latency_compaction(Some(CompactionLatencyEstimate {
            remaining_rounds: 1000,
            ..estimate
        }));
        assert!(session.plan(CompactionTrigger::PredictedGrowth).is_some());
        session.set_latency_compaction(None);
        assert!(session.plan(CompactionTrigger::PredictedGrowth).is_some());
    }

    #[test]
    fn without_cache_data_the_guard_behaves_exactly_as_before() {
        // Unknown hit rate treated as 0: identical to before this rule —
        // conservative, without introducing new uncertainty
        let s = session_with_droppable(600);
        assert_eq!(s.cache_hit_rate(), None);
        assert!(s.plan(CompactionTrigger::WindowPressure).is_some());
    }

    #[test]
    fn a_high_hit_rate_blocks_a_compaction_that_frees_too_little() {
        // At 96% hit rate, dropping 600 tokens saves 34 per turn —
        // and the kept span is paid at full price on the next request. Comparing
        // raw 600 to a 500 threshold is exactly the bug this rule fixes
        //
        // Rates must be set explicitly: default is "no cache", and then this judgment does not hold
        let mut s = session_with_droppable(600).with_cache_rates(CacheRates::ANTHROPIC);
        s.observe_cache(1000 - 960, 960, 0); // 96% hit
        assert_eq!(s.cache_hit_rate(), Some(0.96));
        assert!(
            s.plan(CompactionTrigger::PredictedGrowth).is_none(),
            "at high hit rate, dropping 600 tokens is a net loss"
        );
    }

    #[test]
    fn the_auto_caching_families_get_no_invalidation_penalty() {
        // Drop 600, keep 1000. **Deliberately do not feed a hit rate** — both
        // providers' read discount is 0.1×, and mixing it in would hide whether
        // the difference is the read discount or the invalidation cost.
        // The difference is all in the latter:
        //   DeepSeek  no write premium → invalidation cost 0   → payoff 600 ≥ 500 threshold → allow
        //   Anthropic write 1.25×      → invalidation cost 250 → payoff 350 < 500           → block
        let case = || {
            let s = session_with_droppable(600);
            assert_eq!(
                s.cache_hit_rate(),
                None,
                "must not mix a hit-rate discount in"
            );
            s
        };
        assert!(
            case()
                .with_cache_rates(CacheRates::DEEPSEEK)
                .plan(CompactionTrigger::PredictedGrowth)
                .is_some(),
            "automatic prefix cache has no write premium; invalidating cache is free; this cut should go through"
        );
        assert!(
            case()
                .with_cache_rates(CacheRates::ANTHROPIC)
                .plan(CompactionTrigger::PredictedGrowth)
                .is_none(),
            "Anthropic must rewrite the surviving span at 1.25×; this cut is not worth it"
        );
    }

    #[test]
    fn an_unknown_provider_behaves_as_if_there_were_no_cache() {
        // Default rates are "no cache", so "not configured = treat as no cache",
        // not "not configured = use some guessed rates" — guessing wrong is silent
        let s = session_with_droppable(10_000);
        assert_eq!(s.cache_rates(), CacheRates::NONE);
        assert_eq!(
            s.effective_payoff(10_000),
            10_000,
            "no discount to speak of"
        );
    }

    #[test]
    fn the_same_compaction_is_allowed_when_nothing_is_cached() {
        // Same drop amount; at hit rate 0 the saving is a real 600 — should go through
        let mut s = session_with_droppable(600);
        s.observe_cache(1000, 0, 0);
        assert!(s.plan(CompactionTrigger::WindowPressure).is_some());
    }

    #[test]
    fn a_genuinely_large_drop_still_gets_through_at_high_hit_rate() {
        // The criterion is not "high hit rate, don't compact", it is "count actual payoff" —
        // dropping enough is still worth it
        let mut s = session_with_droppable(50_000);
        s.observe_cache(1000 - 960, 960, 0);
        assert!(
            s.plan(CompactionTrigger::WindowPressure).is_some(),
            "dropping 50k tokens still far exceeds the threshold even at 0.136"
        );
    }

    #[test]
    fn the_payoff_shrinks_by_exactly_the_cache_factor() {
        let mut s = session_with_droppable(10_000).with_cache_rates(CacheRates::ANTHROPIC);
        s.observe_cache(1000, 0, 0);
        assert_eq!(
            s.effective_payoff(10_000),
            10_000,
            "with no cache, save as much as you drop"
        );
        s.observe_cache(1000 - 500, 500, 0);
        assert_eq!(s.effective_payoff(10_000), 5_500);
        s.observe_cache(1000 - 1000, 1000, 0);
        assert_eq!(
            s.effective_payoff(10_000),
            1_000,
            "full hit leaves only 0.1×"
        );
    }

    #[test]
    fn a_shallower_discount_shrinks_the_payoff_less() {
        // OpenAI family is only half off. Using a hardcoded 0.9 is assuming
        // Anthropic's discount on every provider — that systematically overestimates compact payoff on OpenAI
        let mut s = session_with_droppable(10_000).with_cache_rates(CacheRates::OPENAI);
        s.observe_cache(1000 - 1000, 1000, 0); // full hit
        assert_eq!(s.effective_payoff(10_000), 5_000, "half off is half off");
    }

    #[test]
    fn a_request_with_no_prompt_tokens_does_not_destroy_the_known_rate() {
        // Recording 0% would turn a missing-data request into a false "cache fully dead"
        // signal and push the compact criterion back to the most conservative side
        let mut s = session_with_droppable(600);
        s.observe_cache(1000 - 960, 960, 0);
        s.observe_cache(0, 0, 0);
        assert_eq!(
            s.cache_hit_rate(),
            Some(0.96),
            "missing data must not overwrite the known value"
        );
    }

    #[test]
    fn an_absurd_hit_rate_is_clamped_rather_than_trusted() {
        // Provider reports are occasionally inconsistent. Clamping is better than
        // letting a >1 value leak into the cost model — that would make effective_payoff negative
        let mut s = session_with_droppable(10_000);
        // Hit 2000 with 0 full-price input — report says "all cache"; clamp to 1.0
        s.observe_cache(0, 2000, 0);
        assert_eq!(s.cache_hit_rate(), Some(1.0));
        assert!(
            s.effective_payoff(10_000) > 0,
            "scaled result must not go negative"
        );
    }

    // ── Cache health ──

    #[test]
    fn the_first_round_missing_is_not_a_problem() {
        // The first round must miss — there is no prefix to reuse yet. Calling that
        // "cache is broken" sends people debugging a normal cold start
        let mut s = session_with_droppable(1000);
        s.observe_cache(1000, 0, 0);
        assert_eq!(s.cache_health(), CacheHealth::Working);
        assert!(!s.cache_health().needs_attention());
    }

    #[test]
    fn never_hitting_across_several_rounds_is_reported() {
        let mut s = session_with_droppable(1000);
        for _ in 0..NEVER_HITS_ROUNDS {
            s.observe_cache(1000, 0, 0);
        }
        assert_eq!(
            s.cache_health(),
            CacheHealth::NeverReads {
                rounds: NEVER_HITS_ROUNDS
            }
        );
        assert!(s.cache_health().needs_attention());
    }

    #[test]
    fn one_hit_clears_the_streak() {
        // Mid-session compact, or a just-rotated worker, really does start the prefix over.
        // One hit means it reconnected; must not keep alerting
        let mut s = session_with_droppable(1000);
        for _ in 0..NEVER_HITS_ROUNDS {
            s.observe_cache(1000, 0, 0);
        }
        assert!(s.cache_health().needs_attention());
        s.observe_cache(100, 900, 0);
        assert_eq!(s.cache_health(), CacheHealth::Working);
    }

    #[test]
    fn health_is_unknown_before_any_observation() {
        // Saying "working" with no observation is made up
        let s = session_with_droppable(1000);
        assert_eq!(s.cache_health(), CacheHealth::Unknown);
        assert!(!s.cache_health().needs_attention());
    }

    #[test]
    fn a_request_with_no_tokens_does_not_count_as_a_round() {
        // A missing-data request must not count as a full round — that would
        // push the "consecutive zero hits" counter to alert, while the real
        // cause is the other side not reporting
        let mut s = session_with_droppable(1000);
        s.observe_cache(0, 0, 0);
        assert_eq!(s.cache_rounds(), 0);
        assert_eq!(s.cache_health(), CacheHealth::Unknown);
    }

    #[test]
    fn the_session_total_answers_whether_caching_was_worth_it() {
        // A per-round bill is affected by "is this the first round after compact";
        // the total answers "was this whole session worth it" — that is the number
        // worth changing config over
        let mut s = session_with_droppable(1000).with_cache_rates(CacheRates::ANTHROPIC);
        // First round: all write, nothing to read
        s.observe_cache_with_output(0, 0, 1000, 100);
        // Next three rounds: read back
        for _ in 0..3 {
            s.observe_cache_with_output(100, 900, 0, 100);
        }
        let report = s.cache_report();
        assert_eq!(report.write, 1000);
        assert_eq!(report.read, 2700);
        assert!(
            report.saved() > 0.0,
            "write once, read three times should be a win: {report:?}"
        );
        assert!(matches!(
            report.verdict(),
            crate::cache::CacheVerdict::Saving { .. }
        ));
    }

    #[test]
    fn writing_every_round_and_never_reading_shows_up_as_a_loss_in_the_total() {
        // The failure "hit rate" cannot see: every round writes, never a read hit;
        // the total must say **how much it lost**
        let mut s = session_with_droppable(1000).with_cache_rates(CacheRates::ANTHROPIC);
        for _ in 0..4 {
            s.observe_cache_with_output(0, 0, 1000, 0);
        }
        let report = s.cache_report();
        assert!(
            report.saved() < 0.0,
            "write four times, never read: the total must be negative"
        );
        assert!(report.verdict().is_losing());
    }

    #[test]
    fn the_totals_accumulate_across_rounds() {
        let mut s = session_with_droppable(1000);
        s.observe_cache(0, 100, 50);
        s.observe_cache(0, 200, 0);
        assert_eq!(s.cache_read_total(), 300);
        assert_eq!(s.cache_write_total(), 50);
        assert_eq!(s.cache_rounds(), 2);
    }

    #[test]
    fn a_prefix_nothing_was_ever_written_for_is_a_different_failure() {
        // This is the point of this diagnosis. Same "three consecutive zero hits",
        // the two cases below are fixed in opposite ways, and they used to be
        // reported as the same message:
        //
        // - written but never read back → breakpoint layout is wrong, move it;
        // - never written at all        → breakpoints never reached the wire; layout is fine, do not touch it.
        let mut never_written = session().with_cache_rates(CacheRates::ANTHROPIC);
        for _ in 0..NEVER_HITS_ROUNDS {
            never_written.observe_cache(1000, 0, 0);
        }
        assert_eq!(
            never_written.cache_health(),
            CacheHealth::NothingCached {
                rounds: NEVER_HITS_ROUNDS
            }
        );

        let mut written_never_read = session().with_cache_rates(CacheRates::ANTHROPIC);
        for _ in 0..NEVER_HITS_ROUNDS {
            written_never_read.observe_cache(0, 0, 1000);
        }
        assert_eq!(
            written_never_read.cache_health(),
            CacheHealth::NeverReads {
                rounds: NEVER_HITS_ROUNDS
            }
        );
    }

    #[test]
    fn automatic_caching_is_never_diagnosed_as_nothing_cached() {
        // Automatic-prefix-cache families **do not report write volume by protocol**:
        // a miss is ordinary input; there is no "write to cache" billing item.
        // So write is always 0 there; treating that as evidence would diagnose
        // every normal DeepSeek config as a fault
        let mut s = session().with_cache_rates(CacheRates::DEEPSEEK);
        for _ in 0..NEVER_HITS_ROUNDS {
            s.observe_cache(1000, 0, 0);
        }
        assert_eq!(
            s.cache_health(),
            CacheHealth::NeverReads {
                rounds: NEVER_HITS_ROUNDS
            },
            "automatic-cache lines must not get the 'nothing was ever written' diagnosis"
        );
        // Same on a line with no cache to speak of
        let mut none = session();
        for _ in 0..NEVER_HITS_ROUNDS {
            none.observe_cache(1000, 0, 0);
        }
        assert_eq!(
            none.cache_health(),
            CacheHealth::NeverReads {
                rounds: NEVER_HITS_ROUNDS
            }
        );
    }

    #[test]
    fn the_two_zero_hit_diagnoses_send_you_to_different_places() {
        let nothing = CacheHealth::NothingCached { rounds: 4 }.to_string();
        let broken = CacheHealth::NeverReads { rounds: 4 }.to_string();
        assert_ne!(nothing, broken);
        // "nothing was ever written" must be clear: **do not move breakpoint layout**.
        // Otherwise the reader will change a place that was already correct
        assert!(nothing.contains("breakpoint"), "{nothing}");
        assert!(
            nothing.contains("Layout"),
            "this diagnosis must steer people away from layout: {nothing}"
        );
        assert!(nothing.contains("MODU_CACHE_TTL"), "{nothing}");
        for msg in [&nothing, &broken] {
            assert!(msg.contains("full price"), "cost must be stated: {msg}");
        }
    }

    #[test]
    fn the_never_hits_message_says_what_it_costs() {
        let msg = CacheHealth::NeverReads { rounds: 5 }.to_string();
        assert!(msg.contains("5"), "{msg}");
        assert!(msg.contains("full price"), "cost must be stated: {msg}");
    }

    // ── Child-session inherit ──

    #[test]
    fn bounded_fork_omits_oversized_images_and_inflight_calls() {
        let mut parent = session();
        parent.push(Turn::user("small"));
        parent.push(Turn::new(
            crate::Role::User,
            vec![Block::Image {
                media_type: "image/png".into(),
                data: "x".repeat(1024).into(),
            }],
            1,
        ));
        let mut child = session();
        child.inherit_recent_bounded(&parent, 10, 100, 64);
        assert_eq!(child.turns().count(), 0, "do not split an image payload");
        let mut parent = session();
        parent.push(Turn::user("small"));
        parent.push(Turn::new(
            crate::Role::Assistant,
            vec![Block::ToolCall {
                id: "a".into(),
                name: "Read".into(),
                args: "{}".into(),
            }],
            1,
        ));
        let mut child = session();
        child.inherit_recent_bounded(&parent, 10, 100, 64);
        assert_eq!(child.turns().count(), 1);
        assert!(crate::validate_tool_pairing(&child.turns().collect::<Vec<_>>()).is_ok());
    }
    #[test]
    fn fork_does_not_duplicate_compacted_prefix_and_respects_total_budget() {
        let mut parent = session();
        parent
            .history
            .inherit_prefix(Arc::from([Turn::user("summary")]));
        parent.push(Turn::user("recent"));
        let mut child = session();
        child.inherit_recent_bounded(&parent, 100, 100, 100);
        assert_eq!(child.turns().count(), 2);
        let mut child = session();
        child.inherit_recent_bounded(&parent, 100, 0, 0);
        assert_eq!(child.turns().count(), 0);
    }

    #[test]
    fn fork_last_keeps_complete_tool_exchange() {
        let mut parent = session();
        parent.push(Turn::user("inspect"));
        parent.push(Turn::new(
            crate::Role::Assistant,
            vec![Block::ToolCall {
                id: "a".into(),
                name: "Read".into(),
                args: "{}".into(),
            }],
            5,
        ));
        parent.push(Turn::new(
            crate::Role::Tool,
            vec![Block::ToolResult {
                call_id: "a".into(),
                content: "found".into(),
                is_error: false,
            }],
            5,
        ));
        let mut child = session();
        child.inherit_recent(&parent, 1);
        let turns: Vec<_> = child.turns().collect();
        assert!(crate::validate_tool_pairing(&turns).is_ok());
        assert_eq!(turns.len(), 2);
    }

    #[test]
    fn inherit_recent_takes_the_most_recent_turns_not_the_earliest() {
        // The sub-agent wants the scene (what just happened), not the earliest
        // chat — that is already in the compacted-prefix summary
        let mut parent = session();
        for i in 0..10 {
            parent.push(Turn::user(format!("turn {i}")));
        }
        let mut child = session();
        child.inherit_recent(&parent, 3);

        let texts: Vec<String> = child
            .turns()
            .map(|t| match &t.blocks()[0] {
                Block::Text(s) => s.to_string(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            texts,
            vec!["turn 7", "turn 8", "turn 9"],
            "must be the last three turns"
        );
    }

    #[test]
    fn inherit_recent_with_a_count_larger_than_history_takes_everything() {
        // fork:999 from the model must not error, and must not take only a subset
        let mut parent = session();
        parent.push(Turn::user("A"));
        parent.push(Turn::user("B"));
        let mut child = session();
        child.inherit_recent(&parent, 999);
        assert_eq!(child.turns().count(), 2);
    }

    #[test]
    fn inherit_recent_zero_is_a_plain_prefix_inherit() {
        let mut parent = session();
        parent.push(Turn::user("A"));
        let mut child = session();
        child.inherit_recent(&parent, 0);
        assert_eq!(child.turns().count(), 0, "0 turns means no recent turns");
    }

    #[test]
    fn an_inherited_child_is_a_snapshot_not_a_view() {
        // The parent continuing to run must not change what the child already has:
        // if the child's context follows the parent, its reasoning premises fail
        // without it knowing
        let mut parent = session();
        parent.push(Turn::user("A"));
        let mut child = session();
        child.inherit_recent(&parent, 5);

        parent.push(Turn::user("B"));
        assert_eq!(
            child.turns().count(),
            1,
            "child must not see turns the parent appended later"
        );
    }

    #[test]
    fn inherited_turns_count_toward_the_childs_own_budget() {
        // Without counting, the child thinks it started from zero and compact decisions go wrong
        let mut parent = session();
        parent.push(t(700));
        parent.push(t(300));
        let mut child = session();
        child.inherit_recent(&parent, 5);
        assert_eq!(child.used_tokens(), 1000);
    }

    #[test]
    fn the_latency_ceiling_scales_with_the_window_and_skips_small_ones() {
        use crate::SoftLimit;
        assert_eq!(SoftLimit::Auto.resolve(1_000_000), Some(250_000));
        assert_eq!(SoftLimit::Auto.resolve(272_000), Some(128_000));
        assert_eq!(
            SoftLimit::Auto.resolve(200_000),
            None,
            "64% of the window: leave it to the other triggers"
        );
        assert_eq!(SoftLimit::Off.resolve(1_000_000), None);
        assert_eq!(SoftLimit::Tokens(90_000).resolve(1_000_000), Some(90_000));
    }

    #[test]
    fn passing_the_latency_ceiling_triggers_far_below_the_occupancy_floor() {
        let mut s = Session::new(1_000_000).with_policy(crate::CompactionPolicy {
            soft_limit: crate::SoftLimit::Auto,
            ..Default::default()
        });
        for _ in 0..12 {
            s.push(Turn::new(
                Role::User,
                [crate::Block::Text("x".into())],
                22_000,
            ));
        }
        // 264k used: below the 40% floor (400k), above the 250k ceiling.
        assert_eq!(s.decide(None), Some(CompactionTrigger::SoftLimit));
        let mut off = Session::new(1_000_000).with_policy(crate::CompactionPolicy {
            soft_limit: crate::SoftLimit::Off,
            ..Default::default()
        });
        for _ in 0..12 {
            off.push(Turn::new(
                Role::User,
                [crate::Block::Text("x".into())],
                22_000,
            ));
        }
        assert_eq!(off.decide(None), None);
    }

    #[test]
    fn setting_the_soft_limit_takes_effect_on_the_next_decision() {
        // `/autocompact 500K`：阈值是用户当场给的数，改完下一次判据就得用它，
        // 不必等他重开会话。
        let mut s = Session::new(1_000_000);
        for _ in 0..12 {
            s.push(Turn::new(
                Role::User,
                [crate::Block::Text("x".into())],
                22_000,
            ));
        }
        assert_eq!(s.decide(None), None, "default is off: 264k in a 1M window");
        s.set_soft_limit(crate::SoftLimit::Tokens(500_000));
        assert_eq!(s.soft_limit(), crate::SoftLimit::Tokens(500_000));
        assert_eq!(
            s.decide(None),
            None,
            "500k has not been reached yet (264k used)"
        );
        for _ in 0..10 {
            s.push(Turn::new(
                Role::User,
                [crate::Block::Text("x".into())],
                22_000,
            ));
        }
        // 484k… 再多一轮就越过 500k。
        s.push(Turn::new(
            Role::User,
            [crate::Block::Text("x".into())],
            22_000,
        ));
        assert_eq!(
            s.decide(None),
            Some(CompactionTrigger::SoftLimit),
            "past the ceiling the next decision must say so"
        );
        // 关掉之后又回到"只看窗口压力"。
        s.set_soft_limit(crate::SoftLimit::Off);
        assert_eq!(s.decide(None), None);
    }
}
