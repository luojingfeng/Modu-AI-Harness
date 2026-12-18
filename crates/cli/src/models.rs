//! Saved model profiles and built-in presets.
//!
//! Credentials live in `~/.modu/models.json` (mode 0600). The REPL can start
//! with no key; `/model` and `/model setup` fill this file in.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use serde::{Deserialize, Serialize};

use crate::agent::Agent;
use crate::config::Config;
use crate::failover::{DEFAULT_GROUP_COOLDOWN_SECS, FailoverRouter, ResolvedRoute};
use modu_protocol::{
    GroupRouteStatusView, GroupRouteView, ModelGroupView, ModelProfileView, ModelRowView,
};
use modu_provider::{AuthMode, CachePolicy, Client, CodexModel, Protocol};

/// Prefix used as the picker id for a model discovered from the authenticated
/// Codex catalog. It is intentionally distinct from saved profile names: the
/// selected model is written back into the active subscription profile.
pub const CODEX_REMOTE_PREFIX: &str = "codex:";

/// One named endpoint + credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfile {
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    /// Optional environment variable name supplying the API key so secrets do
    /// not have to be stored in plaintext inside `models.json`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub model: String,
    pub protocol: String,
    #[serde(default = "default_window")]
    pub context_window: u64,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    /// Optional per-profile output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Optional per-profile cache policy (`off`/`short`/`long`/`stable`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_policy: Option<String>,
    /// Declarative custom HTTP headers attached to every request for this profile.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub custom_headers: std::collections::BTreeMap<String, String>,
    /// Optional custom session-affinity HTTP header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_affinity_header: Option<String>,
    /// Provider-native capabilities from discovery; absent in older profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_capabilities: Option<ResponsesCapabilities>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponsesCapabilities {
    #[serde(default)]
    pub prefer_websockets: bool,
    #[serde(default)]
    pub support_verbosity: bool,
    #[serde(default)]
    pub default_verbosity: Option<String>,
    #[serde(default = "default_parallel_tools")]
    pub supports_parallel_tool_calls: bool,
}

fn default_parallel_tools() -> bool {
    true
}

impl From<&CodexModel> for ResponsesCapabilities {
    fn from(model: &CodexModel) -> Self {
        Self {
            prefer_websockets: model.prefer_websockets,
            support_verbosity: model.support_verbosity,
            default_verbosity: model.default_verbosity.clone(),
            supports_parallel_tool_calls: model.supports_parallel_tool_calls,
        }
    }
}

fn default_window() -> u64 {
    200_000
}

fn default_auth_mode() -> String {
    AuthMode::ApiKey.as_str().to_string()
}

impl ModelProfile {
    pub fn protocol(&self) -> Protocol {
        if self.auth_mode() == AuthMode::CodexSubscription {
            Protocol::Responses
        } else {
            Protocol::parse(&self.protocol)
        }
    }

    pub fn auth_mode(&self) -> AuthMode {
        AuthMode::parse(&self.auth_mode)
    }

    /// Resolve the effective API key: prefers `api_key_env`, then `$VAR`
    /// indirection in `api_key`, then literal `api_key`.
    pub fn resolve_api_key(&self) -> String {
        if let Some(env_name) = self
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Ok(val) = std::env::var(env_name)
            && !val.trim().is_empty()
        {
            return val;
        }
        let trimmed = self.api_key.trim();
        if let Some(var_name) = trimmed.strip_prefix('$')
            && !var_name.is_empty()
            && var_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return std::env::var(var_name).unwrap_or_default();
        }
        self.api_key.clone()
    }

    pub fn is_ready(&self) -> bool {
        let credentials_ready = match self.auth_mode() {
            AuthMode::ApiKey => !self.resolve_api_key().trim().is_empty(),
            AuthMode::CodexSubscription => AuthMode::CodexSubscription.credentials_available(),
        };
        credentials_ready && !self.base_url.trim().is_empty() && !self.model.trim().is_empty()
    }

    /// Overlay this profile onto an existing config (keeps timeouts, orchestrate, …).
    pub fn apply_to(&self, base: &Config) -> Config {
        let mut c = base.clone();
        c.base_url = self.base_url.trim_end_matches('/').to_string();
        c.api_key = if self.auth_mode() == AuthMode::CodexSubscription {
            String::new()
        } else {
            self.resolve_api_key()
        };
        c.model = self.model.clone();
        c.protocol = self.protocol();
        c.auth_mode = self.auth_mode();
        if self.auth_mode() == AuthMode::CodexSubscription {
            c.protocol = Protocol::Responses;
        }
        c.context_window = self.context_window;
        if let Some(max_tokens) = self.max_tokens {
            c.max_tokens = Some(max_tokens);
        }
        if !self.custom_headers.is_empty() {
            c.custom_headers = self
                .custom_headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
        }
        if self.session_affinity_header.is_some() {
            c.session_affinity_header = self.session_affinity_header.clone();
        }
        // Effective settings belong to the selected model. Never reuse the
        // previous model's derived defaults; only explicit user overrides persist.
        c.responses_transport = c.responses_transport_override.unwrap_or_default();
        c.responses_verbosity = c.responses_verbosity_override.clone();
        c.responses_parallel_tool_calls = c.responses_parallel_override.unwrap_or(true);
        if c.protocol == Protocol::Responses
            && let Some(capabilities) = &self.responses_capabilities
        {
            c.responses_transport =
                c.responses_transport_override
                    .unwrap_or(if capabilities.prefer_websockets {
                        modu_provider::ResponsesTransport::WebSocket
                    } else {
                        modu_provider::ResponsesTransport::Sse
                    });
            c.responses_verbosity = if capabilities.support_verbosity {
                c.responses_verbosity_override
                    .as_ref()
                    .or(capabilities.default_verbosity.as_ref())
                    .filter(|value| matches!(value.as_str(), "low" | "medium" | "high"))
                    .cloned()
            } else {
                None
            };
            c.responses_parallel_tool_calls = c
                .responses_parallel_override
                .unwrap_or(capabilities.supports_parallel_tool_calls);
        }
        let profile_cache = self.cache_policy.as_deref().and_then(CachePolicy::parse);
        c.cache =
            c.cache_override
                .or(profile_cache)
                .unwrap_or(if c.protocol == Protocol::Anthropic {
                    CachePolicy::Long
                } else {
                    CachePolicy::Off
                });
        c
    }
}

/// Built-in endpoints the user can pick before typing a URL.
#[derive(Debug, Clone, Copy)]
pub struct ModelPreset {
    pub name: &'static str,
    pub base_url: &'static str,
    pub protocol: Protocol,
    pub auth_mode: AuthMode,
    pub model: &'static str,
    pub context_window: u64,
}

pub const PRESETS: &[ModelPreset] = &[
    ModelPreset {
        name: "deepseek",
        base_url: "https://api.deepseek.com/anthropic",
        protocol: Protocol::Anthropic,
        auth_mode: AuthMode::ApiKey,
        model: "deepseek-flash",
        context_window: 670_000,
    },
    ModelPreset {
        name: "deepseek-openai",
        base_url: "https://api.deepseek.com",
        protocol: Protocol::OpenAi,
        auth_mode: AuthMode::ApiKey,
        model: "deepseek-flash",
        context_window: 670_000,
    },
    ModelPreset {
        name: "anthropic",
        base_url: "https://api.anthropic.com",
        protocol: Protocol::Anthropic,
        auth_mode: AuthMode::ApiKey,
        model: "claude-sonnet-4-5",
        context_window: 200_000,
    },
    ModelPreset {
        name: "openai",
        base_url: "https://api.openai.com/v1",
        protocol: Protocol::OpenAi,
        auth_mode: AuthMode::ApiKey,
        model: "gpt-4.1",
        context_window: 128_000,
    },
    ModelPreset {
        name: "codex-subscription",
        base_url: "https://chatgpt.com/backend-api/codex",
        protocol: Protocol::Responses,
        auth_mode: AuthMode::CodexSubscription,
        model: "gpt-5.3-codex",
        context_window: 200_000,
    },
    ModelPreset {
        name: "opencode-go-v4.1-flash",
        base_url: "https://opencode.ai/zen/go/v1",
        protocol: Protocol::OpenAi,
        auth_mode: AuthMode::ApiKey,
        model: "deepseek-v4.1-flash",
        context_window: 1_000_000,
    },
];

impl ModelPreset {
    pub fn to_profile(self, api_key: impl Into<String>) -> ModelProfile {
        ModelProfile {
            name: self.name.to_string(),
            base_url: self.base_url.to_string(),
            api_key: api_key.into(),
            model: self.model.to_string(),
            protocol: self.protocol.as_str().to_string(),
            context_window: self.context_window,
            auth_mode: self.auth_mode.as_str().to_string(),
            responses_capabilities: None,
            ..Default::default()
        }
    }
}

/// Fetch the current account-scoped Codex catalog.
///
/// The endpoint is part of the Codex subscription channel and requires the
/// same local auth cache as normal Responses requests. Keeping discovery here
/// lets the embedded and socket server backends share the exact same refresh
/// behavior.
pub async fn discover_codex_models(config: Option<&Config>) -> Result<Vec<CodexModel>, String> {
    let base_url = config
        .filter(|config| config.auth_mode() == AuthMode::CodexSubscription)
        .map(|config| config.base_url.as_str())
        .filter(|url| !url.trim().is_empty())
        .unwrap_or(PRESETS[4].base_url);
    let client = Client::new(base_url, "")
        .map_err(|error| format!("could not prepare Codex model discovery: {error}"))?
        .with_auth_mode(AuthMode::CodexSubscription)
        .with_max_retries(0);
    let version = codex_client_version();
    client
        .list_codex_models(&version)
        .await
        .map_err(|error| format!("could not refresh Codex models: {error}"))
}

/// 使用已落盘的 Codex 版本元数据；列模型时绝不启动外部 CLI。
fn codex_client_version() -> String {
    if let Some(version) = std::env::var_os("MODU_CODEX_CLIENT_VERSION")
        .and_then(|value| normalize_codex_version(&value.to_string_lossy()))
    {
        return version;
    }
    let cache_path = modu_provider::codex_auth_path()
        .parent()
        .map(|path| path.join("models_cache.json"));
    if let Some(path) = cache_path
        && let Ok(body) = fs::read_to_string(path)
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&body)
        && let Some(version) = value.get("client_version").and_then(|v| v.as_str())
        && let Some(version) = normalize_codex_version(version)
    {
        return version;
    }
    let version_path = modu_provider::codex_auth_path()
        .parent()
        .map(|path| path.join("version.json"));
    if let Some(path) = version_path
        && let Ok(body) = fs::read_to_string(path)
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&body)
        && let Some(version) = value.get("latest_version").and_then(|v| v.as_str())
        && let Some(version) = normalize_codex_version(version)
    {
        return version;
    }
    // 只复制 auth.json、没有版本元数据时，使用已验证兼容的协议版本。
    "0.155.1".to_string()
}

fn normalize_codex_version(value: &str) -> Option<String> {
    value.split_whitespace().rev().find_map(|token| {
        let core = token.trim().trim_start_matches('v').split('-').next()?;
        let parts: Vec<&str> = core.split('.').collect();
        (parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())))
        .then(|| core.to_string())
    })
}

const CATALOG_FRESH: Duration = Duration::from_secs(300);
const CATALOG_RETAIN: Duration = Duration::from_secs(3600);
const CATALOG_RETRY: Duration = Duration::from_secs(30);
type CatalogScope = [u8; 32];

fn catalog_scope(config: &Config, credentials: &modu_provider::CodexCredentials) -> CatalogScope {
    // 长度分隔由 JSON 编码提供；内存索引不保存原始令牌。
    let identity = serde_json::to_vec(&(
        config.base_url.trim_end_matches('/'),
        config.protocol.as_str(),
        config.auth_mode().as_str(),
        &credentials.account_id,
        &credentials.access_token,
    ))
    .expect("catalog identity is serializable");
    Sha256::digest(identity).into()
}

fn current_catalog_scope(config: Option<&Config>) -> Option<CatalogScope> {
    let config = config.filter(|c| c.auth_mode() == AuthMode::CodexSubscription)?;
    let credentials = modu_provider::load_codex_credentials().ok()?;
    Some(catalog_scope(config, &credentials))
}

#[derive(Default)]
struct CatalogEntry {
    models: Vec<CodexModel>,
    updated: Option<Instant>,
    attempted: Option<Instant>,
    refreshing: bool,
}

/// 两个后端共用：切换只读缓存，刷新预约同步去重，网络工作由调用方后台执行。
#[derive(Clone, Default)]
pub struct CodexCatalog {
    entries: Arc<Mutex<HashMap<CatalogScope, CatalogEntry>>>,
}

impl CodexCatalog {
    pub fn cached(&self, config: Option<&Config>) -> Vec<CodexModel> {
        current_catalog_scope(config)
            .map(|scope| self.cached_scope(scope, Instant::now()))
            .unwrap_or_default()
    }

    fn cached_scope(&self, scope: CatalogScope, now: Instant) -> Vec<CodexModel> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(&scope)
            .filter(|entry| {
                entry
                    .updated
                    .is_some_and(|at| now.duration_since(at) < CATALOG_RETAIN)
            })
            .map(|entry| entry.models.clone())
            .unwrap_or_default()
    }

    pub fn rows(&self, store: &ModelStore, current: Option<&Config>) -> Vec<ModelRowView> {
        rows_for_with_codex_models(store, current, &self.cached(current))
    }

    pub fn use_model(
        &self,
        store: &mut ModelStore,
        agent: &mut Agent,
        token: &str,
    ) -> Result<ModelRowView, String> {
        // 本地名字不依赖凭据文件是否存在，尤其不能把 gpt-* 档名误认为远程请求。
        if listed_rows(store)
            .iter()
            .any(|row| row.name().eq_ignore_ascii_case(token.trim()))
        {
            return use_saved(store, agent, token.trim());
        }
        // 已保存的订阅组合名也可以直接通过 `/model <pool>` 启用。
        if store.get_group(token.trim()).is_some() {
            return use_group(store, agent, token.trim());
        }
        // 数字必须按当前展示的目录解析，不能混入另一个目标订阅的缓存改变序号。
        if let Ok(index) = token.trim().parse::<usize>() {
            let rows = self.rows(store, Some(agent.config()));
            let row = index
                .checked_sub(1)
                .and_then(|index| rows.get(index))
                .ok_or_else(|| {
                    format!("no model at index `{token}` — `/model` lists the choices")
                })?;
            return self.use_model(store, agent, &row.name);
        }
        // 从 API 档切回订阅时，按目标订阅档的端点查缓存，不能拿当前 API 端点查目录。
        let target = if agent.config().auth_mode() == AuthMode::CodexSubscription {
            Some(agent.config().clone())
        } else {
            saved_subscription(store).map(|profile| profile.apply_to(agent.config()))
        };
        let remote = self.cached(target.as_ref());
        use_model_with_codex(store, agent, token, &remote)
    }

    pub fn begin_refresh(&self, config: Option<&Config>) -> Option<CodexCatalogRefresh> {
        let scope = current_catalog_scope(config)?;
        self.reserve(scope, config?.clone(), Instant::now())
    }

    fn reserve(
        &self,
        scope: CatalogScope,
        config: Config,
        now: Instant,
    ) -> Option<CodexCatalogRefresh> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, entry| {
            entry.refreshing
                || entry
                    .attempted
                    .is_some_and(|at| now.duration_since(at) < CATALOG_RETAIN)
        });
        // 有界缓存；全部在刷新时宁可略过，不增加并发任务。
        if entries.len() >= 32 && !entries.contains_key(&scope) {
            let oldest = entries
                .iter()
                .filter(|(_, entry)| !entry.refreshing)
                .min_by_key(|(_, entry)| entry.attempted)
                .map(|(scope, _)| *scope)?;
            entries.remove(&oldest);
        }
        let entry = entries.entry(scope).or_default();
        if entry.refreshing
            || entry
                .updated
                .is_some_and(|at| now.duration_since(at) < CATALOG_FRESH)
            || entry
                .attempted
                .is_some_and(|at| now.duration_since(at) < CATALOG_RETRY)
        {
            return None;
        }
        entry.refreshing = true;
        entry.attempted = Some(now);
        Some(CodexCatalogRefresh {
            catalog: self.clone(),
            scope,
            config,
        })
    }
}

/// 持有预约直到发布结束；取消或提前返回也必须释放去重标志。
pub struct CodexCatalogRefresh {
    catalog: CodexCatalog,
    scope: CatalogScope,
    config: Config,
}

impl CodexCatalogRefresh {
    pub fn matches(&self, current: &Config) -> bool {
        current_catalog_scope(Some(current)) == Some(self.scope)
    }

    pub async fn run(&self) -> Result<(), String> {
        if !self.matches(&self.config) {
            return Ok(());
        }
        let result = tokio::time::timeout(
            Duration::from_secs(22),
            discover_codex_models(Some(&self.config)),
        )
        .await
        .unwrap_or_else(|_| Err("Codex model refresh timed out; open `/model` to retry".into()));
        // 等待期间登录可能已更换，旧请求既不能覆盖新账户，也不能污染旧账户的缓存。
        if !self.matches(&self.config) {
            return Ok(());
        }
        self.finish(result, Instant::now())
    }

    fn finish(&self, result: Result<Vec<CodexModel>, String>, now: Instant) -> Result<(), String> {
        let mut entries = self
            .catalog
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&self.scope) {
            entry.attempted = Some(now);
            if let Ok(models) = &result {
                entry.models = models.clone();
                entry.updated = Some(now);
            }
        }
        result.map(|_| ())
    }
}

impl Drop for CodexCatalogRefresh {
    fn drop(&mut self) {
        let mut entries = self
            .catalog
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.get_mut(&self.scope) {
            entry.refreshing = false;
        }
    }
}

/// How a subscription failover pool selects among healthy routes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailoverStrategy {
    /// Keep using the current healthy route until it hits a limit, then advance.
    /// Preserves prompt prefix KV cache across turns.
    #[default]
    Sticky,
    /// Prefer the earliest non-cooled-down route in configured order.
    Priority,
}

impl FailoverStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sticky => "sticky",
            Self::Priority => "priority",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sticky" | "rotate" | "sequential" => Some(Self::Sticky),
            "priority" | "ordered" | "primary" => Some(Self::Priority),
            _ => None,
        }
    }
}

/// One route inside a [`ModelGroup`]: references a saved API profile and
/// optionally overrides the model ID to use on that subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupRoute {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl<'de> Deserialize<'de> for GroupRoute {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawRoute {
            Shorthand(String),
            Full {
                profile: String,
                #[serde(default)]
                model: Option<String>,
            },
        }
        match RawRoute::deserialize(deserializer)? {
            RawRoute::Shorthand(token) => crate::failover::parse_route_token(&token)
                .ok_or_else(|| serde::de::Error::custom("group route cannot be empty")),
            RawRoute::Full { profile, model } => {
                let profile = profile.trim().to_string();
                if profile.is_empty() {
                    return Err(serde::de::Error::custom(
                        "group route profile cannot be empty",
                    ));
                }
                let model = model
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                Ok(Self { profile, model })
            }
        }
    }
}

fn default_group_cooldown_secs() -> u64 {
    DEFAULT_GROUP_COOLDOWN_SECS
}

/// A named subscription / model failover combination saved in `~/.modu/models.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelGroup {
    pub name: String,
    pub routes: Vec<GroupRoute>,
    #[serde(default = "default_group_cooldown_secs")]
    pub cooldown_secs: u64,
    #[serde(default)]
    pub strategy: FailoverStrategy,
}

impl From<&GroupRoute> for GroupRouteView {
    fn from(r: &GroupRoute) -> Self {
        Self {
            profile: r.profile.clone(),
            model: r.model.clone(),
        }
    }
}

impl From<&GroupRouteView> for GroupRoute {
    fn from(v: &GroupRouteView) -> Self {
        Self {
            profile: v.profile.trim().to_string(),
            model: v
                .model
                .as_deref()
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_string),
        }
    }
}

impl ModelGroup {
    pub fn from_view(v: &ModelGroupView) -> Result<Self, String> {
        let name = v.name.trim();
        if name.is_empty() {
            return Err("a subscription pool needs a name".into());
        }
        let routes: Vec<GroupRoute> = v
            .routes
            .iter()
            .map(GroupRoute::from)
            .filter(|r| !r.profile.is_empty())
            .collect();
        if routes.is_empty() {
            return Err(format!("pool `{name}` needs at least one route"));
        }
        let strategy = if v.strategy.trim().is_empty() {
            FailoverStrategy::Sticky
        } else {
            FailoverStrategy::parse(&v.strategy).ok_or_else(|| {
                format!(
                    "unknown strategy `{}` (expected `sticky` or `priority`)",
                    v.strategy
                )
            })?
        };
        let cooldown_secs = if v.cooldown_secs == 0 {
            DEFAULT_GROUP_COOLDOWN_SECS
        } else {
            v.cooldown_secs
        };
        Ok(Self {
            name: name.to_string(),
            routes,
            cooldown_secs,
            strategy,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct FileBody {
    #[serde(default)]
    active: Option<String>,
    #[serde(default)]
    profiles: Vec<ModelProfile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<ModelGroup>,
}

/// On-disk store of named profiles.
#[derive(Debug, Clone)]
pub struct ModelStore {
    path: PathBuf,
    body: FileBody,
}

impl ModelStore {
    pub fn default_path() -> PathBuf {
        crate::persist::default_dir()
            .parent()
            .map(|p| p.join("models.json"))
            .unwrap_or_else(|| std::env::temp_dir().join("modu-models.json"))
    }

    pub fn open_default() -> Self {
        Self::open(&Self::default_path())
    }

    pub fn open(path: &Path) -> Self {
        let body = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self {
            path: path.to_path_buf(),
            body,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn profiles(&self) -> &[ModelProfile] {
        &self.body.profiles
    }

    pub fn groups(&self) -> &[ModelGroup] {
        &self.body.groups
    }

    pub fn active_name(&self) -> Option<&str> {
        self.body.active.as_deref()
    }

    pub fn active(&self) -> Option<&ModelProfile> {
        let name = self.body.active.as_deref()?;
        self.body.profiles.iter().find(|p| p.name == name)
    }

    pub fn active_group(&self) -> Option<&ModelGroup> {
        let name = self.body.active.as_deref()?;
        self.get_group(name)
    }

    pub fn get(&self, name: &str) -> Option<&ModelProfile> {
        self.body
            .profiles
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name))
    }

    pub fn get_group(&self, name: &str) -> Option<&ModelGroup> {
        self.body
            .groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(name))
    }

    /// Resolve all configured routes in `group` against saved profiles, returning
    /// ready [`ResolvedRoute`] entries in user-specified order.
    pub fn resolve_group_routes(&self, group: &ModelGroup) -> Vec<ResolvedRoute> {
        group
            .routes
            .iter()
            .filter_map(|route| {
                let profile = self.get(&route.profile)?.clone();
                let resolved = ResolvedRoute::from_profile(profile, route.model.as_deref());
                resolved.profile.is_ready().then_some(resolved)
            })
            .collect()
    }

    /// Build a live [`FailoverRouter`] for `group`.
    pub fn build_router(&self, group: &ModelGroup) -> Result<Arc<FailoverRouter>, String> {
        let missing: Vec<&str> = group
            .routes
            .iter()
            .filter(|r| self.get(&r.profile).is_none())
            .map(|r| r.profile.as_str())
            .collect();
        let ready = self.resolve_group_routes(group);
        if ready.is_empty() {
            if !missing.is_empty() {
                return Err(format!(
                    "pool `{}` references unknown profile(s): {}",
                    group.name,
                    missing.join(", ")
                ));
            }
            return Err(format!(
                "pool `{}` has no ready routes — add API keys or sign in first",
                group.name
            ));
        }
        FailoverRouter::from_group(group, ready).map(Arc::new)
    }

    /// Resolve startup endpoint + optional failover router from env vars and saved active selection.
    ///
    /// Priority:
    /// 1. `MODU_FALLBACK_MODELS` (comma-separated `profile[@model]` list)
    /// 2. `MODU_MODEL_GROUP` (named group in `models.json`)
    /// 3. Active group in `models.json` (when `active` points to a saved group and env did not set a direct API key)
    /// 4. Active single profile in `models.json`
    pub fn apply_startup(&self, base: &Config) -> (Config, Option<Arc<FailoverRouter>>) {
        if let Ok(raw) = std::env::var("MODU_FALLBACK_MODELS")
            && !raw.trim().is_empty()
        {
            let tokens: Vec<String> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            let routes = crate::failover::expand_combo_routes(&tokens, &[]);
            let group = ModelGroup {
                name: "env-pool".to_string(),
                routes,
                cooldown_secs: DEFAULT_GROUP_COOLDOWN_SECS,
                strategy: FailoverStrategy::Sticky,
            };
            if let Ok(router) = self.build_router(&group) {
                let (_, first) = router.current_route();
                return (first.profile.apply_to(base), Some(router));
            }
        }
        if let Ok(group_name) = std::env::var("MODU_MODEL_GROUP")
            && !group_name.trim().is_empty()
            && let Some(group) = self.get_group(group_name.trim())
            && let Ok(router) = self.build_router(group)
        {
            let (_, first) = router.current_route();
            return (first.profile.apply_to(base), Some(router));
        }
        if !base.is_ready() {
            if let Some(group) = self.active_group()
                && let Ok(router) = self.build_router(group)
            {
                let (_, first) = router.current_route();
                return (first.profile.apply_to(base), Some(router));
            }
            if let Some(profile) = self.active() {
                return (profile.apply_to(base), None);
            }
        }
        (base.clone(), None)
    }

    pub fn upsert_group(&mut self, group: ModelGroup, activate: bool) {
        if let Some(existing) = self
            .body
            .groups
            .iter_mut()
            .find(|g| g.name.eq_ignore_ascii_case(&group.name))
        {
            let canonical = existing.name.clone();
            *existing = ModelGroup {
                name: canonical.clone(),
                ..group
            };
            if activate {
                self.body.active = Some(canonical);
            }
        } else {
            let name = group.name.clone();
            self.body.groups.push(group);
            if activate {
                self.body.active = Some(name);
            }
        }
    }

    pub fn delete_group(&mut self, name: &str) -> Option<ModelGroup> {
        let index = self
            .body
            .groups
            .iter()
            .position(|g| g.name.eq_ignore_ascii_case(name))?;
        let removed = self.body.groups.remove(index);
        if self
            .body
            .active
            .as_deref()
            .is_some_and(|a| a.eq_ignore_ascii_case(&removed.name))
        {
            self.body.active = None;
        }
        Some(removed)
    }

    pub fn set_active_group(&mut self, name: &str) -> bool {
        let Some(canonical) = self.get_group(name).map(|g| g.name.clone()) else {
            return false;
        };
        self.body.active = Some(canonical);
        true
    }

    pub fn upsert(&mut self, profile: ModelProfile) {
        if let Some(existing) = self
            .body
            .profiles
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(&profile.name))
        {
            *existing = profile.clone();
            self.body.active = Some(existing.name.clone());
        } else {
            self.body.active = Some(profile.name.clone());
            self.body.profiles.push(profile);
        }
    }

    pub fn set_active(&mut self, name: &str) -> bool {
        if self.get(name).is_none() {
            return false;
        }
        let canonical = self.get(name).unwrap().name.clone();
        self.body.active = Some(canonical);
        true
    }

    pub fn save(&self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&self.body)?)?;
        fs::rename(&tmp, &self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

/// Rows shown by `/model`: saved profiles, then presets not yet saved.
#[derive(Debug, Clone)]
pub enum ModelRow {
    Saved(Box<ModelProfile>),
    Preset(ModelPreset),
}

impl ModelRow {
    pub fn name(&self) -> &str {
        match self {
            ModelRow::Saved(p) => p.name.as_str(),
            ModelRow::Preset(p) => p.name,
        }
    }

    pub fn model(&self) -> &str {
        match self {
            ModelRow::Saved(p) => p.model.as_str(),
            ModelRow::Preset(p) => p.model,
        }
    }

    pub fn base_url(&self) -> &str {
        match self {
            ModelRow::Saved(p) => p.base_url.as_str(),
            ModelRow::Preset(p) => p.base_url,
        }
    }

    pub fn ready(&self) -> bool {
        match self {
            ModelRow::Saved(p) => p.is_ready(),
            ModelRow::Preset(p) => {
                p.auth_mode.credentials_available() && !p.base_url.is_empty() && !p.model.is_empty()
            }
        }
    }

    pub fn protocol(&self) -> Protocol {
        match self {
            ModelRow::Saved(p) => p.protocol(),
            ModelRow::Preset(p) => p.protocol,
        }
    }

    pub fn auth_mode(&self) -> AuthMode {
        match self {
            ModelRow::Saved(p) => p.auth_mode(),
            ModelRow::Preset(p) => p.auth_mode,
        }
    }

    pub fn context_window(&self) -> u64 {
        match self {
            ModelRow::Saved(p) => p.context_window,
            ModelRow::Preset(p) => p.context_window,
        }
    }
}

pub fn listed_rows(store: &ModelStore) -> Vec<ModelRow> {
    let mut rows: Vec<ModelRow> = store
        .profiles()
        .iter()
        .cloned()
        .map(|profile| ModelRow::Saved(Box::new(profile)))
        .collect();
    for preset in PRESETS {
        if store.get(preset.name).is_none() {
            rows.push(ModelRow::Preset(*preset));
        }
    }
    rows
}

/// Resolve `/model <token>`: 1-based index into [`listed_rows`], or a name.
pub fn resolve_pick(store: &ModelStore, token: &str) -> Option<ModelRow> {
    let rows = listed_rows(store);
    if let Some(row) = rows
        .iter()
        .find(|row| row.name().eq_ignore_ascii_case(token))
    {
        return Some(row.clone());
    }
    if let Ok(n) = token.parse::<usize>()
        && n >= 1
        && n <= rows.len()
    {
        return Some(rows[n - 1].clone());
    }
    rows.into_iter()
        .find(|r| r.name().eq_ignore_ascii_case(token))
}

// ───────────────────────── 线格式（两个后端共用） ─────────────────────────
//
// 转换与"列/存/用"这三件事写在这里，不写两遍：两个后端（进程内 embed 与
// `modu-server`）都要做同样的动作，各写一份就会慢慢长出各自的毛病——同一个理由，
// `modu_protocol::plan_view` 也是因为这个才没写在后端里。

impl From<&ModelProfile> for ModelProfileView {
    fn from(p: &ModelProfile) -> Self {
        Self {
            name: p.name.clone(),
            base_url: p.base_url.clone(),
            api_key: p.api_key.clone(),
            model: p.model.clone(),
            protocol: p.protocol().as_str().to_string(),
            context_window: p.context_window,
            auth_mode: p.auth_mode().as_str().to_string(),
        }
    }
}

impl From<&ModelProfileView> for ModelProfile {
    fn from(v: &ModelProfileView) -> Self {
        let auth_mode = if v.auth_mode.trim().is_empty() {
            AuthMode::ApiKey
        } else {
            AuthMode::parse(&v.auth_mode)
        };
        Self {
            name: v.name.trim().to_string(),
            // 与 `ModelProfile::apply_to` 同一条规矩：末尾斜杠在写盘前就去掉，
            // 否则同一个端点会因为一个斜杠在列表里出现两次。
            base_url: v.base_url.trim().trim_end_matches('/').to_string(),
            // A subscription profile never persists a bearer token in the
            // model store, even if an older/custom client sends one by mistake.
            api_key: if auth_mode == AuthMode::CodexSubscription {
                String::new()
            } else {
                v.api_key.trim().to_string()
            },
            model: v.model.trim().to_string(),
            protocol: if auth_mode == AuthMode::CodexSubscription {
                Protocol::Responses.as_str().to_string()
            } else {
                v.protocol.trim().to_ascii_lowercase()
            },
            context_window: v.context_window,
            auth_mode: auth_mode.as_str().to_string(),
            responses_capabilities: None,
            ..Default::default()
        }
    }
}

/// 前端要的清单：已存的档 + 还没存的预设。
///
/// "现在在用哪个"以**活着的 config** 为准，拿不到时退回到文件里写的 `active`。
///
/// 两者会不一样：环境变量给的端点、进程起来之后又没走过 `/model`……这时文件里那个名字
/// 是"上次用的"，不是"这次在用的"。而 REPL 的 `/model` 列表用的是**或**（`main.rs::
/// print_models`），两边对不上时它会同时标两行——这里不跟它：一行是"现在"，一行是"上次"，
/// 说成两行都在用是错话。
///
/// `current` 传 `None` 表示**读不出来**（会话正忙，拿不到 agent 的 config）：那才轮到
/// 文件说话——不猜，也不装作没有。
pub fn rows_for(store: &ModelStore, current: Option<&Config>) -> Vec<ModelRowView> {
    rows_for_with_codex_models(store, current, &[])
}

/// Same profile list as [`rows_for`], with the account-scoped Codex choices
/// appended when discovery succeeded. Remote rows are transient picker
/// entries; the selected slug is persisted into the normal subscription
/// profile when the user chooses it.
pub fn rows_for_with_codex_models(
    store: &ModelStore,
    current: Option<&Config>,
    remote: &[CodexModel],
) -> Vec<ModelRowView> {
    let live = current.filter(|c| c.is_ready());
    let listed = listed_rows(store);
    let live_active_name = live.and_then(|config| {
        store
            .active()
            .filter(|profile| {
                row_matches_config(&ModelRow::Saved(Box::new((*profile).clone())), config)
            })
            .map(|profile| profile.name.clone())
            .or_else(|| {
                listed
                    .iter()
                    .find(|row| row_matches_config(row, config))
                    .map(|row| row.name().to_string())
            })
    });
    let mut rows: Vec<ModelRowView> = listed
        .iter()
        .map(|row| {
            let url = |u: &str| u.trim_end_matches('/').to_string();
            let active = match live {
                Some(_) => live_active_name
                    .as_deref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(row.name())),
                None => store
                    .active_name()
                    .is_some_and(|n| n.eq_ignore_ascii_case(row.name())),
            };
            ModelRowView {
                name: row.name().to_string(),
                base_url: url(row.base_url()),
                model: row.model().to_string(),
                protocol: row.protocol().as_str().to_string(),
                context_window: row.context_window(),
                auth_mode: row.auth_mode().as_str().to_string(),
                ready: row.ready(),
                saved: matches!(row, ModelRow::Saved(_)),
                active,
            }
        })
        .collect();
    let has_visible_remote = remote.iter().any(|model| {
        model.supported_in_api && model.visibility.trim().eq_ignore_ascii_case("list")
    });
    if has_visible_remote {
        // The unsaved built-in row is only a bootstrap choice. Once the
        // account catalog is available, the remote rows are the complete
        // subscription choices and the stale fixed model would be confusing.
        rows.retain(|row| {
            !(row.auth_mode == AuthMode::CodexSubscription.as_str()
                && row.name.eq_ignore_ascii_case(PRESETS[4].name)
                && !row.saved)
        });
    }
    let ready = AuthMode::CodexSubscription.credentials_available();
    rows.extend(
        remote
            .iter()
            .filter(|model| {
                model.supported_in_api && model.visibility.trim().eq_ignore_ascii_case("list")
            })
            .filter_map(|model| {
                let slug = model.slug.trim();
                if slug.is_empty() || store.get(&codex_remote_name(slug)).is_some() {
                    return None;
                }
                Some(ModelRowView {
                    name: codex_remote_name(slug),
                    base_url: current
                        .filter(|c| c.auth_mode() == AuthMode::CodexSubscription)
                        .map(|c| c.base_url.trim_end_matches('/'))
                        .unwrap_or(PRESETS[4].base_url)
                        .to_string(),
                    model: slug.to_string(),
                    protocol: Protocol::Responses.as_str().to_string(),
                    context_window: nonzero_context_window(model.context_window),
                    auth_mode: AuthMode::CodexSubscription.as_str().to_string(),
                    ready,
                    saved: false,
                    // The saved subscription profile remains the canonical active row;
                    // the remote entries are choices, so the picker never shows two
                    // active stars for the same endpoint.
                    active: false,
                })
            }),
    );
    rows
}

fn row_matches_config(row: &ModelRow, config: &Config) -> bool {
    config.base_url.trim_end_matches('/') == row.base_url().trim_end_matches('/')
        && config.model == row.model()
        && config.protocol == row.protocol()
        && config.auth_mode() == row.auth_mode()
}

fn nonzero_context_window(window: u64) -> u64 {
    if window == 0 {
        default_window()
    } else {
        window
    }
}

pub fn codex_remote_name(slug: &str) -> String {
    format!("{CODEX_REMOTE_PREFIX}{}", slug.trim())
}

/// 只删除已保存的具名档案；预设、序号和远端目录不是删除目标。
/// 调用方必须持有写锁，并提供所有活会话的配置（即使尚未配置密钥）。
pub fn delete_saved(
    store: &mut ModelStore,
    live: &[&Config],
    name: &str,
) -> Result<String, String> {
    let profile = store
        .get(name.trim())
        .cloned()
        .ok_or_else(|| format!("no saved model called `{name}`"))?;
    if store
        .active_name()
        .is_some_and(|active| active.eq_ignore_ascii_case(&profile.name))
        || live
            .iter()
            .any(|config| row_matches_config(&ModelRow::Saved(Box::new(profile.clone())), config))
    {
        return Err(format!(
            "`{}` is active — switch to another model before deleting it",
            profile.name
        ));
    }
    let index = store
        .body
        .profiles
        .iter()
        .position(|p| p.name == profile.name)
        .unwrap();
    store.body.profiles.remove(index);
    if let Err(error) = store.save() {
        store.body.profiles.insert(index, profile);
        return Err(format!(
            "could not write {}: {error}",
            store.path().display()
        ));
    }
    Ok(profile.name)
}

/// 存一个档并**立刻拿它开跑**：写盘 + 把 endpoint 换到活着的 agent 上。
///
/// 与 REPL 的 `/model setup` 末尾那段同义。没 key 的档也照样存、照样切——这是既有
/// 行为（REPL 里选中一个没 key 的预设会打印 "still needs an API key"），提示由前端说。
pub fn save_and_use(
    store: &mut ModelStore,
    agent: &mut Agent,
    view: &ModelProfileView,
) -> Result<ModelRowView, String> {
    let mut profile = ModelProfile::from(view);
    if profile.name.is_empty() {
        return Err("a profile needs a name".into());
    }
    if profile.base_url.is_empty() || profile.model.is_empty() {
        return Err(format!(
            "`{}` needs both a base URL and a model id",
            profile.name
        ));
    }
    if let Some(saved) = store.get(&profile.name)
        && saved.model == profile.model
        && saved.protocol() == profile.protocol()
        && saved.auth_mode() == profile.auth_mode()
        && saved.base_url.trim_end_matches('/') == profile.base_url.trim_end_matches('/')
    {
        profile.responses_capabilities = saved.responses_capabilities.clone();
    }
    // 空 key = **保留同名档里已经存着的那把**，不是把它清掉。
    //
    // 必须对本次写锁内读取的真实 store 校验，不能相信前端可能过期的清单。
    // 空 key 不授权把已有凭据迁移到另一个 origin，也不授权切换认证来源。
    if profile.auth_mode() == AuthMode::ApiKey
        && profile.api_key.is_empty()
        && let Some(saved) = store.get(&profile.name)
    {
        let origin = |base: &str| {
            url::Url::parse(base)
                .ok()
                .filter(|url| matches!(url.scheme(), "https" | "http") && url.host().is_some())
                .map(|url| url.origin())
        };
        let saved_origin = origin(&saved.base_url);
        if saved.auth_mode() != AuthMode::ApiKey
            || saved_origin.is_none()
            || saved_origin != origin(&profile.base_url)
        {
            return Err("saved credential cannot be reused after changing authentication or endpoint origin; enter an explicit API key".into());
        }
        profile.api_key = saved.api_key.clone();
    }
    store.upsert(profile.clone());
    store
        .save()
        .map_err(|e| format!("could not write {}: {e}", store.path().display()))?;
    switch_to(store, agent, profile)
}

/// 用已经存着的档：名字，或它在清单里的 1 起序号。
///
/// 预设（还没存过的）也走这条：拿它的默认值建一个档、存下来、切过去——与 REPL 里
/// 选中一个预设的行为一致。
pub fn use_saved(
    store: &mut ModelStore,
    agent: &mut Agent,
    token: &str,
) -> Result<ModelRowView, String> {
    let row = resolve_pick(store, token)
        .ok_or_else(|| format!("no model called `{token}` — `/model` lists the names"))?;
    let profile = match row {
        ModelRow::Saved(p) => *p,
        ModelRow::Preset(p) => p.to_profile(""),
    };
    store.upsert(profile.clone());
    store.set_active(&profile.name);
    store
        .save()
        .map_err(|e| format!("could not write {}: {e}", store.path().display()))?;
    switch_to(store, agent, profile)
}

/// 按本地名字优先解析；远程选择只使用调用方提供的目录，不进行网络发现。
pub fn use_model_with_codex(
    store: &mut ModelStore,
    agent: &mut Agent,
    token: &str,
    remote: &[CodexModel],
) -> Result<ModelRowView, String> {
    let token = token.trim();
    if listed_rows(store)
        .iter()
        .any(|row| row.name().eq_ignore_ascii_case(token))
    {
        return use_saved(store, agent, token);
    }
    let resolved = if let Ok(index) = token.parse::<usize>() {
        let rows = rows_for_with_codex_models(store, Some(agent.config()), remote);
        index
            .checked_sub(1)
            .and_then(|index| rows.get(index))
            .map(|row| row.name.clone())
    } else {
        Some(token.to_string())
    };
    let token = resolved.as_deref().unwrap_or(token);
    if listed_rows(store)
        .iter()
        .any(|row| row.name().eq_ignore_ascii_case(token))
    {
        return use_saved(store, agent, token);
    }
    if let Some(model) = remote.iter().find(|model| {
        model.supported_in_api
            && model.visibility.trim().eq_ignore_ascii_case("list")
            && (codex_remote_name(&model.slug).eq_ignore_ascii_case(token)
                || model.slug.eq_ignore_ascii_case(token))
    }) {
        return use_codex_model(store, agent, model);
    }
    if token.starts_with(CODEX_REMOTE_PREFIX) || token.starts_with("gpt-") {
        return Err(format!(
            "`{token}` is not in the cached Codex catalog; open `/model` to refresh after signing in, then select it again"
        ));
    }
    use_saved(store, agent, token)
}

// 目录来源与实际切换目标必须选择同一个订阅档，避免跨端点套用能力信息。
fn saved_subscription(store: &ModelStore) -> Option<&ModelProfile> {
    store
        .active()
        .filter(|profile| profile.auth_mode() == AuthMode::CodexSubscription)
        .or_else(|| {
            store
                .profiles()
                .iter()
                .find(|profile| profile.auth_mode() == AuthMode::CodexSubscription)
        })
}

fn use_codex_model(
    store: &mut ModelStore,
    agent: &mut Agent,
    model: &CodexModel,
) -> Result<ModelRowView, String> {
    let current = agent.config();
    let saved = saved_subscription(store);
    let name = saved
        .map(|profile| profile.name.clone())
        .unwrap_or_else(|| PRESETS[4].name.to_string());
    let base_url = if current.auth_mode() == AuthMode::CodexSubscription
        && !current.base_url.trim().is_empty()
    {
        current.base_url.trim_end_matches('/').to_string()
    } else {
        saved
            .map(|profile| profile.base_url.trim_end_matches('/'))
            .filter(|url| !url.is_empty())
            .unwrap_or(PRESETS[4].base_url)
            .to_string()
    };
    let profile = ModelProfile {
        name,
        base_url,
        api_key: String::new(),
        model: model.slug.trim().to_string(),
        protocol: Protocol::Responses.as_str().to_string(),
        context_window: nonzero_context_window(model.context_window),
        auth_mode: AuthMode::CodexSubscription.as_str().to_string(),
        responses_capabilities: Some(model.into()),
        ..Default::default()
    };
    store.upsert(profile.clone());
    store
        .save()
        .map_err(|error| format!("could not write {}: {error}", store.path().display()))?;
    switch_to_with_codex(store, agent, profile, std::slice::from_ref(model))
}

/// 把档套到活着的 agent 上，并回报"现在在用哪个"。
///
/// 换端点不动**会话**：正在进行的那段对话原样继续，只是后面的请求发到新家去——REPL
/// 一直是这个语义（`/model setup` 之后接着聊，不重开会话）。
fn switch_to(
    store: &ModelStore,
    agent: &mut Agent,
    profile: ModelProfile,
) -> Result<ModelRowView, String> {
    switch_to_with_codex(store, agent, profile, &[])
}

fn switch_to_with_codex(
    store: &ModelStore,
    agent: &mut Agent,
    profile: ModelProfile,
    remote: &[CodexModel],
) -> Result<ModelRowView, String> {
    agent
        .apply_endpoint(profile.apply_to(agent.config()))
        .map_err(|e| format!("could not switch to `{}`: {e}", profile.name))?;
    rows_for_with_codex_models(store, Some(agent.config()), remote)
        .into_iter()
        .find(|r| r.name.eq_ignore_ascii_case(&profile.name))
        .ok_or_else(|| {
            format!(
                "`{}` was saved but did not come back in the list",
                profile.name
            )
        })
}

/// Build wire-format views of all saved subscription pools, attaching live
/// runtime route statuses for whichever pool is currently active on `active_router`.
pub fn groups_for(
    store: &ModelStore,
    active_router: Option<&FailoverRouter>,
) -> Vec<ModelGroupView> {
    store
        .groups()
        .iter()
        .map(|g| group_view(store, g, active_router))
        .collect()
}

pub fn group_view(
    store: &ModelStore,
    group: &ModelGroup,
    active_router: Option<&FailoverRouter>,
) -> ModelGroupView {
    let is_active = active_router.is_some_and(|r| r.group_name().eq_ignore_ascii_case(&group.name));
    let ready_count = store.resolve_group_routes(group).len();
    let (switches, runtime_routes) = if let Some(router) = active_router.filter(|_| is_active) {
        (router.switches(), router.route_statuses())
    } else {
        let static_routes = group
            .routes
            .iter()
            .map(|r| match store.get(&r.profile) {
                Some(p) => {
                    let resolved = ResolvedRoute::from_profile(p.clone(), r.model.as_deref());
                    let ready = resolved.profile.is_ready();
                    GroupRouteStatusView {
                        label: resolved.label,
                        profile: resolved.profile_name,
                        model: resolved.profile.model,
                        base_url: resolved.profile.base_url,
                        ready,
                        active: false,
                        cooldown_remaining_secs: 0,
                        last_reason: None,
                    }
                }
                None => GroupRouteStatusView {
                    label: match &r.model {
                        Some(m) => format!("{}@{m}", r.profile),
                        None => r.profile.clone(),
                    },
                    profile: r.profile.clone(),
                    model: r
                        .model
                        .clone()
                        .unwrap_or_else(|| "(missing profile)".into()),
                    base_url: String::new(),
                    ready: false,
                    active: false,
                    cooldown_remaining_secs: 0,
                    last_reason: Some("profile not found".into()),
                },
            })
            .collect();
        (0, static_routes)
    };
    ModelGroupView {
        name: group.name.clone(),
        routes: group.routes.iter().map(GroupRouteView::from).collect(),
        cooldown_secs: group.cooldown_secs,
        strategy: group.strategy.as_str().to_string(),
        active: is_active,
        ready_count,
        total_count: group.routes.len(),
        switches,
        runtime_routes,
    }
}

/// Validate and save a subscription pool, optionally activating it on `agent`.
pub fn save_group(
    store: &mut ModelStore,
    agent: &mut Agent,
    group: ModelGroup,
    activate: bool,
) -> Result<(ModelGroupView, Option<ModelRowView>), String> {
    if store.get(&group.name).is_some() {
        return Err(format!(
            "`{}` is already used by a saved model profile — pick a distinct pool name",
            group.name
        ));
    }
    let unknown: Vec<&str> = group
        .routes
        .iter()
        .filter(|r| store.get(&r.profile).is_none())
        .map(|r| r.profile.as_str())
        .collect();
    if !unknown.is_empty() {
        return Err(format!(
            "unknown profile(s) in pool `{}`: {} — save them with `/model setup` first",
            group.name,
            unknown.join(", ")
        ));
    }
    let name = group.name.clone();
    store.upsert_group(group, activate);
    store
        .save()
        .map_err(|e| format!("could not write {}: {e}", store.path().display()))?;
    let saved = store.get_group(&name).cloned().unwrap();
    let row = if activate {
        Some(activate_group_on_agent(store, agent, &saved)?)
    } else {
        None
    };
    let view = group_view(store, &saved, agent.failover_router());
    Ok((view, row))
}

/// Activate an existing saved subscription pool on `agent` and persist it as `active`.
pub fn use_group(
    store: &mut ModelStore,
    agent: &mut Agent,
    name: &str,
) -> Result<ModelRowView, String> {
    use_group_with_shared_router(store, agent, name, None).map(|(row, _)| row)
}

/// Activate a subscription pool while reusing an existing daemon-shared
/// [`FailoverRouter`] when available so cooldowns and rotations are shared
/// across concurrent sessions.
pub fn use_group_with_shared_router(
    store: &mut ModelStore,
    agent: &mut Agent,
    name: &str,
    shared_router: Option<Arc<crate::failover::FailoverRouter>>,
) -> Result<(ModelRowView, Arc<crate::failover::FailoverRouter>), String> {
    let group = store
        .get_group(name.trim())
        .cloned()
        .ok_or_else(|| format!("no subscription pool called `{name}` — `/pool` lists them"))?;
    let (row, router) = activate_group_on_agent_with_router(store, agent, &group, shared_router)?;
    store.set_active_group(&group.name);
    store
        .save()
        .map_err(|e| format!("could not write {}: {e}", store.path().display()))?;
    Ok((row, router))
}

fn activate_group_on_agent(
    store: &ModelStore,
    agent: &mut Agent,
    group: &ModelGroup,
) -> Result<ModelRowView, String> {
    activate_group_on_agent_with_router(store, agent, group, None).map(|(row, _)| row)
}

fn activate_group_on_agent_with_router(
    store: &ModelStore,
    agent: &mut Agent,
    group: &ModelGroup,
    shared_router: Option<Arc<crate::failover::FailoverRouter>>,
) -> Result<(ModelRowView, Arc<crate::failover::FailoverRouter>), String> {
    let router = match shared_router {
        Some(existing) => existing,
        None => store.build_router(group)?,
    };
    agent
        .apply_failover_group(Arc::clone(&router))
        .map_err(|e| format!("could not activate pool `{}`: {e}", group.name))?;
    let (_, active_route) = router.current_route();
    Ok((
        ModelRowView {
            name: format!("{} → {}", group.name, active_route.label),
            base_url: active_route
                .profile
                .base_url
                .trim_end_matches('/')
                .to_string(),
            model: active_route.profile.model.clone(),
            protocol: active_route.profile.protocol().as_str().to_string(),
            context_window: active_route.profile.context_window,
            auth_mode: active_route.profile.auth_mode().as_str().to_string(),
            ready: active_route.profile.is_ready(),
            saved: true,
            active: true,
        },
        router,
    ))
}

/// Delete a saved subscription pool. Active pools must be deactivated first.
pub fn delete_saved_group(
    store: &mut ModelStore,
    active_group_names: &[Option<&str>],
    name: &str,
) -> Result<String, String> {
    let group = store
        .get_group(name.trim())
        .cloned()
        .ok_or_else(|| format!("no subscription pool called `{name}`"))?;
    if active_group_names
        .iter()
        .flatten()
        .any(|active| active.eq_ignore_ascii_case(&group.name))
    {
        return Err(format!(
            "`{}` is active in a session — switch `/model` before deleting it",
            group.name
        ));
    }
    let removed = store.delete_group(&group.name).unwrap();
    if let Err(error) = store.save() {
        store.body.groups.push(removed);
        return Err(format!(
            "could not write {}: {error}",
            store.path().display()
        ));
    }
    Ok(group.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(tag: &str) -> ModelStore {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "modu-models-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_file(&p);
        ModelStore::open(&p)
    }

    fn catalog_model(slug: &str) -> CodexModel {
        serde_json::from_value(serde_json::json!({
            "slug": slug, "visibility": "list", "supported_in_api": true,
            "context_window": 272000, "prefer_websockets": true
        }))
        .unwrap()
    }

    #[test]
    fn catalog_latency_saved_names_win_over_remote_slugs_and_indices() {
        for name in ["gpt-custom", "codex:gpt-custom", "2"] {
            let mut store = tmp_store(name);
            let mut profile = PRESETS[2].to_profile("fake-key");
            profile.name = name.into();
            profile.base_url = "http://127.0.0.1:1".into();
            store.upsert(profile.clone());
            let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
            let row =
                use_model_with_codex(&mut store, &mut agent, name, &[catalog_model("gpt-custom")])
                    .unwrap();
            assert_eq!(row.name, name);
            assert_eq!(agent.config().auth_mode(), AuthMode::ApiKey);
            assert_eq!(agent.config().base_url, profile.base_url);
        }
    }

    #[test]
    fn catalog_latency_cold_selection_is_actionable() {
        let mut store = tmp_store("cold-catalog");
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let error =
            use_model_with_codex(&mut store, &mut agent, "codex:gpt-unknown", &[]).unwrap_err();
        assert!(
            error.contains("catalog") && error.contains("/model"),
            "{error}"
        );
        assert!(!store.path().exists());
    }

    #[test]
    fn catalog_latency_scope_includes_endpoint_account_token_and_provider() {
        let config = PRESETS[4]
            .to_profile("")
            .apply_to(&Config::from_lookup(|_| None).unwrap());
        let credentials = modu_provider::CodexCredentials {
            access_token: "fake-one".into(),
            account_id: Some("account-one".into()),
        };
        let scope = catalog_scope(&config, &credentials);
        let catalog = CodexCatalog::default();
        let now = Instant::now();
        let refresh = catalog.reserve(scope, config.clone(), now).unwrap();
        refresh
            .finish(Ok(vec![catalog_model("gpt-fixture")]), now)
            .unwrap();
        drop(refresh);
        assert_eq!(catalog.cached_scope(scope, now).len(), 1);
        let mut changed = config.clone();
        changed.base_url = "http://127.0.0.1:1".into();
        let mut other_account = credentials.clone();
        other_account.account_id = Some("account-two".into());
        let mut other_token = credentials.clone();
        other_token.access_token = "fake-two".into();
        let mut other_provider = config.clone();
        other_provider.auth_mode = AuthMode::ApiKey;
        other_provider.protocol = Protocol::OpenAi;
        for other in [
            catalog_scope(&changed, &credentials),
            catalog_scope(&config, &other_account),
            catalog_scope(&config, &other_token),
            catalog_scope(&other_provider, &credentials),
        ] {
            assert_ne!(scope, other);
            assert!(catalog.cached_scope(other, now).is_empty());
        }
        assert!(catalog.cached(Some(&other_provider)).is_empty());
        assert!(catalog.cached(None).is_empty());
    }

    #[test]
    fn catalog_latency_failure_retains_good_rows_but_expiration_is_bounded() {
        let config = Config::from_lookup(|_| None).unwrap();
        let catalog = CodexCatalog::default();
        let now = Instant::now();
        let refresh = catalog.reserve([1; 32], config.clone(), now).unwrap();
        assert!(
            catalog
                .reserve([1; 32], config.clone(), now + CATALOG_FRESH)
                .is_none()
        );
        refresh
            .finish(Ok(vec![catalog_model("gpt-fixture")]), now)
            .unwrap();
        drop(refresh);
        assert!(
            catalog
                .reserve([1; 32], config.clone(), now + CATALOG_RETRY)
                .is_none()
        );
        let refresh = catalog
            .reserve([1; 32], config.clone(), now + CATALOG_FRESH)
            .unwrap();
        assert!(
            refresh
                .finish(Err("synthetic offline".into()), now + CATALOG_FRESH)
                .is_err()
        );
        drop(refresh);
        assert_eq!(catalog.cached_scope([1; 32], now + CATALOG_FRESH).len(), 1);
        assert!(
            catalog
                .reserve([1; 32], config.clone(), now + CATALOG_FRESH)
                .is_none()
        );
        assert!(
            catalog
                .cached_scope([1; 32], now + CATALOG_RETAIN)
                .is_empty()
        );
        let refresh = catalog.reserve([2; 32], config.clone(), now).unwrap();
        assert!(
            refresh
                .finish(Err("synthetic cold failure".into()), now)
                .is_err()
        );
        drop(refresh);
        assert!(catalog.cached_scope([2; 32], now).is_empty());
        assert!(catalog.reserve([2; 32], config.clone(), now).is_none());
        let cancelled = catalog
            .reserve([2; 32], config.clone(), now + CATALOG_RETRY)
            .unwrap();
        drop(cancelled);
        assert!(
            catalog
                .reserve([2; 32], config, now + CATALOG_RETRY * 2)
                .is_some()
        );
    }

    #[test]
    fn catalog_latency_hidden_and_zero_index_are_not_selectable() {
        let mut store = tmp_store("hidden-catalog");
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let mut hidden = catalog_model("gpt-hidden");
        hidden.visibility = "hide".into();
        assert!(
            use_model_with_codex(&mut store, &mut agent, "codex:gpt-hidden", &[hidden]).is_err()
        );
        assert!(use_model_with_codex(&mut store, &mut agent, "0", &[]).is_err());
        assert!(!store.path().exists());
    }

    #[test]
    fn legacy_profiles_load_without_capabilities_and_verbosity_is_validated() {
        let legacy = r#"{"name":"old","base_url":"https://example.com","api_key":"","model":"m","protocol":"responses"}"#;
        let mut profile: ModelProfile = serde_json::from_str(legacy).unwrap();
        assert!(profile.responses_capabilities.is_none());
        assert!(
            !serde_json::to_string(&profile)
                .unwrap()
                .contains("responses_capabilities")
        );
        profile.responses_capabilities = Some(ResponsesCapabilities {
            prefer_websockets: true,
            support_verbosity: true,
            default_verbosity: Some("low".into()),
            supports_parallel_tool_calls: true,
        });
        let base = Config::from_lookup(|_| None).unwrap();
        assert_eq!(
            profile.apply_to(&base).responses_verbosity.as_deref(),
            Some("low")
        );
        profile
            .responses_capabilities
            .as_mut()
            .unwrap()
            .default_verbosity = Some("invalid".into());
        assert_eq!(profile.apply_to(&base).responses_verbosity, None);
        let restored: ModelProfile =
            serde_json::from_str(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(restored, profile);
    }

    #[test]
    fn native_async_capability_recomputes_when_switching_model_profiles() {
        let mut gpt = PRESETS[4].to_profile("");
        gpt.model = "gpt-6-astra".into();
        let selected = gpt.apply_to(&Config::from_lookup(|_| None).unwrap());
        assert!(selected.responses_async_enabled());
        let domestic = PRESETS[0].to_profile("").apply_to(&selected);
        assert!(!domestic.responses_async_enabled());
        assert!(!domestic.responses_steering_enabled());
        let mut disabled = selected;
        disabled.responses_async_mode = crate::config::NativeAsyncMode::Off;
        assert!(!gpt.apply_to(&disabled).responses_async_enabled());
    }

    #[test]
    fn model_switch_resets_derived_capabilities_but_preserves_explicit_overrides() {
        let mut catalog = PRESETS[4].to_profile("");
        catalog.responses_capabilities = Some(ResponsesCapabilities {
            prefer_websockets: true,
            support_verbosity: true,
            default_verbosity: Some("low".into()),
            supports_parallel_tool_calls: false,
        });
        let base = Config::from_lookup(|_| None).unwrap();
        let selected = catalog.apply_to(&base);
        assert_eq!(
            selected.responses_transport,
            modu_provider::ResponsesTransport::WebSocket
        );
        assert_eq!(selected.responses_verbosity.as_deref(), Some("low"));
        assert!(!selected.responses_parallel_tool_calls);
        let legacy = PRESETS[4].to_profile("").apply_to(&selected);
        assert_eq!(
            legacy.responses_transport,
            modu_provider::ResponsesTransport::Sse
        );
        assert_eq!(legacy.responses_verbosity, None);
        assert!(legacy.responses_parallel_tool_calls);

        let mut explicit = base;
        explicit.responses_transport_override = Some(modu_provider::ResponsesTransport::Sse);
        explicit.responses_verbosity_override = Some("high".into());
        explicit.responses_parallel_override = Some(true);
        let selected = catalog.apply_to(&explicit);
        assert_eq!(
            selected.responses_transport,
            modu_provider::ResponsesTransport::Sse
        );
        assert_eq!(selected.responses_verbosity.as_deref(), Some("high"));
        assert!(selected.responses_parallel_tool_calls);
        catalog
            .responses_capabilities
            .as_mut()
            .unwrap()
            .support_verbosity = false;
        assert_eq!(catalog.apply_to(&explicit).responses_verbosity, None);
    }

    #[test]
    fn deletion_is_saved_only_persistent_and_protects_active_profiles() {
        let mut s = tmp_store("delete");
        s.upsert(PRESETS[0].to_profile("secret"));
        s.upsert(PRESETS[2].to_profile("other"));
        s.save().unwrap();
        let before = fs::read(s.path()).unwrap();
        for name in ["", "1", "missing", PRESETS[1].name, PRESETS[2].name] {
            assert!(delete_saved(&mut s, &[], name).is_err());
            assert_eq!(fs::read(s.path()).unwrap(), before);
        }
        let live = PRESETS[0]
            .to_profile("")
            .apply_to(&Config::from_lookup(|_| None).unwrap());
        assert!(delete_saved(&mut s, &[&live], PRESETS[0].name).is_err());
        assert_eq!(fs::read(s.path()).unwrap(), before);
        assert_eq!(delete_saved(&mut s, &[], "DEEPSEEK").unwrap(), "deepseek");
        let reopened = ModelStore::open(s.path());
        assert!(reopened.get("deepseek").is_none());
        assert_eq!(reopened.active_name(), Some(PRESETS[2].name));
        assert_eq!(reopened.active().unwrap().api_key, "other");
        assert!(
            rows_for(&reopened, None)
                .iter()
                .any(|r| r.name == "deepseek" && !r.saved)
        );
    }

    #[test]
    fn deletion_write_failure_keeps_the_in_memory_profile() {
        let mut s = tmp_store("delete-failure");
        s.upsert(PRESETS[0].to_profile("secret"));
        s.upsert(PRESETS[2].to_profile("other"));
        // 目标是目录，rename 必须失败；不得在内存里假装删除成功。
        fs::create_dir_all(s.path()).unwrap();
        assert!(
            delete_saved(&mut s, &[], "deepseek")
                .unwrap_err()
                .contains("could not write")
        );
        assert!(s.get("deepseek").is_some());
    }

    #[test]
    fn empty_env_is_unready_and_startup_does_not_fail() {
        let c = Config::from_lookup(|_| None).unwrap();
        assert!(!c.is_ready());
    }

    #[test]
    fn a_profile_round_trips_and_becomes_active() {
        let mut s = tmp_store("roundtrip");
        s.upsert(PRESETS[0].to_profile("placeholder-test"));
        s.save().unwrap();
        let again = ModelStore::open(s.path());
        assert_eq!(again.active_name(), Some("deepseek"));
        assert_eq!(again.active().unwrap().api_key, "placeholder-test");
        assert!(again.active().unwrap().is_ready());
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn listed_rows_put_saved_profiles_ahead_of_unsaved_presets() {
        let mut s = tmp_store("list");
        s.upsert(PRESETS[0].to_profile("sk"));
        let rows = listed_rows(&s);
        assert_eq!(rows[0].name(), "deepseek");
        assert!(rows[0].ready());
        assert!(rows.iter().any(|r| r.name() == "openai" && !r.ready()));
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn opencode_go_deepseek_v41_flash_is_a_selectable_preset() {
        let store = tmp_store("opencode-go-preset");
        let row = resolve_pick(&store, "opencode-go-v4.1-flash").expect("OpenCode Go preset");
        assert_eq!(row.model(), "deepseek-v4.1-flash");
        assert_eq!(row.base_url(), "https://opencode.ai/zen/go/v1");
        assert_eq!(row.protocol(), Protocol::OpenAi);
        assert_eq!(row.context_window(), 1_000_000);
        assert!(
            !row.ready(),
            "a preset without a key still needs credentials"
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn resolve_pick_accepts_index_and_name() {
        let s = tmp_store("pick");
        let by_name = resolve_pick(&s, "deepseek").unwrap();
        assert_eq!(by_name.name(), "deepseek");
        let by_idx = resolve_pick(&s, "1").unwrap();
        assert_eq!(by_idx.name(), "deepseek");
        assert!(resolve_pick(&s, "nope").is_none());
        let _ = fs::remove_file(s.path());
    }

    /// 一个不会真的发请求的 agent（base_url 指向一个没人听的端口）。
    fn test_agent(config: &Config) -> Agent {
        Agent::new(config.clone(), std::env::temp_dir()).expect("agent construction does not fail")
    }

    #[test]
    fn rows_carry_both_the_file_and_the_live_endpoint() {
        let mut s = tmp_store("rows");
        s.upsert(PRESETS[0].to_profile("placeholder-live"));
        // 当前 config 说的是另一个档：列表要标的是**现在在用的那个**，不是文件里
        // `active` 写的那个——两行都标成"在用"是错话。
        let live = PRESETS[2].to_profile("placeholder-other");
        let rows = rows_for(
            &s,
            Some(&live.apply_to(&Config::from_lookup(|_| None).unwrap())),
        );
        let by = |n: &str| rows.iter().find(|r| r.name == n).cloned().expect("row");
        assert!(by("deepseek").saved && by("deepseek").ready);
        assert!(
            by("anthropic").active,
            "the endpoint in use must be the one marked"
        );
        assert!(
            !by("deepseek").active,
            "the file's `active` is 'last time', not 'right now'"
        );
        // 读不出来的时候（会话正忙）才轮到文件说话，而且此时也**只**标一行。
        let blind = rows_for(&s, None);
        assert!(blind.iter().filter(|r| r.active).count() == 1);
        assert!(blind.iter().any(|r| r.name == "deepseek" && r.active));
        // 预设也在清单里，但标着还没存过、没 key。
        let openai = by("openai");
        assert!(!openai.saved && !openai.ready);
        assert_eq!(openai.protocol, "openai");
        // 一条 0600 的一致性：表里的档与文件里的同一个端点写法（末尾斜杠不算差异）。
        assert_eq!(
            by("deepseek").base_url,
            PRESETS[0].base_url.trim_end_matches('/')
        );
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn saving_a_profile_writes_it_and_switches_the_live_endpoint() {
        let mut s = tmp_store("save");
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let view = ModelProfileView {
            name: "work".into(),
            base_url: "https://api.deepseek.com/anthropic/".into(),
            api_key: "placeholder-work".into(),
            model: "deepseek-flash".into(),
            protocol: "anthropic".into(),
            context_window: 670_000,
            auth_mode: "api_key".into(),
        };
        let row = save_and_use(&mut s, &mut agent, &view).expect("save");
        assert!(row.saved && row.ready && row.active);
        assert_eq!(
            row.base_url, "https://api.deepseek.com/anthropic",
            "trailing slash is normalised"
        );

        // 真的落到 agent 上了：端点、密钥、模型、窗口、协议一起换。
        let c = agent.config();
        assert_eq!(c.api_key, "placeholder-work");
        assert_eq!(c.model, "deepseek-flash");
        assert_eq!(c.base_url, "https://api.deepseek.com/anthropic");
        assert_eq!(c.context_window, 670_000);
        assert_eq!(c.protocol, Protocol::Anthropic);
        // 压缩判据读的是**会话**里的窗口，不是 config 里的：只改 config 的话，界面按新窗口
        // 画水线、压缩还按旧窗口算。切端点必须把这一样也带过去。
        assert_eq!(agent.session().window(), 670_000);

        // 真的落盘了，且是 0600：那份文件里有 key。
        let again = ModelStore::open(s.path());
        assert_eq!(again.active_name(), Some("work"));
        assert_eq!(again.active().unwrap().api_key, "placeholder-work");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(s.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "models.json holds a key");
        }
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn codex_subscription_profiles_never_persist_or_send_an_api_key() {
        let mut s = tmp_store("codex-subscription");
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let view = ModelProfileView {
            name: "codex".into(),
            base_url: "https://chatgpt.com/backend-api/codex".into(),
            api_key: "accidental-bearer-token".into(),
            model: "gpt-5.3-codex".into(),
            protocol: "openai".into(),
            context_window: 200_000,
            auth_mode: "codex_subscription".into(),
        };
        let row = save_and_use(&mut s, &mut agent, &view).expect("save");
        assert_eq!(row.auth_mode, "codex_subscription");
        assert_eq!(agent.config().auth_mode(), AuthMode::CodexSubscription);
        assert_eq!(agent.config().protocol, Protocol::Responses);
        assert!(agent.config().api_key.is_empty());
        let saved = ModelStore::open(s.path())
            .get("codex")
            .cloned()
            .expect("saved profile");
        assert!(
            saved.api_key.is_empty(),
            "subscription bearer tokens never enter models.json"
        );
        assert_eq!(saved.auth_mode(), AuthMode::CodexSubscription);
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn discovered_codex_models_are_rows_and_switching_one_updates_the_subscription_profile() {
        let mut s = tmp_store("codex-remote-models");
        s.upsert(PRESETS[4].to_profile(""));
        s.save().unwrap();
        let base = PRESETS[4]
            .to_profile("")
            .apply_to(&Config::from_lookup(|_| None).unwrap());
        let mut agent = test_agent(&base);
        let remote = vec![
            modu_provider::CodexModel {
                slug: "gpt-5.6-sol".into(),
                display_name: "GPT-5.6-Sol".into(),
                description: "workhorse".into(),
                visibility: "list".into(),
                supported_in_api: true,
                priority: 1,
                context_window: 272_000,
                max_context_window: 872_000,
                prefer_websockets: true,
                support_verbosity: false,
                default_verbosity: Some("low".into()),
                supports_parallel_tool_calls: false,
            },
            modu_provider::CodexModel {
                slug: "gpt-internal".into(),
                display_name: "internal".into(),
                description: String::new(),
                visibility: "hide".into(),
                supported_in_api: true,
                priority: 2,
                context_window: 272_000,
                max_context_window: 872_000,
                prefer_websockets: true,
                support_verbosity: false,
                default_verbosity: Some("low".into()),
                supports_parallel_tool_calls: false,
            },
        ];

        let rows = rows_for_with_codex_models(&s, Some(agent.config()), &remote);
        let sol = rows
            .iter()
            .find(|row| row.name == "codex:gpt-5.6-sol")
            .expect("remote row");
        assert_eq!(sol.model, "gpt-5.6-sol");
        assert_eq!(sol.context_window, 272_000);
        assert!(
            !rows.iter().any(|row| row.model == "gpt-internal"),
            "hidden models are not user choices"
        );

        let selected = use_model_with_codex(&mut s, &mut agent, "codex:gpt-5.6-sol", &remote)
            .expect("select remote model");
        assert_eq!(agent.config().model, "gpt-5.6-sol");
        assert_eq!(agent.config().context_window, 272_000);
        assert_eq!(selected.model, "gpt-5.6-sol");
        assert_eq!(
            agent.config().responses_transport,
            modu_provider::ResponsesTransport::WebSocket
        );
        assert_eq!(
            agent.config().responses_verbosity,
            None,
            "unsupported verbosity must be omitted"
        );
        assert!(!agent.config().responses_parallel_tool_calls);
        let saved = ModelStore::open(s.path())
            .active()
            .cloned()
            .expect("active subscription profile");
        assert_eq!(saved.auth_mode(), AuthMode::CodexSubscription);
        assert_eq!(saved.model, "gpt-5.6-sol");
        assert!(saved.api_key.is_empty());
        let restored = saved.apply_to(&Config::from_lookup(|_| None).unwrap());
        assert_eq!(
            restored.responses_transport,
            modu_provider::ResponsesTransport::WebSocket
        );
        assert!(!restored.responses_parallel_tool_calls);
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn a_profile_without_a_key_is_saved_and_switched_but_not_ready() {
        // REPL 一直是这样（"selected X — still needs an API key"）：存下来、切过去，
        // 但列表里明说还没 key，别假装它可用。
        let mut s = tmp_store("nokey");
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let view = ModelProfileView {
            name: "later".into(),
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4.1".into(),
            protocol: "openai".into(),
            context_window: 128_000,
            auth_mode: "api_key".into(),
        };
        let row = save_and_use(&mut s, &mut agent, &view).expect("save");
        assert!(row.saved && !row.ready, "no key means not ready");
        assert_eq!(agent.config().protocol, Protocol::OpenAi);
        assert!(ModelStore::open(s.path()).get("later").is_some());
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn an_empty_key_keeps_the_saved_one_instead_of_wiping_it() {
        // 前端拿不到密钥，所以它编辑一个已存在的档时交回来的 key 永远是空——如果这里
        // 照直写，"改个 URL"就会变成"密钥没了"，下一次请求 401，而用户什么都没做错。
        let mut s = tmp_store("keepkey");
        s.upsert(PRESETS[0].to_profile("placeholder-original"));
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let view = ModelProfileView {
            name: "deepseek".into(),
            base_url: "https://api.deepseek.com/anthropic".into(),
            api_key: String::new(),
            model: "deepseek-flash".into(),
            protocol: "anthropic".into(),
            context_window: 670_000,
            auth_mode: "api_key".into(),
        };
        let row = save_and_use(&mut s, &mut agent, &view).expect("save");
        assert!(row.ready, "kept the key, so it is still ready");
        assert_eq!(agent.config().api_key, "placeholder-original");
        assert_eq!(
            ModelStore::open(s.path()).get("deepseek").unwrap().api_key,
            "placeholder-original"
        );
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn empty_key_rejects_changed_origin_without_mutating_store_or_agent() {
        let mut store = tmp_store("key-origin");
        store.upsert(PRESETS[0].to_profile("fake-original-key"));
        store.save().unwrap();
        let original_disk = fs::read(store.path()).unwrap();
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let original_endpoint = agent.config().base_url.clone();
        for endpoint in [
            "https://other.invalid/anthropic",
            "http://api.deepseek.com/anthropic",
            "https://api.deepseek.com:8443/anthropic",
            "not-a-url",
        ] {
            let mut view = ModelProfileView::from(store.get("deepseek").unwrap());
            view.api_key.clear();
            view.base_url = endpoint.into();
            assert!(save_and_use(&mut store, &mut agent, &view).is_err());
            assert_eq!(fs::read(store.path()).unwrap(), original_disk);
            assert_eq!(store.get("deepseek").unwrap().base_url, PRESETS[0].base_url);
            assert_eq!(agent.config().base_url, original_endpoint);
        }
        let mut explicit = ModelProfileView::from(store.get("deepseek").unwrap());
        explicit.base_url = "https://other.invalid/anthropic".into();
        explicit.api_key = "fake-explicit-new-key".into();
        assert!(save_and_use(&mut store, &mut agent, &explicit).is_ok());
        assert_eq!(agent.config().api_key, "fake-explicit-new-key");
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn empty_key_checks_saved_auth_but_allows_same_origin_path_change() {
        let mut store = tmp_store("key-auth");
        store.upsert(PRESETS[0].to_profile("fake-original-key"));
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let mut view = ModelProfileView::from(store.get("deepseek").unwrap());
        view.api_key.clear();
        view.base_url = "https://api.deepseek.com:443/new-path".into();
        assert!(save_and_use(&mut store, &mut agent, &view).is_ok());
        assert_eq!(agent.config().api_key, "fake-original-key");
        let mut saved = store.get("deepseek").unwrap().clone();
        saved.auth_mode = "codex_subscription".into();
        store.upsert(saved);
        store.save().unwrap();
        let original_disk = fs::read(store.path()).unwrap();
        assert!(save_and_use(&mut store, &mut agent, &view).is_err());
        assert_eq!(fs::read(store.path()).unwrap(), original_disk);
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn using_a_saved_profile_switches_the_endpoint_by_name_or_index() {
        let mut s = tmp_store("use");
        s.upsert(PRESETS[0].to_profile("placeholder-one"));
        s.upsert(PRESETS[2].to_profile("placeholder-two"));
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());

        let row = use_saved(&mut s, &mut agent, "anthropic").expect("by name");
        assert!(row.active && row.ready);
        assert_eq!(agent.config().base_url, PRESETS[2].base_url);
        assert_eq!(agent.config().api_key, "placeholder-two");

        // 序号是 1 起的，按清单顺序（已存的档在前）。
        let row = use_saved(&mut s, &mut agent, "1").expect("by index");
        assert_eq!(row.name, "deepseek");
        assert_eq!(agent.config().base_url, PRESETS[0].base_url);

        // 改不动的名字：给一句话，别静默什么都不做。
        let before = agent.config().base_url.clone();
        let err = use_saved(&mut s, &mut agent, "nope").expect_err("unknown name");
        assert!(err.contains("nope"), "{err}");
        assert_eq!(
            agent.config().base_url,
            before,
            "a failed switch must not half-apply"
        );
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn using_an_unsaved_preset_stores_it_first() {
        // 与 REPL 一致：预设点一下就等于"按它的默认值建个档"。
        let mut s = tmp_store("preset");
        let mut agent = test_agent(&Config::from_lookup(|_| None).unwrap());
        let row = use_saved(&mut s, &mut agent, "openai").expect("preset");
        assert!(row.saved, "选中之后它就是一个存下来的档了");
        assert_eq!(agent.config().protocol, Protocol::OpenAi);
        assert_eq!(ModelStore::open(s.path()).active_name(), Some("openai"));
        let _ = fs::remove_file(s.path());
    }

    #[test]
    fn apply_to_overlays_endpoint_without_dropping_other_settings() {
        let base = Config::from_lookup(|k| match k {
            "MODU_API_KEY" => Some("old".into()),
            "MODU_BASE_URL" => Some("https://old.example".into()),
            "MODU_ORCHESTRATE" => Some("1".into()),
            _ => None,
        })
        .unwrap();
        assert!(base.orchestrate);
        let p = PRESETS[0].to_profile("placeholder-new");
        let c = p.apply_to(&base);
        assert_eq!(c.api_key, "placeholder-new");
        assert_eq!(c.model, "deepseek-flash");
        assert_eq!(c.output_token_limit(), 393216);
        let mut overridden = base.clone();
        overridden.max_tokens = Some(32768);
        assert_eq!(p.apply_to(&overridden).output_token_limit(), 32768);
        assert!(
            c.orchestrate,
            "orchestration flag must survive a model switch"
        );
        assert!(c.is_ready());
    }
}
