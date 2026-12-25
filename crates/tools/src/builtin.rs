//! Built-in tools.
//!
//! An enum rather than `Box<dyn Tool>`: the tool set is **closed** (dynamic
//! MCP tools take another path). Static dispatch skips a vtable call and a
//! heap allocation, and also lets **some** omissions be caught at compile time.
//!
//! # Where adding a tool must be touched (and where you **will not** be reminded)
//!
//! This used to say "an exhaustive match catches omissions at compile
//! time" — that is **only true for half the sites**, and the other half
//! fail **silently**, which is exactly what has to be written down:
//!
//! | Site | If omitted |
//! |---|---|
//! | [`Builtin::name`] / [`Builtin::spec`] / `execute` | **does not compile** (exhaustive match) |
//! | `agent.rs` `parallel_safe` | **does not compile** (matches `Option<Builtin>`) |
//! | [`Builtin::ALL`] | silent: `from_name` always returns `None`, so the model gets "unknown tool" |
//! | [`check_call`] | silent: falls through to `_ => Allow`, **the permission check is a no-op** |
//! | `display::intent_arg` | silent: the approval prompt shows no target, and the permission check does not see it either |
//! | [`ToolProfile::allowed`] | silent: restricted profiles (ACP / read-only) simply do not have this tool |
//! | [`Builtin::is_agent_level`] | silent: `matches!` is not exhaustive, a mis-classify takes the wrong dispatch path |
//!
//! Bumping the array length is only "change a number" and **does not
//! guarantee the new variant is in it**. So `tests` has
//! `every_variant_is_reachable_and_listed`: it reverse-checks against an
//! **independent** list of tool names, and fires if the two sides disagree.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use modu_core::{Permissions, ToolCall, ToolOutcome, ToolSpec, TruncationPolicy};

use crate::exec::{self, DEFAULT_TIMEOUT, MAX_TIMEOUT};

/// Environment for one tool execution.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    /// Session-owned services, partitioned by workspace and permission contract.
    pub(crate) lsp: std::sync::Arc<crate::codeintel::Pool>,
    /// Noninteractive jobs owned by this session (not inherited by child agents).
    pub processes: std::sync::Arc<crate::process::Processes>,
    pub timeout: Duration,
    pub truncation: TruncationPolicy,
    /// Permission policy. By default, changes are limited to `cwd`.
    pub permissions: Permissions,
    /// OS-level file boundary. `None` means commands run unisolated.
    pub sandbox: Option<crate::sandbox::Sandbox>,
    /// Snapshot store taken before a change. `None` means no snapshots (tests and non-interactive use).
    ///
    /// **`Arc` rather than inlined**: concurrent sub-agents each clone a
    /// `ToolContext`, and their snapshots must land in the same store —
    /// otherwise `/undo` only sees what one path changed.
    pub checkpoints: Option<std::sync::Arc<crate::checkpoint::Checkpoints>>,
    /// Web-search backend. Fixed at session start, does not change at
    /// runtime — the tool table is part of the cache prefix, and swapping
    /// the backend mid-session would make every request's prefix different.
    pub search: crate::search::SearchBackend,
    /// 这一条上下文看过哪些文件。`None` = 不校验（测试、非交互用法）。
    ///
    /// **故意不进 `inherit_session_state_from`**：子代理看过的文件不在父代理的
    /// 上下文里，父代理那份内容还是旧的，共享一份会让该拦的写被放过去。
    pub seen: Option<std::sync::Arc<crate::seen::Seen>>,
}

impl ToolContext {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        let cwd = cwd.into();
        Self {
            lsp: Default::default(),
            processes: Default::default(),
            permissions: Permissions::new(cwd.clone()),
            cwd,
            timeout: default_timeout(),
            truncation: TruncationPolicy::default(),
            sandbox: None,
            checkpoints: None,
            // Read the environment: `ToolContext` has several construction
            // paths (tests, modu, sub-agents), and those that do not go
            // through Config should not lose a configured search backend
            search: crate::search::SearchBackend::from_env(),
            seen: None,
        }
    }

    /// Inherit fields that are **bound to the session, not the working directory**.
    ///
    /// # Why this is needed
    ///
    /// `ToolContext` has two kinds of field, with completely different lifetimes:
    ///
    /// - **Follow the directory**: `cwd`, sandbox, permission root. Rebuild when the working directory changes.
    /// - **Follow the session**: snapshot store, HTTP client. Changing directory **must not** drop these.
    ///
    /// The place that rebuilds the context (a sub-agent isolating a
    /// worktree) only thinks about the former. The isolated task then gets
    /// a clean but **empty-handed** context: writes have no snapshots,
    /// network has no client — and it does not error, those capabilities
    /// just silently disappear.
    ///
    /// Every place that rebuilds a `ToolContext` must call this.
    pub fn inherit_session_state_from(mut self, from: &Self) -> Self {
        self.lsp = from.lsp.clone();
        self.checkpoints = from.checkpoints.clone();
        self.permissions.inherit_yolo_from(&from.permissions);
        // The search backend is also session-bound: a sub-agent changing
        // working directory must not lose it, and must not each re-read
        // the environment and reach a different conclusion
        self.search = from.search.clone();
        self
    }

    /// 挂上"看过哪些文件"的记录。改文件之前拿它比一比，变了就拒绝，
    /// 把"基于旧内容算出来的新内容"挡在写下去之前。
    pub fn with_seen(mut self, seen: std::sync::Arc<crate::seen::Seen>) -> Self {
        self.seen = Some(seen);
        self
    }

    /// Attach a snapshot store. Every later write records the previous contents first.
    pub fn with_checkpoints(mut self, cp: std::sync::Arc<crate::checkpoint::Checkpoints>) -> Self {
        self.checkpoints = Some(cp);
        self
    }

    /// Set the outbound network policy.
    pub fn with_network(mut self, policy: modu_core::NetworkPolicy) -> Self {
        self.permissions = self.permissions.with_network(policy);
        self
    }

    /// Attach an OS-level file boundary.
    pub fn with_sandbox(mut self, sandbox: crate::sandbox::Sandbox) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    /// Turn permission limits off. Only when the user asks explicitly.
    pub fn unrestricted(mut self) -> Self {
        self.permissions = self.permissions.unrestricted();
        self
    }
}

/// Default command timeout. Overridable with `MODU_BASH_TIMEOUT_SECS`.
///
/// Configurable rather than hard-coded: unattended batch jobs (drawing
/// takeoff running for hours) need a much longer deadline than interactive
/// use, and that need cannot be known at compile time.
fn default_timeout() -> Duration {
    std::env::var("MODU_BASH_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.clamp(1, MAX_TIMEOUT.as_secs())))
        .unwrap_or(DEFAULT_TIMEOUT)
}

/// Byte cap for a single file read.
///
/// Exists to stop a multi-GB file being loaded into memory — when a user
/// asks the agent to "look at this log", that file is likely several GB.
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

/// 单张图的字节上限。
///
/// 取 5 MB 是因为这是两家 provider 里**更紧的那一条**：Anthropic 的视觉接口单图上限
/// 5 MB，OpenAI 是 20 MB。超了不是"截断着发"——半张图比没有图更坏，模型会照着残缺的
/// 内容下结论，所以宁可报错并给出路（缩一下再读）。
const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// 一条 Bash 命令最多为多少个文件存快照（目录递归时的上限）。
///
/// 有上限而不是"有多少存多少"：`rm -rf node_modules` 是几万个文件，存快照的时间和
/// 磁盘都不划算。超了就**如实说只存了一部分**——悄悄存一半比不存更坏，用户会以为
/// 整个目录都回得来。
const DIR_WALK_MAX_FILES: usize = 200;

/// Permission check for one tool call.
///
/// # Why the agent layer needs this
///
/// Tools each check permissions internally (defence in depth), but a tool
/// **cannot ask the user** — only the agent runtime holds the interactive
/// channel. So the agent checks **before** dispatch: an `Ask` goes to the
/// user, an approval is written into grants, and the tool's own check then
/// lets it through.
///
/// Argument parsing shares the same intent map as
/// [`crate::display::describe_call`], so "the summary the user sees" and
/// "the target being checked" are always the same thing.
///
/// Illegal arguments or an unknown tool return `Allow` — that is not a
/// permission problem; the tool itself will report a more accurate
/// argument error.
pub fn check_call(name: &str, args: &str, ctx: &ToolContext) -> modu_core::Verdict {
    use modu_core::Verdict;

    // MCP tools: `mcp__<server>__<tool>`. Checked before parsing — the
    // arguments are the server's business, the gate is the tool itself.
    if let Some(rest) = name.strip_prefix("mcp__") {
        let server = rest.split("__").next().unwrap_or(rest);
        return ctx.permissions.check_mcp(name, server);
    }
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(args) else {
        return Verdict::Allow;
    };
    if name == "Verify" {
        let (parsed, _) = crate::verify::normalize_checkout_recipe(&parsed, ctx);
        if let Some(command) = parsed["command"].as_str() {
            let verdict = ctx.permissions.check_command(command, &ctx.cwd);
            if !matches!(verdict, Verdict::Allow) {
                return verdict;
            }
        }
        return crate::verify::check_inputs(&parsed, ctx);
    }
    if name == "CodeIntel" {
        if let Some(raw) = parsed["path"].as_str() {
            let verdict = ctx.permissions.check_read(&resolve(ctx, raw));
            if !matches!(verdict, Verdict::Allow) {
                return verdict;
            }
        }
        if let Some(command) = crate::codeintel::configured_command(&parsed) {
            return ctx.permissions.check_command(&command, &ctx.cwd);
        }
        return Verdict::Allow;
    }
    if matches!(name, "Search" | "Glob") {
        let path = parsed.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        return ctx.permissions.check_read(&resolve(ctx, path));
    }
    if name == "ReadMany" {
        if let Some(files) = parsed.get("files").and_then(|v| v.as_array()) {
            for file in files {
                if let Some(path) = file.get("path").and_then(|v| v.as_str()) {
                    let verdict = ctx.permissions.check_read(&resolve(ctx, path));
                    if !matches!(verdict, Verdict::Allow) {
                        return verdict;
                    }
                }
            }
        }
        return Verdict::Allow;
    }
    let Some(raw) = crate::display::intent_arg(name, &parsed) else {
        return Verdict::Allow;
    };

    match name {
        // A command's "target" is not a single path; the command checker parses it itself
        "Bash" | "Verify" => ctx.permissions.check_command(raw, &ctx.cwd),
        "Read" => ctx.permissions.check_read(&resolve(ctx, raw)),
        "Write" | "Edit" => ctx.permissions.check_write(&resolve(ctx, raw)),
        // Outbound: this check only decides "whether to ask the user";
        // whether the address is reachable is `crate::net::check_url` —
        // that needs a resolved IP
        "WebSearch" | "WebFetch" => ctx.permissions.check_fetch(raw),
        // A Task-spawned sub-agent inherits the same ctx, so permissions apply
        _ => Verdict::Allow,
    }
}

/// The built-in tool set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    Bash,
    Process,
    Read,
    ReadMany,
    Search,
    Glob,
    TaskControl,
    ToolSearch,
    Verify,
    CodeIntel,
    Write,
    /// Replace one span of text in a file.
    ///
    /// Lives alongside [`Self::Write`] rather than replacing it: a full
    /// overwrite is the right move in some cases (new files, large
    /// rewrites), while **most edits only want to touch one place**.
    /// Output tokens are the expensive tier (5× on Anthropic); changing
    /// one phrase in a two-thousand-line file via Write resends the whole
    /// file.
    ///
    /// It is also safer: Write **overwrites** anything someone else wrote
    /// concurrently, while Edit only changes the matching span, and fails
    /// clearly when it does not match.
    Edit,
    /// Spawn a sub-agent.
    ///
    /// **Execution is not here**: spawning needs the agent runtime (quota,
    /// parent context, model client), which is the layer above. This
    /// module only provides the definition (schema); the agent layer
    /// intercepts before dispatch. If it wrongly falls through to
    /// [`Self::execute`], a clear error is returned rather than a silent
    /// failure.
    Task,
    /// Read a skill's body.
    ///
    /// Like [`Self::Task`], this is agent-level: the skill set is held by
    /// the agent runtime's system prompt, and the tool layer cannot see it.
    Skill,
    /// Update the todo list.
    ///
    /// Like [`Self::Task`], this is agent-level: the list is **per-session
    /// state**, and it has to stay visible on the UI; the tool layer sees
    /// neither.
    UpdatePlan,
    /// Execute a short ordered batch without creating a visible TODO list.
    RunActions,
    /// Run a multi-phase workflow.
    ///
    /// Like [`Self::Task`], this is agent-level: orchestration needs quota,
    /// a model client, and the parent context, none of which the tool
    /// layer has.
    RunWorkflow,
    /// Web search.
    ///
    /// Why it exists is in the `crate::search` and `crate::net` module
    /// docs: Modu could already go online via `Bash` + `curl`, but that path
    /// was undeclared, unbounded, and unlogged. These two tools are its
    /// **declared replacement**.
    WebSearch,
    /// Fetch the body of a URL. Address-level admission is `crate::net::check_url`.
    WebFetch,
}

/// Keep compound-action argument shapes in sync with the ordinary leaf tools.
/// The only deliberate difference is that a compound Bash must finish in this call.
fn plan_action_schema() -> String {
    let actions = [
        Builtin::Read,
        Builtin::ReadMany,
        Builtin::Search,
        Builtin::Glob,
        Builtin::Write,
        Builtin::Edit,
        Builtin::Bash,
        Builtin::Verify,
    ]
    .into_iter()
    .map(|tool| {
        let mut args: serde_json::Value =
            serde_json::from_str(&tool.spec().schema).expect("built-in leaf schema is JSON");
        if tool == Builtin::Bash {
            args["properties"]
                .as_object_mut()
                .expect("Bash properties")
                .remove("yield_time_ms");
            args["additionalProperties"] = serde_json::json!(false);
        }
        serde_json::json!({
            "type":"object",
            "properties":{"tool":{"const":tool.name()},"args":args},
            "required":["tool","args"],
            "additionalProperties":false
        })
    })
    .collect::<Vec<_>>();
    serde_json::json!({
        "type":"object",
        "properties":{
            "explanation":{"type":"string","description":"optional note: why the list changed"},
            "complete_after_success":{"type":"boolean","description":"Optional for a nonempty final action batch. With the last plan item in_progress and all earlier items completed, success submits completion to independent review. With an all-completed plan, true is redundant but accepted; actions still run before completion. Never use without actions. On error no completion is submitted."},
            "actions":{"type":"array","maxItems":8,"description":"Every action requires both tool and object args, for example {tool: Bash, args: {command: ...}}. Never add an action without args. Use independent known arguments only. Bash/Verify then Write/Edit requires a later call after seeing the check result.","items":{"oneOf":actions}},
            "plan":{"type":"array","description":"full todo list, in execution order","items":{
                "type":"object","properties":{
                    "step":{"type":"string","description":"what this step does, in one sentence"},
                    "status":{"type":"string","enum":["pending","in_progress","completed"]}
                },"required":["step","status"]
            }}
        },"required":["plan"]
    })
    .to_string()
}

/// The set of tools the model is allowed to use.
///
/// This type exists because "what can be done" must be decided by the
/// **caller**, not the tools themselves: an unattended batch only needs
/// `bash,read` (it can read and write files, but must not touch another
/// session's state); read-only data analysis should not even have bash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolProfile {
    /// Every tool. Default for interactive sessions.
    #[default]
    Full,
    /// Only Bash and Read. Matches ACP `--tools bash,read`.
    ///
    /// No Write on purpose: in a batch the model should write files with a
    /// bash heredoc, rather than having a second path that can overwrite a
    /// whole file.
    ReadShell,
    /// Only Read. The model can look, not change or execute.
    ReadOnly,
    /// 宿主任务允许派发子代理，子代理继承相同工具集。
    JobReadShell,
    JobReadOnly,
}

impl ToolProfile {
    /// Tools allowed under this profile.
    pub fn allowed(self) -> &'static [Builtin] {
        match self {
            ToolProfile::Full => &Builtin::ALL,
            ToolProfile::ReadShell => &[
                Builtin::Bash,
                Builtin::Process,
                Builtin::Verify,
                Builtin::CodeIntel,
                Builtin::Read,
                Builtin::ReadMany,
                Builtin::Search,
                Builtin::Glob,
                Builtin::ToolSearch,
            ],
            ToolProfile::ReadOnly => &[
                Builtin::Read,
                Builtin::ReadMany,
                Builtin::Search,
                Builtin::Glob,
                Builtin::ToolSearch,
            ],
            ToolProfile::JobReadShell => &[
                Builtin::Bash,
                Builtin::Process,
                Builtin::Verify,
                Builtin::CodeIntel,
                Builtin::Read,
                Builtin::ReadMany,
                Builtin::Search,
                Builtin::Glob,
                Builtin::ToolSearch,
                Builtin::Task,
                Builtin::TaskControl,
            ],
            ToolProfile::JobReadOnly => &[
                Builtin::Read,
                Builtin::ReadMany,
                Builtin::Search,
                Builtin::Glob,
                Builtin::ToolSearch,
                Builtin::Task,
                Builtin::TaskControl,
            ],
        }
    }

    /// Human-readable tool list, for the system prompt.
    pub fn describe(self) -> String {
        let names: Vec<&str> = self.allowed().iter().map(|t| t.name()).collect();
        names.join(", ")
    }
}

impl Builtin {
    pub const ALL: [Builtin; 19] = [
        Builtin::Bash,
        Builtin::Process,
        Builtin::ReadMany,
        Builtin::Search,
        Builtin::Glob,
        Builtin::TaskControl,
        Builtin::ToolSearch,
        Builtin::Verify,
        Builtin::CodeIntel,
        Builtin::Read,
        Builtin::Write,
        Builtin::Edit,
        Builtin::Task,
        Builtin::Skill,
        Builtin::UpdatePlan,
        Builtin::RunActions,
        Builtin::RunWorkflow,
        Builtin::WebSearch,
        Builtin::WebFetch,
    ];

    /// Tools whose execution the agent layer must take over.
    pub fn is_agent_level(self) -> bool {
        matches!(
            self,
            Builtin::Task
                | Builtin::TaskControl
                | Builtin::ToolSearch
                | Builtin::Skill
                | Builtin::UpdatePlan
                | Builtin::RunActions
                | Builtin::RunWorkflow
        )
    }

    pub fn name(self) -> &'static str {
        match self {
            Builtin::Bash => "Bash",
            Builtin::Process => "Process",
            Builtin::ReadMany => "ReadMany",
            Builtin::Search => "Search",
            Builtin::Glob => "Glob",
            Builtin::TaskControl => "TaskControl",
            Builtin::ToolSearch => "ToolSearch",
            Builtin::Verify => "Verify",
            Builtin::CodeIntel => "CodeIntel",
            Builtin::Read => "Read",
            Builtin::Write => "Write",
            Builtin::Edit => "Edit",
            Builtin::Task => "Task",
            Builtin::Skill => "Skill",
            Builtin::UpdatePlan => "UpdatePlan",
            Builtin::RunActions => "RunActions",
            Builtin::RunWorkflow => "RunWorkflow",
            Builtin::WebSearch => "WebSearch",
            Builtin::WebFetch => "WebFetch",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name() == name)
    }

    /// Tool definition. Schema is hand-written rather than a derive crate —
    /// one fewer dependency, and one fewer source of serialization-order
    /// instability (unstable order breaks prefix caching).
    pub fn spec(self) -> ToolSpec {
        match self {
            Builtin::Bash => ToolSpec::new(
                self.name(),
                "Run a command in the shell. Working directory is the current checkout. For ad hoc Python commands, use python3 from PATH rather than guessing an absolute interpreter path unless the task requires that exact interpreter. If a check may legitimately return nonzero, run later independent checks separately; `&&` would skip them. For long-running commands, prefer yield_time_ms + Process(action=\"wait\") over backgrounding with nohup/& and sleep loops. For editing existing files, prefer Edit/Write over Bash heredocs so read tracking and /undo snapshots stay intact. In an isolated worktree, write only inside that checkout; never copy or mirror outputs into the parent checkout. Oversized output keeps both ends.",
                r#"{"type":"object","properties":{
                  "command":{"type":"string","description":"shell command to run"},
                  "yield_time_ms":{"type":"integer","minimum":1,"maximum":60000,"description":"optional: return a session_id after this wait; use Process(action=\"wait\"|\"poll\"|\"cancel\") to collect/cancel. Noninteractive; Process returns incremental bounded stdout/stderr"},
                  "timeout_seconds":{"type":"integer","description":"timeout for this command in seconds. Default 600; raise it for long jobs (batch conversion, large-image extraction). Cap 86400"}
                },"required":["command"]}"#,
            ),
            Builtin::Search => ToolSpec::new(
                self.name(),
                "Search file contents with a Rust regex (or literal:true). Returns path:line:match. Read-only; independent searches may run in parallel. Defaults to cwd, honors .gitignore/.ignore/.git/info/exclude, and skips hidden/build/dependency directories and symlinks. Bounded scan reports skipped/capped work.",
                r#"{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string","description":"file or directory; default cwd"},"glob":{"type":"string","description":"optional glob over relative paths, e.g. **/*.rs"},"literal":{"type":"boolean"},"case_sensitive":{"type":"boolean"},"hidden":{"type":"boolean"},"max_results":{"type":"integer","minimum":1,"maximum":2000}},"required":["pattern"]}"#,
            ),
            Builtin::Glob => ToolSpec::new(
                self.name(),
                "Find files by glob relative to path (default cwd), e.g. **/*.rs. Read-only, no shell expansion. Honors .gitignore/.ignore/.git/info/exclude and skips hidden/build/dependency directories and symlinks; hidden:true includes hidden files. Bounded scan reports skipped/capped work.",
                r#"{"type":"object","properties":{"pattern":{"type":"string"},"path":{"type":"string"},"hidden":{"type":"boolean"},"max_results":{"type":"integer","minimum":1,"maximum":2000}},"required":["pattern"]}"#,
            ),
            Builtin::ReadMany => ToolSpec::new(
                self.name(),
                "Read up to 16 independent text files in one round. Per-file errors and line numbers are retained; images must use Read.",
                r#"{"type":"object","properties":{"files":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1}},"required":["path"]}}},"required":["files"]}"#,
            ),
            Builtin::Process => ToolSpec::new(
                self.name(),
                "Collect, wait for, or cancel a yielded Bash job in this session. Use action=\"wait\" (default wait_ms=600000, up to 10 min; returns as soon as the job finishes) to avoid repeated short polls; each poll/wait returns new bounded stdout/stderr. Not an interactive terminal.",
                r#"{"type":"object","properties":{"session_id":{"type":["string","integer"],"minimum":1,"description":"handle returned by Bash, as a string or positive integer; scoped to this session"},"action":{"type":"string","enum":["poll","wait","cancel"]},"wait_ms":{"type":"integer","minimum":0,"maximum":600000,"description":"max wait in milliseconds (cap 600000; default 0 for poll, 600000 for wait)"}},"required":["session_id","action"]}"#,
            ),
            Builtin::TaskControl => ToolSpec::new(
                self.name(),
                "Manage owned child workers. Use task_id only from Task.task_id or RunWorkflow.tasks[].agent_id; RunWorkflow.tasks[].id is a logical DAG label, not a child ID. A reused agent_id points to its latest revision. When waiting for a background child with no independent work, omit wait_ms: wait/wait_any waits up to 30 seconds but returns as soon as work settles, avoiding repeated short polls. Set wait_ms explicitly for a shorter or longer wait. Workflow summaries are already inline; for one node's exact full output, use action=result with its result_id as artifact_id, without task_id. status without task_id lists owned workers; status with task_ids selects workers. Do not call status just to probe for workers if this session has not dispatched any Task or RunWorkflow; after history compaction, status can recover workers previously dispatched in this session.",
                r#"{"type":"object","properties":{"task_id":{"type":["integer","string"],"description":"actual owned worker ID returned by Task.task_id or RunWorkflow.tasks[].agent_id; never infer it from a logical DAG id or task count"},"task_ids":{"type":"array","items":{"type":"integer","minimum":0}},"action":{"type":"string","enum":["status","wait","wait_any","result","send","followup","cancel"]},"message":{"type":"string"},"mode":{"type":"string","enum":["queue","steer","interrupt"]},"wait_ms":{"type":"integer","minimum":0,"maximum":60000},"include_output":{"type":"boolean","description":"default false for status, true for wait/result"},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1},"artifact_id":{"type":"string","description":"exact result_id or patch artifact ID; action=result needs no task_id when this is supplied"},"artifacts":{"type":"array","items":{"type":"string"},"description":"dependency patch artifact IDs to apply when following up an isolated worker"}},"required":["action"]}"#,
            ),
            Builtin::ToolSearch => ToolSpec::new(
                self.name(),
                "Find and load complete available tool definitions for subsequent requests.",
                r#"{"type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":10,"default":5}},"required":["query"]}"#,
            ),
            Builtin::Verify => ToolSpec::new(
                self.name(),
                "Execute a verification recipe with bounded build scheduling. Write generated files only inside the current checkout, never to a parent/original checkout; declare complete inputs, output directories and toolchain binaries. Only this explicit tool may reuse successful evidence. Fingerprints include input contents, locks, command, environment and toolchain. No automatic cache for Bash.",
                r#"{"type":"object","properties":{"command":{"type":"string","description":"Shell command text: executable plus arguments. Quote individual paths if needed; never wrap the entire command in one quote pair."},"inputs":{"type":"array","items":{"type":"string"},"description":"complete source/config/lock paths; default entire cwd"},"outputs":{"type":"array","items":{"type":"string"},"description":"generated directories excluded from source fingerprint; never exclude sources"},"toolchain":{"type":"array","items":{"type":"string"},"description":"all compiler/runtime executable paths; nonempty required for evidence reuse"},"timeout_seconds":{"type":"integer","minimum":1},"reuse":{"type":"boolean","default":true,"description":"false forces command execution instead of using a cached result; fresh successful evidence still supports current-input/output validation."}},"required":["command"]}"#,
            ),
            Builtin::CodeIntel => ToolSpec::new(
                self.name(),
                "Query a configured local LSP server over JSON-RPC for definitions, references, hover, document_symbol, workspace_symbol, or diagnostics; or use action=\"outline\" for zero-config structural signature indexing without an LSP server. Server comes from MODU_LSP_SERVERS JSON (language -> argv); never installs servers. Positions are 0-based LSP UTF-16.",
                r#"{"type":"object","properties":{"action":{"type":"string","enum":["definition","references","diagnostics","hover","document_symbol","workspace_symbol","outline"]},"path":{"type":"string"},"language":{"type":"string"},"line":{"type":"integer","minimum":0},"character":{"type":"integer","minimum":0},"query":{"type":"string","description":"filter string for workspace_symbol"},"timeout_seconds":{"type":"integer","minimum":1,"maximum":60}},"required":["action","path","language"]}"#,
            ),
            Builtin::Read => ToolSpec::new(
                self.name(),
                "Read a file and return numbered text. Use offset/limit to read a slice of a large file.",
                r#"{"type":"object","properties":{"path":{"type":"string"},"offset":{"type":"integer","description":"starting line number (1-based)"},"limit":{"type":"integer","description":"maximum number of lines to read"}},"required":["path"]}"#,
            ),
            Builtin::Write => ToolSpec::new(
                self.name(),
                "Write a file, overwriting any existing contents. Parent directories are created if missing.",
                r#"{"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}},"required":["path","content"]}"#,
            ),
            Builtin::WebSearch => ToolSpec::new(
                self.name(),
                "Search the internet and return a list of results (title / URL / snippet). \
                 Use it when you need external or current facts — things not in the training data, things that change, \
                 and anything that **should be cited**. Follow result links with WebFetch for a closer read.",
                r#"{"type":"object","properties":{
                  "query":{"type":"string","description":"search terms. Prefer keywords over a full-sentence question"},
                  "count":{"type":"integer","description":"how many results, default 8, max 20"}
                },"required":["query"]}"#,
            ),
            Builtin::WebFetch => ToolSpec::new(
                self.name(),
                "Open a web page and return its body (HTML stripped to text; oversized pages are truncated). \
                 Use with WebSearch: search first, then open the links worth reading. \
                 Only http/https, and **loopback and private-network addresses are blocked**.",
                r#"{"type":"object","properties":{
                  "url":{"type":"string","description":"full URL to open, including https://"}
                },"required":["url"]}"#,
            ),
            Builtin::Edit => ToolSpec::new(
                self.name(),
                "Replace one span of text in a file with another. **Always use this for existing files, not Write** — \
                 rewriting the whole file is expensive and easily overwrites other edits. \
                 old_string must be a verbatim copy of the original (including indentation) and must occur **exactly once**; \
                 if it occurs more than once, add surrounding context to pin it down, or set replace_all.",
                r#"{"type":"object","properties":{
                  "path":{"type":"string","description":"file to edit"},
                  "old_string":{"type":"string","description":"the original text to replace, copied verbatim and unique. Cannot be empty"},
                  "new_string":{"type":"string","description":"the replacement. An empty string deletes the span"},
                  "replace_all":{"type":"boolean","description":"replace every occurrence when the original appears more than once. Default false — multiple matches are an error"}
                },"required":["path","old_string","new_string"]}"#,
            ),
            Builtin::Skill => ToolSpec::new(
                self.name(),
                "Load relevant skill instructions and their absolute resource directory. Resolve bundled scripts/references/assets against that directory, while keeping task inputs and outputs in the task workspace. Use names to load independent skills together instead of separate model rounds.",
                r#"{"type":"object","properties":{"name":{"type":"string"},"names":{"type":"array","minItems":1,"maxItems":16,"items":{"type":"string"}}},"anyOf":[{"required":["name"]},{"required":["names"]}]}"#,
            ),
            Builtin::Task => ToolSpec::new(
                self.name(),
                "Spawn a sub-agent to complete a task independently and return its conclusion. \
                 Use it for substantial independent work that needs exploration or many steps. After a mutation, the host already runs an independent completion review. For bounded low-risk work with relevant checks, finish locally instead of spawning a child solely to repeat verification or add another post-hoc review, unless the user explicitly asks for one or the risk warrants it. \
                 The sub-agent cannot see the parent conversation (unless context is fork), so the task description must be self-contained.",
                r#"{"type":"object","properties":{
                    "prompt":{"type":"string","description":"full, self-contained task description"},
                    "reuse_agent_id":{"type":["integer","null"],"minimum":0,"description":"omit, null, or 0 creates a new child. A positive ID resumes an existing completed child owned by this parent; use only an ID returned by Task, never guess one. A read_only child stays read-only on reuse and cannot run Bash, Verify, or writes"},
                    "new_workspace":{"type":"boolean","default":false,"description":"when reusing an agent, preserve its workspace by default; true begins an independent job, applies context fresh/fork and replaces the workspace according to isolation"},
                    "read_only":{"type":"boolean","default":false,"description":"set true for inspection/review needing only Read/ReadMany/Search/Glob; enforced read-only tools let it overlap parent writes safely, and descendants cannot acquire write tools. May be combined with isolation:worktree for an isolated snapshot. Prompt wording alone does not enforce this. If Bash/Verify is needed while the parent may write, use isolation:worktree without read_only"},
                    "result_format":{"type":"string","enum":["text","task_result"],"description":"task_result requests a JSON result contract with conclusion, files, evidence, verification, artifacts and unfinished fields; host status remains authoritative"},
                    "result_ids":{"type":"array","items":{"type":"string"},"description":"parent result handles to make available read-only to this child through TaskControl result"},
                    "artifacts":{"type":"array","items":{"type":"string"},"description":"patch IDs returned to this immediate parent session only; IDs from another parent's RunWorkflow receipt cannot be forwarded by a nested Task"},
                    "owned_paths":{"type":"array","items":{"type":"string"}},
                    "context_budget_tokens":{"type":"integer","minimum":0,"maximum":64000},
                    "background":{"type":"boolean","description":"return a task_id immediately; use TaskControl to collect results while continuing independent work"},
                    "context":{"type":"string","description":"For a new job: fresh (default) uses only the task description; fork inherits recent parent history within context_budget_tokens; fork:<N> also limits inheritance to the last N turns, e.g. fork:5. Reused same-job followups retain history; use new_workspace:true to apply a new context policy"},
                    "isolation":{"type":"string","enum":["none","worktree"],"description":"none (default) shares the current directory; parent mutations wait for a shared writable child. worktree gives this task its own git checkout; use it for background Bash/Verify when the parent may write, or Verify evidence can become stale. In a worktree, all generated files stay there; return artifact_ids for integration, never copy files into the parent checkout. **Required when dispatching several tasks that may edit the same files** — otherwise the later write silently overwrites the earlier one. Prompt text claiming isolation does not set this argument. Output is not merged automatically; the receipt includes the worktree path and artifact_ids"}
                  },"required":["prompt"]}"#,
            ),
            Builtin::UpdatePlan => ToolSpec::new(
                self.name(),
                "Update visible progress AND run known next operations using actions in the same call. For multi-step work, include initial reads with the initial plan. When final check arguments are already known, put all output Write actions first and Bash/Verify checks last in ONE ordered call; the checks can read the files just written. A failed Write stops the batch before the check. \
                 Actions support Read/ReadMany/Search/Glob/Write/Edit/Bash/Verify. Every action must include an args object, even when another action already has one; never submit a tool-only action. They run in order with ordinary permissions and snapshots, stop on first error, and retain earlier effects. Bash actions must omit yield_time_ms; use standalone Bash/Process for background commands. A Bash or Verify result cannot inform Write/Edit arguments in the same call: the runtime stops at that phase barrier and returns the result. Inspect partial results before retrying. \
                 Omit actions only when there is no known next operation. A bounded one-file fix with one known check can use direct tools without a plan; user-requested visible TODOs still require UpdatePlan. Small bounded child tasks do not need a separate plan. \
                 For final checks, an all-completed plan plus actions submits completion only after every action succeeds, then runs independent review. Alternatively set complete_after_success:true with a nonempty batch, a completed plan prefix, one in_progress item, and any later pending items; success submits the entire remaining suffix for independent review. A redundant true flag on an all-completed plan is accepted and still runs actions before review. If output needs interpretation, leave the unfinished status truthful and inspect first. At most one item may be in_progress. Submit the full plan, not a delta.",
                plan_action_schema(),
            ),
            Builtin::RunActions => ToolSpec::new(
                self.name(),
                "Run 1–8 known leaf actions in order without a TODO plan. Use for a bounded Edit or Write followed by a known Bash/Verify check, for example actions=[{tool:Edit,args:{path,old_string,new_string}},{tool:Bash,args:{command}}]. When several edits and exact independent checks are already known, put all edits first and all checks last in this same batch; do not defer a known check just because several files changed. Each action uses ordinary authorization and snapshots. Stop after the first error; earlier effects remain. A Read/Search/Glob/Bash/Verify result cannot inform a later Write/Edit in this same call; inspect it and issue another call. Bash args must omit yield_time_ms. Report expected nonzero checks honestly; do not retry completed actions.",
                r#"{"type":"object","properties":{"actions":{"type":"array","minItems":1,"maxItems":8,"items":{"type":"object","properties":{"tool":{"type":"string","enum":["Read","ReadMany","Search","Glob","Write","Edit","Bash","Verify"]},"args":{"type":"object"}},"required":["tool","args"],"additionalProperties":false}}},"required":["actions"],"additionalProperties":false}"#,
            ),
            Builtin::RunWorkflow => ToolSpec::new(
                self.name(),
                "Run a task DAG: each task starts as soon as its dependencies complete and resource capacity permits. \
                 Use owned_paths and worktree isolation to control shared-file conflicts. read_only tasks enforce read-only capabilities and can share the workspace concurrently. Shared writers without owned_paths run exclusively; owned_paths is coordination metadata, not a security boundary. \
                 Legacy phases remain supported as ordered dependency barriers, subject to the same conflict controls. id, deps, depends_on, owned_paths and context belong only in top-level tasks; placing them in phase tasks is rejected before any task starts. \
                 Task descriptions must be self-contained; dependency results and artifact IDs are handed to dependent tasks. \
                 The result already contains each logical task's summary: tasks[].id is a logical label, agent_id is its actual reusable child ID, result_id pages that exact node's full output via TaskControl result/artifact_id, and artifacts are patch IDs. Do not call TaskControl once per completed task just to repeat its summary.",
                r#"{"type":"object","properties":{
                    "name":{"type":"string","description":"short workflow name, shown in progress"},
                    "tasks":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"prompt":{"type":"string"},"depends_on":{"type":"array","items":{"type":"string"}},"deps":{"type":"array","items":{"type":"string"}},"context":{"type":"string"},"isolation":{"type":"string","enum":["none","worktree"]},"owned_paths":{"type":"array","items":{"type":"string"}},"read_only":{"type":"boolean","default":false},"estimated_ms":{"type":"integer","minimum":1,"description":"optional expected duration; complete DAG estimates enable critical-path priority"},"result_format":{"type":"string","enum":["text","task_result"]}},"required":["id","prompt"]}},
                    "phases":{"type":"array","description":"phases in order. Phases are barriers: a later phase can read every earlier phase's output.","items":{
                      "type":"object",
                      "properties":{
                        "title":{"type":"string","description":"what this phase is doing, in one sentence"},
                        "tasks":{"type":"array","description":"sub-tasks ready after the previous phase, scheduled subject to capacity and shared-path conflicts","items":{
                          "type":"object",
                          "properties":{
                            "prompt":{"type":"string","description":"sub-agent task description, must be self-contained"},
                            "inherit_context":{"type":"boolean","description":"whether to include the last few turns of the current conversation, default no"},
                            "isolation":{"type":"string","enum":["none","worktree"],"description":"none (default) shares the current directory. worktree gives this task its own git checkout. Use worktree for independent edits to overlapping files. Shared legacy tasks run exclusively; use the task DAG with owned_paths for disjoint shared-file work. Output is not merged automatically; the receipt includes the worktree path and artifact_ids"},
                            "read_only":{"type":"boolean","default":false},
                            "estimated_ms":{"type":"integer","minimum":1},
                            "result_format":{"type":"string","enum":["text","task_result"]}
                          },
                          "required":["prompt"]}}
                      },
                      "required":["title","tasks"]}}
                  },"required":["name"],"anyOf":[{"required":["phases"]},{"required":["tasks"]}]}"#,
            ),
        }
    }

    pub async fn execute(self, call: &ToolCall, ctx: &ToolContext) -> ToolOutcome {
        let args: serde_json::Value = match serde_json::from_str(&call.arguments) {
            Ok(v) => v,
            Err(e) => {
                if let Some(repaired) = modu_core::json_repair::repair_json_object(&call.arguments)
                    && let Ok(v) = serde_json::from_str::<serde_json::Value>(&repaired)
                {
                    v
                } else {
                    return ToolOutcome::error(
                        call.id.clone(),
                        format!(
                            "arguments are not valid JSON: {e}\nraw arguments: {}",
                            call.arguments
                        ),
                    );
                }
            }
        };

        match self {
            Builtin::Bash => run_bash(call, &args, ctx).await,
            Builtin::Read => {
                let (owned_call, args, ctx) = (call.clone(), args.clone(), ctx.clone());
                crate::blocking::run(move || run_read(&owned_call, &args, &ctx))
                    .await
                    .unwrap_or_else(|e| ToolOutcome::error(call.id.clone(), e))
            }
            Builtin::ReadMany => {
                let (owned_call, args, ctx) = (call.clone(), args.clone(), ctx.clone());
                crate::blocking::run(move || run_read_many(&owned_call, &args, &ctx))
                    .await
                    .unwrap_or_else(|e| ToolOutcome::error(call.id.clone(), e))
            }
            Builtin::Search | Builtin::Glob => {
                crate::local_search::run(call, &args, ctx, self == Builtin::Search).await
            }
            Builtin::Process => run_process(call, &args, ctx).await,
            Builtin::Verify => crate::verify::run(call, &args, ctx).await,
            Builtin::CodeIntel => crate::codeintel::run(call, &args, ctx).await,
            Builtin::Write => run_write(call, &args, ctx),
            Builtin::Edit => run_edit(call, &args, ctx),
            Builtin::WebSearch => run_web_search(call, &args, ctx).await,
            Builtin::WebFetch => run_web_fetch(call, &args, ctx).await,
            Builtin::Task | Builtin::TaskControl | Builtin::ToolSearch => ToolOutcome::error(
                call.id.clone(),
                "The Task tool can only run inside the agent runtime (quota, parent context, model client). \
                 If you see this message, the dispatch layer failed to intercept it.",
            ),
            Builtin::Skill => ToolOutcome::error(
                call.id.clone(),
                "The Skill tool can only run inside the agent runtime (the skill set is held by the system prompt). \
                 If you see this message, the dispatch layer failed to intercept it.",
            ),
            Builtin::UpdatePlan => ToolOutcome::error(
                call.id.clone(),
                "The UpdatePlan tool can only run inside the agent runtime (the list is per-session state \
                 and must stay visible on the UI). If you see this message, the dispatch layer failed to intercept it.",
            ),
            Builtin::RunActions => ToolOutcome::error(
                call.id.clone(),
                "The RunActions tool can only run inside the agent runtime. If you see this message, the dispatch layer failed to intercept it.",
            ),
            Builtin::RunWorkflow => ToolOutcome::error(
                call.id.clone(),
                "The RunWorkflow tool can only run inside the agent runtime (orchestration needs quota, a model client, \
                 and the parent context). If you see this message, the dispatch layer failed to intercept it.",
            ),
        }
    }
}

/// Timeout requested by this call.
///
/// The model may raise it for the job: in drawing takeoff, a single-image
/// extract and a batch conversion differ by two orders of magnitude, so
/// one default is necessarily wrong for one of them.
fn request_timeout(args: &serde_json::Value, ctx: &ToolContext) -> Duration {
    let Some(secs) = args.get("timeout_seconds").and_then(|v| v.as_u64()) else {
        return ctx.timeout;
    };
    Duration::from_secs(secs.clamp(1, exec::MAX_TIMEOUT.as_secs()))
}

fn str_arg<'a>(args: &'a serde_json::Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing required string argument `{key}`"))
}

/// Resolve a relative path under the working directory.
///
/// No path-escape interception — the sandbox is a separate concern, and
/// "forbid anything outside the working directory" would block legitimate
/// needs such as reading system headers or inspecting global config.
/// Permission is decided by the policy above.
pub(crate) fn resolve(ctx: &ToolContext, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        ctx.cwd
            .join(crate::verify::current_checkout_suffix(ctx, p).unwrap_or(p))
    }
}

async fn run_bash(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    // Admission and snapshots happen before scheduling. AllowOnce grants may
    // be revoked as soon as the yielded call returns; the approved command
    // must not race a second permission check in its detached future.
    let snapshot_note = match prepare_bash(call, args, ctx) {
        Ok(note) => note,
        Err(out) => return out,
    };
    if let Some(wait) = args.get("yield_time_ms").and_then(|v| v.as_u64()) {
        let mut owned = ctx.clone();
        // The job must not own its registry, or session drop could not cancel it.
        owned.processes = Default::default();
        let call_owned = call.clone();
        let args_owned = args.clone();
        let output = std::sync::Arc::new(crate::output::OutputFeed::default());
        let capture = output.clone();
        let cleanup = exec::CleanupState::default();
        let command_cleanup = cleanup.clone();
        let id = match ctx
            .processes
            .start_tracked_with_output(
                async move {
                    run_prepared_bash(
                        &call_owned,
                        &args_owned,
                        &owned,
                        snapshot_note,
                        Some(capture),
                        command_cleanup,
                    )
                    .await
                },
                Some(output),
                Some(cleanup),
            )
            .await
        {
            Ok(id) => id,
            Err(e) => return ToolOutcome::error(call.id.clone(), e),
        };
        return process_result(
            call,
            &id,
            ctx.processes.poll(&id, wait.clamp(1, 60_000), false).await,
            &ctx.processes,
            None,
        );
    }
    run_prepared_bash(
        call,
        args,
        ctx,
        snapshot_note,
        None,
        exec::CleanupState::default(),
    )
    .await
}

fn process_result(
    call: &ToolCall,
    id: &str,
    result: Result<Option<ToolOutcome>, String>,
    processes: &crate::process::Processes,
    clamped_note: Option<String>,
) -> ToolOutcome {
    match result {
        Ok(None) => {
            let note = clamped_note.unwrap_or_default();
            ToolOutcome::ok(
                call.id.clone(),
                format!(
                    "session_id: {id}\n{}\n[command running; use Process(action=\"wait\") to wait for completion, or poll/cancel]{note}",
                    processes.take_output(id)
                ),
            )
        }
        Ok(Some(mut out)) => {
            out.call_id = call.id.clone();
            out
        }
        Err(e) => ToolOutcome::error(call.id.clone(), e),
    }
}

async fn run_process(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    let id = match args.get("session_id") {
        Some(serde_json::Value::String(id)) => id.clone(),
        Some(value) if value.as_u64().is_some_and(|id| id > 0) => value
            .as_u64()
            .expect("validated integer handle")
            .to_string(),
        _ => {
            return ToolOutcome::error(
                call.id.clone(),
                "session_id must be a string or a positive integer returned by Bash",
            );
        }
    };
    let (cancel, is_wait) = match args.get("action").and_then(|v| v.as_str()) {
        Some("poll") => (false, false),
        Some("wait") => (false, true),
        Some("cancel") => (true, false),
        _ => return ToolOutcome::error(call.id.clone(), "action must be poll, wait, or cancel"),
    };
    let cap = crate::process::MAX_PROCESS_WAIT_MS;
    let requested = args.get("wait_ms").and_then(|v| v.as_u64());
    let clamped_note = (!cancel)
        .then_some(requested)
        .flatten()
        .filter(|&ms| ms > cap)
        .map(|ms| format!(" [wait_ms {ms}ms clamped to {cap}ms]"));
    let wait = if cancel {
        60_000
    } else if is_wait {
        requested.unwrap_or(cap).min(cap)
    } else {
        requested.unwrap_or(0).min(cap)
    };
    process_result(
        call,
        &id,
        ctx.processes.poll(&id, wait, cancel).await,
        &ctx.processes,
        clamped_note,
    )
}

/// Freeze admission for this exact immutable call before it can yield.
fn prepare_bash(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> Result<Option<String>, ToolOutcome> {
    let command = str_arg(args, "command").map_err(|e| ToolOutcome::error(call.id.clone(), e))?;
    if let Some(reason) = ctx
        .permissions
        .check_command(command, &ctx.cwd)
        .block_reason()
    {
        return Err(ToolOutcome::error(call.id.clone(), reason));
    }
    if let Some(seen) = ctx.seen.as_ref() {
        for touched in modu_core::touched_paths(command, &ctx.cwd).paths {
            if touched.resolved {
                seen.note_bash_touched(&touched.path);
            }
        }
    }
    Ok(snapshot_before_bash(ctx, command))
}

/// Only called with the same arguments/context admitted by prepare_bash.
async fn run_prepared_bash(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
    snapshot_note: Option<String>,
    output: Option<std::sync::Arc<crate::output::OutputFeed>>,
    cleanup: exec::CleanupState,
) -> ToolOutcome {
    let command = args["command"].as_str().expect("prepared Bash command");
    match exec::run_shell_progress_tracked(
        command,
        &ctx.cwd,
        request_timeout(args, ctx),
        ctx.truncation,
        ctx.sandbox.as_ref(),
        output.clone(),
        cleanup,
    )
    .await
    {
        Ok(out) => {
            // Take the fields we need before moving content — a partial move cannot borrow `out` afterwards
            let succeeded = out.is_success();
            let mut body = if output.is_some() {
                format!(
                    "\n[command completed; exit_code={:?}; timed_out={}]",
                    out.exit_code, out.timed_out
                )
            } else {
                out.content
            };
            body.push_str(unittest_evidence_hint(command));
            if command.contains("-m unittest") {
                let receipt = unittest_summary_receipt(&body);
                body.push_str(&receipt);
            }
            if !succeeded
                && !out.timed_out
                && let Some(code) = out.exit_code
            {
                body.push_str(&format!("\n[exit code {code}]"));
            }
            // 快照说明跟着**结果**走，不跟错误走：用户要看到的是"这条命令动过什么、
            // 哪些还能还原"，成功失败都一样（失败也可能已经删掉一半）。
            if let Some(note) = &snapshot_note {
                body.push_str(note);
            }
            if succeeded {
                ToolOutcome::ok(call.id.clone(), body)
            } else {
                ToolOutcome::error(call.id.clone(), body)
            }
        }
        Err(e) => ToolOutcome::error(
            call.id.clone(),
            format!("command execution or cleanup failed: {e}"),
        ),
    }
}

fn unittest_evidence_hint(command: &str) -> &'static str {
    let words = command.split_whitespace().collect::<Vec<_>>();
    let Some(start) = words.windows(2).position(|pair| pair == ["-m", "unittest"]) else {
        return "";
    };
    let targets = words[start + 2..]
        .iter()
        .copied()
        .take_while(|word| !word.contains(';') && !matches!(*word, "&&" | "||" | "|"))
        .collect::<Vec<_>>();
    if targets.first() == Some(&"discover")
        || targets
            .iter()
            .any(|word| matches!(*word, "-v" | "--verbose"))
        || targets.iter().filter(|word| !word.starts_with('-')).count() < 2
    {
        return "";
    }
    "\n[unittest evidence: combined summary only; module-level counts unavailable. Run selectors separately or use -v before reporting per-module passed/failed.]"
}

/// Make the arithmetic in Python's per-run summary explicit. A combined invocation
/// still has only one summary; this receipt must never invent module-level counts.
fn unittest_summary_receipt(output: &str) -> String {
    let mut pending = None;
    let mut rows = Vec::new();
    for raw in output.lines() {
        let mut line = raw.trim();
        for prefix in ["[stderr]", "[stdout]"] {
            if let Some(rest) = line.strip_prefix(prefix) {
                line = rest.trim();
                break;
            }
        }
        if let Some(rest) = line.strip_prefix("Ran ") {
            pending = rest
                .split_once(" tests in ")
                .and_then(|(n, _)| n.parse::<usize>().ok());
            continue;
        }
        let Some(ran) = pending else { continue };
        let status = if line == "OK" || line.starts_with("OK (") {
            Some((0, 0, 0))
        } else if let Some(fields) = line
            .strip_prefix("FAILED (")
            .and_then(|rest| rest.strip_suffix(')'))
        {
            let mut failures = 0usize;
            let mut errors = 0usize;
            let mut skipped = 0usize;
            for field in fields.split(',') {
                let Some((key, value)) = field.trim().split_once('=') else {
                    continue;
                };
                let count = value.parse::<usize>().unwrap_or(0);
                match key {
                    "failures" => failures = count,
                    "errors" => errors = count,
                    "skipped" => skipped = count,
                    _ => {}
                }
            }
            Some((failures, errors, skipped))
        } else {
            None
        };
        if let Some((failures, errors, skipped)) = status {
            if let Some(passed) =
                ran.checked_sub(failures.saturating_add(errors).saturating_add(skipped))
            {
                rows.push(format!(
                    "suite={} ran={ran} passed={passed} failed={} skipped={skipped}",
                    rows.len() + 1,
                    failures.saturating_add(errors)
                ));
            }
            pending = None;
        }
    }
    if rows.is_empty() {
        String::new()
    } else {
        format!(
            "\n[unittest summaries derived from runner output: {}]",
            rows.join("; ")
        )
    }
}

fn run_read_many(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    let Some(files) = args
        .get("files")
        .and_then(|v| v.as_array())
        .filter(|v| !v.is_empty() && v.len() <= 16)
    else {
        return ToolOutcome::error(call.id.clone(), "files must contain 1 to 16 read requests");
    };
    let mut expanded = Vec::new();
    for file in files {
        let path = file
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("<missing path>");
        let resolved = resolve(ctx, path);
        // Do not follow a directory symlink. Every expanded child still passes
        // through Read's normal permission, binary, size, and seen-file checks.
        if std::fs::symlink_metadata(&resolved).is_ok_and(|meta| meta.is_dir()) {
            if let Some(reason) = ctx.permissions.check_read(&resolved).block_reason() {
                return ToolOutcome::error(call.id.clone(), reason);
            }
            if file.get("offset").is_some() || file.get("limit").is_some() {
                return ToolOutcome::error(
                    call.id.clone(),
                    format!("{path} is a directory; offset/limit require explicit file paths"),
                );
            }
            let entries = match std::fs::read_dir(&resolved) {
                Ok(entries) => entries,
                Err(err) => {
                    return ToolOutcome::error(
                        call.id.clone(),
                        format!("cannot list directory {}: {err}", resolved.display()),
                    );
                }
            };
            let mut children = Vec::new();
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        return ToolOutcome::error(
                            call.id.clone(),
                            format!("cannot list directory {}: {err}", resolved.display()),
                        );
                    }
                };
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if name.starts_with('.') || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    continue;
                }
                children.push(
                    std::path::Path::new(path)
                        .join(name)
                        .to_string_lossy()
                        .into_owned(),
                );
            }
            children.sort();
            if children.is_empty() {
                return ToolOutcome::error(
                    call.id.clone(),
                    format!(
                        "{path} has no direct non-hidden regular files; use Glob to select files"
                    ),
                );
            }
            if expanded.len() + children.len() > 16 {
                return ToolOutcome::error(
                    call.id.clone(),
                    format!(
                        "directory {path} expands past the 16-file ReadMany cap; use Glob to select files"
                    ),
                );
            }
            expanded.extend(children.into_iter().map(|child| {
                let request = serde_json::json!({"path": child});
                (child, request)
            }));
        } else {
            if expanded.len() == 16 {
                return ToolOutcome::error(
                    call.id.clone(),
                    "ReadMany expands past the 16-file cap; use Glob to select files",
                );
            }
            expanded.push((path.to_string(), file.clone()));
        }
    }
    let mut body = String::new();
    let mut failed = false;
    let mut bounded = ctx.clone();
    bounded.truncation.head_bytes /= expanded.len();
    bounded.truncation.tail_bytes /= expanded.len();
    for (path, request) in expanded {
        // Images are intentionally not batched: sixteen images could exceed request limits.
        let out = if let Some(reason) = ctx
            .permissions
            .check_read(&resolve(ctx, &path))
            .block_reason()
        {
            ToolOutcome::error(call.id.clone(), reason)
        } else if sniff_image(&read_header(&resolve(ctx, &path))).is_some() {
            ToolOutcome::error(call.id.clone(), "use Read for images")
        } else {
            run_read(call, &request, &bounded)
        };
        failed |= out.is_error;
        let _ = writeln!(body, "--- {path} ---\n{}", out.content);
    }
    if failed {
        ToolOutcome::error(call.id.clone(), body)
    } else {
        ToolOutcome::ok(call.id.clone(), body)
    }
}

#[path = "large_read.rs"]
mod large_read;

fn run_read(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    let path_str = match str_arg(args, "path") {
        Ok(p) => p,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    let path = resolve(ctx, path_str);
    if let Some(reason) = ctx.permissions.check_read(&path).block_reason() {
        return ToolOutcome::error(call.id.clone(), reason);
    }

    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => {
            return ToolOutcome::error(
                call.id.clone(),
                format!("cannot read {}: {e}", path.display()),
            );
        }
    };

    if meta.is_dir() {
        return ToolOutcome::error(
            call.id.clone(),
            format!("{} is a directory, not a file", path.display()),
        );
    }
    if !meta.is_file() {
        return ToolOutcome::error(call.id.clone(), "Read requires a regular file");
    }

    // Images keep their provider byte cap, including when a text slice was requested.
    let header = read_header(&path);
    if let Some(media_type) = sniff_image(&header) {
        return read_image(call, ctx, &path, media_type, meta.len());
    }
    if meta.len() > MAX_READ_BYTES {
        return large_read::run(call, args, ctx, &path);
    }

    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            return ToolOutcome::error(call.id.clone(), format!("read failed: {e}"));
        }
    };

    // Binary-file detection: a NUL byte in the first chunk is enough to say it is not text
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return ToolOutcome::error(
            call.id.clone(),
            format!(
                "{} looks like a binary file and cannot be read as text",
                path.display()
            ),
        );
    }

    let text = String::from_utf8_lossy(&bytes);
    let offset = args
        .get("offset")
        .and_then(|v| v.as_u64())
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize);

    if limit == Some(0) {
        return ToolOutcome::error(call.id.clone(), "limit must be a positive line count");
    }
    let total_lines = text.lines().count();
    if total_lines == 0 && offset == 1 {
        if let Some(seen) = ctx.seen.as_ref() {
            seen.note_content(&path, &bytes);
        }
        return ToolOutcome::ok(
            call.id.clone(),
            format!(
                "[Read receipt: total_lines=0; selected_lines=none; selection_reaches_eof=true; output_truncated=false. File is empty; there are no numbered source lines to cite.]{}",
                json_syntax_receipt(&path, &bytes)
            ),
        );
    }
    let start = offset - 1;
    if start >= total_lines {
        return ToolOutcome::error(
            call.id.clone(),
            format!("starting line {offset} is past the end of the file ({total_lines} lines)"),
        );
    }

    let mut out = String::new();
    let mut written = 0usize;
    for (i, line) in text.lines().enumerate().skip(start) {
        if let Some(l) = limit
            && written >= l
        {
            break;
        }
        // Line-number width is aligned to the total, so it is easy to read
        out.push_str(&format!("{:>6}\t{line}\n", i + 1));
        written += 1;
    }

    if written < total_lines - start {
        out.push_str(&format!(
            "\n[shown lines {}–{} of {}]",
            offset,
            offset + written - 1,
            total_lines
        ));
    }

    // 记下"这个文件我看过了"：它之后的第一次改动要拿这个戳比对，
    // 中间被别人改过就拒绝写（见 `stale_write_guard`）
    if let Some(seen) = ctx.seen.as_ref() {
        seen.note_content(&path, &bytes);
    }

    let (content, truncated) = ctx.truncation.apply(&out);
    // 元数据位于截断之后；EOF只描述选择范围，不能冒充正文未经裁剪。
    ToolOutcome::ok(
        call.id.clone(),
        format!(
            "{content}\n[Read receipt: total_lines={total_lines}; selected_lines={offset}..{}; selection_reaches_eof={}; output_truncated={truncated}. Cite only displayed numbered source lines.]{}",
            start + written,
            start + written == total_lines,
            json_syntax_receipt(&path, &bytes)
        ),
    )
}

/// 读文件开头的一小段（闻图用）。读不到就当空——后面的路径会自己报错。
fn read_header(path: &Path) -> Vec<u8> {
    use std::io::Read as _;
    let mut buf = [0u8; 16];
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(mut f) = options.open(path) else {
        return Vec::new();
    };
    if !f.metadata().is_ok_and(|meta| meta.is_file()) {
        return Vec::new();
    }
    match f.read(&mut buf) {
        Ok(n) => buf[..n].to_vec(),
        Err(_) => Vec::new(),
    }
}

/// 这是哪种图？`None` = 不是我们认得的图，按文本/二进制那条路走。
///
/// 认的是**内容**而不是扩展名：`foo.png` 里装的东西五花八门，而"扩展名说是 PNG 就
/// 当 PNG 发出去"会被 provider 整条拒掉，模型只看到一句莫名其妙的报错。
///
/// 只认 png / jpeg / gif / webp —— 这四种是 Anthropic 与 OpenAI **都**接受的；
/// BMP、TIFF、PDF 等一律返回 `None`，继续走原来的路（PDF 现在仍然读不了文本，
/// 这是诚实的：把它当图发出去两家都会拒）。
fn sniff_image(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    // WebP 是 RIFF 容器：`RIFF` + 4 字节长度 + `WEBP`
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// 把一张图作为工具结果回给模型（文本说明 + 图本身）。
fn read_image(
    call: &ToolCall,
    ctx: &ToolContext,
    path: &Path,
    media_type: &str,
    len: u64,
) -> ToolOutcome {
    // 给出路而不是只说"不行"：缩图是模型自己就能干的事（一条 sips/python），
    // 只说"太大"它会再试一次同样的读
    let too_large = |size: u64| {
        ToolOutcome::error(
            call.id.clone(),
            format!(
                "{} is {:.1} MB, too large to send to the model (cap {} MB per image). \
                 Shrink or crop it first (e.g. `sips -Z 1568 <file> --out small.png`), \
                 then read that file.",
                path.display(),
                size as f64 / 1_048_576.0,
                MAX_IMAGE_BYTES / 1_048_576
            ),
        )
    };
    // 先按 stat 的尺寸挡一次，省下把超大文件整个读进内存
    if len > MAX_IMAGE_BYTES {
        return too_large(len);
    }
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            return ToolOutcome::error(call.id.clone(), format!("read failed: {e}"));
        }
    };
    // 再按**真正读到的**尺寸挡一次：stat 与 read 之间文件可能被别人写大了
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return too_large(bytes.len() as u64);
    }
    let encoded = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    };
    // 与文本那条路一样记"看过"：覆盖一张刚读过的图同样会撞上陈旧性检查
    if let Some(seen) = ctx.seen.as_ref() {
        seen.note_content(path, &bytes);
    }
    ToolOutcome::ok(
        call.id.clone(),
        format!(
            "{} ({media_type}, {:.1} KB) — the image itself is attached to this result.",
            path.display(),
            len as f64 / 1024.0
        ),
    )
    .with_image(media_type, encoded)
}

/// 轻量语法回执，不改变写入内容，不冒充schema或业务验证。
fn json_syntax_receipt(path: &Path, content: &[u8]) -> String {
    if path.extension().and_then(|p| p.to_str()) != Some("json") {
        return String::new();
    }
    if content.len() > 1_048_576 {
        return "\n[JSON syntax: not checked; size exceeds 1 MiB receipt budget]".into();
    }
    let content = match std::str::from_utf8(content) {
        Ok(content) => content,
        Err(_) => return "\n[JSON syntax: invalid UTF-8; displayed replacement characters do not certify the original bytes]".into(),
    };
    match serde_json::from_str::<serde::de::IgnoredAny>(content) {
        Ok(_) => "\n[JSON syntax: valid; schema and semantic correctness not checked]".into(),
        Err(error) if error.to_string().starts_with("recursion limit exceeded") => {
            "\n[JSON syntax: not checked; parser nesting limit]".into()
        }
        Err(error) => format!(
            "\n[JSON syntax: invalid ({error}); content was not changed by this syntax check]"
        ),
    }
}

fn run_write(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    let path_str = match str_arg(args, "path") {
        Ok(p) => p,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    let content = match str_arg(args, "content") {
        Ok(c) => c,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    let path = resolve(ctx, path_str);
    if let Some(reason) = ctx.permissions.check_write(&path).block_reason() {
        return ToolOutcome::error(call.id.clone(), reason);
    }

    if let Some(parent) = path.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return ToolOutcome::error(
            call.id.clone(),
            format!("cannot create directory {}: {e}", parent.display()),
        );
    }

    if let Some(why) = stale_write_guard(ctx, &path, "Write") {
        return ToolOutcome::error(call.id.clone(), why);
    }

    let warning = snapshot_before_write(ctx, &path);
    match std::fs::write(&path, content) {
        Ok(()) => {
            // 写完的这份内容也算"看过"：紧接着再改一次不该被自己刚写的挡下来
            if let Some(seen) = ctx.seen.as_ref() {
                seen.note_content(&path, content.as_bytes());
            }
            ToolOutcome::ok(
                call.id.clone(),
                format!(
                    "wrote {} ({} lines, {} bytes){}{}",
                    path.display(),
                    content.lines().count(),
                    content.len(),
                    warning.unwrap_or_default(),
                    json_syntax_receipt(&path, content.as_bytes())
                ),
            )
        }
        Err(e) => ToolOutcome::error(
            call.id.clone(),
            format!("failed to write {}: {e}", path.display()),
        ),
    }
}

/// Replace one span of text in a file.
///
/// # Three refusal rules, all so "the model does not think it edited correctly"
///
/// 1. **`old_string` cannot be empty.** An empty string matches every
///    character boundary in `str::replace`, so the "replace" inserts into
///    every gap — the file is destroyed on the spot, and the caller gets
///    success.
/// 2. **`old_string` must occur exactly once** (unless `replace_all` is
///    set). Picking the first of several is a guess: the context is not
///    enough to know which occurrence is meant, a wrong guess is a wrong
///    edit, and that error does not report. This step finishes **before
///    the write**.
/// 3. **Old and new must differ.** When they are the same the replace is a
///    no-op, but it would still report "replaced N places" — the model
///    then believes it is done and does not check.
///
/// # Failure messages must be actionable
///
/// Returning only "not found" leaves the model with one way out: read the
/// whole file and retry — which is the cost this tool exists to avoid. So:
/// - A newline mismatch (CRLF file vs LF `old_string`) is **called out**;
/// - On a miss, if the first line of `old_string` appears in the file, that line number is reported.
fn run_edit(call: &ToolCall, args: &serde_json::Value, ctx: &ToolContext) -> ToolOutcome {
    let path_str = match str_arg(args, "path") {
        Ok(p) => p,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    let old = match str_arg(args, "old_string") {
        Ok(s) => s,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    // `new_string` may be empty (that is a delete), so do not use str_arg's presence check
    let new = match args.get("new_string").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => {
            return ToolOutcome::error(
                call.id.clone(),
                "missing required string argument `new_string` (to delete, pass an empty string \"\")".to_string(),
            );
        }
    };
    let replace_all = args
        .get("replace_all")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let path = resolve(ctx, path_str);
    if let Some(reason) = ctx.permissions.check_write(&path).block_reason() {
        return ToolOutcome::error(call.id.clone(), reason);
    }

    if old.is_empty() {
        return ToolOutcome::error(
            call.id.clone(),
            "`old_string` cannot be empty — an empty string matches every position in the file, \
             and the result is not the edit you wanted. Use Write to create a new file."
                .to_string(),
        );
    }
    if old == new {
        return ToolOutcome::error(
            call.id.clone(),
            "`old_string` and `new_string` are identical, so this call would change nothing. \
             If you meant to change something else, check the original text."
                .to_string(),
        );
    }

    // Read once, write once. No other I/O in between — any delay between
    // read and write can collide with someone else's edit of the same
    // file, and Edit's whole value is that it only touches the matching span
    // 守卫放在**匹配之前**：文件变了的时候，模型该听到的是"它变了，重读"，
    // 而不是一句让人摸不着头脑的"没找到那段文本"——后者会把它推向"多读点上下文再试"，
    // 而真正的原因是文件已经不是它以为的那份了。
    if let Some(why) = stale_write_guard(ctx, &path, "Edit") {
        return ToolOutcome::error(call.id.clone(), why);
    }

    let text = match read_text_file(&path) {
        Ok(t) => t,
        Err(msg) => return ToolOutcome::error(call.id.clone(), msg),
    };

    let count = text.matches(old).count();
    if count == 0 {
        return ToolOutcome::error(
            call.id.clone(),
            format!(
                "that text was not found in {}.\n{}",
                path.display(),
                miss_hint(&text, old)
            ),
        );
    }
    if count > 1 && !replace_all {
        return ToolOutcome::error(
            call.id.clone(),
            format!(
                "that text occurs {count} times in {}, so it is unclear which occurrence to change.\n\
                 Add surrounding context to make it unique, \
                 or set \"replace_all\": true if every occurrence should change.",
                path.display()
            ),
        );
    }

    let updated = text.replace(old, new);
    let warning = snapshot_before_write(ctx, &path);
    if let Err(e) = write_preserving_mode(&path, &updated) {
        return ToolOutcome::error(
            call.id.clone(),
            format!("failed to write {}: {e}", path.display()),
        );
    }

    if let Some(seen) = ctx.seen.as_ref() {
        seen.note_content(&path, updated.as_bytes());
    }
    let removed = old.lines().count() as i64;
    let added = new.lines().count() as i64;
    let delta = added - removed;
    let where_ = if replace_all && count > 1 {
        format!("{count} places")
    } else {
        "1 place".to_string()
    };
    let shape = if delta == 0 {
        format!("{added} lines")
    } else {
        format!("{added} lines ({delta:+})")
    };
    ToolOutcome::ok(
        call.id.clone(),
        format!(
            "replaced {where_} in {}: {shape}{}{}",
            path.display(),
            warning.unwrap_or_default(),
            json_syntax_receipt(&path, updated.as_bytes())
        ),
    )
}

/// Record the original contents **before** writing. Returns a note to
/// attach for the caller (only when recording failed).
///
/// It sits here rather than elsewhere because both tools are
/// read-modify-write: the record must land before that last step; record
/// too late and you snapshot the new contents, and restore does nothing.
///
/// A failed record **does not block the write** — same stance as a disk
/// write failure: a full disk or a permission error should not stop a
/// running job. The cost is that this change cannot be undone, which
/// means **the user's insurance is gone**, so this sentence must appear
/// twice: once for a person (`eprintln`), once in the tool result (the
/// model and the person both see it).
///
/// `eprintln` alone is not enough — that only drops the message into a
/// stderr nobody may be watching, so "thought there was protection, there
/// wasn't" lasts until the moment restore is actually needed.
fn snapshot_before_write(ctx: &ToolContext, path: &Path) -> Option<String> {
    let cp = ctx.checkpoints.as_ref()?;
    match cp.record(path) {
        Ok(()) => None,
        Err(e) => {
            eprintln!(
                "[snapshot failed; this change to {} cannot be undone: {e}]",
                path.display()
            );
            Some(format!(
                "\n[note: snapshot failed; this change cannot be undone with /undo: {e}]"
            ))
        }
    }
}

/// 要改这个文件，先确认"模型看到的还是它现在的样子"。
///
/// 检查的是**这一条上下文**（见 [`crate::seen`]）：上一次 `Read` 之后文件被人改过，
/// 那么模型手上的内容就是旧的，写下去会无声盖掉那一笔。拦下来并让它重读，代价是一次
/// `Read`；放过去，代价是别人的改动消失且没人知道。
///
/// 判不了就不拦：没看过的文件（新建）没有"旧内容"可以盖。
fn stale_write_guard(ctx: &ToolContext, path: &Path, tool: &str) -> Option<String> {
    let seen = ctx.seen.as_ref()?;
    if !seen.changed_since_seen(path) {
        return None;
    }
    if seen.was_bash_touched(path) {
        return Some(format!(
            "{tool} refused: {} was modified by your own Bash command since you last read it. \
             Read it again and redo the change against the current contents, and prefer Edit/Write \
             over Bash for file edits so read tracking and /undo snapshots stay synchronized.",
            path.display()
        ));
    }
    Some(format!(
        "{tool} refused: {} changed since you last read it (someone else — the user, a linter, \
         or another sub-agent — edited it since). Read it again and redo the change against the \
         current contents, or the change you just computed would overwrite theirs.",
        path.display()
    ))
}

/// 一条 shell 命令动手之前，把它会**毁掉的内容**先存一份快照。
///
/// # 为什么
///
/// `Write` / `Edit` 都在改文件之前存快照，`/undo` 因此能救；而删除、移动、覆盖式复制
/// 只能走 Bash，Bash 原先一份都不存——**最不可逆的那类操作，恰好是唯一没有回退手段的**。
/// 真机上验过：`rm victim.txt` 之后 `/undo` 只会说"这个会话还没改过任何文件"。
///
/// # 存哪些
///
/// 用权限层那同一份解析（[`modu_core::touched_paths`]）：`rm`/`mv`/`cp`/`sed -i`/
/// `truncate`/`tee` 的路径操作数与重定向目标。**只存存在的文件**——不存在的记一条
/// "它本来就没有"，那是 `/undo` 的语义（还原=删掉），而记录不存在的文件只会白占地方。
///
/// 目录（`rm -rf dir`）会递归进去，但**有上限**：超过 [`DIR_WALK_MAX_FILES`] 个文件就
/// 停下并如实说"只存了这么多"。悄悄存一半比不存更坏——用户会以为整个目录都能回来。
fn snapshot_before_bash(ctx: &ToolContext, command: &str) -> Option<String> {
    let cp = ctx.checkpoints.as_ref()?;
    let touched = modu_core::touched_paths(command, &ctx.cwd);
    let mut recorded = 0usize;
    let mut skipped = 0usize;
    let mut truncated = false;

    for touched in &touched.paths {
        if !touched.resolved {
            // 展不开的路径：命令本身多半也会被权限层挡下；这里不猜它指哪儿
            continue;
        }
        let path = &touched.path;
        match std::fs::metadata(path) {
            Ok(m) if m.is_file() => match cp.record(path) {
                Ok(()) => recorded += 1,
                Err(_) => skipped += 1,
            },
            Ok(m) if m.is_dir() => {
                for (file, more) in walk_files(path, DIR_WALK_MAX_FILES) {
                    if cp.record(&file).is_ok() {
                        recorded += 1;
                    } else {
                        skipped += 1;
                    }
                    if !more {
                        break;
                    }
                }
                if count_files(path).is_some_and(|n| n > DIR_WALK_MAX_FILES) {
                    truncated = true;
                }
            }
            _ => {}
        }
    }

    if recorded == 0 && !truncated {
        return None;
    }
    let mut note = format!("\n[snapshot: {recorded} file(s) recorded before this command");
    if skipped > 0 {
        note.push_str(&format!(", {skipped} could not be recorded"));
    }
    if truncated {
        note.push_str(&format!(
            "; a directory had more than {DIR_WALK_MAX_FILES} files, so only part of it can be undone"
        ));
    }
    note.push(']');
    Some(note)
}

/// 一个目录里的文件（深度优先，最多 `max` 个）。返回的第二项表示"还能继续走"。
fn walk_files(dir: &Path, max: usize) -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= max {
                return out.into_iter().map(|p| (p, false)).collect();
            }
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t) if t.is_file() => out.push(path),
                _ => {}
            }
        }
    }
    out.into_iter().map(|p| (p, true)).collect()
}

fn count_files(dir: &Path) -> Option<usize> {
    let mut n = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).ok()?.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => stack.push(path),
                Ok(t) if t.is_file() => n += 1,
                _ => {}
            }
        }
    }
    Some(n)
}

/// Read a text file; on failure the message must **say what to do next**.
fn read_text_file(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!(
                "{} does not exist. Edit only changes existing files; use Write to create one.",
                path.display()
            )
        } else {
            format!("cannot read {}: {e}", path.display())
        }
    })?;
    if meta.is_dir() {
        return Err(format!("{} is a directory, not a file", path.display()));
    }
    if meta.len() > MAX_READ_BYTES {
        return Err(format!(
            "file too large ({:.1} MB, cap {} MB). Use Read to inspect a slice, then edit.",
            meta.len() as f64 / 1_048_576.0,
            MAX_READ_BYTES / 1_048_576
        ));
    }
    let bytes =
        std::fs::read(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    if bytes.iter().take(8192).any(|&b| b == 0) {
        return Err(format!(
            "{} looks like a binary file and cannot be edited as text",
            path.display()
        ));
    }
    // **Do not** use from_utf8_lossy here: replacing illegal bytes with
    // U+FFFD and writing them back quietly corrupts those bytes. If it
    // cannot be read, refuse clearly
    String::from_utf8(bytes).map_err(|_| {
        format!(
            "{} is not valid UTF-8 text and cannot be edited as text (a lossy conversion would permanently alter the illegal bytes)",
            path.display()
        )
    })
}

/// Write the file back, **keeping the mode**.
///
/// This is one `fs::write`, but that one line is the result of a round of
/// rework: it used to be "record the mode, write, chmod it back", with
/// tests. Mutation testing swapped it back to `fs::write` and the tests
/// still passed — because **it was equivalent all along**: `fs::write`
/// goes through `File::create`, which on an existing file is `O_TRUNC`,
/// truncating contents without touching the inode, so the mode stays.
/// Permissions are only set at **create** time, and Edit only changes
/// existing files (missing files are refused).
///
/// So those extra lines were pure overhead (an extra stat, an extra
/// chmod). This comment stays because it is unintuitive: intuition says
/// `fs::write` "resets" the mode, and in fact it does not.
///
/// What would actually break this is "delete then recreate" — that would
/// fall back to the umask default. The test pins that boundary.
fn write_preserving_mode(path: &Path, content: &str) -> std::io::Result<()> {
    std::fs::write(path, content)
}

/// On a miss, give a hint that can be followed directly.
fn miss_hint(text: &str, old: &str) -> String {
    // A newline mismatch is the most common cause, and the hardest to see:
    // the file is CRLF, and what the model copied from Read's output is LF.
    // Without calling it out, it will keep retrying the same span
    if text.contains("\r\n") && old.contains('\n') && !old.contains("\r\n") {
        return "The file uses CRLF line endings (Windows-style), but old_string uses LF.\n\
                Read the file and keep \\r\\n when you copy."
            .to_string();
    }
    // The first line appeared → report the line number, so the model can
    // fix it by reading that small region, without reading the whole file
    if let Some(first) = old.lines().next().filter(|l| !l.trim().is_empty())
        && let Some(lineno) = text.lines().position(|l| l.contains(first))
    {
        return format!(
            "its first line appears at line {}. Read that region and match the original (indentation and newlines must match).",
            lineno + 1
        );
    }
    "no matching text in the file. Read the actual contents first, then edit.".to_string()
}

/// Web search.
async fn run_web_search(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> ToolOutcome {
    let query = match str_arg(args, "query") {
        Ok(q) => q,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    if query.trim().is_empty() {
        return ToolOutcome::error(call.id.clone(), "`query` cannot be empty.".to_string());
    }
    let count = args
        .get("count")
        .and_then(|v| v.as_u64())
        .map(|v| v as usize)
        .unwrap_or(crate::search::DEFAULT_RESULTS);

    if let Some(reason) = ctx.permissions.check_fetch(query).block_reason() {
        return ToolOutcome::error(call.id.clone(), reason);
    }

    match crate::search::search(&ctx.search, query, count).await {
        Ok(hits) => {
            // Numbered + indented, so the model can cite by number ("hit 3")
            // and see at a glance which ones are worth opening
            let mut out = format!("search for `{query}` returned {} results:\n", hits.len());
            for (i, h) in hits.iter().enumerate() {
                let _ = writeln!(out, "\n[{}] {}\n    {}", i + 1, h.title, h.url);
                if !h.snippet.is_empty() {
                    let _ = writeln!(out, "    {}", h.snippet);
                }
            }
            let (content, _) = ctx.truncation.apply(&out);
            ToolOutcome::ok(call.id.clone(), content)
        }
        Err(e) => ToolOutcome::error(call.id.clone(), e.to_string()),
    }
}

/// Fetch the body of a URL.
async fn run_web_fetch(
    call: &ToolCall,
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> ToolOutcome {
    let url = match str_arg(args, "url") {
        Ok(u) => u,
        Err(e) => return ToolOutcome::error(call.id.clone(), e),
    };
    if let Some(reason) = ctx.permissions.check_fetch(url).block_reason() {
        return ToolOutcome::error(call.id.clone(), reason);
    }

    match crate::net::fetch(url, crate::net::DEFAULT_FETCH_TIMEOUT).await {
        Ok(got) => {
            let mut out = format!(
                "{} (HTTP {}, {} bytes{})\n\n",
                got.final_url,
                got.status,
                got.text.len(),
                if got.truncated { ", truncated" } else { "" }
            );
            out.push_str(&got.text);
            let (content, _) = ctx.truncation.apply(&out);
            ToolOutcome::ok(call.id.clone(), content)
        }
        Err(e) => ToolOutcome::error(call.id.clone(), e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn call(name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: Arc::from("c1"),
            name: Arc::from(name),
            arguments: Arc::from(args),
        }
    }

    fn ctx() -> ToolContext {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        ToolContext::new(std::env::temp_dir().join(format!(
            "modu-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )))
    }

    include!("large_read_tests.rs");

    // ---- permission-layer wiring ----
    //
    // Correctness of the policy itself is unit-tested in modu-core. This only
    // answers one question: **does the refusal actually happen inside the
    // tool** — a correct policy that is not wired up is the easiest miss.

    #[tokio::test]
    async fn write_outside_workspace_is_refused_and_leaves_no_file() {
        let c = setup();
        let target = std::env::temp_dir().join("modu-escaped-outside.txt");
        let _ = std::fs::remove_file(&target);

        let out = Builtin::Write
            .execute(
                &call(
                    "Write",
                    &serde_json::json!({ "path": target.to_str().unwrap(), "content": "x" })
                        .to_string(),
                ),
                &c,
            )
            .await;

        assert!(out.is_error, "an out-of-workspace write must fail");
        assert!(out.content.contains("outside workspace"));
        // The real property is "the file was not created", not only "an error was returned"
        assert!(!target.exists(), "a refused write must not leave a file");
    }

    #[tokio::test]
    async fn bash_touching_outside_workspace_is_refused() {
        let c = setup();
        let out = Builtin::Bash
            .execute(
                &call("Bash", r#"{"command":"rm -rf /tmp/modu-not-ours"}"#),
                &c,
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("outside workspace"));
    }

    #[tokio::test]
    async fn ordinary_work_still_passes_the_permission_layer() {
        // The permission layer's biggest risk is collateral damage: blocking
        // ordinary development is worse than having none
        let c = setup();
        let w = Builtin::Write
            .execute(&call("Write", r#"{"path":"ok.txt","content":"hi"}"#), &c)
            .await;
        assert!(
            !w.is_error,
            "a write inside the workspace should not be refused: {}",
            w.content
        );

        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"ok.txt"}"#), &c)
            .await;
        assert!(!r.is_error);

        let b = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    r#"{"command":"echo hi > made.txt && cat made.txt"}"#,
                ),
                &c,
            )
            .await;
        assert!(
            !b.is_error,
            "a redirect inside the workspace should not be refused: {}",
            b.content
        );
        assert!(b.content.contains("hi"));
    }

    #[tokio::test]
    async fn redirection_outside_workspace_is_refused() {
        // Redirects are a different code path from Write; check once on their own
        let c = setup();
        let target = std::env::temp_dir().join("modu-redirect-outside.txt");
        let _ = std::fs::remove_file(&target);

        let cmd = format!("echo hi > {}", target.display());
        let out = Builtin::Bash
            .execute(
                &call("Bash", &serde_json::json!({ "command": cmd }).to_string()),
                &c,
            )
            .await;

        // Returning a refusal as success would make the model think the edit
        // landed, and every later inference would rest on a false premise
        assert!(out.is_error);
        assert!(out.content.contains("outside workspace"));
        assert!(
            !target.exists(),
            "a refused redirect must not actually write the file"
        );
    }

    #[test]
    fn tool_call_fields_feed_the_display_helper_directly() {
        // Both CLI and modu compose `Read(src/main.rs)` this way;
        // the summary takes (name, args) rather than &ToolCall so both can use it directly
        let c = call("Read", r#"{"path":"src/main.rs"}"#);
        assert_eq!(
            crate::display::describe_call(&c.name, &c.arguments),
            "src/main.rs"
        );
    }

    fn setup() -> ToolContext {
        let c = ctx();
        let _ = std::fs::create_dir_all(&c.cwd);
        c
    }

    #[test]
    fn read_many_uses_the_current_isolated_checkout_when_its_alias_is_repeated() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let cwd = temp.0.join(".modu/worktrees/task-current");
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::write(cwd.join("app/input.txt"), "isolated input\n").unwrap();
        let c = ToolContext::new(&cwd);
        let args = serde_json::json!({
            "files":[{"path":".modu/worktrees/task-current/app/input.txt"}]
        });

        let out = run_read_many(&call("ReadMany", &args.to_string()), &args, &c);
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("isolated input"), "{}", out.content);
    }

    #[test]
    fn checkout_alias_resolution_preserves_other_paths_and_write_boundaries() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let cwd = temp.0.join(".modu/worktrees/task-current");
        std::fs::create_dir_all(&cwd).unwrap();
        let c = ToolContext::new(&cwd);

        assert_eq!(
            resolve(&c, ".modu/worktrees/task-current/app/input.txt"),
            cwd.join("app/input.txt")
        );
        for raw in [
            ".modu/worktrees/task-other/app/input.txt",
            ".modu/worktrees/task-current/../task-other/app/input.txt",
            "app/input.txt",
        ] {
            assert_eq!(resolve(&c, raw), cwd.join(raw), "{raw}");
        }
        let absolute = temp.0.join("outside.txt");
        assert_eq!(resolve(&c, absolute.to_str().unwrap()), absolute);

        let write = serde_json::json!({
            "path":".modu/worktrees/task-current/app/output.txt",
            "content":"inside\n"
        });
        let out = run_write(&call("Write", &write.to_string()), &write, &c);
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(cwd.join("app/output.txt")).unwrap(),
            "inside\n"
        );
        assert!(
            !cwd.join(".modu/worktrees/task-current/app/output.txt")
                .exists()
        );
    }

    #[tokio::test]
    async fn glob_uses_the_same_checkout_alias_as_its_permission_check() {
        let temp = crate::snapshot::TempDir::new().unwrap();
        let cwd = temp.0.join(".modu/worktrees/task-current");
        std::fs::create_dir_all(cwd.join("app")).unwrap();
        std::fs::write(cwd.join("app/input.txt"), "inside\n").unwrap();
        let c = ToolContext::new(&cwd);
        let args = serde_json::json!({
            "path":".modu/worktrees/task-current/app",
            "pattern":"*.txt"
        });
        let out = Builtin::Glob
            .execute(&call("Glob", &args.to_string()), &c)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("input.txt"), "{}", out.content);
    }

    // ---- Edit: span replace ----
    //
    // It exists because **output tokens are the expensive kind** (5× on
    // Anthropic). Without it, changing one line still resends the whole
    // file — a 2000-line file, one wording tweak, tens of thousands of
    // output tokens.

    /// Create a temp file and return its path (relative to the working directory).
    fn write_file(c: &ToolContext, name: &str, content: &str) -> PathBuf {
        let p = c.cwd.join(name);
        std::fs::create_dir_all(&c.cwd).unwrap();
        std::fs::write(&p, content).unwrap();
        p
    }

    fn edit_args(path: &str, old: &str, new: &str) -> String {
        serde_json::json!({ "path": path, "old_string": old, "new_string": new }).to_string()
    }

    async fn edit(c: &ToolContext, args: String) -> ToolOutcome {
        Builtin::Edit.execute(&call("Edit", &args), c).await
    }

    #[tokio::test]
    async fn a_unique_match_is_replaced_and_nothing_else_moves() {
        let c = setup();
        let f = write_file(&c, "edit-unique.txt", "line one\nline two\nline three\n");

        let out = edit(
            &c,
            edit_args("edit-unique.txt", "line two", "edited line two"),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        // The real property is not "returned success", it is **the rest of the file is byte-identical**
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "line one\nedited line two\nline three\n"
        );
    }

    #[tokio::test]
    async fn an_empty_old_string_is_refused() {
        // The most dangerous input: an empty string matches **every**
        // character boundary in `str::replace`, so the "replace" inserts
        // new content into every gap — the file is destroyed on the spot,
        // and the model thinks it only changed one place
        let c = setup();
        let f = write_file(&c, "edit-empty.txt", "abc");
        let out = edit(&c, edit_args("edit-empty.txt", "", "X")).await;
        assert!(out.is_error, "an empty old_string must be refused");
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "abc",
            "a refused edit must not change the file"
        );
    }

    #[tokio::test]
    async fn an_empty_old_string_is_refused_even_with_replace_all() {
        // The previous test cannot isolate **this** rule: an empty string
        // necessarily "occurs more than once", so the "refuse multiple
        // matches" rule would catch it on the way — deleting the empty
        // check, the test would still pass (mutation testing found this).
        //
        // What actually separates the two rules is `replace_all`: it
        // exempts "occurs more than once", so the empty-string damage is
        // fully exposed — `replace` of empty inserts at **every character
        // boundary**, turning `abc` into `XaXbXcX`.
        let c = setup();
        let f = write_file(&c, "edit-empty-all.txt", "abc");
        let args = serde_json::json!({
            "path": "edit-empty-all.txt", "old_string": "", "new_string": "X",
            "replace_all": true
        })
        .to_string();
        let out = edit(&c, args).await;
        assert!(
            out.is_error,
            "an empty old_string plus replace_all must be refused"
        );
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "abc",
            "the file was destroyed by an empty-string replace"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn editing_preserves_the_file_mode() {
        // `std::fs::write` truncates and recreates with default permissions.
        // On a chmod 600 secret or a chmod 755 script, that quietly widens
        // the mode — silent, and a security-direction regression
        use std::os::unix::fs::PermissionsExt;
        let c = setup();
        let f = write_file(&c, "edit-mode.sh", "#!/bin/sh\necho 1\n");
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();

        let out = edit(&c, edit_args("edit-mode.sh", "echo 1", "echo 2")).await;
        assert!(!out.is_error, "{}", out.content);
        let mode = std::fs::metadata(&f).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "the edit changed the mode to {mode:o}");
    }

    #[tokio::test]
    async fn an_edit_that_changes_nothing_is_refused() {
        // When both sides are the same the replace is a no-op, but it would
        // still report "replaced" — the model then believes it is done and
        // does not check. Better to fail clearly once
        let c = setup();
        write_file(&c, "edit-noop.txt", "same content\n");
        let out = edit(
            &c,
            edit_args("edit-noop.txt", "same content", "same content"),
        )
        .await;
        assert!(
            out.is_error,
            "an edit that changes nothing should be refused, not reported as success"
        );
    }

    #[tokio::test]
    async fn a_missing_string_refuses_and_points_at_where_to_look() {
        // The failure message must be **actionable**. Saying only "not found"
        // leaves the model with one way out: read the whole file and retry —
        // which is the cost this tool exists to avoid
        let c = setup();
        write_file(&c, "edit-miss.txt", "line one\ntarget line\nline three\n");
        let out = edit(
            &c,
            edit_args("edit-miss.txt", "target line\nline four", "x"),
        )
        .await;

        assert!(out.is_error);
        assert!(out.content.contains("not found"), "{}", out.content);
        // The first line appeared at line 2 — report the number so the model can fix it by reading that region
        assert!(
            out.content.contains('2'),
            "should point at where the first line appears: {}",
            out.content
        );
    }

    #[tokio::test]
    async fn an_ambiguous_match_refuses_and_says_how_many() {
        // Multiple matches **must** be refused rather than picking the first:
        // the model's context is not enough to know which occurrence is
        // meant, a wrong guess is a wrong edit — and that error does not report
        let c = setup();
        let f = write_file(&c, "edit-ambig.txt", "same-name\nmiddle\nsame-name\n");
        let out = edit(&c, edit_args("edit-ambig.txt", "same-name", "changed")).await;

        assert!(out.is_error);
        assert!(
            out.content.contains('2'),
            "must say how many times it occurs: {}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "same-name\nmiddle\nsame-name\n"
        );
    }

    #[tokio::test]
    async fn replace_all_changes_every_occurrence() {
        // Only when explicitly asked are multiple places allowed to change
        let c = setup();
        let f = write_file(&c, "edit-all.txt", "same-name\nmiddle\nsame-name\n");
        let args = serde_json::json!({
            "path": "edit-all.txt", "old_string": "same-name", "new_string": "changed",
            "replace_all": true
        })
        .to_string();
        let out = edit(&c, args).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "changed\nmiddle\nchanged\n"
        );
    }

    #[tokio::test]
    async fn a_missing_file_is_refused_and_not_created() {
        // Creating a file is Write's job. Letting Edit create on the way
        // would turn "wrong filename" into "an extra empty file", and the
        // model would think the edit succeeded
        let c = setup();
        std::fs::create_dir_all(&c.cwd).unwrap();
        let out = edit(&c, edit_args("edit-does-not-exist.txt", "a", "b")).await;
        assert!(out.is_error);
        assert!(
            !c.cwd.join("edit-does-not-exist.txt").exists(),
            "a refused edit must not create a file"
        );
    }

    #[tokio::test]
    async fn new_string_may_be_empty_to_delete() {
        // Deleting is replacing with empty, which is legal — only an empty old_string is dangerous
        let c = setup();
        let f = write_file(&c, "edit-del.txt", "keep\ndelete-me\nkeep\n");
        let out = edit(&c, edit_args("edit-del.txt", "delete-me\n", "")).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "keep\nkeep\n");
    }

    #[tokio::test]
    async fn editing_outside_the_workspace_is_refused() {
        let c = setup();
        let outside = std::env::temp_dir().join("modu-edit-outside.txt");
        std::fs::write(&outside, "original").unwrap();

        let out = edit(
            &c,
            edit_args(outside.to_str().unwrap(), "original", "changed"),
        )
        .await;
        assert!(out.is_error, "an out-of-workspace edit must fail");
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "original",
            "a refused edit must not change a file outside the workspace"
        );
        let _ = std::fs::remove_file(&outside);
    }

    #[tokio::test]
    async fn a_crlf_file_says_why_the_match_failed() {
        // Files from Windows (drawings, config) are CRLF, and the
        // old_string the model writes is LF — reporting only "not found"
        // would make it keep retrying the same span. Must call out that
        // it is a newline mismatch
        let c = setup();
        write_file(&c, "edit-crlf.txt", "line one\r\ntarget line\r\n");
        let out = edit(&c, edit_args("edit-crlf.txt", "target line\n", "x\n")).await;

        assert!(out.is_error);
        assert!(
            out.content.contains("CRLF"),
            "did not say it is a newline mismatch: {}",
            out.content
        );
    }

    // ---- snapshot wiring ----
    //
    // Correctness of the store itself is unit-tested in `checkpoint`. This
    // only answers one question: **is it actually hanging off the write
    // path** — a correct mechanism that is not wired up is the easiest miss.

    fn with_checkpoints(
        tag: &str,
    ) -> (ToolContext, std::sync::Arc<crate::checkpoint::Checkpoints>) {
        let c = setup();
        let cp = std::sync::Arc::new(
            crate::checkpoint::Checkpoints::open(c.cwd.join(format!(".snap-{tag}"))).unwrap(),
        );
        (c.clone().with_checkpoints(cp.clone()), cp)
    }

    #[tokio::test]
    async fn write_snapshots_the_file_it_is_about_to_overwrite() {
        let (c, cp) = with_checkpoints("w");
        let f = write_file(&c, "snap-write.txt", "original\n");

        let out = Builtin::Write
            .execute(
                &call(
                    "Write",
                    &serde_json::json!({ "path": "snap-write.txt", "content": "overwritten\n" })
                        .to_string(),
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "overwritten\n");

        // The real property: the snapshot is the contents **before** the change
        assert_eq!(
            cp.restore_latest(&f).unwrap(),
            crate::checkpoint::Restored::Content(9)
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "original\n");
    }

    #[tokio::test]
    async fn a_write_after_someone_else_edited_the_file_is_refused() {
        // 这是并发子代理的真实场景：A 读过文件、B 改了它，A 再写就会**无声盖掉** B 那一笔。
        // 拦下来的代价是一次 Read；放过去的代价是别人的改动消失且没人知道。
        let c = setup()
            .clone()
            .with_seen(std::sync::Arc::new(crate::seen::Seen::new()));
        let f = write_file(&c, "shared.txt", "v1\n");

        // 模型看过它
        let out = Builtin::Read
            .execute(
                &call(
                    "Read",
                    &serde_json::json!({ "path": "shared.txt" }).to_string(),
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);

        // 别人（用户/另一个子代理/linter）在这中间改了它
        std::fs::write(&f, "别人改过的内容\n").unwrap();

        let out = edit(&c, edit_args("shared.txt", "v1", "v2")).await;
        assert!(out.is_error, "该拦下来：{}", out.content);
        assert!(
            out.content.contains("changed since you last read"),
            "{}",
            out.content
        );
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "别人改过的内容\n",
            "拒绝之后文件必须原样不动"
        );

        // Write 同样拦
        let out = Builtin::Write
            .execute(
                &call(
                    "Write",
                    &serde_json::json!({ "path": "shared.txt", "content": "clobber\n" })
                        .to_string(),
                ),
                &c,
            )
            .await;
        assert!(out.is_error, "Write 也要拦：{}", out.content);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "别人改过的内容\n");

        // 重读之后就放行——拦的目的是让它重读，不是让它做不下去
        Builtin::Read
            .execute(
                &call(
                    "Read",
                    &serde_json::json!({ "path": "shared.txt" }).to_string(),
                ),
                &c,
            )
            .await;
        let out = edit(&c, edit_args("shared.txt", "别人改过的内容", "v2")).await;
        assert!(!out.is_error, "重读之后该放行：{}", out.content);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2\n");

        // 自己连着改两次不该被自己刚写的那次挡下来
        let out = edit(&c, edit_args("shared.txt", "v2", "v3")).await;
        assert!(!out.is_error, "自己刚写的不算别人改的：{}", out.content);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v3\n");
    }

    #[tokio::test]
    async fn a_brand_new_file_is_not_blocked_by_the_guard() {
        // 没看过 = 判不了 = 不拦：新建文件没有"旧内容"可以盖，拦下来只会挡住正常操作
        let c = setup()
            .clone()
            .with_seen(std::sync::Arc::new(crate::seen::Seen::new()));
        let out = Builtin::Write
            .execute(
                &call(
                    "Write",
                    &serde_json::json!({ "path": "fresh.txt", "content": "new\n" }).to_string(),
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
    }

    #[tokio::test]
    async fn a_bash_command_snapshots_what_it_is_about_to_destroy() {
        // `rm` / `mv` 只能走 Bash，而快照原先只挂在 Write/Edit 上——最不可逆的操作
        // 恰好是唯一没有回退手段的。真机上验过：`rm victim.txt` 之后 `/undo` 只会说
        // "这个会话还没改过任何文件"。
        let (c, cp) = with_checkpoints("rm");
        let f = write_file(&c, "doomed.txt", "重要的内容\n");

        let out = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    &serde_json::json!({ "command": "rm doomed.txt" }).to_string(),
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(!f.exists(), "命令本身该照常执行");
        assert!(
            out.content.contains("snapshot: 1 file(s)"),
            "要如实说存了快照：{}",
            out.content
        );

        // 真正的性质：存下来的是**删之前**的内容
        // 5 个汉字 × 3 字节 + 换行 = 16
        assert_eq!(
            cp.restore_latest(&f).unwrap(),
            crate::checkpoint::Restored::Content(16)
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "重要的内容\n");

        // 覆盖式的 `mv` 也一样：目标会失去原内容
        let dst = write_file(&c, "target.txt", "旧的目标内容\n");
        let out = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    &serde_json::json!({ "command": "echo x > target.txt" }).to_string(),
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("snapshot:"), "{}", out.content);
        assert!(matches!(
            cp.restore_latest(&dst).unwrap(),
            crate::checkpoint::Restored::Content(_)
        ));
        assert_eq!(std::fs::read_to_string(&dst).unwrap(), "旧的目标内容\n");

        // 什么都没碰的命令不该凭空记一笔
        let out = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    &serde_json::json!({ "command": "echo hi" }).to_string(),
                ),
                &c,
            )
            .await;
        assert!(!out.content.contains("snapshot:"), "{}", out.content);
    }

    #[tokio::test]
    async fn edit_snapshots_the_file_it_is_about_to_change() {
        let (c, cp) = with_checkpoints("e");
        let f = write_file(&c, "snap-edit.txt", "line one\nline two\n");

        let out = edit(&c, edit_args("snap-edit.txt", "line two", "edited")).await;
        assert!(!out.is_error, "{}", out.content);

        assert!(matches!(
            cp.restore_latest(&f).unwrap(),
            crate::checkpoint::Restored::Content(_)
        ));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "line one\nline two\n");
    }

    #[tokio::test]
    async fn a_refused_write_leaves_no_snapshot() {
        // A change that did not happen should not occupy a version —
        // otherwise `/undo` would restore a state that never existed
        // ("file does not exist" recorded several times)
        let (c, cp) = with_checkpoints("refused");
        write_file(&c, "keep.txt", "body\n");
        let out = Builtin::Write
            .execute(&call("Write", r#"{"path":"keep.txt"}"#), &c)
            .await;
        assert!(out.is_error, "missing content should fail");
        assert!(
            cp.list().is_empty(),
            "a refused call must not leave a record"
        );
    }

    #[tokio::test]
    async fn a_failed_edit_leaves_the_snapshot_but_not_a_change() {
        // When an edit fails because the match is not unique, a snapshot
        // has already been recorded — that **acceptable** redundancy (one
        // extra version). The point is the file did not change. Doing it
        // the other way (write then record) would lose the original on the
        // failure path
        let (c, _cp) = with_checkpoints("failed");
        let f = write_file(&c, "ambig.txt", "same-name\nmiddle\nsame-name\n");
        let out = edit(&c, edit_args("ambig.txt", "same-name", "changed")).await;
        assert!(out.is_error);
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            "same-name\nmiddle\nsame-name\n",
            "the file must not change"
        );
    }

    #[tokio::test]
    async fn a_failed_snapshot_is_reported_in_the_result_not_just_stderr() {
        // A failed snapshot means **the user's insurance is gone**. One
        // line on stderr is not enough: that is a channel nobody may be
        // watching, and "thought there was protection, there wasn't" lasts
        // until the moment restore is actually needed.
        //
        // Trigger failure with a file over the per-snapshot cap — `set_len`
        // makes a sparse file, so it does not actually use that much disk
        let (c, _cp) = with_checkpoints("big");
        let f = c.cwd.join("huge.bin");
        std::fs::create_dir_all(&c.cwd).unwrap();
        std::fs::File::create(&f)
            .unwrap()
            .set_len(crate::checkpoint::MAX_SNAPSHOT_BYTES + 1)
            .unwrap();

        let out = Builtin::Write
            .execute(
                &call(
                    "Write",
                    &serde_json::json!({ "path": "huge.bin", "content": "small\n" }).to_string(),
                ),
                &c,
            )
            .await;

        // The write itself still succeeds — a failed snapshot does not block work
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "small\n");
        // But the result must say this change cannot be undone
        assert!(
            out.content.contains("snapshot failed"),
            "result does not mention snapshot failure: {}",
            out.content
        );
        assert!(
            out.content.contains("/undo"),
            "does not say what the consequence is: {}",
            out.content
        );
    }

    #[test]
    fn rebuilding_a_context_for_another_directory_keeps_the_session_state() {
        // This pins "changing directory must not drop session-level state".
        // The place that rebuilds the context (isolated tasks) only thinks
        // about sandbox and cwd, and easily drops the snapshot store —
        // after which there is no error, isolated-task writes just no
        // longer have snapshots
        let c = setup();
        let cp = std::sync::Arc::new(
            crate::checkpoint::Checkpoints::open(c.cwd.join(".snap-inherit")).unwrap(),
        );
        let parent = c.clone().with_checkpoints(cp.clone());

        let child = ToolContext::new(c.cwd.join("other-dir")).inherit_session_state_from(&parent);

        assert!(
            child.checkpoints.is_some(),
            "snapshot store gone after changing directory"
        );
        assert!(
            std::sync::Arc::ptr_eq(child.checkpoints.as_ref().unwrap(), &cp),
            "should be the same store, not a new one — otherwise /undo only sees one path"
        );
        assert_ne!(
            child.cwd, parent.cwd,
            "the directory itself should still be the new one"
        );
    }

    #[test]
    fn edit_is_not_flagged_as_agent_level() {
        // It only touches the filesystem and does not need the agent runtime —
        // mis-flagging it as agent-level would make dispatch intercept a
        // tool that can run directly
        assert!(!Builtin::Edit.is_agent_level());
        assert_eq!(Builtin::Edit.name(), "Edit");
        assert_eq!(Builtin::from_name("Edit"), Some(Builtin::Edit));
    }

    #[test]
    fn the_web_tools_are_plain_tools_not_agent_level() {
        for t in [Builtin::WebSearch, Builtin::WebFetch] {
            assert!(
                !t.is_agent_level(),
                "{} does not need the agent runtime",
                t.name()
            );
            assert_eq!(Builtin::from_name(t.name()), Some(t));
        }
        assert_eq!(Builtin::WebSearch.name(), "WebSearch");
        assert_eq!(Builtin::WebFetch.name(), "WebFetch");
    }

    #[test]
    fn every_variant_is_reachable_and_listed() {
        // This guards the **silent** class of omission. `name`/`spec`/`execute`
        // are exhaustive matches, so an omission does not compile; but `ALL`
        // is just an array — omit a variant and `from_name()` always returns
        // None, the model gets "unknown tool", and **no compile error**
        // reminds you.
        //
        // The earlier `all_builtins_have_names_and_specs` walked ALL, so it
        // could not see "a variant is not in ALL". Here an **independent**
        // list is reverse-checked; disagreement fires.
        let expected = [
            "Bash",
            "Process",
            "ReadMany",
            "Search",
            "Glob",
            "TaskControl",
            "ToolSearch",
            "Verify",
            "CodeIntel",
            "Read",
            "Write",
            "Edit",
            "Task",
            "Skill",
            "UpdatePlan",
            "RunActions",
            "RunWorkflow",
            "WebSearch",
            "WebFetch",
        ];
        assert_eq!(Builtin::ALL.len(), expected.len(), "ALL's length changed");
        for name in expected {
            let t = Builtin::from_name(name)
                .unwrap_or_else(|| panic!("`{name}` is not in ALL — from_name will never find it"));
            assert_eq!(t.name(), name);
            // The tool table is part of the cache prefix; an empty name would break rendering
            assert!(
                !t.spec().description.is_empty(),
                "{name} has no description"
            );
        }
    }

    #[tokio::test]
    async fn modu_net_deny_actually_stops_the_web_tools() {
        // "the permission layer can stop this" must actually be exercised:
        // `check_call` and the tool-internal check are two sites, and if
        // the internal one is missing, agent-level approval is theatre
        // (it only **asks**; the tool itself has to refuse).
        let c = setup().with_network(modu_core::NetworkPolicy::Deny);

        let out = Builtin::WebFetch
            .execute(&call("WebFetch", r#"{"url":"https://example.com/"}"#), &c)
            .await;
        assert!(out.is_error, "fetch must be refused when MODU_NET=deny");
        assert!(
            out.content.contains("outbound network disabled"),
            "{}",
            out.content
        );

        let out = Builtin::WebSearch
            .execute(&call("WebSearch", r#"{"query":"rust"}"#), &c)
            .await;
        assert!(out.is_error, "search must be refused when MODU_NET=deny");
        assert!(
            out.content.contains("outbound network disabled"),
            "{}",
            out.content
        );
    }

    #[tokio::test]
    async fn the_web_tools_report_a_missing_backend_instead_of_pretending() {
        // With no backend, say which variable to set, rather than returning
        // empty search results — empty results would be read by the model
        // as "the internet has nothing on this"
        let mut c = setup();
        c.search = crate::search::SearchBackend::Off;
        let out = Builtin::WebSearch
            .execute(&call("WebSearch", r#"{"query":"rust"}"#), &c)
            .await;
        assert!(out.is_error, "no backend should not return success");
        assert!(out.content.contains("MODU_SEARCH"), "{}", out.content);
    }

    /// Hit a real endpoint, through the **full tool dispatch path**.
    /// Manual: `cargo test -p modu-tools -- --ignored live`
    #[tokio::test]
    #[ignore = "needs the public internet"]
    async fn live_web_search_then_fetch_through_the_tool_layer() {
        let c = setup();

        let out = Builtin::WebSearch
            .execute(&call("WebSearch", r#"{"query":"rust 语言","count":3}"#), &c)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("http"),
            "results should contain a link: {}",
            out.content
        );

        // Take the first link from the results and open it with WebFetch — that is what the model will do
        let url = out
            .content
            .lines()
            .find_map(|l| l.trim().strip_prefix("http"))
            .map(|rest| format!("http{}", rest.trim()))
            .expect("search results should have a line that is a link");
        let out = Builtin::WebFetch
            .execute(
                &call("WebFetch", &serde_json::json!({"url": url}).to_string()),
                &c,
            )
            .await;
        assert!(!out.is_error, "fetch failed: {}", out.content);
        assert!(out.content.contains("HTTP 200"), "{}", out.content);
    }

    #[test]
    fn the_web_tools_ask_for_permission_through_the_shared_intent_mapping() {
        // `check_call` and `describe_call` share `intent_arg`. Missing the
        // mapping would drop the permission check to `_ => Allow`, **and**
        // the approval prompt would show no target — both fail silently together
        for (name, args) in [
            ("WebSearch", r#"{"query":"rust"}"#),
            ("WebFetch", r#"{"url":"https://example.com/"}"#),
        ] {
            let shown = crate::display::describe_call(name, args);
            assert!(
                !shown.is_empty(),
                "{name}'s intent argument is not mapped; the approval prompt would be empty"
            );
        }
    }

    #[test]
    fn task_is_flagged_as_agent_level() {
        // Dispatch uses this flag to decide whether to intercept; missing it would make Task always fail
        assert!(Builtin::Task.is_agent_level());
        for t in [Builtin::Bash, Builtin::Read, Builtin::Write] {
            assert!(
                !t.is_agent_level(),
                "{:?} should not be treated as agent-level",
                t.name()
            );
        }
    }

    #[tokio::test]
    async fn task_executed_directly_reports_a_clear_error() {
        // Defence: if dispatch fails to intercept, report a diagnosable error rather than failing silently
        let c = setup();
        let out = Builtin::Task
            .execute(&call("Task", r#"{"prompt":"x"}"#), &c)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("agent runtime"));
    }

    #[test]
    fn all_builtins_have_names_and_specs() {
        for t in Builtin::ALL {
            assert!(!t.name().is_empty());
            let spec = t.spec();
            assert_eq!(spec.name.as_ref(), t.name());
            // Schema must be valid JSON, or the request goes out with a bad schema
            let _: serde_json::Value =
                serde_json::from_str(&spec.schema).expect("schema must be valid JSON");
        }
    }

    #[test]
    fn plan_action_schema_uses_leaf_argument_shapes_without_yield() {
        let schema: serde_json::Value =
            serde_json::from_str(&Builtin::UpdatePlan.spec().schema).unwrap();
        assert!(
            schema["properties"]["actions"]["description"]
                .as_str()
                .unwrap()
                .contains("Every action requires both tool and object args")
        );
        assert!(
            Builtin::UpdatePlan
                .spec()
                .description
                .contains("never submit a tool-only action")
        );
        assert!(
            schema["properties"]["complete_after_success"]["description"]
                .as_str()
                .unwrap()
                .contains("With an all-completed plan, true is redundant but accepted")
        );
        assert_eq!(
            schema["properties"]["complete_after_success"]["type"],
            "boolean"
        );
        let variants = schema["properties"]["actions"]["items"]["oneOf"]
            .as_array()
            .expect("tool-specific action branches");
        let read_many = variants
            .iter()
            .find(|v| v["properties"]["tool"]["const"] == "ReadMany")
            .unwrap();
        assert_eq!(
            read_many["properties"]["args"]["properties"]["files"]["items"]["required"],
            serde_json::json!(["path"])
        );
        let bash = variants
            .iter()
            .find(|v| v["properties"]["tool"]["const"] == "Bash")
            .unwrap();
        assert!(
            bash["properties"]["args"]["properties"]
                .get("yield_time_ms")
                .is_none()
        );
        let verify = variants
            .iter()
            .find(|v| v["properties"]["tool"]["const"] == "Verify")
            .expect("Verify must be accepted by the compound action schema");
        assert_eq!(
            verify["properties"]["args"]["required"],
            serde_json::json!(["command"])
        );
    }

    #[test]
    fn combined_unittest_summary_does_not_claim_per_suite_counts() {
        assert!(
            unittest_evidence_hint(
                "python3 -m unittest tests/test_inputs.py tests/test_contract.py"
            )
            .contains("module-level counts unavailable")
        );
        assert!(
            unittest_evidence_hint(
                "python3 -m unittest -v tests/test_inputs.py tests/test_contract.py"
            )
            .is_empty()
        );
        assert!(unittest_evidence_hint("python3 -m unittest tests/test_inputs.py").is_empty());
        assert!(unittest_evidence_hint(
            "python3 -m unittest tests/test_inputs.py; python3 -m unittest tests/test_contract.py"
        )
        .is_empty());
    }

    #[test]
    fn unittest_receipt_derives_counts_from_each_completed_runner_summary() {
        let output = "[stderr] ..\n[stderr] Ran 2 tests in 0.001s\n[stderr] OK\n[stderr] FF.F\n[stderr] Ran 4 tests in 0.001s\n[stderr] FAILED (failures=3)\n";
        let receipt = unittest_summary_receipt(output);
        assert!(
            receipt.contains("suite=1 ran=2 passed=2 failed=0"),
            "{receipt}"
        );
        assert!(
            receipt.contains("suite=2 ran=4 passed=1 failed=3"),
            "{receipt}"
        );
        assert!(unittest_summary_receipt("Ran 4 tests in 0.001s\n").is_empty());
        assert!(unittest_summary_receipt("echo Ran 4 tests").is_empty());
    }

    #[test]
    fn lookup_by_name_round_trips() {
        for t in Builtin::ALL {
            assert_eq!(Builtin::from_name(t.name()), Some(t));
        }
        assert_eq!(Builtin::from_name("Nope"), None);
    }

    #[test]
    fn isolation_has_explicit_legal_values() {
        let schema: serde_json::Value = serde_json::from_str(&Builtin::Task.spec().schema).unwrap();
        assert_eq!(
            schema["properties"]["isolation"]["enum"],
            serde_json::json!(["none", "worktree"])
        );
    }

    #[tokio::test]
    async fn structured_search_and_glob_read_without_shell_expansion() {
        let c = setup();
        std::fs::create_dir_all(c.cwd.join("src")).unwrap();
        std::fs::write(c.cwd.join("src/a.rs"), "alpha\nbeta needle42\n").unwrap();
        std::fs::write(c.cwd.join("src/b.txt"), "needle99\n").unwrap();
        let search = Builtin::from_name("Search").expect("registered Search");
        let out = search
            .execute(
                &call("Search", r#"{"pattern":"needle[0-9]+","glob":"**/*.rs"}"#),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("src/a.rs:2:beta needle42"),
            "{}",
            out.content
        );
        assert!(!out.content.contains("needle99"));
        let glob = Builtin::from_name("Glob").expect("registered Glob");
        let out = glob
            .execute(&call("Glob", r#"{"pattern":"**/*.rs"}"#), &c)
            .await;
        assert!(!out.is_error);
        assert!(out.content.contains("src/a.rs"));
        assert!(!out.content.contains("b.txt"));
        let out = search
            .execute(
                &call("Search", r#"{"pattern":"$(touch pwned)","literal":true}"#),
                &c,
            )
            .await;
        assert!(!out.is_error);
        assert!(!c.cwd.join("pwned").exists());
    }

    #[tokio::test]
    async fn structured_search_reports_bounds_and_skips_symlinks_and_binary() {
        let c = setup();
        std::fs::write(c.cwd.join("a.txt"), "hit\nhit\nhit\n").unwrap();
        std::fs::write(c.cwd.join("binary"), b"hit\0secret").unwrap();
        std::fs::create_dir_all(c.cwd.join(".hidden")).unwrap();
        std::fs::write(c.cwd.join(".hidden/key"), "private hit").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(c.cwd.join("a.txt"), c.cwd.join("link")).unwrap();
        let out = Builtin::Search
            .execute(&call("Search", r#"{"pattern":"hit","max_results":1}"#), &c)
            .await;
        assert!(!out.is_error);
        assert!(out.content.contains("scan capped: true"));
        assert!(!out.content.contains("a.txt:2:"));
        let out = Builtin::Search
            .execute(&call("Search", r#"{"pattern":"hit"}"#), &c)
            .await;
        assert!(!out.content.contains("private hit"));
        assert!(!out.content.contains("binary:"));
        assert!(!out.content.contains("link:"));
        assert!(
            Builtin::Search
                .execute(&call("Search", r#"{"pattern":"["}"#), &c)
                .await
                .is_error
        );
        assert!(
            Builtin::Glob
                .execute(&call("Glob", r#"{"pattern":"["}"#), &c)
                .await
                .is_error
        );
        assert!(
            Builtin::Search
                .execute(&call("Search", r#"{"pattern":"hit","max_results":0}"#), &c)
                .await
                .is_error
        );
    }

    #[tokio::test]
    async fn search_honours_gitignore_and_answers_in_path_order() {
        let c = setup();
        std::fs::write(c.cwd.join(".gitignore"), "dist/\n").unwrap();
        std::fs::create_dir_all(c.cwd.join("dist")).unwrap();
        std::fs::write(c.cwd.join("dist/bundle.js"), "needle").unwrap();
        for name in ["c.txt", "a.txt", "b.txt"] {
            std::fs::write(c.cwd.join(name), "needle\n").unwrap();
        }
        let out = Builtin::Search
            .execute(&call("Search", r#"{"pattern":"needle"}"#), &c)
            .await;
        assert!(!out.content.contains("dist/bundle.js"), "{}", out.content);
        let a = out.content.find("a.txt:1:").unwrap();
        let b = out.content.find("b.txt:1:").unwrap();
        let c_at = out.content.find("c.txt:1:").unwrap();
        assert!(a < b && b < c_at, "{}", out.content);
        let globbed = Builtin::Glob
            .execute(&call("Glob", r#"{"pattern":"**/*.js"}"#), &c)
            .await;
        assert!(
            !globbed.content.contains("bundle.js"),
            "{}",
            globbed.content
        );
    }

    #[tokio::test]
    async fn structured_search_refuses_credential_root_before_reading() {
        let Some(home) = std::env::var_os("HOME") else {
            return;
        };
        let secret = PathBuf::from(home).join(".ssh");
        let c = setup();
        for name in ["Search", "Glob"] {
            let args = serde_json::json!({"path":secret,"pattern":"*"}).to_string();
            assert!(!matches!(
                check_call(name, &args, &c),
                modu_core::Verdict::Allow
            ));
            let out = Builtin::from_name(name)
                .unwrap()
                .execute(&call(name, &args), &c)
                .await;
            assert!(out.is_error, "{name}: {}", out.content);
        }
    }

    #[tokio::test]
    async fn batch_reads_preserve_order_and_errors() {
        let c = setup();
        std::fs::write(c.cwd.join("one"), "hello\n").unwrap();
        let t = Builtin::from_name("ReadMany").expect("batch read registered");
        let out = t
            .execute(
                &call(
                    "ReadMany",
                    r#"{"files":[{"path":"one"},{"path":"missing"}]}"#,
                ),
                &c,
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("hello"));
        assert!(out.content.contains("cannot read"));
        assert!(out.content.find("one").unwrap() < out.content.find("missing").unwrap());
    }

    #[tokio::test]
    async fn batch_read_expands_small_directory_without_hidden_or_nested_files() {
        let c = setup().with_seen(std::sync::Arc::new(crate::seen::Seen::default()));
        std::fs::create_dir_all(c.cwd.join("app/nested")).unwrap();
        std::fs::write(c.cwd.join("app/b.py"), "second\n").unwrap();
        std::fs::write(c.cwd.join("app/a.py"), "first\n").unwrap();
        std::fs::write(c.cwd.join("app/.secret"), "hidden\n").unwrap();
        std::fs::write(c.cwd.join("app/nested/deep.py"), "nested\n").unwrap();
        std::fs::write(c.cwd.join("policy.md"), "contract\n").unwrap();

        let out = Builtin::ReadMany
            .execute(
                &call(
                    "ReadMany",
                    r#"{"files":[{"path":"policy.md"},{"path":"app"}]}"#,
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("--- policy.md ---\n     1\tcontract"));
        assert!(out.content.contains("--- app/a.py ---\n     1\tfirst"));
        assert!(out.content.contains("--- app/b.py ---\n     1\tsecond"));
        assert!(out.content.find("app/a.py").unwrap() < out.content.find("app/b.py").unwrap());
        assert!(!out.content.contains("hidden"));
        assert!(!out.content.contains("nested"));

        std::fs::write(c.cwd.join("app/a.py"), "external edit\n").unwrap();
        let write = Builtin::Write
            .execute(
                &call("Write", r#"{"path":"app/a.py","content":"overwrite"}"#),
                &c,
            )
            .await;
        assert!(
            write.is_error,
            "directory expansion must retain stale-write checks"
        );
    }

    #[tokio::test]
    async fn batch_read_rejects_directory_expansion_above_the_file_cap() {
        let c = setup();
        std::fs::create_dir_all(c.cwd.join("many")).unwrap();
        for n in 0..17 {
            std::fs::write(c.cwd.join("many").join(format!("{n}.txt")), "x\n").unwrap();
        }
        let out = Builtin::ReadMany
            .execute(&call("ReadMany", r#"{"files":[{"path":"many"}]}"#), &c)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("16"), "{}", out.content);
        assert!(out.content.contains("Glob"), "{}", out.content);

        std::fs::remove_file(c.cwd.join("many/16.txt")).unwrap();
        std::fs::write(c.cwd.join("extra.txt"), "x\n").unwrap();
        let out = Builtin::ReadMany
            .execute(
                &call(
                    "ReadMany",
                    r#"{"files":[{"path":"many"},{"path":"extra.txt"}]}"#,
                ),
                &c,
            )
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("16"), "{}", out.content);
    }

    #[tokio::test]
    async fn empty_file_read_and_batch_succeed_without_inventing_citable_lines() {
        let c = setup().with_seen(std::sync::Arc::new(crate::seen::Seen::default()));
        std::fs::write(c.cwd.join("empty.py"), "").unwrap();
        std::fs::write(c.cwd.join("filled.py"), "answer = 42\n").unwrap();

        let one = Builtin::Read
            .execute(&call("Read", r#"{"path":"empty.py"}"#), &c)
            .await;
        assert!(!one.is_error, "{}", one.content);
        assert!(one.content.contains("total_lines=0"), "{}", one.content);
        assert!(
            one.content.contains("selected_lines=none"),
            "{}",
            one.content
        );
        assert!(!one.content.contains("     1\t"));

        let many = Builtin::ReadMany
            .execute(
                &call(
                    "ReadMany",
                    r#"{"files":[{"path":"empty.py"},{"path":"filled.py"}]}"#,
                ),
                &c,
            )
            .await;
        assert!(!many.is_error, "{}", many.content);
        assert!(many.content.contains("--- empty.py ---"));
        assert!(
            many.content
                .contains("--- filled.py ---\n     1\tanswer = 42")
        );

        let past = Builtin::Read
            .execute(&call("Read", r#"{"path":"empty.py","offset":2}"#), &c)
            .await;
        assert!(
            past.is_error,
            "explicit offset beyond an empty file must still fail"
        );

        std::fs::write(c.cwd.join("empty.py"), "external change\n").unwrap();
        let stale = Builtin::Write
            .execute(
                &call("Write", r#"{"path":"empty.py","content":"overwrite"}"#),
                &c,
            )
            .await;
        assert!(
            stale.is_error,
            "an empty read must register stale-write protection"
        );
    }

    #[tokio::test]
    async fn batch_reads_keep_stale_write_protection() {
        let c = setup().with_seen(std::sync::Arc::new(crate::seen::Seen::default()));
        std::fs::write(c.cwd.join("one"), "before\n").unwrap();
        let out = Builtin::ReadMany
            .execute(&call("ReadMany", r#"{"files":[{"path":"one"}]}"#), &c)
            .await;
        assert!(!out.is_error);
        std::fs::write(c.cwd.join("one"), "concurrent edit\n").unwrap();
        let out = Builtin::Write
            .execute(
                &call("Write", r#"{"path":"one","content":"overwrite"}"#),
                &c,
            )
            .await;
        assert!(out.is_error, "batch reads must update Seen");
        assert_eq!(
            std::fs::read_to_string(c.cwd.join("one")).unwrap(),
            "concurrent edit\n"
        );
    }

    #[tokio::test]
    async fn writes_and_edits_refuse_equal_length_changes_with_unchanged_mtime() {
        for tool in [Builtin::Write, Builtin::Edit] {
            let c = setup().with_seen(std::sync::Arc::new(crate::seen::Seen::default()));
            let path = c.cwd.join("pricing.py");
            std::fs::write(&path, "name = alpha\nrate = 0.1\n").unwrap();
            let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
            let read = Builtin::ReadMany
                .execute(
                    &call("ReadMany", r#"{"files":[{"path":"pricing.py"}]}"#),
                    &c,
                )
                .await;
            assert!(!read.is_error, "{}", read.content);
            let current = "name = alpha\nrate = 0.2\n";
            std::fs::write(&path, current).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            let edit = match tool {
                Builtin::Write => call(
                    "Write",
                    r#"{"path":"pricing.py","content":"name = bravo\nrate = 0.1\n"}"#,
                ),
                _ => call(
                    "Edit",
                    r#"{"path":"pricing.py","old_string":"alpha","new_string":"bravo"}"#,
                ),
            };
            let stale = tool.execute(&edit, &c).await;
            assert!(
                stale.is_error,
                "stale change must be refused: {}",
                stale.content
            );
            assert!(stale.content.contains("changed since you last read"));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), current);
            let read = Builtin::Read
                .execute(&call("Read", r#"{"path":"pricing.py"}"#), &c)
                .await;
            assert!(!read.is_error, "{}", read.content);
            let updated = tool.execute(&edit, &c).await;
            assert!(!updated.is_error, "{}", updated.content);
            assert!(!c.seen.as_ref().unwrap().changed_since_seen(&path));
        }
    }

    #[tokio::test]
    async fn approved_prepared_command_survives_once_grant_revocation() {
        let c = setup();
        let outside = c.cwd.with_extension("outside-approved");
        std::fs::create_dir_all(&outside).unwrap();
        let target = outside.join("result");
        let command = format!("printf approved > '{}'", target.display());
        let key = match c.permissions.check_command(&command, &c.cwd) {
            modu_core::Verdict::Ask { key, .. } => key,
            other => panic!("expected approval requirement: {other:?}"),
        };
        c.permissions.grant(&key);
        let args = serde_json::json!({"command":command});
        let call = call("Bash", &args.to_string());
        let note = prepare_bash(&call, &args, &c).unwrap();
        c.permissions.revoke(&key);
        assert!(
            c.permissions
                .check_command(&command, &c.cwd)
                .block_reason()
                .is_some()
        );
        let out =
            run_prepared_bash(&call, &args, &c, note, None, exec::CleanupState::default()).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(std::fs::read_to_string(target).unwrap(), "approved");
        // A new unapproved request must not inherit the previous call's authority.
        let denied = Builtin::Bash.execute(&call, &c).await;
        assert!(denied.is_error);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn v047_process_cancel_releases_setsid_private_fd_in_sandbox() {
        if std::env::var_os("MODU_PROCESS_TEST_SANDBOX_CHILD").is_none() {
            let tmp = std::env::var_os("TMPDIR").expect("explicit external test TMPDIR");
            let output = std::process::Command::new("/usr/bin/sandbox-exec")
                .args(["-p", "(version 1)\n(allow default)\n"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "builtin::tests::v047_process_cancel_releases_setsid_private_fd_in_sandbox",
                    "--exact",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &tmp)
                .env("TMPDIR", &tmp)
                .env("MODU_PROCESS_TEST_SANDBOX_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "Process boundary failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::os::fd::AsRawFd;
        let c = setup();
        let code = "import os,time,fcntl,pathlib\nos.setsid()\nf=open('private.lease','xb')\nfcntl.flock(f,fcntl.LOCK_EX)\npathlib.Path('ready').write_text(str(os.getpid()))\nend=time.monotonic()+3\nwhile time.monotonic()<end:\n f.write(b'x');f.flush();time.sleep(.05)\n";
        let command = format!(
            "/opt/homebrew/bin/python3 -I -S -c '{}' & wait",
            code.replace('\'', "'\\''")
        );
        let args = serde_json::json!({"command":command,"yield_time_ms":1}).to_string();
        let started = Builtin::Bash.execute(&call("Bash", &args), &c).await;
        assert!(!started.is_error, "{}", started.content);
        let id = started
            .content
            .lines()
            .next()
            .unwrap()
            .strip_prefix("session_id: ")
            .expect("real yielded session");
        for _ in 0..70 {
            if c.cwd.join("ready").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let ready = c.cwd.join("ready").exists();
        let fd = if ready {
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(c.cwd.join("private.lease"))
                    .unwrap(),
            )
        } else {
            None
        };
        let held = fd.as_ref().is_some_and(
            |fd| unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0,
        );
        let args = serde_json::json!({"session_id":id,"action":"cancel"}).to_string();
        let stopped = Builtin::Process.execute(&call("Process", &args), &c).await;
        let mut released = fd.as_ref().is_some_and(
            |fd| unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        );
        if !released {
            tokio::time::sleep(Duration::from_millis(3100)).await;
            released = fd.as_ref().is_some_and(
                |fd| unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
            );
        }
        assert!(ready && held, "fixture must actually hold its private FD");
        assert!(!stopped.is_error, "{}", stopped.content);
        assert!(
            released,
            "Process.cancel returned while resource FD remained held"
        );
    }

    #[tokio::test]
    async fn cancel_yielded_shell_prevents_later_side_effects() {
        let c = setup();
        let out = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    r#"{"command":"sleep 0.3; touch should-not-exist","yield_time_ms":1}"#,
                ),
                &c,
            )
            .await;
        let id = out
            .content
            .lines()
            .next()
            .unwrap()
            .strip_prefix("session_id: ")
            .unwrap();
        let args = serde_json::json!({"session_id":id,"action":"cancel"}).to_string();
        let out = Builtin::Process.execute(&call("Process", &args), &c).await;
        assert!(!out.is_error, "{}", out.content);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!c.cwd.join("should-not-exist").exists());
    }

    #[tokio::test]
    async fn dropping_session_cancels_yielded_shell() {
        let c = setup();
        let cwd = c.cwd.clone();
        let out = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    r#"{"command":"sleep 0.3; touch should-not-exist","yield_time_ms":1}"#,
                ),
                &c,
            )
            .await;
        assert!(out.content.contains("session_id:"));
        drop(c);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!cwd.join("should-not-exist").exists());
    }

    #[tokio::test]
    async fn yielding_shell_can_be_polled_and_is_session_scoped() {
        let c = setup();
        let out = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    r#"{"command":"sleep 0.2; echo done","yield_time_ms":1}"#,
                ),
                &c,
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        let id = out
            .content
            .lines()
            .next()
            .unwrap()
            .strip_prefix("session_id: ")
            .expect("yielded handle");
        let t = Builtin::from_name("Process").unwrap();
        let args = serde_json::json!({"session_id":id,"action":"poll","wait_ms":1000}).to_string();
        assert!(t.execute(&call("Process", &args), &setup()).await.is_error);
        let out = t.execute(&call("Process", &args), &c).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("done"));
    }

    #[tokio::test]
    async fn bash_runs_and_reports_success() {
        let c = setup();
        let out = Builtin::Bash
            .execute(&call("Bash", r#"{"command":"echo hi"}"#), &c)
            .await;
        assert!(!out.is_error);
        assert!(out.content.contains("hi"));
    }

    #[tokio::test]
    async fn bash_failure_is_flagged_as_error_with_exit_code() {
        let c = setup();
        let out = Builtin::Bash
            .execute(&call("Bash", r#"{"command":"exit 7"}"#), &c)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("exit code 7"));
    }

    #[tokio::test]
    async fn bash_rejects_malformed_json_arguments() {
        let c = setup();
        let out = Builtin::Bash.execute(&call("Bash", "{not json"), &c).await;
        assert!(out.is_error);
        assert!(out.content.contains("not valid JSON"));
    }

    #[tokio::test]
    async fn bash_reports_missing_required_argument() {
        let c = setup();
        let out = Builtin::Bash.execute(&call("Bash", "{}"), &c).await;
        assert!(out.is_error);
        assert!(out.content.contains("command"));
    }

    #[tokio::test]
    async fn write_then_read_round_trips_with_line_numbers() {
        let c = setup();
        let w = Builtin::Write
            .execute(
                &call(
                    "Write",
                    r#"{"path":"a.txt","content":"line one\nline two\nline three"}"#,
                ),
                &c,
            )
            .await;
        assert!(!w.is_error, "write failed: {}", w.content);

        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"a.txt"}"#), &c)
            .await;
        assert!(!r.is_error);
        assert!(r.content.contains("line one"));
        assert!(r.content.contains("line three"));
        // Line numbers let the model cite a specific place
        assert!(r.content.contains("     1\t"));
    }

    #[tokio::test]
    async fn read_receipt_distinguishes_line_boundaries_from_truncation() {
        let mut c = setup();
        std::fs::write(c.cwd.join("source.py"), "one\ntwo\nthree\n").unwrap();
        let all = Builtin::Read
            .execute(&call("Read", r#"{"path":"source.py"}"#), &c)
            .await;
        assert!(all.content.contains("total_lines=3"), "{}", all.content);
        assert!(
            all.content.contains("selection_reaches_eof=true")
                && all.content.contains("output_truncated=false")
        );
        let slice = Builtin::Read
            .execute(
                &call("Read", r#"{"path":"source.py","offset":2,"limit":1}"#),
                &c,
            )
            .await;
        assert!(
            slice.content.contains("total_lines=3")
                && slice.content.contains("selection_reaches_eof=false")
        );
        for (content, args, expected) in [
            (
                "one\ntwo\nthree",
                r#"{"path":"source.py"}"#,
                "selected_lines=1..3",
            ),
            (
                "one",
                r#"{"path":"source.py","limit":0}"#,
                "limit must be a positive",
            ),
            ("one", r#"{"path":"source.py","offset":2}"#, "past the end"),
            ("", r#"{"path":"source.py"}"#, "selected_lines=none"),
        ] {
            std::fs::write(c.cwd.join("source.py"), content).unwrap();
            let read = Builtin::Read.execute(&call("Read", args), &c).await;
            assert!(read.content.contains(expected), "{}", read.content);
            assert!(!read.content.contains("1..0"));
            if content.is_empty() {
                assert!(
                    !read.is_error,
                    "empty files should be readable: {}",
                    read.content
                );
            }
        }
        std::fs::write(c.cwd.join("source.py"), "one\ntwo\nthree\n").unwrap();
        c.truncation = TruncationPolicy {
            head_bytes: 2,
            tail_bytes: 2,
        };
        let cut = Builtin::Read
            .execute(&call("Read", r#"{"path":"source.py"}"#), &c)
            .await;
        assert!(
            cut.content.contains("total_lines=3") && cut.content.contains("output_truncated=true")
        );
    }

    #[tokio::test]
    async fn json_syntax_receipts_describe_writes_and_edits_without_changing_user_content() {
        let c = setup();
        let w = Builtin::Write
            .execute(
                &call("Write", r#"{"path":"result.json","content":"{\"a\":1}"}"#),
                &c,
            )
            .await;
        assert!(
            !w.is_error && w.content.contains("JSON syntax: valid"),
            "{}",
            w.content
        );
        let read = Builtin::Read
            .execute(&call("Read", r#"{"path":"result.json"}"#), &c)
            .await;
        assert!(read.content.contains("JSON syntax: valid"));
        let edit = Builtin::Edit
            .execute(
                &call(
                    "Edit",
                    r#"{"path":"result.json","old_string":"1}","new_string":"1,}"}"#,
                ),
                &c,
            )
            .await;
        assert!(
            !edit.is_error && edit.content.contains("JSON syntax: invalid"),
            "{}",
            edit.content
        );
        assert_eq!(
            std::fs::read_to_string(c.cwd.join("result.json")).unwrap(),
            "{\"a\":1,}"
        );
        let ordinary = Builtin::Write
            .execute(
                &call(
                    "Write",
                    r#"{"path":"example.jsonc","content":"// comment"}"#,
                ),
                &c,
            )
            .await;
        assert!(!ordinary.content.contains("JSON syntax:"));
    }

    #[tokio::test]
    async fn read_json_receipt_does_not_certify_lossy_utf8() {
        let c = setup();
        std::fs::write(c.cwd.join("invalid.json"), b"{\"value\":\"\xff\"}").unwrap();
        let read = Builtin::Read
            .execute(&call("Read", r#"{"path":"invalid.json"}"#), &c)
            .await;
        assert!(!read.is_error, "text remains readable: {}", read.content);
        assert!(
            !read.content.contains("JSON syntax: valid"),
            "{}",
            read.content
        );
        assert!(
            read.content.contains("JSON syntax: invalid UTF-8"),
            "{}",
            read.content
        );
    }

    #[tokio::test]
    async fn read_respects_offset_and_limit() {
        let c = setup();
        let content: String = (1..=100).map(|i| format!("line{i}\n")).collect();
        Builtin::Write
            .execute(
                &call(
                    "Write",
                    &serde_json::json!({"path":"b.txt","content":content}).to_string(),
                ),
                &c,
            )
            .await;

        let r = Builtin::Read
            .execute(
                &call("Read", r#"{"path":"b.txt","offset":10,"limit":3}"#),
                &c,
            )
            .await;
        assert!(!r.is_error);
        assert!(r.content.contains("line10"));
        assert!(r.content.contains("line12"));
        assert!(!r.content.contains("line13"));
        assert!(r.content.contains("of 100"));
    }

    #[tokio::test]
    async fn read_reports_missing_file_without_panicking() {
        let c = setup();
        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"nope.txt"}"#), &c)
            .await;
        assert!(r.is_error);
        assert!(r.content.contains("cannot read"));
    }

    #[tokio::test]
    async fn read_refuses_a_directory() {
        let c = setup();
        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"."}"#), &c)
            .await;
        assert!(r.is_error);
        assert!(r.content.contains("directory"));
    }

    #[tokio::test]
    async fn read_refuses_binary_files() {
        let c = setup();
        let bin = c.cwd.join("bin.dat");
        std::fs::write(&bin, [0x00u8, 0x01, 0x02, 0x00, 0xFF]).unwrap();
        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"bin.dat"}"#), &c)
            .await;
        assert!(r.is_error);
        assert!(r.content.contains("binary"));
    }

    /// 一个真的 1×1 PNG（透明）。用真图而不是"前 8 字节像 PNG"：编解码两侧都要
    /// 对得上，扩展名与实际内容不符的那些坑才试得出来。
    fn png_1x1() -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==")
            .expect("the 1x1 PNG fixture must decode")
    }

    #[tokio::test]
    async fn read_hands_an_image_to_the_model_instead_of_refusing_it() {
        // 截图/设计稿是 agent 常要看的东西；判成"二进制，读不了"等于把图挡在门外，
        // 而用户拖进 TUI 的那条路早就能进上下文了（见 RESULTS.md 的对照表）
        let c = setup();
        let png = png_1x1();
        std::fs::write(c.cwd.join("shot.png"), &png).unwrap();

        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"shot.png"}"#), &c)
            .await;
        assert!(!r.is_error, "{}", r.content);
        assert_eq!(
            r.images.len(),
            1,
            "the picture itself must ride along: {}",
            r.content
        );
        assert_eq!(r.images[0].media_type, "image/png");

        // 回给模型的字节必须与磁盘上一模一样（base64 解码回来比）
        use base64::Engine as _;
        let back = base64::engine::general_purpose::STANDARD
            .decode(r.images[0].data.as_bytes())
            .expect("the payload must be valid base64");
        assert_eq!(back, png, "the image must round-trip byte for byte");
        assert!(
            r.content.contains("shot.png"),
            "the caption names the file: {}",
            r.content
        );
    }

    #[tokio::test]
    async fn a_png_named_file_that_is_not_an_image_is_still_refused() {
        // 判据是**内容**不是扩展名：把读不了的东西当图发给模型，provider 会拒掉整条请求，
        // 而模型只会看到一句莫名其妙的报错
        let c = setup();
        std::fs::write(c.cwd.join("fake.png"), [0x00u8, 0x01, 0x02, 0x00, 0xFF]).unwrap();
        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"fake.png"}"#), &c)
            .await;
        assert!(r.is_error, "{}", r.content);
        assert!(r.images.is_empty());
        assert!(r.content.contains("binary"), "{}", r.content);
    }

    #[tokio::test]
    async fn an_image_over_the_provider_cap_says_so_and_sends_nothing() {
        // 超过体积上限时**不能**截断着发：半张图比没有图更糟（模型会照着残缺内容下结论）
        let c = setup();
        let mut big = png_1x1();
        big.resize(MAX_IMAGE_BYTES as usize + 1, 0u8);
        std::fs::write(c.cwd.join("huge.png"), &big).unwrap();

        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"huge.png"}"#), &c)
            .await;
        assert!(r.is_error, "{}", r.content);
        assert!(
            r.images.is_empty(),
            "nothing may be attached when it does not fit"
        );
        assert!(r.content.contains("too large"), "{}", r.content);
        // 报错要给出路，而不是只说"不行"
        assert!(
            r.content.contains("sips") || r.content.contains("shrink"),
            "{}",
            r.content
        );
    }

    #[test]
    fn image_formats_are_recognised_by_their_magic_bytes() {
        // 按内容认：provider 两家只吃 png/jpeg/gif/webp 这四种，
        // 认错媒体类型会被整条拒绝（PDF、BMP 等一律不算，继续走文本/二进制那条路）
        assert_eq!(sniff_image(&png_1x1()), Some("image/png"));
        assert_eq!(sniff_image(b"\xFF\xD8\xFF\xE0hello"), Some("image/jpeg"));
        assert_eq!(sniff_image(b"GIF89a....."), Some("image/gif"));
        assert_eq!(sniff_image(b"GIF87a....."), Some("image/gif"));
        assert_eq!(
            sniff_image(b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(sniff_image(b"%PDF-1.7"), None, "PDF 不在两家都支持的集合里");
        assert_eq!(sniff_image(b"BM\x00\x00"), None, "BMP 同上");
        assert_eq!(sniff_image(b"plain text"), None);
        assert_eq!(sniff_image(b""), None);
    }

    #[tokio::test]
    async fn read_offset_beyond_eof_is_an_error_not_empty_success() {
        let c = setup();
        Builtin::Write
            .execute(&call("Write", r#"{"path":"c.txt","content":"one"}"#), &c)
            .await;
        let r = Builtin::Read
            .execute(&call("Read", r#"{"path":"c.txt","offset":999}"#), &c)
            .await;
        assert!(r.is_error);
        assert!(r.content.contains("past the end of the file"));
    }

    #[tokio::test]
    async fn write_creates_missing_parent_directories() {
        let c = setup();
        let w = Builtin::Write
            .execute(
                &call("Write", r#"{"path":"deep/nested/dir/f.txt","content":"x"}"#),
                &c,
            )
            .await;
        assert!(
            !w.is_error,
            "should create parent directories automatically: {}",
            w.content
        );
        assert!(c.cwd.join("deep/nested/dir/f.txt").exists());
    }

    #[tokio::test]
    async fn write_reports_byte_and_line_count() {
        let c = setup();
        let w = Builtin::Write
            .execute(&call("Write", r#"{"path":"d.txt","content":"a\nb"}"#), &c)
            .await;
        assert!(w.content.contains("2 lines"));
    }
    #[test]
    fn verify_and_codeintel_preflight_expose_read_approval() {
        let c = setup();
        let external = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".ssh/modu-nonexistent-approval-test");
        let verify =
            serde_json::json!({"command":"echo ok", "inputs":[external], "toolchain":["/bin/sh"]});
        assert!(matches!(
            check_call("Verify", &verify.to_string(), &c),
            modu_core::Verdict::Ask { .. }
        ));
        let intel = serde_json::json!({"action":"definition","path":external,"language":"rust"});
        assert!(matches!(
            check_call("CodeIntel", &intel.to_string(), &c),
            modu_core::Verdict::Ask { .. }
        ));
    }
    #[tokio::test]
    async fn numeric_process_handle_collects_real_yielded_shell_output_in_its_session() {
        let ctx = setup();
        let started = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    r#"{"command":"sleep 0.1; echo NUMERIC_PROCESS_MARKER","yield_time_ms":1}"#,
                ),
                &ctx,
            )
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id: u64 = started
            .content
            .lines()
            .next()
            .unwrap()
            .strip_prefix("session_id: ")
            .unwrap()
            .parse()
            .unwrap();
        let args = serde_json::json!({"session_id":id,"action":"poll","wait_ms":1000}).to_string();
        let wrong_session = Builtin::Process
            .execute(&call("Process", &args), &setup())
            .await;
        assert!(
            wrong_session.is_error && wrong_session.content.contains("unknown process handle"),
            "{}",
            wrong_session.content
        );
        let done = Builtin::Process
            .execute(&call("Process", &args), &ctx)
            .await;
        assert!(!done.is_error, "{}", done.content);
        assert!(format!("{}{}", started.content, done.content).contains("NUMERIC_PROCESS_MARKER"));
        assert!(done.content.contains("command completed"));
        assert!(ctx.processes.pending_ids().is_empty());
    }

    #[tokio::test]
    async fn process_rejects_non_positive_and_non_integral_handle_types() {
        let ctx = setup();
        for id in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(1.0),
            serde_json::Value::Null,
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
        ] {
            let args = serde_json::json!({"session_id":id,"action":"poll"}).to_string();
            let out = Builtin::Process
                .execute(&call("Process", &args), &ctx)
                .await;
            assert!(
                out.is_error
                    && out
                        .content
                        .contains("session_id must be a string or a positive integer"),
                "{id}: {}",
                out.content
            );
        }
    }

    #[tokio::test]
    async fn process_wait_action_blocks_until_completion_and_reports_clamped_wait_ms() {
        let ctx = setup();
        let started = Builtin::Bash
            .execute(
                &call(
                    "Bash",
                    r#"{"command":"sleep 0.1; echo WAIT_ACTION_DONE","yield_time_ms":1}"#,
                ),
                &ctx,
            )
            .await;
        assert!(!started.is_error, "{}", started.content);
        let id: u64 = started
            .content
            .lines()
            .next()
            .unwrap()
            .strip_prefix("session_id: ")
            .unwrap()
            .parse()
            .unwrap();
        // `action: "wait"` defaults to MAX_PROCESS_WAIT_MS and blocks until exit.
        let args = serde_json::json!({"session_id": id, "action": "wait"}).to_string();
        let done = Builtin::Process
            .execute(&call("Process", &args), &ctx)
            .await;
        assert!(!done.is_error, "{}", done.content);
        assert!(
            done.content.contains("WAIT_ACTION_DONE"),
            "{}",
            done.content
        );
        assert!(
            done.content.contains("command completed"),
            "{}",
            done.content
        );

        // When still running and wait_ms exceeded MAX_PROCESS_WAIT_MS, the clamp notice is surfaced.
        let running = process_result(
            &call("Process", "{}"),
            "42",
            Ok(None),
            &ctx.processes,
            Some(" [wait_ms 999999ms clamped to 600000ms]".into()),
        );
        assert!(
            running.content.contains("use Process(action=\"wait\")")
                && running
                    .content
                    .contains("wait_ms 999999ms clamped to 600000ms"),
            "{}",
            running.content
        );
    }
}
