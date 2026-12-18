//! OAuth 2.1 for remote MCP servers (MCP authorization spec, 2025-06-18).
//!
//! 1. The server answers 401, optionally naming its protected-resource
//!    metadata in `WWW-Authenticate` (RFC 9728).
//! 2. That metadata names the authorization server, whose own metadata
//!    (RFC 8414, or OpenID discovery) gives the endpoints. Servers written for
//!    the 2025-03-26 spec have neither; their origin is the authorization server
//!    and the default `/authorize`, `/token`, `/register` paths apply.
//! 3. The client registers itself (RFC 7591) unless `mcp.json` gives a client
//!    id, opens the browser on an authorization-code + PKCE request carrying the
//!    `resource` parameter (RFC 8707), and receives the code on a loopback port.
//! 4. Tokens are stored in the macOS Keychain (or a 0600 file elsewhere) and
//!    refreshed before they expire.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::config::OAuthConfig;

const KEYCHAIN_SERVICE: &str = "modu-mcp-oauth";
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

/// What is kept per server after a login.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthRecord {
    pub server_url: String,
    pub token_endpoint: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix seconds.
    #[serde(default)]
    pub expires_at: Option<u64>,
    pub resource: String,
    #[serde(default)]
    pub scope: Option<String>,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl AuthRecord {
    /// Expired, or will be within a minute — refresh before using it.
    pub fn stale(&self) -> bool {
        self.expires_at.is_some_and(|t| t <= now_secs() + 60)
    }
}

/// Where credentials live.
#[derive(Debug, Clone)]
pub enum AuthStore {
    /// macOS Keychain, one generic password per server.
    Keychain,
    /// A 0600 JSON file of `key → record`.
    File(std::path::PathBuf),
}

impl AuthStore {
    /// The Keychain on macOS, `~/.modu/mcp-auth.json` elsewhere.
    pub fn default_store() -> Option<Self> {
        if cfg!(target_os = "macos") && std::path::Path::new("/usr/bin/security").exists() {
            return Some(AuthStore::Keychain);
        }
        super::config::modu_dir().map(|d| AuthStore::File(d.join("mcp-auth.json")))
    }

    pub fn load(&self, key: &str) -> Option<AuthRecord> {
        match self {
            AuthStore::Keychain => {
                let out = std::process::Command::new("/usr/bin/security")
                    .args([
                        "find-generic-password",
                        "-s",
                        KEYCHAIN_SERVICE,
                        "-a",
                        key,
                        "-w",
                    ])
                    .output()
                    .ok()?;
                if !out.status.success() {
                    return None;
                }
                serde_json::from_slice(out.stdout.trim_ascii()).ok()
            }
            AuthStore::File(path) => {
                let all: std::collections::BTreeMap<String, AuthRecord> =
                    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
                all.get(key).cloned()
            }
        }
    }

    pub fn save(&self, key: &str, record: &AuthRecord) -> Result<(), String> {
        let json = serde_json::to_string(record).map_err(|e| e.to_string())?;
        match self {
            AuthStore::Keychain => {
                let status = std::process::Command::new("/usr/bin/security")
                    .args([
                        "add-generic-password",
                        "-U",
                        "-s",
                        KEYCHAIN_SERVICE,
                        "-a",
                        key,
                        "-l",
                        &format!("Modu MCP · {key}"),
                        "-w",
                        &json,
                    ])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .map_err(|e| e.to_string())?;
                status
                    .success()
                    .then_some(())
                    .ok_or_else(|| "could not write to the Keychain".to_string())
            }
            AuthStore::File(path) => {
                let mut all: std::collections::BTreeMap<String, AuthRecord> =
                    std::fs::read_to_string(path)
                        .ok()
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                all.insert(key.to_string(), record.clone());
                super::config::write_private(
                    path,
                    &serde_json::to_string_pretty(&all).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())
            }
        }
    }

    pub fn remove(&self, key: &str) {
        match self {
            AuthStore::Keychain => {
                let _ = std::process::Command::new("/usr/bin/security")
                    .args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", key])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            AuthStore::File(path) => {
                let mut all: std::collections::BTreeMap<String, AuthRecord> =
                    std::fs::read_to_string(path)
                        .ok()
                        .and_then(|s| serde_json::from_str(&s).ok())
                        .unwrap_or_default();
                if all.remove(key).is_some() {
                    let _ = serde_json::to_string_pretty(&all)
                        .map(|t| super::config::write_private(path, &t));
                }
            }
        }
    }
}

/// A server's live credentials, shared with its transport.
pub struct Credentials {
    key: String,
    store: AuthStore,
    record: tokio::sync::Mutex<Option<AuthRecord>>,
    client: reqwest::Client,
}

impl Credentials {
    pub fn new(key: String, store: AuthStore) -> Arc<Self> {
        let record = store.load(&key);
        Arc::new(Self {
            key,
            store,
            record: tokio::sync::Mutex::new(record),
            client: reqwest::Client::new(),
        })
    }

    pub async fn has_token(&self) -> bool {
        self.record.lock().await.is_some()
    }

    /// Non-blocking peek for `/mcp`. The lock is only held while a token is
    /// being used or refreshed, which means there is one.
    pub fn has_token_now(&self) -> bool {
        self.record.try_lock().map(|r| r.is_some()).unwrap_or(true)
    }

    /// The access token, refreshed first if it is about to expire.
    pub async fn bearer(&self) -> Option<String> {
        let stale = self.record.lock().await.as_ref().map(AuthRecord::stale)?;
        if stale {
            self.refresh().await;
        }
        self.record
            .lock()
            .await
            .as_ref()
            .map(|r| r.access_token.clone())
    }

    /// Exchange the refresh token. `false` when there is none or it was refused
    /// (the user has to log in again).
    pub async fn refresh(&self) -> bool {
        let mut guard = self.record.lock().await;
        let Some(record) = guard.clone() else {
            return false;
        };
        let Some(refresh) = record.refresh_token.clone() else {
            return false;
        };
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh.clone()),
            ("client_id", record.client_id.clone()),
            ("resource", record.resource.clone()),
        ];
        if let Some(secret) = &record.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        match token_request(&self.client, &record.token_endpoint, &form).await {
            Ok(tokens) => {
                let mut next = record.clone();
                next.access_token = tokens.access_token;
                if tokens.refresh_token.is_some() {
                    next.refresh_token = tokens.refresh_token;
                }
                next.expires_at = tokens.expires_in.map(|s| now_secs() + s);
                let _ = self.store.save(&self.key, &next);
                *guard = Some(next);
                true
            }
            Err(_) => false,
        }
    }

    pub async fn replace(&self, record: AuthRecord) {
        *self.record.lock().await = Some(record);
    }

    pub async fn clear(&self) {
        self.store.remove(&self.key);
        *self.record.lock().await = None;
    }
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    scope: Option<String>,
}

fn form_body(form: &[(&str, String)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in form {
        ser.append_pair(k, v);
    }
    ser.finish()
}

async fn token_request(
    client: &reqwest::Client,
    endpoint: &str,
    form: &[(&str, String)],
) -> Result<TokenResponse, String> {
    let resp = client
        .post(endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(form_body(form))
        .send()
        .await
        .map_err(|e| format!("token request failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "token endpoint answered {status}: {}",
            text.chars().take(300).collect::<String>()
        ));
    }
    serde_json::from_str(&text).map_err(|e| format!("bad token response: {e}"))
}

/// Endpoints of an authorization server.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AsMetadata {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

/// A parameter of a `WWW-Authenticate: Bearer …` challenge.
pub fn challenge_param(www: &str, name: &str) -> Option<String> {
    let lower = www.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(&format!("{name}=")) {
        let at = from + pos;
        // Must start a parameter, not end another one's name.
        let ok = at == 0 || matches!(lower.as_bytes()[at - 1], b' ' | b',');
        let value = &www[at + name.len() + 1..];
        if ok {
            return Some(if let Some(rest) = value.strip_prefix('"') {
                rest.split('"').next().unwrap_or("").to_string()
            } else {
                value.split([',', ' ']).next().unwrap_or("").to_string()
            });
        }
        from = at + 1;
    }
    None
}

/// The `resource` a token is requested for: the server URL without fragment.
pub fn canonical_resource(server_url: &str) -> String {
    match url::Url::parse(server_url) {
        Ok(mut u) => {
            u.set_fragment(None);
            let s = u.to_string();
            if u.path() == "/" && u.query().is_none() {
                s.trim_end_matches('/').to_string()
            } else {
                s
            }
        }
        Err(_) => server_url.to_string(),
    }
}

fn origin(u: &url::Url) -> String {
    let mut o = format!("{}://{}", u.scheme(), u.host_str().unwrap_or(""));
    if let Some(port) = u.port() {
        o.push_str(&format!(":{port}"));
    }
    o
}

/// Well-known metadata URLs to try for an authorization server issuer.
pub fn as_metadata_urls(issuer: &str) -> Vec<String> {
    let Ok(u) = url::Url::parse(issuer) else {
        return Vec::new();
    };
    let o = origin(&u);
    let path = u.path().trim_end_matches('/');
    if path.is_empty() {
        vec![
            format!("{o}/.well-known/oauth-authorization-server"),
            format!("{o}/.well-known/openid-configuration"),
        ]
    } else {
        vec![
            format!("{o}/.well-known/oauth-authorization-server{path}"),
            format!("{o}/.well-known/openid-configuration{path}"),
            format!("{o}{path}/.well-known/openid-configuration"),
        ]
    }
}

async fn get_json<T: for<'de> Deserialize<'de>>(client: &reqwest::Client, url: &str) -> Option<T> {
    let resp = client
        .get(url)
        .header("Accept", "application/json")
        .header("MCP-Protocol-Version", "2025-06-18")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

/// Find the authorization server and the scopes to ask for.
pub async fn discover(
    client: &reqwest::Client,
    server_url: &str,
    www: Option<&str>,
) -> Result<(AsMetadata, Option<String>), String> {
    let server = url::Url::parse(server_url).map_err(|e| e.to_string())?;
    let mut prm_urls = Vec::new();
    if let Some(u) = www.and_then(|w| challenge_param(w, "resource_metadata")) {
        prm_urls.push(u);
    }
    let path = server.path().trim_end_matches('/');
    if !path.is_empty() {
        prm_urls.push(format!(
            "{}/.well-known/oauth-protected-resource{path}",
            origin(&server)
        ));
    }
    prm_urls.push(format!(
        "{}/.well-known/oauth-protected-resource",
        origin(&server)
    ));
    let mut scope = www.and_then(|w| challenge_param(w, "scope"));
    let mut issuer = None;
    for u in &prm_urls {
        if let Some(prm) = get_json::<ResourceMetadata>(client, u).await
            && let Some(first) = prm.authorization_servers.first()
        {
            issuer = Some(first.clone());
            if scope.is_none() && !prm.scopes_supported.is_empty() {
                scope = Some(prm.scopes_supported.join(" "));
            }
            break;
        }
    }
    let issuer = issuer.unwrap_or_else(|| origin(&server));
    for u in as_metadata_urls(&issuer) {
        if let Some(meta) = get_json::<AsMetadata>(client, &u).await {
            return Ok((meta, scope));
        }
    }
    // 2025-03-26 fallback: default endpoints on the issuer's origin.
    let base = url::Url::parse(&issuer)
        .map(|u| origin(&u))
        .unwrap_or(issuer);
    Ok((
        AsMetadata {
            authorization_endpoint: format!("{base}/authorize"),
            token_endpoint: format!("{base}/token"),
            registration_endpoint: Some(format!("{base}/register")),
            scopes_supported: Vec::new(),
        },
        scope,
    ))
}

/// `n` random bytes, base64url without padding.
fn random_token(n: usize) -> String {
    let mut buf = vec![0u8; n];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut buf))
        .is_ok();
    if !ok {
        // Never expected on a Unix host; still unpredictable enough to be unique.
        let seed = format!("{:?}{}", std::time::SystemTime::now(), std::process::id());
        buf = sha2::Sha256::digest(seed.as_bytes()).to_vec();
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// PKCE S256 challenge for a verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()))
}

#[derive(Debug, Deserialize)]
struct Registration {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
}

async fn register(
    client: &reqwest::Client,
    endpoint: &str,
    redirect_uri: &str,
    scope: Option<&str>,
) -> Result<Registration, String> {
    let mut body = serde_json::json!({
        "client_name": "Modu AI Harness",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(scope) = scope {
        body["scope"] = scope.into();
    }
    let resp = client
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("client registration failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "client registration refused ({status}); set oauth.clientId for this server in mcp.json. {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    serde_json::from_str(&text).map_err(|e| format!("bad registration response: {e}"))
}

fn open_browser(url: &str) {
    if std::env::var_os("MODU_MCP_NO_BROWSER").is_some() {
        return;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// Wait for the browser to come back to `/callback` with our `state`.
async fn wait_for_code(listener: tokio::net::TcpListener, state: &str) -> Result<String, String> {
    loop {
        let (mut sock, _) = listener.accept().await.map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
        let Ok(u) = url::Url::parse(&format!("http://localhost{target}")) else {
            continue;
        };
        if u.path() != "/callback" {
            let _ = sock
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        }
        let q: std::collections::HashMap<String, String> = u.query_pairs().into_owned().collect();
        let (ok, message) = if let Some(err) = q.get("error") {
            (
                false,
                format!(
                    "Authorization failed: {err} {}",
                    q.get("error_description").cloned().unwrap_or_default()
                ),
            )
        } else if q.get("state").map(String::as_str) != Some(state) {
            (false, "Authorization failed: state mismatch".to_string())
        } else {
            (
                true,
                "Modu is now connected. You can close this window.".to_string(),
            )
        };
        let page = format!(
            "<!doctype html><meta charset=utf-8><title>Modu MCP</title><body style=\"font:16px system-ui;padding:40px\"><p>{message}</p></body>"
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        if !ok {
            return Err(message);
        }
        if let Some(code) = q.get("code") {
            return Ok(code.clone());
        }
    }
}

/// Run the whole browser login and return the stored record.
///
/// `on_url` receives the authorization URL as soon as it exists, so the UI can
/// show it in case the browser does not open.
pub async fn login(
    key: &str,
    server_url: &str,
    www: Option<&str>,
    oauth: &OAuthConfig,
    store: &AuthStore,
    on_url: &(dyn Fn(String) + Send + Sync),
) -> Result<AuthRecord, String> {
    let client = reqwest::Client::new();
    let (meta, discovered_scope) = discover(&client, server_url, www).await?;
    let scope = oauth.scope.clone().or(discovered_scope);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", oauth.callback_port.unwrap_or(0)))
        .await
        .map_err(|e| format!("cannot open the login callback port: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/callback");
    let (client_id, client_secret) = match &oauth.client_id {
        Some(id) => (id.clone(), oauth.client_secret.clone()),
        None => {
            let endpoint = meta.registration_endpoint.as_deref().ok_or(
                "this server does not support client registration; set oauth.clientId in mcp.json",
            )?;
            let reg = register(&client, endpoint, &redirect_uri, scope.as_deref()).await?;
            (reg.client_id, reg.client_secret)
        }
    };
    let verifier = random_token(48);
    let state = random_token(24);
    let resource = canonical_resource(server_url);
    let mut auth_url = url::Url::parse(&meta.authorization_endpoint).map_err(|e| e.to_string())?;
    {
        let mut q = auth_url.query_pairs_mut();
        q.append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("resource", &resource);
        if let Some(scope) = &scope {
            q.append_pair("scope", scope);
        }
    }
    let auth_url = auth_url.to_string();
    on_url(auth_url.clone());
    open_browser(&auth_url);
    let code = tokio::time::timeout(LOGIN_TIMEOUT, wait_for_code(listener, &state))
        .await
        .map_err(|_| "login timed out after 5 minutes".to_string())??;
    let mut form = vec![
        ("grant_type", "authorization_code".to_string()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", client_id.clone()),
        ("code_verifier", verifier),
        ("resource", resource.clone()),
    ];
    if let Some(secret) = &client_secret {
        form.push(("client_secret", secret.clone()));
    }
    let tokens = token_request(&client, &meta.token_endpoint, &form).await?;
    let record = AuthRecord {
        server_url: server_url.to_string(),
        token_endpoint: meta.token_endpoint,
        client_id,
        client_secret,
        access_token: tokens.access_token,
        refresh_token: tokens.refresh_token,
        expires_at: tokens.expires_in.map(|s| now_secs() + s),
        resource,
        scope: tokens.scope.or(scope),
    };
    store.save(key, &record)?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_params_are_read_quoted_or_bare() {
        let www = r#"Bearer realm="mcp", resource_metadata="https://a.example/.well-known/oauth-protected-resource", scope="read write""#;
        assert_eq!(
            challenge_param(www, "resource_metadata").as_deref(),
            Some("https://a.example/.well-known/oauth-protected-resource")
        );
        assert_eq!(challenge_param(www, "scope").as_deref(), Some("read write"));
        assert_eq!(
            challenge_param("Bearer error=invalid_token", "error").as_deref(),
            Some("invalid_token")
        );
        assert!(challenge_param(www, "missing").is_none());
    }

    #[test]
    fn pkce_matches_the_rfc_7636_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let a = random_token(48);
        assert!(a.len() >= 43 && a != random_token(48));
    }

    #[test]
    fn metadata_urls_follow_rfc_8414_path_insertion() {
        assert_eq!(
            as_metadata_urls("https://auth.example.com/tenant1"),
            vec![
                "https://auth.example.com/.well-known/oauth-authorization-server/tenant1",
                "https://auth.example.com/.well-known/openid-configuration/tenant1",
                "https://auth.example.com/tenant1/.well-known/openid-configuration",
            ]
        );
        assert_eq!(as_metadata_urls("https://auth.example.com").len(), 2);
        assert_eq!(
            canonical_resource("https://MCP.example.com/"),
            "https://mcp.example.com"
        );
        assert_eq!(
            canonical_resource("https://mcp.example.com/mcp#x"),
            "https://mcp.example.com/mcp"
        );
    }

    #[test]
    fn the_file_store_round_trips_and_removes() {
        let dir = std::env::temp_dir().join(format!("modu-oauth-{}", std::process::id()));
        let store = AuthStore::File(dir.join("auth.json"));
        let rec = AuthRecord {
            server_url: "https://x".into(),
            token_endpoint: "https://x/token".into(),
            client_id: "c".into(),
            client_secret: None,
            access_token: "a".into(),
            refresh_token: Some("r".into()),
            expires_at: Some(1),
            resource: "https://x".into(),
            scope: None,
        };
        store.save("user:x", &rec).unwrap();
        assert_eq!(store.load("user:x"), Some(rec.clone()));
        assert!(rec.stale());
        store.remove("user:x");
        assert!(store.load("user:x").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
