//! Subscription failover router: seamless automatic rotation across multiple
//! API subscriptions and model combinations when a route hits quota, rate-limit,
//! or credential errors.
//!
//! A [`FailoverRouter`] is wrapped in `Arc` and shared between a session's main
//! [`crate::Agent`] and all sub-agents / reviewers it spawns. Whenever any
//! agent observes that route `i` is quota-exhausted (e.g. HTTP 402 with a
//! subscription-limit message, or HTTP 429), it marks route `i` in
//! cooldown inside the shared state and immediately advances to the next
//! healthy route — so sibling sub-agents and subsequent turns stop hitting the
//! exhausted subscription without interrupting the task.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use modu_protocol::GroupRouteStatusView;
use modu_provider::{FailoverReason, Provider};

use crate::agent::AgentError;
use crate::config::Config;
use crate::models::{FailoverStrategy, GroupRoute, ModelGroup, ModelProfile};

/// Default cooldown when a route hits hard quota / billing exhaustion (30 min).
pub const DEFAULT_GROUP_COOLDOWN_SECS: u64 = 1800;

/// Default cooldown for transient HTTP 429 rate limits when no `Retry-After` is given.
const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(60);

/// When a healthy backup subscription is available, do not sleep longer than this
/// on HTTP 429 `Retry-After` — fail fast and rotate to the backup instead.
pub const FAILOVER_FAST_RETRY_AFTER_CAP: Duration = Duration::from_secs(10);

/// If every route in a pool is in cooldown, auto-wait only when the earliest
/// recovery is at most this long (covers brief synchronized 429 bursts without
/// hanging forever on hard 30-minute quota exhaustion).
const MAX_ALL_COOLDOWN_WAIT: Duration = Duration::from_secs(30);

/// Factory used to build a provider for a switched route. Defaults to
/// `modu_provider::Client::new`; tests inject scripted providers.
pub type ProviderFactory =
    Arc<dyn Fn(&Config, bool) -> Result<Arc<dyn Provider>, AgentError> + Send + Sync>;

/// One concrete, ready endpoint+model entry resolved from a [`ModelGroup`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoute {
    /// Display label, e.g. `go-v4.1-flash` or `go-v4.1-flash@glm-5`.
    pub label: String,
    /// Underlying saved [`ModelProfile`] name.
    pub profile_name: String,
    /// Full resolved profile (with any per-route model override applied).
    pub profile: ModelProfile,
}

impl ResolvedRoute {
    pub fn from_profile(profile: ModelProfile, model_override: Option<&str>) -> Self {
        let profile_name = profile.name.clone();
        let override_clean = model_override
            .map(str::trim)
            .filter(|m| !m.is_empty() && *m != profile.model);
        let (label, resolved) = match override_clean {
            Some(model) => {
                let mut p = profile;
                p.model = model.to_string();
                p.responses_capabilities = None;
                (format!("{profile_name}@{model}"), p)
            }
            None => (profile_name.clone(), profile),
        };
        Self {
            label,
            profile_name,
            profile: resolved,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct RouteHealth {
    cooldown_until: Option<Instant>,
    last_reason: Option<String>,
    last_error: Option<String>,
    fail_count: u32,
}

#[derive(Debug)]
struct RouterState {
    active_index: usize,
    health: Vec<RouteHealth>,
    switches: u64,
}

/// Outcome of reporting a failover-eligible error on the current route.
#[derive(Debug, Clone)]
pub enum FailoverDecision {
    /// Switch immediately to another healthy route.
    Switch {
        from_idx: usize,
        from_label: String,
        to_idx: usize,
        route: ResolvedRoute,
        cooldown: Duration,
    },
    /// Every route is briefly rate-limited; sleep `wait` then retry `route`.
    WaitAndRetry {
        wait: Duration,
        to_idx: usize,
        route: ResolvedRoute,
    },
    /// All routes in the pool are exhausted or already tried in this attempt.
    AllExhausted { summary: String },
}

/// Shared runtime state for an active [`ModelGroup`].
pub struct FailoverRouter {
    group_name: String,
    routes: Vec<ResolvedRoute>,
    cooldown: Duration,
    strategy: FailoverStrategy,
    state: Mutex<RouterState>,
    provider_factory: Option<ProviderFactory>,
}

impl std::fmt::Debug for FailoverRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("FailoverRouter")
            .field("group_name", &self.group_name)
            .field("routes", &self.routes.len())
            .field("active_index", &state.active_index)
            .field("switches", &state.switches)
            .field("strategy", &self.strategy)
            .field("cooldown_secs", &self.cooldown.as_secs())
            .finish()
    }
}

impl FailoverRouter {
    pub fn new(
        group_name: impl Into<String>,
        routes: Vec<ResolvedRoute>,
        cooldown: Duration,
        strategy: FailoverStrategy,
    ) -> Result<Self, String> {
        let group_name = group_name.into();
        if routes.is_empty() {
            return Err(format!(
                "subscription pool `{group_name}` has no ready routes — check API keys or login status"
            ));
        }
        let len = routes.len();
        Ok(Self {
            group_name,
            routes,
            cooldown: cooldown.max(Duration::from_secs(1)),
            strategy,
            state: Mutex::new(RouterState {
                active_index: 0,
                health: vec![RouteHealth::default(); len],
                switches: 0,
            }),
            provider_factory: None,
        })
    }

    pub fn from_group(group: &ModelGroup, routes: Vec<ResolvedRoute>) -> Result<Self, String> {
        Self::new(
            group.name.clone(),
            routes,
            Duration::from_secs(group.cooldown_secs.max(1)),
            group.strategy,
        )
    }

    /// Inject a custom provider factory (used by deterministic tests).
    pub fn with_provider_factory(mut self, factory: ProviderFactory) -> Self {
        self.provider_factory = Some(factory);
        self
    }

    pub fn group_name(&self) -> &str {
        &self.group_name
    }

    pub fn strategy(&self) -> FailoverStrategy {
        self.strategy
    }

    pub fn cooldown(&self) -> Duration {
        self.cooldown
    }

    pub fn routes(&self) -> &[ResolvedRoute] {
        &self.routes
    }

    pub fn switches(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .switches
    }

    pub fn active_index(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_index
    }

    /// Select the route that should handle the next request right now.
    pub fn current_route(&self) -> (usize, ResolvedRoute) {
        self.current_route_at(Instant::now())
    }

    pub(crate) fn current_route_at(&self, now: Instant) -> (usize, ResolvedRoute) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let len = self.routes.len();
        let is_healthy = |h: &RouteHealth| h.cooldown_until.is_none_or(|until| until <= now);

        let chosen = match self.strategy {
            FailoverStrategy::Priority => (0..len)
                .find(|&i| is_healthy(&state.health[i]))
                .unwrap_or_else(|| earliest_cooldown_index(&state.health, state.active_index)),
            FailoverStrategy::Sticky => {
                if is_healthy(&state.health[state.active_index]) {
                    state.active_index
                } else {
                    (1..len)
                        .map(|offset| (state.active_index + offset) % len)
                        .find(|&i| is_healthy(&state.health[i]))
                        .unwrap_or_else(|| {
                            earliest_cooldown_index(&state.health, state.active_index)
                        })
                }
            }
        };
        state.active_index = chosen;
        (chosen, self.routes[chosen].clone())
    }

    /// Whether at least one OTHER route in this pool is currently healthy
    /// (outside cooldown). When true, HTTP clients use fast-fail 429 settings
    /// so we rotate immediately instead of sleeping on a limited subscription.
    pub fn has_other_healthy_route(&self, current_idx: usize) -> bool {
        self.has_other_healthy_route_at(current_idx, Instant::now())
    }

    pub(crate) fn has_other_healthy_route_at(&self, current_idx: usize, now: Instant) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .health
            .iter()
            .enumerate()
            .any(|(i, h)| i != current_idx && h.cooldown_until.is_none_or(|until| until <= now))
    }

    /// Record a failover-eligible error on `failed_idx` and pick the next route.
    pub fn mark_failed_and_advance(
        &self,
        failed_idx: usize,
        reason: FailoverReason,
        retry_after: Option<Duration>,
        error_summary: String,
        tried: &HashSet<usize>,
    ) -> FailoverDecision {
        self.mark_failed_and_advance_at(
            failed_idx,
            reason,
            retry_after,
            error_summary,
            tried,
            Instant::now(),
        )
    }

    pub(crate) fn mark_failed_and_advance_at(
        &self,
        failed_idx: usize,
        reason: FailoverReason,
        retry_after: Option<Duration>,
        error_summary: String,
        tried: &HashSet<usize>,
        now: Instant,
    ) -> FailoverDecision {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let len = self.routes.len();
        let failed_idx = failed_idx.min(len.saturating_sub(1));

        let cd = match reason {
            FailoverReason::QuotaExhausted => retry_after.unwrap_or(self.cooldown),
            FailoverReason::RateLimited => {
                retry_after.unwrap_or_else(|| DEFAULT_RATE_LIMIT_COOLDOWN.min(self.cooldown))
            }
            FailoverReason::AuthFailed => self.cooldown,
        }
        .max(Duration::from_secs(1));

        {
            let entry = &mut state.health[failed_idx];
            entry.cooldown_until = Some(now + cd);
            entry.last_reason = Some(reason.label().to_string());
            entry.last_error = Some(error_summary);
            entry.fail_count = entry.fail_count.saturating_add(1);
        }

        // First preference: an untried route that is NOT in cooldown.
        let next_healthy = (1..len)
            .map(|offset| (failed_idx + offset) % len)
            .find(|&i| {
                !tried.contains(&i)
                    && state.health[i]
                        .cooldown_until
                        .is_none_or(|until| until <= now)
            });

        if let Some(to_idx) = next_healthy {
            state.active_index = to_idx;
            state.switches = state.switches.saturating_add(1);
            return FailoverDecision::Switch {
                from_idx: failed_idx,
                from_label: self.routes[failed_idx].label.clone(),
                to_idx,
                route: self.routes[to_idx].clone(),
                cooldown: cd,
            };
        }

        // Every untried route is currently in cooldown (or every route was tried).
        // If all routes were only briefly rate-limited (<= MAX_ALL_COOLDOWN_WAIT),
        // wait for the earliest one instead of aborting the task.
        let earliest = state
            .health
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                let until = h.cooldown_until?;
                let remaining = until.saturating_duration_since(now);
                Some((i, remaining))
            })
            .min_by_key(|(_, rem)| *rem);

        let all_tried = tried.len() >= self.routes.len();
        let within_wait_retry_cap = tried.len() < self.routes.len().saturating_mul(2);
        if let Some((to_idx, wait)) = earliest
            && wait <= MAX_ALL_COOLDOWN_WAIT
            && (!tried.contains(&to_idx)
                || (all_tried && within_wait_retry_cap && reason == FailoverReason::RateLimited))
        {
            state.active_index = to_idx;
            state.switches = state.switches.saturating_add(1);
            return FailoverDecision::WaitAndRetry {
                wait,
                to_idx,
                route: self.routes[to_idx].clone(),
            };
        }

        // Build an actionable summary of every route in the pool.
        let details: Vec<String> = self
            .routes
            .iter()
            .enumerate()
            .map(|(i, route)| {
                let h = &state.health[i];
                let reason = h.last_reason.as_deref().unwrap_or("unavailable");
                let rem = h
                    .cooldown_until
                    .map(|u| u.saturating_duration_since(now).as_secs())
                    .unwrap_or(0);
                if rem > 0 {
                    format!("{} ({reason}, cooldown {}s)", route.label, rem)
                } else {
                    format!("{} ({reason})", route.label)
                }
            })
            .collect();
        FailoverDecision::AllExhausted {
            summary: format!(
                "all {} subscription route(s) in pool `{}` are exhausted: {}",
                self.routes.len(),
                self.group_name,
                details.join("; ")
            ),
        }
    }

    /// Clear cooldown / failure state once a route completes a request cleanly.
    pub fn mark_success(&self, idx: usize) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state.health.get_mut(idx) {
            entry.cooldown_until = None;
            entry.last_reason = None;
            entry.last_error = None;
            entry.fail_count = 0;
        }
    }

    /// Manually advance to the next route (prefers a healthy one, else next in order).
    pub fn manual_rotate(&self) -> Option<(usize, String, usize, ResolvedRoute)> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let len = self.routes.len();
        if len <= 1 {
            return None;
        }
        let now = Instant::now();
        let from_idx = state.active_index;
        let to_idx = (1..len)
            .map(|offset| (from_idx + offset) % len)
            .find(|&i| {
                state.health[i]
                    .cooldown_until
                    .is_none_or(|until| until <= now)
            })
            .unwrap_or((from_idx + 1) % len);
        state.active_index = to_idx;
        state.switches = state.switches.saturating_add(1);
        Some((
            from_idx,
            self.routes[from_idx].label.clone(),
            to_idx,
            self.routes[to_idx].clone(),
        ))
    }

    /// Clear all route cooldowns (e.g. after topping up or quota reset).
    pub fn reset_cooldowns(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for entry in &mut state.health {
            entry.cooldown_until = None;
            entry.last_reason = None;
            entry.last_error = None;
            entry.fail_count = 0;
        }
    }

    /// Build a [`Provider`] configured for `config`, applying fast-fail 429
    /// settings when another healthy backup subscription is ready right now.
    pub fn build_provider(
        &self,
        config: &Config,
        route_idx: usize,
    ) -> Result<Arc<dyn Provider>, AgentError> {
        let has_backup = self.has_other_healthy_route(route_idx);
        if let Some(factory) = &self.provider_factory {
            return factory(config, has_backup);
        }
        let mut client = config.build_client()?;
        if has_backup {
            // Another healthy subscription is ready right now: at most 1 quick
            // retry on generic 429, and never sleep >10s on Retry-After.
            client = client
                .with_rate_limit_retries(Some(1))
                .with_fail_fast_retry_after(Some(FAILOVER_FAST_RETRY_AFTER_CAP));
        }
        Ok(Arc::new(client))
    }

    /// Snapshot per-route runtime status for `/pool` and `/pool status`.
    pub fn route_statuses(&self) -> Vec<GroupRouteStatusView> {
        let now = Instant::now();
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.routes
            .iter()
            .enumerate()
            .map(|(i, route)| {
                let h = &state.health[i];
                let remaining = h
                    .cooldown_until
                    .map(|u| u.saturating_duration_since(now).as_secs())
                    .unwrap_or(0);
                GroupRouteStatusView {
                    label: route.label.clone(),
                    profile: route.profile_name.clone(),
                    model: route.profile.model.clone(),
                    base_url: route.profile.base_url.clone(),
                    ready: route.profile.is_ready(),
                    active: i == state.active_index,
                    cooldown_remaining_secs: remaining,
                    last_reason: if remaining > 0 {
                        h.last_reason.clone()
                    } else {
                        None
                    },
                }
            })
            .collect()
    }
}

fn earliest_cooldown_index(health: &[RouteHealth], fallback: usize) -> usize {
    health
        .iter()
        .enumerate()
        .min_by_key(|(_, h)| h.cooldown_until)
        .map(|(i, _)| i)
        .unwrap_or(fallback)
}

/// Parse a route token written by a user in CLI/TUI/JSON shorthand:
/// - `go-v4.1-flash` -> `GroupRoute { profile: "go-v4.1-flash", model: None }`
/// - `go-v4.1-flash@glm-5` -> `GroupRoute { profile: "go-v4.1-flash", model: Some("glm-5") }`
pub fn parse_route_token(raw: &str) -> Option<GroupRoute> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((profile, model)) = trimmed.split_once('@') {
        let profile = profile.trim();
        let model = model.trim();
        if profile.is_empty() {
            return None;
        }
        Some(GroupRoute {
            profile: profile.to_string(),
            model: (!model.is_empty()).then(|| model.to_string()),
        })
    } else {
        Some(GroupRoute {
            profile: trimmed.to_string(),
            model: None,
        })
    }
}

/// Expand user-specified API subscription list and optional model combination list
/// into an ordered list of [`GroupRoute`]s.
///
/// - When `models` is empty: each entry in `apis` is parsed as `profile` or `profile@model`.
/// - When `models` is non-empty: builds the ordered combination `models × apis`
///   (exhaust all API subscriptions for preferred model #1 before falling back to model #2).
pub fn expand_combo_routes(apis: &[String], models: &[String]) -> Vec<GroupRoute> {
    let clean_models: Vec<String> = models
        .iter()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if clean_models.is_empty() {
        for raw in apis {
            if let Some(route) = parse_route_token(raw) {
                let key = (
                    route.profile.to_ascii_lowercase(),
                    route.model.as_deref().unwrap_or("").to_ascii_lowercase(),
                );
                if seen.insert(key) {
                    out.push(route);
                }
            }
        }
        return out;
    }

    for model in &clean_models {
        for raw in apis {
            let Some(base) = parse_route_token(raw) else {
                continue;
            };
            let route = GroupRoute {
                profile: base.profile,
                model: Some(model.clone()),
            };
            let key = (
                route.profile.to_ascii_lowercase(),
                model.to_ascii_lowercase(),
            );
            if seen.insert(key) {
                out.push(route);
            }
        }
    }
    out
}

/// Parse `/pool set <name> ...` arguments into a [`ModelGroup`].
///
/// Supports both explicit route lists and API×Model combination flags:
/// - `/pool set go-auto sub1 sub2 deepseek@deepseek-flash`
/// - `/pool set go-combo --apis sub1,sub2 --models deepseek-v4.1-flash,glm-5 --strategy sticky --cooldown 1800`
pub fn parse_pool_set_command(args: &str) -> Result<ModelGroup, String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let Some((name, rest)) = tokens.split_first() else {
        return Err(
            "usage: /pool set <name> <profile[@model]>... [--apis a,b] [--models m1,m2] [--strategy sticky|priority] [--cooldown 1800]"
                .into(),
        );
    };
    let name = name.trim();
    if name.is_empty() || name.starts_with('-') {
        return Err("pool name must come first (e.g. `/pool set my-pool sub1 sub2`)".into());
    }

    let mut apis: Vec<String> = Vec::new();
    let mut models: Vec<String> = Vec::new();
    let mut strategy = FailoverStrategy::Sticky;
    let mut cooldown_secs = DEFAULT_GROUP_COOLDOWN_SECS;

    let mut i = 0;
    while i < rest.len() {
        let tok = rest[i];
        if let Some(val) = tok.strip_prefix("--apis=") {
            apis.extend(split_csv(val));
        } else if tok == "--apis" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--apis expects a comma-separated list of profile names".into());
            };
            apis.extend(split_csv(val));
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--models=") {
            models.extend(split_csv(val));
        } else if tok == "--models" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--models expects a comma-separated list of model ids".into());
            };
            models.extend(split_csv(val));
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--strategy=") {
            strategy = FailoverStrategy::parse(val).ok_or_else(|| {
                format!("unknown strategy `{val}` (expected `sticky` or `priority`)")
            })?;
        } else if tok == "--strategy" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--strategy expects `sticky` or `priority`".into());
            };
            strategy = FailoverStrategy::parse(val).ok_or_else(|| {
                format!("unknown strategy `{val}` (expected `sticky` or `priority`)")
            })?;
            i += 1;
        } else if let Some(val) = tok.strip_prefix("--cooldown=") {
            cooldown_secs = parse_cooldown_secs(val)?;
        } else if tok == "--cooldown" {
            let Some(val) = rest.get(i + 1) else {
                return Err("--cooldown expects seconds (e.g. 1800)".into());
            };
            cooldown_secs = parse_cooldown_secs(val)?;
            i += 1;
        } else if tok.starts_with("--") {
            return Err(format!("unknown option `{tok}`"));
        } else {
            apis.extend(split_csv(tok));
        }
        i += 1;
    }

    let routes = expand_combo_routes(&apis, &models);
    if routes.is_empty() {
        return Err("pool needs at least one route (e.g. `/pool set go-auto sub1 sub2`)".into());
    }

    Ok(ModelGroup {
        name: name.to_string(),
        routes,
        cooldown_secs,
        strategy,
    })
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_cooldown_secs(raw: &str) -> Result<u64, String> {
    let v: u64 = raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid cooldown `{raw}` — enter seconds (e.g. 1800)"))?;
    if v == 0 {
        return Err("cooldown must be greater than zero seconds".into());
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(name: &str, model: &str) -> ResolvedRoute {
        ResolvedRoute::from_profile(
            ModelProfile {
                name: name.into(),
                base_url: "https://opencode.ai/zen/go/v1".into(),
                api_key: format!("key-{name}"),
                model: model.into(),
                protocol: "openai".into(),
                context_window: 1_000_000,
                auth_mode: "api_key".into(),
                responses_capabilities: None,
                ..Default::default()
            },
            None,
        )
    }

    #[test]
    fn sticky_rotation_advances_through_subscriptions_and_stops_when_all_exhausted() {
        let router = FailoverRouter::new(
            "opencode-go",
            vec![
                route("go-1", "deepseek-v4.1-flash"),
                route("go-2", "deepseek-v4.1-flash"),
                route("go-3", "deepseek-v4.1-flash"),
            ],
            Duration::from_secs(1800),
            FailoverStrategy::Sticky,
        )
        .unwrap();

        let now = Instant::now();
        let (idx, r) = router.current_route_at(now);
        assert_eq!(idx, 0);
        assert_eq!(r.label, "go-1");

        let mut tried = HashSet::from([0usize]);
        let dec = router.mark_failed_and_advance_at(
            0,
            FailoverReason::QuotaExhausted,
            None,
            "limit is used up".into(),
            &tried,
            now,
        );
        match dec {
            FailoverDecision::Switch {
                from_idx,
                to_idx,
                route,
                ..
            } => {
                assert_eq!(from_idx, 0);
                assert_eq!(to_idx, 1);
                assert_eq!(route.label, "go-2");
            }
            other => panic!("expected Switch, got {other:?}"),
        }

        // Sticky keeps route 1 even after route 0's cooldown expires.
        let later = now + Duration::from_secs(2000);
        assert_eq!(router.current_route_at(later).0, 1);

        // Exhaust route 1 -> advances to route 2.
        tried.insert(1);
        let dec2 = router.mark_failed_and_advance_at(
            1,
            FailoverReason::QuotaExhausted,
            None,
            "limit is used up".into(),
            &tried,
            now,
        );
        assert!(matches!(dec2, FailoverDecision::Switch { to_idx: 2, .. }));

        // Exhaust route 2 -> all tried, stops cleanly.
        tried.insert(2);
        let dec3 = router.mark_failed_and_advance_at(
            2,
            FailoverReason::QuotaExhausted,
            None,
            "limit is used up".into(),
            &tried,
            now,
        );
        match dec3 {
            FailoverDecision::AllExhausted { summary } => {
                assert!(
                    summary.contains("go-1")
                        && summary.contains("go-2")
                        && summary.contains("go-3")
                );
            }
            other => panic!("expected AllExhausted, got {other:?}"),
        }
    }

    #[test]
    fn priority_strategy_returns_to_primary_after_cooldown_expires() {
        let router = FailoverRouter::new(
            "prio-pool",
            vec![route("primary", "m1"), route("backup", "m2")],
            Duration::from_secs(60),
            FailoverStrategy::Priority,
        )
        .unwrap();

        let now = Instant::now();
        let tried = HashSet::from([0usize]);
        let dec = router.mark_failed_and_advance_at(
            0,
            FailoverReason::QuotaExhausted,
            None,
            "empty".into(),
            &tried,
            now,
        );
        assert!(matches!(dec, FailoverDecision::Switch { to_idx: 1, .. }));

        // During cooldown -> stays on backup.
        assert_eq!(router.current_route_at(now + Duration::from_secs(30)).0, 1);
        // After cooldown -> returns to primary.
        assert_eq!(router.current_route_at(now + Duration::from_secs(61)).0, 0);
    }

    #[test]
    fn combo_expansion_builds_api_and_model_matrix_in_model_first_order() {
        let group = parse_pool_set_command(
            "go-combo --apis go-1,go-2 --models deepseek-v4.1-flash,glm-5 --strategy priority --cooldown 900",
        )
        .unwrap();
        assert_eq!(group.name, "go-combo");
        assert_eq!(group.strategy, FailoverStrategy::Priority);
        assert_eq!(group.cooldown_secs, 900);
        let labels: Vec<String> = group
            .routes
            .iter()
            .map(|r| format!("{}@{}", r.profile, r.model.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            labels,
            vec![
                "go-1@deepseek-v4.1-flash",
                "go-2@deepseek-v4.1-flash",
                "go-1@glm-5",
                "go-2@glm-5",
            ]
        );
    }

    #[test]
    fn direct_route_tokens_support_optional_model_override() {
        let group = parse_pool_set_command("mixed go-1 go-2@glm-5 deepseek").unwrap();
        assert_eq!(group.routes.len(), 3);
        assert_eq!(group.routes[0].profile, "go-1");
        assert_eq!(group.routes[0].model, None);
        assert_eq!(group.routes[1].profile, "go-2");
        assert_eq!(group.routes[1].model.as_deref(), Some("glm-5"));
        assert_eq!(group.routes[2].profile, "deepseek");
        assert_eq!(group.routes[2].model, None);
    }
}
