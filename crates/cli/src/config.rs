//! Runtime config. Read from environment variables, keeping the standard
//! DeepSeek/Anthropic names so existing setups can be reused as-is.

// There is deliberately **no default** task timeout or round cap. Both used to
// have one, and both cut real work short: a task stopped at the hour mark lost
// everything it had built, and a turn stopped at 50 model calls left the session
// unable to answer at all. "Ran long" and "stuck" are told apart by the user
// watching it, not by a clock — so the fuses are opt-in:
// `MODU_TASK_TIMEOUT_SECS` and `MODU_MAX_ROUNDS`.

/// Provider-native opt-in policy. Auto only enables explicitly known support.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NativeAsyncMode {
    #[default]
    Auto,
    On,
    Off,
}

impl NativeAsyncMode {
    fn parse(value: Option<String>, key: &'static str) -> Result<Self, ConfigError> {
        match value.as_deref().unwrap_or("auto") {
            "auto" => Ok(Self::Auto),
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            _ => Err(ConfigError::InvalidOption(key)),
        }
    }
    fn enabled(self, known_support: bool) -> bool {
        match self {
            Self::Auto => known_support,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewPolicy {
    Always,
    OnMutation,
}

/// Outer recovery policy for network-class failures (dropped connections,
/// stalled or truncated streams, gateway 5xx, server-overload events).
///
/// The provider's own `retry_max` covers fast resends of one HTTP request.
/// This policy sits above it: when that budget is spent, or the stream breaks
/// after it started, the agent waits and resumes instead of stopping the task.
/// Default: unlimited attempts, exponential backoff from `base` to `cap`. The
/// attempt counter resets after every round that completes normally, so the
/// delay only grows while the network keeps failing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetworkRetry {
    /// Max consecutive network recoveries; `None` = never give up.
    pub max_attempts: Option<u32>,
    /// Delay before the first recovery.
    pub base: std::time::Duration,
    /// Upper bound for the exponential delay.
    pub cap: std::time::Duration,
}

impl Default for NetworkRetry {
    fn default() -> Self {
        Self {
            max_attempts: None,
            base: std::time::Duration::from_secs(2),
            cap: std::time::Duration::from_secs(60),
        }
    }
}

impl NetworkRetry {
    /// No outer recovery: the first network failure is reported.
    pub fn disabled() -> Self {
        Self {
            max_attempts: Some(0),
            ..Self::default()
        }
    }

    /// May recovery number `attempt` (starting at 1) run?
    pub fn allows(&self, attempt: u32) -> bool {
        self.max_attempts.is_none_or(|max| attempt <= max)
    }

    /// Delay before recovery number `attempt` (starting at 1):
    /// `base × 2^(attempt-1)`, capped.
    pub fn delay(&self, attempt: u32) -> std::time::Duration {
        let shift = attempt.saturating_sub(1).min(16);
        self.base
            .checked_mul(1u32 << shift)
            .unwrap_or(self.cap)
            .min(self.cap)
    }

    /// Human-readable budget for progress lines: `3` or `3/10`.
    pub fn label(&self, attempt: u32) -> String {
        match self.max_attempts {
            Some(max) => format!("{attempt}/{max}"),
            None => attempt.to_string(),
        }
    }

    fn from_lookup(first_env: impl Fn(&[&str]) -> Option<String>) -> Result<Self, ConfigError> {
        let mut policy = Self::default();
        if let Some(raw) = first_env(&["MODU_NETWORK_RETRY_MAX"]) {
            let raw = raw.trim();
            policy.max_attempts = if raw.eq_ignore_ascii_case("unlimited") || raw == "-1" {
                None
            } else {
                Some(
                    raw.parse()
                        .map_err(|_| ConfigError::InvalidOption("MODU_NETWORK_RETRY_MAX"))?,
                )
            };
        }
        let secs = |key: &'static str| -> Result<Option<std::time::Duration>, ConfigError> {
            first_env(&[key])
                .map(|raw| {
                    raw.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .map(std::time::Duration::from_secs_f64)
                        .ok_or(ConfigError::InvalidOption(key))
                })
                .transpose()
        };
        if let Some(base) = secs("MODU_NETWORK_RETRY_BASE_SECS")? {
            policy.base = base;
        }
        if let Some(cap) = secs("MODU_NETWORK_RETRY_MAX_DELAY_SECS")? {
            policy.cap = cap;
        }
        policy.cap = policy.cap.max(policy.base);
        Ok(policy)
    }
}

/// Stop gates for one `/goal` (or `/research`) loop, on top of `goal_token_budget`.
///
/// The round and time gates are **off by default** (the user's decision: long
/// goals run until review says done). The one gate on by default is the stall
/// stop: with nothing else on, a reviewer that kept answering "incomplete"
/// while the executor made no progress ran the loop — and the bill — until
/// someone noticed. A goal stopped by any gate keeps its checkpoint, so
/// `/goal resume` continues it.
///
/// - `MODU_GOAL_STALL_ROUNDS`: stop as blocked after this many consecutive
///   rounds without progress — no file changed, no TODO item completed, and the
///   reviewer asking for the same thing again. Default
///   [`DEFAULT_GOAL_STALL_ROUNDS`]; `0` = off.
/// - `MODU_GOAL_MAX_ITERATIONS`: max execute→review rounds.
/// - `MODU_GOAL_TIMEOUT_SECS`: wall-clock limit for the whole loop; enforced
///   while a round is running, not only between rounds.
/// - `MODU_GOAL_ITERATION_TIMEOUT_SECS`: wall-clock limit for one round
///   (execute + review); a round that runs over is interrupted.
/// - `MODU_GOAL_TIME_BUDGET_SECS`: model time budget (execute + review time
///   summed across rounds); exhausting it reports `budget_limited`.
///
/// For the round and time gates `0` or an unset variable means "no limit";
/// anything unparsable is an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalLimits {
    pub max_iterations: Option<u32>,
    /// Consecutive no-progress rounds before the goal stops as blocked.
    pub stall_rounds: Option<u32>,
    pub timeout: Option<std::time::Duration>,
    pub iteration_timeout: Option<std::time::Duration>,
    pub time_budget: Option<std::time::Duration>,
    /// Optional deterministic verification shell command (`MODU_GOAL_VERIFY_CMD`).
    /// Runs before the LLM reviewer; non-zero exit skips the LLM review call and
    /// feeds the bounded failure output straight back into the next execution round.
    pub verify_cmd: Option<String>,
    /// Explicit reasoning effort for the independent goal reviewer
    /// (`MODU_GOAL_REVIEWER_EFFORT`). When `None`, `Effort::Max` is capped to
    /// `Effort::High` for the reviewer so max-effort executors do not burn max
    /// reasoning on every review round.
    pub reviewer_effort: Option<modu_core::Effort>,
    /// Optional model override for the independent goal reviewer
    /// (`MODU_GOAL_REVIEWER_MODEL`).
    pub reviewer_model: Option<String>,
    /// Whether to strip historical `reasoning_content` from completed user turns
    /// on OpenAI-compatible endpoints (`MODU_STRIP_PRIOR_REASONING`). `None` =
    /// automatic (enabled during `/goal` loops, off during interactive `send()`).
    pub strip_prior_reasoning: Option<bool>,
}

pub const DEFAULT_GOAL_STALL_ROUNDS: u32 = 3;

impl Default for GoalLimits {
    fn default() -> Self {
        Self {
            max_iterations: None,
            stall_rounds: Some(DEFAULT_GOAL_STALL_ROUNDS),
            timeout: None,
            iteration_timeout: None,
            time_budget: None,
            verify_cmd: None,
            reviewer_effort: None,
            reviewer_model: None,
            strip_prior_reasoning: None,
        }
    }
}

impl GoalLimits {
    fn from_lookup(first_env: impl Fn(&[&str]) -> Option<String>) -> Result<Self, ConfigError> {
        let secs = |key: &'static str| -> Result<Option<std::time::Duration>, ConfigError> {
            first_env(&[key])
                .map(|raw| {
                    raw.trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .ok_or(ConfigError::InvalidOption(key))
                })
                .transpose()
                .map(|v| {
                    v.filter(|v| *v > 0.0)
                        .map(std::time::Duration::from_secs_f64)
                })
        };
        let max_iterations = first_env(&["MODU_GOAL_MAX_ITERATIONS"])
            .map(|raw| {
                raw.trim()
                    .parse::<u32>()
                    .map_err(|_| ConfigError::InvalidOption("MODU_GOAL_MAX_ITERATIONS"))
            })
            .transpose()?
            .filter(|n| *n > 0);
        // Unset → the default; `0` → off.
        let stall_rounds = match first_env(&["MODU_GOAL_STALL_ROUNDS"]) {
            None => Some(DEFAULT_GOAL_STALL_ROUNDS),
            Some(raw) => raw
                .trim()
                .parse::<u32>()
                .map(|n| (n > 0).then_some(n))
                .map_err(|_| ConfigError::InvalidOption("MODU_GOAL_STALL_ROUNDS"))?,
        };
        let verify_cmd = first_env(&["MODU_GOAL_VERIFY_CMD"])
            .map(|raw| raw.trim().to_string())
            .filter(|s| !s.is_empty());
        let reviewer_effort = first_env(&["MODU_GOAL_REVIEWER_EFFORT"])
            .map(|raw| {
                modu_core::Effort::parse(&raw)
                    .ok_or(ConfigError::InvalidOption("MODU_GOAL_REVIEWER_EFFORT"))
            })
            .transpose()?;
        let reviewer_model = first_env(&["MODU_GOAL_REVIEWER_MODEL"])
            .map(|raw| raw.trim().to_string())
            .filter(|s| !s.is_empty());
        let strip_prior_reasoning = first_env(&["MODU_STRIP_PRIOR_REASONING"])
            .map(|raw| match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(true),
                "0" | "false" | "no" | "off" => Ok(false),
                _ => Err(ConfigError::InvalidOption("MODU_STRIP_PRIOR_REASONING")),
            })
            .transpose()?;
        Ok(Self {
            max_iterations,
            stall_rounds,
            timeout: secs("MODU_GOAL_TIMEOUT_SECS")?,
            iteration_timeout: secs("MODU_GOAL_ITERATION_TIMEOUT_SECS")?,
            time_budget: secs("MODU_GOAL_TIME_BUDGET_SECS")?,
            verify_cmd,
            reviewer_effort,
            reviewer_model,
            strip_prior_reasoning,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Model protocol. Chooses the provider request/stream wire, including
    /// native OpenAI Responses for Codex subscriptions.
    pub protocol: modu_provider::Protocol,
    /// Credential channel. Kept explicit so a keyless Responses profile does
    /// not accidentally fall through to the local Codex subscription cache.
    pub auth_mode: modu_provider::AuthMode,
    /// None omits optional output limits; Anthropic requires a positive value.
    pub max_tokens: Option<u32>,
    /// Context window size, used for compaction decisions.
    pub context_window: u64,
    /// Compaction policy. Window and cost structure differ by deploy, so this is configurable.
    pub compaction: modu_core::CompactionPolicy,
    /// Opt-in elapsed-time estimates; absent retains the price objective.
    pub compaction_latency: Option<modu_core::CompactionLatencyEstimate>,
    /// Skip pure cache prewarm and dispatch real work directly; may cost more tokens.
    pub prewarm_parallel: bool,
    /// Prompt-cache policy.
    pub cache: modu_provider::CachePolicy,
    /// Max retries for retryable failures (429, 5xx, dropped connection).
    ///
    /// Long tasks fear not slowness but **failing the whole run on one
    /// network blip** — tens of minutes of context wasted. Default retries
    /// are generous; deterministic failures (401, over-limit) do not take
    /// this path; see `ClientError::is_retryable`.
    pub retry_max: u32,
    /// Outer recovery for network-class failures; see [`NetworkRetry`].
    pub network_retry: NetworkRetry,
    /// Workflow size band. This is a **suggestion**; the hard cap lives in `modu_core`.
    pub workflow_size: modu_core::WorkflowSize,
    /// Max sub-agents this session may spawn in total.
    ///
    /// A different axis from the concurrency cap: that one cannot stop
    /// "spawn one, wait, spawn the next" serial unbounded spawning.
    pub max_subagents: usize,
    /// First-layer worker identities, independent of nested per-parent quota.
    pub root_subagents: usize,
    /// Timeout for **one sub-agent run** — a workflow task or a `Task` child.
    ///
    /// `None` — the default — is **no limit**: a sub-agent runs until it
    /// finishes, and the user interrupts it (Esc, Ctrl+C) if it is stuck.
    ///
    /// Set with `MODU_TASK_TIMEOUT_SECS` when a fuse is wanted. Without one,
    /// "one task stuck" can hold a stage, and stages are barriers — that is the
    /// trade: a stage waits rather than a legitimate deep dive being guillotined
    /// at the hour mark and losing everything it had built.
    pub task_timeout: Option<std::time::Duration>,
    /// Cap on model calls inside one user request. `None` — the default — is
    /// **no cap**, for the main agent and for every sub-agent it spawns.
    ///
    /// Set with `MODU_MAX_ROUNDS` when a fuse is wanted: a model looping on a
    /// broken tool with nobody calling stop is the classic runaway. Off by
    /// default because a cap firing mid-task costs more than the runaway it
    /// prevents — the work is left half-done, and with the cap hit the session
    /// used to stop answering altogether (see `AgentLoop::apply`).
    pub max_rounds: Option<u32>,
    /// Token budget for one goal loop. `None` means unlimited.
    ///
    /// `LoopBudget` already covers time and iteration count, but its own
    /// docs call out the gap: "counting only time misses one request that
    /// burns the quota". This fills that half.
    ///
    /// **Unlimited by default** is deliberate: a default cap would cut
    /// goals that currently finish, and the user did not ask for that.
    /// Set it explicitly if you want a cap.
    pub goal_token_budget: Option<u64>,
    /// Iteration/time gates for goal loops; all off by default. See [`GoalLimits`].
    pub goal_limits: GoalLimits,
    /// Whether orchestration mode is on.
    ///
    /// When on, the system prompt carries a standing instruction so the
    /// model uses a workflow for **every substantial task**, not only when
    /// asked.
    pub orchestrate: bool,
    /// How hard to ask the model to think.
    ///
    /// Travels to the model as `output_config.effort` (Anthropic) or
    /// `reasoning_effort` (OpenAI family). Not every backend honours every
    /// rung — `modu_core::EffortMapping` says which, and the TUI annotates its
    /// picker with the answer.
    pub effort: modu_core::Effort,
    pub responses_transport: modu_provider::ResponsesTransport,
    pub responses_verbosity: Option<String>,
    pub responses_parallel_tool_calls: bool,
    pub responses_async_mode: NativeAsyncMode,
    pub responses_steering_mode: NativeAsyncMode,
    /// Explicit user-selected Responses service tier; absent preserves provider billing defaults.
    pub responses_service_tier: Option<String>,
    pub responses_transport_override: Option<modu_provider::ResponsesTransport>,
    pub responses_verbosity_override: Option<String>,
    pub responses_parallel_override: Option<bool>,
    /// Explicit user `MODU_CACHE_TTL` override preserved across profile switches.
    pub cache_override: Option<modu_provider::CachePolicy>,
    /// Declarative custom HTTP headers attached to model requests.
    pub custom_headers: Vec<(String, String)>,
    /// Optional custom session-affinity HTTP header.
    pub session_affinity_header: Option<String>,
    pub review_policy: ReviewPolicy,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConfigError {
    MissingApiKey,
    MissingBaseUrl,
    InvalidOption(&'static str),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::InvalidOption(name) => write!(f, "invalid value for {name}"),
            ConfigError::MissingApiKey => {
                write!(f, "API key not set. Set ANTHROPIC_API_KEY or MODU_API_KEY.")
            }
            ConfigError::MissingBaseUrl => write!(
                f,
                "base URL not set. Set ANTHROPIC_BASE_URL or MODU_BASE_URL."
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    fn native_gpt6(&self) -> bool {
        let model = self.model.trim();
        model == "gpt-6-astra" || model.starts_with("gpt-6-astra-")
    }

    /// Model changes recompute support; no derived flag can leak across profiles.
    pub fn responses_async_enabled(&self) -> bool {
        self.protocol == modu_provider::Protocol::Responses
            && self.responses_async_mode.enabled(self.native_gpt6())
    }

    pub fn responses_steering_enabled(&self) -> bool {
        self.protocol == modu_provider::Protocol::Responses
            && self.responses_transport == modu_provider::ResponsesTransport::WebSocket
            && self.responses_steering_mode.enabled(self.native_gpt6())
    }

    /// 每次组装请求时按当前模型解析，切换 profile 不沿用上一模型的额度。
    pub fn output_token_limit(&self) -> u32 {
        if let Some(limit) = self.max_tokens {
            return limit;
        }
        // Anthropic 必须提交额度；已知 DeepSeek 模型沿用已核对的最大值。
        if self.protocol == modu_provider::Protocol::Anthropic
            && self.base_url.split('/').nth(2) == Some("api.deepseek.com")
            && matches!(self.model.as_str(), "deepseek-flash" | "deepseek-v4-pro")
        {
            return 393_216;
        }
        match self.protocol {
            // 未知 Anthropic 模型必须发送正整数，保留兼容值，不猜测能力上限。
            modu_provider::Protocol::Anthropic => 8192,
            // 0 是内部省略标记，不作为 API 参数发送。
            _ => 0,
        }
    }

    /// Read from environment variables.
    pub fn from_env() -> Result<Self, ConfigError> {
        let file_defaults = load_config_toml_defaults();
        Self::from_lookup(|k| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| file_defaults.get(k).cloned())
        })
    }

    /// Build a configured provider HTTP client for this endpoint, forwarding
    /// auth mode, retry cap, custom headers, and session affinity header.
    pub fn build_client(&self) -> Result<modu_provider::Client, modu_provider::ClientError> {
        Ok(modu_provider::Client::new(&self.base_url, &self.api_key)?
            .with_auth_mode(self.auth_mode())
            .with_max_retries(self.retry_max)
            .with_custom_headers(self.custom_headers.clone())
            .with_session_affinity_header(self.session_affinity_header.clone()))
    }

    /// Build from an arbitrary lookup function.
    ///
    /// This extra entry point exists so tests can inject a table:
    /// environment variables are **process-global**, and parallel tests
    /// mutating them step on each other — "pass alone, fail together".
    pub fn from_lookup(env: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let first_env = |keys: &[&str]| -> Option<String> {
            keys.iter().find_map(|k| env(k)).filter(|v| !v.is_empty())
        };
        // Lookup order is priority. `DEEPSEEK_API_KEY` is on the list
        // because external orchestrators (e.g. the MODU compute backend)
        // pass vendor-conventional names; an agent that only knows its
        // own prefix would fail to start at replacement time for "missing
        // credentials".
        let requested_auth = first_env(&["MODU_AUTH_MODE", "MODU_CREDENTIALS"])
            .map(|value| modu_provider::AuthMode::parse(&value));
        let codex_subscription = requested_auth == Some(modu_provider::AuthMode::CodexSubscription)
            || first_env(&["MODU_CODEX_SUBSCRIPTION"]).is_some_and(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            });
        let mut api_key = first_env(&["MODU_API_KEY", "ANTHROPIC_API_KEY", "DEEPSEEK_API_KEY"])
            .unwrap_or_default();
        if codex_subscription {
            // Explicit subscription selection wins over an API key left in the
            // shell, so the credential is never sent to the wrong endpoint.
            api_key.clear();
        }
        // Many gateways accept both with and without `/v1`; normalise to
        // the root and let the client append `/v1/messages`.
        //
        // Same idea: if we only know the key is DeepSeek's and not the
        // endpoint, fall back to the official one — better the model
        // service reports "bad key" than we report "missing config".
        //
        // Missing credentials no longer fail startup: the REPL starts and
        // `/model` / `/model setup` fill them in.
        let base_url = first_env(&["MODU_BASE_URL", "ANTHROPIC_BASE_URL", "DEEPSEEK_BASE_URL"])
            .or_else(|| {
                codex_subscription.then(|| "https://chatgpt.com/backend-api/codex".to_string())
            })
            .or_else(|| {
                env("DEEPSEEK_API_KEY")
                    .filter(|v| !v.is_empty())
                    .map(|_| "https://api.deepseek.com".to_string())
            })
            .unwrap_or_default();

        let model = first_env(&["MODU_MODEL", "ANTHROPIC_MODEL"]).unwrap_or_else(|| {
            if codex_subscription {
                "gpt-5.3-codex"
            } else {
                "deepseek-flash"
            }
            .to_string()
        });
        // Some configs put the window in a suffix (`deepseek-flash[1m]`); strip it.
        let model = strip_context_suffix(&model).to_string();

        let context_window = first_env(&["MODU_CONTEXT_WINDOW", "CLAUDE_CODE_MAX_CONTEXT_TOKENS"])
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000);

        let max_tokens = first_env(&["MODU_MAX_TOKENS"])
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|v| *v > 0);

        // Protocol may be set explicitly; otherwise infer from the endpoint —
        // a path containing "anthropic" is almost always Anthropic-compatible;
        // everything else is treated as OpenAI.
        let protocol = if codex_subscription {
            // The subscription route is a Responses API route. Ignore a stale
            // protocol env var instead of creating a ready profile that sends
            // an empty API key to an Anthropic or Chat Completions endpoint.
            modu_provider::Protocol::Responses
        } else {
            match first_env(&["MODU_PROTOCOL"]) {
                Some(v) => modu_provider::Protocol::parse_strict(&v).unwrap_or_else(|| {
                    eprintln!(
                        "[config] unrecognised MODU_PROTOCOL={v:?}, falling back to anthropic. \
                         valid: anthropic / openai / responses"
                    );
                    modu_provider::Protocol::Anthropic
                }),
                None if base_url.contains("chatgpt.com/backend-api/codex") => {
                    modu_provider::Protocol::Responses
                }
                None if base_url.contains("anthropic") => modu_provider::Protocol::Anthropic,
                None => modu_provider::Protocol::OpenAi,
            }
        };

        // Cache policy. Default follows protocol: Anthropic has writable
        // breakpoints and long-task tool rounds often exceed 5 minutes, so
        // use the 1-hour stable band; OpenAI-compatible prefix cache is
        // **automatic**, with no breakpoints to set, so Off avoids stuffing
        // meaningless fields onto the wire.
        let mut cache_override = None;
        let cache = match first_env(&["MODU_CACHE_TTL"]) {
            Some(v) => {
                let parsed = modu_provider::CachePolicy::parse(&v).unwrap_or_else(|| {
                    // Do not silently fall back to some default band: a typo
                    // would become "cache mysteriously does nothing", which is
                    // much harder to debug than reporting it.
                    eprintln!(
                        "[config] unrecognised MODU_CACHE_TTL={v:?}, treated as off. \
                         valid: off / short / long / stable"
                    );
                    modu_provider::CachePolicy::Off
                });
                cache_override = Some(parsed);
                parsed
            }
            None if protocol == modu_provider::Protocol::Anthropic => {
                modu_provider::CachePolicy::Long
            }
            None => modu_provider::CachePolicy::Off,
        };
        let custom_headers =
            parse_custom_headers_env(first_env(&["MODU_CUSTOM_HEADERS"]).as_deref());
        let session_affinity_header = first_env(&["MODU_SESSION_AFFINITY_HEADER"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        // Five retries at five-second intervals for transient failures.
        // Authentication and invalid requests remain non-retryable.
        let retry_max = first_env(&["MODU_RETRY_MAX"])
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(5);
        let network_retry = NetworkRetry::from_lookup(first_env)?;
        let goal_limits = GoalLimits::from_lookup(first_env)?;

        // Size band defaults to medium. Unrecognised
        // values are reported rather than silently mapped — a typo would
        // become "workflow mysteriously rejected" with the error pointing
        // at the size cap, sending debug the wrong way.
        let workflow_size = match first_env(&["MODU_WORKFLOW_SIZE"]) {
            Some(v) => modu_core::WorkflowSize::parse(&v).unwrap_or_else(|| {
                eprintln!(
                    "[config] unrecognised MODU_WORKFLOW_SIZE={v:?}, treated as medium. \
                     valid: small / medium / large / unrestricted"
                );
                modu_core::WorkflowSize::default()
            }),
            None => modu_core::WorkflowSize::default(),
        };

        // Default 200: enough for a few medium workflows, still a brake
        // if spawning runs away. No time limit and no round cap by default:
        // a fuse that fires mid-work costs more than the runaway it prevents.
        // Both are opt-in, and `0` means the same as unset — "no limit".
        let task_timeout = first_env(&["MODU_TASK_TIMEOUT_SECS"])
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|s| *s > 0)
            .map(std::time::Duration::from_secs);
        let max_rounds = first_env(&["MODU_MAX_ROUNDS"])
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|r| *r > 0);
        let goal_token_budget = first_env(&["MODU_GOAL_TOKEN_BUDGET"])
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|b| *b > 0);
        let root_subagents = first_env(&["MODU_ROOT_SUBAGENTS"])
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(3)
            .clamp(1, 32);
        let max_subagents = first_env(&["MODU_MAX_SUBAGENTS"])
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(modu_core::SwarmLimits::default().max_total);

        let orchestrate = first_env(&["MODU_ORCHESTRATE", "MODU_ULTRACODE"])
            .map(|v| modu_core::parse_orchestrate_flag(&v))
            .unwrap_or(false);

        // Same shape as MODU_WORKFLOW_SIZE above: an unknown name is reported
        // and falls back, rather than failing the run or being ignored.
        let effort = match first_env(&["MODU_EFFORT"]) {
            Some(v) => modu_core::Effort::parse(&v).unwrap_or_else(|| {
                eprintln!(
                    "[config] unrecognised MODU_EFFORT={v:?}, treated as {}. valid: {}",
                    modu_core::Effort::default().as_str(),
                    modu_core::Effort::ALL
                        .iter()
                        .map(|e| e.as_str())
                        .collect::<Vec<_>>()
                        .join(" / ")
                );
                modu_core::Effort::default()
            }),
            None => modu_core::Effort::default(),
        };

        let compaction = modu_core::CompactionPolicy {
            reserve_tokens: num_env(&env, "MODU_COMPACT_RESERVE")
                .unwrap_or(modu_core::CompactionPolicy::default().reserve_tokens),
            keep_recent_tokens: num_env(&env, "MODU_COMPACT_KEEP_RECENT")
                .unwrap_or(modu_core::CompactionPolicy::default().keep_recent_tokens),
            min_turns_between: num_env(&env, "MODU_COMPACT_MIN_TURNS").unwrap_or(u64::from(
                modu_core::CompactionPolicy::default().min_turns_between,
            )) as u32,
            min_payoff_tokens: num_env(&env, "MODU_COMPACT_MIN_PAYOFF")
                .unwrap_or(modu_core::CompactionPolicy::default().min_payoff_tokens),
            // Unset or `0`: off. `auto`: a quarter of the window (128k–256k).
            // Any other number is the ceiling in tokens.
            soft_limit: match env("MODU_COMPACT_SOFT_TOKENS").as_deref().map(str::trim) {
                Some("auto") => modu_core::SoftLimit::Auto,
                Some(v) => match v.parse::<u64>() {
                    Ok(0) | Err(_) => modu_core::SoftLimit::Off,
                    Ok(n) => modu_core::SoftLimit::Tokens(n),
                },
                None => modu_core::SoftLimit::Off,
            },
        };
        let compaction_latency = match env("MODU_COMPACT_OBJECTIVE").as_deref().unwrap_or("cost") {
            "cost" => None,
            "latency" => {
                let required = |key: &'static str, allow_zero: bool| -> Result<u64, ConfigError> {
                    num_env(&env, key)
                        .filter(|value| allow_zero || *value > 0)
                        .ok_or(ConfigError::InvalidOption(key))
                };
                Some(modu_core::CompactionLatencyEstimate {
                    summary_ms: required("MODU_COMPACT_SUMMARY_MS", false)?,
                    input_us_per_token: required("MODU_COMPACT_INPUT_US_PER_TOKEN", false)?,
                    remaining_rounds: u32::try_from(required(
                        "MODU_COMPACT_REMAINING_ROUNDS",
                        false,
                    )?)
                    .map_err(|_| ConfigError::InvalidOption("MODU_COMPACT_REMAINING_ROUNDS"))?,
                    cache_rebuild_ms: required("MODU_COMPACT_CACHE_REBUILD_MS", true)?,
                    summary_tokens: required("MODU_COMPACT_SUMMARY_TOKENS", false)?,
                })
            }
            _ => return Err(ConfigError::InvalidOption("MODU_COMPACT_OBJECTIVE")),
        };
        let prewarm_parallel = match env("MODU_PREWARM_STRATEGY").as_deref().unwrap_or("cost") {
            "cost" => false,
            "parallel" => true,
            _ => return Err(ConfigError::InvalidOption("MODU_PREWARM_STRATEGY")),
        };

        let responses_transport = match env("MODU_RESPONSES_TRANSPORT").as_deref().unwrap_or("sse")
        {
            "sse" => modu_provider::ResponsesTransport::Sse,
            "websocket" => modu_provider::ResponsesTransport::WebSocket,
            _ => return Err(ConfigError::InvalidOption("MODU_RESPONSES_TRANSPORT")),
        };
        let responses_verbosity = match env("MODU_RESPONSES_VERBOSITY") {
            None => None,
            Some(v) if matches!(v.as_str(), "low" | "medium" | "high") => Some(v),
            _ => return Err(ConfigError::InvalidOption("MODU_RESPONSES_VERBOSITY")),
        };
        let review_policy = match env("MODU_COMPLETION_REVIEW")
            .as_deref()
            .unwrap_or("on-mutation")
        {
            "always" => ReviewPolicy::Always,
            "on-mutation" => ReviewPolicy::OnMutation,
            _ => return Err(ConfigError::InvalidOption("MODU_COMPLETION_REVIEW")),
        };
        Ok(Self {
            base_url,
            api_key,
            model,
            protocol,
            auth_mode: if codex_subscription {
                modu_provider::AuthMode::CodexSubscription
            } else {
                modu_provider::AuthMode::ApiKey
            },
            max_tokens,
            context_window,
            compaction,
            compaction_latency,
            prewarm_parallel,
            cache,
            retry_max,
            network_retry,
            workflow_size,
            max_subagents,
            root_subagents,
            task_timeout,
            max_rounds,
            goal_token_budget,
            goal_limits,
            orchestrate,
            effort,
            responses_async_mode: NativeAsyncMode::parse(
                env("MODU_RESPONSES_ASYNC"),
                "MODU_RESPONSES_ASYNC",
            )?,
            responses_steering_mode: NativeAsyncMode::parse(
                env("MODU_RESPONSES_STEERING"),
                "MODU_RESPONSES_STEERING",
            )?,
            responses_service_tier: match env("MODU_RESPONSES_SERVICE_TIER") {
                None => None,
                Some(tier) if matches!(tier.as_str(), "auto" | "default" | "flex" | "priority") => {
                    Some(tier)
                }
                _ => return Err(ConfigError::InvalidOption("MODU_RESPONSES_SERVICE_TIER")),
            },
            responses_transport_override: env("MODU_RESPONSES_TRANSPORT")
                .map(|_| responses_transport),
            responses_verbosity_override: responses_verbosity.clone(),
            responses_parallel_override: match env("MODU_PARALLEL_TOOL_CALLS").as_deref() {
                None => None,
                Some("true") => Some(true),
                Some("false") => Some(false),
                _ => return Err(ConfigError::InvalidOption("MODU_PARALLEL_TOOL_CALLS")),
            },
            responses_transport,
            responses_verbosity,
            responses_parallel_tool_calls: env("MODU_PARALLEL_TOOL_CALLS").as_deref()
                != Some("false"),
            cache_override,
            custom_headers,
            session_affinity_header,
            review_policy,
        })
    }

    /// Cache billing rates for this endpoint.
    ///
    /// # Why the endpoint, not the protocol
    ///
    /// "OpenAI-compatible" is a **wire-shape** family, not one vendor:
    /// DeepSeek, Moonshot, Tongyi, Ollama, and self-hosted gateways all
    /// send the same request shape, but cache discounts differ widely
    /// (10% / 50% / none). Protocol cannot name the vendor; the endpoint can.
    ///
    /// # Unrecognised → treat as "no cache"
    ///
    /// Guessing the rate wrong is **silent**: compaction admits or blocks
    /// under the wrong cost model, and the only symptom is the bill, much
    /// later. Prefer conservative — the default exactly reproduces the
    /// criterion from before this accounting existed.
    pub fn cache_rates(&self) -> modu_core::CacheRates {
        use modu_core::CacheRates;

        // ── automatic prefix-cache family first ──
        //
        // Their discount is **done server-side automatically**, independent
        // of whether Modu sends `cache_control`. `CachePolicy::Off` turns
        // nothing off there (those endpoints ignore the field), so the
        // cost model must not pretend the discount is gone — that would
        // make compaction on DeepSeek think dropped content was full
        // price, and compact extra.
        let auto = match self.protocol {
            modu_provider::Protocol::Anthropic => None,
            _ => {
                let endpoint = self.base_url.to_ascii_lowercase();
                if endpoint.contains("deepseek") {
                    Some(CacheRates::DEEPSEEK)
                } else if endpoint.contains("openai") {
                    Some(CacheRates::OPENAI)
                } else {
                    None
                }
            }
        };
        if let Some(rates) = auto {
            return rates;
        }

        // ── remaining: Anthropic with explicit breakpoints, and unrecognised endpoints ──
        //
        // For both, the discount **depends on whether Modu set breakpoints**,
        // so `Off` here really turns caching off.
        if self.cache == modu_provider::CachePolicy::Off {
            return CacheRates::NONE;
        }
        if self.protocol == modu_provider::Protocol::Anthropic {
            // Stable prefix uses the 1-hour band (write 2×), tail the
            // 5-minute band (write 1.25×). Use 1.25× as representative:
            // volume lives in the long tail of history; the stable prefix
            // (tools + system) is tens of thousands of tokens at the edge.
            return CacheRates::ANTHROPIC;
        }
        CacheRates::NONE
    }

    /// Whether this endpoint accepts `prompt_cache_key`.
    ///
    /// # Why a whitelist, default deny
    ///
    /// Not every OpenAI-compatible endpoint knows the field, and **strict
    /// validators return 400** — not ignore it, fail the whole request.
    /// Errors seen in the wild:
    ///
    /// - NVIDIA NIM: `extra_forbidden ... prompt_cache_key`
    /// - Volcengine DeepSeek: `json: unknown field "prompt_cache_key"`
    /// - LiteLLM: **raises** on unsupported params by default
    /// - Azure: any `prompt_cache_*` before GPT-5.6 is 400
    ///
    /// The two costs are asymmetric: **sending it can fail the user's
    /// whole session; not sending is one missed optimisation**. Unrecognised
    /// endpoints never send it — the same stance as `cache_rates`
    /// ("unrecognised → no discount").
    ///
    /// Confirmed to accept it:
    /// - `api.openai.com` (where the field comes from);
    /// - OpenRouter (docs say they treat `prompt_cache_key` as a
    ///   **sticky routing key**; the client changes nothing).
    ///
    /// **DeepSeek is deliberately not on the list**: its API reference
    /// has no such field, cache is on by default (64-token storage units,
    /// exact prefix match from token 0), and its Volcengine flavour
    /// 400s. Best case sending it is a no-op; worst case the request is
    /// rejected.
    pub fn allows_cache_routing_key(&self) -> bool {
        if !matches!(
            self.protocol,
            modu_provider::Protocol::OpenAi | modu_provider::Protocol::Responses
        ) {
            return false; // Anthropic uses explicit breakpoints; no routing key
        }
        let e = self.base_url.to_ascii_lowercase();
        e.contains("api.openai.com") || e.contains("openrouter.ai")
    }

    /// Explain how caching works on this line, at startup.
    ///
    /// The two lines behave very differently: one needs Modu to **set
    /// breakpoints** (and a wrong one costs extra), the other is entirely
    /// server-side (Modu controls nothing). **Not seeing that difference**
    /// is the hardest part of a bad config — users think setting
    /// `MODU_CACHE_TTL` applies to both lines.
    pub fn cache_summary(&self) -> String {
        let rates = self.cache_rates();
        if self.protocol == modu_provider::Protocol::Anthropic {
            return match self.cache {
                modu_provider::CachePolicy::Off => {
                    "off — Anthropic needs explicit breakpoints; this is full-price billing"
                        .to_string()
                }
                modu_provider::CachePolicy::Long => format!(
                    "explicit breakpoints · stable prefix 1h / tail 5m · read {:.1}× write {:.2}×–2×",
                    rates.read, rates.write
                ),
                modu_provider::CachePolicy::Short => format!(
                    "explicit breakpoints · all 5m · read {:.1}× write {:.2}×",
                    rates.read, rates.write
                ),
                modu_provider::CachePolicy::StableOnly => format!(
                    "explicit breakpoints · tools+system only · read {:.1}× write {:.2}×",
                    rates.read, rates.write
                ),
            };
        }

        // Automatic prefix-cache family: Modu has no switch on this side.
        let who = if rates == modu_core::CacheRates::DEEPSEEK {
            "DeepSeek"
        } else if rates == modu_core::CacheRates::OPENAI {
            "OpenAI"
        } else {
            "unrecognized endpoint"
        };
        if rates == modu_core::CacheRates::NONE {
            return format!(
                "{who} — automatic server cache (Modu has no switch), discount unknown, costed as no discount"
            );
        }
        format!(
            "{who} automatic (Modu has no switch) · read {:.1}× · no write premium",
            rates.read
        )
    }

    /// Whether this config can actually call a model.
    pub fn is_ready(&self) -> bool {
        let credentials_ready = match self.auth_mode() {
            modu_provider::AuthMode::ApiKey => !self.api_key.trim().is_empty(),
            modu_provider::AuthMode::CodexSubscription => {
                modu_provider::AuthMode::CodexSubscription.credentials_available()
            }
        };
        credentials_ready && !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }

    pub fn auth_mode(&self) -> modu_provider::AuthMode {
        self.auth_mode
    }

    /// Summary that never prints the key, for confirming config at startup.
    pub fn summary(&self) -> String {
        if !self.is_ready() {
            if self.auth_mode() == modu_provider::AuthMode::CodexSubscription {
                return "Codex subscription not ready  |  run `codex login`, or use /model setup"
                    .to_string();
            }
            return "model not configured  |  /model to choose, /model setup for credentials"
                .to_string();
        }
        format!(
            "model {} | {} | protocol {} | endpoint {} | window {} token{}{}{}",
            self.model,
            self.auth_mode().label(),
            self.protocol.as_str(),
            self.base_url,
            self.context_window,
            if self.orchestrate {
                " | orchestration ultracode"
            } else {
                ""
            },
            if self.compaction_latency.is_some() {
                " | compaction latency (explicit estimates)"
            } else {
                ""
            },
            if self.prewarm_parallel {
                " | prewarm parallel (cold-cache token cost may increase)"
            } else {
                ""
            }
        )
    }
}

/// Read an optional numeric environment variable.
fn num_env(env: &impl Fn(&str) -> Option<String>, key: &str) -> Option<u64> {
    env(key).and_then(|v| v.trim().parse().ok())
}

/// Strip suffixes like `[1m]` from a model name.
///
/// Those suffixes are private conventions of some clients; sending them
/// to the API makes the model name unrecognised.
fn strip_context_suffix(model: &str) -> &str {
    match model.find('[') {
        Some(i) => &model[..i],
        None => model,
    }
}

/// Load persistent defaults from `~/.modu/config.toml` (or `$MODU_CONFIG`).
///
/// Zero-dependency TOML subset supporting top-level `key = value`, `[section]`
/// tables, quoted/unquoted values, booleans, numbers, and `#` comments.
/// Environment variables always override values from this file.
pub fn parse_config_toml(contents: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut section = String::new();
    for raw_line in contents.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && !line.starts_with("[[") {
            section = line[1..line.len() - 1].trim().to_ascii_uppercase();
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = unquote_toml_value(raw_val.trim());
        if key.is_empty() || val.is_empty() {
            continue;
        }
        let env_key = if key.to_ascii_uppercase().starts_with("MODU_")
            || key.to_ascii_uppercase().ends_with("_API_KEY")
        {
            key.to_ascii_uppercase()
        } else if section.is_empty() {
            format!("MODU_{}", key.to_ascii_uppercase())
        } else {
            format!("MODU_{}_{}", section, key.to_ascii_uppercase())
        };
        map.insert(env_key, val);
    }
    map
}

fn load_config_toml_defaults() -> std::collections::HashMap<String, String> {
    let path = std::env::var("MODU_CONFIG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".modu/config.toml"))
        });
    let Some(path) = path else {
        return std::collections::HashMap::new();
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return std::collections::HashMap::new();
    };
    parse_config_toml(&contents)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn unquote_toml_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw[1..raw.len() - 1].to_string())
    } else if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].to_string()
    } else {
        raw.to_string()
    }
}

fn parse_custom_headers_env(raw: Option<&str>) -> Vec<(String, String)> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let Ok(map) = serde_json::from_str::<std::collections::BTreeMap<String, String>>(raw) else {
        return Vec::new();
    };
    map.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config_toml_maps_sections_and_keys() {
        let toml = r#"
            # Global comment
            model = "deepseek-v4.1-flash"
            protocol = 'openai'
            [goal]
            stall_rounds = 4 # inline comment
            MODU_SANDBOX = "1"
        "#;
        let map = parse_config_toml(toml);
        assert_eq!(
            map.get("MODU_MODEL").map(String::as_str),
            Some("deepseek-v4.1-flash")
        );
        assert_eq!(map.get("MODU_PROTOCOL").map(String::as_str), Some("openai"));
        assert_eq!(
            map.get("MODU_GOAL_STALL_ROUNDS").map(String::as_str),
            Some("4")
        );
        assert_eq!(map.get("MODU_SANDBOX").map(String::as_str), Some("1"));
    }
    #[test]
    fn latency_compaction_requires_explicit_valid_estimates_and_prewarm_is_opt_in() {
        let base = [
            ("MODU_BASE_URL", "https://api.example.invalid"),
            ("MODU_API_KEY", "test"),
            ("MODU_MODEL", "test"),
        ];
        let default = cfg(&base).unwrap();
        assert_eq!(default.compaction_latency, None);
        assert!(!default.prewarm_parallel);
        let mut settings = base.to_vec();
        settings.push(("MODU_COMPACT_OBJECTIVE", "latency"));
        assert_eq!(
            cfg(&settings),
            Err(ConfigError::InvalidOption("MODU_COMPACT_SUMMARY_MS"))
        );
        settings.extend([
            ("MODU_COMPACT_SUMMARY_MS", "10000"),
            ("MODU_COMPACT_INPUT_US_PER_TOKEN", "10"),
            ("MODU_COMPACT_REMAINING_ROUNDS", "8"),
            ("MODU_COMPACT_CACHE_REBUILD_MS", "0"),
            ("MODU_COMPACT_SUMMARY_TOKENS", "1000"),
            ("MODU_PREWARM_STRATEGY", "parallel"),
        ]);
        let configured = cfg(&settings).unwrap();
        assert_eq!(
            configured.compaction_latency,
            Some(modu_core::CompactionLatencyEstimate {
                summary_ms: 10000,
                input_us_per_token: 10,
                remaining_rounds: 8,
                cache_rebuild_ms: 0,
                summary_tokens: 1000
            })
        );
        assert!(configured.prewarm_parallel);
        assert!(configured.summary().contains("cost may increase"));
        assert_eq!(configured.effort, default.effort);
        assert_eq!(configured.model, default.model);
        assert_eq!(
            configured.responses_service_tier,
            default.responses_service_tier
        );
        for (key, value) in [
            ("MODU_COMPACT_INPUT_US_PER_TOKEN", "0"),
            ("MODU_COMPACT_REMAINING_ROUNDS", "4294967296"),
            ("MODU_COMPACT_SUMMARY_TOKENS", "NaN"),
            ("MODU_PREWARM_STRATEGY", "unknown"),
        ] {
            let mut invalid = settings.clone();
            invalid.push((key, value));
            assert_eq!(cfg(&invalid), Err(ConfigError::InvalidOption(key)));
        }
    }
    use modu_core::CacheRates;

    #[test]
    fn native_responses_features_are_model_aware_and_explicitly_disableable() {
        let mut c = cfg(&[
            ("MODU_PROTOCOL", "responses"),
            ("MODU_MODEL", "gpt-6-astra"),
        ])
        .unwrap();
        assert!(c.responses_async_enabled());
        assert!(
            !c.responses_steering_enabled(),
            "SSE cannot receive steering"
        );
        c.responses_transport = modu_provider::ResponsesTransport::WebSocket;
        assert!(c.responses_steering_enabled());
        c.responses_async_mode = NativeAsyncMode::Off;
        assert!(!c.responses_async_enabled());
        c.responses_steering_mode = NativeAsyncMode::Off;
        assert!(!c.responses_steering_enabled());
        for model in [
            "deepseek-flash",
            "deepseek-reasoner",
            "qwen3",
            "glm-5",
            "gpt-5.6-sol",
        ] {
            c.model = model.into();
            c.responses_async_mode = NativeAsyncMode::Auto;
            c.responses_steering_mode = NativeAsyncMode::Auto;
            assert!(!c.responses_async_enabled(), "{model}");
            assert!(!c.responses_steering_enabled(), "{model}");
        }
        c.responses_async_mode = NativeAsyncMode::On;
        assert!(
            c.responses_async_enabled(),
            "explicitly supported future gateway"
        );
        c.protocol = modu_provider::Protocol::OpenAi;
        assert!(
            !c.responses_async_enabled(),
            "never attach Responses flags to chat adapter"
        );
    }

    #[test]
    fn native_modes_and_service_tier_validate_without_choosing_paid_defaults() {
        let c = cfg(&[]).unwrap();
        assert_eq!(c.responses_async_mode, NativeAsyncMode::Auto);
        assert_eq!(c.responses_service_tier, None);
        let c = cfg(&[
            ("MODU_RESPONSES_ASYNC", "off"),
            ("MODU_RESPONSES_STEERING", "on"),
            ("MODU_RESPONSES_SERVICE_TIER", "priority"),
        ])
        .unwrap();
        assert_eq!(c.responses_async_mode, NativeAsyncMode::Off);
        assert_eq!(c.responses_steering_mode, NativeAsyncMode::On);
        assert_eq!(c.responses_service_tier.as_deref(), Some("priority"));
        for (key, value) in [
            ("MODU_RESPONSES_ASYNC", "yes"),
            ("MODU_RESPONSES_STEERING", "yes"),
            ("MODU_RESPONSES_SERVICE_TIER", "fast"),
        ] {
            assert!(cfg(&[(key, value)]).is_err(), "{key}");
        }
    }

    /// Build config with a given endpoint, protocol, and cache band. Reuses `cfg`.
    fn cfg_for(base_url: &str, protocol: &str, cache: &str) -> Config {
        cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", base_url),
            ("MODU_PROTOCOL", protocol),
            ("MODU_CACHE_TTL", cache),
        ])
        .expect("config should construct")
    }

    #[test]
    fn transient_failures_get_five_retries_unless_overridden() {
        assert_eq!(cfg(&[]).unwrap().retry_max, 5);
        assert_eq!(cfg(&[("MODU_RETRY_MAX", "2")]).unwrap().retry_max, 2);
    }

    #[test]
    fn network_retry_is_unlimited_by_default_and_configurable() {
        use std::time::Duration;
        let default = cfg(&[]).unwrap().network_retry;
        assert_eq!(default, NetworkRetry::default());
        assert_eq!(default.max_attempts, None);
        let tuned = cfg(&[
            ("MODU_NETWORK_RETRY_MAX", "7"),
            ("MODU_NETWORK_RETRY_BASE_SECS", "0.5"),
            ("MODU_NETWORK_RETRY_MAX_DELAY_SECS", "30"),
        ])
        .unwrap()
        .network_retry;
        assert_eq!(tuned.max_attempts, Some(7));
        assert_eq!(tuned.base, Duration::from_millis(500));
        assert_eq!(tuned.cap, Duration::from_secs(30));
        assert_eq!(
            cfg(&[("MODU_NETWORK_RETRY_MAX", "unlimited")])
                .unwrap()
                .network_retry
                .max_attempts,
            None
        );
        assert_eq!(
            cfg(&[("MODU_NETWORK_RETRY_MAX", "0")])
                .unwrap()
                .network_retry,
            NetworkRetry::disabled()
        );
        assert!(cfg(&[("MODU_NETWORK_RETRY_MAX", "lots")]).is_err());
        assert!(cfg(&[("MODU_NETWORK_RETRY_BASE_SECS", "-1")]).is_err());
    }

    #[test]
    fn goal_limits_have_no_round_cap_but_stop_on_stalls_by_default() {
        use std::time::Duration;
        let defaults = cfg(&[]).unwrap().goal_limits;
        assert_eq!(defaults, GoalLimits::default());
        assert_eq!(defaults.max_iterations, None, "no round cap by default");
        assert_eq!(defaults.stall_rounds, Some(DEFAULT_GOAL_STALL_ROUNDS));
        assert_eq!(
            cfg(&[("MODU_GOAL_STALL_ROUNDS", "0")])
                .unwrap()
                .goal_limits
                .stall_rounds,
            None
        );
        assert_eq!(
            cfg(&[("MODU_GOAL_STALL_ROUNDS", "5")])
                .unwrap()
                .goal_limits
                .stall_rounds,
            Some(5)
        );
        assert!(cfg(&[("MODU_GOAL_STALL_ROUNDS", "x")]).is_err());
        let tuned = cfg(&[
            ("MODU_GOAL_MAX_ITERATIONS", "12"),
            ("MODU_GOAL_TIMEOUT_SECS", "3600"),
            ("MODU_GOAL_ITERATION_TIMEOUT_SECS", "900.5"),
            ("MODU_GOAL_TIME_BUDGET_SECS", "0"),
        ])
        .unwrap()
        .goal_limits;
        assert_eq!(tuned.max_iterations, Some(12));
        assert_eq!(tuned.timeout, Some(Duration::from_secs(3600)));
        assert_eq!(
            tuned.iteration_timeout,
            Some(Duration::from_millis(900_500))
        );
        assert_eq!(tuned.time_budget, None, "0 means no limit");
        assert_eq!(
            cfg(&[("MODU_GOAL_MAX_ITERATIONS", "0")])
                .unwrap()
                .goal_limits
                .max_iterations,
            None
        );
        assert!(cfg(&[("MODU_GOAL_MAX_ITERATIONS", "many")]).is_err());
        assert!(cfg(&[("MODU_GOAL_TIMEOUT_SECS", "-5")]).is_err());
    }

    #[test]
    fn output_limit_defaults_and_overrides() {
        for (value, expected) in [("auto", 0), ("0", 0), ("65536", 65536)] {
            let c = cfg(&[
                ("MODU_API_KEY", "k"),
                ("MODU_BASE_URL", "https://api.deepseek.com"),
                ("MODU_MODEL", "deepseek-flash"),
                ("MODU_MAX_TOKENS", value),
            ])
            .unwrap();
            assert_eq!(c.output_token_limit(), expected);
        }
        let mut c = cfg_for("https://api.deepseek.com", "openai", "off");
        c.model = "deepseek-v4-pro".into();
        assert_eq!(c.output_token_limit(), 0);
        c.protocol = modu_provider::Protocol::Anthropic;
        assert_eq!(c.output_token_limit(), 393216);
        c.protocol = modu_provider::Protocol::OpenAi;
        c.base_url = "https://api.deepseek.com.evil.example".into();
        assert_eq!(c.output_token_limit(), 0);
    }

    #[test]
    fn codex_subscription_env_selects_the_native_responses_channel() {
        let c = cfg(&[
            ("MODU_AUTH_MODE", "codex_subscription"),
            ("MODU_API_KEY", "must-not-be-used"),
            ("MODU_PROTOCOL", "anthropic"),
        ])
        .unwrap();
        assert_eq!(c.auth_mode(), modu_provider::AuthMode::CodexSubscription);
        assert_eq!(c.protocol, modu_provider::Protocol::Responses);
        assert_eq!(c.base_url, "https://chatgpt.com/backend-api/codex");
        assert_eq!(c.model, "gpt-5.3-codex");
        assert!(
            c.api_key.is_empty(),
            "subscription mode must not retain an API key"
        );
    }

    #[test]
    fn keyless_responses_is_still_an_api_key_profile_when_selected_explicitly() {
        let c = cfg(&[
            ("MODU_PROTOCOL", "responses"),
            ("MODU_BASE_URL", "https://api.example.com"),
            ("MODU_MODEL", "gpt-5"),
        ])
        .unwrap();
        assert_eq!(c.auth_mode(), modu_provider::AuthMode::ApiKey);
        assert!(
            !c.is_ready(),
            "an API-key profile without a key must remain unready"
        );
    }

    #[test]
    fn the_endpoint_decides_the_cache_rates_not_the_protocol() {
        // "OpenAI-compatible" is a wire-shape family, not one vendor:
        // DeepSeek 10%, OpenAI 50%, a self-hosted gateway may have none.
        // Protocol cannot name the vendor; the endpoint can.
        assert_eq!(
            cfg_for("https://api.deepseek.com", "openai", "long").cache_rates(),
            CacheRates::DEEPSEEK
        );
        assert_eq!(
            cfg_for("https://api.openai.com", "openai", "long").cache_rates(),
            CacheRates::OPENAI
        );
    }

    #[test]
    fn the_routing_key_goes_only_to_endpoints_known_to_accept_it() {
        // Default deny. Sending it can 400 the whole request; not sending
        // is one missed optimisation — costs are asymmetric, so unrecognised
        // endpoints never get it.
        assert!(cfg_for("https://api.openai.com", "openai", "off").allows_cache_routing_key());
        assert!(cfg_for("https://openrouter.ai/api", "openai", "off").allows_cache_routing_key());

        for endpoint in [
            // DeepSeek's API reference has no such field; Volcengine 400s.
            "https://api.deepseek.com",
            // Unrecognised self-hosted gateway — strict validators reject it.
            "https://my-gateway.internal/v1",
            // Two known 400s (see allows_cache_routing_key docs).
            "https://integrate.api.nvidia.com/v1",
            "https://ark.cn-beijing.volces.com/api/v3",
            // Azure: any prompt_cache_* before GPT-5.6 is 400.
            "https://myres.openai.azure.com",
        ] {
            assert!(
                !cfg_for(endpoint, "openai", "off").allows_cache_routing_key(),
                "{endpoint} must not receive prompt_cache_key"
            );
        }
    }

    #[test]
    fn the_anthropic_protocol_never_asks_for_a_routing_key() {
        // Explicit breakpoints and routing keys are different mechanisms.
        // An OpenAI field on Anthropic's wire is an unknown field, same
        // 400 as above.
        assert!(
            !cfg_for("https://api.anthropic.com", "anthropic", "long").allows_cache_routing_key()
        );
        // Even if the hostname contains openai — Anthropic protocol is Anthropic.
        assert!(!cfg_for("https://api.openai.com", "anthropic", "long").allows_cache_routing_key());
    }

    #[test]
    fn an_unrecognized_endpoint_is_treated_as_having_no_cache() {
        // Guessing wrong is silent — compaction admits or blocks under
        // the wrong cost model; the only symptom is the bill. Prefer conservative.
        assert_eq!(
            cfg_for("https://my-gateway.internal/v1", "openai", "long").cache_rates(),
            CacheRates::NONE
        );
    }

    #[test]
    fn turning_caching_off_means_there_is_no_discount_to_model() {
        // Costing a discount while cache is off makes compaction think
        // dropped content was already cheap.
        assert_eq!(
            cfg_for("https://api.anthropic.com", "anthropic", "off").cache_rates(),
            CacheRates::NONE
        );
    }

    #[test]
    fn off_does_not_turn_off_a_cache_modu_never_controlled() {
        // Lived this: `MODU_CACHE_TTL=off` on an automatic-prefix-cache
        // endpoint turns **nothing** off — the server does it and ignores
        // `cache_control`. Letting the cost model pretend there is no
        // discount with `off` makes compaction think dropped content was
        // full price, and compact extra on DeepSeek.
        assert_eq!(
            cfg_for("https://api.deepseek.com", "openai", "off").cache_rates(),
            CacheRates::DEEPSEEK,
            "automatic cache cannot be turned off, so the discount stays"
        );
    }

    #[test]
    fn anthropic_gets_its_own_rates_regardless_of_the_host() {
        // Anthropic protocol is always the explicit-breakpoint scheme
        // (write 1.25×/2×), and it is often proxied; the hostname may
        // not be recognised.
        assert_eq!(
            cfg_for("https://some-proxy.example/anthropic", "anthropic", "long").cache_rates(),
            CacheRates::ANTHROPIC
        );
    }

    #[test]
    fn anthropic_defaults_to_caching_because_the_alternative_is_full_price() {
        // Anthropic cache only exists if Modu **sets breakpoints**. Default
        // Off would mean "no config, no cache", and the only symptom is
        // the bill — no runtime error.
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://api.anthropic.com"),
        ])
        .unwrap();
        assert_eq!(c.protocol, modu_provider::Protocol::Anthropic);
        assert_eq!(
            c.cache,
            modu_provider::CachePolicy::Long,
            "Anthropic default cache band must be Long"
        );
    }

    #[test]
    fn the_auto_caching_families_default_to_emitting_nothing() {
        // That line has no breakpoints to set; default must be Off — here
        // Off means "Modu does nothing", not "cache is off" (it cannot be;
        // see cache_rates).
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://api.deepseek.com"),
        ])
        .unwrap();
        assert_eq!(c.protocol, modu_provider::Protocol::OpenAi);
        assert_eq!(c.cache, modu_provider::CachePolicy::Off);
    }

    #[test]
    fn the_cache_summary_tells_the_two_lines_apart() {
        // Users think setting MODU_CACHE_TTL applies to both lines. Without
        // the distinction they only discover it on the bill.
        let anthropic = cfg_for("https://api.anthropic.com", "anthropic", "long").cache_summary();
        assert!(anthropic.contains("explicit breakpoints"), "{anthropic}");
        assert!(
            anthropic.contains("1h"),
            "must name both TTL bands: {anthropic}"
        );

        let deepseek = cfg_for("https://api.deepseek.com", "openai", "long").cache_summary();
        assert!(deepseek.contains("DeepSeek"), "{deepseek}");
        assert!(
            deepseek.contains("Modu has no switch"),
            "must say Modu cannot turn this off: {deepseek}"
        );
    }

    #[test]
    fn turning_anthropic_caching_off_says_what_it_costs() {
        // After turning it off there is no runtime symptom, only the bill
        // — so say so at startup.
        let s = cfg_for("https://api.anthropic.com", "anthropic", "off").cache_summary();
        assert!(
            s.contains("full-price"),
            "turning cache off must state the cost: {s}"
        );
    }

    #[test]
    fn an_unrecognized_endpoint_admits_the_discount_is_unknown() {
        // An unrecognised endpoint **may still have cache**; only the
        // discount is unknown. The cost model assumes none, and this
        // sentence must be said or the model and the bill will disagree.
        let s = cfg_for("https://my-gateway.internal/v1", "openai", "long").cache_summary();
        assert!(s.contains("discount unknown"), "{s}");
        assert!(s.contains("automatic"), "do not imply cache is off: {s}");
    }

    #[test]
    fn strips_bracket_suffix_from_model_name() {
        assert_eq!(strip_context_suffix("deepseek-flash[1m]"), "deepseek-flash");
        assert_eq!(strip_context_suffix("gpt-5"), "gpt-5");
        assert_eq!(strip_context_suffix(""), "");
    }

    #[test]
    fn summary_never_leaks_the_api_key() {
        let c = Config {
            base_url: "https://api.example.com".into(),
            api_key: "placeholder-super-secret".into(),
            model: "m".into(),
            protocol: modu_provider::Protocol::Anthropic,
            auth_mode: modu_provider::AuthMode::ApiKey,
            max_tokens: Some(100),
            context_window: 1000,
            compaction: modu_core::CompactionPolicy::default(),
            compaction_latency: None,
            prewarm_parallel: false,
            cache: modu_provider::CachePolicy::Long,
            retry_max: 4,
            network_retry: NetworkRetry::default(),
            workflow_size: modu_core::WorkflowSize::default(),
            max_subagents: 100,
            root_subagents: 3,
            task_timeout: None,
            max_rounds: None,
            goal_token_budget: None,
            goal_limits: GoalLimits::default(),
            orchestrate: false,
            effort: modu_core::Effort::default(),
            responses_async_mode: NativeAsyncMode::Auto,
            responses_steering_mode: NativeAsyncMode::Auto,
            responses_service_tier: None,
            responses_transport: modu_provider::ResponsesTransport::Sse,
            responses_verbosity: None,
            responses_parallel_tool_calls: true,
            responses_transport_override: None,
            responses_verbosity_override: None,
            responses_parallel_override: None,
            cache_override: None,
            custom_headers: Vec::new(),
            session_affinity_header: None,
            review_policy: crate::config::ReviewPolicy::Always,
        };
        let s = c.summary();
        assert!(!s.contains("placeholder-super-secret"));
        assert!(s.contains("api.example.com"));
    }

    /// Build config from a fake environment table.
    fn cfg(vars: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let map: std::collections::HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn root_identity_limit_defaults_to_three_and_is_bounded_independently() {
        let base = [
            ("MODU_API_KEY", "test"),
            ("MODU_BASE_URL", "https://example.invalid"),
        ];
        assert_eq!(cfg(&base).unwrap().root_subagents, 3);
        for (value, expected) in [("0", 1), ("3", 3), ("32", 32), ("999", 32), ("bad", 3)] {
            let mut vars = base.to_vec();
            vars.push(("MODU_ROOT_SUBAGENTS", value));
            let config = cfg(&vars).unwrap();
            assert_eq!(config.root_subagents, expected);
            assert_eq!(
                config.max_subagents,
                modu_core::SwarmLimits::default().max_total
            );
        }
    }

    #[test]
    fn no_time_or_round_fuse_is_armed_by_default() {
        // 默认不设围栏：任务不限时、回合不限次，主代理与子代理都一样。
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://example.invalid"),
        ])
        .unwrap();
        assert_eq!(c.task_timeout, None);
        assert_eq!(c.max_rounds, None);
    }

    #[test]
    fn the_fuses_can_be_armed_explicitly_and_zero_means_off() {
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://example.invalid"),
            ("MODU_TASK_TIMEOUT_SECS", "7200"),
            ("MODU_MAX_ROUNDS", "300"),
        ])
        .unwrap();
        assert_eq!(c.task_timeout, Some(std::time::Duration::from_secs(7200)));
        assert_eq!(c.max_rounds, Some(300));

        // `0` is "off", the same as unset — a zero-second timeout would kill every
        // task instantly, which is never what someone means by setting it.
        let off = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://example.invalid"),
            ("MODU_TASK_TIMEOUT_SECS", "0"),
            ("MODU_MAX_ROUNDS", "0"),
        ])
        .unwrap();
        assert_eq!(off.task_timeout, None);
        assert_eq!(off.max_rounds, None);
    }

    #[test]
    fn deepseek_api_key_implies_the_official_endpoint() {
        // External orchestrators (MODU compute backend) pass only
        // DEEPSEEK_API_KEY, not an endpoint. Without a fallback,
        // replacement fails to start for "missing base URL".
        let c = cfg(&[("DEEPSEEK_API_KEY", "placeholder-test")]).unwrap();
        assert_eq!(c.base_url, "https://api.deepseek.com");
        assert_eq!(c.api_key, "placeholder-test");
    }

    #[test]
    fn orchestrate_flag_accepts_ultracode_as_on() {
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://example.invalid"),
            ("MODU_ORCHESTRATE", "ultracode"),
        ])
        .unwrap();
        assert!(c.orchestrate);
    }

    #[test]
    fn ultracode_env_alias_turns_orchestration_on() {
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://example.invalid"),
            ("MODU_ULTRACODE", "1"),
        ])
        .unwrap();
        assert!(c.orchestrate);
    }

    #[test]
    fn orchestrate_defaults_to_off() {
        let c = cfg(&[
            ("MODU_API_KEY", "k"),
            ("MODU_BASE_URL", "https://example.invalid"),
        ])
        .unwrap();
        assert!(!c.orchestrate);
    }

    #[test]
    fn an_explicit_endpoint_beats_the_deepseek_default() {
        let c = cfg(&[
            ("DEEPSEEK_API_KEY", "placeholder-test"),
            ("ANTHROPIC_BASE_URL", "https://gateway.example.com"),
        ])
        .unwrap();
        assert_eq!(c.base_url, "https://gateway.example.com");
    }

    #[test]
    fn credentials_are_looked_up_in_priority_order() {
        // MODU_ prefix wins, so a machine already set up with ANTHROPIC_*
        // can be overridden temporarily.
        let c = cfg(&[
            ("ANTHROPIC_API_KEY", "placeholder-anthropic"),
            ("MODU_API_KEY", "placeholder-modu"),
            ("ANTHROPIC_BASE_URL", "https://a.example.com"),
        ])
        .unwrap();
        assert_eq!(c.api_key, "placeholder-modu");
    }

    #[test]
    fn missing_credentials_still_build_an_unready_config() {
        let c = cfg(&[]).unwrap();
        assert!(!c.is_ready());
        assert!(c.api_key.is_empty());
        assert!(c.base_url.is_empty());
        assert!(c.summary().contains("/model setup"));
        // A key with no endpoint clue is not an invitation to guess an URL.
        let keyed = cfg(&[("MODU_API_KEY", "placeholder-x")]).unwrap();
        assert!(!keyed.is_ready());
        assert_eq!(keyed.api_key, "placeholder-x");
        assert!(keyed.base_url.is_empty());
    }

    #[test]
    fn config_error_messages_name_the_variables_to_set() {
        assert!(
            ConfigError::MissingApiKey
                .to_string()
                .contains("ANTHROPIC_API_KEY")
        );
        assert!(
            ConfigError::MissingBaseUrl
                .to_string()
                .contains("ANTHROPIC_BASE_URL")
        );
    }

    #[test]
    fn the_latency_ceiling_is_opt_in() {
        let with = |value: Option<&str>| {
            Config::from_lookup(|key| match key {
                "MODU_API_KEY" => Some("k".into()),
                "MODU_COMPACT_SOFT_TOKENS" => value.map(str::to_owned),
                _ => None,
            })
            .unwrap()
            .compaction
            .soft_limit
        };
        assert_eq!(with(None), modu_core::SoftLimit::Off);
        assert_eq!(with(Some("0")), modu_core::SoftLimit::Off);
        assert_eq!(with(Some("auto")), modu_core::SoftLimit::Auto);
        assert_eq!(with(Some("250000")), modu_core::SoftLimit::Tokens(250_000));
    }
}
