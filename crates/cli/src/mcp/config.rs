//! MCP server configuration.
//!
//! Two files, both in the standard `mcpServers` shape (so a config can
//! be copied between tools by hand):
//!
//! - **user**: `~/.modu/mcp.json` — servers available in every directory;
//! - **project**: the nearest `.mcp.json` from the working directory up to (not
//!   including) the home directory — servers that belong to a repository.
//!
//! Whether a server is enabled is **not** stored in either file: it lives in
//! `~/.modu/mcp-state.json`, so toggling a project server in `/mcp` never edits
//! a file that is checked into the repository.
//!
//! A project server starts **disabled** until the user enables it once. A
//! `.mcp.json` arrives with a `git clone` and names a command to run; starting
//! it because a directory was opened would run a stranger's program.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Where a server was declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    User,
    /// The directory holding the `.mcp.json`.
    Project(PathBuf),
    /// Handed over by the client for this session only (ACP `session/new`).
    Session,
}

impl Scope {
    pub fn label(&self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project(_) => "project",
            Scope::Session => "session",
        }
    }
}

/// How to reach a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP (MCP 2025-03-26 and later).
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// The 2024-11-05 HTTP+SSE transport.
    Sse {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

impl Transport {
    pub fn label(&self) -> &'static str {
        match self {
            Transport::Stdio { .. } => "stdio",
            Transport::Http { .. } => "http",
            Transport::Sse { .. } => "sse",
        }
    }

    /// What the user recognises the server by: its command line or URL.
    pub fn target(&self) -> String {
        match self {
            Transport::Stdio { command, args, .. } => std::iter::once(command.as_str())
                .chain(args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            Transport::Http { url, .. } | Transport::Sse { url, .. } => url.clone(),
        }
    }

    pub fn url(&self) -> Option<&str> {
        match self {
            Transport::Http { url, .. } | Transport::Sse { url, .. } => Some(url),
            Transport::Stdio { .. } => None,
        }
    }
}

/// Optional OAuth settings for servers that do not support dynamic client
/// registration, or that need a fixed callback port or scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthConfig {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<String>,
    /// Space-separated scopes to request.
    #[serde(default)]
    pub scope: Option<String>,
    /// Loopback port for the redirect, for clients registered with a fixed URI.
    #[serde(default)]
    pub callback_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    pub name: String,
    pub scope: Scope,
    pub transport: Transport,
    pub oauth: OAuthConfig,
}

impl ServerConfig {
    /// Key under which enablement and credentials are stored. A project server
    /// is keyed by its directory as well, so two repositories that both call a
    /// server `db` do not share a switch.
    pub fn key(&self) -> String {
        match &self.scope {
            Scope::User => format!("user:{}", self.name),
            Scope::Project(dir) => format!("project:{}:{}", dir.display(), self.name),
            Scope::Session => format!("session:{}", self.name),
        }
    }

    /// Enabled when nothing was ever recorded for it.
    pub fn enabled_by_default(&self) -> bool {
        !matches!(self.scope, Scope::Project(_))
    }
}

#[derive(Debug, Deserialize)]
struct RawFile {
    #[serde(default, rename = "mcpServers")]
    servers: BTreeMap<String, RawServer>,
}

#[derive(Debug, Deserialize)]
struct RawServer {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    oauth: Option<OAuthConfig>,
}

/// A server entry that could not be used, and why — shown in `/mcp` rather than
/// dropped, so a typo does not look like "the server vanished".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub name: String,
    pub source: PathBuf,
    pub message: String,
}

/// `~/.modu`, or `None` without a home directory.
pub fn modu_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".modu"))
}

/// The nearest `.mcp.json` from `cwd` upward, stopping before `$HOME`.
pub fn project_file(cwd: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        if home.as_deref() == Some(d) {
            return None;
        }
        let candidate = d.join(".mcp.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        dir = d.parent();
    }
    None
}

/// Every configured server: user servers first, then project servers. A
/// project server with the same name as a user server replaces it — the
/// repository knows best what its `db` is.
pub fn load(user_file: Option<&Path>, cwd: &Path) -> (Vec<ServerConfig>, Vec<ConfigError>) {
    let mut servers: Vec<ServerConfig> = Vec::new();
    let mut errors = Vec::new();
    if let Some(path) = user_file {
        read_file(path, Scope::User, &mut servers, &mut errors);
    }
    if let Some(path) = project_file(cwd) {
        let dir = path.parent().unwrap_or(cwd).to_path_buf();
        let mut project = Vec::new();
        read_file(&path, Scope::Project(dir), &mut project, &mut errors);
        for p in project {
            servers.retain(|s| s.name != p.name);
            servers.push(p);
        }
    }
    (servers, errors)
}

fn read_file(
    path: &Path,
    scope: Scope,
    out: &mut Vec<ServerConfig>,
    errors: &mut Vec<ConfigError>,
) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let raw: RawFile = match serde_json::from_str(&text) {
        Ok(raw) => raw,
        Err(e) => {
            errors.push(ConfigError {
                name: String::new(),
                source: path.to_path_buf(),
                message: format!("invalid JSON: {e}"),
            });
            return;
        }
    };
    let base = path.parent().unwrap_or(Path::new("."));
    for (name, server) in raw.servers {
        match parse_server(&name, server, base) {
            Ok(transport_and_oauth) => out.push(ServerConfig {
                name,
                scope: scope.clone(),
                transport: transport_and_oauth.0,
                oauth: transport_and_oauth.1,
            }),
            Err(message) => errors.push(ConfigError {
                name,
                source: path.to_path_buf(),
                message,
            }),
        }
    }
}

/// Parse one server as handed over by an ACP client.
pub fn session_server(name: &str, transport: Transport) -> ServerConfig {
    ServerConfig {
        name: name.to_string(),
        scope: Scope::Session,
        transport,
        oauth: OAuthConfig::default(),
    }
}

fn parse_server(name: &str, s: RawServer, base: &Path) -> Result<(Transport, OAuthConfig), String> {
    if !valid_name(name) {
        return Err("server names may only use letters, digits, `-` and `_`".into());
    }
    let kind = s.kind.clone().unwrap_or_else(|| {
        if s.url.is_some() {
            "http".into()
        } else {
            "stdio".into()
        }
    });
    let expand_map = |m: &BTreeMap<String, String>| -> Result<BTreeMap<String, String>, String> {
        m.iter()
            .map(|(k, v)| Ok((k.clone(), expand_env(v)?)))
            .collect()
    };
    let transport = match kind.as_str() {
        "stdio" => {
            let command = s.command.as_deref().ok_or("stdio server needs `command`")?;
            Transport::Stdio {
                command: expand_env(command)?,
                args: s
                    .args
                    .iter()
                    .map(|a| expand_env(a))
                    .collect::<Result<_, _>>()?,
                env: expand_map(&s.env)?,
                cwd: s
                    .cwd
                    .as_deref()
                    .map(expand_env)
                    .transpose()?
                    .map(|c| base.join(c)),
            }
        }
        "http" | "streamable-http" | "sse" => {
            let url = expand_env(s.url.as_deref().ok_or("remote server needs `url`")?)?;
            let parsed = url::Url::parse(&url).map_err(|e| format!("invalid url: {e}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("url must be http or https".into());
            }
            let headers = expand_map(&s.headers)?;
            if kind == "sse" {
                Transport::Sse { url, headers }
            } else {
                Transport::Http { url, headers }
            }
        }
        other => {
            return Err(format!(
                "unknown transport type `{other}` (stdio, http, sse)"
            ));
        }
    };
    Ok((transport, s.oauth.unwrap_or_default()))
}

/// Names become part of tool names (`mcp__<server>__<tool>`), so they are kept
/// to what every provider accepts in a function name.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `${VAR}` and `${VAR:-default}`. A variable that is unset and has no
/// default is an error: an empty API key would fail later and more confusingly.
pub fn expand_env(s: &str) -> Result<String, String> {
    expand_with(s, |k| std::env::var(k).ok())
}

fn expand_with(s: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return Ok(out);
        };
        let inner = &after[..end];
        let (var, default) = match inner.split_once(":-") {
            Some((v, d)) => (v, Some(d)),
            None => (inner, None),
        };
        match lookup(var)
            .filter(|v| !v.is_empty())
            .or(default.map(str::to_string))
        {
            Some(value) => out.push_str(&value),
            None => return Err(format!("environment variable `{var}` is not set")),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Which servers the user switched on or off, by [`ServerConfig::key`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnableState {
    #[serde(default)]
    pub enabled: BTreeMap<String, bool>,
}

impl EnableState {
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn is_enabled(&self, server: &ServerConfig) -> bool {
        self.enabled
            .get(&server.key())
            .copied()
            .unwrap_or_else(|| server.enabled_by_default())
    }

    /// Same write discipline as `ui.json`: temp file, rename, 0600.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_private(path, &serde_json::to_string_pretty(self)?)
    }
}

pub fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("modu-mcp-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn env_expansion_supports_defaults_and_rejects_missing() {
        let env = |k: &str| (k == "TOKEN").then(|| "abc".to_string());
        assert_eq!(expand_with("Bearer ${TOKEN}", env).unwrap(), "Bearer abc");
        assert_eq!(expand_with("${NOPE:-x}/y", env).unwrap(), "x/y");
        assert!(expand_with("${NOPE}", env).unwrap_err().contains("NOPE"));
        assert_eq!(expand_with("plain $HOME", env).unwrap(), "plain $HOME");
    }

    #[test]
    fn agent_shaped_files_parse_with_inferred_types() {
        let dir = scratch("parse");
        let user = dir.join("mcp.json");
        std::fs::write(
            &user,
            r#"{"mcpServers":{
                "fs":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","."],"env":{"A":"1"}},
                "remote":{"url":"https://example.com/mcp","headers":{"X-Key":"k"}},
                "old":{"type":"sse","url":"http://localhost:9000/sse"},
                "bad name":{"command":"x"},
                "nourl":{"type":"http"}
            }}"#,
        )
        .unwrap();
        let (servers, errors) = load(Some(&user), &dir.join("nowhere"));
        let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["fs", "old", "remote"]);
        assert!(matches!(servers[0].transport, Transport::Stdio { .. }));
        assert!(matches!(servers[1].transport, Transport::Sse { .. }));
        assert!(matches!(servers[2].transport, Transport::Http { .. }));
        assert_eq!(errors.len(), 2, "{errors:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn project_servers_override_user_ones_and_start_disabled() {
        let dir = scratch("project");
        let user = dir.join("user.json");
        std::fs::write(
            &user,
            r#"{"mcpServers":{"db":{"command":"user-db"},"git":{"command":"g"}}}"#,
        )
        .unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(
            repo.join(".mcp.json"),
            r#"{"mcpServers":{"db":{"command":"repo-db"}}}"#,
        )
        .unwrap();
        let (servers, _) = load(Some(&user), &repo.join("sub"));
        let db = servers.iter().find(|s| s.name == "db").unwrap();
        assert!(matches!(&db.transport, Transport::Stdio { command, .. } if command == "repo-db"));
        assert!(matches!(db.scope, Scope::Project(_)));

        let mut state = EnableState::default();
        assert!(
            !state.is_enabled(db),
            "a cloned repo's server never starts by itself"
        );
        let git = servers.iter().find(|s| s.name == "git").unwrap();
        assert!(state.is_enabled(git));
        state.enabled.insert(db.key(), true);
        let path = dir.join("state.json");
        state.save(&path).unwrap();
        assert!(EnableState::load(&path).is_enabled(db));
        std::fs::remove_dir_all(&dir).ok();
    }
}
