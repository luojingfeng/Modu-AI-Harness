//! How hard the model should think before answering.
//!
//! # Requesting a level is not the same as getting it
//!
//! The ladder is the one the user picks from. What the model actually does with
//! it is the **backend's** business, and backends differ — DeepSeek's own
//! routing table collapses several rungs onto one:
//!
//! | requested | actually used |
//! |---|---|
//! | `minimal` | low |
//! | `low` | low |
//! | `medium` | high |
//! | `high` | high |
//! | `xhigh` | high |
//! | `max` | max |
//!
//! That is why this module exposes both halves: [`Effort`] is what a client
//! asks for, [`EffortMapping`] is what a given backend will honour. A picker
//! that showed six equal-looking rungs would be claiming a resolution the
//! backend does not have, so the UI renders `apply()`'s answer beside the
//! choice.
//!
//! # Why the mapping is computed here and not in the client
//!
//! The TUI is a client: it holds a model *label*, not the endpoint. The
//! endpoint comes from the environment or the active profile, resolved by
//! `modu-cli`'s config lookup. Re-deriving that resolution in the client would
//! mean a second copy of the precedence rules — the failure
//! `crate::orchestrate`'s neighbours and `crates/tui/src/composer.rs` both
//! record ("Deriving it twice is how the two drift apart"). So the backend
//! computes the answer and sends it; the client only displays it.

/// Reasoning intensity requested for a turn.
///
/// **Append new levels at the end.** The wire encoding (`postcard`, via
/// `modu-protocol`) numbers variants by position, so reordering or removing one
/// silently changes what an older peer decodes. `PROTOCOL_VERSION`
/// (`crates/protocol/src/lib.rs`) is declared for this purpose but the
/// handshake that would compare it is not implemented — nothing else is
/// guarding this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effort {
    /// Do not ask the model to reason. On a backend whose default is "think",
    /// this is the only rung that is a real off switch.
    Off,
    Low,
    Medium,
    /// The default, which is what today's clients already show.
    ///
    /// Both DeepSeek protocols reason by default at this level, so choosing it
    /// changes nothing there — the previous behaviour was "display `high`, send
    /// nothing", and this sends `high`. On an endpoint that is *not* on by
    /// default, this turns reasoning on where it used to be absent.
    #[default]
    High,
    XHigh,
    Max,
}

impl Effort {
    /// Every rung, weakest first. The order is also the order a picker lists.
    pub const ALL: [Effort; 6] = [
        Effort::Off,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    /// Name used on the wire and on the command line.
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Off => "off",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }

    /// Parse a name, case-insensitively.
    ///
    /// Accepts the two spellings a person actually types: the display form
    /// (`xhigh`) and the spaced form (`x-high`). Deliberately does **not**
    /// accept `minimal` or `ultra` — the backend knows them, but they are not
    /// rungs this client offers, and silently accepting a name that no menu
    /// lists is how a user ends up on a level they cannot see or unset.
    pub fn parse(s: &str) -> Option<Effort> {
        let t = s.trim().to_ascii_lowercase().replace('-', "");
        Effort::ALL
            .into_iter()
            .find(|e| e.as_str().replace('-', "") == t)
    }

    /// The next rung up, wrapping to the bottom. Used by Shift+Tab.
    pub fn next(self) -> Effort {
        match self {
            Effort::Off => Effort::Low,
            Effort::Low => Effort::Medium,
            Effort::Medium => Effort::High,
            Effort::High => Effort::XHigh,
            Effort::XHigh => Effort::Max,
            Effort::Max => Effort::Off,
        }
    }

    /// Rung index, for a picker's dot gauge.
    pub fn index(self) -> usize {
        Effort::ALL.iter().position(|e| *e == self).unwrap_or(0)
    }
}

/// What a backend will actually do with a requested [`Effort`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffortMapping {
    /// Every rung is passed through unchanged.
    ///
    /// The safe default: an endpoint we have no measurements for gets exactly
    /// what was asked, and the UI shows no annotation rather than a guess.
    Identity,
    /// DeepSeek collapses the ladder (table in the serverle docs).
    DeepSeek,
}

impl EffortMapping {
    /// Which mapping applies to an endpoint.
    ///
    /// Keyed on the endpoint, not the model name: the collapse is done by the
    /// API's routing layer, so every model behind it behaves the same way.
    /// Unrecognised endpoints get [`EffortMapping::Identity`] — the same
    /// "unrecognised means do not claim anything" stance as
    /// `Config::allows_cache_routing_key` and `CacheRates`.
    pub fn of(base_url: &str) -> Self {
        let e = base_url.to_ascii_lowercase();
        if e.contains("api.deepseek.com") {
            EffortMapping::DeepSeek
        } else {
            EffortMapping::Identity
        }
    }

    /// The rung this backend will use for `requested`.
    pub fn apply(self, requested: Effort) -> Effort {
        match self {
            EffortMapping::Identity => requested,
            EffortMapping::DeepSeek => match requested {
                // `none` is the one rung DeepSeek does not fold: it turns
                // thinking off outright, which is the whole point of `Off`.
                Effort::Off => Effort::Off,
                // `minimal` folds up to low; we do not offer `minimal`, and
                // `low` maps to itself.
                Effort::Low => Effort::Low,
                Effort::Medium | Effort::High | Effort::XHigh => Effort::High,
                Effort::Max => Effort::Max,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rung_survives_a_round_trip_through_its_name() {
        for e in Effort::ALL {
            assert_eq!(Effort::parse(e.as_str()), Some(e), "{e:?}");
        }
    }

    #[test]
    fn the_spaced_spelling_parses_too() {
        // People write `x-high`; the menu says `xhigh`. Both must land on the
        // same rung or the command line and the picker disagree.
        assert_eq!(Effort::parse("x-high"), Some(Effort::XHigh));
        assert_eq!(Effort::parse("  MAX "), Some(Effort::Max));
    }

    #[test]
    fn names_the_menu_does_not_offer_are_refused() {
        // The backend accepts `minimal` and `ultra`. Taking them would put the
        // user on a rung no menu lists, with no way to see where they are.
        assert_eq!(Effort::parse("minimal"), None);
        assert_eq!(Effort::parse("ultra"), None);
        assert_eq!(Effort::parse(""), None);
    }

    #[test]
    fn the_default_is_the_rung_that_changes_nothing() {
        // The footer has always said `high`, and both DeepSeek protocols reason
        // at high by default — so making the setting real must not move anyone.
        assert_eq!(Effort::default(), Effort::High);
    }

    #[test]
    fn next_walks_the_whole_ladder_and_returns() {
        let mut e = Effort::Off;
        for _ in 0..Effort::ALL.len() {
            e = e.next();
        }
        assert_eq!(e, Effort::Off, "a full cycle must come back to the start");
    }

    #[test]
    fn deepseek_folds_the_middle_rungs_and_says_so() {
        // Measured, and matching DeepSeek's published table. The point of
        // `apply` existing at all: the picker can tell the user that `xhigh`
        // and `high` are the same request here.
        let m = EffortMapping::of("https://api.deepseek.com");
        assert_eq!(m, EffortMapping::DeepSeek);
        for (asked, got) in [
            (Effort::Off, Effort::Off),
            (Effort::Low, Effort::Low),
            (Effort::Medium, Effort::High),
            (Effort::High, Effort::High),
            (Effort::XHigh, Effort::High),
            (Effort::Max, Effort::Max),
        ] {
            assert_eq!(m.apply(asked), got, "{asked:?}");
        }
    }

    #[test]
    fn an_unknown_endpoint_promises_nothing_it_cannot_keep() {
        // Default-deny, the same stance as the cache-routing whitelist: an
        // endpoint we have not measured gets the rung it asked for, and the UI
        // shows no fold annotation.
        for url in [
            "https://api.anthropic.com",
            "https://api.openai.com",
            "http://127.0.0.1:1",
        ] {
            let m = EffortMapping::of(url);
            assert_eq!(m, EffortMapping::Identity, "{url}");
            for e in Effort::ALL {
                assert_eq!(m.apply(e), e, "{url} {e:?}");
            }
        }
    }
}
