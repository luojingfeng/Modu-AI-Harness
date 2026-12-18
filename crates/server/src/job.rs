//! 宿主调度的独立任务服务：版本化 JSON 行协议，不经过 ACP。
//! 每个进程只持有一个任务的模型网关令牌和沙箱；多轮沿用同一 Agent。
use base64::Engine;
use modu_cli::{Agent, Client, Config};
use modu_provider::ChatBlock;
use modu_tools::ToolProfile;
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

const MAX_FRAME: usize = 32 * 1024 * 1024;

fn subagent_limits(lookup: impl Fn(&str) -> Option<String>) -> io::Result<(usize, u32)> {
    let parse = |name, default, maximum| -> io::Result<u32> {
        match lookup(name) {
            None => Ok(default),
            Some(value) => value
                .parse::<u32>()
                .ok()
                .filter(|n| *n <= maximum)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid {name}"))
                }),
        }
    };
    let siblings = parse("MODU_JOB_SUBAGENT_CONCURRENCY", 3, 3)?;
    if siblings == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "subagent concurrency must be positive",
        ));
    }
    Ok((siblings as usize, parse("MODU_JOB_SUBAGENT_DEPTH", 2, 2)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u32,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    prompt: String,
    #[serde(default)]
    images: Vec<Image>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    allow_shell: bool,
    /// Host-only: restore this persisted session (first request only). Requires
    /// MODU_JOB_SESSIONS_DIR. A failed restore is an explicit error, never a
    /// silent fresh session.
    #[serde(default)]
    resume_session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    mime: String,
    data: String,
}

fn emit(value: Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn model_request_error(id: u64, error: &modu_cli::AgentError, secret: &str) -> Value {
    let message = error.to_string().replace(secret, "[REDACTED]");
    json!({"type":"error", "id":id, "code":"model_request_failed", "message":message,
        "context":error.failure_context()})
}

pub async fn serve() -> io::Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut agent: Option<Agent> = None;
    let mut scope = None;
    let mut secret = String::new();
    let mut audit_info: Option<Value> = None;
    loop {
        let mut line = Vec::new();
        let count = (&mut input)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut line)
            .await?;
        if count == 0 {
            return Ok(());
        }
        if count > MAX_FRAME || !line.ends_with(b"\n") {
            emit(json!({"type":"error", "id":0, "code":"frame_too_large"}))?;
            return Ok(());
        }
        let req: Request = match serde_json::from_slice(&line) {
            Ok(req) => req,
            Err(_) => {
                emit(json!({"type":"error", "id":0, "code":"invalid_request"}))?;
                continue;
            }
        };
        if req.version != 1 {
            emit(json!({"type":"error", "id":req.id, "code":"unsupported_protocol"}))?;
            continue;
        }
        let cwd = req.cwd.unwrap_or(std::env::current_dir()?);
        if req.prompt.trim().is_empty()
            || !cwd.is_absolute()
            || !cwd.is_dir()
            || req.images.len() > 8
        {
            emit(json!({"type":"error", "id":req.id, "code":"invalid_request"}))?;
            continue;
        }
        let mut images = Vec::new();
        let mut bytes = 0;
        let mut invalid = false;
        for image in req.images {
            match base64::engine::general_purpose::STANDARD.decode(&image.data) {
                Ok(raw)
                    if ChatBlock::is_supported_image(&image.mime)
                        && raw.len() <= 8 * 1024 * 1024 =>
                {
                    bytes += raw.len();
                    images.push(ChatBlock::image(&image.mime, &raw));
                }
                _ => {
                    invalid = true;
                    break;
                }
            }
        }
        if invalid || bytes > 16 * 1024 * 1024 {
            emit(json!({"type":"error", "id":req.id, "code":"invalid_image"}))?;
            continue;
        }
        if let Some(existing) = &scope {
            if existing != &(cwd.clone(), req.allow_shell) {
                emit(json!({"type":"error", "id":req.id, "code":"session_scope_changed"}))?;
                continue;
            }
            if req.resume_session_id.is_some() {
                emit(json!({"type":"error", "id":req.id, "code":"invalid_request"}))?;
                continue;
            }
        } else {
            let config = Config::from_env().map_err(io::Error::other)?;
            if !config.is_ready() {
                emit(json!({"type":"error", "id":req.id, "code":"model_not_configured"}))?;
                continue;
            }
            secret = config.api_key.clone();
            let client = Client::new(&config.base_url, &config.api_key)
                .map(|c| {
                    c.with_auth_mode(config.auth_mode())
                        .with_max_retries(config.retry_max)
                })
                .map_err(io::Error::other)?;
            let profile = if req.allow_shell {
                ToolProfile::JobReadShell
            } else {
                ToolProfile::JobReadOnly
            };
            let mut new_agent = Agent::with_profile(config, cwd.clone(), Arc::new(client), profile)
                .map_err(io::Error::other)?;
            // Persistence/resume first: resume replaces the agent, and the job
            // audit must only record this process's requests.
            let sessions = std::env::var_os("MODU_JOB_SESSIONS_DIR").map(PathBuf::from);
            match (&sessions, &req.resume_session_id) {
                (Some(dir), Some(id)) => {
                    if let Err(error) = new_agent.resume_session_at(dir, id, &cwd) {
                        let code = if error.contains("damaged") {
                            "resume_damaged"
                        } else {
                            "resume_unavailable"
                        };
                        emit(
                            json!({"type":"error","id":req.id,"code":code,"message":error.replace(&secret,"[REDACTED]")}),
                        )?;
                        continue;
                    }
                }
                (None, Some(_)) => {
                    emit(
                        json!({"type":"error","id":req.id,"code":"resume_unavailable","message":"MODU_JOB_SESSIONS_DIR is not set"}),
                    )?;
                    continue;
                }
                (Some(dir), None) => {
                    if let Err(error) = new_agent.start_persistent_session(dir) {
                        emit(
                            json!({"type":"error","id":req.id,"code":"session_log_failed","message":error.replace(&secret,"[REDACTED]")}),
                        )?;
                        continue;
                    }
                }
                (None, None) => {}
            }
            if let Some(directory) = std::env::var_os("MODU_JOB_AUDIT_DIR") {
                match new_agent.enable_job_audit(&PathBuf::from(directory), &secret) {
                    Ok(info) => audit_info = Some(info),
                    Err(error) => {
                        emit(
                            json!({"type":"error","id":req.id,"code":"audit_log_failed","message":error.replace(&secret,"[REDACTED]")}),
                        )?;
                        continue;
                    }
                }
            }
            // 管理员配置经宿主环境传入；整个任务固定使用创建时的快照。
            let (siblings, depth) = subagent_limits(|name| std::env::var(name).ok())?;
            new_agent.set_swarm_limits(Some(siblings.pow(depth)), None, Some(depth));
            new_agent.set_subagent_parent_limit(siblings);
            // The job protocol keeps its lifetime spawn budget (interactive
            // sessions count concurrent children instead).
            new_agent.set_subagent_quota_mode(modu_core::QuotaMode::Lifetime);
            new_agent.set_unattended();
            scope = Some((cwd, req.allow_shell));
            agent = Some(new_agent);
        }
        let id = req.id;
        if let Err(error) = agent
            .as_ref()
            .unwrap()
            .job_audit_status(id, "running", None)
        {
            emit(
                json!({"type":"error","id":id,"code":"audit_log_failed","message":error.replace(&secret,"[REDACTED]")}),
            )?;
            continue;
        }
        if let Some(info) = &audit_info {
            emit(json!({"type":"audit","id":id,"status":"running","audit":info}))?;
        }
        emit(json!({"type":"started", "id":id, "version":1}))?;
        let mut on_text = |chunk: &str| {
            let text = if secret.is_empty() {
                chunk.to_string()
            } else {
                chunk.replace(&secret, "[REDACTED]")
            };
            // 进度不混入最终 JSON；单个通知也有明确边界。
            let _ = emit(json!({"type":"progress", "id":id, "text":text}));
        };
        let outcome = agent
            .as_mut()
            .unwrap()
            .send_with_images(&req.prompt, images, &mut on_text)
            .await;
        let audit_error = agent.as_ref().unwrap().job_audit_failure();
        let audit_status = if outcome.is_ok() && audit_error.is_none() {
            "complete"
        } else {
            "failed"
        };
        let context = outcome
            .as_ref()
            .err()
            .and_then(|error| error.failure_context());
        let archive = agent.as_ref().unwrap().job_audit_status_with_context(
            id,
            audit_status,
            if audit_error.is_some() {
                Some("audit_log_failed")
            } else if outcome.is_err() {
                Some("model_request_failed")
            } else {
                None
            },
            context.as_ref(),
        );
        if let Some(error) = audit_error.or_else(|| archive.err()) {
            emit(
                json!({"type":"error","id":id,"code":"audit_log_failed","message":error.replace(&secret,"[REDACTED]")}),
            )?;
            continue;
        }
        if let Some(info) = &audit_info {
            emit(json!({"type":"audit","id":id,"status":audit_status,"audit":info}))?;
        }
        match outcome {
            Ok(done) => emit(json!({"type":"result", "id":id, "text":done.final_text,
                "input_tokens":done.stats.usage.input_tokens,
                "output_tokens":done.stats.usage.output_tokens}))?,
            Err(error) => {
                emit(model_request_error(id, &error, &secret))?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn job_error_keeps_actual_execute_context_without_trace() {
        let root = std::env::temp_dir().join(format!(
            "error-context-{}",
            modu_cli::persist::new_session_id()
        ));
        std::fs::create_dir(&root).unwrap();
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        provider.push_error(modu_provider::ClientError::RequestFailed {
            source: Box::new(modu_provider::ClientError::Status {
                code: 403,
                body: "PRIVATE_BODY fake-key".into(),
            }),
            metrics: modu_provider::FailureMetrics {
                transport: "sse",
                stage: modu_provider::RequestStage::Response,
                attempts: 1,
                submitted: true,
                request_bytes: Some(123),
                ..Default::default()
            },
        });
        let config = Config::from_lookup(|k| match k {
            "MODU_API_KEY" => Some("fake-key".into()),
            "MODU_MODEL" => Some("fake-model".into()),
            "MODU_BASE_URL" => Some("https://fake.invalid/PRIVATE_URL".into()),
            _ => None,
        })
        .unwrap();
        let mut agent = Agent::with_provider(config, root.clone(), provider.clone()).unwrap();
        agent
            .enable_job_audit(&root.join("audit"), "fake-key")
            .unwrap();
        let error = agent
            .send("SENSITIVE_PROMPT", &mut |_| {})
            .await
            .unwrap_err();
        let context = error.failure_context();
        agent
            .job_audit_status_with_context(
                7,
                "failed",
                Some("model_request_failed"),
                context.as_ref(),
            )
            .unwrap();
        let audit = std::fs::read_to_string(root.join("audit/audit-index.jsonl")).unwrap();
        let last: Value = serde_json::from_str(audit.lines().last().unwrap()).unwrap();
        let wire = model_request_error(7, &error, "fake-key");
        assert_eq!(last["context"], wire["context"]);
        assert_eq!(wire["code"], "model_request_failed");
        assert_eq!(
            wire["message"],
            "provider returned 403: PRIVATE_BODY [REDACTED]"
        );
        assert_eq!(provider.calls(), 1);
        assert_eq!(wire["context"]["request_purpose"], "execute", "{wire}");
        assert_eq!(wire["context"]["metrics"]["stage"], "response");
        assert_eq!(wire["context"]["metrics"]["request_bytes"], 123);
        let safe = wire["context"].to_string();
        for secret in [
            "PRIVATE_BODY",
            "fake-key",
            "PRIVATE_URL",
            "SENSITIVE_PROMPT",
        ] {
            assert!(!safe.contains(secret), "{safe}");
        }
        // Retain the private NAS audit fixture, including still-open archive descriptors.
    }

    #[test]
    fn job_error_unknown_context_is_null_and_message_is_compatible() {
        let error = modu_cli::AgentError::Refused("unchanged failure".into());
        let row = model_request_error(8, &error, "fake-key");
        assert_eq!(row["code"], "model_request_failed");
        assert_eq!(row["message"], "unchanged failure");
        assert!(row.get("context").unwrap().is_null());
        let raw = modu_cli::AgentError::Provider(modu_provider::ClientError::RequestFailed {
            source: Box::new(modu_provider::ClientError::Parse("no boundary".into())),
            metrics: Default::default(),
        });
        assert!(model_request_error(9, &raw, "fake-key")["context"].is_null());
    }

    #[test]
    fn legacy_job_request_remains_compatible_and_cannot_select_an_audit_path() {
        let old = r#"{"version":1,"id":1,"prompt":"read drawings","cwd":"/tmp","allow_shell":true,"images":[]}"#;
        assert!(serde_json::from_str::<Request>(old).is_ok());
        let injected = old.replace("\"version\":1", "\"audit_dir\":\"/outside\",\"version\":1");
        assert!(serde_json::from_str::<Request>(&injected).is_err());
    }
    #[test]
    fn job_subagent_settings_are_bounded_and_allow_disabling() {
        assert_eq!(subagent_limits(|_| None).unwrap(), (3, 2));
        assert_eq!(
            subagent_limits(|n| Some(if n.ends_with("DEPTH") { "0" } else { "2" }.into())).unwrap(),
            (2, 0)
        );
        for value in ["4", "-1", "bad"] {
            assert!(subagent_limits(|_| Some(value.into())).is_err());
        }
        assert!(subagent_limits(|_| Some("0".into())).is_err());
    }
}
