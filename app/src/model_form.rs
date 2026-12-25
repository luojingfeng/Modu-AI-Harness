//! Model form validation. Never derive Debug: a draft can hold a credential.
use modu_protocol::{ModelProfileView, ModelRowView};

pub struct Draft {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub protocol: String,
    pub context_window: String,
    pub auth_mode: String,
    pub api_key: String,
}

impl Draft {
    pub fn validate(
        self,
        rows: &[ModelRowView],
        overwrite_confirmed: bool,
    ) -> Result<ModelProfileView, String> {
        let name = self.name.trim();
        let model = self.model.trim();
        if name.is_empty() || name.len() > 128 || name.chars().any(char::is_control) {
            return Err("配置名称必填，最多 128 字节，且不能包含控制字符。".into());
        }
        if model.is_empty() || model.len() > 256 || model.chars().any(char::is_whitespace) {
            return Err("模型 ID 必填，最多 256 字节，且不能包含空白。".into());
        }
        let existing = rows.iter().find(|row| row.name.eq_ignore_ascii_case(name));
        if existing.is_some() && !overwrite_confirmed {
            return Err("已有同名配置，请明确确认覆盖后再保存并使用。".into());
        }
        let base = self.base_url.trim();
        if base.len() > 2048 || base.chars().any(char::is_whitespace) || base.contains('\\') {
            return Err("API Base URL 无效；请使用完整 HTTP(S) 地址。".into());
        }
        let url =
            url::Url::parse(base).map_err(|_| "API Base URL 无效；请使用完整 HTTP(S) 地址。")?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "URL 不允许包含账号密码、查询参数或片段；请使用独立 API Key 输入框。".into(),
            );
        }
        let local = match url.host() {
            Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            None => return Err("API Base URL 缺少主机名。".into()),
        };
        if url.scheme() != "https" && !(url.scheme() == "http" && local) {
            return Err("远程服务必须使用 HTTPS；仅 localhost / loopback 允许 HTTP。".into());
        }
        if !["openai", "anthropic", "responses"].contains(&self.protocol.as_str()) {
            return Err("请选择 OpenAI Chat、Responses 或 Anthropic 协议。".into());
        }
        if !["api_key", "codex_subscription"].contains(&self.auth_mode.as_str()) {
            return Err("请选择有效认证方式。".into());
        }
        let context_window = self
            .context_window
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| (1024..=16_777_216).contains(n))
            .ok_or("上下文窗口必须为 1024–16777216 之间的整数。")?;
        let key = self.api_key.trim();
        if key.len() > 16384
            || key.chars().any(char::is_whitespace)
            || key.chars().any(char::is_control)
        {
            return Err("API Key 格式无效：不得包含空白或控制字符，且不能超过 16 KiB。".into());
        }
        if self.auth_mode == "codex_subscription" {
            if url.as_str().trim_end_matches('/') != "https://chatgpt.com/backend-api/codex"
                || self.protocol != "responses"
            {
                return Err("本机 Codex 登录仅支持官方 https://chatgpt.com/backend-api/codex 端点及 Responses 协议。".into());
            }
            if !key.is_empty() {
                return Err("本机 Codex 登录不接受 API Key，请清空密钥后再保存。".into());
            }
        } else if key.is_empty() {
            let saved = existing
                .filter(|row| row.saved && row.ready && row.auth_mode == "api_key")
                .ok_or("新配置或未配置凭据的模型需要输入 API Key。")?;
            let old_url = url::Url::parse(&saved.base_url)
                .map_err(|_| "原服务地址无效，请重新输入 API Key。")?;
            if old_url.origin() != url.origin() {
                return Err(
                    "服务地址已更换，请重新输入 API Key；不会向新端点自动转移旧密钥。".into(),
                );
            }
        }
        Ok(ModelProfileView {
            name: name.to_owned(),
            base_url: url.as_str().trim_end_matches('/').to_owned(),
            api_key: key.to_owned(),
            model: model.to_owned(),
            protocol: self.protocol,
            context_window,
            auth_mode: self.auth_mode,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn draft() -> Draft {
        Draft {
            name: "custom".into(),
            base_url: "https://example.test/v1".into(),
            model: "test-model".into(),
            protocol: "openai".into(),
            context_window: "128000".into(),
            auth_mode: "api_key".into(),
            api_key: "fake-key".into(),
        }
    }
    fn row() -> ModelRowView {
        ModelRowView {
            name: "custom".into(),
            base_url: "https://example.test/v1".into(),
            model: "old-model".into(),
            protocol: "openai".into(),
            context_window: 128000,
            auth_mode: "api_key".into(),
            ready: true,
            saved: true,
            active: false,
        }
    }
    #[test]
    fn validates_fields_and_local_http_without_echoing_secrets() {
        assert!(draft().validate(&[], false).is_ok());
        for url in [
            "http://localhost:8000/v1",
            "http://127.0.0.1:1234",
            "http://[::1]:8080/v1",
        ] {
            let mut d = draft();
            d.base_url = url.into();
            assert!(d.validate(&[], false).is_ok());
        }
        for url in [
            "http://remote.test",
            "https://user:secret@host.test",
            "https://host.test?key=secret",
            "https://host.test/#secret",
            "file:///tmp/model",
        ] {
            let mut d = draft();
            d.base_url = url.into();
            let error = d.validate(&[], false).unwrap_err();
            assert!(!error.contains("secret"));
        }
        let mut d = draft();
        d.context_window = "0".into();
        assert!(d.validate(&[], false).is_err());
    }
    #[test]
    fn overwrite_and_key_preservation_are_explicit_and_origin_bound() {
        assert!(
            draft()
                .validate(&[row()], false)
                .unwrap_err()
                .contains("覆盖")
        );
        let mut d = draft();
        d.api_key.clear();
        assert!(d.validate(&[row()], true).is_ok());
        let mut d = draft();
        d.api_key.clear();
        d.base_url = "https://other.test".into();
        assert!(d.validate(&[row()], true).unwrap_err().contains("重新输入"));
        let mut d = draft();
        d.api_key.clear();
        assert!(d.validate(&[], false).is_err());
        let mut d = draft();
        d.name = "CUSTOM".into();
        assert!(d.validate(&[row()], false).is_err());
    }
    #[test]
    fn subscription_credentials_never_go_to_custom_endpoints() {
        let mut d = draft();
        d.auth_mode = "codex_subscription".into();
        d.api_key.clear();
        d.protocol = "responses".into();
        assert!(d.validate(&[], false).is_err());
        let mut d = draft();
        d.auth_mode = "codex_subscription".into();
        d.api_key.clear();
        d.protocol = "responses".into();
        d.base_url = "https://chatgpt.com/backend-api/codex".into();
        assert!(d.validate(&[], false).is_ok());
    }

    #[test]
    fn rejects_invalid_protocol_limits_and_missing_stored_credentials() {
        let mut d = draft();
        d.protocol = "unknown".into();
        assert!(d.validate(&[], false).is_err());
        let mut d = draft();
        d.auth_mode = "unknown".into();
        assert!(d.validate(&[], false).is_err());
        for value in ["-1", "0", "999999999999999999999999", "16777217"] {
            let mut d = draft();
            d.context_window = value.into();
            assert!(d.validate(&[], false).is_err());
        }
        let mut d = draft();
        d.api_key = "part\nsecret".into();
        assert!(d.validate(&[], false).is_err());
        let mut d = draft();
        d.api_key.clear();
        let mut existing = row();
        existing.ready = false;
        assert!(d.validate(&[existing], true).is_err());
    }
}
