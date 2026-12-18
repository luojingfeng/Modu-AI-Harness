//! ACP (Agent Client Protocol) server.
//!
//! # Why Modu speaks this protocol
//!
//! MODU AI Linux's compute backend does **not** drive the agent
//! interactively. It treats it as a structured RPC service: spawn a
//! subprocess, issue commands over JSON-RPC on stdio, assemble the final
//! reply from the event stream, then validate against JSON Schema.
//!
//! Speaking this protocol means Modu can **drop in** for an ACP-capable
//! backend without changing a line.
//!
//! # Wire format
//!
//! ```text
//! → initialize     {protocolVersion, clientCapabilities, clientInfo}
//! ←                {protocolVersion:1, agentCapabilities:{promptCapabilities:{image}}}
//! → session/new    {cwd, mcpServers}                ⇒ {sessionId}
//! → session/prompt {sessionId, prompt:[{type:text,text}|{type:image,...}]}
//! ← notification   {method:"_jcode/server_event", params:{sessionId, event:{...}}}
//! →                ⇒ {stopReason:"end_turn"}
//! → session/close  {sessionId}
//! ```
//!
//! # Two easy mistakes
//!
//! 1. **The reply is only the last-round text** (`tool_start` clears the
//!    accumulator). Using the full text mixes tool asides into the
//!    business JSON, and Schema validation will fail.
//!    See `DriveResult::final_text` on the [`modu_core`] side.
//! 2. **Aside and reply are two streams**. Tool-call hints and result
//!    previews are for humans and must never enter the reply. Here only
//!    model body text becomes `text_replace`.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use modu_tools::ToolProfile;

use modu_provider::ChatBlock;

use crate::agent::Agent;
use crate::config::Config;

/// Protocol version. ACP clients compare it and refuse on mismatch.
const ACP_PROTOCOL_VERSION: u32 = 1;

// ── wire types ──

#[derive(Debug, Deserialize)]
struct Request {
    #[serde(default)]
    id: Option<serde_json::Value>,
    method: String,
    #[serde(default)]
    params: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct Response {
    jsonrpc: &'static str,
    id: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
struct RpcError {
    code: i32,
    message: String,
}

#[derive(Debug, Serialize)]
struct Notification {
    jsonrpc: &'static str,
    method: &'static str,
    params: serde_json::Value,
}

/// An event besides SSE: ACP pushes streaming deltas as JSON-RPC notifications.
fn server_event(session_id: &str, event: serde_json::Value) -> Notification {
    Notification {
        jsonrpc: "2.0",
        method: "_jcode/server_event",
        params: serde_json::json!({ "sessionId": session_id, "event": event }),
    }
}

/// One input block in `session/prompt`.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum PromptBlock {
    #[serde(rename = "text")]
    Text { text: String },
    /// Image block. Fields are kept for **counting and errors** — this
    /// implementation does not decode them for display.
    ///
    /// Kept rather than ignored with `#[serde(other)]` so error messages
    /// can say how many images arrived and of what type, which caller
    /// is sending pictures.
    #[serde(rename = "image")]
    Image {
        #[serde(rename = "mimeType", default)]
        #[allow(dead_code)]
        mime_type: String,
        #[serde(default)]
        #[allow(dead_code)]
        data: String,
    },
}

/// Split prompt blocks: join text into one message, decode images into blocks.
///
/// Unknown image types **hard-fail** rather than skip: skipping lets the
/// model think it can see, then answer from imagination, with no sign of
/// that on the delivered output.
fn render_prompt(blocks: &[PromptBlock]) -> Result<(String, Vec<ChatBlock>), String> {
    use base64::Engine as _;

    let mut text = String::new();
    let mut images = Vec::new();
    for b in blocks {
        match b {
            PromptBlock::Text { text: t } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            PromptBlock::Image { mime_type, data } => {
                let mime = if mime_type.is_empty() {
                    "image/png"
                } else {
                    mime_type
                };
                if !ChatBlock::is_supported_image(mime) {
                    return Err(format!(
                        "unsupported image type `{mime}`. supported: png / jpeg / gif / webp. \
                         sending it would only come back as a vague 400; better to say so here."
                    ));
                }
                let raw = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|e| format!("image base64 decode failed: {e}"))?;
                images.push(ChatBlock::image(mime, &raw));
            }
        }
    }
    Ok((text, images))
}

/// Session state.
struct Session {
    agent: Agent,
}

/// ACP server.
pub struct AcpServer {
    sessions: HashMap<String, Session>,
    next_session: u64,
    cwd: PathBuf,
    config: Config,
    /// Whether the model may run a shell. Corresponds to `--tools bash,read`.
    allow_shell: bool,
    yolo: bool,
    failover: Option<std::sync::Arc<crate::failover::FailoverRouter>>,
}

impl AcpServer {
    pub fn new(config: Config, cwd: PathBuf, allow_shell: bool) -> Self {
        Self {
            sessions: HashMap::new(),
            next_session: 1,
            cwd,
            config,
            allow_shell,
            yolo: false,
            failover: None,
        }
    }

    /// Tool profile for this session.
    ///
    /// Shell only with `--tools bash,read`; everything else is read-only —
    /// this is where "what it can do is the caller's decision" lands.
    fn profile(&self) -> ToolProfile {
        if self.allow_shell {
            ToolProfile::ReadShell
        } else {
            ToolProfile::ReadOnly
        }
    }

    fn handle(&mut self, req: Request) -> Result<serde_json::Value, RpcError> {
        match req.method.as_str() {
            "initialize" => Ok(serde_json::json!({
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "agentCapabilities": { "promptCapabilities": { "image": true } },
            })),

            "session/new" => {
                let id = format!("modu-{}", self.next_session);
                self.next_session += 1;
                let profile = self.profile();
                let client = std::sync::Arc::new(
                    modu_provider::Client::new(&self.config.base_url, &self.config.api_key)
                        .map(|client| client.with_auth_mode(self.config.auth_mode()))
                        .map_err(|e| RpcError {
                            code: -32000,
                            message: e.to_string(),
                        })?,
                );
                let mut agent =
                    Agent::with_profile(self.config.clone(), self.cwd.clone(), client, profile)
                        .map_err(|e| RpcError {
                            code: -32000,
                            message: e.to_string(),
                        })?;
                if let Some(router) = &self.failover {
                    let _ = agent.apply_failover_group(std::sync::Arc::clone(router));
                }
                // ACP is an unattended channel: no interactive approval, so
                // out-of-bounds work is denied by default.
                agent.set_unattended();
                agent.set_yolo(self.yolo);
                // ACP hands MCP servers over per session (`mcpServers`); they
                // are used as given and never written to the user's config.
                let servers = acp_mcp_servers(req.params.get("mcpServers"));
                if !servers.is_empty() {
                    agent.enable_mcp_servers(servers);
                }
                self.sessions.insert(id.clone(), Session { agent });
                Ok(serde_json::json!({ "sessionId": id }))
            }

            "session/close" => {
                let id = req
                    .params
                    .get("sessionId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.sessions.remove(id);
                Ok(serde_json::json!({}))
            }

            other => Err(RpcError {
                code: -32601,
                message: format!("method not implemented: {other}"),
            }),
        }
    }
}

/// Read flags such as `--tools` and decide whether to allow a shell.
///
/// The backend passes a long list of private flags. Modu neither
/// knows nor needs them — pick the two that matter, ignore the rest.
/// **Must not error on unknown flags**: any argument change would
/// then break the drop-in.
fn parse_flags(args: &[String]) -> (bool, Option<String>) {
    let mut allow_shell = false;
    let mut model = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            // `--tools bash,read` enables shell; `--tool-profile none` does not.
            "--tools" => {
                if let Some(v) = it.next() {
                    allow_shell = v.split(',').any(|t| t.trim() == "bash");
                }
            }
            "--model" => model = it.next().cloned(),
            _ => {}
        }
    }
    (allow_shell, model)
}

/// Run the ACP server until stdin closes.
pub async fn serve(args: Vec<String>) -> std::io::Result<()> {
    let (allow_shell, model) = parse_flags(&args);

    let base_config = Config::from_env().expect("config construction does not fail");
    let store = crate::models::ModelStore::open_default();
    let (mut config, mut failover) = store.apply_startup(&base_config);
    if !config.is_ready() {
        // Must land where the client can read it: ACP stdout is JSON-RPC only.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no model configured; run `modu` and `/model setup`",
        ));
    }
    if let Some(m) = model {
        if let Some(group) = store.get_group(&m)
            && let Ok(router) = store.build_router(group)
        {
            let (_, first) = router.current_route();
            config = first.profile.apply_to(&config);
            failover = Some(router);
        } else {
            config.model = m;
            failover = None;
        }
    }

    let cwd = std::env::current_dir()?;
    let mut server = AcpServer::new(config, cwd, allow_shell);
    server.yolo = args.iter().any(|arg| arg == "--yolo");
    server.failover = failover;

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            // Malformed input must not take down the whole server: reply
            // with an error and keep reading.
            Err(e) => {
                write_json(
                    &mut stdout,
                    &Response {
                        jsonrpc: "2.0",
                        id: serde_json::Value::Null,
                        result: None,
                        error: Some(RpcError {
                            code: -32700,
                            message: e.to_string(),
                        }),
                    },
                )
                .await?;
                continue;
            }
        };

        let Some(id) = req.id.clone() else {
            continue; // notification, no reply
        };

        if req.method == "session/prompt" {
            run_prompt(&mut server, &req, &id, &mut stdout).await?;
            continue;
        }

        let (result, error) = match server.handle(req) {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        };
        write_json(
            &mut stdout,
            &Response {
                jsonrpc: "2.0",
                id,
                result,
                error,
            },
        )
        .await?;
    }
    Ok(())
}

/// Run one `session/prompt` round, turning streamed text into ACP notifications.
async fn run_prompt(
    server: &mut AcpServer,
    req: &Request,
    id: &serde_json::Value,
    out: &mut tokio::io::Stdout,
) -> std::io::Result<()> {
    let session_id = req
        .params
        .get("sessionId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let blocks: Vec<PromptBlock> = req
        .params
        .get("prompt")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    let (prompt, images) = match render_prompt(&blocks) {
        Ok(v) => v,
        Err(e) => {
            return write_json(
                out,
                &Response {
                    jsonrpc: "2.0",
                    id: id.clone(),
                    result: None,
                    error: Some(RpcError {
                        code: -32003,
                        message: e,
                    }),
                },
            )
            .await;
        }
    };

    let Some(session) = server.sessions.get_mut(&session_id) else {
        return write_json(
            out,
            &Response {
                jsonrpc: "2.0",
                id: id.clone(),
                result: None,
                error: Some(RpcError {
                    code: -32001,
                    message: "unknown session".into(),
                }),
            },
        )
        .await;
    };

    // Asides (tool-call hints, result previews) **do not enter the reply**,
    // so they are dropped here — turning them into events would fail the
    // backend's JSON validation.
    let mut sink = |chunk: &str| {
        let _ = chunk;
    };

    // `/goal …`, `/goal resume` and `/research …` run the goal loop to its end and
    // answer with one final reply, like any other prompt; everything else is one turn.
    let result = match goal_command(&prompt) {
        Some(command) => run_goal_command(&mut session.agent, command, &mut sink).await,
        None => session
            .agent
            .send_with_images(&prompt, images, &mut sink)
            .await
            .map(|done| done.final_text),
    };

    match result {
        Ok(final_text) => {
            // The protocol wants the final reply as one complete text
            // (the backend assembles with text_replace semantics). Mid-stream
            // deltas are noise — only content after the last tool call is
            // the reply.
            write_json(
                out,
                &server_event(
                    &session_id,
                    serde_json::json!({
                        "type": "text_replace",
                        "text": final_text,
                    }),
                ),
            )
            .await?;
            write_json(
                out,
                &Response {
                    jsonrpc: "2.0",
                    id: id.clone(),
                    result: Some(serde_json::json!({ "stopReason": "end_turn" })),
                    error: None,
                },
            )
            .await
        }
        Err(e) => {
            write_json(
                out,
                &Response {
                    jsonrpc: "2.0",
                    id: id.clone(),
                    result: None,
                    error: Some(RpcError {
                        code: -32002,
                        message: e.to_string(),
                    }),
                },
            )
            .await
        }
    }
}

/// A goal-loop command typed as an ACP prompt.
#[derive(Debug, PartialEq, Eq)]
enum GoalCommand<'a> {
    Run(&'a str),
    Research(&'a str),
    Resume,
    /// Discard the checkpoint, then run the objective from scratch.
    Restart(&'a str),
    Discard,
}

fn goal_command(prompt: &str) -> Option<GoalCommand<'_>> {
    let prompt = prompt.trim();
    if prompt == "/goal resume" {
        return Some(GoalCommand::Resume);
    }
    if prompt == "/goal discard" {
        return Some(GoalCommand::Discard);
    }
    if let Some(objective) = prompt.strip_prefix("/goal restart ") {
        let objective = objective.trim();
        return (!objective.is_empty()).then_some(GoalCommand::Restart(objective));
    }
    if let Some(objective) = prompt.strip_prefix("/goal ") {
        let objective = objective.trim();
        return (!objective.is_empty()).then_some(GoalCommand::Run(objective));
    }
    let question = prompt.strip_prefix("/research ")?.trim();
    (!question.is_empty()).then_some(GoalCommand::Research(question))
}

async fn run_goal_command(
    agent: &mut crate::agent::Agent,
    command: GoalCommand<'_>,
    sink: &mut (dyn FnMut(&str) + Send),
) -> Result<String, crate::agent::AgentError> {
    let outcome = match command {
        GoalCommand::Run(objective) => Some(agent.run_goal(objective, sink).await?),
        GoalCommand::Research(question) => Some(agent.run_research(question, sink).await?),
        GoalCommand::Resume => agent.resume_goal(sink).await?,
        GoalCommand::Restart(objective) => {
            agent.discard_goal();
            Some(agent.run_goal(objective, sink).await?)
        }
        GoalCommand::Discard => {
            return Ok(match agent.discard_goal() {
                Some((_, rounds)) => {
                    format!("[Goal discarded: {rounds} round(s) of saved progress dropped]")
                }
                None => "[Goal discarded: there was no unfinished goal]".to_owned(),
            });
        }
    };
    Ok(match outcome {
        None => "[no goal to resume — nothing was left unfinished]".to_owned(),
        Some(outcome) => {
            let verb = if outcome.stop.is_success() {
                "finished"
            } else {
                "stopped"
            };
            let status = format!(
                "[Goal {verb}: {} · {} round(s)]",
                outcome.stop.as_str(),
                outcome.iterations
            );
            match outcome.final_text.trim() {
                "" => status,
                text => format!("{text}\n\n{status}"),
            }
        }
    })
}

async fn write_json<T: Serialize>(out: &mut tokio::io::Stdout, value: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_string(value).unwrap_or_else(|_| "{}".into());
    line.push('\n');
    out.write_all(line.as_bytes()).await?;
    out.flush().await
}

/// For `main`: whether the args request ACP mode.
///
/// The backend puts `acp` at the **end** of the argument list, after a
/// long run of private flags.
pub fn wants_acp(args: &[String]) -> bool {
    args.iter().any(|a| a == "acp")
}

/// For `main`: whether the args request the server.
pub fn wants_serve(args: &[String]) -> bool {
    args.iter().any(|a| a == "serve")
}

/// Start a rendezvous server and wait until asked to exit.
///
/// # This server forwards nothing
///
/// The orchestrator spawns the server,
/// **waits for a socket on `$JCODE_SOCKET`**, then spawns the client.
/// Modu's ACP mode is self-contained (the session runs in the `acp`
/// process) and needs no socket relay.
///
/// So be clear what this is: **a rendezvous so the orchestrator can
/// proceed**, not a service that actually forwards requests. Connections
/// are accepted and closed immediately. Pretending it is a "distributed
/// server" only sends later readers looking for forwarding logic that
/// does not exist.
pub async fn serve_rendezvous(args: Vec<String>) -> std::io::Result<()> {
    let owner_pid = flag_value(&args, "--owner-pid").and_then(|v| v.parse::<i32>().ok());
    let idle_secs =
        flag_value(&args, "--temp-idle-timeout-secs").and_then(|v| v.parse::<u64>().ok());

    let socket = std::env::var("JCODE_SOCKET").unwrap_or_else(|_| {
        std::env::temp_dir()
            .join(format!("modu-acp-{}.sock", std::process::id()))
            .display()
            .to_string()
    });
    let socket = PathBuf::from(socket);
    if let Some(parent) = socket.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // A stale socket makes bind fail. Remove only this path; no bulk cleanup.
    let _ = std::fs::remove_file(&socket);
    let listener = tokio::net::UnixListener::bind(&socket)?;

    let lifetime = idle_secs.map(std::time::Duration::from_secs);
    let deadline = lifetime.map(|d| tokio::time::Instant::now() + d);
    let mut owner_gone = false;

    loop {
        tokio::select! {
            accepted = listener.accept() => {
                // Accept and close: nothing travels on this socket.
                drop(accepted);
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {}
        }

        // The orchestrator may be killed hard and never reap us. Watch it
        // so we do not leave an orphan.
        if let Some(pid) = owner_pid
            && !owner_alive(pid)
        {
            owner_gone = true;
        }
        // Idle timeout is from last activity; there is none, so count from start.
        let expired = deadline.is_some_and(|d| tokio::time::Instant::now() >= d);
        if owner_gone || expired {
            break;
        }
    }

    let _ = std::fs::remove_file(&socket);
    Ok(())
}

/// Value of a `--flag value` pair.
fn flag_value(args: &[String], name: &str) -> Option<String> {
    let idx = args.iter().position(|a| a == name)?;
    args.get(idx + 1).cloned()
}

/// Whether the owner process is still alive.
///
/// `kill(pid, 0)` only checks permission and existence; it delivers no
/// signal — the POSIX way to test whether a process lives.
#[cfg(unix)]
fn owner_alive(pid: i32) -> bool {
    if pid <= 0 {
        return true; // no pid given: do not care
    }
    // SAFETY: signal 0 delivers nothing; it is an error check only.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[cfg(not(unix))]
fn owner_alive(_pid: i32) -> bool {
    true
}

/// ACP `McpServer` entries → MCP server configs. Stdio entries carry `env` and
/// HTTP/SSE entries carry `headers` as `[{name, value}]` lists.
fn acp_mcp_servers(value: Option<&serde_json::Value>) -> Vec<crate::mcp::config::ServerConfig> {
    use crate::mcp::config::{Transport, session_server, valid_name};
    let pairs = |v: &serde_json::Value| -> std::collections::BTreeMap<String, String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                Some((
                    p["name"].as_str()?.to_string(),
                    p["value"].as_str()?.to_string(),
                ))
            })
            .collect()
    };
    value
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let name = s["name"].as_str()?;
            if !valid_name(name) {
                return None;
            }
            let transport = match s["type"].as_str() {
                Some("http") => Transport::Http {
                    url: s["url"].as_str()?.to_string(),
                    headers: pairs(&s["headers"]),
                },
                Some("sse") => Transport::Sse {
                    url: s["url"].as_str()?.to_string(),
                    headers: pairs(&s["headers"]),
                },
                _ => Transport::Stdio {
                    command: s["command"].as_str()?.to_string(),
                    args: s["args"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|a| a.as_str().map(str::to_string))
                        .collect(),
                    env: pairs(&s["env"]),
                    cwd: None,
                },
            };
            Some(session_server(name, transport))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_and_acp_modes_are_told_apart() {
        // The two argument lists are entirely different: serve runs before ack.
        let serve: Vec<String> = ["--quiet", "serve", "--temporary-server", "--owner-pid", "1"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(wants_serve(&serve));
        assert!(!wants_acp(&serve));

        let acp: Vec<String> = ["--quiet", "--tool-profile", "none", "acp"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(wants_acp(&acp));
        assert!(!wants_serve(&acp));
    }

    #[test]
    fn flag_values_are_read_from_the_pairs() {
        let args: Vec<String> = [
            "serve",
            "--owner-pid",
            "4321",
            "--temp-idle-timeout-secs",
            "30",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(flag_value(&args, "--owner-pid").as_deref(), Some("4321"));
        assert_eq!(
            flag_value(&args, "--temp-idle-timeout-secs").as_deref(),
            Some("30")
        );
        // Missing → None, not panic: both flags are optional.
        assert_eq!(flag_value(&args, "--nope"), None);
        assert_eq!(flag_value(&args, "--owner-pid"), Some("4321".into()));
        assert_eq!(
            flag_value(&["--owner-pid".to_string()], "--owner-pid"),
            None
        );
    }

    #[test]
    fn the_current_process_is_alive() {
        assert!(owner_alive(std::process::id() as i32));
        // No pid must not be treated as dead and exit immediately.
        assert!(owner_alive(0));
    }

    #[test]
    fn acp_mode_is_detected_anywhere_in_the_argument_list() {
        // The backend puts acp last, after its private flags.
        let args: Vec<String> = ["--quiet", "--no-update", "--tool-profile", "none", "acp"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(wants_acp(&args));
        assert!(!wants_acp(&["serve".into()]));
    }

    #[test]
    fn unknown_backend_flags_are_tolerated() {
        // Erroring on unknowns would break the drop-in the moment the backend
        // changes its flags.
        let args: Vec<String> = [
            "--quiet",
            "--no-update",
            "--no-selfdev",
            "--provider-profile",
            "modu-deepseek",
            "--model",
            "deepseek-flash",
            "--tool-profile",
            "none",
            "--disable-base-tools",
            "--some-future-flag",
            "x",
            "acp",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (allow_shell, model) = parse_flags(&args);
        assert!(!allow_shell, "shell must stay off without --tools");
        assert_eq!(model.as_deref(), Some("deepseek-flash"));
    }

    #[test]
    fn tools_bash_enables_shell_but_read_alone_does_not() {
        let with_bash: Vec<String> = ["--tools", "bash,read"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(parse_flags(&with_bash).0);

        // Read-only: the model cannot run skill scripts; allowing a shell
        // would open an unused hole.
        let read_only: Vec<String> = ["--tools", "read"].iter().map(|s| s.to_string()).collect();
        assert!(!parse_flags(&read_only).0);
    }

    fn png_block(data: &str) -> PromptBlock {
        PromptBlock::Image {
            mime_type: "image/png".into(),
            data: data.into(),
        }
    }

    #[test]
    fn prompt_blocks_are_joined_into_one_message() {
        let blocks = vec![
            PromptBlock::Text {
                text: "第一段".into(),
            },
            PromptBlock::Text {
                text: "第二段".into(),
            },
        ];
        let (text, images) = render_prompt(&blocks).unwrap();
        assert_eq!(text, "第一段\n第二段");
        assert!(images.is_empty());
    }

    #[test]
    fn images_are_decoded_into_wire_blocks() {
        let (_, images) = render_prompt(&[png_block("+/+/")]).unwrap();
        assert_eq!(images.len(), 1);
        match &images[0] {
            ChatBlock::Image { media_type, data } => {
                assert_eq!(media_type, "image/png");
                // Re-encoding must match the original base64: proof we decoded.
                assert_eq!(data.as_ref(), "+/+/");
            }
            other => panic!("expected image block, got {other:?}"),
        }
    }

    #[test]
    fn an_unsupported_image_type_fails_with_a_useful_message() {
        // Sending it would only come back as a vague 400.
        let err = render_prompt(&[PromptBlock::Image {
            mime_type: "image/tiff".into(),
            data: "AAAA".into(),
        }])
        .unwrap_err();
        assert!(err.contains("unsupported image type"), "{err}");
        assert!(err.contains("png"), "must name what is supported: {err}");
    }

    #[test]
    fn malformed_base64_fails_instead_of_producing_an_empty_image() {
        // Silently dropping is worst: the model thinks it can see, then
        // answers from imagination.
        assert!(render_prompt(&[png_block("这不是 base64!!")]).is_err());
    }

    #[test]
    fn image_support_is_advertised_only_because_it_now_works() {
        let mut s = test_server();
        let v = s
            .handle(Request {
                id: Some(serde_json::json!(1)),
                method: "initialize".into(),
                params: serde_json::json!({}),
            })
            .unwrap();
        assert_eq!(v["agentCapabilities"]["promptCapabilities"]["image"], true);
    }

    fn test_server() -> AcpServer {
        AcpServer::new(
            Config {
                base_url: "http://127.0.0.1:1".into(),
                api_key: "k".into(),
                model: "m".into(),
                protocol: modu_provider::Protocol::Anthropic,
                auth_mode: modu_provider::AuthMode::ApiKey,
                max_tokens: Some(16),
                context_window: 1000,
                compaction: modu_core::CompactionPolicy::default(),
                compaction_latency: None,
                prewarm_parallel: false,
                cache: modu_provider::CachePolicy::Long,
                retry_max: 0,
                network_retry: crate::config::NetworkRetry::disabled(),
                workflow_size: modu_core::WorkflowSize::default(),
                max_subagents: 200,
                root_subagents: 3,
                task_timeout: None,
                max_rounds: None,
                goal_token_budget: None,
                goal_limits: crate::config::GoalLimits::default(),
                orchestrate: false,
                effort: modu_core::Effort::default(),
                responses_transport: modu_provider::ResponsesTransport::Sse,
                responses_verbosity: None,
                responses_parallel_tool_calls: true,
                responses_async_mode: crate::config::NativeAsyncMode::Auto,
                responses_steering_mode: crate::config::NativeAsyncMode::Auto,
                responses_service_tier: None,
                responses_transport_override: None,
                responses_verbosity_override: None,
                responses_parallel_override: None,
                cache_override: None,
                custom_headers: Vec::new(),
                session_affinity_header: None,
                review_policy: crate::config::ReviewPolicy::Always,
            },
            PathBuf::from("/tmp"),
            false,
        )
    }

    #[test]
    fn acp_yolo_is_opt_in_and_propagates_to_new_sessions() {
        for enabled in [false, true] {
            let mut server = test_server();
            server.yolo = enabled;
            let result = server
                .handle(Request {
                    id: Some(serde_json::json!(1)),
                    method: "session/new".into(),
                    params: serde_json::json!({}),
                })
                .unwrap();
            let id = result["sessionId"].as_str().unwrap();
            assert_eq!(server.sessions[id].agent.is_yolo(), enabled);
        }
    }

    #[test]
    fn goal_commands_are_recognised_in_prompts() {
        assert_eq!(goal_command("/goal resume"), Some(GoalCommand::Resume));
        assert_eq!(goal_command("/goal discard"), Some(GoalCommand::Discard));
        assert_eq!(
            goal_command("/goal restart ship it"),
            Some(GoalCommand::Restart("ship it"))
        );
        assert_eq!(
            goal_command(" /goal  ship it "),
            Some(GoalCommand::Run("ship it"))
        );
        assert_eq!(
            goal_command("/research why"),
            Some(GoalCommand::Research("why"))
        );
        assert_eq!(goal_command("/goal"), None);
        assert_eq!(goal_command("/goal   "), None);
        assert_eq!(goal_command("please /goal x"), None);
    }

    #[test]
    fn initialize_reports_the_protocol_version() {
        let mut s = test_server();
        let v = s
            .handle(Request {
                id: Some(serde_json::json!(1)),
                method: "initialize".into(),
                params: serde_json::json!({}),
            })
            .unwrap();
        assert_eq!(v["protocolVersion"], 1);
    }

    #[test]
    fn unknown_methods_are_rejected_without_panicking() {
        let mut s = test_server();
        let err = s
            .handle(Request {
                id: Some(serde_json::json!(1)),
                method: "session/teleport".into(),
                params: serde_json::json!({}),
            })
            .unwrap_err();
        assert_eq!(err.code, -32601);
    }

    #[test]
    fn server_event_carries_the_session_id_the_client_filters_on() {
        // Clients filter events by sessionId; omitting it is a lost reply.
        let n = server_event(
            "modu-1",
            serde_json::json!({"type": "text_replace", "text": "x"}),
        );
        assert_eq!(n.params["sessionId"], "modu-1");
        assert_eq!(n.params["event"]["type"], "text_replace");
    }

    #[test]
    fn acp_mcp_servers_are_read_in_all_three_shapes() {
        let servers = acp_mcp_servers(Some(&serde_json::json!([
            {"name": "fs", "command": "npx", "args": ["-y", "x"], "env": [{"name": "A", "value": "1"}]},
            {"type": "http", "name": "web", "url": "https://e.example/mcp", "headers": [{"name": "X", "value": "y"}]},
            {"type": "sse", "name": "old", "url": "http://localhost/sse", "headers": []},
            {"name": "bad name", "command": "x"}
        ])));
        let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["fs", "web", "old"]);
        assert!(
            matches!(&servers[0].transport, crate::mcp::config::Transport::Stdio { env, .. } if env["A"] == "1")
        );
        assert_eq!(servers[1].scope, crate::mcp::config::Scope::Session);
    }
}
