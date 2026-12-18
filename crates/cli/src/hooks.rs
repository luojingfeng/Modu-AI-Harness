//! Sub-agent lifecycle hooks: shell commands run when a child starts or is
//! about to finish.
//!
//! Configured in `~/.modu/hooks.json` only. A project file is deliberately
//! not read: hooks run arbitrary commands with your permissions, and a cloned
//! repository must not be able to add one (the same reason project MCP
//! servers start disabled).
//!
//! Two shapes are accepted — Modu's flat one and the nested one:
//!
//! ```json
//! { "SubagentStart": [{ "matcher": "Explore|Plan", "command": "notify-send started" }],
//!   "SubagentStop":  [{ "command": "./check.sh", "timeout": 120 }] }
//!
//! { "hooks": { "SubagentStop": [{ "matcher": "*",
//!     "hooks": [{ "type": "command", "command": "./check.sh" }] }] } }
//! ```
//!
//! Each command gets a JSON object on stdin (`hook_event_name`, `agent_id`,
//! `agent_type`, `topic`, `cwd`, plus `prompt` for start and `result` / `ok`
//! for stop) and runs with the child's working directory.
//!
//! - `SubagentStart`: exit 0 → stdout (if any) is added to the child's brief
//!   as extra context. Exit 2 → the child is not started; stderr is the
//!   reason the parent sees.
//! - `SubagentStop`: exit 2, or stdout `{"decision":"block","reason":…}` →
//!   the child keeps working with the reason as its next message (at most
//!   [`MAX_STOP_BLOCKS`] times per job, so a hook cannot loop it forever).
//!
//! Any other failure (bad exit, timeout, spawn error) is ignored: a broken
//! hook must not break delegation.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAX_STOP_BLOCKS: u8 = 3;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const OUTPUT_LIMIT: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hook {
    /// `*`/empty = every agent type; otherwise `|`-separated type names.
    pub matcher: String,
    pub command: String,
    pub timeout: Duration,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hooks {
    pub subagent_start: Vec<Hook>,
    pub subagent_stop: Vec<Hook>,
    pub pre_tool_use: Vec<Hook>,
    pub post_tool_use: Vec<Hook>,
    pub stop: Vec<Hook>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolHookDecision {
    Proceed,
    Block { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartDecision {
    Proceed { context: Option<String> },
    Block { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopDecision {
    Proceed,
    /// Keep the child working; the reason is its next message.
    Continue {
        reason: String,
    },
}

impl Hooks {
    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".modu/hooks.json"))
    }

    /// Load `~/.modu/hooks.json`; a missing or broken file means no hooks
    /// (a broken file is reported on stderr once).
    pub fn load() -> Self {
        Self::default_path()
            .map(|p| Self::load_from(&p))
            .unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        match Self::parse(&text) {
            Ok(hooks) => hooks,
            Err(e) => {
                eprintln!("[modu] ignoring {}: {e}", path.display());
                Self::default()
            }
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let root = value.get("hooks").unwrap_or(&value);
        Ok(Hooks {
            subagent_start: parse_event(root.get("SubagentStart"))?,
            subagent_stop: parse_event(root.get("SubagentStop"))?,
            pre_tool_use: parse_event(root.get("PreToolUse"))?,
            post_tool_use: parse_event(root.get("PostToolUse"))?,
            stop: parse_event(root.get("Stop"))?,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.subagent_start.is_empty()
            && self.subagent_stop.is_empty()
            && self.pre_tool_use.is_empty()
            && self.post_tool_use.is_empty()
            && self.stop.is_empty()
    }

    /// Run `PreToolUse` hooks before executing a tool call.
    /// Exit code 2 or JSON `{"decision":"block","reason":...}` blocks the tool.
    pub async fn pre_tool_use(
        &self,
        tool_name: &str,
        arguments: &str,
        cwd: &Path,
    ) -> ToolHookDecision {
        if self.pre_tool_use.is_empty() {
            return ToolHookDecision::Proceed;
        }
        let payload = serde_json::json!({
            "tool_name": tool_name,
            "tool_input": serde_json::from_str::<serde_json::Value>(arguments)
                .unwrap_or_else(|_| serde_json::Value::String(arguments.to_string())),
            "cwd": cwd.to_string_lossy(),
        });
        for hook in matching_key(&self.pre_tool_use, tool_name) {
            match run(hook, "PreToolUse", &payload, cwd).await {
                Some((2, _, stderr)) => {
                    return ToolHookDecision::Block {
                        reason: nonempty(stderr, "blocked by a PreToolUse hook"),
                    };
                }
                Some((0, stdout, _)) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout.trim())
                        && v.get("decision").and_then(|d| d.as_str()) == Some("block")
                    {
                        return ToolHookDecision::Block {
                            reason: v
                                .get("reason")
                                .and_then(|r| r.as_str())
                                .map(str::to_owned)
                                .unwrap_or_else(|| "blocked by a PreToolUse hook".into()),
                        };
                    }
                }
                _ => {}
            }
        }
        ToolHookDecision::Proceed
    }

    /// Run `PostToolUse` hooks after a tool finishes (observational; never blocks).
    pub async fn post_tool_use(
        &self,
        tool_name: &str,
        arguments: &str,
        ok: bool,
        output_preview: &str,
        cwd: &Path,
    ) {
        if self.post_tool_use.is_empty() {
            return;
        }
        let payload = serde_json::json!({
            "tool_name": tool_name,
            "tool_input": serde_json::from_str::<serde_json::Value>(arguments)
                .unwrap_or_else(|_| serde_json::Value::String(arguments.to_string())),
            "ok": ok,
            "output_preview": output_preview.chars().take(1024).collect::<String>(),
            "cwd": cwd.to_string_lossy(),
        });
        for hook in matching_key(&self.post_tool_use, tool_name) {
            let _ = run(hook, "PostToolUse", &payload, cwd).await;
        }
    }

    /// Run main-agent `Stop` hooks when a user turn finishes.
    pub async fn stop(&self, payload: &serde_json::Value, cwd: &Path) -> StopDecision {
        for hook in matching(&self.stop, payload) {
            match run(hook, "Stop", payload, cwd).await {
                Some((2, _, stderr)) => {
                    return StopDecision::Continue {
                        reason: nonempty(stderr, "a Stop hook asked you to continue"),
                    };
                }
                Some((0, stdout, _)) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout.trim())
                        && v.get("decision").and_then(|d| d.as_str()) == Some("block")
                    {
                        return StopDecision::Continue {
                            reason: v
                                .get("reason")
                                .and_then(|r| r.as_str())
                                .map(str::to_owned)
                                .unwrap_or_else(|| "a Stop hook asked you to continue".into()),
                        };
                    }
                }
                _ => {}
            }
        }
        StopDecision::Proceed
    }

    pub async fn subagent_start(&self, payload: &serde_json::Value, cwd: &Path) -> StartDecision {
        let mut context = Vec::new();
        for hook in matching(&self.subagent_start, payload) {
            match run(hook, "SubagentStart", payload, cwd).await {
                Some((2, _, stderr)) => {
                    return StartDecision::Block {
                        reason: nonempty(stderr, "blocked by a SubagentStart hook"),
                    };
                }
                Some((0, stdout, _)) if !stdout.trim().is_empty() => {
                    context.push(stdout.trim().to_string())
                }
                _ => {}
            }
        }
        StartDecision::Proceed {
            context: (!context.is_empty()).then(|| context.join("\n\n")),
        }
    }

    pub async fn subagent_stop(&self, payload: &serde_json::Value, cwd: &Path) -> StopDecision {
        for hook in matching(&self.subagent_stop, payload) {
            match run(hook, "SubagentStop", payload, cwd).await {
                Some((2, _, stderr)) => {
                    return StopDecision::Continue {
                        reason: nonempty(stderr, "a SubagentStop hook asked you to continue"),
                    };
                }
                Some((0, stdout, _)) => {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout.trim())
                        && v.get("decision").and_then(|d| d.as_str()) == Some("block")
                    {
                        return StopDecision::Continue {
                            reason: v
                                .get("reason")
                                .and_then(|r| r.as_str())
                                .map(str::to_owned)
                                .unwrap_or_else(|| {
                                    "a SubagentStop hook asked you to continue".into()
                                }),
                        };
                    }
                }
                _ => {}
            }
        }
        StopDecision::Proceed
    }
}

fn nonempty(text: String, fallback: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        fallback.to_string()
    } else {
        text.to_string()
    }
}

fn parse_event(value: Option<&serde_json::Value>) -> Result<Vec<Hook>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let groups = value.as_array().ok_or("an event must map to an array")?;
    let mut out = Vec::new();
    for group in groups {
        let matcher = group
            .get("matcher")
            .and_then(|m| m.as_str())
            .unwrap_or("")
            .to_string();
        // The nested form puts commands under "hooks"; Modu's flat form puts
        // the command on the group itself.
        let commands: Vec<&serde_json::Value> = match group.get("hooks").and_then(|h| h.as_array())
        {
            Some(inner) => inner.iter().collect(),
            None => vec![group],
        };
        for entry in commands {
            if entry
                .get("type")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t != "command")
            {
                continue;
            }
            let command = entry
                .get("command")
                .and_then(|c| c.as_str())
                .filter(|c| !c.trim().is_empty())
                .ok_or("every hook needs a non-empty \"command\"")?
                .to_string();
            let timeout = entry
                .get("timeout")
                .and_then(|t| t.as_u64())
                .filter(|t| *t > 0)
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_TIMEOUT);
            out.push(Hook {
                matcher: matcher.clone(),
                command,
                timeout,
            });
        }
    }
    Ok(out)
}

fn matching<'a>(hooks: &'a [Hook], payload: &serde_json::Value) -> impl Iterator<Item = &'a Hook> {
    let key = payload
        .get("agent_type")
        .or_else(|| payload.get("tool_name"))
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    hooks
        .iter()
        .filter(move |h| matcher_matches(&h.matcher, &key))
}

fn matching_key<'a>(hooks: &'a [Hook], key: &str) -> impl Iterator<Item = &'a Hook> {
    let key = key.to_string();
    hooks
        .iter()
        .filter(move |h| matcher_matches(&h.matcher, &key))
}

fn matcher_matches(matcher: &str, key: &str) -> bool {
    let m = matcher.trim();
    m.is_empty()
        || m == "*"
        || m.split('|')
            .any(|name| name.trim().eq_ignore_ascii_case(key))
}

fn bounded(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(OUTPUT_LIMIT)]);
    text.into_owned()
}

/// `(exit code, stdout, stderr)`; `None` when it could not run or timed out.
async fn run(
    hook: &Hook,
    event: &str,
    payload: &serde_json::Value,
    cwd: &Path,
) -> Option<(i32, String, String)> {
    use tokio::io::AsyncWriteExt;
    let mut input = payload.clone();
    input["hook_event_name"] = event.into();
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c")
        .arg(&hook.command)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().ok()?;
    let child_pid = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.to_string().as_bytes()).await;
    }
    let output = match tokio::time::timeout(hook.timeout, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        _ => {
            // Reap the entire process group so grandchildren never leak on timeout.
            #[cfg(unix)]
            if let Some(pid) = child_pid {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
            }
            return None;
        }
    };
    Some((
        output.status.code().unwrap_or(-1),
        bounded(&output.stdout),
        bounded(&output.stderr),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(agent_type: &str) -> serde_json::Value {
        serde_json::json!({"agent_id": 1, "agent_type": agent_type, "topic": "t"})
    }

    #[test]
    fn parses_both_shapes() {
        let flat = Hooks::parse(
            r#"{"SubagentStart":[{"matcher":"Explore","command":"echo hi","timeout":5}]}"#,
        )
        .unwrap();
        assert_eq!(flat.subagent_start.len(), 1);
        assert_eq!(flat.subagent_start[0].timeout, Duration::from_secs(5));
        let nested = Hooks::parse(r#"{"hooks":{"SubagentStop":[{"matcher":"*","hooks":[{"type":"command","command":"true"},{"type":"prompt","prompt":"x"}]}]}}"#).unwrap();
        assert_eq!(nested.subagent_stop.len(), 1);
        assert!(Hooks::parse(r#"{"SubagentStop":[{"matcher":"*"}]}"#).is_err());
    }

    #[tokio::test]
    async fn start_hook_adds_context_or_blocks() {
        let cwd = std::env::temp_dir();
        let hooks = Hooks::parse(r#"{"SubagentStart":[{"matcher":"Explore","command":"cat >/dev/null; echo extra context"}]}"#).unwrap();
        assert_eq!(
            hooks.subagent_start(&payload("Explore"), &cwd).await,
            StartDecision::Proceed {
                context: Some("extra context".into())
            }
        );
        assert_eq!(
            hooks.subagent_start(&payload("Plan"), &cwd).await,
            StartDecision::Proceed { context: None }
        );
        let block =
            Hooks::parse(r#"{"SubagentStart":[{"command":"echo no way >&2; exit 2"}]}"#).unwrap();
        assert_eq!(
            block.subagent_start(&payload("x"), &cwd).await,
            StartDecision::Block {
                reason: "no way".into()
            }
        );
    }

    #[tokio::test]
    async fn stop_hook_can_send_the_child_back() {
        let cwd = std::env::temp_dir();
        let by_exit =
            Hooks::parse(r#"{"SubagentStop":[{"command":"echo run the tests >&2; exit 2"}]}"#)
                .unwrap();
        assert_eq!(
            by_exit.subagent_stop(&payload("x"), &cwd).await,
            StopDecision::Continue {
                reason: "run the tests".into()
            }
        );
        let by_json = Hooks::parse(r#"{"SubagentStop":[{"command":"echo '{\"decision\":\"block\",\"reason\":\"cite lines\"}'"}]}"#).unwrap();
        assert_eq!(
            by_json.subagent_stop(&payload("x"), &cwd).await,
            StopDecision::Continue {
                reason: "cite lines".into()
            }
        );
        let broken = Hooks::parse(r#"{"SubagentStop":[{"command":"exit 7"}]}"#).unwrap();
        assert_eq!(
            broken.subagent_stop(&payload("x"), &cwd).await,
            StopDecision::Proceed
        );
        let slow = Hooks::parse(r#"{"SubagentStop":[{"command":"sleep 5; exit 2","timeout":1}]}"#)
            .unwrap();
        assert_eq!(
            slow.subagent_stop(&payload("x"), &cwd).await,
            StopDecision::Proceed
        );
    }

    #[tokio::test]
    async fn hook_reads_the_payload_on_stdin() {
        let cwd = std::env::temp_dir();
        let hooks = Hooks::parse(r#"{"SubagentStart":[{"command":"grep -q '\"hook_event_name\":\"SubagentStart\"' && echo seen"}]}"#).unwrap();
        assert_eq!(
            hooks.subagent_start(&payload("x"), &cwd).await,
            StartDecision::Proceed {
                context: Some("seen".into())
            }
        );
    }
}
