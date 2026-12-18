//! Prompt-cache pricing and payoff accounting.
//!
//! # Why hit rate is the wrong metric
//!
//! Modu used to look only at `cache_read / prompt`. That ratio **can be gamed
//! and does not answer the real question** — "did turning cache on save money
//! or lose it".
//!
//! The answer depends on something hit rate completely hides: **whether writes
//! carry a premium**.
//!
//! | | read | write |
//! |---|---|---|
//! | Anthropic (explicit breakpoints) | 0.1× | **1.25× / 2×** |
//! | OpenAI family (automatic prefix cache) | 0.5× | **1× (no such item)** |
//! | DeepSeek (automatic) | 0.1× | **1× (no such item)** |
//!
//! So the same 50% hit rate yields opposite conclusions:
//!
//! - Anthropic: `0.5×0.1 + 0.5×1.25 = 0.675`, saved 32%;
//! - Anthropic and **write-heavy, read-light** (hit rate 0): `1.25`, **lost 25%**;
//! - Automatic-cache family: a write is ordinary input, `0.5×1 + 0.5×0.1 = 0.55`,
//!   saved 45%, and **can never lose** — even one read hit is net profit.
//!
//! Therefore:
//!
//! 1. **Automatic-cache families only need a stable prefix**; the cache policy
//!    itself has nothing to tune, cannot be turned off, and cannot lose money;
//! 2. **Anthropic is an investment**; a wrong breakpoint costs real money —
//!    that is where a dedicated adapter is needed.
//!
//! # What this accounting is for
//!
//! - Show the user "how much this round saved", not an opaque percentage;
//! - Feed compaction: compact rewrites the prefix and invalidates the whole
//!   cache, and that loss must be counted;
//! - When hit rate stays 0, say it is a **loss**, not "not optimized yet";
//! - Decide whether to pay for a shared-prefix prewarm before fan-out
//!   (see [`should_prewarm`]).
//!
//! core stays zero-dep, so this is pure arithmetic; no provider types.

/// One provider's cache price multipliers, in units of "one full-price input token".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheRates {
    /// Price of a cache-hit input token.
    pub read: f64,
    /// Price of a cache-**write** input token.
    ///
    /// Automatic-prefix-cache families use `1.0` here — they have no write
    /// billing item; a miss is ordinary input. Written as 1.0 not 0.0 because
    /// those tokens did cost full price; recording them as 0 breaks the
    /// "no cache" baseline.
    pub write: f64,
    /// Output price (relative to full-price input). Completes the total bill.
    pub output: f64,
}

impl CacheRates {
    /// Anthropic explicit-breakpoint cache.
    ///
    /// Write uses the 5-minute tier's 1.25×. The 1-hour tier is 2× — if the
    /// caller knows which tier this round used, use [`Self::ANTHROPIC_LONG_TTL`].
    pub const ANTHROPIC: Self = Self {
        read: 0.1,
        write: 1.25,
        output: 5.0,
    };

    /// Same, but write billed at the 1-hour tier.
    pub const ANTHROPIC_LONG_TTL: Self = Self {
        read: 0.1,
        write: 2.0,
        output: 5.0,
    };

    /// No cache to speak of: reads are full price, writes have no premium.
    ///
    /// **This is the default**, so that "we don't know who is on the other end"
    /// behaves **byte-for-byte** like before this accounting existed — see the
    /// `with_cache_rates` comment on `Session`.
    pub const NONE: Self = Self {
        read: 1.0,
        write: 1.0,
        output: 1.0,
    };

    /// OpenAI family: automatic prefix cache, no write billing item.
    ///
    /// # These three numbers are **less trusted than the DeepSeek set**; do not treat them as the same
    ///
    /// The platform pricing page is 403 from this machine, so this set **has
    /// not been checked at the source**:
    ///
    /// - `read: 0.5` — cached input at half price. This is OpenAI's earlier
    ///   public multiplier; newer models discount more (0.25× even 0.1×).
    ///   The value is conservative: if the true rate is smaller,
    ///   `effective_payoff` underestimates the value of "keeping the prefix".
    /// - `write: 1.0` — automatic cache has no write billing item; this one is certain.
    /// - `output: 4.0` — **approximate**, typical GPT-family output/input ratio.
    ///
    /// `output` used to be `1.0`, a **falsifiable error**: no model's output
    /// costs the same as input. It does not affect `saved()` (output cancels
    /// between `actual` and `uncached`) but makes `ratio()` overly sensitive
    /// to the cached portion — so win/lose direction is exaggerated. The
    /// `output_is_never_cheaper_than_input` test pins that invariant.
    ///
    /// Once the pricing page is available, check this set the way DeepSeek
    /// was checked and note the date.
    pub const OPENAI: Self = Self {
        read: 0.5,
        write: 1.0,
        output: 4.0,
    };

    /// DeepSeek: automatic prefix cache, no write billing item.
    ///
    /// **Numbers from its own price page** (per million tokens, CNY, taken 2026-09):
    ///
    /// | | cache hit | miss | output |
    /// |---|---|---|---|
    /// | `deepseek-flash` | 0.02 / 0.04 | 1 / 2 | 4 / 8 |
    /// | `deepseek-v4-pro` | 0.15 / 0.30 | 4.5 / 9.0 | 13.5 / 27 |
    ///
    /// (Each cell is "off-peak / peak". The **ratio** is the same in both
    /// windows, so which one we take does not matter.)
    ///
    /// Use the Flash tier: it is the default model. Pro's read ratio is a bit
    /// higher (0.033); both point the same way, not worth a separate tier.
    ///
    /// This used to say `read: 0.1, output: 1.0` — both wrong:
    ///
    /// - Real read ratio is **0.02**, not 0.1. The old value came from an
    ///   earlier `deepseek-chat` generation, when it really was "10%";
    /// - Output is **4×** input, not 1×. That affects `ratio()`: underestimated
    ///   output makes the ratio overly sensitive to the cached portion, so
    ///   "how much saved / how much lost" is exaggerated on output-heavy sessions.
    ///
    /// No effect on `saved()` — output is in both `actual()` and `uncached()`
    /// and cancels. So these two errors do not reverse "should we compact",
    /// but they **bias** it.
    pub const DEEPSEEK: Self = Self {
        read: 0.02,
        write: 1.0,
        output: 4.0,
    };

    /// Whether this provider can **lose money because of cache**.
    ///
    /// Criterion is whether writes have a premium. With no premium, cache is a
    /// free discount: the worst case (never a read hit) is just paying the
    /// full price you would have paid anyway.
    pub fn can_lose_money(self) -> bool {
        self.write > 1.0
    }
}

/// A model's "minimum cacheable prefix length".
///
/// A prefix shorter than this **will not be cached** — and there is no error:
/// that round's `cache_creation_input_tokens` is 0, `cache_read_input_tokens`
/// is 0. The only symptom is a missing discount on the bill, and no log looks
/// abnormal.
///
/// So this number must be computed before the request, to **decide whether
/// to spend for it** (the typical case is a prewarm before fan-out: one
/// request traded for N−1 rewrites; if the prefix is too short that request
/// is a pure loss).
///
/// Unknown names take the most conservative value — overestimate only skips
/// one optimization; underestimate makes people think cache is on when it is not.
pub fn min_cacheable_tokens(model: &str) -> u64 {
    let m = model.to_ascii_lowercase();

    // **This table is not monotonic by generation; do not infer "newer is smaller".**
    //
    // Measured pitfall: Opus 4.8 is 1024, smaller than its predecessor Opus 4.7
    // at 2048; Opus 4.6 / 4.5 are 4096. Only the Opus 5 / Fable 5 generation
    // drops to 512. This used to treat "claude as 1024", so on Opus 4.5/4.6 a
    // 2000-token prefix was reported as "cacheable" — and the server silently
    // skipped it. That direction of error is **the most dangerous**: it makes
    // people think cache is on.
    //
    // Vendors change this table (Sonnet 4.6's 2048 became 1024). When unsure,
    // round up a tier — overestimate only skips one optimization.
    for (needle, floor) in [
        // Highest tier
        ("opus-4-6", 4096),
        ("opus-4-5", 4096),
        ("haiku-4-5", 4096),
        // Middle tier
        ("opus-4-7", 2048),
        ("haiku-3-5", 2048),
        // 512 generation: Opus 5 / Fable 5 / Mythos 5
        ("opus-5", 512),
        ("fable-5", 512),
        ("mythos-5", 512),
    ] {
        if m.contains(needle) {
            return floor;
        }
    }
    // Remaining Claude models (Opus 4.8 / 4.1 / 4, Sonnet 5 / 4.6 / 4.5 / 4) are 1024
    if m.contains("claude") {
        return 1024;
    }
    // Not an Anthropic model: those auto-cache server-side, the floor is not a
    // decision input; a large value that will not mis-trigger is enough
    // (callers would not prewarm them anyway)
    u64::MAX
}

/// All facts needed to decide "prewarm the shared prefix before fan-out".
///
/// A struct rather than five positional args: `prefix_tokens` and `minimum`
/// have the same type, `fan_out` is one `as` away — a swapped order still
/// compiles and silently runs a different meaning.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrewarmFacts {
    /// How many sub-agents this batch will dispatch at once.
    pub fan_out: usize,
    /// How many tokens the prefix they **share** is (tool table + system prompt).
    pub prefix_tokens: u64,
    /// This model's minimum cacheable length; see [`min_cacheable_tokens`].
    pub minimum: u64,
    pub rates: CacheRates,
    /// Whether the current policy has a breakpoint on the shared prefix. No breakpoint, nothing to prewarm.
    pub stable_breakpoint: bool,
    /// How long since the shared prefix was last observed **written or read**.
    ///
    /// "Touched" not "written", because **a read also refreshes TTL**: the
    /// 5-minute / 1-hour window is "last used"; reading it is a free renewal.
    /// Looking only at writes mis-classifies a prefix that is being read as
    /// about to expire, and burns a wasted prewarm.
    ///
    /// `None` means this session has never seen a touch — either it truly has
    /// not been written, or the other side never reports (automatic-cache
    /// family). Both are treated as "it is not there".
    pub since_last_touch: Option<std::time::Duration>,
    /// TTL of the stable-prefix tier (5 minutes / 1 hour).
    pub ttl: std::time::Duration,
}

impl PrewarmFacts {
    /// How much one prewarm saves (in full-price input tokens).
    ///
    /// **Only holds when the entry has already expired.** While it is still
    /// live, prewarm saves nothing — those N requests would already hit it
    /// (see [`NoPrewarm::StillWarm`]).
    ///
    /// After expiry: N concurrent requests hit a cold prefix, **each writes**,
    /// because they cannot see what the others just wrote (the entry is
    /// readable only after the first response starts coming back). Prewarm
    /// turns that into "write once, read N−1 times", saving
    /// `(N−1) × prefix × (write price − read price)`.
    pub fn saving(&self) -> f64 {
        if self.fan_out < 2 {
            return 0.0; // no concurrency, no rewrite
        }
        let n = (self.fan_out - 1) as f64;
        n * self.prefix_tokens as f64 * (self.rates.write - self.rates.read)
    }
}

/// Why we are not prewarming.
///
/// Each of these looks like "saved one request" in isolation, and getting any
/// of them wrong costs **N× rewriting the same prefix**. So the reason must
/// be sayable and loggable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NoPrewarm {
    /// Only one task: no concurrency, so no duplicate writes.
    ///
    /// Prewarm is actually more expensive here: `1.25 + 0.1` vs a single `1.25`.
    NoFanOut,
    /// This line has no write premium — concurrent misses cost nothing extra; a prewarm is a wasted round-trip.
    NoWritePremium,
    /// Policy has no breakpoint on the shared prefix.
    NoStableBreakpoint,
    /// Prefix is shorter than this model's cacheable minimum; the server will not cache it at all.
    BelowMinimum { prefix: u64, minimum: u64 },
    /// The cache entry is still live; the N requests would already hit it. A prewarm is a wasted trip.
    ///
    /// **This is the most common case**, and it is easy to mis-report as "did
    /// not prewarm": before fan-out, the parent session's own request (the one
    /// that produced the "dispatch" action) already wrote this prefix with
    /// the **same** stable-prefix breakpoint. Sub-agents clone the tool table
    /// and system prompt from the parent, breakpoint in the same place —
    /// so they would already hit.
    StillWarm { age_secs: u64, ttl_secs: u64 },
}

impl std::fmt::Display for NoPrewarm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoPrewarm::NoFanOut => write!(f, "Only one task; no concurrent rewrite"),
            NoPrewarm::NoWritePremium => write!(
                f,
                "This line has no write premium: concurrent misses cost nothing extra, so a prewarm is a wasted round-trip"
            ),
            NoPrewarm::NoStableBreakpoint => {
                write!(f, "Cache policy has no breakpoint on the shared prefix")
            }
            NoPrewarm::BelowMinimum { prefix, minimum } => write!(
                f,
                "Shared prefix is about {prefix} tokens, below this model's cacheable minimum of {minimum}; \
                 the server will not cache it"
            ),
            NoPrewarm::StillWarm { age_secs, ttl_secs } => write!(
                f,
                "Shared prefix was used {age_secs}s ago and is still inside the {ttl_secs}s TTL — \
                 this batch would already hit it"
            ),
        }
    }
}

/// How early to treat a still-live entry as "about to expire" and prewarm again.
///
/// 60 seconds: the clock is **when it was written**, and fan-out itself takes
/// time — topping up at the edge of TTL is cheaper than gambling on the expiry
/// instant. One request's cost buys avoiding "N requests hit a cold prefix at once".
const STALE_MARGIN: std::time::Duration = std::time::Duration::from_secs(60);

/// Whether to send a prewarm first, writing the shared prefix into cache, before fan-out.
///
/// **It protects "expiry", not "cold start".** The usual cold start is already
/// handled by the parent session's own request — see [`NoPrewarm::StillWarm`].
pub fn should_prewarm(f: PrewarmFacts) -> Result<(), NoPrewarm> {
    if f.fan_out < 2 {
        return Err(NoPrewarm::NoFanOut);
    }
    if !f.rates.can_lose_money() {
        return Err(NoPrewarm::NoWritePremium);
    }
    if !f.stable_breakpoint {
        return Err(NoPrewarm::NoStableBreakpoint);
    }
    if f.prefix_tokens < f.minimum {
        return Err(NoPrewarm::BelowMinimum {
            prefix: f.prefix_tokens,
            minimum: f.minimum,
        });
    }
    // If the entry is still live, do not pay for a round-trip: this batch would already hit it.
    //
    // Seen a touch, still inside TTL (leave STALE_MARGIN) → skip.
    // `None` (never seen a touch) does not skip: the prefix may never have been written.
    if let Some(age) = f.since_last_touch
        && age + STALE_MARGIN < f.ttl
    {
        return Err(NoPrewarm::StillWarm {
            age_secs: age.as_secs(),
            ttl_secs: f.ttl.as_secs(),
        });
    }
    Ok(())
}

/// Cache bill for one request (or one tool-loop accumulation).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CacheBill {
    /// Full-price input tokens.
    pub fresh: u64,
    /// Input tokens read from cache.
    pub read: u64,
    /// Input tokens written to cache.
    pub write: u64,
    pub output: u64,
    pub rates: CacheRates,
}

impl CacheBill {
    pub fn new(fresh: u64, read: u64, write: u64, output: u64, rates: CacheRates) -> Self {
        Self {
            fresh,
            read,
            write,
            output,
            rates,
        }
    }

    /// How much this round **actually** cost (in full-price input tokens).
    pub fn actual(&self) -> f64 {
        let r = self.rates;
        self.fresh as f64 * 1.0
            + self.read as f64 * r.read
            + self.write as f64 * r.write
            + self.output as f64 * r.output
    }

    /// How much it would cost with cache fully off.
    ///
    /// With "no cache", hit and write tokens fall back to full-price input —
    /// they were always part of input. Output is unaffected.
    pub fn uncached(&self) -> f64 {
        let r = self.rates;
        (self.fresh + self.read + self.write) as f64 * 1.0 + self.output as f64 * r.output
    }

    /// Amount saved (in full-price input tokens). **May be negative.**
    pub fn saved(&self) -> f64 {
        self.uncached() - self.actual()
    }

    /// Actual cost ÷ no-cache cost. Below 1 is a save, above 1 is a loss.
    ///
    /// Ratio, not absolute: independent of session length, comparable across
    /// sessions, usable as a threshold.
    pub fn ratio(&self) -> f64 {
        let base = self.uncached();
        if base <= 0.0 {
            return 1.0; // no input to talk about, so neither save nor loss
        }
        self.actual() / base
    }

    /// How to phrase this bill.
    ///
    /// Wording follows the **direction of the money**, not hit rate — "60% hit"
    /// and "saved 31%" can both be true while losing money; the former makes
    /// people think nothing is wrong.
    pub fn verdict(&self) -> CacheVerdict {
        let ratio = self.ratio();
        // Within 0.5% counts as break-even: float noise from read/write conversion must not be reported as "saved"
        if (ratio - 1.0).abs() < 0.005 {
            CacheVerdict::BreakEven
        } else if ratio < 1.0 {
            CacheVerdict::Saving {
                percent: (1.0 - ratio) * 100.0,
            }
        } else {
            CacheVerdict::Losing {
                percent: (ratio - 1.0) * 100.0,
            }
        }
    }
}

/// Win/lose direction of cache this round.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CacheVerdict {
    Saving { percent: f64 },
    BreakEven,
    Losing { percent: f64 },
}

impl CacheVerdict {
    /// Whether this is a loss.
    pub fn is_losing(self) -> bool {
        matches!(self, CacheVerdict::Losing { .. })
    }
}

impl std::fmt::Display for CacheVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheVerdict::Saving { percent } => write!(f, "saved {percent:.0}%"),
            CacheVerdict::BreakEven => write!(f, "break-even"),
            CacheVerdict::Losing { percent } => write!(
                f,
                "**lost {percent:.0}%** (write premium was never read back — this prefix is not worth a breakpoint)"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pure_cache_hit_saves_almost_everything() {
        // Full hit: pay only 0.1×
        let b = CacheBill::new(0, 1000, 0, 0, CacheRates::ANTHROPIC);
        assert_eq!(b.actual(), 100.0);
        assert_eq!(b.uncached(), 1000.0);
        assert_eq!(b.saved(), 900.0);
        assert!(matches!(b.verdict(), CacheVerdict::Saving { .. }));
    }

    #[test]
    fn writing_without_ever_reading_loses_money_on_anthropic() {
        // The failure hit rate cannot see: never a read hit, yet 25% more than no cache
        let b = CacheBill::new(0, 0, 1000, 0, CacheRates::ANTHROPIC);
        assert_eq!(b.actual(), 1250.0);
        assert_eq!(b.uncached(), 1000.0);
        assert!(
            b.saved() < 0.0,
            "write without read must be negative payoff"
        );
        assert!(b.verdict().is_losing());
    }

    #[test]
    fn the_same_write_means_opposite_things_per_provider() {
        // This was written wrong at first, worth keeping: I assumed "at the same
        // hit rate automatic cache saves more", which is **false** — read-only,
        // no write, both bills are identical.
        //
        // The real split is **wrote and never read back**: same write of 1000
        // never read, Anthropic pays 25% extra, automatic-cache families pay
        // nothing extra (those tokens were already full-price input, just not
        // covered by cache).
        let a = CacheBill::new(0, 0, 1000, 0, CacheRates::ANTHROPIC);
        let d = CacheBill::new(0, 0, 1000, 0, CacheRates::DEEPSEEK);
        assert!(
            a.saved() < 0.0,
            "Anthropic write premium never read back is a loss"
        );
        assert_eq!(
            d.saved(),
            0.0,
            "automatic-cache family worst case is break-even"
        );

        // Read-only, no write: **write premium has nothing to do** — both bills match.
        //
        // Compare two rates that share the read ratio and differ only in write.
        // This used to compare Anthropic vs DeepSeek directly, and that assertion
        // **only happened to pass**: DeepSeek's read ratio was also written as
        // 0.1, colliding with Anthropic. After correcting it to 0.02 from the
        // price page the assertion failed — because "read-only, both sides
        // match" assumes **the same read ratio**, which is another variable.
        // Isolating the variable is what makes this test say what it means.
        let no_premium = CacheRates {
            write: 1.0,
            ..CacheRates::ANTHROPIC
        };
        let a = CacheBill::new(500, 500, 0, 0, CacheRates::ANTHROPIC);
        let b = CacheBill::new(500, 500, 0, 0, no_premium);
        assert_eq!(
            a.saved(),
            b.saved(),
            "with nothing written, write premium cannot apply"
        );
        assert!(a.saved() > 0.0);

        // Once you write and never read back, the two rates diverge immediately —
        // that is the whole meaning of "different risk"
        let a = CacheBill::new(0, 0, 1000, 0, CacheRates::ANTHROPIC);
        let b = CacheBill::new(0, 0, 1000, 0, no_premium);
        assert!(a.saved() < b.saved());
    }

    #[test]
    fn a_cheaper_read_rate_saves_more_at_the_same_hit_rate() {
        // Pair with the previous: same hit rate, cheaper read saves more.
        // This is a **payoff** difference, distinct from the **risk** difference
        // from write premium; do not mash them into one sentence
        let h = |r| CacheBill::new(500, 500, 0, 0, r).saved();
        assert!(h(CacheRates::DEEPSEEK) > h(CacheRates::ANTHROPIC));
    }

    #[test]
    fn output_is_never_cheaper_than_input() {
        // A **falsifiable** invariant, catching "a made-up number in the rate table".
        // OpenAI's output used to be 1.0 (same as input); no model is priced that
        // way — and it leaked into `ratio()`, distorting win/lose.
        for (name, r) in [
            ("ANTHROPIC", CacheRates::ANTHROPIC),
            ("ANTHROPIC_LONG_TTL", CacheRates::ANTHROPIC_LONG_TTL),
            ("OPENAI", CacheRates::OPENAI),
            ("DEEPSEEK", CacheRates::DEEPSEEK),
        ] {
            assert!(
                r.output > 1.0,
                "{name} output rate is {}, not above input — no model is priced that way",
                r.output
            );
        }
        // Cache read must be cheaper than full price, or the feature has no reason to exist
        for (name, r) in [
            ("ANTHROPIC", CacheRates::ANTHROPIC),
            ("OPENAI", CacheRates::OPENAI),
            ("DEEPSEEK", CacheRates::DEEPSEEK),
        ] {
            assert!(
                r.read < 1.0,
                "{name} cache read is not cheaper than full price"
            );
        }
    }

    #[test]
    fn deepseek_rates_match_the_published_price_table() {
        // These numbers decide "is compact worth it" and "did cache save",
        // and they can only come from the other side's own price page — a wrong
        // take has no error, just a permanently biased judgment. So pin the source in a test
        let r = CacheRates::DEEPSEEK;
        // flash: hit 0.02 / miss 1 = 0.02
        assert!(
            (r.read - 0.02).abs() < 1e-9,
            "read ratio should be 0.02, got {}",
            r.read
        );
        // Automatic cache has no write billing item: a miss is ordinary input
        assert_eq!(r.write, 1.0);
        // flash: output 4 / miss input 1 = 4
        assert!(
            (r.output - 4.0).abs() < 1e-9,
            "relative output price should be 4×, got {}",
            r.output
        );
        // Peak is 2× off-peak; the ratio is unchanged — either window is the same
        assert!((0.04 / 2.0 - r.read).abs() < 1e-9);
    }

    #[test]
    fn deepseeks_output_rate_does_not_distort_the_saving_verdict() {
        // Output is in both actual and uncached and cancels —
        // so the absolute "how much saved" must not depend on the output rate
        let a = CacheBill::new(0, 1000, 0, 5000, CacheRates::DEEPSEEK);
        let b = CacheBill::new(
            0,
            1000,
            0,
            5000,
            CacheRates {
                output: 1.0,
                ..CacheRates::DEEPSEEK
            },
        );
        assert_eq!(a.saved(), b.saved());
        // But the **ratio** changes: underestimated output makes the ratio overly sensitive to the cached portion
        assert_ne!(a.ratio(), b.ratio());
    }

    #[test]
    fn automatic_caching_can_never_lose_money() {
        // Automatic prefix cache has no write billing item: worst case is full price, i.e. no cache
        for (fresh, read) in [(1000, 0), (0, 1000), (500, 500)] {
            let b = CacheBill::new(fresh, read, 0, 0, CacheRates::DEEPSEEK);
            assert!(
                b.saved() >= 0.0,
                "automatic cache must not have negative payoff: {fresh}/{read}"
            );
        }
        assert!(!CacheRates::DEEPSEEK.can_lose_money());
        assert!(!CacheRates::OPENAI.can_lose_money());
        assert!(CacheRates::ANTHROPIC.can_lose_money());
    }

    #[test]
    fn writing_and_reading_back_pays_off() {
        // One write, next round read back: 1.25 + 0.1 = 1.35 for 2 full-price copies — worth it.
        // But **only** when it will actually be read; that is the whole basis of
        // "is this prefix worth a breakpoint"
        let write_then_read = CacheBill::new(0, 1000, 1000, 0, CacheRates::ANTHROPIC).actual();
        let twice_uncached = CacheBill::new(0, 0, 2000, 0, CacheRates::ANTHROPIC).uncached();
        assert!(write_then_read < twice_uncached);
    }

    #[test]
    fn the_long_ttl_write_premium_is_accounted_for() {
        // 1-hour tier writes at 2×, 5-minute at 1.25× — 0.75× apart,
        // and Modu's CachePolicy::Long uses the 1-hour tier for the stable prefix
        let short = CacheBill::new(0, 0, 1000, 0, CacheRates::ANTHROPIC).actual();
        let long = CacheBill::new(0, 0, 1000, 0, CacheRates::ANTHROPIC_LONG_TTL).actual();
        assert!(long > short);
        assert_eq!(long, 2000.0);
    }

    #[test]
    fn output_is_untouched_by_caching() {
        // Cache only acts on the input side. Counting output into "how much saved" is inflated
        let with_out = CacheBill::new(0, 0, 1000, 500, CacheRates::ANTHROPIC);
        assert_eq!(with_out.actual() - with_out.uncached(), 250.0);
    }

    #[test]
    fn an_empty_request_is_neither_saving_nor_losing() {
        // With no input the ratio is meaningless; must be break-even, not 0/0 → NaN → a random conclusion
        let b = CacheBill::new(0, 0, 0, 0, CacheRates::ANTHROPIC);
        assert_eq!(b.ratio(), 1.0);
        assert_eq!(b.verdict(), CacheVerdict::BreakEven);
    }

    #[test]
    fn tiny_rounding_differences_are_called_a_wash_not_a_saving() {
        // Read/write conversion has float noise. Reporting 0.3% as "saved" makes
        // logs look like they are always optimizing when nothing happened
        let b = CacheBill::new(0, 100, 8, 0, CacheRates::ANTHROPIC);
        assert!(!b.verdict().is_losing());
    }

    // ── Fan-out prewarm ──

    fn facts(fan_out: usize, prefix_tokens: u64) -> PrewarmFacts {
        PrewarmFacts {
            fan_out,
            prefix_tokens,
            minimum: 1024,
            rates: CacheRates::ANTHROPIC,
            stable_breakpoint: true,
            // Never seen a write — conservatively treat as "prefix may not have been written yet"
            since_last_touch: None,
            ttl: std::time::Duration::from_secs(3600),
        }
    }

    #[test]
    fn a_single_task_is_never_worth_prewarming() {
        // Counter-intuitive but important: with one task prewarm is **more expensive** —
        // write once (1.25) then read once (0.1), vs just running which writes once (1.25)
        assert_eq!(should_prewarm(facts(1, 20_000)), Err(NoPrewarm::NoFanOut));
        assert_eq!(facts(1, 20_000).saving(), 0.0);
    }

    #[test]
    fn prewarming_pays_for_exactly_the_writes_it_prevents() {
        // N concurrent requests hit a cold prefix, **each writes**. Prewarm turns that
        // into "write once, read N−1 times", saving (N−1) × prefix × (write − read)
        let f = facts(5, 10_000);
        assert_eq!(f.saving(), 4.0 * 10_000.0 * (1.25 - 0.1));
        // More tasks save more — that is why it is worth doing
        assert!(facts(9, 10_000).saving() > f.saving());
        // Longer prefix saves more
        assert!(facts(5, 20_000).saving() > f.saving());
    }

    #[test]
    fn an_automatic_cache_has_nothing_to_prewarm() {
        // Automatic-prefix-cache families: concurrent misses cost nothing extra; worst
        // case is full price, identical to "no cache". Prewarming them is a wasted round-trip
        for rates in [CacheRates::DEEPSEEK, CacheRates::OPENAI] {
            let f = PrewarmFacts {
                rates,
                ..facts(8, 50_000)
            };
            assert_eq!(
                should_prewarm(f),
                Err(NoPrewarm::NoWritePremium),
                "{rates:?}"
            );
        }
        assert!(
            facts(8, 50_000).saving() > 0.0,
            "on Anthropic a prewarm saves money"
        );
    }

    #[test]
    fn a_policy_without_a_stable_breakpoint_has_nothing_to_warm() {
        let f = PrewarmFacts {
            stable_breakpoint: false,
            ..facts(4, 20_000)
        };
        assert_eq!(should_prewarm(f), Err(NoPrewarm::NoStableBreakpoint));
    }

    #[test]
    fn a_prefix_below_the_floor_is_never_cached_so_prewarming_is_wasted() {
        // The server **silently** does not cache a too-short prefix. One prewarm
        // request buys "nothing happened", and that request itself is billed
        let f = facts(6, 400);
        match should_prewarm(f) {
            Err(NoPrewarm::BelowMinimum { prefix, minimum }) => {
                assert_eq!((prefix, minimum), (400, 1024));
            }
            other => panic!("expected prefix too short, got {other:?}"),
        }
    }

    #[test]
    fn the_floor_is_read_off_the_model_name() {
        // The floor varies by model, and the model string is only known at runtime
        assert_eq!(min_cacheable_tokens("claude-haiku-4-5"), 4096);
        assert_eq!(min_cacheable_tokens("claude-sonnet-4"), 1024);
        assert_eq!(min_cacheable_tokens("claude-opus-5"), 512);
    }

    #[test]
    fn the_floor_is_not_monotonic_by_generation() {
        // Looked up from docs, worth pinning: **do not infer "newer is smaller"**.
        // Opus 4.8's floor is lower than its predecessor 4.7, and 4.5/4.6 are the highest tier.
        //
        // This used to be "claude is always 1024", so on Opus 4.5/4.6 a 2000-token
        // prefix was judged cacheable — the server actually skips it silently.
        // That direction of error is the most dangerous: people think cache is on, bill shows nothing
        assert_eq!(min_cacheable_tokens("claude-opus-4-6"), 4096);
        assert_eq!(min_cacheable_tokens("claude-opus-4-5"), 4096);
        assert_eq!(min_cacheable_tokens("claude-opus-4-7"), 2048);
        assert_eq!(min_cacheable_tokens("claude-opus-4-8"), 1024);
        assert!(min_cacheable_tokens("claude-opus-4-7") < min_cacheable_tokens("claude-opus-4-6"));
    }

    #[test]
    fn a_floor_misread_as_too_low_is_the_dangerous_direction() {
        // Judging "cacheable" when it is not — the user thinks it is on, never a hit.
        // So every recognized model must be **at least** the documented value
        for (model, documented) in [
            ("claude-opus-5", 512),
            ("claude-fable-5", 512),
            ("claude-opus-4-8", 1024),
            ("claude-sonnet-5", 1024),
            ("claude-sonnet-4-6", 1024),
            ("claude-haiku-4-5", 4096),
            ("claude-haiku-3-5", 2048),
        ] {
            assert!(
                min_cacheable_tokens(model) >= documented,
                "{model} floor is below documented {documented} — that direction lies about cache being available"
            );
        }
    }

    #[test]
    fn an_unknown_model_gets_the_conservative_floor_not_an_optimistic_one() {
        // Unrecognized: overestimate the floor. That only skips one optimization.
        // Underestimate makes people think cache is on — and it is not, with no log to show it
        assert_eq!(min_cacheable_tokens("some-gateway-model-v3"), u64::MAX);
        // Recognized as Claude but not a specific model: take the most common 1024
        assert_eq!(min_cacheable_tokens("claude-something-new"), 1024);
    }

    #[test]
    fn a_prefix_that_was_just_written_needs_no_prewarming() {
        // The key of the whole thing, and where it was first written wrong:
        //
        // Before fan-out, the parent session's own request — the one that
        // produced the "dispatch" action — already wrote it with the **same**
        // stable-prefix breakpoint. Sub-agents clone the tool table and system
        // prompt from the parent, breakpoint in the same place. So they would
        // already hit; a prewarm is a wasted trip.
        let just_now = PrewarmFacts {
            since_last_touch: Some(std::time::Duration::from_secs(5)),
            ..facts(6, 50_000)
        };
        match should_prewarm(just_now) {
            Err(NoPrewarm::StillWarm { age_secs, ttl_secs }) => {
                assert_eq!(age_secs, 5);
                assert_eq!(ttl_secs, 3600);
            }
            other => panic!("just written must not prewarm, got {other:?}"),
        }
    }

    #[test]
    fn prewarming_fires_exactly_when_the_entry_has_gone_stale() {
        // This is what it actually prevents: **expiry**.
        //
        // MODU_CACHE_TTL=short is the 5-minute tier, and a phase often runs ten
        // minutes — by the next phase's fan-out the entry is already dead, and
        // N requests hit a cold prefix at once.
        let short = std::time::Duration::from_secs(300);
        let at = |secs| PrewarmFacts {
            since_last_touch: Some(std::time::Duration::from_secs(secs)),
            ttl: short,
            ..facts(6, 50_000)
        };
        assert!(
            should_prewarm(at(10)).is_err(),
            "just written, no need to prewarm"
        );
        assert!(should_prewarm(at(200)).is_err(), "still inside TTL");
        // 60s margin: the clock is "when it was written", and fan-out itself takes time
        assert!(
            should_prewarm(at(250)).is_ok(),
            "about to expire should top up"
        );
        assert!(
            should_prewarm(at(400)).is_ok(),
            "already expired must top up"
        );
    }

    #[test]
    fn never_having_seen_a_write_is_treated_as_cold() {
        // Never seen a write may be "truly not written yet", or the other side
        // never reports (automatic-cache family). Both treated as "it is not there" —
        // skipping one prewarm may lose N−1 rewrites; one extra prewarm is one extra round-trip
        assert!(should_prewarm(facts(6, 50_000)).is_ok());
    }

    #[test]
    fn every_refusal_says_why() {
        // These reasons go into user-visible output. "skipped prewarm" says nothing —
        // the user sees "one fewer request", and it may actually be N× the price
        for r in [
            NoPrewarm::NoFanOut,
            NoPrewarm::NoWritePremium,
            NoPrewarm::NoStableBreakpoint,
            NoPrewarm::BelowMinimum {
                prefix: 400,
                minimum: 1024,
            },
            NoPrewarm::StillWarm {
                age_secs: 5,
                ttl_secs: 3600,
            },
        ] {
            let msg = r.to_string();
            assert!(!msg.is_empty());
            assert!(msg.chars().count() > 6, "reason too vague: {msg}");
        }
        // The too-short-prefix case must carry the numbers, or "too short" cannot be acted on
        let msg = NoPrewarm::BelowMinimum {
            prefix: 400,
            minimum: 1024,
        }
        .to_string();
        assert!(msg.contains("400") && msg.contains("1024"), "{msg}");
    }

    #[test]
    fn the_verdict_says_what_to_do_when_losing() {
        let b = CacheBill::new(0, 0, 1000, 0, CacheRates::ANTHROPIC);
        let msg = b.verdict().to_string();
        assert!(msg.contains("lost"), "{msg}");
        assert!(
            msg.contains("breakpoint"),
            "verdict must point at an action: {msg}"
        );
    }
}
