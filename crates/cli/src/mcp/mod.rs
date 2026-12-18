//! Model Context Protocol client.
//!
//! [`McpManager`] owns every configured server for one session: it connects
//! the enabled ones in the background, turns their tools into tool specs named
//! `mcp__<server>__<tool>`, runs calls, answers the requests servers send back
//! (roots, sampling, elicitation), and is what `/mcp` lists and toggles.
//!
//! The manager lives beside the agent rather than inside its tool registry:
//! servers connect and change their tool lists at any time, while the registry
//! is a snapshot. The agent asks [`McpManager::specs`] when it builds each
//! request, so a server that finishes connecting mid-session is usable on the
//! next turn without anything being rebuilt.

pub mod client;
pub mod config;
pub mod oauth;
pub mod transport;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use modu_core::prompt::ToolSpec;
use modu_core::{ToolCall, ToolImage, ToolOutcome};
use modu_protocol::{
    McpItemView, McpServerView, McpStatus, QuestionOption, QuestionPrompt, UserQuestion,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::approval::{ApprovalDecision, ApprovalPrompt, Approver};
use crate::question::{QuestionRequest, Questioner};
use client::{BoxFuture, Client, ClientEvent, RpcError, ServerRequests};
use config::{ConfigError, EnableState, ServerConfig, Transport};
use oauth::{AuthStore, Credentials};

/// Lists the resources of connected servers.
pub const LIST_RESOURCES_TOOL: &str = "ListMcpResources";
/// Reads one resource.
pub const READ_RESOURCE_TOOL: &str = "ReadMcpResource";

const MAX_LOG_LINES: usize = 50;
/// Providers accept function names up to 64 characters.
const MAX_TOOL_NAME: usize = 64;

/// Calls a model for a server's `sampling/createMessage`.
pub trait Sampler: Send + Sync {
    /// `messages` are `(role, text)`. Returns the reply text and the model id.
    fn create(
        &self,
        system: String,
        messages: Vec<(String, String)>,
        max_tokens: u32,
    ) -> BoxFuture<Result<(String, String), String>>;
}

/// The session's channels to the user, which servers reach through
/// elicitation and sampling.
#[derive(Clone)]
pub struct Hooks {
    pub approver: Arc<dyn Approver>,
    pub questioner: Arc<dyn Questioner>,
    pub sampler: Option<Arc<dyn Sampler>>,
    pub permissions: modu_core::Permissions,
}

#[derive(Debug, Clone)]
struct Tool {
    full: String,
    name: String,
    description: String,
    schema: String,
}

#[derive(Debug, Clone)]
struct Prompt {
    name: String,
    description: String,
    /// `(name, required)`.
    arguments: Vec<(String, bool)>,
}

struct Entry {
    config: ServerConfig,
    enabled: bool,
    status: McpStatus,
    error: Option<String>,
    client: Option<Arc<Client>>,
    tools: Vec<Tool>,
    prompts: Vec<Prompt>,
    resources: bool,
    /// Bumped on every (re)connect, so a stale connection's events are ignored.
    generation: u64,
    creds: Option<Arc<Credentials>>,
    login_url: Option<String>,
    logs: VecDeque<String>,
    reconnects: u32,
}

impl Entry {
    fn new(config: ServerConfig, enabled: bool, store: Option<&AuthStore>) -> Self {
        let creds = match (&config.transport, store) {
            (Transport::Http { headers, .. } | Transport::Sse { headers, .. }, Some(store))
                if !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("authorization")) =>
            {
                Some(Credentials::new(config.key(), store.clone()))
            }
            _ => None,
        };
        Self {
            enabled,
            status: if enabled {
                McpStatus::Connecting
            } else {
                McpStatus::Disabled
            },
            config,
            error: None,
            client: None,
            tools: Vec::new(),
            prompts: Vec::new(),
            resources: false,
            generation: 0,
            creds,
            login_url: None,
            logs: VecDeque::new(),
            reconnects: 0,
        }
    }

    fn log(&mut self, line: String) {
        if self.logs.len() == MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }
}

struct Inner {
    entries: Mutex<Vec<Entry>>,
    config_errors: Vec<ConfigError>,
    cwd: PathBuf,
    state_path: Option<PathBuf>,
    store: Option<AuthStore>,
    hooks: Mutex<Hooks>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    startup_timeout: Duration,
    tool_timeout: Duration,
    /// Servers whose sampling the user allowed for the rest of the session.
    sampling_allowed: Mutex<std::collections::HashSet<String>>,
}

pub struct McpManager {
    inner: Arc<Inner>,
}

fn env_secs(key: &str, default: u64) -> Duration {
    Duration::from_secs(
        std::env::var(key)
            .ok()
            .and_then(|s| s.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(default),
    )
}

/// `mcp__<server>__<tool>`, cut to what providers accept.
pub fn tool_name(server: &str, tool: &str) -> String {
    let clean: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut name = format!("mcp__{server}__{clean}");
    if name.len() > MAX_TOOL_NAME {
        name.truncate(MAX_TOOL_NAME);
    }
    name
}

impl McpManager {
    /// Servers from `~/.modu/mcp.json` and the project's `.mcp.json`.
    pub fn load(cwd: PathBuf, hooks: Hooks) -> Arc<Self> {
        let dir = config::modu_dir();
        let user = dir.as_ref().map(|d| d.join("mcp.json"));
        let (servers, errors) = config::load(user.as_deref(), &cwd);
        Self::build(
            cwd,
            hooks,
            servers,
            errors,
            dir.map(|d| d.join("mcp-state.json")),
            AuthStore::default_store(),
        )
    }

    /// A fixed set of servers (ACP hands them over per session) with nothing
    /// persisted.
    pub fn with_servers(cwd: PathBuf, hooks: Hooks, servers: Vec<ServerConfig>) -> Arc<Self> {
        Self::build(
            cwd,
            hooks,
            servers,
            Vec::new(),
            None,
            AuthStore::default_store(),
        )
    }

    fn build(
        cwd: PathBuf,
        hooks: Hooks,
        servers: Vec<ServerConfig>,
        config_errors: Vec<ConfigError>,
        state_path: Option<PathBuf>,
        store: Option<AuthStore>,
    ) -> Arc<Self> {
        let state = state_path
            .as_deref()
            .map(EnableState::load)
            .unwrap_or_default();
        let entries = servers
            .into_iter()
            .map(|c| {
                let enabled = state.is_enabled(&c);
                Entry::new(c, enabled, store.as_ref())
            })
            .collect();
        Arc::new(Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(entries),
                config_errors,
                cwd,
                state_path,
                store,
                hooks: Mutex::new(hooks),
                on_change: Mutex::new(None),
                startup_timeout: env_secs("MODU_MCP_STARTUP_TIMEOUT_SECS", 30),
                tool_timeout: env_secs("MODU_MCP_TOOL_TIMEOUT_SECS", 600),
                sampling_allowed: Mutex::new(Default::default()),
            }),
        })
    }

    /// Connect every enabled server in the background.
    pub fn start(&self) {
        let names: Vec<String> = self
            .entries()
            .iter()
            .filter(|e| e.enabled)
            .map(|e| e.config.name.clone())
            .collect();
        for name in names {
            spawn_connect(&self.inner, name);
        }
    }

    /// Called whenever something `/mcp` shows has changed.
    pub fn set_on_change(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self
            .inner
            .on_change
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// The session's channels changed (the frontend reattached).
    pub fn set_hooks(&self, hooks: Hooks) {
        *self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner()) = hooks;
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.inner.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_empty(&self) -> bool {
        self.entries().is_empty() && self.inner.config_errors.is_empty()
    }

    /// Tool specs of every connected server, plus the resource tools when any
    /// connected server offers resources.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let entries = self.entries();
        let mut out = Vec::new();
        let mut resources = false;
        for e in entries.iter().filter(|e| e.status == McpStatus::Connected) {
            resources |= e.resources;
            for t in &e.tools {
                out.push(ToolSpec::new(
                    t.full.as_str(),
                    t.description.as_str(),
                    t.schema.as_str(),
                ));
            }
        }
        if resources {
            out.push(ToolSpec::new(
                LIST_RESOURCES_TOOL,
                "List the resources (files, records, documents) offered by connected MCP servers. \
                 Optionally pass `server` to list one server's resources.",
                r#"{"type":"object","properties":{"server":{"type":"string","description":"MCP server name; omit for all"}}}"#,
            ));
            out.push(ToolSpec::new(
                READ_RESOURCE_TOOL,
                "Read one resource from an MCP server by its URI (from ListMcpResources).",
                r#"{"type":"object","properties":{"server":{"type":"string"},"uri":{"type":"string"}},"required":["server","uri"]}"#,
            ));
        }
        out
    }

    /// Whether a tool name is served by this manager.
    pub fn owns(&self, name: &str) -> bool {
        name.starts_with("mcp__") || name == LIST_RESOURCES_TOOL || name == READ_RESOURCE_TOOL
    }

    /// Server instructions from `initialize`, for the system prompt.
    pub fn instructions(&self) -> String {
        self.entries()
            .iter()
            .filter(|e| e.status == McpStatus::Connected)
            .filter_map(|e| {
                let text = e.client.as_ref()?.info.instructions.clone()?;
                let text = text.trim();
                (!text.is_empty()).then(|| format!("## {}\n{text}", e.config.name))
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    pub async fn call(&self, call: &ToolCall) -> ToolOutcome {
        let args: Value = match serde_json::from_str(&call.arguments) {
            Ok(Value::Null) | Err(_) if call.arguments.trim().is_empty() => json!({}),
            Ok(v) => v,
            Err(e) => {
                return ToolOutcome::error(
                    call.id.clone(),
                    format!("arguments are not valid JSON: {e}"),
                );
            }
        };
        match call.name.as_ref() {
            LIST_RESOURCES_TOOL => self.list_resources(call, args["server"].as_str()).await,
            READ_RESOURCE_TOOL => self.read_resource(call, &args).await,
            name => self.call_tool(call, name, args).await,
        }
    }

    async fn call_tool(&self, call: &ToolCall, full: &str, args: Value) -> ToolOutcome {
        let found = self.entries().iter().find_map(|e| {
            let t = e.tools.iter().find(|t| t.full == full)?;
            Some((
                e.config.name.clone(),
                t.name.clone(),
                e.client.clone(),
                e.status,
            ))
        });
        let Some((server, tool, client, status)) = found else {
            return ToolOutcome::error(
                call.id.clone(),
                format!(
                    "MCP tool `{full}` is not available (the server may be disabled or disconnected; see /mcp)"
                ),
            );
        };
        let Some(client) = client.filter(|_| status == McpStatus::Connected) else {
            return ToolOutcome::error(
                call.id.clone(),
                format!("MCP server `{server}` is not connected; see /mcp"),
            );
        };
        let args = if args.is_object() { args } else { json!({}) };
        match client
            .request(
                "tools/call",
                json!({"name": tool, "arguments": args}),
                self.inner.tool_timeout,
            )
            .await
        {
            Ok(result) => tool_result(call, &result),
            Err(e) => ToolOutcome::error(call.id.clone(), format!("MCP server `{server}`: {e}")),
        }
    }

    fn resource_clients(&self, only: Option<&str>) -> Vec<(String, Arc<Client>)> {
        self.entries()
            .iter()
            .filter(|e| e.status == McpStatus::Connected && e.resources)
            .filter(|e| only.is_none_or(|n| n == e.config.name))
            .filter_map(|e| Some((e.config.name.clone(), e.client.clone()?)))
            .collect()
    }

    async fn list_resources(&self, call: &ToolCall, only: Option<&str>) -> ToolOutcome {
        let clients = self.resource_clients(only);
        if clients.is_empty() {
            return ToolOutcome::error(call.id.clone(), "no connected MCP server offers resources");
        }
        let mut out = Vec::new();
        for (server, client) in clients {
            let t = self.inner.tool_timeout;
            match client.list_all("resources/list", "resources", t).await {
                Ok(items) => {
                    for r in items {
                        out.push(json!({
                            "server": server,
                            "uri": r["uri"],
                            "name": r["name"],
                            "description": r.get("description"),
                            "mimeType": r.get("mimeType"),
                        }));
                    }
                }
                Err(e) => out.push(json!({"server": server, "error": e.to_string()})),
            }
            if let Ok(templates) = client
                .list_all("resources/templates/list", "resourceTemplates", t)
                .await
            {
                for r in templates {
                    out.push(json!({
                        "server": server,
                        "uriTemplate": r["uriTemplate"],
                        "name": r["name"],
                        "description": r.get("description"),
                    }));
                }
            }
        }
        ToolOutcome::ok(
            call.id.clone(),
            serde_json::to_string_pretty(&out).unwrap_or_default(),
        )
    }

    async fn read_resource(&self, call: &ToolCall, args: &Value) -> ToolOutcome {
        let (Some(server), Some(uri)) = (args["server"].as_str(), args["uri"].as_str()) else {
            return ToolOutcome::error(call.id.clone(), "`server` and `uri` are required");
        };
        let Some((_, client)) = self.resource_clients(Some(server)).into_iter().next() else {
            return ToolOutcome::error(
                call.id.clone(),
                format!("MCP server `{server}` is not connected or offers no resources"),
            );
        };
        match client
            .request(
                "resources/read",
                json!({"uri": uri}),
                self.inner.tool_timeout,
            )
            .await
        {
            Ok(result) => {
                let mut text = Vec::new();
                let mut images = Vec::new();
                for c in result["contents"].as_array().into_iter().flatten() {
                    resource_contents(c, &mut text, &mut images);
                }
                outcome(call, text.join("\n\n"), false, images)
            }
            Err(e) => ToolOutcome::error(call.id.clone(), format!("MCP server `{server}`: {e}")),
        }
    }

    /// Expand `/mcp__<server>__<prompt> args…` into the prompt's text. `None`
    /// when the line is not an MCP prompt command.
    pub async fn expand_prompt(&self, line: &str) -> Option<Result<String, String>> {
        let line = line.trim();
        let rest = line.strip_prefix("/mcp__")?;
        let (command, args) = match rest.split_once(char::is_whitespace) {
            Some((c, a)) => (c, a.trim()),
            None => (rest, ""),
        };
        let (server, prompt) = command.split_once("__")?;
        let found = self.entries().iter().find_map(|e| {
            if e.config.name != server {
                return None;
            }
            let p = e.prompts.iter().find(|p| p.name == prompt)?.clone();
            Some((p, e.client.clone(), e.status))
        });
        let Some((p, Some(client), McpStatus::Connected)) = found else {
            return Some(Err(format!(
                "MCP prompt `{server}/{prompt}` is not available; see /mcp"
            )));
        };
        let words: Vec<&str> = if args.is_empty() {
            Vec::new()
        } else {
            args.split_whitespace().collect()
        };
        let mut map = serde_json::Map::new();
        for (i, (name, required)) in p.arguments.iter().enumerate() {
            let last = i + 1 == p.arguments.len();
            let value = if last && words.len() > i {
                Some(words[i..].join(" "))
            } else {
                words.get(i).map(|w| w.to_string())
            };
            match value {
                Some(v) => {
                    map.insert(name.clone(), Value::String(v));
                }
                None if *required => {
                    let usage: Vec<String> = p
                        .arguments
                        .iter()
                        .map(|(n, r)| {
                            if *r {
                                format!("<{n}>")
                            } else {
                                format!("[{n}]")
                            }
                        })
                        .collect();
                    return Some(Err(format!(
                        "missing argument `{name}` — usage: /mcp__{server}__{prompt} {}",
                        usage.join(" ")
                    )));
                }
                None => {}
            }
        }
        let result = client
            .request(
                "prompts/get",
                json!({"name": p.name, "arguments": map}),
                self.inner.tool_timeout,
            )
            .await;
        Some(match result {
            Ok(r) => {
                let parts: Vec<String> = r["messages"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|m| {
                        let mut text = Vec::new();
                        let mut images = Vec::new();
                        content_item(&m["content"], &mut text, &mut images);
                        let body = text.join("\n");
                        if m["role"].as_str() == Some("assistant") {
                            format!("[assistant]\n{body}")
                        } else {
                            body
                        }
                    })
                    .collect();
                Ok(parts.join("\n\n"))
            }
            Err(e) => Err(format!("MCP server `{server}`: {e}")),
        })
    }

    /// What `/mcp` shows.
    pub fn views(&self) -> Vec<McpServerView> {
        let entries = self.entries();
        let mut out: Vec<McpServerView> = entries
            .iter()
            .map(|e| McpServerView {
                name: e.config.name.clone(),
                scope: e.config.scope.label().to_string(),
                transport: e.config.transport.label().to_string(),
                target: e.config.transport.target(),
                enabled: e.enabled,
                status: e.status,
                error: e.error.clone(),
                server: e.client.as_ref().map(|c| {
                    format!("{} {}", c.info.name, c.info.version)
                        .trim()
                        .to_string()
                }),
                tools: e
                    .tools
                    .iter()
                    .map(|t| McpItemView {
                        name: t.name.clone(),
                        description: t.description.clone(),
                        arguments: Vec::new(),
                    })
                    .collect(),
                prompts: e
                    .prompts
                    .iter()
                    .map(|p| McpItemView {
                        name: p.name.clone(),
                        description: p.description.clone(),
                        arguments: p
                            .arguments
                            .iter()
                            .map(|(n, r)| if *r { n.clone() } else { format!("{n}?") })
                            .collect(),
                    })
                    .collect(),
                resources: e.resources,
                authenticated: e.creds.as_ref().map(|c| c.has_token_now()),
                login_url: e.login_url.clone(),
            })
            .collect();
        for err in &self.inner.config_errors {
            out.push(McpServerView {
                name: if err.name.is_empty() {
                    "(file)".into()
                } else {
                    err.name.clone()
                },
                scope: "config".into(),
                transport: String::new(),
                target: err.source.display().to_string(),
                enabled: false,
                status: McpStatus::Failed,
                error: Some(err.message.clone()),
                server: None,
                tools: Vec::new(),
                prompts: Vec::new(),
                resources: false,
                authenticated: None,
                login_url: None,
            });
        }
        out
    }

    /// Turn a server on or off and remember it.
    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        let key = {
            let mut entries = self.entries();
            let e = entries
                .iter_mut()
                .find(|e| e.config.name == name)
                .ok_or_else(|| format!("no MCP server named `{name}`"))?;
            e.enabled = enabled;
            e.reconnects = 0;
            if !enabled {
                disconnect(e);
                e.status = McpStatus::Disabled;
                e.error = None;
            }
            e.config.key()
        };
        if let Some(path) = &self.inner.state_path {
            let mut state = EnableState::load(path);
            state.enabled.insert(key, enabled);
            state
                .save(path)
                .map_err(|e| format!("could not save {}: {e}", path.display()))?;
        }
        if enabled {
            spawn_connect(&self.inner, name.to_string());
        }
        notify(&self.inner);
        Ok(())
    }

    pub fn reconnect(&self, name: &str) -> Result<(), String> {
        {
            let mut entries = self.entries();
            let e = entries
                .iter_mut()
                .find(|e| e.config.name == name)
                .ok_or_else(|| format!("no MCP server named `{name}`"))?;
            if !e.enabled {
                return Err(format!("`{name}` is disabled; enable it first"));
            }
            e.reconnects = 0;
            disconnect(e);
        }
        spawn_connect(&self.inner, name.to_string());
        Ok(())
    }

    /// Browser login for a remote server, then reconnect.
    pub async fn authenticate(&self, name: &str) -> Result<(), String> {
        let (key, url, oauth, creds) = {
            let entries = self.entries();
            let e = entries
                .iter()
                .find(|e| e.config.name == name)
                .ok_or_else(|| format!("no MCP server named `{name}`"))?;
            let url = e
                .config
                .transport
                .url()
                .ok_or_else(|| format!("`{name}` is a local (stdio) server; it has no login"))?
                .to_string();
            let creds = e
                .creds
                .clone()
                .ok_or_else(|| format!("`{name}` sends its own Authorization header"))?;
            (e.config.key(), url, e.config.oauth.clone(), creds)
        };
        let store = self
            .inner
            .store
            .clone()
            .ok_or("no credential store available")?;
        let www = self.with_entry(name, |e| {
            e.status = McpStatus::NeedsAuth;
            e.error = Some("waiting for the browser login…".into());
            e.logs
                .iter()
                .rev()
                .find_map(|l| l.strip_prefix("www-authenticate: ").map(str::to_string))
        });
        notify(&self.inner);
        let weak = Arc::downgrade(&self.inner);
        let owner = name.to_string();
        let on_url = move |u: String| {
            if let Some(inner) = weak.upgrade() {
                if let Some(e) = inner
                    .entries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter_mut()
                    .find(|e| e.config.name == owner)
                {
                    e.login_url = Some(u);
                }
                notify(&inner);
            }
        };
        let result = oauth::login(
            &key,
            &url,
            www.flatten().as_deref(),
            &oauth,
            &store,
            &on_url,
        )
        .await;
        self.with_entry(name, |e| e.login_url = None);
        match result {
            Ok(record) => {
                creds.replace(record).await;
                self.with_entry(name, |e| e.error = None);
                if self.with_entry(name, |e| e.enabled).unwrap_or(false) {
                    self.reconnect(name)?;
                } else {
                    notify(&self.inner);
                }
                Ok(())
            }
            Err(err) => {
                self.with_entry(name, |e| e.error = Some(err.clone()));
                notify(&self.inner);
                Err(err)
            }
        }
    }

    pub async fn logout(&self, name: &str) -> Result<(), String> {
        let creds = self
            .with_entry(name, |e| e.creds.clone())
            .ok_or_else(|| format!("no MCP server named `{name}`"))?
            .ok_or_else(|| format!("`{name}` has no saved login"))?;
        creds.clear().await;
        if self.with_entry(name, |e| e.enabled).unwrap_or(false) {
            self.reconnect(name)?;
        }
        notify(&self.inner);
        Ok(())
    }

    fn with_entry<T>(&self, name: &str, f: impl FnOnce(&mut Entry) -> T) -> Option<T> {
        self.entries()
            .iter_mut()
            .find(|e| e.config.name == name)
            .map(f)
    }

    /// Close every connection (session end).
    pub fn shutdown(&self) {
        for e in self.entries().iter_mut() {
            disconnect(e);
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut entries) = self.entries.lock() {
            for e in entries.iter_mut() {
                disconnect(e);
            }
        }
    }
}

fn disconnect(e: &mut Entry) {
    e.generation += 1;
    if let Some(c) = e.client.take() {
        c.close();
    }
    e.tools.clear();
    e.prompts.clear();
    e.resources = false;
}

fn notify(inner: &Arc<Inner>) {
    let f = inner.on_change.lock().ok().and_then(|f| f.clone());
    if let Some(f) = f {
        f();
    }
}

fn spawn_connect(inner: &Arc<Inner>, name: String) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let inner = Arc::clone(inner);
    handle.spawn(async move { connect(inner, name).await });
}

async fn connect(inner: Arc<Inner>, name: String) {
    let prepared = {
        let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(e) = entries.iter_mut().find(|e| e.config.name == name) else {
            return;
        };
        if !e.enabled {
            return;
        }
        disconnect(e);
        e.status = McpStatus::Connecting;
        e.error = None;
        (e.config.clone(), e.creds.clone(), e.generation)
    };
    notify(&inner);
    let (config, creds, generation) = prepared;
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let handler: Arc<dyn ServerRequests> = Arc::new(Handler {
        server: name.clone(),
        inner: Arc::downgrade(&inner),
    });
    let (wire, slot) = match &config.transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => {
            let dir = cwd.clone().unwrap_or_else(|| inner.cwd.clone());
            match transport::stdio(command, args, env, &dir) {
                Ok(w) => (w, None),
                Err(e) => {
                    finish_failed(
                        &inner,
                        &name,
                        generation,
                        McpStatus::Failed,
                        format!("could not start `{command}`: {e}"),
                    );
                    return;
                }
            }
        }
        Transport::Http { url, headers } => {
            let (w, slot) = transport::streamable_http(url, headers, creds.clone());
            (w, Some(slot))
        }
        Transport::Sse { url, headers } => {
            (transport::legacy_sse(url, headers, creds.clone()), None)
        }
    };
    let stderr = wire.stderr.clone();
    let events = tokio::spawn(event_loop(
        Arc::downgrade(&inner),
        name.clone(),
        generation,
        ev_rx,
    ));
    let client = match Client::connect(wire, slot, handler, ev_tx, inner.startup_timeout).await {
        Ok(c) => Arc::new(c),
        Err(e) => {
            let needs_auth = e.code == -32001 && e.message.starts_with("authentication required");
            let tail = transport::tail_text(&stderr, 6);
            let mut message = e.message.clone();
            if !tail.is_empty() {
                message.push('\n');
                message.push_str(&tail);
            }
            let status = if needs_auth {
                McpStatus::NeedsAuth
            } else {
                McpStatus::Failed
            };
            if needs_auth {
                message = "needs login — choose Authenticate".into();
            }
            finish_failed(&inner, &name, generation, status, message);
            events.abort();
            return;
        }
    };
    let t = inner.startup_timeout;
    let tools = if client.info.has("tools") {
        client
            .list_all("tools/list", "tools", t)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let prompts = if client.info.has("prompts") {
        client
            .list_all("prompts/list", "prompts", t)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    {
        let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(e) = entries.iter_mut().find(|e| e.config.name == name) else {
            return;
        };
        if e.generation != generation || !e.enabled {
            client.close();
            return;
        }
        e.resources = client.info.has("resources");
        e.tools = parse_tools(&name, &tools);
        e.prompts = parse_prompts(&prompts);
        e.client = Some(client);
        e.status = McpStatus::Connected;
        e.error = None;
        e.reconnects = 0;
    }
    notify(&inner);
}

fn finish_failed(
    inner: &Arc<Inner>,
    name: &str,
    generation: u64,
    status: McpStatus,
    message: String,
) {
    {
        let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = entries.iter_mut().find(|e| e.config.name == name)
            && e.generation == generation
        {
            e.status = status;
            e.error = Some(message);
        }
    }
    notify(inner);
}

async fn event_loop(
    inner: Weak<Inner>,
    name: String,
    generation: u64,
    mut rx: mpsc::UnboundedReceiver<ClientEvent>,
) {
    while let Some(event) = rx.recv().await {
        let Some(inner) = inner.upgrade() else { return };
        let client = {
            let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            let Some(e) = entries.iter_mut().find(|e| e.config.name == name) else {
                return;
            };
            if e.generation != generation {
                return;
            }
            match &event {
                ClientEvent::Log { level, text } => {
                    e.log(format!("[{level}] {text}"));
                    None
                }
                ClientEvent::AuthRequired(www) => {
                    if let Some(w) = www {
                        e.log(format!("www-authenticate: {w}"));
                    }
                    if e.status == McpStatus::Connected {
                        e.status = McpStatus::NeedsAuth;
                        e.error = Some("login expired — choose Authenticate".into());
                    }
                    None
                }
                _ => e.client.clone(),
            }
        };
        match event {
            ClientEvent::ToolsChanged => {
                if let Some(c) = client {
                    let tools = c
                        .list_all("tools/list", "tools", inner.startup_timeout)
                        .await
                        .unwrap_or_default();
                    let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(e) = entries
                        .iter_mut()
                        .find(|e| e.config.name == name && e.generation == generation)
                    {
                        e.tools = parse_tools(&name, &tools);
                    }
                }
            }
            ClientEvent::PromptsChanged => {
                if let Some(c) = client {
                    let prompts = c
                        .list_all("prompts/list", "prompts", inner.startup_timeout)
                        .await
                        .unwrap_or_default();
                    let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(e) = entries
                        .iter_mut()
                        .find(|e| e.config.name == name && e.generation == generation)
                    {
                        e.prompts = parse_prompts(&prompts);
                    }
                }
            }
            ClientEvent::Closed(reason) => {
                let retry = {
                    let mut entries = inner.entries.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(e) = entries
                        .iter_mut()
                        .find(|e| e.config.name == name && e.generation == generation)
                    else {
                        return;
                    };
                    let was_connected = e.status == McpStatus::Connected;
                    if e.status != McpStatus::NeedsAuth {
                        e.status = McpStatus::Failed;
                        e.error = Some(format!("disconnected: {reason}"));
                    }
                    e.client = None;
                    e.tools.clear();
                    e.prompts.clear();
                    // Remote servers drop idle connections; try again a few times.
                    let remote = !matches!(e.config.transport, Transport::Stdio { .. });
                    let again = was_connected && remote && e.enabled && e.reconnects < 3;
                    if again {
                        e.reconnects += 1;
                    }
                    again.then_some(e.reconnects)
                };
                notify(&inner);
                if let Some(n) = retry {
                    tokio::time::sleep(Duration::from_secs(2 * u64::from(n))).await;
                    spawn_connect(&inner, name.clone());
                }
                return;
            }
            _ => {}
        }
        notify(&inner);
    }
}

fn parse_tools(server: &str, tools: &[Value]) -> Vec<Tool> {
    let mut out: Vec<Tool> = Vec::new();
    for t in tools {
        let Some(name) = t["name"].as_str() else {
            continue;
        };
        let mut full = tool_name(server, name);
        let mut n = 2;
        while out.iter().any(|o| o.full == full) {
            full = format!(
                "{}_{n}",
                tool_name(server, name)
                    .chars()
                    .take(MAX_TOOL_NAME - 3)
                    .collect::<String>()
            );
            n += 1;
        }
        let mut description = t["description"]
            .as_str()
            .or_else(|| t["title"].as_str())
            .unwrap_or("")
            .to_string();
        if description.chars().count() > 4000 {
            description = description.chars().take(4000).collect::<String>() + "…";
        }
        let schema = match t.get("inputSchema") {
            Some(s) if s.is_object() => s.to_string(),
            _ => r#"{"type":"object","properties":{}}"#.to_string(),
        };
        out.push(Tool {
            full,
            name: name.to_string(),
            description,
            schema,
        });
    }
    out
}

fn parse_prompts(prompts: &[Value]) -> Vec<Prompt> {
    prompts
        .iter()
        .filter_map(|p| {
            Some(Prompt {
                name: p["name"].as_str()?.to_string(),
                description: p["description"]
                    .as_str()
                    .or(p["title"].as_str())
                    .unwrap_or("")
                    .to_string(),
                arguments: p["arguments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| {
                        Some((
                            a["name"].as_str()?.to_string(),
                            a["required"].as_bool().unwrap_or(false),
                        ))
                    })
                    .collect(),
            })
        })
        .collect()
}

fn outcome(call: &ToolCall, text: String, is_error: bool, images: Vec<ToolImage>) -> ToolOutcome {
    let mut o = if is_error {
        ToolOutcome::error(call.id.clone(), text)
    } else {
        ToolOutcome::ok(call.id.clone(), text)
    };
    o.images = images;
    o
}

/// One content block of a tool result or prompt message, as text (images are
/// passed to the model as images).
fn content_item(c: &Value, text: &mut Vec<String>, images: &mut Vec<ToolImage>) {
    match c["type"].as_str() {
        Some("text") => text.push(c["text"].as_str().unwrap_or("").to_string()),
        Some("image") => {
            let mime = c["mimeType"].as_str().unwrap_or("image/png").to_string();
            if let Some(data) = c["data"].as_str() {
                images.push(ToolImage {
                    media_type: mime.clone(),
                    data: data.into(),
                });
            }
            text.push(format!("[image: {mime}]"));
        }
        Some("audio") => text.push(format!(
            "[audio: {}]",
            c["mimeType"].as_str().unwrap_or("audio")
        )),
        Some("resource") => resource_contents(&c["resource"], text, images),
        Some("resource_link") => text.push(format!(
            "[resource link: {} {}]{}",
            c["name"].as_str().unwrap_or(""),
            c["uri"].as_str().unwrap_or(""),
            c["description"]
                .as_str()
                .map(|d| format!(" — {d}"))
                .unwrap_or_default()
        )),
        _ => text.push(c.to_string()),
    }
}

fn resource_contents(r: &Value, text: &mut Vec<String>, images: &mut Vec<ToolImage>) {
    let uri = r["uri"].as_str().unwrap_or("");
    let mime = r["mimeType"].as_str().unwrap_or("");
    if let Some(t) = r["text"].as_str() {
        text.push(format!("[resource {uri}]\n{t}"));
    } else if let Some(blob) = r["blob"].as_str() {
        if mime.starts_with("image/") {
            images.push(ToolImage {
                media_type: mime.to_string(),
                data: blob.into(),
            });
            text.push(format!("[resource {uri}: image {mime}]"));
        } else {
            text.push(format!(
                "[resource {uri}: binary {mime}, {} bytes base64]",
                blob.len()
            ));
        }
    }
}

/// A `tools/call` result as the model sees it.
pub fn tool_result(call: &ToolCall, result: &Value) -> ToolOutcome {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for c in result["content"].as_array().into_iter().flatten() {
        content_item(c, &mut text, &mut images);
    }
    let mut body = text.join("\n");
    if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null())
        && body.trim().is_empty()
    {
        body = serde_json::to_string_pretty(structured).unwrap_or_default();
    }
    if body.trim().is_empty() && images.is_empty() {
        body = "(no output)".into();
    }
    outcome(
        call,
        body,
        result["isError"].as_bool().unwrap_or(false),
        images,
    )
}

/// Answers a server's requests to the client.
struct Handler {
    server: String,
    inner: Weak<Inner>,
}

impl ServerRequests for Handler {
    fn handle(&self, method: String, params: Value) -> BoxFuture<Result<Value, RpcError>> {
        let server = self.server.clone();
        let inner = self.inner.clone();
        Box::pin(async move {
            let inner = inner
                .upgrade()
                .ok_or_else(|| RpcError::new(-32000, "session closed"))?;
            match method.as_str() {
                "roots/list" => {
                    let uri = url::Url::from_directory_path(&inner.cwd)
                        .map(|u| u.to_string())
                        .unwrap_or_else(|_| format!("file://{}", inner.cwd.display()));
                    let name = inner
                        .cwd
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| "workspace".into());
                    Ok(json!({"roots": [{"uri": uri, "name": name}]}))
                }
                "sampling/createMessage" => sampling(&inner, &server, params).await,
                "elicitation/create" => elicitation(&inner, &server, params).await,
                _ => Err(RpcError::new(
                    -32601,
                    format!("method `{method}` not supported"),
                )),
            }
        })
    }
}

fn hooks(inner: &Inner) -> Hooks {
    inner
        .hooks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

async fn sampling(inner: &Arc<Inner>, server: &str, params: Value) -> Result<Value, RpcError> {
    let hooks = hooks(inner);
    let sampler = hooks
        .sampler
        .clone()
        .ok_or_else(|| RpcError::new(-1, "sampling is not available in this session"))?;
    let messages: Vec<(String, String)> = params["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            let mut text = Vec::new();
            let mut images = Vec::new();
            let content = &m["content"];
            if let Some(items) = content.as_array() {
                for c in items {
                    content_item(c, &mut text, &mut images);
                }
            } else {
                content_item(content, &mut text, &mut images);
            }
            (
                m["role"].as_str().unwrap_or("user").to_string(),
                text.join("\n"),
            )
        })
        .collect();
    let system = params["systemPrompt"].as_str().unwrap_or("").to_string();
    let max_tokens = params["maxTokens"]
        .as_u64()
        .unwrap_or(1024)
        .clamp(1, 32_000) as u32;
    let allowed = hooks.permissions.is_yolo()
        || inner
            .sampling_allowed
            .lock()
            .is_ok_and(|s| s.contains(server));
    if !allowed {
        let excerpt: String = messages
            .last()
            .map(|(_, t)| t.chars().take(300).collect())
            .unwrap_or_default();
        let prompt = ApprovalPrompt {
            tool: "MCP sampling".into(),
            preview: format!("{server} asks the model ({max_tokens} tokens max): {excerpt}"),
            reason: "The server wants a model completion billed to your model account.".into(),
            key: format!("mcp-sampling:{server}"),
            agent: None,
        };
        match prompt.ask(hooks.approver.as_ref()).await {
            ApprovalDecision::Deny => {
                return Err(RpcError::new(-1, "User rejected sampling request"));
            }
            ApprovalDecision::AllowAlways => {
                if let Ok(mut s) = inner.sampling_allowed.lock() {
                    s.insert(server.to_string());
                }
            }
            ApprovalDecision::AllowOnce => {}
        }
    }
    let (text, model) = sampler
        .create(system, messages, max_tokens)
        .await
        .map_err(|e| RpcError::new(-32603, e))?;
    Ok(json!({
        "role": "assistant",
        "content": {"type": "text", "text": text},
        "model": model,
        "stopReason": "endTurn",
    }))
}

/// One requested field of an elicitation form.
struct Field {
    key: String,
    kind: String,
    required: bool,
    choices: Vec<(Value, String)>,
}

async fn elicitation(inner: &Arc<Inner>, server: &str, params: Value) -> Result<Value, RpcError> {
    let message = params["message"].as_str().unwrap_or("").to_string();
    let schema = &params["requestedSchema"];
    let required: Vec<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut fields = Vec::new();
    let mut questions = Vec::new();
    if let Some(props) = schema["properties"].as_object() {
        for (key, p) in props {
            let kind = p["type"].as_str().unwrap_or("string").to_string();
            let label = p["title"].as_str().unwrap_or(key);
            let desc = p["description"].as_str().unwrap_or("");
            let req = required.contains(&key.as_str());
            let mut choices: Vec<(Value, String)> = Vec::new();
            if kind == "boolean" {
                choices = vec![
                    (Value::Bool(true), "Yes".into()),
                    (Value::Bool(false), "No".into()),
                ];
            } else if let Some(values) = p["enum"].as_array() {
                let names = p["enumNames"].as_array();
                choices = values
                    .iter()
                    .enumerate()
                    .map(|(i, v)| {
                        let shown = names
                            .and_then(|n| n.get(i))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| {
                                v.as_str()
                                    .map(str::to_string)
                                    .unwrap_or_else(|| v.to_string())
                            });
                        (v.clone(), shown)
                    })
                    .collect();
            } else if let Some(one_of) = p["oneOf"].as_array() {
                choices = one_of
                    .iter()
                    .filter_map(|o| {
                        let v = o.get("const")?.clone();
                        let shown = o["title"]
                            .as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string());
                        Some((v, shown))
                    })
                    .collect();
            }
            let text = !(2..=9).contains(&choices.len());
            let mut q = format!("[{server}] {label}");
            if !desc.is_empty() {
                q.push_str(&format!(" — {desc}"));
            }
            if !req {
                q.push_str(" (optional)");
            }
            if text && !choices.is_empty() {
                let list: Vec<&str> = choices.iter().map(|(_, s)| s.as_str()).collect();
                q.push_str(&format!(" [{}]", list.join(", ")));
            }
            questions.push(UserQuestion {
                id: key.clone(),
                question: q,
                options: if text {
                    Vec::new()
                } else {
                    choices
                        .iter()
                        .map(|(_, s)| QuestionOption {
                            label: s.clone(),
                            description: String::new(),
                        })
                        .collect()
                },
                multi_select: false,
                text,
            });
            fields.push(Field {
                key: key.clone(),
                kind,
                required: req,
                choices: if text { Vec::new() } else { choices },
            });
        }
    }
    let hooks = hooks(inner);
    let mut content = serde_json::Map::new();
    // The dialog takes up to three questions at a time; the server's message
    // heads every batch so the context is never off screen.
    for (batch_q, batch_f) in questions.chunks(3).zip(fields.chunks(3)) {
        let mut batch_q = batch_q.to_vec();
        if let Some(first) = batch_q.first_mut()
            && !message.is_empty()
        {
            first.question = format!("{message}\n{}", first.question);
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        hooks.questioner.request(QuestionRequest {
            prompt: QuestionPrompt {
                questions: batch_q,
                agent: None,
            },
            respond: tx,
        });
        let answer = rx.await.unwrap_or_else(|_| crate::question::cancelled());
        if answer.cancelled {
            return Ok(json!({"action": "cancel"}));
        }
        for (i, f) in batch_f.iter().enumerate() {
            let value = if f.choices.is_empty() {
                let raw = answer
                    .texts
                    .get(i)
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                if raw.is_empty() {
                    if f.required {
                        return Ok(json!({"action": "decline"}));
                    }
                    continue;
                }
                match f.kind.as_str() {
                    "integer" => raw
                        .parse::<i64>()
                        .map(Value::from)
                        .unwrap_or(Value::String(raw)),
                    "number" => raw
                        .parse::<f64>()
                        .map(Value::from)
                        .unwrap_or(Value::String(raw)),
                    "boolean" => Value::Bool(matches!(
                        raw.to_ascii_lowercase().as_str(),
                        "y" | "yes" | "true" | "1"
                    )),
                    _ => Value::String(raw),
                }
            } else {
                match answer.selections.get(i).and_then(|s| s.first()) {
                    Some(&n) if n < f.choices.len() => f.choices[n].0.clone(),
                    _ if f.required => return Ok(json!({"action": "decline"})),
                    _ => continue,
                }
            };
            content.insert(f.key.clone(), value);
        }
    }
    Ok(json!({"action": "accept", "content": content}))
}

/// Something to send a client event through.
pub type Emit = Arc<dyn Fn(modu_protocol::Event) + Send + Sync>;

impl McpManager {
    /// Push `McpServers` to the client whenever the list changes.
    pub fn emit_changes(self: &Arc<Self>, session: modu_protocol::SessionId, emit: Emit) {
        let weak = Arc::downgrade(self);
        self.set_on_change(Arc::new(move || {
            if let Some(manager) = weak.upgrade() {
                emit(modu_protocol::Event::McpServers {
                    session,
                    servers: manager.views(),
                });
            }
        }));
    }
}

/// Handle one of the MCP ops. Returns `false` for any other op. Shared by the
/// in-process backend and `modu-server`, so the two cannot answer differently.
///
/// Never touches the agent: a turn holds the agent's lock for minutes, and
/// `/mcp` must answer while a turn runs.
pub fn handle_op(manager: Option<Arc<McpManager>>, op: &modu_protocol::Op, emit: Emit) -> bool {
    use modu_protocol::{Event, Op};
    let session = match op {
        Op::ListMcp { session }
        | Op::SetMcpEnabled { session, .. }
        | Op::McpReconnect { session, .. }
        | Op::McpAuthenticate { session, .. }
        | Op::McpLogout { session, .. } => *session,
        _ => return false,
    };
    let list = |m: &Option<Arc<McpManager>>| Event::McpServers {
        session,
        servers: m.as_ref().map(|m| m.views()).unwrap_or_default(),
    };
    let Some(m) = manager.clone() else {
        if !matches!(op, Op::ListMcp { .. }) {
            emit(Event::Error {
                session,
                message: "MCP is not enabled in this session".into(),
                fatal: false,
            });
        }
        emit(list(&manager));
        return true;
    };
    let fail = |message: String| {
        emit(Event::Error {
            session,
            message,
            fatal: false,
        })
    };
    match op {
        Op::ListMcp { .. } => {}
        Op::SetMcpEnabled { name, enabled, .. } => {
            if let Err(e) = m.set_enabled(name, *enabled) {
                fail(e);
            }
        }
        Op::McpReconnect { name, .. } => {
            if let Err(e) = m.reconnect(name) {
                fail(e);
            }
        }
        Op::McpAuthenticate { name, .. } | Op::McpLogout { name, .. } => {
            let login = matches!(op, Op::McpAuthenticate { .. });
            let (name, emit, mm) = (name.clone(), Arc::clone(&emit), Arc::clone(&m));
            tokio::spawn(async move {
                let result = if login {
                    mm.authenticate(&name).await
                } else {
                    mm.logout(&name).await
                };
                if let Err(message) = result {
                    emit(Event::Error {
                        session,
                        message: format!("MCP {name}: {message}"),
                        fatal: false,
                    });
                }
                emit(Event::McpServers {
                    session,
                    servers: mm.views(),
                });
            });
        }
        _ => {}
    }
    emit(list(&manager));
    true
}

#[cfg(test)]
mod tests;
