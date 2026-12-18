//! Credentials for model-provider requests.
//!
//! Codex subscription access is intentionally kept separate from API-key
//! profiles.  The access token belongs to the local subscription credential cache and is
//! loaded at request time, so it never needs to be copied into
//! `~/.modu/models.json` or sent across the model-profile wire message.

use std::path::PathBuf;

use serde::Deserialize;

/// How the provider authenticates a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// `Authorization: Bearer <api key>` (or Anthropic's `x-api-key`).
    #[default]
    ApiKey,
    /// The ChatGPT/Codex subscription credential cached by `codex login`.
    CodexSubscription,
}

impl AuthMode {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "codex" | "codex_subscription" | "codex-subscription" | "chatgpt" | "subscription" => {
                Self::CodexSubscription
            }
            _ => Self::ApiKey,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ApiKey => "api_key",
            Self::CodexSubscription => "codex_subscription",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ApiKey => "API key",
            Self::CodexSubscription => "Codex subscription",
        }
    }

    /// Load the credential only when the request is about to be sent.
    pub fn load(self) -> Result<Option<CodexCredentials>, String> {
        match self {
            Self::ApiKey => Ok(None),
            Self::CodexSubscription => load_codex_credentials().map(Some),
        }
    }

    pub fn credentials_available(self) -> bool {
        match self {
            Self::ApiKey => false,
            Self::CodexSubscription => load_codex_credentials().is_ok(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexCredentials {
    pub access_token: String,
    pub account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthFile {
    #[serde(default)]
    tokens: Option<AuthTokens>,
    /// Older/enterprise layouts may place the token at the top level.
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AuthTokens {
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    account_id: Option<String>,
}

/// Resolve the same cache location used by Codex CLI.
pub fn codex_auth_path() -> PathBuf {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join("auth.json");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
        .join("auth.json")
}

/// Parse an auth cache without exposing token contents in an error message.
pub fn parse_codex_auth(contents: &str) -> Result<CodexCredentials, String> {
    let file: AuthFile = serde_json::from_str(contents)
        .map_err(|_| "Codex auth cache is not valid JSON; run `codex login` again".to_string())?;
    let nested = file.tokens.unwrap_or(AuthTokens {
        access_token: None,
        account_id: None,
    });
    let access_token = file
        .access_token
        .or(nested.access_token)
        .filter(|v| !v.trim().is_empty());
    let account_id = file
        .account_id
        .or(nested.account_id)
        .filter(|v| !v.trim().is_empty());
    let Some(access_token) = access_token else {
        return Err("Codex subscription is not signed in; run `codex login`".to_string());
    };
    Ok(CodexCredentials {
        access_token,
        account_id,
    })
}

/// Read the local Codex auth cache. Token material is never included in the
/// returned error string.
pub fn load_codex_credentials() -> Result<CodexCredentials, String> {
    let path = codex_auth_path();
    let contents = std::fs::read_to_string(&path).map_err(|_| {
        format!(
            "Codex subscription is not signed in; run `codex login` (expected {})",
            path.display()
        )
    })?;
    parse_codex_auth(&contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_mode_accepts_the_ui_and_cli_spellings() {
        for spelling in ["codex", "codex-subscription", "chatgpt", "subscription"] {
            assert_eq!(AuthMode::parse(spelling), AuthMode::CodexSubscription);
        }
        assert_eq!(AuthMode::parse("api_key"), AuthMode::ApiKey);
    }

    #[test]
    fn nested_codex_tokens_are_parsed_without_losing_account_id() {
        let credentials = parse_codex_auth(
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"secret","account_id":"acct"}}"#,
        )
        .unwrap();
        assert_eq!(credentials.access_token, "secret");
        assert_eq!(credentials.account_id.as_deref(), Some("acct"));
    }

    #[test]
    fn missing_or_invalid_credentials_have_actionable_safe_errors() {
        let missing = parse_codex_auth(r#"{"tokens":{}}"#).unwrap_err();
        assert!(missing.contains("codex login"));
        assert!(!missing.contains("secret"));
        let invalid = parse_codex_auth("not-json").unwrap_err();
        assert!(invalid.contains("codex login"));
    }
}
