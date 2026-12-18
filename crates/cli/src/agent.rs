//! Agent driver: wires the provider, tools, and loop state machine into one main loop.

use std::fmt::Write as _;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use futures::StreamExt;

use modu_core::{
    AgentId, AgentLoop, Block, CompactionTrigger, ContextMode, GOAL_INTERNAL_PREFIX,
    GOAL_START_PREFIX, Goal, GoalId, GoalLoop, GoalPhase, GoalStatus, LoopAction, LoopBudget,
    LoopEvent, LoopLimits, MemberState, Phase, Plan, PlanItem, PlanStatus, ReviewVerdict, Role,
    Session, Skills, StopKind, StopReason, Swarm, SwarmError, SwarmLimits,
    TODO_REVIEW_INTERNAL_PREFIX, TodoReviewVerdict, ToolCall, ToolOutcome, ToolRegistry, Turn,
    VERDICT_MARKER, Workflow, WorkflowSize, WorkflowTask, parse_todo_review, parse_verdict,
    review_instruction, todo_missing_actions, todo_repair_instruction, todo_review_instruction,
};
use modu_protocol::ActivityState;
use modu_provider::{
    ChatBlock, ChatRequest, ChatRole, ChatTurn, Client, Provider, StreamEvent, Usage,
};
use modu_tools::{Builtin, ToolContext, ToolProfile};

use crate::approval::{ApprovalDecision, ApprovalPrompt, Approver, DenyAll};
use crate::config::Config;

#[path = "agent_prefetch.rs"]
mod prefetch;
#[path = "agent_review_scope.rs"]
mod review_scope;
#[path = "agent_tasks.rs"]
mod tasks;
#[path = "agent_workflow.rs"]
mod workflow;

/// Stats for one user request.
#[derive(Debug, Clone, Copy, Default)]
pub struct TurnStats {
    pub iterations: u32,
    pub tool_calls: u32,
    pub usage: Usage,
}

#[derive(Debug)]
pub enum AgentError {
    Provider(modu_provider::ClientError),
    /// The provider explicitly failed a submitted stream before producing
    /// answer content or tool calls, so retrying this round is safe.
    TransientProvider(String),
    Io(std::io::Error),
    /// The agent refused to start, or to take, a request — with the reason.
    ///
    /// Exists so a refusal can never be reported as an empty success: a drive
    /// that ran nothing must reach the front end as an error line, not as a
    /// 0.0s turn that reads as "the session is idle".
    Refused(String),
}

impl std::fmt::Display for AgentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentError::Provider(e) => write!(f, "{e}"),
            AgentError::TransientProvider(message) => write!(f, "{message}"),
            AgentError::Io(e) => write!(f, "IO error: {e}"),
            AgentError::Refused(why) => write!(f, "{why}"),
        }
    }
}

impl AgentError {
    pub fn failure_context(&self) -> Option<modu_provider::RequestFailureContext> {
        match self {
            Self::Provider(error) => error.failure_context(),
            _ => None,
        }
    }
}

impl std::error::Error for AgentError {}

impl From<modu_provider::ClientError> for AgentError {
    fn from(e: modu_provider::ClientError) -> Self {
        AgentError::Provider(e)
    }
}

impl From<std::io::Error> for AgentError {
    fn from(e: std::io::Error) -> Self {
        AgentError::Io(e)
    }
}

/// Final result of one goal loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalOutcome {
    pub stop: StopKind,
    /// Iterations actually run.
    pub iterations: u32,
    /// 整个循环的用量合计。
    ///
    /// 循环内部每轮都会打一次模型，但对外只是**一次**用户动作：前端要把这一整段算作
    /// 一个回合的用量，否则账面上只记最后一轮，越跑越少。
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Cache traffic across the loop, so a goal does not report 0% cache hits.
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// 整轮里所有模型请求的实际运行耗时（毫秒），不含工具执行、排队与退避等待。
    pub model_ms: u64,
    /// The last non-empty answer of an execution round (empty if none ran).
    ///
    /// Front ends that show one reply per request (ACP, the plain REPL summary)
    /// use it; the streamed transcript already carries every round.
    pub final_text: String,
}

/// Running totals of one goal loop, turned into a [`GoalOutcome`] at any stop.
#[derive(Debug, Default)]
struct GoalRun {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    model_ms: u64,
    final_text: String,
}

impl GoalRun {
    fn outcome(&self, stop: StopKind, iterations: u32) -> GoalOutcome {
        GoalOutcome {
            stop,
            iterations,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            model_ms: self.model_ms,
            final_text: self.final_text.clone(),
        }
    }

    /// Add one request's usage; returns what counts against the goal's token
    /// budget: uncached input, cache writes and output. Cache **reads** are left
    /// out — every request re-reads the whole context, so counting them made a
    /// long goal's "budget" read millions after a handful of rounds.
    fn add(&mut self, usage: &Usage) -> u64 {
        self.input_tokens += usage.prompt_tokens();
        self.output_tokens += usage.output_tokens;
        self.cache_read_tokens += usage.cache_read_input_tokens;
        self.cache_write_tokens += usage.cache_creation_input_tokens;
        self.model_ms = self.model_ms.saturating_add(usage.model_ms);
        usage.input_tokens + usage.cache_creation_input_tokens + usage.output_tokens
    }
}

/// How a goal was started: what the user typed (shown again on replay) and an
/// optional one-time briefing (the research playbook), sent only in the start
/// turn instead of being repeated in every round's instructions.
struct GoalStart {
    command: String,
    brief: Option<String>,
}

/// Tools the independent goal reviewer may use: look, never change.
const GOAL_REVIEWER_TOOLS: &[&str] = &["Read", "ReadMany", "Search", "Glob"];

/// What one execution round did, read back from the history it appended.
struct RoundActivity {
    /// Calls that can change the workspace or the outside world.
    mutations: usize,
}

/// One-line, bounded form of a reason for status lines.
fn short_reason(reason: &str) -> String {
    let flat = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 160 {
        format!("{}…", flat.chars().take(160).collect::<String>())
    } else {
        flat
    }
}

/// Consecutive reviews without a parsable verdict before the goal stops as blocked.
const MAX_UNPARSED_GOAL_REVIEWS: u32 = 3;

/// Await `fut`, or give up at `deadline`. `None` = the deadline won (the future is dropped).
async fn run_until<F: Future>(deadline: Option<tokio::time::Instant>, fut: F) -> Option<F::Output> {
    match deadline {
        None => Some(fut.await),
        Some(at) => tokio::time::timeout_at(at, fut).await.ok(),
    }
}

/// The tighter of the whole-goal and per-round wall-clock limits, if any is set.
fn goal_round_deadline(
    limits: &crate::config::GoalLimits,
    started: std::time::Instant,
    round_started: std::time::Instant,
) -> Option<tokio::time::Instant> {
    let total = limits.timeout.map(|limit| started + limit);
    let round = limits.iteration_timeout.map(|limit| round_started + limit);
    let at = match (total, round) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    at.map(tokio::time::Instant::from_std)
}

/// Goal verdict from review text. A reviewer that answered in the TODO-review
/// form with a terminal blocked/failed status (including the host's own
/// bounded-coverage notice) is honoured instead of read as "incomplete" forever.
fn goal_verdict(text: &str) -> Option<ReviewVerdict> {
    parse_verdict(text).or_else(|| match parse_todo_review(text) {
        Some(TodoReviewVerdict::Blocked) => Some(ReviewVerdict::Blocked),
        Some(TodoReviewVerdict::Failed) => Some(ReviewVerdict::Failed),
        _ => None,
    })
}

/// The reviewer's explanation after `GOAL_STATUS: blocked - …` (or the TODO form).
fn verdict_reason(text: &str) -> Option<String> {
    if let Some((_, reason)) = modu_core::parse_verdict_with_reason(text) {
        return reason;
    }
    text.lines().rev().find_map(|line| {
        let line = line.trim();
        let upper = line.to_ascii_uppercase();
        let marker = [VERDICT_MARKER, modu_core::TODO_REVIEW_MARKER]
            .into_iter()
            .find(|marker| upper.starts_with(marker))?;
        let rest = line.get(marker.len()..)?.trim();
        let (_, reason) = rest.split_once(['-', '—', ':'])?;
        let reason = reason.trim();
        (!reason.is_empty()).then(|| reason.chars().take(300).collect())
    })
}

/// The goal reviewer's swarm slot, released when it goes out of scope.
/// Derived fields of one stored native response item (`native_info`).
#[derive(Debug)]
struct NativeInfo {
    origin: Option<String>,
    is_user: bool,
    /// The item's text when it is a user input item.
    user_input: Option<String>,
    steering_copy_present: bool,
    steering_copy_true: bool,
    steering_text: Option<String>,
    /// The item without `_modu_origin`, as sent.
    stripped: Option<Arc<str>>,
}

/// The goal's reviewer, kept between rounds of one goal.
struct GoalReviewer {
    agent: Box<Agent>,
    /// Evidence entries already shown to it.
    seen: usize,
    /// The TODO list as of its last review.
    plan: Option<String>,
    /// The executor's answer it last judged.
    claim: String,
    /// Its last answer.
    verdict: String,
}

struct ReviewerSlot {
    swarm: Arc<Mutex<Swarm>>,
    generation: Arc<std::sync::atomic::AtomicU64>,
    epoch: u64,
    id: AgentId,
    state: MemberState,
}

impl Drop for ReviewerSlot {
    fn drop(&mut self) {
        if let Ok(mut swarm) = self.swarm.lock() {
            // Same lock as finish: a session reset may have replaced the swarm.
            if self.generation.load(std::sync::atomic::Ordering::SeqCst) != self.epoch {
                return;
            }
            let _ = swarm.finish(self.id, self.state);
            // Not `forget_finished`: that also erased the records of the
            // user's finished children (breaking `reuse_agent_id`), and the
            // reviewer itself is resumed next round.
        }
    }
}

/// The independent reviewer's briefing.
fn goal_review_brief(objective: &str, plan: Option<&str>, evidence: &str, claim: &str) -> String {
    let plan = plan
        .map(|p| format!("## TODO list\n{p}\nOpen items count against completion unless they are genuinely unnecessary for the goal.\n\n"))
        .unwrap_or_default();
    let claim = if claim.trim().is_empty() {
        "(no summary)".to_string()
    } else {
        head_and_tail(claim, 4000)
    };
    format!(
        "You are the independent reviewer of a goal another agent has been executing. \
         You did not do the work. Judge it only by evidence.\n\n\
         ## Goal\n{objective}\n\n\
         {plan}\
         ## Executed tool calls (real outputs, newest last)\n{evidence}\n\n\
         ## The executor's own summary — a claim, not evidence\n{claim}\n\n\
         ## How to review\n\
         - Check the deliverables yourself with Read, ReadMany, Search and Glob: open the files that \
           should exist or have changed and confirm they match the goal.\n\
         - A check the executor ran counts as evidence when its output above shows it succeeded. \
           Do not mark something incomplete only because you cannot re-run it yourself.\n\
         - Do not accept the summary's claims on their own.\n\
         - Return `blocked` (not `incomplete`) if every remaining gap requires an external human \
           decision, stakeholder/client sign-off, missing credential, or unavailable input that \
           the executor cannot resolve autonomously — do not keep looping on items that need a person.\n\n\
         Finish with exactly one verdict line, as the last line:\n\
         {VERDICT_MARKER} complete\n\
         {VERDICT_MARKER} incomplete - the specific work still needed\n\
         {VERDICT_MARKER} blocked - what is blocking\n\
         {VERDICT_MARKER} failed - why it cannot be completed\n\n\
         Write complete only if the goal is fully achieved and the evidence shows it."
    )
}

/// Concise, stable system prompt for the read-only independent goal reviewer.
///
/// Separate from the full coding/orchestration prompt so the reviewer carries
/// less static prefix overhead while keeping its own prompt cache warm across rounds.
const GOAL_REVIEWER_SYSTEM_PROMPT: &str = "\
You are an independent, read-only verifier reviewing another agent's progress on a goal.\n\
You have read-only inspection tools (Read, ReadMany, Search, Glob). Verify claims against \
actual files and tool outputs on disk rather than trusting the executor's summary.\n\
Be concise, factual, and always end with exactly one `GOAL_STATUS:` verdict line.";

/// The newest evidence entries that fit the brief (40 entries, 48 KB), filtering
/// out noisy still-running `Process(poll)` outputs and explicitly noting any
/// omitted earlier tool calls so the reviewer is never silently blinded.
fn render_goal_evidence(entries: &[String]) -> String {
    const MAX_ENTRIES: usize = 40;
    const MAX_TOTAL: usize = 48 * 1024;
    let filtered: Vec<&String> = entries
        .iter()
        .filter(|entry| {
            !(entry.starts_with("### Process(") && entry.contains("[command running; use Process"))
        })
        .collect();
    let noisy_dropped = entries.len().saturating_sub(filtered.len());
    let mut kept: Vec<&str> = Vec::new();
    let mut total = 0;
    for entry in filtered.iter().rev().take(MAX_ENTRIES) {
        if total + entry.len() > MAX_TOTAL {
            break;
        }
        total += entry.len();
        kept.push(entry.as_str());
    }
    kept.reverse();
    let omitted_count = filtered.len().saturating_sub(kept.len());
    let mut out = String::new();
    if omitted_count > 0 || noisy_dropped > 0 {
        let mut notes = Vec::new();
        if omitted_count > 0 {
            let omitted_headlines: Vec<&str> = filtered[..omitted_count]
                .iter()
                .filter_map(|e| e.lines().next().and_then(|l| l.strip_prefix("### ")))
                .take(20)
                .collect();
            let suffix = if omitted_count > omitted_headlines.len() {
                format!(", … +{} more", omitted_count - omitted_headlines.len())
            } else {
                String::new()
            };
            notes.push(format!(
                "{omitted_count} earlier tool call(s) omitted (inspect workspace files directly if needed): {}{suffix}",
                omitted_headlines.join("; ")
            ));
        }
        if noisy_dropped > 0 {
            notes.push(format!(
                "{noisy_dropped} still-running Process poll(s) collapsed"
            ));
        }
        out.push_str(&format!("[Evidence note: {}]\n\n", notes.join(" | ")));
    }
    if kept.is_empty() {
        if out.is_empty() {
            "(no tool was called)".to_string()
        } else {
            out.push_str("(no other tool was called)");
            out
        }
    } else {
        out.push_str(&kept.join("\n\n"));
        out
    }
}

/// Format structured reviewer findings for the next execution turn: preserves
/// the full verdict reason (up to 2,000 chars) plus any substantive pre-verdict
/// analysis lines from the reviewer (bounded to 2,000 chars).
fn format_review_feedback(review_text: &str, reason: Option<&str>) -> Option<String> {
    let reason = reason.map(str::trim).filter(|s| !s.is_empty());
    let mut body_lines: Vec<&str> = Vec::new();
    for line in review_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if modu_core::parse_verdict(trimmed).is_some() {
            continue;
        }
        body_lines.push(trimmed);
    }
    let body = body_lines.join("\n");
    let body = (!body.is_empty()).then(|| head_and_tail(&body, 2_000));
    match (reason, body) {
        (Some(r), Some(b)) => Some(format!("{r}\n\nReviewer notes:\n{b}")),
        (Some(r), None) => Some(r.to_string()),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// A later round's briefing for the same reviewer: only what is new.
fn goal_review_followup(plan: Option<&str>, evidence: &str, claim: &str) -> String {
    let plan = plan
        .map(|p| format!("## TODO list now\n{p}\n\n"))
        .unwrap_or_default();
    let claim = if claim.trim().is_empty() {
        "(no summary)".to_string()
    } else {
        head_and_tail(claim, 4000)
    };
    format!(
        "The executor ran another round. Review again with the same rules; earlier evidence above still stands.\n\
         If the only remaining items require external human confirmation, stakeholder sign-off, or unavailable inputs that the executor cannot obtain on its own, output `blocked` instead of `incomplete`.\n\n\
         {plan}\
         ## Tool calls since your last review (real outputs, newest last)\n{evidence}\n\n\
         ## The executor's own summary — a claim, not evidence\n{claim}\n\n\
         Finish with exactly one verdict line, as the last line:\n\
         {VERDICT_MARKER} complete | incomplete - … | blocked - … | failed - …"
    )
}

/// The start and the end of a long text (errors usually sit at the end).
fn head_and_tail(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        return text.to_string();
    }
    let half = max / 2;
    format!(
        "{}\n… [{} characters omitted] …\n{}",
        chars[..half].iter().collect::<String>(),
        chars.len() - max,
        chars[chars.len() - half..].iter().collect::<String>()
    )
}

/// `[Goal stopped: kind — why; …]`. Every non-complete stop keeps its checkpoint.
fn goal_stop_line(kind: StopKind, reason: &str) -> String {
    format!(
        "\n[Goal stopped: {} — {reason}; checkpoint kept, `/goal resume` continues]\n",
        kind.as_str()
    )
}

fn goal_budget_line(goal: &Goal) -> String {
    let which = if goal.remaining_tokens() == Some(0) {
        "token budget (MODU_GOAL_TOKEN_BUDGET)"
    } else {
        "time budget (MODU_GOAL_TIME_BUDGET_SECS)"
    };
    format!("\n[Goal {which} exhausted; add more budget, then `/goal resume` continues]\n")
}

/// Result of one [`Agent::drive_inner`].
#[derive(Debug, Default)]
pub struct DriveResult {
    /// **All** model text produced in this drive (accumulated across tool round-trips).
    ///
    /// Use this for a human-facing conversation summary; **do not** take it as the final reply —
    /// it includes asides between tool calls.
    pub text: String,
    /// Model text of the **last round**, i.e. "what was written after the last tool call".
    ///
    /// That is the final reply. Two reasons:
    /// 1. With structured output (e.g. MODU requiring a business JSON object at the end),
    ///    earlier asides make JSON parse fail;
    /// 2. Matches ACP's established semantics (`tool_start` clears the accumulated reply),
    ///    so the same model yields the same result under every harness.
    pub final_text: String,
    pub stats: TurnStats,
}

/// A tool call being accumulated during streaming.
///
/// Tool arguments arrive as **JSON text fragments** and must be joined before parse — a mid-stream parse always fails.
#[derive(Debug)]
struct PendingTool {
    id: String,
    name: String,
    args: String,
}

impl PendingTool {
    fn finish(self) -> ToolCall {
        ToolCall {
            id: self.id.into(),
            name: self.name.into(),
            arguments: self.args.into(),
        }
    }
}

type ProgressReporter = Arc<dyn Fn(&str) + Send + Sync>;
pub type ActivityReporter = Arc<dyn Fn(ActivityState) + Send + Sync>;

/// Structured lifecycle of one tool call, for frontends that draw calls as
/// items rather than as transcript text.
///
/// The text stream keeps its `⚙ headline` / `  │ preview` lines unchanged (the
/// REPL, ACP and the job protocol read it); this runs beside it. Only the agent
/// the frontend talks to reports: child agents do not inherit the reporter, so
/// a subagent's calls never show up as the parent's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolEvent {
    Started {
        call_id: String,
        name: String,
        headline: String,
    },
    Finished {
        call_id: String,
        ok: bool,
        preview: String,
        /// Line diff for `Edit` / `Write`.
        diff: Option<modu_protocol::FileDiffView>,
    },
}

pub type ToolReporter = Arc<dyn Fn(ToolEvent) + Send + Sync>;

/// Structured sub-agent lifecycle and progress, for frontends that speak the
/// session protocol. Ids are swarm ids (global within a session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentEvent {
    Started {
        id: u64,
        parent: Option<u64>,
        depth: u32,
        topic: String,
        agent_type: String,
        model: String,
        background: bool,
    },
    Text {
        id: u64,
        text: String,
    },
    Tool {
        id: u64,
        event: ToolEvent,
    },
    Usage {
        id: u64,
        tokens: u64,
    },
    Finished {
        id: u64,
        ok: bool,
        tokens: u64,
        elapsed_ms: u64,
        tool_calls: u32,
    },
}

pub type SubagentReporter = Arc<dyn Fn(SubagentEvent) + Send + Sync>;

/// Emitted whenever an active subscription failover pool automatically rotates
/// to another route mid-task.
#[derive(Debug, Clone)]
pub struct FailoverEvent {
    pub group: String,
    pub from: String,
    pub to: String,
    pub model: String,
    pub base_url: String,
    pub context_window: u64,
    pub used_tokens: u64,
    pub reason: String,
}

pub type FailoverReporter = Arc<dyn Fn(FailoverEvent) + Send + Sync>;

enum FailoverOutcome {
    NotApplicable,
    Switched,
    WaitAndSwitched(std::time::Duration),
    Exhausted(String),
}

#[derive(Debug, Clone, Copy)]
enum ChildKind {
    /// A `Task` child: counts against the parent's quota.
    Metered,
    /// A harness helper (goal reviewer): no quota.
    Unmetered,
    /// Rebuilt from disk under its old id.
    Restored(AgentId),
}

/// Cancel handles for every sub-agent in the tree, keyed by swarm id. Shared
/// by the whole tree (like the swarm) and by the session layer, so one child
/// can be stopped without the parent's lock.
pub type SubagentCancels = Arc<Mutex<std::collections::HashMap<u64, crate::background::Canceller>>>;

/// Out-of-band access to the active model connection without locking the running agent.
#[derive(Clone)]
pub struct NativeSteeringHandle {
    provider: Arc<dyn Provider>,
    session: Arc<str>,
    enabled: bool,
    journal: Arc<Mutex<Vec<(String, String)>>>,
}
impl NativeSteeringHandle {
    pub async fn steer(
        &self,
        input: &str,
    ) -> Result<modu_provider::SteerResult, modu_provider::ClientError> {
        if !self.enabled {
            return Ok(modu_provider::SteerResult::Unavailable);
        }
        let key = crate::persist::new_session_id();
        if let Ok(mut journal) = self.journal.lock() {
            journal.push((key.clone(), input.to_owned()));
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), self.provider.steer(&self.session, input)).await
            .unwrap_or_else(|_| Err(modu_provider::ClientError::Parse("Steering acknowledgement timed out; delivery status unknown, input retained, do not resend automatically".into())));
        if matches!(
            result,
            Ok(modu_provider::SteerResult::Unavailable
                | modu_provider::SteerResult::Rejected { .. })
        ) && let Ok(mut journal) = self.journal.lock()
        {
            // 与恢复取走日志使用同一把锁：只有成功移除本 key 的分支拥有 fallback。
            // 若恢复已接管，就不能再由迟到的 ACK 触发重复追加；相同文本的 key 互不影响。
            if let Some(index) = journal.iter().position(|(id, _)| id == &key) {
                journal.remove(index);
            } else {
                return Ok(modu_provider::SteerResult::Retained);
            }
        }
        // Unknown submission errors retain the input for recovery, without silently resending it.
        result
    }
}

type NativeCache = Mutex<std::collections::HashMap<usize, (Arc<str>, Arc<NativeInfo>)>>;

pub struct Agent {
    /// Model client. **Shared in-process**: `reqwest::Client` has its own pool;
    /// one client per session means N pools and N TLS states —
    /// exactly the duplication the server architecture exists to remove.
    ///
    /// The type is `dyn Provider`, not a concrete `Client`: logic at the call sites
    /// ([`Self::stream_once`], [`Self::complete`]) — the tool loop, usage accumulation,
    /// cache observation, over-limit compact-and-retry — previously could only be confirmed
    /// by reading the code, because driving it meant a real network request. After injection
    /// those paths are covered by deterministic unit tests. Boxing and a vtable call are
    /// negligible next to one network round-trip.
    provider: Arc<dyn Provider>,
    config: Config,
    trace: Option<crate::telemetry::Trace>,
    trace_job: Option<(String, u64)>,
    trace_turn: std::sync::atomic::AtomicU64,
    background: crate::background::BackgroundTasks,
    task_pool: Arc<tasks::TaskPool>,
    child_cleanup: Option<Arc<tasks::ChildCleanup>>,
    task_messages: Arc<Mutex<std::collections::VecDeque<String>>>,
    tool_catalog: crate::tool_catalog::ToolCatalog,
    pending_background: Mutex<std::collections::HashSet<u64>>,
    swarm_generation: Arc<std::sync::atomic::AtomicU64>,
    swarm_epoch: u64,
    transport_session: Arc<str>,
    steering_journal: Arc<Mutex<Vec<(String, String)>>>,
    mutation_seen: std::sync::atomic::AtomicBool,
    background_billing: Vec<Arc<Mutex<Usage>>>,
    tools: ToolRegistry,
    ctx: ToolContext,
    questioner: Arc<dyn crate::question::Questioner>,
    /// Who this agent is, for approval/question prompts and UI events.
    /// `None` for the main session.
    pub(crate) agent_tag: Option<modu_protocol::AgentTag>,
    /// Provider admission queue: background sub-agents (and theirs) wait in
    /// the background lane so they never crowd out the user's turn.
    pub(crate) lane: modu_provider::RequestLane,
    /// Parsed native response items, keyed by the item's allocation (the
    /// `Arc` kept alongside pins it, so a key is never reused while cached).
    native_cache: NativeCache,
    /// `(kept_from, freed_tokens)` of the last compaction (`compact_if_due`).
    last_compaction: Option<(usize, u64)>,
    /// The current goal's reviewer (`verify_goal_review`); dropped when the
    /// goal ends or the turn is interrupted.
    goal_reviewer: Option<GoalReviewer>,
    /// MCP tools/instructions frozen for the current user turn (`mcp_view`).
    mcp_view: Mutex<Option<(Vec<modu_core::prompt::ToolSpec>, String)>>,
    /// The prepended first step the last request asked for, until a call
    /// performs it (see `build_request`).
    prepended_gate: Mutex<Option<(&'static str, Vec<String>)>>,
    /// Structured sub-agent lifecycle sink. Inherited by children, so a
    /// grandchild's events reach the frontend too. When unset, sub-agent
    /// progress falls back to the legacy text markers (REPL, ACP, job).
    subagent_reporter: Option<SubagentReporter>,
    subagent_cancels: SubagentCancels,
    /// Interactive sessions let a turn end while background children run
    /// (see `hands_off_background`). Never inherited by children.
    background_handoff: bool,
    /// Children handed off at the end of a turn (see `detached_running`).
    detached: Mutex<std::collections::HashSet<u64>>,
    /// Root opt-in (interactive sessions): keep each child's idle snapshot,
    /// record and transcript under `<session dir>/children/<id>/`, so children
    /// survive a restart and `/resume` can reuse them.
    persist_children: bool,
    /// For a child: the tree's `children/` directory, inherited from the root.
    children_root: Option<PathBuf>,
    /// Children restored by the last resume, for the frontend to redraw.
    restored_subagents: Vec<modu_protocol::SubagentUpdate>,
    /// Sub-agent types visible from this session (built-ins + definition files).
    agent_defs: Arc<crate::agent_defs::AgentDefs>,
    /// Tools this agent may see, from its definition. `None` = no filter.
    tool_filter: Option<Arc<crate::agent_defs::ToolFilter>>,
    /// `~/.modu/hooks.json` (interactive profile only; the job protocol runs none).
    hooks: Arc<crate::hooks::Hooks>,
    progress_reporter: Option<ProgressReporter>,
    activity_reporter: Option<ActivityReporter>,
    tool_reporter: Option<ToolReporter>,
    /// MCP servers for this session. Shared with child agents and with a
    /// resumed continuation; `None` until a frontend enables MCP.
    mcp: Option<Arc<crate::mcp::McpManager>>,
    /// Shared intra-swarm file-modification feed.
    /// Entries are `(seq, actor_label, display_path)`.
    code_shift_bus: Arc<Mutex<Vec<(u64, String, String)>>>,
    code_shift_cursor: std::sync::atomic::AtomicU64,
    child_progress: Arc<Mutex<std::collections::HashMap<AgentId, u64>>>,
    session: Session,
    /// Append-only session log. `None` means no disk (ACP, child agents, and tests take this path).
    ///
    /// A disk failure **does not stop the session**: a log directory we cannot write must not
    /// stop a running task, but it must be said, so we only warn on stderr.
    log: Option<crate::persist::SessionLog>,
    job_audit: Option<crate::job_audit::JobAudit>,
    state: AgentLoop,
    // Cleared on normal exit or explicit stop; survives cancellation until the
    // frontend chooses whether this is an interjection or a pause.
    active_goal: Option<String>,
    /// The system prompt is frozen at session start.
    ///
    /// That is the premise of prefix cache: mutating it at runtime invalidates every cache after L0.
    system_prompt: String,
    /// Swarm quota. **Every descendant shares the same instance** — quota must be global,
    /// or each child sees "32 slots left" and the total runs away.
    swarm: Arc<Mutex<Swarm>>,
    /// This agent's identity in the swarm. Root session is `None`.
    swarm_id: Option<AgentId>,
    /// Approval channel for out-of-bounds work. Default [`DenyAll`] — the safe side.
    approver: Arc<dyn Approver>,
    /// Skills discovered at session start.
    ///
    /// **Must not change at runtime**: it is rendered into the system prompt; changing it invalidates the whole prefix cache.
    skills: Skills,
    /// Tool set this session is allowed to use.
    profile: ToolProfile,
    /// This session's current todo list.
    ///
    /// `Mutex` rather than `&mut self`: `execute_tool` must be `&self`,
    /// or the futures that run a batch in parallel cannot borrow it.
    plan: Mutex<Option<Plan>>,
    /// Step text already nudged about: one nudge per step, not one per N tool calls.
    plan_nudged: Mutex<Option<String>>,
    /// Plan revision already reviewed by the TODO gate. An `incomplete` verdict that leaves the
    /// plan unchanged must not buy another full review round on every return of the loop.
    todo_review_signature: Mutex<Option<u64>>,
    /// The last plan that is safe to expose to clients.
    ///
    /// A completed plan is first held in `pending_completed_plan` while the independent
    /// reviewer checks it. Keeping a separate display copy prevents `GetPlan` and the
    /// embedded TUI from announcing completion before the gate has passed.
    display_plan: Mutex<Option<Plan>>,
    /// A completed plan candidate waiting for the TODO review gate.
    pending_completed_plan: Mutex<Option<Plan>>,
    /// Explicit request evidence survives compaction and worker rotation for completion review.
    review_scope: review_scope::ReviewScope,
    /// Standing user execution mandates & hard constraints (e.g. auto-execute next steps),
    /// rebuilt on disk resume and preserved across context compaction.
    directives: modu_core::UserDirectiveTracker,
    /// A completed compound update failed before it could become a review candidate.
    completion_candidate_rejected: std::sync::atomic::AtomicBool,
    /// Usage already consumed by this session's child agents (and all of their descendants).
    ///
    /// **Deliberately not shared across layers**: if shared, whichever layer takes it first
    /// steals descendant cost from its ancestors, and whoever finishes first wins. Each layer
    /// holds its own copy and its `drive_inner` takes it before returning, so any depth is counted once.
    ///
    /// The reason to fish it back is **the more you fan out, the more you leak**: one `Task`
    /// can cost as much as the parent; not counting it badly underestimates the goal budget and
    /// makes the budget fuse a no-op.
    subagent_usage: Arc<Mutex<Usage>>,

    /// When we last observed the **shared prefix being written or read**.
    ///
    /// Used to tell whether that prefix is still alive before a fan-out. The criterion cannot be
    /// "we sent a request with a breakpoint" — that only says we tried, not that it wrote
    /// (the server silently skips when the prefix is shorter than the usable minimum).
    /// Only usage the provider reports back is evidence.
    ///
    /// **A read counts too**: a cache entry's lifetime is "last used"; reading it renews it
    /// at no extra charge. This originally only counted writes, so a prefix that was
    /// "always being read" was judged about to expire, and we wasted a prewarm.
    ///
    /// **Parent and child share** (`Arc`): a child's requests touch the same prefix, and
    /// between-phase decisions must see them, or they would judge from the parent's stale time.
    prefix_touched: Arc<Mutex<Option<std::time::Instant>>>,
    /// 距离上次 `UpdatePlan` 过了多少个工具调用（见 `PLAN_STALE_AFTER_CALLS`）。
    calls_since_plan: std::sync::atomic::AtomicU32,
    /// 距离上次 `UpdatePlan` 过了多少轮用户主动对话（超过阈值自动清理落后 TODO）。
    user_turns_since_plan: std::sync::atomic::AtomicU32,

    /// Server cache routing key. **One per session**; children reuse the parent's value.
    ///
    /// Take the session id rather than minting one per round: OpenAI's docs recommend grouping by **session**
    /// ("per-conversation keys scale better when users run many unrelated
    /// threads in parallel") — rounds in the same session and fanned-out children share a
    /// prefix, so sticking to one machine is what pays; unrelated sessions should not crowd each other.
    ///
    /// `None` means this endpoint must not receive the field (see
    /// [`Config::allows_cache_routing_key`]) or there is no session id yet.
    cache_key: Option<Arc<str>>,
    /// Orchestration turned on at runtime (`/ultracode`).
    ///
    /// Separate from [`Config::orchestrate`]: that one is frozen into the system prompt at
    /// construct time, and changing it invalidates prefix cache. This only affects whether
    /// **this round's user message** injects the hint.
    orchestrate_override: bool,
    /// Optional shared subscription failover router (inherited by subagents).
    failover: Option<Arc<crate::failover::FailoverRouter>>,
    /// Route index in `failover` that `self.provider` + `self.config` currently match.
    failover_route_idx: Option<usize>,
    /// Notifies frontends/session layer when automatic failover switches routes mid-turn.
    failover_reporter: Option<FailoverReporter>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.provider.forget_session(&self.transport_session);
        if let Some(cleanup) = &self.child_cleanup {
            cleanup.capture(
                std::mem::take(&mut self.background),
                std::mem::take(&mut self.ctx.processes),
            );
        }
    }
}

/// 一次用户请求里，回答撞上**输出 token 上限**之后最多自动"接着写"几轮。
/// 断流/断线不走这个预算，见 `Config::network_retry`。
///
/// 有上限是因为自动恢复也是自动花钱：真出了系统性问题（比如网关每次都截断），
/// 无限续写会把预算烧光，而用户什么都看不到。
const MAX_CUT_CONTINUES: u32 = 2;

// 摘要无工具且不向主会话输出；每次从同一原文独立重新生成，失败的 partial 不进入输入或
// 主 history。次数与退避同样遵循 `config.network_retry`。

fn transient_provider_error(kind: &str) -> bool {
    matches!(
        kind,
        "server_error"
            | "internal_server_error"
            | "server_overloaded"
            | "overloaded_error"
            | "service_unavailable"
    )
}

/// Network-class failure the agent recovers from instead of stopping the task.
///
/// Covers everything the provider classifies as a network problem — including
/// failures whose provider-level retry budget is already spent, and submitted
/// requests that timed out before response headers — plus stream-level
/// `server_error` / `overloaded` events. Auth, invalid requests, rate-limit or
/// quota rejections and context-size errors keep failing fast.
fn is_network_failure(e: &AgentError) -> bool {
    match e {
        AgentError::Provider(error) => error.is_network_failure(),
        AgentError::TransientProvider(_) => true,
        _ => false,
    }
}

/// One short line describing a network failure for progress output.
fn network_error_summary(e: &AgentError) -> String {
    const MAX: usize = 160;
    let text = e.to_string().replace('\n', " ");
    if text.chars().count() <= MAX {
        return text;
    }
    let mut short: String = text.chars().take(MAX).collect();
    short.push('…');
    short
}

/// A submitted stream cannot be replayed by the provider, but the agent can
/// preserve its partial answer and ask for a bounded continuation. Keep parse
/// failures and provider rejections fatal: repeating those cannot repair a
/// malformed payload. A WebSocket disconnect has a distinct provider error so
/// it can use the same bounded continuation as a truncated SSE body.
fn is_recoverable_stream_interruption(error: &modu_provider::ClientError) -> bool {
    error.failure_metrics().is_some_and(|metrics| {
        metrics.stage == modu_provider::RequestStage::Stream && metrics.submitted
    }) && match error.root_cause() {
        modu_provider::ClientError::Http(http) => {
            http.is_body() || http.is_decode() || http.is_timeout() || http.is_connect()
        }
        modu_provider::ClientError::StreamInterrupted(_) => true,
        _ => false,
    }
}

/// Transport-class provider failures a child may survive in the same session.
///
/// A submitted stream that dies in the transport or framing layer is not a malformed request:
/// the child's history already records every completed tool call, so continuing the session is
/// safe and much cheaper than losing the whole wave. Replaying the provider request is never an
/// option (`ClientError::StreamInterrupted` doc: "Never replay the provider request").
fn recoverable_provider_failure(client: &modu_provider::ClientError) -> Option<&'static str> {
    if is_recoverable_stream_interruption(client) {
        return Some("provider stream ended before completion");
    }
    if let modu_provider::ClientError::Parse(message) = client.root_cause()
        && (message.contains("WebSocket")
            || message.contains("inner error")
            || message.contains("stream parse error"))
    {
        return Some("provider stream failed in the transport layer");
    }
    None
}

/// Whether a failed child turn can continue in the same session instead of losing the wave.
fn replayable_child_failure(error: &AgentError) -> Option<&'static str> {
    if let AgentError::Provider(client) = error
        && let Some(reason) = recoverable_provider_failure(client)
    {
        return Some(reason);
    }
    // Any other network-class failure (provider budget exhausted, gateway 5xx,
    // stream-level overload) is also survivable: the child history already holds
    // every completed tool call, so continuing never re-executes them.
    is_network_failure(error).then_some("provider request failed with a network error")
}

/// A one-shot request must not replace the conversation's response chain.
struct AuxiliarySession {
    provider: Arc<dyn Provider>,
    id: Arc<str>,
}
impl Drop for AuxiliarySession {
    fn drop(&mut self) {
        self.provider.forget_session(&self.id);
    }
}

/// 计划多久没更新就该在工具结果里提醒模型一次（单位：工具调用）。
///
/// 计划条是用户判断"跑到哪了"的唯一依据，而它只跟着 `UpdatePlan` 走。长任务里模型
/// 很容易一路干下去、不再提交（真实事故：连续 45 条记录、15 个工具调用里一次没更新，
/// 条带停在第 1 项，用户看到的是"进程在走、列表不刷新"）。
///
/// 取 12 是"明显偏离了原来的计划"的量级：正常的一步是两三个调用，12 个还没更新
/// 基本就是已经走到别的阶段去了。
const PLAN_STALE_AFTER_CALLS: u32 = 12;

/// 给用户看的一句话：这次为什么不算完。
fn cut_off_reason(reply: &ModelReply) -> &'static str {
    match reply.stop_reason.as_deref() {
        Some("length" | "max_tokens") => "answer hit the output-token limit",
        Some(modu_provider::STOP_STREAM_INCOMPLETE) => "stream ended before the answer finished",
        // 走到这里只可能是上面两种之一（`was_cut_off` 的判据），保底给个通用说法
        _ => "answer was cut off",
    }
}

/// One assistant round's raw result, straight off the stream.
///
/// Carries one thing a tuple could not: **whether the answer finished**
/// (`stop_reason`). It used to be dropped on the floor
/// (`StreamEvent::Done { .. } => {}`), which made three different situations
/// look identical to the driver — "the model finished", "the output-token limit
/// cut it off", and "the connection died mid-sentence". A half sentence was
/// therefore stored as the final answer and the turn ended, leaving a session
/// that looked idle while its plan still showed work in progress (real
/// incident: a reply ending at `…现在继续第 2`, 6+ minutes of nothing).
type EarlyToolFuture<'a> = Pin<Box<dyn Future<Output = (String, ToolOutcome)> + Send + 'a>>;

struct ModelReply {
    text: String,
    reasoning: String,
    native_items: Vec<Arc<str>>,
    tool_calls: Vec<ToolCall>,
    early_outcomes: Vec<ToolOutcome>,
    steering_inputs: Vec<String>,
    usage: Usage,
    /// The provider's stop reason. `None` means none was reported.
    stop_reason: Option<String>,
}

/// Fold an automatic repair drive into the result of the original user request.
/// Reviewer text itself is intentionally excluded: it is an internal control pass, not the
/// assistant's answer. The repair's final executor response is the one a structured caller needs.
fn merge_drive_results(total: &mut DriveResult, next: DriveResult) {
    total.text.push_str(&next.text);
    total.final_text = next.final_text;
    total.stats.iterations = total.stats.iterations.saturating_add(next.stats.iterations);
    total.stats.tool_calls = total.stats.tool_calls.saturating_add(next.stats.tool_calls);
    total.stats.usage.accumulate(next.stats.usage);
}

impl ModelReply {
    /// Was the answer cut off rather than finished?
    ///
    /// Three ways in: the provider named an output-limit stop, or
    /// [`modu_provider::client::STOP_STREAM_INCOMPLETE`] — the marker
    /// [`modu_provider::Client::stream`] synthesizes when the body ends without
    /// a terminal event ([DONE] / `message_stop`).
    ///
    /// A `None` stop reason is **not** treated as cut: the OpenAI-compatible
    /// gateways in the wild do not all send a reason, and guessing "cut" there
    /// would make every turn auto-continue.
    fn was_cut_off(&self) -> bool {
        matches!(
            self.stop_reason.as_deref(),
            Some("length") | Some("max_tokens") | Some(modu_provider::STOP_STREAM_INCOMPLETE)
        )
    }
}

impl Agent {
    pub fn steering_handle(&self) -> NativeSteeringHandle {
        NativeSteeringHandle {
            provider: self.provider.clone(),
            session: self.transport_session.clone(),
            enabled: self.config.responses_steering_enabled(),
            journal: self.steering_journal.clone(),
        }
    }

    pub fn start_persistent_session(&mut self, dir: &std::path::Path) -> Result<(), String> {
        let log = crate::persist::SessionLog::open(
            dir,
            crate::persist::SessionHeader::new(
                crate::persist::new_session_id(),
                self.ctx.cwd.to_string_lossy(),
                &self.config.model,
                self.config.protocol.as_str(),
            ),
        )
        .map_err(|e| e.to_string())?;
        self.enable_log(log);
        Ok(())
    }

    /// The writable continuation log currently receiving this session's turns.
    pub fn persistent_session_id(&self) -> Option<&str> {
        self.log.as_ref().map(|log| log.id())
    }

    /// Only the host can enable job evidence; model requests carry no audit path.
    pub fn enable_job_audit(
        &mut self,
        directory: &std::path::Path,
        secret: &str,
    ) -> Result<serde_json::Value, String> {
        let audit = crate::job_audit::JobAudit::open(
            &self.ctx.cwd,
            directory,
            &self.config.model,
            self.config.protocol.as_str(),
            secret,
        )
        .map_err(|e| e.to_string())?;
        let info = serde_json::json!({"format":1,"directory":audit.directory(),"index":"audit-index.jsonl","root_session_id":audit.session_id()});
        self.job_audit = Some(audit);
        Ok(info)
    }

    pub fn job_audit_status(
        &self,
        request: u64,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), String> {
        match &self.job_audit {
            Some(audit) => audit
                .status(request, status, error)
                .map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    pub fn job_audit_failure(&self) -> Option<String> {
        self.job_audit.as_ref().and_then(|audit| audit.failure())
    }

    /// The error owns its request context; no mutable last-error state is reused.
    pub fn job_audit_status_with_context(
        &self,
        request: u64,
        status: &str,
        error: Option<&str>,
        context: Option<&modu_provider::RequestFailureContext>,
    ) -> Result<(), String> {
        match &self.job_audit {
            Some(audit) => audit
                .status_with_context(request, status, error, context)
                .map_err(|e| e.to_string()),
            None => Ok(()),
        }
    }

    /// Restore into a new continuation log; the selected historical file is never changed.
    /// A removed/ambiguous historical model profile must not make portable history
    /// inaccessible: keep the explicitly selected current endpoint in that case.
    pub fn resume_session(
        &mut self,
        dir: &std::path::Path,
        id: &str,
    ) -> Result<crate::persist::SessionHeader, String> {
        let store = crate::ModelStore::open_default();
        self.resume_session_with_profiles(dir, id, store.profiles(), None)
    }

    /// Host job resume: restore the persisted history but keep the host-chosen
    /// working directory. A job's earlier attempt directory is not part of the
    /// new sandbox, so the saved header cwd must not be reused.
    pub fn resume_session_at(
        &mut self,
        dir: &std::path::Path,
        id: &str,
        cwd: &std::path::Path,
    ) -> Result<crate::persist::SessionHeader, String> {
        let store = crate::ModelStore::open_default();
        self.resume_session_with_profiles(dir, id, store.profiles(), Some(cwd))
    }

    fn resume_session_with_profiles(
        &mut self,
        dir: &std::path::Path,
        id: &str,
        profiles: &[crate::models::ModelProfile],
        cwd_override: Option<&std::path::Path>,
    ) -> Result<crate::persist::SessionHeader, String> {
        self.require_settled_cleanup()?;
        let source =
            crate::persist::SessionLog::open_existing(dir, id).map_err(|e| e.to_string())?;
        let restored = source.load_all().map_err(|e| e.to_string())?;
        if restored.skipped > 0 {
            return Err(format!(
                "session contains {} damaged records; original log preserved",
                restored.skipped
            ));
        }
        let active_context = source.load_context().map_err(|e| e.to_string())?;
        let header = restored
            .header
            .clone()
            .ok_or_else(|| "session header missing".to_string())?;
        let cwd = cwd_override
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&header.cwd));
        if !cwd.is_dir() {
            return Err("saved session working directory is unavailable".into());
        }
        let mut config = self.config.clone();
        if config.model != header.model || config.protocol.as_str() != header.protocol {
            let matches: Vec<_> = profiles
                .iter()
                .filter(|p| p.model == header.model && p.protocol().as_str() == header.protocol)
                .collect();
            if let [profile] = matches.as_slice() {
                config = profile.apply_to(&config);
            }
        }
        let model_notice = (config.model != header.model
            || config.protocol.as_str() != header.protocol).then(|| format!(
                "Session restored using the currently selected model {} ({}). The saved model {} ({}) has no unique local profile. Conversation history is preserved; use /model to change the model.",
                config.model, config.protocol.as_str(), header.model, header.protocol,
            ));
        let client = Arc::new(config.build_client().map_err(|e| e.to_string())?);
        let mut next =
            Self::with_profile(config, cwd, client, self.profile).map_err(|e| e.to_string())?;
        next.ctx
            .permissions
            .inherit_yolo_from(&self.ctx.permissions);
        next.approver = self.approver.clone();
        next.questioner = self.questioner.clone();
        next.progress_reporter = self.progress_reporter.clone();
        next.activity_reporter = self.activity_reporter.clone();
        next.tool_reporter = self.tool_reporter.clone();
        next.failover_reporter = self.failover_reporter.clone();
        if let Some(router) = &self.failover {
            let _ = next.apply_failover_group(Arc::clone(router));
        }
        next.mcp = self.mcp.clone();
        next.start_persistent_session(dir)?;
        // One bulk write instead of one append per turn.
        next.log
            .as_ref()
            .expect("continuation log enabled")
            .copy_turns_from(&source, &restored)
            .map_err(|e| e.to_string())?;
        for turn in restored.turns {
            if active_context.is_some() {
                next.review_scope.record(&turn);
                next.directives.record(&turn);
            } else {
                next.restore_turns(vec![turn]);
            }
        }
        if let Some(turns) = active_context {
            next.restore_turns(turns);
            next.log
                .as_ref()
                .expect("continuation log enabled")
                .save_context(next.session.turns())
                .map_err(|e| e.to_string())?;
        }
        if let Some(plan) = source.load_plan() {
            if let Some(log) = &next.log {
                log.save_plan(&plan).map_err(|e| e.to_string())?;
            }
            next.restore_plan(plan);
        }
        if let Some(log) = &next.log {
            if let Some(workflow) = source.load_workflow() {
                log.save_workflow(&workflow).map_err(|e| e.to_string())?;
            }
            if let Some(goal) = source.load_goal() {
                log.save_goal(&goal).map_err(|e| e.to_string())?;
            }
        }
        if let Some(notice) = model_notice {
            let tokens = modu_core::estimate_tokens(&notice);
            next.push_turn(Turn::new(
                Role::System,
                [Block::Text(notice.into())],
                tokens,
            ));
        }
        // Frontends retain this quota handle: preserve its identity and user
        // limits, and fence off cleanup belonging to the previous session.
        next.swarm = Arc::clone(&self.swarm);
        next.subagent_cancels = Arc::clone(&self.subagent_cancels);
        next.background_handoff = self.background_handoff;
        next.persist_children = self.persist_children;
        next.swarm_generation = Arc::clone(&self.swarm_generation);
        let mut swarm = next
            .swarm
            .lock()
            .map_err(|_| "subagent quota lock poisoned")?;
        next.swarm_epoch = next
            .swarm_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        swarm.reset();
        drop(swarm);
        self.provider.forget_session(&self.transport_session);
        *self = next;
        // After the swarm reset: restored children re-enter the fresh tree.
        self.restore_children(&source.session_dir());
        Ok(header)
    }

    /// Start a fresh session after the caller has cancelled any active drive.
    pub fn reset_session(&mut self) -> Result<(), String> {
        self.require_settled_cleanup()?;
        self.active_goal = None;
        self.goal_reviewer = None;
        self.provider.forget_session(&self.transport_session);
        self.swarm_epoch = self
            .swarm_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        self.background = Default::default();
        self.task_pool = Default::default();
        self.task_messages = Default::default();
        self.tool_catalog = crate::tool_catalog::ToolCatalog::from_env();
        self.pending_background = Default::default();
        self.ctx.processes.cancel_all_now();
        self.ctx.processes = Default::default();
        let fresh_log = self
            .log
            .as_ref()
            .map(|old| {
                let dir = old
                    .path()
                    .parent()
                    .ok_or_else(|| "session log has no parent directory".to_string())?;
                crate::persist::SessionLog::open(
                    dir,
                    crate::persist::SessionHeader::new(
                        crate::persist::new_session_id(),
                        self.ctx.cwd.to_string_lossy(),
                        &self.config.model,
                        self.config.protocol.as_str(),
                    ),
                )
                .map_err(|e| e.to_string())
            })
            .transpose()?;
        let checkpoints = fresh_log
            .as_ref()
            .map(|log| {
                modu_tools::Checkpoints::open(modu_tools::Checkpoints::default_dir(
                    &log.session_dir(),
                ))
                .map(Arc::new)
                .map_err(|e| e.to_string())
            })
            .transpose()?;
        self.session = Session::new(self.config.context_window)
            .with_policy(self.config.compaction)
            .with_cache_rates(self.config.cache_rates())
            .with_latency_compaction(self.config.compaction_latency);
        self.state = AgentLoop::new(self.loop_limits());
        self.transport_session = crate::persist::new_session_id().into();
        self.steering_journal = Default::default();
        self.mutation_seen
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.plan = Mutex::new(None);
        self.plan_nudged = Mutex::new(None);
        self.todo_review_signature = Mutex::new(None);
        self.display_plan = Mutex::new(None);
        self.pending_completed_plan = Mutex::new(None);
        self.calls_since_plan = std::sync::atomic::AtomicU32::new(0);
        self.user_turns_since_plan = std::sync::atomic::AtomicU32::new(0);
        self.review_scope = Default::default();
        self.directives = Default::default();
        self.subagent_usage = Arc::new(Mutex::new(Usage::default()));
        self.prefix_touched = Arc::new(Mutex::new(None));
        self.child_progress = Arc::new(Mutex::new(std::collections::HashMap::new()));
        self.swarm
            .lock()
            .map_err(|_| "subagent quota lock poisoned".to_string())?
            .reset();
        self.swarm_id = None;
        self.cache_key = fresh_log
            .as_ref()
            .filter(|_| self.config.allows_cache_routing_key())
            .map(|log| Arc::from(log.id()));
        self.ctx.checkpoints = checkpoints;
        self.log = fresh_log;
        Ok(())
    }

    /// Restore protocol pairing after cancellation without deleting completed history.
    pub fn interrupt_turn(&mut self) {
        self.interrupt_turn_keeping(&std::collections::HashSet::new());
    }

    /// Background children a user interrupt leaves running: the ones an
    /// earlier turn handed off and that have not reported back yet. Esc stops
    /// the turn in front of the user, not work they sent to the background.
    fn detached_running(&self) -> std::collections::HashSet<u64> {
        let pending = self.pending_background.lock().unwrap().clone();
        self.detached
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|id| {
                pending.contains(id) && self.background.status(*id).is_ok_and(|s| !s.settled)
            })
            .collect()
    }

    fn interrupt_turn_keeping(&mut self, keep: &std::collections::HashSet<u64>) {
        self.active_goal = None;
        self.goal_reviewer = None;
        self.provider.forget_session(&self.transport_session);
        if keep.is_empty() {
            self.background.cancel_all();
        } else {
            for id in self.background.all_ids() {
                if !keep.contains(&id) {
                    let _ = self.background.cancel(id);
                }
            }
        }
        self.ctx.processes.cancel_all_now();
        // Keep aborted handles owned until an async boundary joins cleanup.
        // Replacing this registry would detach cancellation from settlement.
        let mut pending: Vec<Arc<str>> = Vec::new();
        for turn in self.session.turns() {
            for block in turn.blocks() {
                match block {
                    Block::ToolCall { id, .. } => pending.push(Arc::clone(id)),
                    Block::ToolResult { call_id, .. } => pending.retain(|id| id != call_id),
                    _ => {}
                }
            }
        }
        if !pending.is_empty() {
            let outcomes: Vec<_> = pending.into_iter().map(|id| ToolOutcome::error(id,
                "Interrupted by user before result was recorded. Work may have partly executed; inspect current state before retrying.")).collect();
            self.record_tool_outcomes(&outcomes);
        }
        self.preserve_pending_steering();
        // Rebuilt from config, not `default()`: a loop that re-arms itself with
        // different limits than the session started with is a silent mode change.
        self.state = AgentLoop::new(self.loop_limits());
    }

    /// Stop the current turn and await owned work before acknowledging a user
    /// interruption or replacing this session at an async frontend boundary.
    pub(super) fn cleanup_fence(&self) -> Result<(), String> {
        self.ctx.processes.cleanup_result()?;
        self.background.cleanup_result()
    }
    fn require_settled_cleanup(&self) -> Result<(), String> {
        self.ctx.processes.settled_result()?;
        self.background.settled_result()
    }
    pub async fn interrupt_and_settle(&mut self) -> Result<(), String> {
        self.settle_interrupt(std::collections::HashSet::new())
            .await
    }

    /// A user interrupt (Esc, interjection): like [`Self::interrupt_and_settle`]
    /// but background children handed off by an earlier turn keep running.
    pub async fn interrupt_keeping_background(&mut self) -> Result<(), String> {
        let keep = self.detached_running();
        self.settle_interrupt(keep).await
    }

    async fn settle_interrupt(
        &mut self,
        keep: std::collections::HashSet<u64>,
    ) -> Result<(), String> {
        self.interrupt_turn_keeping(&keep);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut errors = Vec::new();
        if let Err(error) = self.ctx.processes.cancel_all().await.result() {
            errors.push(error);
        }
        for id in self.background.all_ids() {
            if keep.contains(&id) {
                continue;
            }
            loop {
                if let Ok(snapshot) = self.background.status(id)
                    && snapshot.settled
                {
                    if let Err(error) = snapshot.cleanup.result() {
                        errors.push(format!("child {id}: {error}"));
                    }
                    break;
                }
                let now = tokio::time::Instant::now();
                if now >= deadline {
                    let error = format!("cleanup_unverified: child {id} settlement deadline");
                    self.background.mark_cleanup_unverified(id, &error);
                    errors.push(error);
                    break;
                }
                match self.background.wait(id, deadline - now).await {
                    Ok(snapshot) if snapshot.settled => {
                        if let Err(error) = snapshot.cleanup.result() {
                            errors.push(format!("child {id}: {error}"));
                        }
                        break;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        errors.push(format!("cleanup_unverified: child {id}: {error}"));
                        break;
                    }
                }
            }
        }
        if let Err(error) = self.cleanup_fence() {
            errors.push(error);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.into_iter().take(32).collect::<Vec<_>>().join("; "))
        }
    }

    /// A failed settlement cannot start the next interjection or discard its goal.
    pub async fn interrupt_for_interjection(&mut self) -> Result<Option<String>, String> {
        let goal = self.active_goal.clone();
        match self.interrupt_keeping_background().await {
            Ok(()) => Ok(goal),
            Err(error) => {
                self.active_goal = goal;
                Err(error)
            }
        }
    }

    fn record_steering_inputs(&mut self, inputs: &[String]) {
        for input in inputs {
            let marker = serde_json::json!({"_modu_steering_copy":true,"_modu_origin":self.native_origin(),"text":input});
            self.push_turn(Turn::new(
                Role::User,
                vec![
                    Block::Text(input.clone().into()),
                    Block::NativeResponse(marker.to_string().into()),
                ],
                modu_core::estimate_tokens(input),
            ));
        }
    }

    fn preserve_pending_steering(&mut self) {
        let inputs = self
            .steering_journal
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default();
        for (_, input) in inputs {
            let tokens = modu_core::estimate_tokens(&input);
            self.push_turn(Turn::new(
                Role::User,
                vec![Block::Text(input.into())],
                tokens,
            ));
        }
    }

    /// Deliver child lifecycle/text immediately, bypassing ordered tool-result buffers.
    pub fn set_progress_reporter(&mut self, reporter: ProgressReporter) {
        self.progress_reporter = Some(reporter);
    }

    /// Report the backend phase independently from transcript text. Frontends
    /// use this to render a truthful activity label even when the model emits
    /// Markdown quotes, tables, or other text that resembles UI markers.
    pub fn set_activity_reporter(&mut self, reporter: ActivityReporter) {
        self.activity_reporter = Some(reporter);
    }

    /// Structured tool lifecycle (see [`ToolEvent`]).
    pub fn set_tool_reporter(&mut self, reporter: ToolReporter) {
        self.tool_reporter = Some(reporter);
    }

    /// Load `~/.modu/mcp.json` and the project's `.mcp.json` and start
    /// connecting. Call after the approver and questioner are set: servers
    /// reach the user through them (sampling, elicitation).
    pub fn enable_mcp(&mut self) -> Arc<crate::mcp::McpManager> {
        let manager = crate::mcp::McpManager::load(self.ctx.cwd.clone(), self.mcp_hooks());
        manager.start();
        self.mcp = Some(Arc::clone(&manager));
        manager
    }

    /// Attach an existing daemon-shared MCP manager to avoid spawning duplicate
    /// stdio MCP server subprocesses across concurrent sessions in the same workspace.
    pub fn attach_mcp(&mut self, manager: Arc<crate::mcp::McpManager>) {
        self.mcp = Some(manager);
    }

    /// Use servers handed over by the client (ACP `session/new`).
    pub fn enable_mcp_servers(
        &mut self,
        servers: Vec<crate::mcp::config::ServerConfig>,
    ) -> Arc<crate::mcp::McpManager> {
        let manager =
            crate::mcp::McpManager::with_servers(self.ctx.cwd.clone(), self.mcp_hooks(), servers);
        manager.start();
        self.mcp = Some(Arc::clone(&manager));
        manager
    }

    pub fn mcp(&self) -> Option<Arc<crate::mcp::McpManager>> {
        self.mcp.clone()
    }

    fn mcp_hooks(&self) -> crate::mcp::Hooks {
        crate::mcp::Hooks {
            approver: Arc::clone(&self.approver),
            questioner: Arc::clone(&self.questioner),
            sampler: Some(Arc::new(ModelSampler {
                provider: self.provider.clone(),
                model: self.config.model.clone(),
                protocol: self.config.protocol,
                base_url: self.config.base_url.clone(),
            })),
            permissions: self.ctx.permissions.clone(),
        }
    }

    /// MCP for this agent: only full-profile agents get it. Job profiles are
    /// the production batch contract and read-only children must stay so.
    fn mcp_active(&self) -> Option<&Arc<crate::mcp::McpManager>> {
        self.mcp
            .as_ref()
            .filter(|_| matches!(self.profile, ToolProfile::Full))
    }

    /// Built-in tools plus whatever MCP servers are connected right now.
    fn tool_specs(&self) -> Vec<modu_core::prompt::ToolSpec> {
        let mut specs = self.tools.specs().to_vec();
        if self.mcp_active().is_some() {
            specs.extend(self.mcp_view().0);
        }
        if let Some(filter) = &self.tool_filter {
            specs.retain(|spec| filter.allows(&spec.name));
        }
        specs
    }

    /// The MCP tools and server instructions this turn uses: `(tools,
    /// instructions)`, frozen at the start of the user turn.
    ///
    /// Live MCP state changes whenever a server connects or reports
    /// `tools/list_changed`. Read live, a server connecting mid-turn changed
    /// the tool table, the deferred-tool hint and the system prompt between
    /// two rounds of one turn — the whole cached prefix, gone. Frozen per
    /// turn, and with new tools appended after the ones already shown, the
    /// prefix only changes at a turn boundary and only when the set did.
    fn mcp_view(&self) -> (Vec<modu_core::prompt::ToolSpec>, String) {
        if let Some(view) = self.mcp_view.lock().unwrap().as_ref() {
            return view.clone();
        }
        self.refresh_mcp_view();
        self.mcp_view.lock().unwrap().clone().unwrap_or_default()
    }

    fn refresh_mcp_view(&self) {
        let Some(mcp) = self.mcp_active() else {
            return;
        };
        let live = mcp.specs();
        let instructions = mcp.instructions();
        let mut slot = self.mcp_view.lock().unwrap();
        let mut tools: Vec<modu_core::prompt::ToolSpec> = Vec::with_capacity(live.len());
        if let Some((previous, _)) = slot.as_ref() {
            // Keep the order already sent; drop what disappeared.
            for old in previous {
                if let Some(now) = live.iter().find(|t| t.name == old.name) {
                    tools.push(now.clone());
                }
            }
        }
        for spec in live {
            if !tools.iter().any(|t| t.name == spec.name) {
                tools.push(spec);
            }
        }
        *slot = Some((tools, instructions));
    }

    /// Sub-agent types this session can launch.
    pub fn agent_defs(&self) -> Arc<crate::agent_defs::AgentDefs> {
        Arc::clone(&self.agent_defs)
    }

    /// Handles the session layer uses to stop one sub-agent mid-turn.
    pub fn subagent_cancels(&self) -> SubagentCancels {
        Arc::clone(&self.subagent_cancels)
    }

    /// Structured sub-agent events for protocol frontends. Without one,
    /// sub-agent progress is written as legacy text markers.
    pub fn set_subagent_reporter(&mut self, reporter: SubagentReporter) {
        self.subagent_reporter = Some(reporter);
    }

    /// `/mcp__server__prompt args` → the prompt's text.
    async fn expand_mcp_prompt(&self, text: &str) -> Result<Option<String>, AgentError> {
        let Some(mcp) = self.mcp_active() else {
            return Ok(None);
        };
        match mcp.expand_prompt(text).await {
            None => Ok(None),
            Some(Ok(expanded)) => Ok(Some(expanded)),
            Some(Err(e)) => Err(AgentError::Refused(e)),
        }
    }

    /// Announce a call right where its `⚙ headline` text goes out, so the event
    /// and the text stay in the same order on the wire.
    fn report_tool_started(&self, call: &ToolCall) {
        if let Some(reporter) = &self.tool_reporter {
            reporter(ToolEvent::Started {
                call_id: call.id.to_string(),
                name: call.name.to_string(),
                headline: tool_headline(call),
            });
        }
    }

    fn report_activity(&self, state: ActivityState) {
        self.report_agent_activity();
        if let Some(reporter) = &self.activity_reporter {
            reporter(state);
        }
    }

    fn report_progress(&self, text: &str, fallback: &mut String) {
        self.report_agent_activity();
        if let Some(reporter) = &self.progress_reporter {
            reporter(text);
        } else {
            fallback.push_str(text);
        }
    }

    pub fn set_questioner(&mut self, questioner: Arc<dyn crate::question::Questioner>) {
        self.questioner = questioner;
    }

    /// This session's loop limits. `None` rounds = no cap, for this agent and
    /// for every child it spawns (children clone the config).
    fn loop_limits(&self) -> LoopLimits {
        LoopLimits {
            max_iterations: self.config.max_rounds,
        }
    }

    pub fn permissions(&self) -> modu_core::Permissions {
        self.ctx.permissions.clone()
    }

    pub fn set_yolo(&self, enabled: bool) {
        self.ctx.permissions.set_yolo(enabled);
    }

    pub fn is_yolo(&self) -> bool {
        self.ctx.permissions.is_yolo()
    }

    pub fn new(config: Config, cwd: PathBuf) -> Result<Self, AgentError> {
        let client = Arc::new(config.build_client()?);
        Self::with_provider(config, cwd, client)
    }

    /// Build a session from any [`Provider`] impl. Tests and embedded callers take this path.
    ///
    pub fn with_provider(
        config: Config,
        cwd: PathBuf,
        provider: Arc<dyn Provider>,
    ) -> Result<Self, AgentError> {
        Self::with_profile_and_provider(config, cwd, provider, ToolProfile::Full)
    }

    /// Build a session from an already-existing shared client.
    ///
    /// The modu should build one client at startup and reuse it for every session —
    /// the pool and TLS sessions then exist only once.
    pub fn with_client(
        config: Config,
        cwd: PathBuf,
        client: Arc<Client>,
    ) -> Result<Self, AgentError> {
        Self::with_provider(config, cwd, client)
    }

    /// Same as [`Self::with_client`], but with a limited tool set.
    ///
    /// The tool set is frozen at session build and into the system prompt — both must agree,
    /// or the model is told it can do things it actually cannot.
    pub fn with_profile(
        config: Config,
        cwd: PathBuf,
        client: Arc<Client>,
        profile: ToolProfile,
    ) -> Result<Self, AgentError> {
        Self::with_profile_and_provider(config, cwd, client, profile)
    }

    /// Same as [`Self::with_profile`], but accepts any provider impl.
    pub fn with_profile_and_provider(
        config: Config,
        cwd: PathBuf,
        provider: Arc<dyn Provider>,
        profile: ToolProfile,
    ) -> Result<Self, AgentError> {
        // The tool table is frozen for the session — every request in the same session must emit byte-identical tool definitions
        let mut tools = ToolRegistry::new();
        for t in profile.allowed() {
            tools.register(t.spec());
        }

        tools.register(crate::question::tool_spec());

        // Sub-agent types are frozen with the tool table: the list is part of
        // the `Task` description, i.e. of the cache prefix. The job protocol
        // keeps its original `Task` definition byte for byte.
        let agent_defs = Arc::new(crate::agent_defs::AgentDefs::discover(&cwd));
        let hooks = Arc::new(if matches!(profile, ToolProfile::Full) {
            crate::hooks::Hooks::load()
        } else {
            crate::hooks::Hooks::default()
        });
        if matches!(profile, ToolProfile::Full)
            && let Some(task) = tools.get("Task").cloned()
        {
            tools.register(crate::agent_defs::task_spec(&task, &agent_defs));
        }

        // Skills and project instructions are read once at session start and frozen — they are part of
        // the system prompt; mutating them at runtime invalidates every cache after L0
        let skills = crate::skills::discover(&cwd);
        let project = crate::skills::load_project_instructions(&cwd);
        let system_prompt =
            build_system_prompt(&cwd, &skills, &project, profile, config.orchestrate);
        // Take it out first: `config` is moved into the struct below
        let max_subagents = config.max_subagents;
        let mut swarm = Swarm::new(SwarmLimits {
            max_total: max_subagents,
            ..SwarmLimits::default()
        });
        swarm.set_root_limit(config.root_subagents);
        // Interactive default: N children *running at once* per parent. The
        // production job protocol switches back to a lifetime count
        // (`set_subagent_quota_mode`), so its behaviour is unchanged.
        swarm.set_quota_mode(modu_core::QuotaMode::Concurrent);
        let max_rounds = config.max_rounds;

        Ok(Self {
            background: Default::default(),
            task_pool: Default::default(),
            child_cleanup: None,
            task_messages: Default::default(),
            tool_catalog: crate::tool_catalog::ToolCatalog::from_env(),
            pending_background: Default::default(),
            swarm_generation: Default::default(),
            swarm_epoch: 0,
            trace: crate::telemetry::Trace::from_env(),
            trace_job: None,
            trace_turn: Default::default(),
            transport_session: crate::persist::new_session_id().into(),
            steering_journal: Default::default(),
            mutation_seen: std::sync::atomic::AtomicBool::new(false),
            background_billing: Vec::new(),
            provider,
            session: Session::new(config.context_window)
                .with_policy(config.compaction)
                .with_cache_rates(config.cache_rates())
                .with_latency_compaction(config.compaction_latency),
            config,
            tools,
            ctx: build_tool_context(cwd),
            questioner: Arc::new(crate::question::CancelAll),
            agent_tag: None,
            lane: modu_provider::RequestLane::Foreground,
            native_cache: Default::default(),
            last_compaction: None,
            goal_reviewer: None,
            mcp_view: Mutex::new(None),
            prepended_gate: Mutex::new(None),
            subagent_reporter: None,
            subagent_cancels: Default::default(),
            background_handoff: false,
            detached: Default::default(),
            persist_children: false,
            children_root: None,
            restored_subagents: Vec::new(),
            agent_defs,
            tool_filter: None,
            hooks,
            progress_reporter: None,
            activity_reporter: None,
            tool_reporter: None,
            mcp: None,
            code_shift_bus: Arc::new(Mutex::new(Vec::new())),
            code_shift_cursor: std::sync::atomic::AtomicU64::new(0),
            child_progress: Arc::new(Mutex::new(std::collections::HashMap::new())),
            state: AgentLoop::new(LoopLimits {
                max_iterations: max_rounds,
            }),
            system_prompt,
            swarm: Arc::new(Mutex::new(swarm)),
            swarm_id: None,
            // Forgetting to wire a channel should mean "capability restricted", not unattended approval
            approver: Arc::new(DenyAll),
            log: None,
            job_audit: None,
            active_goal: None,
            skills,
            profile,
            plan: Mutex::new(None),
            plan_nudged: Mutex::new(None),
            todo_review_signature: Mutex::new(None),
            display_plan: Mutex::new(None),
            pending_completed_plan: Mutex::new(None),
            review_scope: Default::default(),
            directives: Default::default(),
            completion_candidate_rejected: std::sync::atomic::AtomicBool::new(false),
            calls_since_plan: std::sync::atomic::AtomicU32::new(0),
            user_turns_since_plan: std::sync::atomic::AtomicU32::new(0),
            subagent_usage: Arc::new(Mutex::new(Usage::default())),
            prefix_touched: Arc::new(Mutex::new(None)),
            cache_key: None,
            orchestrate_override: false,
            failover: None,
            failover_route_idx: None,
            failover_reporter: None,
        })
    }

    /// This session's tool-set band.
    pub fn tool_profile(&self) -> ToolProfile {
        self.profile
    }

    /// Set the approval channel. CLI wires stdin; the server wires a socket.
    pub fn set_approver(&mut self, approver: Arc<dyn Approver>) {
        self.approver = approver;
    }

    /// Enter unattended mode: out-of-bounds work is always denied, never asked.
    ///
    /// Program-driven channels like ACP have no human to ask. Declare it explicitly rather than
    /// relying on the default, because "who answers" must be written at the call site — otherwise
    /// someone later wires a channel onto ACP and an unseen prompt hangs the task until timeout.
    ///
    /// The denial reason goes back to the model, which can then keep working with in-workspace paths.
    pub fn set_unattended(&mut self) {
        self.approver = Arc::new(DenyAll);
    }

    /// Skills available in this session.
    pub fn skills(&self) -> &Skills {
        &self.skills
    }

    /// Currently active child-agent count.
    pub fn active_subagents(&self) -> usize {
        self.swarm.lock().map(|s| s.active_count()).unwrap_or(0)
    }

    /// Create a child agent under the same quota.
    ///
    /// A child shares the parent's model client, tool table, and system prompt — those are
    /// read-only, cloning `Arc`/`String` is cheap; session state is new.
    /// When `cwd` is `Some` the child works in another directory (worktree isolation),
    /// otherwise it shares the parent's. Note the **asymmetry of `ctx` vs `system_prompt`**:
    ///
    /// - `ctx` must follow — `Permissions::new(cwd)` is what fences writes into that directory.
    ///   Change directory without changing ctx and the permission root stays on the parent repo;
    ///   isolation is theatre.
    /// - `system_prompt` **does not change**. It names the parent repo's paths and project conventions;
    ///   swapping it would describe a workspace that does not exist, and it is part of the cache
    ///   prefix, so a different copy per child would invalidate prefix cache entirely.
    ///   The cost is the child's prompt still names the parent repo — so an isolation-mode
    ///   receipt must hand it the new path explicitly (see `run_subagent`).
    fn make_child(&self, task: &str, cwd: Option<PathBuf>) -> Result<Self, SwarmError> {
        self.make_child_inner(task, cwd, ChildKind::Metered)
    }

    /// A harness-internal helper child (the goal reviewer): same construction,
    /// but it spends no `Task` quota and never counts as a running sibling.
    fn make_internal_child(&self, task: &str) -> Result<Self, SwarmError> {
        self.make_child_inner(task, None, ChildKind::Unmetered)
    }

    /// Rebuild a child restored from disk under an id the caller already
    /// re-registered with the swarm (`Swarm::restore_member`).
    pub(super) fn make_restored_child(&self, id: AgentId) -> Result<Self, SwarmError> {
        self.make_child_inner("", None, ChildKind::Restored(id))
    }

    fn make_child_inner(
        &self,
        task: &str,
        cwd: Option<PathBuf>,
        kind: ChildKind,
    ) -> Result<Self, SwarmError> {
        if self
            .job_audit
            .as_ref()
            .is_some_and(|audit| audit.failure().is_some())
        {
            return Err(SwarmError::EvidenceUnavailable);
        }
        let id = {
            let mut swarm = self.swarm.lock().expect("swarm lock poisoned");
            if self
                .swarm_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                != self.swarm_epoch
            {
                return Err(SwarmError::NotFound(self.swarm_id.unwrap_or(AgentId(0))));
            }
            match kind {
                ChildKind::Metered => swarm.spawn(self.swarm_id, task)?,
                ChildKind::Unmetered => swarm.spawn_unmetered(self.swarm_id, task)?,
                ChildKind::Restored(id) => id,
            }
        };
        let job_audit = match &self.job_audit {
            Some(audit) => match audit.child(
                cwd.as_deref().unwrap_or(&self.ctx.cwd),
                &self.config.model,
                self.config.protocol.as_str(),
                id.0,
            ) {
                Ok(child) => Some(child),
                Err(_) => {
                    let _ = self.swarm.lock().unwrap().finish(id, MemberState::Failed);
                    return Err(SwarmError::EvidenceUnavailable);
                }
            },
            None => None,
        };
        Ok(Self {
            background: Default::default(),
            task_pool: Default::default(),
            child_cleanup: None,
            task_messages: Default::default(),
            tool_catalog: crate::tool_catalog::ToolCatalog::from_env(),
            pending_background: Default::default(),
            swarm_generation: self.swarm_generation.clone(),
            swarm_epoch: self.swarm_epoch,
            trace: self.trace.clone(),
            trace_job: None,
            trace_turn: Default::default(),
            transport_session: crate::persist::new_session_id().into(),
            steering_journal: Default::default(),
            mutation_seen: std::sync::atomic::AtomicBool::new(false),
            background_billing: self.background_billing.clone(),
            provider: Arc::clone(&self.provider),
            config: self.config.clone(),
            tools: self.tools.clone(),
            // An isolated task changes working directory, so the context is rebuilt here — but rebuild
            // must only swap what **follows the directory** (cwd, sandbox, permission root). Session-level
            // state such as the snapshot store must be inherited, or isolated writes **silently** have no snapshot
            ctx: match cwd {
                Some(p) => build_tool_context(p).inherit_session_state_from(&self.ctx),
                None => {
                    let mut ctx = self.ctx.clone();
                    ctx.processes = Default::default();
                    ctx.seen = self
                        .ctx
                        .seen
                        .as_ref()
                        .map(|_| Arc::new(modu_tools::seen::Seen::new()));
                    ctx
                }
            },
            // Child and parent talk to the same endpoint, so rates must match —
            // otherwise two places in one session compact against two different ledgers
            session: Session::new(self.config.context_window)
                .with_policy(self.config.compaction)
                .with_cache_rates(self.config.cache_rates())
                .with_latency_compaction(self.config.compaction_latency),
            // A child inherits the parent's limits, so "no cap" reaches sub-agents too.
            state: AgentLoop::new(LoopLimits {
                max_iterations: self.config.max_rounds,
            }),
            system_prompt: self.system_prompt.clone(),
            swarm: Arc::clone(&self.swarm),
            swarm_id: Some(id),
            // The child uses the same approval channel: out-of-bounds work still asks the user,
            // rather than defaulting to allow because "the user cannot see the child"
            approver: Arc::clone(&self.approver),
            questioner: Arc::clone(&self.questioner),
            // Filled in by the launcher, which knows the topic and type.
            agent_tag: None,
            // Inherited: a foreground child is on its parent's critical path,
            // and anything a background child spawns is background too.
            lane: self.lane,
            native_cache: Default::default(),
            last_compaction: None,
            goal_reviewer: None,
            // A child freezes its own view when its first turn begins.
            mcp_view: Mutex::new(None),
            prepended_gate: Mutex::new(None),
            // Internal unmetered children (such as the `/goal` reviewer) are not
            // user-visible subagents and never emit Started/Finished lifecycle
            // events — inheriting `subagent_reporter` caused their `Usage` ticks
            // to conjure phantom `● agent #1` entries stuck forever in the TUI.
            subagent_reporter: if matches!(kind, ChildKind::Unmetered) {
                None
            } else {
                self.subagent_reporter.clone()
            },
            subagent_cancels: Arc::clone(&self.subagent_cancels),
            background_handoff: false,
            detached: Default::default(),
            persist_children: false,
            children_root: self.children_root(),
            restored_subagents: Vec::new(),
            agent_defs: Arc::clone(&self.agent_defs),
            // A child starts unfiltered; the launcher applies its definition.
            tool_filter: None,
            hooks: Arc::clone(&self.hooks),
            progress_reporter: if matches!(kind, ChildKind::Unmetered) {
                None
            } else {
                self.progress_reporter.clone()
            },
            activity_reporter: self.activity_reporter.clone(),
            // Not inherited: the frontend draws the parent's calls; a child's
            // calls belong to its own report, not to the parent transcript.
            tool_reporter: None,
            // Children use the same servers (their profile still decides
            // whether MCP tools are offered to them).
            mcp: self.mcp.clone(),
            code_shift_bus: Arc::clone(&self.code_shift_bus),
            code_shift_cursor: std::sync::atomic::AtomicU64::new(
                self.code_shift_bus
                    .lock()
                    .ok()
                    .and_then(|b| b.last().map(|(seq, _, _)| *seq))
                    .unwrap_or(0),
            ),
            child_progress: Arc::clone(&self.child_progress),
            // The child does not persist on its own: its turns come back as tool results to the parent,
            // which already records them. Each recording a copy would write the same content twice
            log: None,
            job_audit,
            active_goal: None,
            skills: self.skills.clone(),
            profile: self.profile,
            // The child has its own plan: it owns one piece of work; the parent's progress means nothing to it
            plan: Mutex::new(None),
            plan_nudged: Mutex::new(None),
            todo_review_signature: Mutex::new(None),
            display_plan: Mutex::new(None),
            pending_completed_plan: Mutex::new(None),
            review_scope: Default::default(),
            directives: Default::default(),
            completion_candidate_rejected: std::sync::atomic::AtomicBool::new(false),
            // 同理：子代理自己也有一份"多久没更新计划"，它有自己的计划要维护
            calls_since_plan: std::sync::atomic::AtomicU32::new(0),
            user_turns_since_plan: std::sync::atomic::AtomicU32::new(0),
            // Likewise, the child's own descendant cost is collected by it and handed to the parent
            subagent_usage: Arc::new(Mutex::new(Usage::default())),
            // But "when the shared prefix was last used" must be **the same object as the parent**:
            // the child's requests touch that prefix, and the parent judges whether it is still alive from that
            prefix_touched: Arc::clone(&self.prefix_touched),
            // Child and parent share one routing key: they share one prefix, so sticking to one
            // machine is the only way a hit is possible. Minting one each would scatter the fan-out
            // across machines and every lane would start from a cold cache
            cache_key: self.cache_key.clone(),
            // The child was handed an already-split piece of work; it must not wrap another orchestration layer
            orchestrate_override: false,
            failover: self.failover.clone(),
            failover_route_idx: self.failover_route_idx,
            failover_reporter: self.failover_reporter.clone(),
        })
    }

    /// swarm 的句柄：**不经过 agent 自己的锁**就能改配额。
    ///
    /// 为什么需要它：一个回合进行中，agent 的锁被那个回合整段持有，`try_lock` 必然失败。
    /// 而配额是"下一句话就按新数来"的设置——用户正是在跑着的时候才想调它。swarm 内部的
    /// 临界区都是短操作（spawn / kill / 查询），单独拿它的锁不会等一整个回合。
    pub fn swarm(&self) -> Arc<Mutex<Swarm>> {
        Arc::clone(&self.swarm)
    }

    /// 当前的子代理配额（每父代理累计派发数、嵌套深度）。
    pub fn swarm_limits(&self) -> SwarmLimits {
        self.swarm.lock().map(|s| s.limits()).unwrap_or_default()
    }

    /// How the per-parent sub-agent quota is counted. Interactive sessions use
    /// `Concurrent`; the production job protocol sets `Lifetime`.
    pub fn set_subagent_quota_mode(&self, mode: modu_core::QuotaMode) {
        if let Ok(mut swarm) = self.swarm.lock() {
            swarm.set_quota_mode(mode);
        }
    }

    /// 宿主入口的分支并发限制；所有后代共享同一个 swarm。
    pub fn set_subagent_parent_limit(&self, limit: usize) {
        if let Ok(mut swarm) = self.swarm.lock() {
            swarm.set_parent_limit(limit);
        }
    }

    /// 改配额。`None` 表示这一项不动；返回改完之后真正生效的值。
    ///
    /// 返回的是**改完之后**从 swarm 读回来的，不是把入参原样传出去：上限的钳制、
    /// 默认值都在 `SwarmLimits` 那一层，客户端显示的数必须是这里读出来的那个。
    pub fn set_swarm_limits(
        &self,
        max_concurrent: Option<usize>,
        max_total: Option<usize>,
        max_depth: Option<u32>,
    ) -> SwarmLimits {
        let Ok(mut swarm) = self.swarm.lock() else {
            return SwarmLimits::default();
        };
        let mut limits = swarm.limits();
        if let Some(n) = max_concurrent {
            // 每父代理至少可派一个；禁用子代理用最大深度 0。
            limits.max_concurrent = n.max(1);
        }
        if let Some(t) = max_total {
            limits.max_total = t.max(1);
        }
        if let Some(d) = max_depth {
            limits.max_depth = d;
        }
        swarm.set_limits(limits)
    }

    /// 某个子代理在 swarm 树里的位置：`(层级, 父)`。查不到就当主会话直接派的。
    ///
    /// 两个值都在 swarm 上记着（`spawn` 时算出来的），这里只是读出来——让调用方
    /// 各自记一份的话，两处迟早会不一致。**一次取两个**也是这个道理：分两次查，
    /// 中间就可能读到两个成员记录上的字段。
    fn child_position(&self, id: AgentId) -> (u32, Option<AgentId>) {
        self.swarm
            .lock()
            .ok()
            .and_then(|s| s.get(id).map(|m| (m.depth, m.parent)))
            .unwrap_or((1, None))
    }

    /// Turn orchestration on/off at runtime. Does not change the system prompt.
    pub fn set_orchestrate(&mut self, on: bool) {
        self.orchestrate_override = on;
    }

    /// How hard this session asks the model to think.
    pub fn effort(&self) -> modu_core::Effort {
        self.config.effort
    }

    /// Change the effort from here on.
    ///
    /// Writes straight to `config`, which [`Self::build_request`] re-reads every
    /// round — so the next request carries it and nothing else needs to know.
    /// It is **not** baked into the system prompt (it is a request field, not
    /// prompt text), so this does not invalidate the cached prefix the way a
    /// prompt edit would.
    ///
    /// Takes effect from the next round: a turn already running keeps whatever
    /// it started with for the rounds it has left, because the callers that
    /// drive a turn snapshot nothing.
    pub fn set_effort(&mut self, effort: modu_core::Effort) {
        self.config.effort = effort;
    }

    /// 换掉自动压缩的上下文上限（`/autocompact 500K`）。
    ///
    /// 两处一起改：活着的会话立刻用新阈值（下一次判据就生效），`config` 里也记一份，
    /// 因为 `--continue`、换模型、`/new` 都会拿 `config.compaction` **重建** Session——
    /// 只改会话就等着下一次重建把它悄悄还原成默认值。
    pub fn set_auto_compact(&mut self, limit: modu_protocol::AutoCompactLimit) {
        let soft = match limit {
            modu_protocol::AutoCompactLimit::Off => modu_core::SoftLimit::Off,
            modu_protocol::AutoCompactLimit::Auto => modu_core::SoftLimit::Auto,
            // 0 是"没给数"而不是"一个都不许用"：按关处理，免得把压缩锁死在一轮都压不动。
            modu_protocol::AutoCompactLimit::Tokens(0) => modu_core::SoftLimit::Off,
            modu_protocol::AutoCompactLimit::Tokens(n) => modu_core::SoftLimit::Tokens(n),
        };
        self.config.compaction.soft_limit = soft;
        self.session.set_soft_limit(soft);
    }

    /// Whether orchestration guidance was frozen into the system prompt at session start.
    pub fn orchestrate_in_system(&self) -> bool {
        self.config.orchestrate
    }

    /// Runtime orchestration switch.
    pub fn orchestrate_override(&self) -> bool {
        self.orchestrate_override
    }

    fn wrap_user_text(&self, text: &str) -> String {
        let text = if modu_core::should_inject_turn_hint(
            text,
            self.config.orchestrate,
            self.orchestrate_override,
        ) {
            format!("{ORCHESTRATE_REMINDER}\n\n{text}")
        } else {
            text.to_string()
        };
        // Requested deliverables ride in the message that asked for them, so
        // they are stored once and every later request repeats the same bytes.
        // (They used to be appended to the system prompt while this message
        // was the latest, which changed the system prompt on and off and sent
        // the whole history uncached each time it did.)
        let outputs = requested_root_artifacts(&text);
        if outputs.is_empty() {
            text
        } else {
            format!("{text}\n\n{}", output_paths_note(&outputs))
        }
    }

    /// Record actual pre-model tool work with the same identity as model-called tools.
    fn prefetch_tool_span(&self, call: &ToolCall) -> Option<crate::telemetry::Span> {
        let trace = self.trace.as_ref()?;
        let parent = self.swarm_id.and_then(|id| {
            self.swarm
                .lock()
                .ok()?
                .get(id)
                .map(|record| record.parent.map_or(0, |parent| parent.0))
        });
        let mut span = trace.tool_request(
            self.swarm_id.map_or(0, |id| id.0),
            parent,
            &call.name,
            &call.arguments,
            &self.ctx.cwd,
        );
        span.prefetch();
        self.trace_context(&mut span);
        Some(span)
    }

    /// Read small files explicitly named by a fresh user request before the
    /// first model round. Keep the bytes in a real tool-result turn: source
    /// content must not inherit the instruction priority of the user message.
    async fn prefetch_named_files(&mut self, text: &str) {
        // An explicitly prepended action must be the model's first tool call.
        // A host prefetch would satisfy the read but obscure the requested order.
        if prefetch::prepended_first_tool(text).is_some() {
            return;
        }
        if self.tools.get("ReadMany").is_none() {
            return;
        }
        let first_session_turn = self.session.turns().count() == 1;
        let mut paths = prefetch::selected_initial_readmany_paths(text, &self.ctx.cwd);
        // On a follow-up, historical reads may already be in context. A
        // prescribed first ReadMany still runs; for a named repair, only read
        // files whose current contents this agent has not observed. Broad
        // path discovery remains limited to the first session turn.
        if !first_session_turn && paths.is_empty() {
            let Some(seen) = &self.ctx.seen else {
                return;
            };
            paths = prefetch::selected_followup_fix_paths(text, &self.ctx.cwd);
            paths.retain(|path| !seen.is_current(&self.ctx.cwd.join(path)));
            if paths.is_empty() {
                return;
            }
        }
        if paths.is_empty() {
            paths = prefetch::selected_paths(text, &self.ctx.cwd);
        }
        let audit_path = if paths.is_empty() && self.tools.get("Glob").is_some() {
            prefetch::selected_audit_path(text, &self.ctx.cwd)
        } else {
            None
        };
        if let Some(path) = &audit_path {
            paths.push(path.clone());
        }
        if paths.is_empty() {
            paths = prefetch::selected_single_fix_paths(text, &self.ctx.cwd);
        }
        if paths.is_empty() {
            return;
        }
        let initial_args = serde_json::json!({
            "files": paths.iter().map(|path| serde_json::json!({"path": path})).collect::<Vec<_>>()
        })
        .to_string();
        if !modu_tools::check_call("ReadMany", &initial_args, &self.ctx).is_allowed() {
            return;
        }
        let glob_args = serde_json::json!({"pattern": "**/*", "max_results": 64}).to_string();
        if audit_path.is_some()
            && !modu_tools::check_call("Glob", &glob_args, &self.ctx).is_allowed()
        {
            return;
        }
        // Only put a successful read into history. The probe context avoids
        // recording Seen stamps for any partial read that never reached the model.
        let mut probe_ctx = self.ctx.clone();
        probe_ctx.seen = None;
        let glob = if audit_path.is_some() {
            probe_ctx.timeout = probe_ctx.timeout.min(std::time::Duration::from_millis(750));
            let glob_call = ToolCall {
                id: format!(
                    "modu-discovery-prefetch-{}",
                    self.trace_turn.load(std::sync::atomic::Ordering::Relaxed)
                )
                .into(),
                name: "Glob".into(),
                arguments: glob_args.into(),
            };
            let span = self.prefetch_tool_span(&glob_call);
            let outcome = self
                .with_tool_audit(&glob_call, Builtin::Glob.execute(&glob_call, &probe_ctx))
                .await;
            if let Some(span) = span {
                span.finish(if outcome.is_error {
                    crate::telemetry::Outcome::Error
                } else {
                    crate::telemetry::Outcome::Success
                });
            }
            if outcome.is_error {
                return;
            }
            Some((glob_call, outcome))
        } else {
            None
        };
        if prefetch::audit_batch_allowed(text)
            && let (Some(named_path), Some((_, inventory))) = (audit_path.as_deref(), glob.as_ref())
            && let Some(all_paths) = prefetch::bounded_audit_paths(
                &inventory.content,
                named_path,
                &self.ctx.cwd,
                |path| self.ctx.permissions.check_read(path).is_allowed(),
            )
        {
            let batch_args = serde_json::json!({
                "files": all_paths.iter().map(|path| serde_json::json!({"path": path})).collect::<Vec<_>>()
            })
            .to_string();
            if modu_tools::check_call("ReadMany", &batch_args, &self.ctx).is_allowed() {
                paths = all_paths;
            }
        }
        let args = serde_json::json!({
            "files": paths.iter().map(|path| serde_json::json!({"path": path})).collect::<Vec<_>>()
        })
        .to_string();
        let call = ToolCall {
            id: format!(
                "modu-prefetch-{}",
                self.trace_turn.load(std::sync::atomic::Ordering::Relaxed)
            )
            .into(),
            name: "ReadMany".into(),
            arguments: args.into(),
        };
        let span = self.prefetch_tool_span(&call);
        let outcome = self
            .with_tool_audit(&call, Builtin::ReadMany.execute(&call, &probe_ctx))
            .await;
        if let Some(span) = span {
            span.finish(if outcome.is_error {
                crate::telemetry::Outcome::Error
            } else {
                crate::telemetry::Outcome::Success
            });
        }
        if outcome.is_error {
            return;
        }
        if let Some((glob_call, glob_outcome)) = glob {
            self.record_assistant("", "", &[glob_call, call]);
            self.record_tool_outcomes(&[glob_outcome, outcome]);
        } else {
            self.record_assistant("", "", &[call]);
            self.record_tool_outcomes(&[outcome]);
        }
        if let Some(seen) = &self.ctx.seen {
            for path in paths {
                seen.note(&self.ctx.cwd.join(path));
            }
        }
    }

    /// Release the slot a child agent occupies.
    #[cfg(test)]
    fn release_child(&self, id: AgentId, state: MemberState) {
        if let Ok(mut swarm) = self.swarm.lock() {
            if self
                .swarm_generation
                .load(std::sync::atomic::Ordering::SeqCst)
                != self.swarm_epoch
            {
                return;
            }
            let _ = swarm.finish(id, state);
            // The slot table's size must be decided by **current concurrency**. Finished records are only
            // useful to the UI, and a 7×24 session would pile them up to `max_total`. Quota is
            // `spawned_total`; reclaiming memory does not give quota back.
            swarm.forget_finished();
        }
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Switch endpoint / credentials without dropping session history.
    ///
    /// 三样跟着一起换，少一样就是"屏幕上换了、实际没换"：
    /// · provider —— 请求发到新家；
    /// · cache rates —— 缓存计价按新协议的规矩（anthropic 有可写断点，openai 系没有）；
    /// · **上下文窗口** —— 压缩判据读的是它。不换的话，从 670k 的端点切到 200k 的端点
    ///   之后，界面按新窗口画水线、压缩却还按旧窗口算，一路撑到溢出。
    /// Switch to `config`, keeping the client when the endpoint and its
    /// credentials are unchanged (a different model id on the same server):
    /// the connection pool stays shared with the rest of the session.
    pub(crate) fn retarget(&mut self, config: Config) -> Result<(), AgentError> {
        let same_endpoint = config.base_url == self.config.base_url
            && config.api_key == self.config.api_key
            && config.protocol == self.config.protocol
            && config.auth_mode() == self.config.auth_mode();
        if !same_endpoint {
            return self.apply_endpoint(config);
        }
        self.provider.forget_session(&self.transport_session);
        self.preserve_pending_steering();
        self.transport_session = crate::persist::new_session_id().into();
        self.steering_journal = Default::default();
        self.session.set_cache_rates(config.cache_rates());
        self.session.set_window(config.context_window);
        self.log_event(
            "model_switched",
            serde_json::json!({
                "from_model": self.config.model,
                "to_model": config.model,
                "protocol": config.protocol.as_str(),
                "context_window": config.context_window,
            }),
        );
        self.failover = None;
        self.failover_route_idx = None;
        self.config = config;
        Ok(())
    }

    pub fn apply_endpoint(&mut self, config: Config) -> Result<(), AgentError> {
        self.failover = None;
        self.failover_route_idx = None;
        self.apply_endpoint_raw(config)
    }

    fn apply_endpoint_raw(&mut self, config: Config) -> Result<(), AgentError> {
        let client = Arc::new(config.build_client()?);
        self.swap_endpoint(config, client, None);
        Ok(())
    }

    fn swap_endpoint(
        &mut self,
        config: Config,
        provider: Arc<dyn Provider>,
        failover_notice: Option<(&str, &str, &str, &str)>,
    ) {
        self.provider.forget_session(&self.transport_session);
        self.preserve_pending_steering();
        self.transport_session = crate::persist::new_session_id().into();
        self.steering_journal = Default::default();
        let rates_or_protocol_changed = self.config.protocol != config.protocol
            || self.config.cache_rates() != config.cache_rates()
            || self.config.base_url != config.base_url;
        self.provider = provider;
        self.session.set_cache_rates(config.cache_rates());
        if rates_or_protocol_changed {
            self.session.reset_cache_telemetry();
        }
        self.cache_key = config
            .allows_cache_routing_key()
            .then(|| self.transport_session.clone());
        self.session
            .set_latency_compaction(config.compaction_latency);
        self.session.set_window(config.context_window);
        if let Some((group, from, to, reason)) = failover_notice {
            self.log_event(
                "subscription_failover",
                serde_json::json!({
                    "group": group,
                    "from": from,
                    "to": to,
                    "from_model": self.config.model,
                    "to_model": config.model,
                    "protocol": config.protocol.as_str(),
                    "context_window": config.context_window,
                    "reason": reason,
                }),
            );
            if let Some(reporter) = &self.failover_reporter {
                reporter(FailoverEvent {
                    group: group.to_string(),
                    from: from.to_string(),
                    to: to.to_string(),
                    model: config.model.clone(),
                    base_url: config.base_url.clone(),
                    context_window: config.context_window,
                    used_tokens: self.session.used_tokens(),
                    reason: reason.to_string(),
                });
            }
        } else {
            self.log_event(
                "model_switched",
                serde_json::json!({
                    "from_model": self.config.model,
                    "to_model": config.model,
                    "protocol": config.protocol.as_str(),
                    "context_window": config.context_window,
                }),
            );
        }
        self.config = config;
    }

    /// Attach a callback notified whenever automatic subscription failover switches routes.
    pub fn set_failover_reporter(&mut self, reporter: FailoverReporter) {
        self.failover_reporter = Some(reporter);
    }

    /// Active subscription failover router, if this session is running on a pool.
    pub fn failover_router(&self) -> Option<&crate::failover::FailoverRouter> {
        self.failover.as_deref()
    }

    pub fn failover_router_arc(&self) -> Option<Arc<crate::failover::FailoverRouter>> {
        self.failover.clone()
    }

    /// Activate a subscription failover pool without dropping conversation history.
    pub fn apply_failover_group(
        &mut self,
        router: Arc<crate::failover::FailoverRouter>,
    ) -> Result<(), AgentError> {
        let (idx, route) = router.current_route();
        let next_config = route.profile.apply_to(&self.config);
        let provider = router.build_provider(&next_config, idx)?;
        self.swap_endpoint(next_config, provider, None);
        self.failover = Some(router);
        self.failover_route_idx = Some(idx);
        Ok(())
    }

    /// Manually rotate to the next healthy route in the active pool, or reset cooldowns.
    pub fn rotate_failover_group(
        &mut self,
        reset_cooldowns: bool,
    ) -> Result<(String, crate::failover::ResolvedRoute), String> {
        let router = self.failover.clone().ok_or_else(|| {
            "no subscription pool is active — use `/pool use <name>` first".to_string()
        })?;
        if reset_cooldowns {
            router.reset_cooldowns();
            let (idx, route) = router.current_route();
            let next_config = route.profile.apply_to(&self.config);
            let provider = router
                .build_provider(&next_config, idx)
                .map_err(|e| format!("failed to build client for `{}`: {e}", route.label))?;
            self.swap_endpoint(next_config, provider, None);
            self.failover_route_idx = Some(idx);
            return Ok((router.group_name().to_string(), route));
        }
        let Some((_, from_label, to_idx, route)) = router.manual_rotate() else {
            return Err(format!(
                "pool `{}` has only one ready route — add another subscription to rotate",
                router.group_name()
            ));
        };
        let next_config = route.profile.apply_to(&self.config);
        let provider = router
            .build_provider(&next_config, to_idx)
            .map_err(|e| format!("failed to switch to `{}`: {e}", route.label))?;
        self.swap_endpoint(
            next_config,
            provider,
            Some((
                router.group_name(),
                &from_label,
                &route.label,
                "manual rotate",
            )),
        );
        self.failover_route_idx = Some(to_idx);
        Ok((router.group_name().to_string(), route))
    }

    /// Sync this agent's endpoint with the shared pool if another agent (or
    /// cooldown recovery in `priority` mode) already moved the active route.
    fn sync_failover_route(&mut self) {
        let Some(router) = self.failover.clone() else {
            return;
        };
        let (idx, route) = router.current_route();
        if self.failover_route_idx == Some(idx) {
            return;
        }
        let next_config = route.profile.apply_to(&self.config);
        if let Ok(provider) = router.build_provider(&next_config, idx) {
            self.swap_endpoint(next_config, provider, None);
            self.failover_route_idx = Some(idx);
        }
    }

    fn mark_failover_success(&self) {
        if let (Some(router), Some(idx)) = (&self.failover, self.failover_route_idx) {
            router.mark_success(idx);
        }
    }

    fn try_failover(
        &mut self,
        error: &AgentError,
        tried: &mut std::collections::HashSet<usize>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> FailoverOutcome {
        let AgentError::Provider(cause) = error else {
            return FailoverOutcome::NotApplicable;
        };
        let Some(reason) = cause.failover_reason() else {
            return FailoverOutcome::NotApplicable;
        };
        let Some(router) = self.failover.clone() else {
            return FailoverOutcome::NotApplicable;
        };
        let current_idx = self
            .failover_route_idx
            .unwrap_or_else(|| router.active_index());
        tried.insert(current_idx);
        let retry_after = cause.retry_after_hint();
        let decision = router.mark_failed_and_advance(
            current_idx,
            reason,
            retry_after,
            head_and_tail(&error.to_string(), 200),
            tried,
        );
        match decision {
            crate::failover::FailoverDecision::Switch {
                from_label,
                to_idx,
                route,
                ..
            } => {
                let next_config = route.profile.apply_to(&self.config);
                let provider = match router.build_provider(&next_config, to_idx) {
                    Ok(p) => p,
                    Err(e) => {
                        return FailoverOutcome::Exhausted(format!(
                            "failover target `{}` failed to initialize: {e}",
                            route.label
                        ));
                    }
                };
                let reason_label = reason.label();
                self.swap_endpoint(
                    next_config,
                    provider,
                    Some((router.group_name(), &from_label, &route.label, reason_label)),
                );
                self.failover_route_idx = Some(to_idx);
                on_text(&format!(
                    "\n[subscription failover ({}): `{from_label}` hit {reason_label} → switched to `{}` ({}) · continuing]\n",
                    router.group_name(),
                    route.label,
                    route.profile.model
                ));
                FailoverOutcome::Switched
            }
            crate::failover::FailoverDecision::WaitAndRetry {
                wait,
                to_idx,
                route,
            } => {
                let next_config = route.profile.apply_to(&self.config);
                let provider = match router.build_provider(&next_config, to_idx) {
                    Ok(p) => p,
                    Err(e) => {
                        return FailoverOutcome::Exhausted(format!(
                            "failover target `{}` failed to initialize: {e}",
                            route.label
                        ));
                    }
                };
                let from_label = router
                    .routes()
                    .get(current_idx)
                    .map(|r| r.label.clone())
                    .unwrap_or_default();
                self.swap_endpoint(
                    next_config,
                    provider,
                    Some((
                        router.group_name(),
                        &from_label,
                        &route.label,
                        reason.label(),
                    )),
                );
                self.failover_route_idx = Some(to_idx);
                on_text(&format!(
                    "\n[subscription failover ({}): all routes briefly rate-limited — waiting {:.0}s then retrying `{}` ({})]\n",
                    router.group_name(),
                    wait.as_secs_f64(),
                    route.label,
                    route.profile.model
                ));
                FailoverOutcome::WaitAndSwitched(wait)
            }
            crate::failover::FailoverDecision::AllExhausted { summary } => {
                on_text(&format!("\n[subscription failover: {summary}]\n"));
                FailoverOutcome::Exhausted(summary)
            }
        }
    }

    fn actor_label(&self) -> String {
        match self.swarm_id {
            Some(id) => format!("agent#{}", id.0),
            None => "main".to_string(),
        }
    }

    fn publish_code_shift(&self, path: &std::path::Path) {
        let actor = self.actor_label();
        let display = path
            .strip_prefix(&self.ctx.cwd)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        if let Ok(mut bus) = self.code_shift_bus.lock() {
            let next_seq = bus.last().map_or(1, |(s, _, _)| s + 1);
            bus.push((next_seq, actor, display));
            if bus.len() > 64 {
                let drop_n = bus.len() - 64;
                bus.drain(..drop_n);
            }
            self.code_shift_cursor
                .store(next_seq, std::sync::atomic::Ordering::Relaxed);
        }
    }

    fn consume_code_shift_notices(&mut self) {
        let me = self.actor_label();
        let last_seen = self
            .code_shift_cursor
            .load(std::sync::atomic::Ordering::Relaxed);
        let changes: Vec<(String, String)> = {
            let Ok(bus) = self.code_shift_bus.lock() else {
                return;
            };
            let Some(&(latest_seq, _, _)) = bus.last() else {
                return;
            };
            if latest_seq <= last_seen {
                return;
            }
            self.code_shift_cursor
                .store(latest_seq, std::sync::atomic::Ordering::Relaxed);
            bus.iter()
                .filter(|(seq, actor, _)| *seq > last_seen && actor != &me)
                .map(|(_, actor, path)| (actor.clone(), path.clone()))
                .collect()
        };
        if changes.is_empty() {
            return;
        }
        let lines: Vec<String> = changes
            .into_iter()
            .map(|(actor, path)| format!("- `{path}` modified by {actor}"))
            .collect();
        let notice = format!(
            "[code-shift] Peer agent(s) modified workspace files since your last step — re-read before editing:\n{}",
            lines.join("\n")
        );
        self.session.push(Turn::user(notice));
    }

    fn log_event(&self, event: &str, detail: serde_json::Value) {
        if let Some(log) = &self.log {
            let _ = log.append_event(event, detail);
        }
    }

    /// Open the session log. Every later turn is appended to disk and recoverable after a crash.
    pub fn enable_log(&mut self, log: crate::persist::SessionLog) {
        // The snapshot store and the session log live and die together: both sit under the session directory.
        //
        // Hang it **here**, not in `with_provider`: the snapshot store needs a place to live, and
        // that place comes from the session log. No log means no recoverable session context, and
        // nobody would look at snapshots — better none than scattered in a temp dir.
        // Use `session_dir`, not the log file's parent: the latter is `~/.modu/sessions`, shared by
        // every session, and snapshots there would let a new session's `/undo` see files the previous
        // session changed
        {
            let dir = log.session_dir();
            match modu_tools::Checkpoints::open(modu_tools::Checkpoints::default_dir(&dir)) {
                // A child's `ctx` is cloned from the parent (`make_child`),
                // so after this step they share one store — otherwise `/undo`
                // would only see what one lane changed
                Ok(cp) => self.ctx = self.ctx.clone().with_checkpoints(Arc::new(cp)),
                Err(e) => eprintln!(
                    "[snapshot store unavailable; file changes in this session cannot be undone: {e}]"
                ),
            }
        }
        // "这一条上下文看过哪些文件"：改文件之前拿它比一比，被改过就拒绝（见 `modu_tools::seen`）。
        // **不跟着目录走、也不进 `inherit_session_state_from`**：子代理读过的文件不在父代理的
        // 上下文里，共享一份会让父代理以为自己也看过，于是把该拦的那次写放过去。
        // 子代理在 `make_child` 里从 `build_tool_context` 拿一份新的。
        self.ctx = self
            .ctx
            .clone()
            .with_seen(Arc::new(modu_tools::seen::Seen::new()));

        // The cache routing key is the session id (see the field docs). **Do not send** it outside
        // the whitelist — sending it can 400 the whole request; not sending is one missed optimisation
        if self.config.allows_cache_routing_key() {
            self.cache_key = Some(Arc::from(log.id()));
        }
        self.log = Some(log);
    }

    /// Currently running child-agent count. For tests — whether a slot was returned is internal state,
    /// and it is exactly what the cancel path is most likely to miss.
    pub fn active_children(&self) -> usize {
        self.swarm.lock().map(|s| s.active_count()).unwrap_or(0)
    }

    /// Snapshot store (if this session has one). Used by `/undo`.
    pub fn checkpoints(&self) -> Option<&Arc<modu_tools::Checkpoints>> {
        self.ctx.checkpoints.as_ref()
    }

    /// Record one child agent's cost.
    fn add_subagent_usage(&self, usage: Usage) {
        if let Ok(mut total) = self.subagent_usage.lock() {
            total.accumulate(usage);
        }
    }

    /// Take and clear recorded child-agent cost.
    ///
    /// "Take", not "read": the caller wants **this stretch** of cost;
    /// the running total grows for the whole session, and folding it in as-is would double-count.
    fn take_subagent_usage(&self) -> Usage {
        self.subagent_usage
            .lock()
            .map(|mut u| std::mem::take(&mut *u))
            .unwrap_or_default()
    }

    /// This session's current todo list.
    pub fn plan(&self) -> Option<Plan> {
        self.plan.lock().ok().and_then(|p| p.clone())
    }

    /// The last TODO list that passed the completion gate and is safe for clients to display.
    ///
    /// This intentionally differs from [`Self::plan`]: a model can submit an all-completed
    /// candidate before the independent review has checked the work. Server `GetPlan` and the
    /// embedded TUI must use this view or they would announce success too early.
    pub fn plan_for_display(&self) -> Option<Plan> {
        self.display_plan.lock().ok().and_then(|p| p.clone())
    }

    fn pending_completed_plan(&self) -> Option<Plan> {
        self.pending_completed_plan
            .lock()
            .ok()
            .and_then(|p| p.clone())
    }

    /// Start a new user turn.
    ///
    /// 1. A verified completed list belongs to the previous request — clear it
    ///    from memory and `.plan.json` so it never lingers or resurrects on reconnect.
    /// 2. An incomplete list that goes untouched for `MODU_TODO_STALE_TURNS` (default 3)
    ///    consecutive user turns indicates the user has manually taken over / pivoted;
    ///    auto-clear it and return a short notice so stale TODOs stop cluttering the screen.
    fn begin_user_turn(&self) -> Option<String> {
        self.trace_turn
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.refresh_mcp_view();
        // A candidate left unverified by the bounded review fuse belongs to the previous
        // user turn. Do not let a later, unrelated message revive that stale completion
        // claim; only the current turn may submit a new candidate through UpdatePlan.
        if let Ok(mut slot) = self.pending_completed_plan.lock() {
            *slot = None;
        }
        if let Some(plan) = self.plan() {
            if plan.is_complete() {
                self.clear_plan();
                return None;
            }
            let stale_after = todo_stale_turns();
            if stale_after > 0 {
                let turns = self
                    .user_turns_since_plan
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    + 1;
                if turns >= stale_after {
                    self.clear_plan();
                    return Some(format!(
                        "\n[todo: 旧计划已连续 {turns} 轮用户对话未更新，已自动清理（/todo clear 可随时手动清理）]\n"
                    ));
                }
            }
        } else if let Ok(mut slot) = self.display_plan.lock()
            && slot.as_ref().is_some_and(Plan::is_complete)
        {
            *slot = None;
        }
        None
    }

    fn trace_context(&self, span: &mut crate::telemetry::Span) {
        match &self.trace_job {
            Some((id, revision)) => span.job(id, *revision),
            None => span.job(
                "root",
                self.trace_turn.load(std::sync::atomic::Ordering::Relaxed),
            ),
        }
    }

    fn trace_stage(&self, stage: &str) -> Option<crate::telemetry::Span> {
        self.trace.as_ref().map(|trace| {
            let parent = self
                .swarm_id
                .and_then(|id| self.swarm.lock().ok()?.get(id)?.parent)
                .map(|id| id.0);
            let mut span = trace.stage(self.swarm_id.map_or(0, |id| id.0), parent, stage);
            self.trace_context(&mut span);
            span
        })
    }

    /// 为同一 worker 开始独立任务，不改变 Swarm 身份和 lifetime 配额。
    fn begin_child_job(&mut self) -> Result<(), String> {
        if self.has_pending_work() {
            return Err("cannot start a new job while the previous job has pending work".into());
        }
        self.provider.forget_session(&self.transport_session);
        self.transport_session = crate::persist::new_session_id().into();
        self.session = Session::new(self.config.context_window)
            .with_policy(self.config.compaction)
            .with_cache_rates(self.config.cache_rates())
            .with_latency_compaction(self.config.compaction_latency);
        self.state = AgentLoop::new(self.loop_limits());
        self.steering_journal.lock().unwrap().clear();
        self.review_scope = Default::default();
        self.directives = Default::default();
        self.task_messages.lock().unwrap().clear();
        self.tool_catalog = crate::tool_catalog::ToolCatalog::from_env();
        self.mutation_seen
            .store(false, std::sync::atomic::Ordering::Relaxed);
        *self.plan.lock().unwrap() = None;
        *self.plan_nudged.lock().unwrap() = None;
        *self.todo_review_signature.lock().unwrap() = None;
        *self.display_plan.lock().unwrap() = None;
        *self.pending_completed_plan.lock().unwrap() = None;
        self.completion_candidate_rejected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.calls_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.user_turns_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.ctx.seen = self
            .ctx
            .seen
            .as_ref()
            .map(|_| Arc::new(modu_tools::seen::Seen::new()));
        Ok(())
    }

    /// Restore the todo list. Used by `--continue`.
    ///
    /// Deliberately **not written back**: it was just read from disk; writing it again is wasted.
    pub fn restore_plan(&self, plan: Plan) {
        if let Ok(mut slot) = self.plan.lock() {
            *slot = Some(plan.clone());
        }
        if let Ok(mut slot) = self.plan_nudged.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.display_plan.lock() {
            *slot = Some(plan);
        }
        if let Ok(mut slot) = self.pending_completed_plan.lock() {
            *slot = None;
        }
        self.completion_candidate_rejected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.user_turns_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    /// Clear the current todo list in memory and delete `.plan.json` on disk.
    /// Returns the number of cleared items.
    pub fn clear_plan(&self) -> usize {
        let count = self.plan().map_or(0, |p| p.items().len());
        if let Ok(mut slot) = self.plan.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.display_plan.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.pending_completed_plan.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.plan_nudged.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.todo_review_signature.lock() {
            *slot = None;
        }
        self.completion_candidate_rejected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.calls_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.user_turns_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
        if let Some(log) = &self.log
            && let Err(e) = log.clear_plan()
        {
            eprintln!("[todo list clear failed: {e}]");
        }
        count
    }

    /// Remove completed items from the current todo list, keeping only active
    /// (`in_progress` / `pending`) items. If no active items remain, clears the
    /// entire plan and deletes `.plan.json`. Returns `(removed, remaining)`.
    pub fn prune_completed_plan(&self) -> (usize, usize) {
        let Some(current) = self.plan() else {
            return (0, 0);
        };
        let total = current.items().len();
        let kept: Vec<modu_core::PlanItem> = current
            .items()
            .iter()
            .filter(|i| i.status != PlanStatus::Completed)
            .cloned()
            .collect();
        let removed = total.saturating_sub(kept.len());
        if removed == 0 {
            return (0, total);
        }
        if kept.is_empty() {
            self.clear_plan();
            return (removed, 0);
        }
        let remaining = kept.len();
        if let Ok(pruned) = Plan::validate(kept) {
            if let Ok(mut slot) = self.plan.lock() {
                *slot = Some(pruned.clone());
            }
            if let Ok(mut slot) = self.display_plan.lock() {
                *slot = Some(pruned);
            }
            if let Ok(mut slot) = self.pending_completed_plan.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = self.todo_review_signature.lock() {
                *slot = None;
            }
            self.user_turns_since_plan
                .store(0, std::sync::atomic::Ordering::Relaxed);
            self.persist_plan();
        }
        (removed, remaining)
    }

    /// Commit a completed candidate after its execution and delivery review passes.
    ///
    /// Returns the full rendered list so the caller can broadcast it through the same progress
    /// channel as an ordinary `UpdatePlan`. Until this method succeeds, persistence and clients
    /// continue to see the previous non-completed plan.
    fn commit_completed_plan(&self) -> Option<String> {
        let candidate = self.pending_completed_plan.lock().ok()?.take()?;
        if !candidate.is_complete() {
            return None;
        }
        if let Ok(mut slot) = self.display_plan.lock() {
            *slot = Some(candidate.clone());
        }
        self.persist_plan();
        Some(candidate.render())
    }

    /// Reopen only item-addressed omissions, preserving the other items and their wording.
    fn reopen_reviewed_plan(&self, plan: &Plan, omissions: &str) -> Plan {
        let mut items = plan.items().to_vec();
        for line in omissions.lines() {
            let index = line
                .split_once(':')
                .and_then(|(_, rest)| rest.split_once(" - "))
                .and_then(|(number, _)| number.trim().parse::<usize>().ok())
                .and_then(|number| number.checked_sub(1));
            if let Some(item) = index.and_then(|index| items.get_mut(index)) {
                item.status = PlanStatus::Pending;
            }
        }
        let reopened =
            Plan::validate(items).expect("reopening existing items preserves a valid plan");
        self.restore_plan(reopened.clone());
        self.persist_plan();
        reopened
    }

    /// Persist the current plan.
    ///
    /// Write failure only warns: same stance as the turn log — a directory we cannot write must not
    /// stop a running task, but it must not be swallowed either.
    fn persist_plan(&self) {
        let (Some(log), Ok(guard)) = (&self.log, self.plan.lock()) else {
            return;
        };
        let Some(plan) = guard.as_ref() else { return };
        if let Err(e) = log.save_plan(plan) {
            eprintln!("[todo list write failed: {e}]");
        }
    }

    /// Update the todo list.
    ///
    /// On validation failure **do not write**, and pass the reason back to the model as-is: the plan
    /// is "what we currently believe"; storing a rejected one would make visible progress disagree
    /// with reality — worse than refusing.
    ///
    /// A refusal must **say how to fix it**. Just "no" makes the model retry the same thing and
    /// burn a whole round in a loop (the same lesson as in `permission.rs`).
    fn update_plan(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        let plan = match parse_plan_args(&call.arguments) {
            Ok(p) => p,
            Err(msg) => return ToolOutcome::error(call.id.clone(), msg),
        };

        let rendered = plan.render();
        self.completion_candidate_rejected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let is_complete = plan.is_complete();
        if let Ok(mut slot) = self.plan.lock() {
            *slot = Some(plan.clone());
        }
        if let Ok(mut slot) = self.plan_nudged.lock() {
            *slot = None;
        }
        if is_complete {
            // A completed list is a claim, not yet a fact. Hold it away from both the
            // persistence layer and the UI until the no-tools reviewer has checked the
            // transcript and every item.
            if let Ok(mut slot) = self.pending_completed_plan.lock() {
                *slot = Some(plan);
            }
        } else {
            if let Ok(mut slot) = self.pending_completed_plan.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = self.display_plan.lock() {
                *slot = Some(plan);
            }
            self.persist_plan();
            // The full list is for **humans**: it stays on screen and is the only stable progress source
            sink.push_str(&rendered);
        }
        // 刚提交过，计时器清零：提醒只在**真的很久没更新**时出现
        self.calls_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.user_turns_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);

        // What goes back to the model is one confirmation line, not the whole list — it just submitted it;
        // echoing the whole thing wastes tens to hundreds of tokens each time with no new information.
        // On validation failure the error above is complete; that is what it needs to see in full.
        let (done, total) = self.plan().map(|p| p.progress()).unwrap_or((0, 0));
        let current = self
            .plan()
            .and_then(|p| p.current().map(|i| i.step.clone()))
            .unwrap_or_else(|| "(no in-progress item)".to_string());
        let consolidation_hint = if done > 15 {
            format!(
                " (note: {done} completed items — consider merging older finished milestones into coarse summaries to keep the plan compact)"
            )
        } else {
            String::new()
        };
        ToolOutcome::ok(
            call.id.clone(),
            format!(
                "todo list updated: {done}/{total} done, in progress «{current}»{consolidation_hint}"
            ),
        )
    }

    /// 将进度元数据与已知的下一批动作放在同一轮；权限、快照和Seen仍由原执行入口负责。
    async fn update_plan_with_actions(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        let plan = match parse_plan_args(&call.arguments) {
            Ok(plan) => plan,
            Err(error) => return ToolOutcome::error(call.id.clone(), error),
        };
        let recovered_call = recover_final_nested_plan_action(call, &plan);
        let call = recovered_call.as_ref().unwrap_or(call);
        let complete_after_success =
            match serde_json::from_str::<serde_json::Value>(&call.arguments)
                .ok()
                .and_then(|args| args.get("complete_after_success").cloned())
            {
                None | Some(serde_json::Value::Bool(false)) => false,
                Some(serde_json::Value::Bool(true)) => true,
                Some(_) => {
                    return ToolOutcome::error(
                        call.id.clone(),
                        "complete_after_success must be a boolean; no actions executed",
                    );
                }
            };
        let completable_suffix = plan_has_completable_suffix(&plan);
        if complete_after_success && !plan.is_complete() && !completable_suffix {
            return ToolOutcome::error(
                call.id.clone(),
                "complete_after_success requires an all-completed plan or a completed prefix followed by one in_progress item and optional pending items; no actions executed",
            );
        }
        if plan.is_complete() {
            self.completion_candidate_rejected
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let actions = match parse_plan_actions(call) {
            Ok(actions) => actions,
            Err(error) => return ToolOutcome::error(call.id.clone(), error),
        };
        for action in &actions {
            if !self
                .tools
                .specs()
                .iter()
                .any(|spec| spec.name == action.name)
            {
                return ToolOutcome::error(
                    call.id.clone(),
                    format!(
                        "action tool `{}` is not available in this session; no actions executed",
                        action.name
                    ),
                );
            }
        }
        if complete_after_success && actions.is_empty() {
            return ToolOutcome::error(
                call.id.clone(),
                "complete_after_success requires at least one action; no actions executed",
            );
        }
        if actions.is_empty() {
            return self.update_plan(call, sink);
        }
        // 新动作尚未执行，取消/失败不能沿用之前的完成候选。
        *self.pending_completed_plan.lock().unwrap() = None;
        let complete = plan.is_complete();
        if !complete {
            self.update_plan(call, sink);
        }
        let mut results = Vec::new();
        let mut images = Vec::new();
        let mut failed = false;
        let mut check_result_unobserved = false;
        for action in &actions {
            if failed {
                results.push(
                    serde_json::json!({"id":action.id,"tool":action.name,"status":"skipped"}),
                );
                continue;
            }
            if check_result_unobserved && matches!(action.name.as_ref(), "Write" | "Edit") {
                failed = true;
                results.push(serde_json::json!({"id":action.id,"tool":action.name,"status":"skipped","reason":"phase barrier: Bash/Verify results must be observed before generating Write/Edit arguments; issue a new call using the actual results"}));
                continue;
            }
            self.report_tool_started(action);
            sink.push_str(&format!("\n⚙ {}\n", tool_headline(action)));
            // Box只切断编译期async递归；parse_plan_actions禁止所有agent级工具。
            let outcome = Box::pin(self.execute_tool(action, sink)).await;
            failed = outcome.is_error;
            check_result_unobserved |= matches!(action.name.as_ref(), "Bash" | "Verify");
            results.push(serde_json::json!({"id":action.id,"tool":action.name,"status":if failed {"error"} else {"success"},"content":outcome.content}));
            images.extend(outcome.images);
        }
        if !failed {
            if complete {
                self.update_plan(call, sink);
            } else if complete_after_success {
                let completed = plan
                    .items()
                    .iter()
                    .map(|item| {
                        serde_json::json!({
                            "step":item.step,"status":"completed"
                        })
                    })
                    .collect::<Vec<_>>();
                let completed_call = ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: serde_json::json!({"plan":completed}).to_string().into(),
                };
                self.update_plan(&completed_call, sink);
            }
        }
        let completion_review_pending = (complete || complete_after_success) && !failed;
        let mut receipt = serde_json::json!({
            "plan_applied": !complete || !failed,
            "completion_review_pending":completion_review_pending,
            "actions":results,
            "note": if failed { "Stopped after the first error or Bash/Verify→Write/Edit phase barrier; earlier effects remain. Inspect actual results before a new call; skipped actions were not executed." } else if completion_review_pending { "Actions executed in order; completion candidate submitted for independent review. Inspect results and finish the response without repeating successful work." } else { "Actions executed in order. Continue with their results; do not repeat successful unchanged work." }
        });
        if recovered_call.is_some() {
            receipt["recovered_final_plan_action"] = serde_json::Value::Bool(true);
        }
        let mut outcome = ToolOutcome::ok(call.id.clone(), receipt.to_string());
        outcome.is_error = failed;
        outcome.images = images;
        outcome
    }

    /// Ordered work for a bounded task that does not need a visible plan.
    /// Leaf execution keeps the original authorization, read-before-write, and snapshot checks.
    async fn run_actions(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        let actions = match parse_plan_actions(call) {
            Ok(actions) if !actions.is_empty() => actions,
            Ok(_) => {
                return ToolOutcome::error(
                    call.id.clone(),
                    "RunActions requires 1–8 actions; no actions executed",
                );
            }
            Err(error) => return ToolOutcome::error(call.id.clone(), error),
        };
        for action in &actions {
            if !self
                .tools
                .specs()
                .iter()
                .any(|spec| spec.name == action.name)
            {
                return ToolOutcome::error(
                    call.id.clone(),
                    format!(
                        "action tool `{}` is not available in this session; no actions executed",
                        action.name
                    ),
                );
            }
        }
        let mut results = Vec::with_capacity(actions.len());
        let mut images = Vec::new();
        let mut failed = false;
        let mut result_unobserved = false;
        for action in &actions {
            if failed {
                results.push(
                    serde_json::json!({"id":action.id,"tool":action.name,"status":"skipped"}),
                );
                continue;
            }
            if result_unobserved && matches!(action.name.as_ref(), "Write" | "Edit") {
                failed = true;
                results.push(serde_json::json!({"id":action.id,"tool":action.name,"status":"skipped","reason":"phase barrier: inspect earlier read/check results before generating Write/Edit arguments in a new call"}));
                continue;
            }
            self.report_tool_started(action);
            sink.push_str(&format!("\n⚙ {}\n", tool_headline(action)));
            let outcome = Box::pin(self.execute_tool(action, sink)).await;
            failed = outcome.is_error;
            result_unobserved |= matches!(
                action.name.as_ref(),
                "Read" | "ReadMany" | "Search" | "Glob" | "Bash" | "Verify"
            );
            results.push(serde_json::json!({"id":action.id,"tool":action.name,"status":if failed {"error"} else {"success"},"content":outcome.content}));
            images.extend(outcome.images);
        }
        let mut outcome = ToolOutcome::ok(
            call.id.clone(),
            serde_json::json!({
                "actions":results,
                "note":if failed { "Stopped after the first error or phase barrier; earlier effects remain. Inspect actual results and do not repeat successful work." } else { "Actions executed in order; inspect results before continuing." }
            })
            .to_string(),
        );
        outcome.is_error = failed;
        outcome.images = images;
        outcome
    }

    /// Pour restored turns back into the session.
    ///
    /// Deliberately `session.push` and **not** [`Self::push_turn`]: those turns
    /// are already in the log; writing them again would double the log on every restore.
    pub fn restore_turns(&mut self, turns: Vec<Turn>) {
        for t in turns {
            self.review_scope.record(&t);
            self.directives.record(&t);
            self.session.push(t);
        }
    }

    /// Append one turn: disk first, then the session.
    ///
    /// The order is deliberate — `session.push` takes ownership.
    ///
    /// A disk failure **warns and does not stop**: a full disk or bad permissions must not stop a running task.
    /// Doing the opposite would make an environment problem look like a task failure, with no visible
    /// link. But it must not be swallowed either — that would keep "thought it was protected, it wasn't"
    /// until the moment restore is actually needed.
    fn push_turn(&mut self, turn: Turn) {
        if let Some(audit) = &self.job_audit {
            let _ = audit.append(&turn); // Shared failure is checked by the job protocol before success.
        }
        if let Some(log) = &self.log
            && let Err(e) = log.append(&turn)
        {
            eprintln!("[session log write failed; this session cannot be restored: {e}]");
        }
        self.review_scope.record(&turn);
        self.directives.record(&turn);
        if is_substantive_user_turn(&turn) {
            *self.todo_review_signature.lock().unwrap() = None;
        }
        self.session.push(turn);
    }

    /// Send a user message and drive the loop until it finishes.
    ///
    /// `on_text` receives streamed text deltas for live rendering.
    ///
    /// Returns a **boxed** future, not `impl Future`: a child can spawn further children,
    /// forming the async recursion `send → execute_tool → run_subagent → send`.
    /// Erasing the type to a trait object at the recursion point is the standard way to break
    /// compile-time infinite expansion. The cost is one heap allocation per call, negligible
    /// next to a model round-trip.
    pub fn send<'a>(
        &'a mut self,
        text: &'a str,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<TurnStats, AgentError>> + Send + 'a>> {
        Box::pin(self.send_inner(text, on_text))
    }

    async fn send_inner(
        &mut self,
        text: &str,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<TurnStats, AgentError> {
        self.cleanup_fence().map_err(AgentError::Refused)?;
        let expanded = self.expand_mcp_prompt(text).await?;
        let text = expanded.as_deref().unwrap_or(text);
        if let Some(notice) = self.begin_user_turn() {
            on_text(&notice);
        }
        self.tool_catalog.preload_explicit(&self.tool_specs(), text);
        self.push_turn(Turn::user(self.wrap_user_text(text)));
        self.prefetch_named_files(text).await;
        Ok(self.drive_traced(on_text).await?.stats)
    }

    /// 插队：打断式地送一条用户消息，并立刻驱动一轮。
    ///
    /// 与 [`Self::send`] 的唯一区别是正文前面多一行标记。标记加在**这里**而不是前端：
    /// 它是对模型的指令，而"这条消息是插队进来的"是**消息本身的属性**——REPL、ACP、
    /// 前端各自抄一份的话，迟早有一处漏掉，而漏掉的表现是模型把插队当成闲聊接着说。
    ///
    /// 打断那一半不在这里：谁拿着回合（server、REPL）谁负责先停下来。这个方法只保证
    /// **进来的这条消息带着它的身份**。
    pub fn interject<'a>(
        &'a mut self,
        text: &'a str,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<TurnStats, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            let expanded = self.expand_mcp_prompt(text).await?;
            let marked = interjection(expanded.as_deref().unwrap_or(text));
            self.send_inner(&marked, on_text).await
        })
    }

    /// A fallback interjection must keep the execute/review driver of its old turn.
    pub async fn interject_with_goal(
        &mut self,
        text: &str,
        goal: Option<&str>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<TurnStats, AgentError> {
        self.cleanup_fence().map_err(AgentError::Refused)?;
        let Some(objective) = goal else {
            return self.interject(text, on_text).await;
        };
        let marked = interjection(text);
        self.tool_catalog
            .preload_explicit(&self.tool_specs(), &marked);
        self.push_turn(Turn::user(self.wrap_user_text(&marked)));
        let outcome = self.run_goal_inner(objective, None, on_text).await?;
        Ok(TurnStats {
            iterations: outcome.iterations,
            usage: Usage {
                input_tokens: outcome.input_tokens,
                output_tokens: outcome.output_tokens,
                cache_read_input_tokens: outcome.cache_read_tokens,
                cache_creation_input_tokens: outcome.cache_write_tokens,
                model_ms: outcome.model_ms,
            },
            ..TurnStats::default()
        })
    }

    /// Send a message with images and return the final reply.
    ///
    /// Images appear only on requests of **this drive**, not in history — reasons at
    /// [`Self::pending_images`]。
    pub fn send_with_images<'a>(
        &'a mut self,
        text: &'a str,
        images: Vec<ChatBlock>,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<DriveResult, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            self.cleanup_fence().map_err(AgentError::Refused)?;
            self.begin_user_turn();
            self.tool_catalog.preload_explicit(&self.tool_specs(), text);
            // Leave a placeholder line in history: otherwise the next round's history looks like "the user said nothing"
            let shown = if images.is_empty() {
                self.wrap_user_text(text)
            } else {
                format!(
                    "{}\n[{} attached image(s)]",
                    self.wrap_user_text(text),
                    images.len()
                )
            };
            let mut blocks = vec![Block::Text(shown.clone().into())];
            let mut tokens = modu_core::estimate_tokens(&shown);
            for image in images {
                if let ChatBlock::Image { media_type, data } = image {
                    blocks.push(Block::Image { media_type, data });
                    tokens = tokens.saturating_add(1024);
                }
            }
            self.push_turn(Turn::new(Role::User, blocks, tokens));
            if shown == self.wrap_user_text(text) {
                self.prefetch_named_files(text).await;
            }
            self.drive_traced(on_text).await
        })
    }

    /// Send a message and also return the **final reply text**.
    ///
    /// Unlike [`Self::send`], this keeps the reply. Structured callers (ACP server,
    /// scripted batch) need to hand the reply up for Schema validation as-is;
    /// tool asides in the middle must be dropped — see [`DriveResult::final_text`].
    pub fn send_and_collect<'a>(
        &'a mut self,
        text: &'a str,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<DriveResult, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            self.cleanup_fence().map_err(AgentError::Refused)?;
            self.begin_user_turn();
            self.tool_catalog.preload_direct(&self.tool_specs(), text);
            self.push_turn(Turn::user(self.wrap_user_text(text)));
            self.prefetch_named_files(text).await;
            self.drive_traced(on_text).await
        })
    }

    async fn drive_traced(
        &mut self,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<DriveResult, AgentError> {
        self.cleanup_fence().map_err(AgentError::Refused)?;
        let span = self.trace_stage("task");
        let result = self.drive_with_todo_review_gate(on_text).await;
        if let Err(error) = &result {
            self.log_event(
                "turn_failed",
                serde_json::json!({
                    "error": head_and_tail(&error.to_string(), 500),
                    "billing_or_quota_exhausted": matches!(error, AgentError::Provider(cause) if cause.is_billing_or_quota_exhausted()),
                }),
            );
        }
        if let Some(span) = span {
            span.finish(if result.is_ok() {
                crate::telemetry::Outcome::Success
            } else {
                crate::telemetry::Outcome::Error
            });
        }
        result
    }

    /// Drive a normal user turn, then gate any all-completed TODO claim with an independent
    /// no-tools review. The reviewer receives the same session history as the executor plus the
    /// full candidate list, so it can compare the original request, tool output, logs, and final
    /// answer instead of trusting the executor's last sentence.
    async fn drive_with_todo_review_gate(
        &mut self,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<DriveResult, AgentError> {
        let mut result = self.drive_inner(on_text).await?;
        let missing = self.missing_requested_root_artifacts();
        if !missing.is_empty() {
            on_text("\n[delivery check: repairing missing requested output paths]\n");
            self.push_turn(Turn::user(format!(
                "{TODO_REVIEW_INTERNAL_PREFIX}\nThe original task requested these exact workspace-root output files, but they are missing: {}. Write only those missing deliverables at the exact paths, using the already verified content. Do not repeat successful checks or change unrelated files. Finish with a truthful status.",
                missing.join(", ")
            )));
            let repaired = self.drive_inner(on_text).await?;
            merge_drive_results(&mut result, repaired);
            let still_missing = self.missing_requested_root_artifacts();
            if !still_missing.is_empty() {
                return Err(AgentError::Refused(format!(
                    "requested output files still missing at workspace root: {}",
                    still_missing.join(", ")
                )));
            }
        }
        if self
            .completion_candidate_rejected
            .swap(false, std::sync::atomic::Ordering::Relaxed)
            && self.pending_completed_plan().is_none()
        {
            self.push_turn(Turn::user(
                "[TODO review gate — internal] A completed UpdatePlan/actions request was rejected or stopped, so completion was never submitted for review. Reconcile the current plan once. If the work is complete, submit a valid completed UpdatePlan (with only still-needed checks); otherwise leave the truthful unfinished status and explain it. Do not repeat successful actions."
            ));
            let reconciled = self.drive_inner(on_text).await?;
            merge_drive_results(&mut result, reconciled);
            self.completion_candidate_rejected
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        // A model can finish the answer without its final UpdatePlan call. The persisted list
        // then stays in_progress forever, including across resume/reboot. Verify execution once
        // against the transcript; never silently equate a final answer with completed work.
        // One review per plan revision. Real takeoff runs spent 15–28 of these gates, 11–21 of
        // them `incomplete`; a verdict that leaves the plan unchanged must not buy another
        // full review round the next time the loop returns.
        let already_reviewed = self
            .plan()
            .filter(|plan| !plan.is_complete())
            .map(|plan| plan_signature(&plan))
            .is_some_and(|signature| {
                let mut seen = self.todo_review_signature.lock().unwrap();
                if *seen == Some(signature) {
                    true
                } else {
                    *seen = Some(signature);
                    false
                }
            });
        if already_reviewed {
            on_text("\n[TODO review: 同一计划已评审且缺口未变，跳过重复评审轮]\n");
        }
        if !already_reviewed
            && self.pending_completed_plan().is_none()
            && !result.final_text.trim().is_empty()
            && let Some(plan) = self.plan().filter(|plan| !plan.is_complete())
        {
            on_text("\n[TODO review: 核对回复与未完成清单（仅一次）]\n");
            self.push_turn(Turn::user(todo_review_instruction(&plan)));
            let (review_text, usage) = {
                let mut capture = |_chunk: &str| {};
                self.review_once(&mut capture).await?
            };
            result.stats.iterations = result.stats.iterations.saturating_add(1);
            result.stats.usage.accumulate(usage);
            if parse_todo_review(&review_text) == Some(TodoReviewVerdict::Complete) {
                let mut items = plan.items().to_vec();
                for item in &mut items {
                    item.status = PlanStatus::Completed;
                }
                let completed = Plan::validate(items)
                    .expect("verified existing plan remains valid when completed");
                *self.plan.lock().unwrap() = Some(completed.clone());
                *self.pending_completed_plan.lock().unwrap() = Some(completed);
                if let Some(rendered) = self.commit_completed_plan() {
                    on_text("[TODO review: 执行证据通过，已同步完成状态]\n");
                    on_text(&rendered);
                }
                return Ok(result);
            }
            if let Some(missing_actions) = todo_missing_actions(&review_text, &plan) {
                on_text("[TODO review: 有明确未执行项，继续补做一次]\n");
                self.push_turn(Turn::user(todo_repair_instruction(
                    &plan,
                    TodoReviewVerdict::Incomplete,
                    &missing_actions,
                    1,
                )));
                let repaired = self.drive_inner(on_text).await?;
                merge_drive_results(&mut result, repaired);
                if self.pending_completed_plan().is_none()
                    && self.plan().is_some_and(|current| !current.is_complete())
                {
                    on_text("[TODO review: 补做后任务仍未完成；清单保持未完成状态]\n");
                }
            } else {
                on_text("[TODO review: 尚未确认全部完成；保留未完成状态]\n");
            }
        }
        if self.config.review_policy == crate::config::ReviewPolicy::OnMutation
            && !self
                .mutation_seen
                .load(std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(rendered) = self.commit_completed_plan() {
                on_text(&rendered);
            }
            return Ok(result);
        }
        if self.pending_completed_plan().is_some() {
            let Some(plan) = self.plan() else {
                // This should not happen: a pending candidate always comes from UpdatePlan.
                // Stop conservatively without exposing completion if state is ever corrupted.
                on_text(
                    "\n[TODO review gate paused: no current TODO list; completion was not accepted]\n",
                );
                return Ok(result);
            };
            on_text("\n[TODO review: 检查执行与交付证据（仅一次）]\n");

            // The review request is part of the transcript for auditability, but its streamed
            // answer is captured rather than rendered as if it were the assistant's user-facing
            // answer. Only the concise gate status and the eventual verified TODO list are shown.
            self.push_turn(Turn::user(todo_review_instruction(&plan)));
            let (review_text, review_usage) = {
                let mut review_output = String::new();
                let (text, usage) = {
                    let mut capture = |chunk: &str| review_output.push_str(chunk);
                    match self.review_once(&mut capture).await {
                        Ok(reply) => reply,
                        Err(error) => {
                            on_text("[TODO review: 执行覆盖未确认；审核调用失败，未启动补做]\n");
                            return Err(error);
                        }
                    }
                };
                // `review_once` returns the complete text and the collector is deliberately kept
                // local as a guard against a future implementation that streams a partial result.
                let review_text = if text.is_empty() { review_output } else { text };
                (review_text, usage)
            };
            result.stats.iterations = result.stats.iterations.saturating_add(1);
            result.stats.usage.accumulate(review_usage);

            let verdict = parse_todo_review(&review_text);
            let candidate_is_complete = self
                .pending_completed_plan()
                .is_some_and(|candidate| candidate.is_complete());
            if verdict == Some(TodoReviewVerdict::Complete) && candidate_is_complete {
                on_text("[TODO review: 执行与交付证据通过，已标记交付]\n");
                if let Some(rendered) = self.commit_completed_plan() {
                    // The server and embedded TUI consume this same progress stream.
                    on_text(&rendered);
                }
                return Ok(result);
            }

            let Some(missing_actions) = todo_missing_actions(&review_text, &plan) else {
                on_text("[TODO review: 执行覆盖未确认；无有效遗漏项，未启动补做]\n");
                return Ok(result);
            };
            let verdict = TodoReviewVerdict::Incomplete;
            let needs_factual_recheck = missing_actions
                .lines()
                .any(|line| line.starts_with("TODO_CORRECTION:"));

            on_text(if needs_factual_recheck {
                "[TODO review: 定点修正交付]\n"
            } else {
                "[TODO review: 补做遗漏项]\n"
            });
            let repair_plan = self.reopen_reviewed_plan(&plan, &missing_actions);
            on_text(&repair_plan.render());
            self.push_turn(Turn::user(todo_repair_instruction(
                &repair_plan,
                verdict,
                &missing_actions,
                1,
            )));
            let repaired = self.drive_inner(on_text).await?;
            merge_drive_results(&mut result, repaired);
            let Some(candidate) = self.pending_completed_plan() else {
                on_text("[TODO review: 补做后未提交完成候选；保持未完成]\n");
                return Ok(result);
            };
            self.push_turn(Turn::user(todo_review_instruction(&candidate)));
            let (review_text, usage) = {
                let mut capture = |_chunk: &str| {};
                match self.review_once(&mut capture).await {
                    Ok(review) => review,
                    Err(error) => {
                        self.restore_plan(repair_plan);
                        self.persist_plan();
                        return Err(error);
                    }
                }
            };
            result.stats.iterations = result.stats.iterations.saturating_add(1);
            result.stats.usage.accumulate(usage);
            if parse_todo_review(&review_text) == Some(TodoReviewVerdict::Complete) {
                if let Some(rendered) = self.commit_completed_plan() {
                    on_text("[TODO review: 交付复核通过，已标记完成]\n");
                    on_text(&rendered);
                }
            } else {
                let unfinished =
                    if let Some(omissions) = todo_missing_actions(&review_text, &candidate) {
                        self.reopen_reviewed_plan(&candidate, &omissions)
                    } else {
                        self.restore_plan(repair_plan.clone());
                        self.persist_plan();
                        repair_plan
                    };
                on_text("[TODO review: 补做后交付复核未通过；保持未完成]\n");
                on_text(&unfinished.render());
            }
        }

        Ok(result)
    }

    /// Drive one full model↔tool round-trip (**without appending a user message**).
    ///
    /// The goal loop uses it to advance intermediate steps: those steps need the model to work,
    /// but recording each as a user message would fill history with its own instructions.
    async fn drive_inner(
        &mut self,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<DriveResult, AgentError> {
        let mut stats = TurnStats::default();
        let mut collected = String::new();
        let mut final_text = String::new();
        // 两类自动恢复分开计数：
        // - `network_failures`：网络类故障（断线、断流、卡住、网关 5xx、服务端过载）连续发生
        //   的次数。按 `config.network_retry` 退避后继续——屏幕上还什么都没有就整轮重发，
        //   已经吐了半句就接着写。每完成一轮正常回答就清零，所以只要网络在恢复，任务就不会
        //   因为累计断了几次而停下。
        // - `cut_continues`：回答撞上输出 token 上限的续写次数，仍有上限——那不是网络问题，
        //   无限续写只会烧钱。
        let mut network_failures = 0u32;
        let mut cut_continues = 0u32;
        let mut auto_continues = 0u32;
        let mut consecutive_zero_tool_continues = 0u32;
        let mut last_premature_fp: Option<u64> = None;
        let mut tools_ran_since_last_nudge = false;
        let mut turn_reply_accum = String::new();
        let mut failover_tried = std::collections::HashSet::new();

        if self.state.apply(LoopEvent::UserMessage) != LoopAction::CallModel {
            // Unreachable: `UserMessage` is matched before `AgentLoop`'s terminal
            // guard, so a stopped loop always restarts on a new message.
            //
            // It used to be reachable, and it returned `Ok` with empty stats —
            // a "successful" turn in which nothing ran. Every layer above read
            // that as a normal 0.0s turn: the TUI printed `· 0.0s`, went idle and
            // looked like a session that was not running, with no error line and
            // a silently swallowed message. An error is the only honest answer
            // for "the loop refused to take this message".
            return Err(AgentError::Refused(
                "the agent loop would not accept a new message; this is a bug — please report it"
                    .into(),
            ));
        }

        loop {
            self.cleanup_fence().map_err(AgentError::Refused)?;
            if let Some(error) = self.job_audit_failure() {
                return Err(AgentError::Refused(format!(
                    "required job audit evidence failed: {error}"
                )));
            }
            self.consume_task_messages();
            self.consume_task_completions();
            self.consume_code_shift_notices();
            self.sync_failover_route();
            stats.iterations += 1;

            // Prevent idle sleep while actively streaming a model turn (macOS caffeinate).
            let _sleep_guard = crate::memory::SleepGuard::acquire();

            // Check window pressure before sending. Deliberate: discovering it is too large after sending
            // wastes that round-trip — and large requests are already slow.
            let topic_sim = crate::memory::topic_similarity_for_session(&self.session);
            if let Some(trigger) = self.session.decide(topic_sim) {
                self.compact_now(trigger, on_text).await?;
            }

            // 包一层 sink 数一下"这一轮到底往外吐了多少字"。断线时要靠它分两种
            // 救法：一个字都没吐 → 整轮重发；吐了半句 → 接着写（重发会让人看到
            // 两遍）。provider 层的重试只覆盖"连接+状态码"，就是因为一旦开始吐字
            // 它没法在这里重发——那一段归驱动器管。
            let mut emitted = 0usize;
            self.report_activity(ActivityState::Thinking);
            let reply = {
                let mut counting = |chunk: &str| {
                    emitted += chunk.chars().count();
                    on_text(chunk);
                };
                self.stream_once(&mut counting).await
            };
            if reply.is_err() {
                self.preserve_pending_steering();
            }
            let reply = match reply {
                Ok(v) => {
                    self.mark_failover_success();
                    failover_tried.clear();
                    v
                }
                // Local body caps and server tokenizer limits need compaction,
                // including Status errors wrapped in managed-request metrics.
                Err(error @ AgentError::Provider(_)) if matches!(&error, AgentError::Provider(cause) if cause.is_context_limit()) =>
                {
                    let before = modu_provider::client::count_body(
                        &self.build_request(),
                        self.config.protocol,
                    )?
                    .chars;
                    on_text("\n[context limit reached — compacting before one retry]\n");
                    if !self
                        .compact_now(CompactionTrigger::WindowPressure, on_text)
                        .await?
                    {
                        return Err(error);
                    }
                    let request = self.build_request();
                    if modu_provider::client::count_body(&request, self.config.protocol)?.chars
                        >= before
                    {
                        // A verbose/no-op summary cannot justify replaying the rejected request.
                        return Err(error);
                    }
                    // Exactly one smaller retry: another context error propagates to the caller.
                    match self.stream_prepared(request, on_text).await {
                        Ok(reply) => {
                            self.mark_failover_success();
                            failover_tried.clear();
                            reply
                        }
                        // The history is already compacted; a network failure here simply
                        // resends the (smaller) round after the usual backoff.
                        Err(e) if is_network_failure(&e) => {
                            network_failures += 1;
                            let policy = self.config.network_retry;
                            if !policy.allows(network_failures) {
                                return Err(e);
                            }
                            let wait = policy.delay(network_failures);
                            on_text(&format!(
                                "\n[network error after compaction — retrying in {:.0}s (attempt {}): {}]\n",
                                wait.as_secs_f64(),
                                policy.label(network_failures),
                                network_error_summary(&e)
                            ));
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        Err(e) => match self.try_failover(&e, &mut failover_tried, on_text) {
                            FailoverOutcome::Switched => continue,
                            FailoverOutcome::WaitAndSwitched(wait) => {
                                tokio::time::sleep(wait).await;
                                continue;
                            }
                            FailoverOutcome::Exhausted(summary) => {
                                return Err(AgentError::Refused(summary));
                            }
                            FailoverOutcome::NotApplicable => return Err(e),
                        },
                    }
                }
                // 网络类故障（provider 自己的快速重试已用完、请求已发出后超时、流里的
                // server_error/overloaded 事件……）：退避后继续，而不是停下整个任务。
                // 屏幕上有没有东西决定怎么续——重发已经显示过一半的回答，用户会看到两遍。
                Err(e) if is_network_failure(&e) => {
                    network_failures += 1;
                    let policy = self.config.network_retry;
                    if !policy.allows(network_failures) {
                        on_text(&format!(
                            "\n[network error again — stopping after {} automatic recoveries (MODU_NETWORK_RETRY_MAX) · send a message to continue]\n",
                            network_failures - 1
                        ));
                        // 屏幕上已经有半句答案：留下它、说清楚；一个字都没有才是真的失败。
                        if emitted > 0 {
                            break;
                        }
                        return Err(e);
                    }
                    let wait = policy.delay(network_failures);
                    let attempt = policy.label(network_failures);
                    if emitted == 0 {
                        on_text(&format!(
                            "\n[network error before any output — retrying in {:.0}s (attempt {attempt}): {}]\n",
                            wait.as_secs_f64(),
                            network_error_summary(&e)
                        ));
                        self.report_activity(ActivityState::Thinking);
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    on_text(&format!(
                        "\n[connection lost mid-answer — continuing from where it stopped in {:.0}s (attempt {attempt})]\n",
                        wait.as_secs_f64()
                    ));
                    tokio::time::sleep(wait).await;
                    self.record_cut_off_nudge();
                    if self.state.apply(LoopEvent::UserMessage) != LoopAction::CallModel {
                        return Err(AgentError::Refused(
                            "the agent loop would not take the continuation; this is a bug — please report it".into(),
                        ));
                    }
                    continue;
                }
                Err(e) => match self.try_failover(&e, &mut failover_tried, on_text) {
                    FailoverOutcome::Switched => {
                        self.report_activity(ActivityState::Thinking);
                        if emitted > 0 {
                            self.record_cut_off_nudge();
                            if self.state.apply(LoopEvent::UserMessage) != LoopAction::CallModel {
                                return Err(AgentError::Refused(
                                    "the agent loop would not take the continuation; this is a bug — please report it".into(),
                                ));
                            }
                        }
                        continue;
                    }
                    FailoverOutcome::WaitAndSwitched(wait) => {
                        self.report_activity(ActivityState::Thinking);
                        tokio::time::sleep(wait).await;
                        if emitted > 0 {
                            self.record_cut_off_nudge();
                            if self.state.apply(LoopEvent::UserMessage) != LoopAction::CallModel {
                                return Err(AgentError::Refused(
                                    "the agent loop would not take the continuation; this is a bug — please report it".into(),
                                ));
                            }
                        }
                        continue;
                    }
                    FailoverOutcome::Exhausted(summary) => {
                        return Err(AgentError::Refused(summary));
                    }
                    FailoverOutcome::NotApplicable => return Err(e),
                },
            };
            let stream_cut =
                reply.stop_reason.as_deref() == Some(modu_provider::STOP_STREAM_INCOMPLETE);
            if stream_cut {
                // 流在结束标记之前断了（断线、卡住被 read_timeout 判死、流中途 server_error）：
                // 按网络故障计数并退避；续写本身在下面的状态机分支里做。
                network_failures += 1;
            } else {
                // 完整收到一轮回答：网络已经恢复，退避从头算。
                network_failures = 0;
            }
            let assistant_text = reply.text.clone();
            let reasoning = reply.reasoning.clone();
            let mut tool_calls = reply.tool_calls.clone();
            let usage = reply.usage;
            // 截断可发生在任意调用：保留完整 JSON 对象，绝不执行残缺参数。
            let mut dropped_calls = Vec::new();
            if reply.was_cut_off() {
                tool_calls.retain(|call| {
                    let complete = !call.id.is_empty()
                        && !call.name.is_empty()
                        && serde_json::from_str::<serde_json::Value>(&call.arguments)
                            .is_ok_and(|value| value.is_object());
                    if !complete {
                        dropped_calls.push(call.clone());
                    }
                    complete
                });
            }
            collected.push_str(&assistant_text);
            turn_reply_accum.push_str(&assistant_text);
            // Overwrite each round: what remains at loop end is the last round
            final_text.clone_from(&assistant_text);
            // **Accumulate** across iterations: every tool-loop round is real token spend.
            // Must not use merge here — that is overwrite-semantics for two halves of one report;
            // in a loop it would leave only the last round and underestimate the goal budget.
            stats.usage.accumulate(usage);
            if let Some(id) = self.swarm_id {
                let used = stats
                    .usage
                    .prompt_tokens()
                    .saturating_add(stats.usage.output_tokens);
                if let Ok(mut progress) = self.child_progress.lock() {
                    progress.insert(id, used);
                }
                if let Some(structured) = &self.subagent_reporter {
                    structured(SubagentEvent::Usage {
                        id: id.0,
                        tokens: used,
                    });
                } else if let Some(reporter) = &self.progress_reporter {
                    reporter(&format!("\n[subagent #{} usage | {used} tokens]\n", id.0));
                }
            }
            // Hit rate feeds compaction: it decides how much "dropping old content" actually saves per round.
            // See the comment on CompactionPolicy::min_payoff_tokens.
            self.session.observe_cache_with_output(
                usage.input_tokens,
                usage.cache_read_input_tokens,
                usage.cache_creation_input_tokens,
                usage.output_tokens,
            );
            // A read or a write both count as "still in use": entry lifetime is last used,
            // and a read renews it too. Counting only writes would judge a continuously-read prefix
            // about to expire — a wasted prewarm, harmless in direction but pure waste
            if (usage.cache_read_input_tokens > 0 || usage.cache_creation_input_tokens > 0)
                && let Ok(mut at) = self.prefix_touched.lock()
            {
                *at = Some(std::time::Instant::now());
            }

            // Record this assistant round. Even with only tool calls and no text, leave a trace,
            // or tool results lose their issuing round and become orphans at compact time.
            self.record_assistant_native(
                &assistant_text,
                &reasoning,
                &tool_calls,
                if reply.was_cut_off() {
                    &[]
                } else {
                    &reply.native_items
                },
                usage.output_tokens,
            );

            if let Ok(mut journal) = self.steering_journal.lock() {
                for input in &reply.steering_inputs {
                    if let Some(index) = journal.iter().position(|(_, saved)| saved == input) {
                        journal.remove(index);
                    }
                }
            }
            if tool_calls.is_empty() {
                self.record_steering_inputs(&reply.steering_inputs);
                if reply.was_cut_off() {
                    // 已应用输入先从日志扣除，剩余输入按原次数归档，供有界续接使用。
                    self.preserve_pending_steering();
                }
            }
            stats.tool_calls += tool_calls.len() as u32;
            let action = self.state.apply(LoopEvent::ModelResponse { tool_calls });

            if !dropped_calls.is_empty() {
                on_text(
                    "\n[a tool call was cut off mid-arguments — incomplete calls were not executed; retry with smaller calls]\n",
                );
            }
            match action {
                LoopAction::ExecuteTools(calls) => {
                    tools_ran_since_last_nudge = true;
                    consecutive_zero_tool_continues = 0;
                    turn_reply_accum.clear();
                    // Collect every result, then persist: all tool_use in one assistant message must be
                    // answered by all tool_result in **the same** message. Persisting one-by-one would
                    // spawn extra messages with a single result each, and the provider 400s.
                    // This does not conflict with concurrent execution — run concurrent, persist together.
                    let remaining: Vec<_> = calls
                        .iter()
                        .filter(|call| !reply.early_outcomes.iter().any(|o| o.call_id == call.id))
                        .cloned()
                        .collect();
                    let mut available = reply.early_outcomes.clone();
                    available.extend(self.run_tool_batch(&remaining, on_text).await);
                    let outcomes: Vec<_> = calls
                        .iter()
                        .filter_map(|call| available.iter().find(|o| o.call_id == call.id).cloned())
                        .collect();
                    self.record_tool_outcomes(&outcomes);
                    self.record_steering_inputs(&reply.steering_inputs);
                    if reply.was_cut_off() {
                        // 追加输入不能插到调用与结果之间；即使续接预算耗尽也必须保留。
                        self.preserve_pending_steering();
                    }
                    // 必须放在工具结果之后，保持 assistant/tool 配对连续。
                    if !dropped_calls.is_empty() {
                        self.record_tool_cut_off_nudge(&dropped_calls);
                    }
                    match self.state.apply(LoopEvent::ToolsCompleted) {
                        LoopAction::CallModel => {
                            // 工具已配对并归档，断流不能靠不断产生工具调用绕过续接预算。
                            if stream_cut {
                                let policy = self.config.network_retry;
                                if !policy.allows(network_failures) {
                                    on_text(&format!(
                                        "\n[{} again — stopping after {} automatic recoveries (MODU_NETWORK_RETRY_MAX) · send a message to continue]\n",
                                        cut_off_reason(&reply),
                                        network_failures - 1
                                    ));
                                    break;
                                }
                                let wait = policy.delay(network_failures);
                                on_text(&format!(
                                    "\n[{} — continuing in {:.0}s (attempt {})]\n",
                                    cut_off_reason(&reply),
                                    wait.as_secs_f64(),
                                    policy.label(network_failures)
                                ));
                                tokio::time::sleep(wait).await;
                            }
                        }
                        LoopAction::Finish(StopReason::MaxIterations) => {
                            // 只有配置了上限才可能走到这里（默认无上限，见 `MODU_MAX_ROUNDS`）。
                            // 一旦停下就必须说出来：静默 break 只会让屏幕留下一个「成功」的回合，
                            // 会话看着像停了（未运行），而用户不知道发生了什么、也不知道下一步做什么。
                            if let Some(cap) = self.state.limits().max_iterations {
                                on_text(&format!(
                                    "\n[stopped at this request's {cap}-model-call cap, set by MODU_MAX_ROUNDS · send a message to continue]\n"
                                ));
                            }
                            break;
                        }
                        // `ToolsCompleted` never asks for tools (the machine answers it
                        // with `CallModel` or `Finish`); anything else is a stop, and
                        // stopping is the safe reading of an unexpected action.
                        LoopAction::Finish(_) | LoopAction::ExecuteTools(_) | LoopAction::None => {
                            break;
                        }
                    }
                }
                // The state machine does not return CallModel after ModelResponse; if it ever does,
                // "call the model again" is the only coherent reading, so keep looping
                LoopAction::CallModel => continue,
                // **被截断的回答不是最终答案。** 以前它在这里结束整轮：用户看到模型
                // 说到一半停了，计划条还在转，而会话已经空闲——屏幕上看不出发生了什么。
                LoopAction::Finish(StopReason::Completed) if reply.was_cut_off() => {
                    // 即使自动重试耗尽，也保存修复指导，供用户下一次继续使用。
                    if !dropped_calls.is_empty() {
                        self.record_tool_cut_off_nudge(&dropped_calls);
                    }
                    let policy = self.config.network_retry;
                    let may_continue = if stream_cut {
                        policy.allows(network_failures)
                    } else {
                        cut_continues < MAX_CUT_CONTINUES
                    };
                    if may_continue {
                        if stream_cut {
                            let wait = policy.delay(network_failures);
                            on_text(&format!(
                                "\n[{} — continuing in {:.0}s (attempt {})]\n",
                                cut_off_reason(&reply),
                                wait.as_secs_f64(),
                                policy.label(network_failures)
                            ));
                            tokio::time::sleep(wait).await;
                        } else {
                            cut_continues += 1;
                            on_text(&format!(
                                "\n[{} — continuing ({cut_continues}/{MAX_CUT_CONTINUES})]\n",
                                cut_off_reason(&reply)
                            ));
                        }
                        if dropped_calls.is_empty() {
                            self.record_cut_off_nudge();
                        }
                        if self.state.apply(LoopEvent::UserMessage) != LoopAction::CallModel {
                            return Err(AgentError::Refused(
                                "the agent loop would not take the continuation; this is a bug — please report it".into(),
                            ));
                        }
                        continue;
                    }
                    // 预算用完：说清楚为什么停下、下一步能做什么，而不是静静收场
                    if stream_cut {
                        on_text(&format!(
                            "\n[{} again — stopping after {} automatic recoveries (MODU_NETWORK_RETRY_MAX) · send a message to continue]\n",
                            cut_off_reason(&reply),
                            network_failures - 1
                        ));
                    } else {
                        on_text(&format!(
                            "\n[{} again — stopping after {MAX_CUT_CONTINUES} automatic continuations · send a message to continue]\n",
                            cut_off_reason(&reply)
                        ));
                    }
                    break;
                }
                LoopAction::Finish(StopReason::Completed)
                    if self.consume_task_messages() || self.consume_task_completions() =>
                {
                    let _ = self.state.apply(LoopEvent::UserMessage);
                    continue;
                }
                LoopAction::Finish(StopReason::Completed) if self.hands_off_background() => {
                    // Interactive sessions: the turn ends here and the session
                    // layer starts a new one when a child finishes.
                    let running = {
                        let pending = self.pending_background.lock().unwrap();
                        self.detached
                            .lock()
                            .unwrap()
                            .extend(pending.iter().copied());
                        pending.len()
                    };
                    on_text(&format!(
                        "\n[Background agents running: {running} · results arrive automatically when done]\n"
                    ));
                    break;
                }
                LoopAction::Finish(StopReason::Completed) if self.has_pending_work() => {
                    on_text("\n[Collecting unfinished background work before delivery]\n");
                    self.collect_pending_work(on_text).await;
                    if self
                        .config
                        .max_rounds
                        .is_some_and(|cap| stats.iterations >= cap)
                    {
                        return Err(AgentError::Refused("model-call cap reached; background results collected but delivery remains unverified".into()));
                    }
                    let _ = self.state.apply(LoopEvent::UserMessage);
                    continue;
                }
                LoopAction::Finish(StopReason::Completed) => {
                    let max_auto = max_auto_continues();
                    let within_round_cap = self
                        .config
                        .max_rounds
                        .is_none_or(|cap| stats.iterations < cap);
                    if max_auto > 0
                        && within_round_cap
                        && let Some(kind) = modu_core::detect_premature_stop(
                            &turn_reply_accum,
                            self.directives.auto_continue_active(),
                        )
                    {
                        let cap = match kind {
                            modu_core::PrematureStopKind::UnexecutedNextSteps { .. } => max_auto,
                            modu_core::PrematureStopKind::UnfulfilledActionAnnouncement {
                                ..
                            } => modu_core::MAX_ANNOUNCEMENT_RECOVERIES.min(max_auto),
                        };
                        let fp = kind.fingerprint();
                        if consecutive_zero_tool_continues >= 2 {
                            on_text("\n[auto-continue: 模型连续未调用工具，停止自动续跑]\n");
                            break;
                        }
                        if last_premature_fp == Some(fp) && !tools_ran_since_last_nudge {
                            on_text("\n[auto-continue: 建议步骤未推进，停止自动续跑]\n");
                            break;
                        }
                        if auto_continues < cap {
                            auto_continues += 1;
                            if !tools_ran_since_last_nudge {
                                consecutive_zero_tool_continues += 1;
                            }
                            tools_ran_since_last_nudge = false;
                            last_premature_fp = Some(fp);
                            let label = match kind {
                                modu_core::PrematureStopKind::UnexecutedNextSteps { .. } => {
                                    "检测到未执行的建议下一步，按用户授权自动继续执行"
                                }
                                modu_core::PrematureStopKind::UnfulfilledActionAnnouncement {
                                    ..
                                } => "检测到声明立即执行但未调用工具，自动拉起执行",
                            };
                            on_text(&format!(
                                "\n[auto-continue ({auto_continues}/{cap}): {label}]\n"
                            ));
                            let nudge = modu_core::build_auto_continue_nudge(
                                &kind,
                                &self.directives,
                                auto_continues,
                                cap,
                            );
                            self.push_turn(Turn::user(nudge));
                            turn_reply_accum.clear();
                            if self.state.apply(LoopEvent::UserMessage) == LoopAction::CallModel {
                                continue;
                            }
                        } else {
                            on_text(&format!(
                                "\n[auto-continue: 已达本轮自动续跑上限 ({cap}) · 发送消息可继续]\n"
                            ));
                        }
                    }
                    break;
                }
                LoopAction::Finish(_) | LoopAction::None => break,
            }
        }

        // Any stop path (including a configured model-call cap) must not turn
        // unfinished background work into a successful final response.
        if self.job_audit.is_some() && self.has_pending_work() {
            on_text(
                "\n[unfinished: request stopped with pending background work; delivery is not complete]\n",
            );
            return Err(AgentError::Refused(
                "request stopped with pending background work; delivery remains unfinished".into(),
            ));
        }

        // Fold child-agent cost in here rather than once per round, so `stats.usage` looks to
        // the caller like **this drive's full cost** — goal budget and UI stats use it directly
        // and need not remember to add another figure.
        stats.usage.accumulate(self.take_subagent_usage());

        Ok(DriveResult {
            text: collected,
            final_text,
            stats,
        })
    }

    /// Whether this turn may end while background sub-agents still run.
    ///
    /// Only for a root agent in an interactive session that opted in. Not in
    /// the job protocol (delivery must be complete), not inside a goal round
    /// (the reviewer needs the results), not for children (their parent waits
    /// on their answer), and not while a background shell job is pending.
    fn hands_off_background(&self) -> bool {
        self.background_handoff
            && self.swarm_id.is_none()
            && self.job_audit.is_none()
            && self.active_goal.is_none()
            && self.ctx.processes.pending_ids().is_empty()
            && !self.pending_background.lock().unwrap().is_empty()
    }

    /// Session-layer opt-in: persist children next to the session log.
    pub fn set_persist_children(&mut self, enabled: bool) {
        self.persist_children = enabled;
    }

    /// Where this tree keeps child records, if it persists them.
    pub(super) fn children_root(&self) -> Option<PathBuf> {
        if let Some(root) = &self.children_root {
            return Some(root.clone());
        }
        if !self.persist_children {
            return None;
        }
        self.log
            .as_ref()
            .map(|log| log.session_dir().join("children"))
    }

    /// Children the last resume brought back, as frontend updates (once).
    pub fn take_restored_subagents(&mut self) -> Vec<modu_protocol::SubagentUpdate> {
        std::mem::take(&mut self.restored_subagents)
    }

    /// Session-layer opt-in for [`Self::hands_off_background`].
    pub fn set_background_handoff(&mut self, enabled: bool) {
        self.background_handoff = enabled;
    }

    /// Background sub-agents whose results this agent has not received yet.
    pub fn background_pending(&self) -> usize {
        self.pending_background.lock().unwrap().len()
    }

    /// At least one undelivered background sub-agent has settled.
    pub fn background_ready(&self) -> bool {
        let ids: Vec<u64> = self
            .pending_background
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        ids.iter()
            .any(|id| self.background.status(*id).is_ok_and(|s| s.settled))
    }

    /// Wakes on any child settlement, without the agent lock.
    pub fn background_signal(&self) -> crate::background::CompletionSignal {
        self.background.completion_signal()
    }

    /// Hand finished background results to the model and let it act on them:
    /// the turn the session layer starts on its own. `Ok(None)` = nothing was
    /// ready (another turn already took the results).
    pub fn deliver_background<'a>(
        &'a mut self,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<Option<TurnStats>, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            self.cleanup_fence().map_err(AgentError::Refused)?;
            if !self.background_ready() {
                return Ok(None);
            }
            self.begin_user_turn();
            let mut delivered = self.consume_task_completions();
            if !delivered {
                // A direct waiter may have taken the completion event already.
                let ids: Vec<u64> = self
                    .pending_background
                    .lock()
                    .unwrap()
                    .iter()
                    .copied()
                    .collect();
                for id in ids {
                    if let Ok(snapshot) = self.background.status(id)
                        && snapshot.settled
                    {
                        self.deliver_task_completion(&snapshot);
                        delivered = true;
                    }
                }
            }
            if !delivered {
                return Ok(None);
            }
            Ok(Some(self.drive_traced(on_text).await?.stats))
        })
    }

    fn has_pending_work(&self) -> bool {
        !self.pending_background.lock().unwrap().is_empty()
            || !self.background.running_ids().is_empty()
            || !self.ctx.processes.pending_ids().is_empty()
    }

    async fn collect_pending_work(&mut self, on_text: &mut (dyn FnMut(&str) + Send)) {
        if self.consume_task_completions() {
            return;
        }
        let ids: Vec<_> = self
            .pending_background
            .lock()
            .unwrap()
            .iter()
            .copied()
            .collect();
        if !ids.is_empty() {
            loop {
                if let Some(snapshot) = self
                    .background
                    .wait_any(&ids, std::time::Duration::from_secs(60))
                    .await
                {
                    self.deliver_task_completion(&snapshot);
                    self.consume_task_completions();
                    return;
                }
                // A direct waiter may already have consumed the completion event.
                if let Some(snapshot) = ids
                    .iter()
                    .filter_map(|id| self.background.status(*id).ok())
                    .find(|s| s.settled)
                {
                    self.deliver_task_completion(&snapshot);
                    return;
                }
                on_text("[background agents still running]\n");
            }
        }
        for id in self.ctx.processes.pending_ids() {
            loop {
                let call = ToolCall {
                    id: format!("collect-process-{}", crate::persist::new_session_id()).into(),
                    name: "Process".into(),
                    arguments: serde_json::json!({"session_id":id,"action":"poll","wait_ms":60000})
                        .to_string()
                        .into(),
                };
                self.record_assistant("", "", std::slice::from_ref(&call));
                let outcome = self.execute_tool(&call, &mut String::new()).await;
                let finished = !self.ctx.processes.pending_ids().contains(&id) || outcome.is_error;
                // Incremental polling drains output. Every chunk needs its own
                // complete call/result pair, including intermediate running polls.
                self.record_tool_outcomes(&[outcome]);
                if finished {
                    break;
                }
                on_text("[background command still running]\n");
            }
        }
    }

    /// Run one deep-research pass.
    ///
    /// # Why a thin wrapper around the goal loop, not a fixed workflow
    ///
    /// The `workflow` module's own docs say orchestration logic "should be decided by the model
    /// between phases (see the previous phase's result, then decide what the next does), not
    /// pre-written". Research is exactly that shape — what round N+1 searches depends on what
    /// round N found, and a fixed "search twice then write" is the worst research shape.
    ///
    /// So this reuses [`Self::run_goal_inner`]: execute → **independent review** → stop.
    /// The model may fan out investigations with `Task` / `RunWorkflow` inside a round,
    /// or change direction next round from the results. All four stop gates (iteration cap,
    /// total timeout, per-round timeout, budget) are inherited.
    ///
    /// # The deliverable is a **sourced report**, not "a summary"
    ///
    /// That is the only real difference from an ordinary goal loop, and it all lives in the
    /// wording of the objective: every claim must point at a source; without one, go look
    /// or say it is an inference. Without that demand the model easily writes something that
    /// reads smoothly but **cannot be checked** — and unverifiable is the failure research most needs to avoid.
    pub fn run_research<'a>(
        &'a mut self,
        question: &'a str,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<GoalOutcome, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            // The playbook is long and only needs reading once: it rides in the
            // start turn. The objective — repeated in every round's instructions
            // and in the checkpoint — is the question and the delivery rules.
            let playbook = self.research_playbook();
            let objective = research_objective(question);
            let start = GoalStart {
                command: format!("/research {question}"),
                brief: Some(playbook),
            };
            self.run_goal_inner(&objective, Some(start), on_text).await
        })
    }

    /// Guidance for how to research: prefer a skill; without one, use the built-in copy.
    ///
    /// Skills are **overridable**: if the user puts their own version in `.claude/skills/research/`,
    /// that is what should run — that is why the skill mechanism exists.
    fn research_playbook(&self) -> String {
        // A skill only gives a path; the body is read now — same path as `read_skill`
        match self
            .skills
            .get("research")
            .and_then(|s| crate::skills::load_skill_body(s).ok())
        {
            Some(body) => body,
            None => BUILTIN_RESEARCH_PLAYBOOK.to_string(),
        }
    }

    /// 接着上次没跑完的 goal 继续。
    ///
    /// 目标启动时及每轮完成后保存检查点，**被打断时故意不清**——用户按 Esc
    /// 停下、或进程被杀，下次应该能接着跑，而不是从头再来一遍已经做过的部分。
    /// 目标文本也从检查点读：用户不该为了续跑再抄一遍当初那句话。
    ///
    /// 返回 `Ok(None)` = 没有可续的 goal（跑完了、或者从来没跑过）——这是**正常**
    /// 结果，不是错误，前端照实说一句就行。
    /// 检查点里那个还没跑完的 goal 的目标（没有就是 `None`）。
    ///
    /// 前端只问"有没有、是什么"，不读检查点文件——那是后端的内部状态，格式换一次
    /// 所有前端都得跟着改。
    pub fn pending_goal(&self) -> Option<String> {
        self.log.as_ref()?.load_goal().map(|cp| cp.objective)
    }

    /// The goal loop currently driving this agent, if any.
    ///
    /// Stays set when the driving task is aborted (the loop never reaches its own
    /// cleanup), so an interrupt handler can read it **before** settling to tell
    /// the user that a goal — not just a turn — was cancelled.
    pub fn active_goal(&self) -> Option<&str> {
        self.active_goal.as_deref()
    }

    pub async fn resume_goal<'a>(
        &'a mut self,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Result<Option<GoalOutcome>, AgentError> {
        self.cleanup_fence().map_err(AgentError::Refused)?;
        let Some(cp) = self.log.as_ref().and_then(|l| l.load_goal()) else {
            return Ok(None);
        };
        // 不在这里报"接着跑、跑到第几轮"：`run_goal_inner` 认得检查点，它自己会说，
        // 而且说得更准（它才是真正把轮次接上的那一段）。两处各说一遍就是两句
        // 意思差不多的话，用户得先分辨哪句算数。
        let objective = cp.objective.clone();
        self.run_goal_inner(&objective, None, on_text)
            .await
            .map(Some)
    }

    /// Start and drive a goal loop until it is reached or a stop condition fires.
    ///
    /// Unlike [`Self::send`], which is "user says one thing, agent answers one thing",
    /// this method is "user gives a goal, the agent iterates until it is done".
    ///
    /// Each round has two phases: **execute** (the model advances with tools on its own) and **review**
    /// (a separate request that only asks "is it done?"). Review as its own round is deliberate —
    /// letting the executor declare success is letting the candidate mark their own paper.
    pub fn run_goal<'a>(
        &'a mut self,
        objective: &'a str,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<GoalOutcome, AgentError>> + Send + 'a>> {
        Box::pin(self.run_goal_inner(
            objective,
            Some(GoalStart {
                command: format!("/goal {objective}"),
                brief: None,
            }),
            on_text,
        ))
    }

    async fn run_goal_inner(
        &mut self,
        objective: &str,
        start: Option<GoalStart>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<GoalOutcome, AgentError> {
        self.cleanup_fence().map_err(AgentError::Refused)?;
        // Starting a fresh `/goal` or `/goal restart` (not `/goal resume`) supersedes
        // any leftover TODO list from an earlier unrelated task.
        if start.is_some() && self.clear_plan() > 0 {
            on_text("\n[todo: 启动新目标，已自动清理旧任务计划]\n");
        }
        self.active_goal = Some(objective.to_owned());
        self.goal_reviewer = None;
        let outcome = self.drive_goal(objective, start, on_text).await;
        self.active_goal = None;
        self.goal_reviewer = None;
        // A request that failed for good (400, 401, context limit) ends the
        // loop with an error the frontend shows on its own — but not that the
        // checkpoint survived and the goal can be picked up again.
        if let Err(error) = &outcome {
            let billing = matches!(error, AgentError::Provider(cause) if cause.is_billing_or_quota_exhausted());
            self.log_event(
                "goal_failed",
                serde_json::json!({
                    "objective": short_reason(objective),
                    "error": head_and_tail(&error.to_string(), 500),
                    "billing_or_quota_exhausted": billing,
                }),
            );
            if self
                .log
                .as_ref()
                .and_then(|l| l.load_goal())
                .is_some_and(|cp| cp.objective == objective)
            {
                if billing {
                    on_text(
                        "\n[Goal stopped: error — provider balance or quota exhausted; checkpoint kept, switch model with `/model` or top up balance, then run `/goal resume`]\n",
                    );
                } else {
                    on_text(
                        "\n[Goal stopped: error — the request below failed; checkpoint kept, `/goal resume` continues once the cause is fixed]\n",
                    );
                }
            }
        }
        outcome
    }

    /// Drop the unfinished goal's checkpoint (`/goal discard`, `/goal restart`).
    /// Returns what was dropped: its objective and completed rounds.
    pub fn discard_goal(&self) -> Option<(String, u32)> {
        let cp = self.log.as_ref()?.load_goal()?;
        self.clear_goal();
        Some((cp.objective, cp.iterations))
    }

    /// What the last execution round did, from the turns it appended.
    ///
    /// Rotation or compaction can rewrite history mid-round; when the history
    /// is shorter than where the round began, the round is counted as having
    /// done something — a stall stop must never fire on missing information.
    fn goal_round_activity(&self, turns_before: usize) -> RoundActivity {
        let turns: Vec<&Turn> = self.session.turns().collect();
        if turns.len() < turns_before {
            return RoundActivity { mutations: 1 };
        }
        let errored_calls: std::collections::HashSet<&str> = turns[turns_before..]
            .iter()
            .flat_map(|t| t.blocks())
            .filter_map(|b| match b {
                Block::ToolResult {
                    call_id,
                    is_error: true,
                    ..
                } => Some(call_id.as_ref()),
                _ => None,
            })
            .collect();
        let mutations = turns[turns_before..]
            .iter()
            .flat_map(|t| t.blocks())
            .filter(|b| match b {
                Block::ToolCall { id, name, args } => {
                    let call = ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: args.clone(),
                    };
                    // A failed Write/Edit changed nothing; do not let repeated
                    // failing edits defeat stall detection.
                    if matches!(
                        Builtin::from_name(name),
                        Some(Builtin::Write | Builtin::Edit)
                    ) && errored_calls.contains(id.as_ref())
                    {
                        return false;
                    }
                    goal_tool_call_may_mutate(&call)
                }
                _ => false,
            })
            .count();
        RoundActivity { mutations }
    }

    /// Real tool calls and their outputs, newest last, bounded — what the
    /// reviewer judges from instead of the executor's own account.
    /// Every tool call of this session with its real output, oldest first.
    fn goal_evidence_entries(&self) -> Vec<String> {
        let mut calls: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
        let mut entries: Vec<String> = Vec::new();
        for turn in self.session.turns() {
            for block in turn.blocks() {
                match block {
                    Block::ToolCall { id, name, args } => {
                        let headline = match modu_tools::describe_call(name, args) {
                            p if p.is_empty() => name.to_string(),
                            p => format!("{name}({p})"),
                        };
                        calls.insert(id.as_ref(), headline);
                    }
                    Block::ToolResult {
                        call_id,
                        content,
                        is_error,
                    } => {
                        let headline = calls
                            .get(call_id.as_ref())
                            .cloned()
                            .unwrap_or_else(|| "tool".to_string());
                        entries.push(format!(
                            "### {headline}\nstatus: {}\n{}",
                            if *is_error { "error" } else { "ok" },
                            head_and_tail(content, 1600)
                        ));
                    }
                    _ => {}
                }
            }
        }
        entries
    }

    /// Review one goal round. Returns the reviewer's text and the usage it cost.
    ///
    /// The default reviewer is a **separate read-only agent**: fresh context, the
    /// goal, the TODO list, the real tool outputs, and the executor's summary
    /// marked as a claim — plus Read/Search/Glob to check the deliverables. The
    /// old reviewer (same history, no tools) could only take the executor at its
    /// word. `MODU_GOAL_REVIEWER=inline` keeps the old one; it is also the
    /// fallback when no child can be started (quota or depth).
    async fn goal_review(
        &mut self,
        objective: &str,
        claim: &str,
    ) -> Result<(String, Usage), AgentError> {
        self.report_activity(ActivityState::Checking);
        let inline = std::env::var("MODU_GOAL_REVIEWER")
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("inline"));
        if !inline && let Some(reviewed) = self.verify_goal_review(objective, claim).await? {
            return Ok(reviewed);
        }
        let mut instruction = review_instruction(objective);
        if let Some(plan) = self.pending_completed_plan() {
            instruction.push_str("\nAlso verify execution evidence for EVERY TODO below before returning COMPLETE. Missing or failed verification must remain incomplete.\n");
            instruction.push_str(&plan.render());
        }
        self.push_turn(Turn::user(instruction));
        // Captured, not streamed: the reviewer's reasoning is not the answer,
        // and replay drops it anyway — showing it live made the two disagree.
        let mut ignore = |_: &str| {};
        self.review_once(&mut ignore).await
    }

    /// `Ok(None)` = no reviewer could be started; the caller falls back.
    async fn verify_goal_review(
        &mut self,
        objective: &str,
        claim: &str,
    ) -> Result<Option<(String, Usage)>, AgentError> {
        let entries = self.goal_evidence_entries();
        let plan = self.plan().map(|p| p.render());
        // Same reviewer across rounds: its earlier briefs and reads are its
        // cached prefix, and each round only adds what is new. A fresh child
        // per round paid a cold context every time.
        if let Some(mut reviewer) = self.goal_reviewer.take() {
            // Nothing ran, the TODO list and the executor's answer are
            // unchanged: there is nothing new to judge, so the verdict stands
            // (stall detection takes it from there) — no model request. The
            // answer counts: for some goals the reply itself is the deliverable.
            // A reply without a verdict is not reused: asking again may get one.
            if entries.len() == reviewer.seen
                && plan == reviewer.plan
                && claim == reviewer.claim
                && modu_core::parse_verdict(&reviewer.verdict).is_some()
            {
                let verdict = reviewer.verdict.clone();
                self.goal_reviewer = Some(reviewer);
                return Ok(Some((verdict, Usage::default())));
            }
            // Rotate the reviewer itself once its context crosses the worker
            // rotation threshold (62.5%) so a long goal does not grow a single
            // reviewer child to millions of tokens.
            let reviewer_full = modu_core::should_rotate_worker(
                reviewer.agent.session.used_tokens(),
                reviewer.agent.session.window(),
            );
            let id = reviewer
                .agent
                .swarm_id
                .expect("a child agent always has an id");
            let resumed = !reviewer_full
                && self
                    .swarm
                    .lock()
                    .map(|mut swarm| swarm.resume_unmetered(self.swarm_id, id))
                    .unwrap_or(false);
            if resumed {
                let mut slot = ReviewerSlot {
                    swarm: Arc::clone(&self.swarm),
                    generation: Arc::clone(&self.swarm_generation),
                    epoch: self.swarm_epoch,
                    id,
                    state: MemberState::Failed,
                };
                let fresh = &entries[reviewer.seen.min(entries.len())..];
                let brief =
                    goal_review_followup(plan.as_deref(), &render_goal_evidence(fresh), claim);
                reviewer.agent.begin_user_turn();
                reviewer.agent.push_turn(Turn::user(brief));
                let mut quiet = |_: &str| {};
                let drive = reviewer.agent.drive_inner(&mut quiet).await?;
                slot.state = MemberState::Completed;
                reviewer.seen = entries.len();
                reviewer.plan = plan;
                reviewer.claim = claim.to_string();
                reviewer.verdict = drive.final_text.clone();
                self.goal_reviewer = Some(reviewer);
                return Ok(Some((drive.final_text, drive.stats.usage)));
            }
        }
        let Ok(mut child) = self.make_internal_child("goal reviewer") else {
            return Ok(None);
        };
        let remove: Vec<String> = child
            .tools
            .specs()
            .iter()
            .filter(|spec| !GOAL_REVIEWER_TOOLS.contains(&spec.name.as_ref()))
            .map(|spec| spec.name.to_string())
            .collect();
        for name in remove {
            child.tools.remove(&name);
        }
        child.profile = ToolProfile::JobReadOnly;
        child.system_prompt = GOAL_REVIEWER_SYSTEM_PROMPT.to_string();
        child.config.effort = self.config.goal_limits.reviewer_effort.unwrap_or_else(|| {
            if self.config.effort == modu_core::Effort::Max {
                modu_core::Effort::High
            } else {
                self.config.effort
            }
        });
        if let Some(model) = &self.config.goal_limits.reviewer_model {
            child.config.model = model.clone();
        }
        child.tool_catalog = crate::tool_catalog::ToolCatalog::from_env();
        // Narrower tools, different prefix: its own warmth clock.
        child.prefix_touched = Arc::new(Mutex::new(None));
        let id = child.swarm_id.expect("a child agent always has an id");
        // Returned on drop, so a review cut off by the round deadline (this
        // future dropped mid-flight) still gives its swarm slot back.
        let mut slot = ReviewerSlot {
            swarm: Arc::clone(&self.swarm),
            generation: Arc::clone(&self.swarm_generation),
            epoch: self.swarm_epoch,
            id,
            state: MemberState::Failed,
        };
        let brief = goal_review_brief(
            objective,
            plan.as_deref(),
            &render_goal_evidence(&entries),
            claim,
        );
        child.begin_user_turn();
        child.push_turn(Turn::user(brief));
        // `drive_inner`, not `send`: the delivery check in `send` would try to
        // write "missing" output files, which a read-only reviewer cannot do.
        let mut quiet = |_: &str| {};
        let drive = child.drive_inner(&mut quiet).await?;
        slot.state = MemberState::Completed;
        self.goal_reviewer = Some(GoalReviewer {
            agent: Box::new(child),
            seen: entries.len(),
            plan,
            claim: claim.to_string(),
            verdict: drive.final_text.clone(),
        });
        Ok(Some((drive.final_text, drive.stats.usage)))
    }

    async fn drive_goal(
        &mut self,
        objective: &str,
        start: Option<GoalStart>,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<GoalOutcome, AgentError> {
        self.begin_user_turn();
        self.report_activity(ActivityState::Planning);
        // Wire every budget in, or its stop branch is unreachable.
        // Tokens and model time are `Goal`'s job; rounds and wall clock are `LoopBudget`'s —
        // each side catches half: counting only time misses "one request burns the quota";
        // counting only tokens misses "stuck in a loop that spends no tokens".
        let limits = self.config.goal_limits.clone();
        let mut goal = Goal::new(GoalId(1), objective);
        if let Some(budget) = self.config.goal_token_budget {
            goal = goal.with_token_budget(budget);
        }
        if let Some(budget) = limits.time_budget {
            goal = goal.with_time_budget(budget);
        }
        let mut loop_budget = LoopBudget {
            max_iterations: limits.max_iterations,
            timeout: limits.timeout,
            iteration_timeout: limits.iteration_timeout,
            ..LoopBudget::default()
        };
        let mut lp = GoalLoop::new(loop_budget);
        let started = std::time::Instant::now();
        let mut run = GoalRun::default();

        let saved = self.log.as_ref().and_then(|l| l.load_goal());
        let resumed = saved.clone().filter(|cp| cp.objective == objective);
        let resuming = resumed.is_some();
        if let Some(ref cp) = resumed {
            // Every gate is per run: a resumed goal gets a fresh allotment of rounds,
            // like it gets a fresh token/time budget — otherwise a goal stopped at the
            // round cap could never be resumed without editing the environment.
            loop_budget.max_iterations = limits
                .max_iterations
                .map(|max| max.saturating_add(cp.iterations));
            lp = GoalLoop::resume(loop_budget, cp.iterations);
            on_text(&format!(
                "\n[Resuming goal: {} round(s) already done — `/goal restart <objective>` starts over]\n",
                cp.iterations
            ));
        } else {
            // One checkpoint per session: say so when a new goal replaces an
            // unfinished one, instead of losing it silently.
            if let Some(old) = saved {
                on_text(&format!(
                    "\n[Goal replaced: the unfinished goal “{}” ({} round(s)) was discarded]\n",
                    short_reason(&old.objective),
                    old.iterations
                ));
            }
            let command = start
                .as_ref()
                .map(|s| s.command.clone())
                .unwrap_or_else(|| format!("/goal {objective}"));
            let mut text = format!(
                "{GOAL_START_PREFIX}\n{command}\n\n{}",
                goal.render_contract()
            );
            if let Some(brief) = start.and_then(|s| s.brief) {
                text.push_str("\n\n");
                text.push_str(&brief);
            }
            text.push_str(
                "\n\nStart executing this goal. Briefly list a todo plan, then act immediately using available tools.",
            );
            self.push_turn(Turn::user(text));
            // The first execute + review round can take hours. Persist before any
            // awaited work so interruption and provider failure can resume round zero.
            self.save_goal(&crate::persist::GoalCheckpoint::new(objective, 0));
            self.prefetch_named_files(objective).await;
        }

        let mut unparsed_reviews = 0u32;
        // Stall detection: consecutive rounds that changed nothing, completed no
        // TODO item, and drew the same request from the reviewer.
        let mut stalled = 0u32;
        let mut last_reason: Option<String> =
            resumed.as_ref().and_then(|cp| cp.last_reason.clone());
        let mut last_feedback: Option<String> = last_reason.clone();
        loop {
            let iter_started = std::time::Instant::now();

            // The per-round gate is enforced by the deadline below while the round runs;
            // here only the whole-loop clock can already be over.
            if let Some(kind) = lp.check_timeouts(started.elapsed(), std::time::Duration::ZERO) {
                on_text(&goal_stop_line(kind, "the goal time limit was reached"));
                // 掐停**不是**做完：检查点留着，`/goal resume` 才续得动。
                // 只有"做完了"那一条路收检查点（见下面的 `StopKind::Complete`）。
                return Ok(run.outcome(kind, lp.iterations()));
            }
            if lp.begin_iteration().is_err() {
                on_text(&goal_stop_line(
                    StopKind::MaxIterations,
                    "the round cap (MODU_GOAL_MAX_ITERATIONS) was reached",
                ));
                return Ok(run.outcome(StopKind::MaxIterations, lp.iterations()));
            }

            on_text(&goal_round_marker(lp.iterations()));
            let deadline = goal_round_deadline(&limits, started, iter_started);

            // ── rotation check ──
            //
            // Before compaction: rotation is just a re-briefing (no LLM call),
            // while compaction costs a full round-trip and is lossy. With no plan, rotation refuses,
            // and compaction takes over then.
            let rotated =
                modu_core::should_rotate_worker(self.session.used_tokens(), self.session.window())
                    && self.rotate_worker_with_findings(objective, last_feedback.as_deref());
            if rotated {
                on_text(&format!(
                    "\n[Worker session rotated: context at {:.0}%; restarted with goal and plan]\n",
                    ROTATE_REPORT_PERCENT
                ));
            }

            // After every nonterminal review and after a checkpoint resume (round
            // zero included), the next turn must be an execution turn. It carries
            // the latest review findings: the executor acts on them.
            // When worker rotation just seeded this round with the goal, plan and
            // latest review findings, do not append a second back-to-back user turn.
            if !rotated && (resuming || lp.iterations() > 0) {
                let findings = last_feedback
                    .as_deref()
                    .map(|r| format!("\n\nLatest independent review: still needed — {r}"))
                    .unwrap_or_default();
                let ctx_note = self.context_budget_note();
                self.push_turn(Turn::user(format!(
                    "{GOAL_INTERNAL_PREFIX}\n\
                     Continue executing the original goal using the available tools. The review phase has ended; this is an execution turn.\n\n\
                     Goal: {objective}\n\
                     {ctx_note}\n\n\
                     Preserve the full requested scope and honor the latest user instructions in this session. \
                     Use the saved artifacts, checkpoint and review findings to select the next unfinished work. \
                     Reconcile the TODO list with the original deliverables; do not replace execution with another status-only review. \
                     Preserve completed work and its evidence, and do not repeat successful unchanged actions. \
                     If one part is blocked, continue independent work and keep unresolved outcomes truthful. \
                     Act on the remaining work now; a later independent review will determine completion.{findings}"
                )));
            }

            let turns_before = self.session.turns().count();
            let plan_done_before = self.plan().map(|p| p.progress().0);

            // One goal reviewer checks objective and TODO together after this execution.
            // Do not spend an additional model round on a separate TODO review first.
            let Some(drive) = run_until(deadline, self.drive_inner(on_text)).await else {
                return Ok(self.goal_round_timed_out(&run, &lp, on_text).await);
            };
            let drive = drive?;
            let _ = lp.mark_executed();

            let billed = run.add(&drive.stats.usage);
            if !drive.final_text.trim().is_empty() {
                run.final_text = drive.final_text.clone();
            }
            goal.record_usage(billed, iter_started.elapsed());
            goal.tick();
            let activity = self.goal_round_activity(turns_before);
            let plan_advanced = match (plan_done_before, self.plan().map(|p| p.progress().0)) {
                (Some(before), Some(after)) => after > before,
                (None, Some(after)) => after > 0,
                _ => false,
            };

            if goal.status() == GoalStatus::BudgetLimited {
                // "加预算再继续"这句话要能兑现：预算掐停时收掉检查点，
                // `/goal resume` 就只能回一句"没有可续的"，与刚说过的话自相矛盾。
                on_text(&goal_budget_line(&goal));
                return Ok(run.outcome(StopKind::BudgetLimited, lp.iterations()));
            }

            let review_started = std::time::Instant::now();
            let claim = run.final_text.clone();
            // Optional deterministic pre-review gate (`MODU_GOAL_VERIFY_CMD`):
            // catches mechanical regressions/mismatches at zero LLM cost before
            // invoking the independent LLM reviewer.
            let verify_failure = if let Some(cmd) = limits.verify_cmd.as_deref() {
                let Some(gate) = run_until(deadline, self.run_goal_verify_cmd(cmd)).await else {
                    return Ok(self.goal_round_timed_out(&run, &lp, on_text).await);
                };
                gate
            } else {
                None
            };
            let (review_text, review_usage, from_verify_gate) = if let Some(failure) =
                verify_failure
            {
                (
                    format!("{VERDICT_MARKER} incomplete - {failure}"),
                    Usage::default(),
                    true,
                )
            } else {
                let Some(review) = run_until(deadline, self.goal_review(objective, &claim)).await
                else {
                    return Ok(self.goal_round_timed_out(&run, &lp, on_text).await);
                };
                let (text, usage) = review?;
                (text, usage, false)
            };
            let billed = run.add(&review_usage);
            goal.record_usage(billed, review_started.elapsed());
            let verdict = match goal_verdict(&review_text) {
                Some(verdict) => {
                    unparsed_reviews = 0;
                    verdict
                }
                // A reviewer that never emits the marker would otherwise spin the loop
                // forever as "incomplete" with nobody making progress.
                None => {
                    unparsed_reviews += 1;
                    if unparsed_reviews >= MAX_UNPARSED_GOAL_REVIEWS {
                        ReviewVerdict::Blocked
                    } else {
                        on_text(&format!(
                            "\n[Goal review gave no {VERDICT_MARKER} verdict; treating this round as incomplete ({unparsed_reviews}/{MAX_UNPARSED_GOAL_REVIEWS})]\n"
                        ));
                        ReviewVerdict::Incomplete
                    }
                }
            };
            let reason = verdict_reason(&review_text);
            let feedback = format_review_feedback(&review_text, reason.as_deref());
            // The combined reviewer received the pending TODO and its evidence above.
            if verdict == ReviewVerdict::Complete
                && let Some(rendered) = self.commit_completed_plan()
            {
                on_text(&rendered);
            }
            let word = match verdict {
                ReviewVerdict::Complete => "complete",
                ReviewVerdict::Incomplete => "incomplete",
                ReviewVerdict::Blocked => "blocked",
                ReviewVerdict::Failed => "failed",
            };
            self.log_event(
                "goal_review",
                serde_json::json!({
                    "round": lp.iterations() + 1,
                    "verdict": word,
                    "reason": reason,
                    "verify_gate": from_verify_gate,
                    "input_tokens": review_usage.input_tokens,
                    "output_tokens": review_usage.output_tokens,
                    "cache_read_tokens": review_usage.cache_read_input_tokens,
                }),
            );
            on_text(&match &reason {
                Some(r) if verdict != ReviewVerdict::Complete => {
                    format!("\n[Review: {word} — {}]\n", short_reason(r))
                }
                _ => format!("\n[Review: {word}]\n"),
            });

            if let GoalPhase::Finished(kind) = lp.review(verdict) {
                if kind == StopKind::Complete {
                    let open = self.plan().filter(|p| !p.is_complete()).map(|p| {
                        let (done, total) = p.progress();
                        total - done
                    });
                    match open {
                        Some(n) if n > 0 => on_text(&format!(
                            "\n[Goal finished: complete — {n} TODO item(s) were left open; the reviewer judged the goal met without them]\n"
                        )),
                        _ => on_text(&format!("\n[Goal finished: {}]\n", kind.as_str())),
                    }
                    self.clear_goal();
                } else {
                    // Blocked / failed / round cap are not "done": the cause may be fixed
                    // outside the session (a credential, a missing input, a raised cap),
                    // so keep the checkpoint and let `/goal resume` pick it back up.
                    self.save_goal(
                        &crate::persist::GoalCheckpoint::new(objective, lp.iterations())
                            .with_last_reason(reason.clone()),
                    );
                    let reason = if unparsed_reviews >= MAX_UNPARSED_GOAL_REVIEWS {
                        format!(
                            "the reviewer gave no {VERDICT_MARKER} verdict {MAX_UNPARSED_GOAL_REVIEWS} rounds in a row"
                        )
                    } else {
                        reason
                            .clone()
                            .unwrap_or_else(|| "see the review above".to_owned())
                    };
                    on_text(&goal_stop_line(kind, &reason));
                }
                return Ok(run.outcome(kind, lp.iterations()));
            }
            self.save_goal(
                &crate::persist::GoalCheckpoint::new(objective, lp.iterations())
                    .with_last_reason(reason.clone()),
            );

            // ── stall check ──
            //
            // Progress is any of: something changed, a TODO item got done, or the
            // reviewer now asks for something else. None of the three for
            // `stall_rounds` rounds running is spinning in place.
            let new_request = match (&last_reason, &reason) {
                (Some(prev), Some(now)) => !modu_core::reasons_similar(prev, now),
                _ => true,
            };
            if activity.mutations > 0 || plan_advanced || new_request {
                stalled = 0;
            } else {
                stalled += 1;
            }
            last_reason = reason.clone();
            last_feedback = feedback;
            if let Some(limit) = limits.stall_rounds
                && stalled >= limit
            {
                let asking = last_reason.as_deref().map(short_reason).unwrap_or_default();
                on_text(&goal_stop_line(
                    StopKind::Blocked,
                    &format!(
                        "no progress in {limit} consecutive rounds — no file changed, no TODO item completed, and the review kept asking for “{asking}” (MODU_GOAL_STALL_ROUNDS)"
                    ),
                ));
                return Ok(run.outcome(StopKind::Blocked, lp.iterations()));
            }

            if goal.status() == GoalStatus::BudgetLimited {
                on_text(&goal_budget_line(&goal));
                return Ok(run.outcome(StopKind::BudgetLimited, lp.iterations()));
            }
        }
    }

    /// A round ran past the goal deadline: stop it the way an interrupt does
    /// (cancel running tools and children, repair unfinished tool calls), keep the
    /// checkpoint, and report `timeout`.
    async fn goal_round_timed_out(
        &mut self,
        run: &GoalRun,
        lp: &GoalLoop,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> GoalOutcome {
        if let Err(error) = self.interrupt_and_settle().await {
            on_text(&format!("\n[Goal timeout cleanup incomplete: {error}]\n"));
        }
        on_text(&goal_stop_line(
            StopKind::Timeout,
            "the round ran past MODU_GOAL_TIMEOUT_SECS / MODU_GOAL_ITERATION_TIMEOUT_SECS and was interrupted",
        ));
        run.outcome(StopKind::Timeout, lp.iterations())
    }

    /// Stream one request. Returns (text, tool calls, usage).
    async fn stream_once(
        &self,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<ModelReply, AgentError> {
        self.stream_prepared(self.build_request(), on_text).await
    }

    /// Review turn: history is visible, tool calls are disabled.
    /// 评审一次，返回（评审文本，这一轮的用量）。
    ///
    /// 用量要交出来：评审也是打给模型的一次请求，goal 循环的总账里不能少了它。
    async fn review_once(
        &mut self,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(String, Usage), AgentError> {
        if let Some(scope) = self.review_scope.render() {
            let review_tokens = u64::from(modu_core::estimate_tokens(&scope));
            if self.session.used_tokens().saturating_add(review_tokens)
                >= self
                    .session
                    .window()
                    .saturating_sub(u64::from(self.config.output_token_limit()))
            {
                self.compact_now(CompactionTrigger::WindowPressure, on_text)
                    .await?;
            }
        }
        self.report_activity(ActivityState::Checking);
        // 评审不调用工具、不写 history（成功后才归档），所以网络故障或订阅切换时整条重发是安全的；
        // 断流截断的评审文本也不能拿去判定，同样重来。
        let policy = self.config.network_retry;
        let mut network_failures = 0u32;
        let mut failover_tried = std::collections::HashSet::new();
        let ModelReply {
            text,
            reasoning,
            native_items,
            usage,
            ..
        } = loop {
            self.sync_failover_route();
            let req = self.build_review_request();
            let outcome = self
                .stream_prepared_for(req, on_text, crate::telemetry::RequestPurpose::Review)
                .await;
            let cut = matches!(&outcome, Ok(reply)
                if reply.stop_reason.as_deref() == Some(modu_provider::STOP_STREAM_INCOMPLETE));
            match outcome {
                Ok(reply) if !cut => {
                    self.mark_failover_success();
                    break reply;
                }
                Err(error) if !is_network_failure(&error) => {
                    match self.try_failover(&error, &mut failover_tried, on_text) {
                        FailoverOutcome::Switched => continue,
                        FailoverOutcome::WaitAndSwitched(wait) => {
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        FailoverOutcome::Exhausted(summary) => {
                            return Err(AgentError::Refused(summary));
                        }
                        FailoverOutcome::NotApplicable => return Err(error),
                    }
                }
                outcome => {
                    network_failures += 1;
                    if !policy.allows(network_failures) {
                        // 预算耗尽（只在显式设置 MODU_NETWORK_RETRY_MAX 时发生）：沿用旧行为。
                        break outcome?;
                    }
                    if let Ok(reply) = &outcome {
                        self.add_subagent_usage(reply.usage);
                    }
                    let wait = policy.delay(network_failures);
                    on_text(&format!(
                        "\n[review request hit a network error; retrying in {:.0}s (attempt {})]\n",
                        wait.as_secs_f64(),
                        policy.label(network_failures)
                    ));
                    tokio::time::sleep(wait).await;
                }
            }
        };
        self.session.observe_cache_with_output(
            usage.input_tokens,
            usage.cache_read_input_tokens,
            usage.cache_creation_input_tokens,
            usage.output_tokens,
        );
        if (usage.cache_read_input_tokens > 0 || usage.cache_creation_input_tokens > 0)
            && let Ok(mut at) = self.prefix_touched.lock()
        {
            *at = Some(std::time::Instant::now());
        }
        // Keep the review in the audit history for the next reviewer and for debugging, but mark
        // it as harness bookkeeping so a reconnect cannot render it as an assistant answer.
        let archived = format!("{TODO_REVIEW_INTERNAL_PREFIX}\n{text}");
        self.record_assistant_native(
            &archived,
            &reasoning,
            &[],
            &native_items,
            usage.output_tokens,
        );
        if !self.review_scope.complete()
            && parse_todo_review(&text) == Some(TodoReviewVerdict::Complete)
        {
            // Preserve the model's actual verdict above, but do not let it certify coverage
            // when the host knows request evidence was omitted by its bounded archive.
            let notice = "[TODO review: original request archive exceeded bounded coverage; completion remains unverified]";
            self.push_turn(Turn::new(
                Role::System,
                [Block::Text(notice.into())],
                modu_core::estimate_tokens(notice),
            ));
            on_text(notice);
            return Ok((
                "TODO_STATUS: blocked - original request archive exceeded bounded coverage".into(),
                usage,
            ));
        }
        Ok((text, usage))
    }

    fn build_review_request(&self) -> ChatRequest {
        let mut req = self.build_request();
        if let Some(scope) = self.review_scope.render() {
            // Keep the actual review instruction last; do not change normal execution requests
            // or the cached system/tool prefix merely to carry acceptance evidence.
            let at = req.messages.len().saturating_sub(1);
            Arc::make_mut(&mut req.messages).insert(at, ChatTurn::user(scope));
        }
        if self.config.protocol == modu_provider::Protocol::Responses {
            // Responses can forbid calls without changing the cached tool-definition prefix.
            req.responses_options.tool_choice = modu_provider::ResponsesToolChoice::None;
        } else {
            req.tools.clear();
        }
        req
    }

    fn stream_prepared<'a>(
        &'a self,
        req: ChatRequest,
        on_text: &'a mut (dyn FnMut(&str) + Send),
    ) -> Pin<Box<dyn Future<Output = Result<ModelReply, AgentError>> + Send + 'a>> {
        self.stream_prepared_for(req, on_text, crate::telemetry::RequestPurpose::Execute)
    }

    fn stream_prepared_for<'a>(
        &'a self,
        req: ChatRequest,
        on_text: &'a mut (dyn FnMut(&str) + Send),
        purpose: crate::telemetry::RequestPurpose,
    ) -> Pin<Box<dyn Future<Output = Result<ModelReply, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            self.stream_prepared_for_inner(req, on_text, purpose)
                .await
                .map_err(|error| match error {
                    AgentError::Provider(source) => source.with_request_purpose(purpose).into(),
                    other => other,
                })
        })
    }

    fn stream_prepared_for_inner<'a>(
        &'a self,
        req: ChatRequest,
        on_text: &'a mut (dyn FnMut(&str) + Send),
        purpose: crate::telemetry::RequestPurpose,
    ) -> Pin<Box<dyn Future<Output = Result<ModelReply, AgentError>> + Send + 'a>> {
        Box::pin(async move {
            self.cleanup_fence().map_err(AgentError::Refused)?;
            let protocol = self.config.protocol;
            let mut billing = RequestBilling {
                sinks: self.background_billing.clone(),
                usage: Usage::default(),
            };
            let parent = self.swarm_id.and_then(|id| {
                self.swarm
                    .lock()
                    .ok()?
                    .get(id)
                    .map(|r| r.parent.map_or(0, |p| p.0))
            });
            let mut span = self.trace.as_ref().map(|trace| {
                trace.model(
                    self.swarm_id.map_or(0, |id| id.0),
                    parent,
                    crate::telemetry::ModelMeta {
                        model: &req.model,
                        effort: req.effort.as_str(),
                        protocol: protocol.as_str(),
                        endpoint: &self.config.base_url,
                        service_tier: req.responses_options.service_tier.as_deref(),
                    },
                )
            });
            if let Some(span) = &mut span {
                self.trace_context(span);
                span.request_purpose(purpose);
            }
            // 模型实际耗时从这里起算；等本地工具执行（含 early_jobs）不计入。
            let model_started = std::time::Instant::now();
            let mut stream = match self.provider.stream(&req, protocol).await {
                Ok(stream) => stream,
                Err(e) => {
                    if let Some(mut span) = span.take() {
                        if let Some(metrics) = e.failure_metrics() {
                            span.failure_metrics(metrics);
                        }
                        span.finish(crate::telemetry::Outcome::Error);
                    }
                    return Err(e.into());
                }
            };

            let mut text = String::new();
            let mut reasoning = String::new();
            let mut native_items = Vec::new();
            let mut steering_inputs = Vec::new();
            let mut pending: std::collections::HashMap<String, PendingTool> =
                std::collections::HashMap::new();
            let mut tool_order = Vec::new();
            let mut current: Option<String> = None;
            let mut usage = Usage::default();
            let mut stop_reason: Option<String> = None;
            let mut stream_interrupted = false;
            // 提供方在流首报告本地排队 / 限流等待，这部分不是模型运行时间。
            let mut admission_wait_ms: u64 = 0;

            // Futures stay scoped to the stream: cancellation drops pending work and its grants.
            // Only read-only tools may run early; an earlier mutation is an ordering barrier.
            let mut early_jobs: futures::stream::FuturesUnordered<EarlyToolFuture<'_>> =
                futures::stream::FuturesUnordered::new();
            let mut early_ids = std::collections::HashSet::new();
            let mut early_outcomes = Vec::new();
            loop {
                let event = tokio::select! {
                    event = stream.next() => match event { Some(event) => event, None => break },
                    Some((sink, outcome)) = early_jobs.next(), if !early_jobs.is_empty() => {
                        on_text(&sink);
                        early_outcomes.push(outcome);
                        continue;
                    }
                };
                let event = match event {
                    Ok(event) => event,
                    Err(e) => {
                        if purpose == crate::telemetry::RequestPurpose::Execute
                            && is_recoverable_stream_interruption(&e)
                        {
                            if let Some(span) = &mut span
                                && let Some(metrics) = e.failure_metrics()
                            {
                                span.failure_metrics(metrics);
                            }
                            stop_reason = Some(modu_provider::STOP_STREAM_INCOMPLETE.to_string());
                            stream_interrupted = true;
                            break;
                        }
                        if let Some(mut span) = span.take() {
                            if let Some(metrics) = e.failure_metrics() {
                                span.failure_metrics(metrics);
                            }
                            span.finish(crate::telemetry::Outcome::Error);
                        }
                        return Err(e.into());
                    }
                };
                if !matches!(
                    event,
                    StreamEvent::RequestMetrics { .. } | StreamEvent::AdmissionMetrics { .. }
                ) && let Some(span) = &mut span
                {
                    span.first_event();
                }
                match event {
                    StreamEvent::AdmissionMetrics {
                        queue_wait_ms,
                        pacing_wait_ms,
                    } => {
                        admission_wait_ms = admission_wait_ms
                            .saturating_add(queue_wait_ms)
                            .saturating_add(pacing_wait_ms);
                        if let Some(span) = &mut span {
                            span.admission_metrics(queue_wait_ms, pacing_wait_ms);
                        }
                    }
                    StreamEvent::RequestMetrics {
                        transport,
                        request_bytes,
                        request_chars,
                        retries,
                        headers_ms,
                    } => {
                        if let Some(span) = &mut span {
                            span.provider_metrics(
                                transport,
                                request_bytes,
                                request_chars,
                                retries,
                                headers_ms,
                            );
                        }
                    }
                    StreamEvent::TextDelta(t) => {
                        if let Some(span) = &mut span {
                            span.first_text();
                        }
                        text.push_str(&t);
                        on_text(&t);
                    }
                    StreamEvent::ReasoningDelta(t) => reasoning.push_str(&t),
                    StreamEvent::NativeResponseItem(item) => native_items.push(Arc::from(item)),
                    StreamEvent::ResponseId(_) => {}
                    StreamEvent::SteeringAccepted { .. } => {}
                    StreamEvent::SteeringApplied { input, .. } => {
                        // The provider also inserts the native user item at the exact response boundary.
                        // Keep a readable generic fallback when switching to another provider.
                        steering_inputs.push(input);
                        stop_reason = None;
                    }
                    StreamEvent::SteeringFailed { message, .. } => {
                        if let Some(span) = span.take() {
                            span.finish(crate::telemetry::Outcome::Error);
                        }
                        return Err(AgentError::Refused(format!(
                            "Native steering failed: {message}. The user update is retained for continuation."
                        )));
                    }
                    StreamEvent::AsyncToolCall {
                        id,
                        name,
                        arguments,
                    } => {
                        let safe_name = |name: &str| {
                            matches!(
                                name,
                                "Read"
                                    | "ReadMany"
                                    | "Skill"
                                    | "WebSearch"
                                    | "WebFetch"
                                    | "Search"
                                    | "Glob"
                            )
                        };
                        let eligible = req.responses_options.async_tool_calls
                            && safe_name(&name)
                            && req.tools.iter().any(|tool| tool.name.as_ref() == name)
                            && tool_order
                                .iter()
                                .take_while(|prior| *prior != &id)
                                .all(|prior| {
                                    pending.get(prior).is_some_and(|tool| safe_name(&tool.name))
                                })
                            && serde_json::from_str::<serde_json::Value>(&arguments)
                                .is_ok_and(|value| value.is_object());
                        if eligible && early_ids.insert(id.clone()) {
                            let call = ToolCall {
                                id: id.clone().into(),
                                name: name.clone().into(),
                                arguments: arguments.clone().into(),
                            };
                            // A complete item is authoritative, including gateways that omit argument deltas.
                            if !pending.contains_key(&id) {
                                tool_order.push(id.clone());
                            }
                            pending.insert(
                                id.clone(),
                                PendingTool {
                                    id,
                                    name,
                                    args: arguments,
                                },
                            );
                            self.report_tool_started(&call);
                            on_text(&format!("\n⚙ {}\n", tool_headline(&call)));
                            early_jobs.push(Box::pin(async move {
                                let mut sink = String::new();
                                let outcome = self.execute_tool(&call, &mut sink).await;
                                (sink, outcome)
                            }));
                        }
                    }
                    StreamEvent::ToolUseStart { id, name } => {
                        let tool = pending.entry(id.clone()).or_insert_with(|| {
                            tool_order.push(id.clone());
                            PendingTool {
                                id: id.clone(),
                                name: String::new(),
                                args: String::new(),
                            }
                        });
                        if !name.is_empty() {
                            tool.name = name;
                        }
                        current = Some(id);
                    }
                    StreamEvent::ToolUseSelect { id } => {
                        if !pending.contains_key(&id) {
                            if let Some(span) = span.take() {
                                span.finish(crate::telemetry::Outcome::Error);
                            }
                            return Err(AgentError::Provider(modu_provider::ClientError::Parse(
                                "tool argument delta selected an unknown call".into(),
                            )));
                        }
                        current = Some(id);
                    }
                    StreamEvent::ToolInputDelta(frag) => {
                        if let Some(id) = current.as_ref()
                            && !early_ids.contains(id)
                            && let Some(tool) = pending.get_mut(id)
                        {
                            tool.args.push_str(&frag);
                        }
                    }
                    StreamEvent::Usage(u) => {
                        usage.merge(u);
                        billing.usage = usage;
                        if let Some(span) = &mut span {
                            span.usage(
                                usage.prompt_tokens(),
                                usage.output_tokens,
                                usage.cache_read_input_tokens,
                            );
                        }
                    }
                    StreamEvent::BlockStop => {}
                    // 停止原因**不能丢**：它说这次回答是"说完了"还是"被截断了"。
                    // Anthropic 会先发带 `stop_reason` 的 `message_delta`、再发一个
                    // 不带原因的 `message_stop`，所以只记**有值的那个**，别让后面的
                    // `None` 把真话覆盖掉。
                    StreamEvent::Done {
                        stop_reason: reason,
                    } => {
                        if reason.is_some() {
                            stop_reason = reason;
                        }
                    }
                    StreamEvent::ProviderError { kind, message } => {
                        if purpose == crate::telemetry::RequestPurpose::Execute
                            && transient_provider_error(&kind)
                        {
                            if text.is_empty()
                                && reasoning.is_empty()
                                && native_items.is_empty()
                                && pending.is_empty()
                                && early_jobs.is_empty()
                                && early_outcomes.is_empty()
                            {
                                if let Some(span) = span.take() {
                                    span.finish(crate::telemetry::Outcome::Error);
                                }
                                return Err(AgentError::TransientProvider(format!(
                                    "provider error [{kind}]: {message}"
                                )));
                            }
                            // Replaying a partially emitted answer could duplicate text or
                            // tool effects. Preserve it and use the bounded continuation.
                            on_text("\n[provider server error mid-answer — continuing]\n");
                            stop_reason = Some(modu_provider::STOP_STREAM_INCOMPLETE.to_string());
                            stream_interrupted = true;
                            break;
                        }
                        if let Some(span) = span.take() {
                            span.finish(crate::telemetry::Outcome::Error);
                        }
                        return Err(AgentError::Provider(modu_provider::ClientError::Parse(
                            format!("provider error [{kind}]: {message}"),
                        )));
                    }
                }
            }
            if let Some(mut span) = span {
                span.tools(
                    tool_order
                        .iter()
                        .filter_map(|id| pending.get(id))
                        .flat_map(|tool| response_tool_names(&tool.name, &tool.args)),
                );
                span.finish(if stream_interrupted {
                    crate::telemetry::Outcome::Error
                } else {
                    crate::telemetry::Outcome::Success
                });
            }
            // 模型流到此结束；先定格模型耗时。下面等待仍在跑的 early_jobs 属于本地
            // 工具执行，不能算进模型运行时间。admission_wait_ms 是提供方上报的排队 /
            // 限流等待，同样要扣掉，剩下的才是模型请求真正运行的时间。
            let model_elapsed_ms = model_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
            usage.model_ms = model_elapsed_ms.saturating_sub(admission_wait_ms);
            while let Some((sink, outcome)) = early_jobs.next().await {
                on_text(&sink);
                early_outcomes.push(outcome);
            }
            let tool_calls = tool_order
                .into_iter()
                .filter_map(|id| pending.remove(&id))
                .map(PendingTool::finish)
                .collect();

            Ok(ModelReply {
                text,
                reasoning,
                native_items,
                tool_calls,
                early_outcomes,
                steering_inputs,
                usage,
                stop_reason,
            })
        })
    }

    fn native_origin(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        for value in [
            &self.config.base_url,
            &self.config.model,
            &self.config.api_key,
            self.config.auth_mode.as_str(),
        ] {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value.as_bytes());
        }
        // Subscription credentials may rotate. Bind encrypted state to the current account.
        if self.config.auth_mode == modu_provider::AuthMode::CodexSubscription
            && let Ok(credentials) = modu_provider::load_codex_credentials()
        {
            hash.update(
                credentials
                    .account_id
                    .as_deref()
                    .unwrap_or(&credentials.access_token)
                    .as_bytes(),
            );
        }
        format!("{:x}", hash.finalize())
    }

    /// Build a protocol-agnostic request. Wire format is translated by the provider layer.
    fn build_request(&self) -> ChatRequest {
        self.build_request_limited(None)
    }

    /// The request for the first `upto` turns of history (all when `None`).
    /// A prefix of what `build_request` sends, byte for byte — the in-place
    /// summary relies on that to read the conversation from cache.
    fn build_request_limited(&self, upto: Option<usize>) -> ChatRequest {
        // Self-check tool pairing before send. These errors make the provider 400,
        // and the message index in the error is hard to map to local history, so debug is painful.
        // Debug builds only; release does not pay for this.
        #[cfg(debug_assertions)]
        {
            let turns: Vec<&Turn> = self.session.turns().collect();
            if let Err(e) = modu_core::validate_tool_pairing(&turns) {
                eprintln!("[assembly self-check] message sequence is invalid: {e}");
            }
        }

        let mut req = self.build_request_prefix();

        // Explicit page requests must return their requested range without recursively
        // replacing it with another preview. Original history is never rewritten.
        let page_calls: std::collections::HashSet<_> = self
            .session
            .turns()
            .flat_map(|turn| turn.blocks())
            .filter_map(|block| match block {
                Block::ToolCall { id, name, .. } if name.as_ref() == "TaskControl" => {
                    Some(id.clone())
                }
                _ => None,
            })
            .collect();
        let native_origin = self.native_origin();
        // Generic User copies retain instruction priority after provider/model switches.
        // On native replay omit only copies whose original native user item still exists.
        let mut represented_users: std::collections::HashMap<String, usize> = Default::default();
        for turn in self.session.turns().take(upto.unwrap_or(usize::MAX)) {
            let mut omit_copy = false;
            for block in turn.blocks() {
                let Block::NativeResponse(raw) = block else {
                    continue;
                };
                let Some(info) = self.native_info(raw) else {
                    continue;
                };
                if info.origin.as_deref() != Some(native_origin.as_str()) {
                    continue;
                }
                if info.is_user {
                    if let Some(input) = &info.user_input {
                        *represented_users.entry(input.clone()).or_default() += 1;
                    }
                } else if self.config.protocol == modu_provider::Protocol::Responses
                    && info.steering_copy_true
                    && let Some(count) = info
                        .steering_text
                        .as_ref()
                        .and_then(|text| represented_users.get_mut(text))
                    && *count > 0
                {
                    *count -= 1;
                    omit_copy = true;
                }
            }
            if omit_copy {
                continue;
            }
            let role = match turn.role() {
                Role::Assistant => ChatRole::Assistant,
                // Tool results are user-role on Anthropic; OpenAI gives them their own role.
                // Each protocol's to_wire absorbs that; keep the semantics accurate here.
                Role::Tool => ChatRole::Tool,
                Role::System | Role::User => ChatRole::User,
            };
            let blocks = turn
                .blocks()
                .iter()
                .filter_map(|b| {
                    if let Block::NativeResponse(raw) = b {
                        let info = self.native_info(raw)?;
                        if info.steering_copy_present
                            || info.origin.as_deref() != Some(native_origin.as_str())
                        {
                            return None;
                        }
                        return Some(ChatBlock::NativeResponse(info.stripped.clone()?));
                    }
                    Some(match b {
                        // All `Arc::clone`: blocks in the session are already `Arc<str>`,
                        // so assembly only bumps refcounts. Copying would mean a 670k-token history
                        // exists twice at send time, and the request is **alive for the whole round** —
                        // 100 tasks measured +367 MB extra (see xtask mem-probe).
                        Block::Text(t) => ChatBlock::Text(Arc::clone(t)),
                        Block::Reasoning(t) => ChatBlock::Reasoning(Arc::clone(t)),
                        Block::NativeResponse(_) => unreachable!("handled above"),
                        Block::Image { media_type, data } => ChatBlock::Image {
                            media_type: media_type.clone(),
                            data: Arc::clone(data),
                        },
                        Block::ToolCall { id, name, args } => ChatBlock::ToolCall {
                            id: Arc::clone(id),
                            name: Arc::clone(name),
                            args: Arc::clone(args),
                        },
                        Block::ToolResult {
                            call_id,
                            content,
                            is_error,
                        } => ChatBlock::ToolResult {
                            call_id: Arc::clone(call_id),
                            content: if page_calls.contains(call_id) {
                                Arc::clone(content)
                            } else {
                                self.bounded_tool_content(content)
                            },
                            is_error: *is_error,
                        },
                    })
                })
                .collect();
            req.push(ChatTurn { role, blocks });
        }

        // An explicitly prepended first step ("before anything else, Glob
        // pattern=…"). The tool table and system prompt stay exactly as every
        // other request has them — narrowing them made this one request miss
        // the whole cached prefix — so the step is stated at the tail and
        // enforced where calls execute (`prepended_gate_violation`).
        if upto.is_some() {
            return req;
        }
        let pending = self
            .pending_prepended_first_tool()
            .filter(|(tool, _)| req.tools.iter().any(|spec| spec.name.as_ref() == *tool));
        if let Some((tool, args)) = &pending
            && let Some(last) = Arc::make_mut(&mut req.messages).last_mut()
        {
            last.blocks
                .push(ChatBlock::Text(prepended_step_note(tool, args).into()));
        }
        *self.prepended_gate.lock().unwrap() = pending;

        req
    }

    /// What request assembly needs from one stored native response item,
    /// parsed once per item rather than twice per item per round (a long
    /// Responses session re-parsed and re-serialized its whole native history
    /// on every request).
    fn native_info(&self, raw: &Arc<str>) -> Option<Arc<NativeInfo>> {
        let key = Arc::as_ptr(raw) as *const u8 as usize;
        let mut cache = self.native_cache.lock().unwrap();
        if let Some((_, info)) = cache.get(&key) {
            return Some(Arc::clone(info));
        }
        let mut value: serde_json::Value = serde_json::from_str(raw).ok()?;
        let origin = value["_modu_origin"].as_str().map(str::to_owned);
        let user_input = (value["role"] == "user").then(|| {
            value["content"].as_array().map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<String>()
            })
        });
        let steering_copy_present = value.get("_modu_steering_copy").is_some();
        let steering_copy_true = value["_modu_steering_copy"] == true;
        let steering_text = value["text"].as_str().map(str::to_owned);
        let stripped = match value.as_object_mut() {
            Some(object) => {
                object.remove("_modu_origin");
                Some(Arc::from(value.to_string()))
            }
            None => None,
        };
        let info = Arc::new(NativeInfo {
            is_user: user_input.is_some(),
            user_input: user_input.flatten(),
            steering_copy_present,
            steering_copy_true,
            steering_text,
            stripped,
            origin,
        });
        // Bounded: entries whose item left the history (compaction) go.
        if cache.len() >= 4096 {
            cache.retain(|_, (keep, _)| Arc::strong_count(keep) > 1);
        }
        cache.insert(key, (Arc::clone(raw), Arc::clone(&info)));
        Some(info)
    }

    /// `Some(reason)` when `call` must not run because the prepended first
    /// step has not happened yet. A call that *is* that step opens the gate.
    fn prepended_gate_violation(&self, call: &ToolCall) -> Option<String> {
        let mut gate = self.prepended_gate.lock().unwrap();
        let (tool, args) = gate.as_ref()?;
        match prepended_call_violation(call, tool, args) {
            None => {
                *gate = None;
                None
            }
            Some(reason) => Some(reason),
        }
    }

    fn latest_task_requested_root_artifacts(&self) -> Vec<String> {
        self.session
            .turns()
            .filter(|turn| turn.role() == Role::User)
            .filter_map(|turn| {
                turn.blocks().iter().find_map(|block| match block {
                    Block::Text(text) if !text.starts_with(TODO_REVIEW_INTERNAL_PREFIX) => {
                        Some(text.as_ref())
                    }
                    _ => None,
                })
            })
            .last()
            .map(requested_root_artifacts)
            .unwrap_or_default()
    }

    fn missing_requested_root_artifacts(&self) -> Vec<String> {
        self.latest_task_requested_root_artifacts()
            .into_iter()
            .filter(|path| !self.ctx.cwd.join(path).is_file())
            .collect()
    }

    fn pending_prepended_first_tool(&self) -> Option<(&'static str, Vec<String>)> {
        let turns: Vec<&Turn> = self.session.turns().collect();
        let latest_user = turns.iter().rposition(|turn| turn.role() == Role::User)?;
        if turns[latest_user + 1..]
            .iter()
            .any(|turn| turn.role() == Role::Assistant)
        {
            return None;
        }
        let text = turns[latest_user]
            .blocks()
            .iter()
            .find_map(|block| match block {
                Block::Text(text) => Some(text.as_ref()),
                _ => None,
            })?;
        let tool = prefetch::prepended_first_tool(text)?;
        self.tools.get(tool)?;
        let args = match tool {
            "ReadMany" => prefetch::prepended_readmany_paths(text, &self.ctx.cwd),
            "Glob" => prefetch::prepended_glob_pattern(text).into_iter().collect(),
            _ => Vec::new(),
        };
        Some((tool, args))
    }

    /// Assemble only the frozen prefix. Prewarm runs while parent tool calls
    /// are still pending, and never sends that intermediate conversation.
    fn build_request_prefix(&self) -> ChatRequest {
        let mut req = ChatRequest::new(
            self.config.model.clone(),
            {
                let hint = self.tool_catalog.hint(&self.tool_specs());
                if hint.is_empty() {
                    self.system_prompt.clone()
                } else {
                    format!("{}\n\n{hint}", self.system_prompt)
                }
            },
            self.config.cache,
        );
        req.tools = self.tool_catalog.visible(&self.tool_specs());
        // Connected MCP servers' own instructions (`initialize`):
        // after the harness prompt, one section per server.
        if self.mcp_active().is_some() {
            let instructions = self.mcp_view().1;
            if !instructions.is_empty() {
                req.system = format!(
                    "{}\n\n# MCP server instructions\n\n{instructions}",
                    req.system
                )
                .into();
            }
        }
        req.cache_key = self.cache_key.clone();
        self.configure_request_policy(&mut req, self.transport_session.clone(), false);
        req
    }

    fn configure_request_policy(&self, req: &mut ChatRequest, session: Arc<str>, auxiliary: bool) {
        req.lane = self.lane;
        req.max_tokens = self.config.output_token_limit();
        req.effort = self.config.effort;
        req.strip_prior_reasoning = self
            .config
            .goal_limits
            .strip_prior_reasoning
            .unwrap_or(self.active_goal.is_some());
        req.responses_options.session_id = Some(session);
        req.responses_options.transport = self.config.responses_transport;
        req.responses_options.verbosity = self.config.responses_verbosity.clone();
        req.responses_options.parallel_tool_calls = self.config.responses_parallel_tool_calls;
        req.responses_options.async_tool_calls =
            !auxiliary && self.config.responses_async_enabled();
        req.responses_options.steering = !auxiliary && self.config.responses_steering_enabled();
        req.responses_options.service_tier = self.config.responses_service_tier.clone();
        req.configure_endpoint(&self.config.base_url);
    }

    /// Record the harness's "keep going" turn.
    ///
    /// It is a **user** turn because that is the only role a request may end
    /// with — but it is not something the person typed, so its text is
    /// bracketed and `transcript::SYSTEM_PREFIXES` files it under bookkeeping
    /// when the history is replayed.
    ///
    /// Recording it at all (rather than silently re-asking) is what makes the
    /// continuation understandable later: without it the history shows an
    /// assistant message that stops mid-sentence with no explanation of why the
    /// next one carries on.
    fn record_cut_off_nudge(&mut self) {
        let nudge = "[answer cut off — continue from exactly where it stopped. \
                     Do not repeat what you already wrote.]";
        let tokens = modu_core::estimate_tokens(nudge);
        self.push_turn(Turn::new(
            Role::User,
            vec![Block::Text(nudge.into())],
            tokens,
        ));
    }

    fn record_tool_cut_off_nudge(&mut self, dropped: &[ToolCall]) {
        let calls = dropped
            .iter()
            .map(|call| format!("{} ({})", call.name, call.id))
            .collect::<Vec<_>>()
            .join(", ");
        let limit = self.config.output_token_limit();
        let chunk_budget = if limit == 0 {
            2048
        } else {
            (limit / 4).clamp(1, 2048)
        };
        let limit_description = if limit == 0 {
            "the provider default".to_string()
        } else {
            format!("{limit} tokens")
        };
        let nudge = format!(
            "[answer cut off — these incomplete tool calls were not executed: {calls}. \
             Do not continue the missing JSON fragment. Reissue complete, smaller tool calls. \
             The request output limit is {} including reasoning; target at most \
             {chunk_budget} tokens of tool arguments per response, reducing further if cut off again. \
             For large files, inspect existing content, then create/append or edit in small chunks; \
             use smaller shell commands instead of one large heredoc. \
             Do not repeat completed tool calls or overwrite existing work blindly. \
             Preserve all task requirements: splitting work must not omit calculations, sheets, \
             evidence, or validation. Verify the assembled files and outputs before marking the plan complete.]",
            limit_description,
        );
        let tokens = modu_core::estimate_tokens(&nudge);
        self.push_turn(Turn::new(
            Role::User,
            vec![Block::Text(nudge.into())],
            tokens,
        ));
    }

    fn record_assistant(&mut self, text: &str, reasoning: &str, tool_calls: &[ToolCall]) {
        self.record_assistant_native(text, reasoning, tool_calls, &[], 0);
    }

    fn record_assistant_native(
        &mut self,
        text: &str,
        reasoning: &str,
        tool_calls: &[ToolCall],
        native: &[Arc<str>],
        output_tokens: u64,
    ) {
        // 工具参数截断后可能只剩推理；没有正文/工具的回合不能进入请求历史。
        if text.is_empty() && tool_calls.is_empty() && native.is_empty() {
            return;
        }
        let origin = self.native_origin();
        let mut blocks: Vec<Block> = native
            .iter()
            .filter_map(|raw| {
                let mut value: serde_json::Value = serde_json::from_str(raw).ok()?;
                value
                    .as_object_mut()?
                    .insert("_modu_origin".into(), origin.clone().into());
                Some(Block::NativeResponse(value.to_string().into()))
            })
            .collect();
        if !reasoning.is_empty() {
            blocks.push(Block::Reasoning(reasoning.into()));
        }
        if !text.is_empty() {
            blocks.push(Block::Text(text.into()));
        }
        for c in tool_calls {
            blocks.push(Block::ToolCall {
                id: c.id.clone(),
                name: c.name.clone(),
                args: c.arguments.clone(),
            });
        }
        if blocks.is_empty() {
            return; // empty response produces no turn, or it would pollute history
        }
        let estimated_tokens = modu_core::estimate_tokens(text)
            .saturating_add(modu_core::estimate_tokens(reasoning))
            .saturating_add(
                tool_calls
                    .iter()
                    .map(|c| modu_core::estimate_tokens(&c.arguments))
                    .sum::<u32>(),
            );
        let tokens = if output_tokens > 0 {
            output_tokens.min(u32::MAX as u64) as u32
        } else {
            estimated_tokens
        };
        self.push_turn(Turn::new(Role::Assistant, blocks, tokens));
    }

    /// Record the result of one tool-execution round.
    ///
    /// **Must persist as a batch**: one assistant message can issue several tool calls, and the
    /// protocol requires their results to appear in the same message. Persisting one-by-one would
    /// put the second and later results in a new message, and the provider would reject the
    /// whole request with
    /// "tool_use ids were found without tool_result blocks immediately after".
    fn record_tool_outcomes(&mut self, outcomes: &[ToolOutcome]) {
        if outcomes.is_empty() {
            return;
        }
        let mut blocks: Vec<Block> = outcomes
            .iter()
            .map(|o| Block::ToolResult {
                call_id: o.call_id.clone(),
                content: o.content.clone(),
                is_error: o.is_error,
            })
            .collect();
        // 图跟在**同一个**工具回合里：Anthropic 的 `tool_result` 必须紧接在 `tool_use`
        // 之后，把图放进同一轮消息（排在 tool_result 后面）是它允许的形状；OpenAI 那边
        // 由 provider 拆成"tool 消息 + 带图的 user 消息"。
        let mut images = 0usize;
        for o in outcomes {
            for image in &o.images {
                blocks.push(Block::Image {
                    media_type: image.media_type.clone(),
                    data: image.data.clone(),
                });
                images += 1;
            }
        }
        let mut tokens: u32 = outcomes
            .iter()
            .map(|o| modu_core::estimate_tokens(&o.content) as u32)
            .sum();
        // 每张图按 1024 token 记账，与用户附件那条路同一个口径（见 `send_with_images`）：
        // 少记会让上下文预算失真，多记只是保守
        tokens = tokens.saturating_add(images as u32 * 1024);
        self.push_turn(Turn::new(Role::Tool, blocks, tokens));
    }

    /// Pick the most specific phase represented by a tool batch. A batch can
    /// run concurrently, so one label is chosen for the batch; the priority
    /// keeps web research and validation visible over the generic fallback.
    fn activity_for_tools(calls: &[ToolCall]) -> ActivityState {
        let mut has_check = false;
        let mut has_plan = false;
        for call in calls {
            let name = call.name.to_ascii_lowercase();
            let args = call.arguments.to_ascii_lowercase();
            let haystack = format!("{name} {args}");
            if ["search", "web", "fetch", "browser", "research"]
                .iter()
                .any(|needle| haystack.contains(needle))
            {
                return ActivityState::Searching;
            }
            if [
                "check", "test", "lint", "review", "verify", "validate", "build", "compile",
            ]
            .iter()
            .any(|needle| haystack.contains(needle))
            {
                has_check = true;
            }
            if ["plan", "workflow", "goal"]
                .iter()
                .any(|needle| haystack.contains(needle))
            {
                has_plan = true;
            }
        }
        if has_check {
            ActivityState::Checking
        } else if has_plan {
            ActivityState::Planning
        } else {
            ActivityState::Working
        }
    }

    /// Execute a batch of tool calls, returning results **in the same order as `calls`**.
    ///
    /// Run concurrent when the whole batch is parallel-safe, otherwise serial. **This is the
    /// premise of fan-out**: a parent that wants several children at once relies on this.
    /// It used to `await` per call, so even several Task in one message ran one after another —
    /// `SwarmLimits::max_concurrent` was never actually reached.
    async fn run_tool_batch(
        &self,
        calls: &[ToolCall],
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Vec<ToolOutcome> {
        self.report_activity(Self::activity_for_tools(calls));
        // Broadcast headlines first: they can be computed without executing, so the user immediately
        // sees "what it will do" without waiting for the whole batch — a batch of children can run
        // for minutes, and without this the UI is blank. Emit in original order so it reads as requested.
        for call in calls {
            self.report_tool_started(call);
            on_text(&format!("\n⚙ {}\n", tool_headline(call)));
        }

        let mut outcomes = Vec::with_capacity(calls.len());
        for calls in tool_batch_groups(calls) {
            if batch_is_concurrent(calls) {
                // Several `Task` in one batch is the same thing as in-phase workflow fan-out —
                // children also share the parent's tool table and system prompt. So they need the same
                // expiry check (usually skipped; see `prewarm_shared_prefix`).
                //
                // Count only `Task`: a batch may also contain parallel `Read`, which does not send
                // a model request and must not inflate the fan-out size
                let tasks = calls.iter().filter(|c| c.name.as_ref() == "Task").count();
                if let Some(msg) = self.prewarm_shared_prefix(tasks).await {
                    on_text(&msg);
                }

                // join_all interleaves these futures on one task. For network requests and
                // subprocess waits, that already is real concurrency; no extra thread pool —
                // a 20MB/task budget cannot feed one.
                let futures = calls.iter().map(|call| async move {
                    let mut sink = String::new();
                    let outcome = self.execute_tool(call, &mut sink).await;
                    (sink, outcome)
                });
                for (sink, outcome) in futures::future::join_all(futures).await {
                    // Completion order is undefined; passing through would interleave output and lose the mapping
                    // to calls. Buffer and replay in original order so concurrency is invisible to the reader.
                    on_text(&sink);
                    outcomes.push(outcome);
                }
            } else {
                for call in calls {
                    let mut sink = String::new();
                    let outcome = self.execute_tool(call, &mut sink).await;
                    on_text(&sink);
                    outcomes.push(outcome);
                }
            }
        }
        self.nudge_stale_plan(calls.len(), &mut outcomes);
        outcomes
    }

    /// 计划很久没更新了，就在这一批的**最后一条工具结果**里提醒一句。
    ///
    /// 为什么挂在工具结果上：那是模型下一轮一定会读到的地方，而且是**它自己刚做的事**
    /// 的收尾——不需要额外的一次请求，也不会污染系统提示（那部分要过缓存前缀）。
    ///
    /// 只在"有在进行的项"时提醒：没有计划（还没列过）或全部完成的，没什么可提醒的。
    fn nudge_stale_plan(&self, ran: usize, outcomes: &mut [ToolOutcome]) {
        // Waiting on shared subagents is not a stale plan: the model is not ignoring the list, it
        // is blocked on the wave it dispatched. Counting those tool calls produced 48–209 nudges
        // per real takeoff run, and every nudge invites a plan-only round.
        if self.shared_work_outstanding() {
            return;
        }
        let open = self
            .plan()
            .and_then(|p| p.current().map(|i| (i.step.clone(), p.progress())));
        let Some((step, (done, total))) = open else {
            return;
        };
        let n = self
            .calls_since_plan
            .fetch_add(ran as u32, std::sync::atomic::Ordering::Relaxed)
            + ran as u32;
        if n < PLAN_STALE_AFTER_CALLS {
            return;
        }
        // 提醒过就重新计时：连续每批都提醒会变成噪音，模型也会学会无视它
        self.calls_since_plan
            .store(0, std::sync::atomic::Ordering::Relaxed);
        // 而且同一个步骤只提醒一次：重复催办只是让模型再做一轮空转
        {
            let mut nudged = self.plan_nudged.lock().unwrap();
            if nudged.as_deref() == Some(step.as_str()) {
                return;
            }
            *nudged = Some(step.clone());
        }
        let Some(last) = outcomes.last_mut() else {
            return;
        };
        last.content = std::sync::Arc::from(format!(
            "{}\n[plan: «{step}» is still in_progress ({done}/{total} done) after {n} tool calls — \
             call UpdatePlan if the work has moved past it; if this item is waiting on shared \
             subagents or a long external command, no UpdatePlan is needed]",
            last.content
        ));
    }

    /// Run a multi-phase workflow.
    ///
    /// Phases are a **barrier**: the next phase receives every receipt from the previous. That is not
    /// an optional optimisation — splitting into phases means "do it separately, then converge on
    /// the results"; without the previous phase's output, phase two is just another unrelated batch.
    async fn run_workflow(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        self.run_dag_workflow(call, sink).await
    }

    fn save_goal(&self, cp: &crate::persist::GoalCheckpoint) {
        if let Some(log) = &self.log
            && let Err(e) = log.save_goal(cp)
        {
            eprintln!("[goal checkpoint write failed; cannot resume after interrupt: {e}]");
        }
    }

    fn clear_goal(&self) {
        if let Some(log) = &self.log
            && let Err(e) = log.clear_goal()
        {
            eprintln!("[goal checkpoint clear failed: {e}]");
        }
    }

    /// Rotate the worker session. Returns whether it actually rotated.
    ///
    /// On long tasks **rotation is often cheaper than compaction**: compaction costs an LLM call and
    /// is lossy (conclusions kept, process lost); rotation only re-briefs "what we are doing now",
    /// and that briefing already exists — the goal contract plus the todo list.
    ///
    /// Two rules:
    ///
    /// 1. **No plan, no rotate.** The plan is the authoritative record of "what was done"; without it,
    ///    rotation wipes previous work and the next session starts over.
    /// 2. **Do not rotate if the handoff itself exceeds the threshold.** Otherwise the next session
    ///    is over-limit too, and every round rotates — looking like progress, actually swapping paper in place.
    #[cfg(test)]
    fn rotate_worker(&mut self, objective: &str) -> bool {
        self.rotate_worker_with_findings(objective, None)
    }

    fn rotate_worker_with_findings(&mut self, objective: &str, findings: Option<&str>) -> bool {
        let Some(plan) = self.plan() else {
            return false;
        };
        let window = self.session.window();
        let seed = render_rotation_seed(objective, &plan, findings);
        // The new interjection has not reached the model yet. Rotation may
        // discard old execution history, but must retain this user instruction.
        let update =
            self.session
                .turns()
                .last()
                .filter(|turn| {
                    turn.role() == Role::User
                        && turn.blocks().iter().any(
                            |b| matches!(b, Block::Text(s) if s.starts_with(INTERJECTION_MARKER)),
                        )
                })
                .cloned();
        let seed_tokens = u64::from(modu_core::estimate_tokens(&seed))
            + update.as_ref().map_or(0, |turn| u64::from(turn.tokens()));

        // Still full after the swap: that is not rotation, it is spinning in place
        if modu_core::should_rotate_worker(seed_tokens, window) {
            return false;
        }

        let prev_used = self.session.used_tokens();
        let mut fresh = Session::new(window)
            .with_policy(self.config.compaction)
            .with_cache_rates(self.config.cache_rates())
            .with_latency_compaction(self.config.compaction_latency);
        fresh.push(Turn::user(seed));
        if let Some(update) = update {
            fresh.push(update);
        }
        self.session = fresh;
        // `goal_evidence_entries()` scans `self.session`. Reset `seen` so the
        // next review sees every tool call made after rotation instead of slicing
        // past the end of the fresh session and receiving "(no tool was called)".
        if let Some(reviewer) = &mut self.goal_reviewer {
            reviewer.seen = 0;
        }
        self.log_event(
            "worker_rotated",
            serde_json::json!({
                "prev_used_tokens": prev_used,
                "window": window,
                "seed_tokens": seed_tokens,
            }),
        );
        if let Some(log) = &self.log
            && let Err(error) = log.save_context(self.session.turns())
        {
            eprintln!(
                "[context checkpoint write failed after worker rotation; resume will need to recompact history: {error}]"
            );
        }
        true
    }

    fn context_budget_note(&self) -> String {
        let used = self.session.used_tokens();
        let window = self.session.window();
        if window == 0 {
            return String::new();
        }
        let pct = (used as f64 / window as f64 * 100.0).min(100.0);
        format!(
            "Context usage: {:.0}% ({}k / {}k tokens); automatic worker rotation triggers at {:.0}%. \
             Do not stop early to conserve context — finish a complete milestone before yielding for review.",
            pct,
            used / 1_000,
            window / 1_000,
            ROTATE_REPORT_PERCENT,
        )
    }

    /// Run `MODU_GOAL_VERIFY_CMD` before invoking the LLM reviewer.
    /// Returns `None` when the command succeeds (exit 0), or `Some(reason)` on failure.
    async fn run_goal_verify_cmd(&self, cmd: &str) -> Option<String> {
        let call = ToolCall {
            id: "goal-verify-gate".into(),
            name: "Bash".into(),
            arguments: serde_json::json!({"command": cmd}).to_string().into(),
        };
        let outcome = Builtin::Bash.execute(&call, &self.ctx).await;
        if outcome.is_error {
            Some(format!(
                "deterministic verify gate failed (`{cmd}`): {}",
                head_and_tail(&outcome.content, 1_200)
            ))
        } else {
            None
        }
    }

    /// Whether this parent has budget for `need` lifetime child dispatches.
    ///
    /// `Some(reason)` means it does not. The reason must say **how to fix it**: just "over"
    /// makes the model retry the same thing.
    #[cfg(test)]
    fn swarm_room_error(&self, need: usize) -> Option<String> {
        let Ok(swarm) = self.swarm.lock() else {
            return None;
        };
        let free = swarm.remaining_for(self.swarm_id);
        (need > free).then(|| format!(
            "This workflow needs {need} child dispatches, but this parent has {free} remaining. Reduce the total tasks or do the remaining work in this agent; finishing children does not refund dispatches."
        ))
    }

    /// Before fan-out, see whether the shared prefix should be rewritten; if so, write it, and
    /// return the **one sentence worth showing the user**.
    ///
    /// # This prevents "expiry", not "cold start"
    ///
    /// The original rationale was "N concurrent requests hit a cold prefix and each write it".
    /// That rationale is **wrong**: before fan-out, the parent's own request — the one that
    /// produced the "dispatch" action — already wrote this prefix with the same stable breakpoint.
    /// Child tool tables and system prompts are cloned from the parent as-is
    /// (`system_prompt` deliberately does not follow working directory; see [`Self::make_child`]),
    /// breakpoints land in the same place, so they would already hit.
    ///
    /// What actually goes wrong is **entry expiry**: `MODU_CACHE_TTL=short` is the 5-minute band,
    /// and a phase running ten minutes is common — by the next phase's fan-out the entry is dead,
    /// and only then does this batch hit a cold prefix together. So the criterion is "how long
    /// since the last **write**" (see `prefix_written`), not "is there concurrency".
    ///
    /// If the entry is still alive this does nothing — that round-trip would be wasted
    /// (see [`modu_core::NoPrewarm::StillWarm`]).
    ///
    /// # Why we must wait for it to come back
    ///
    /// The docs are blunt: "a cache entry is available only after the first response starts.
    /// Parallel requests that want a hit must wait for the first response before sending the rest."
    /// Fan-out without waiting is doing nothing.
    ///
    /// # Why `max_tokens: 1` rather than the docs' `max_tokens: 0`
    ///
    /// `max_tokens: 0` is the official prewarm shape: no output tokens counted, `content` empty
    /// on return, `usage` still filled. But it **requires streaming off**
    /// (`stream: true` is rejected as `invalid_request_error`), and Modu's provider layer only
    /// streams — a separate non-streaming path for this would buy "one fewer generated token".
    ///
    /// Both still have to prefill the whole prefix, and that is the latency; so one output token
    /// is not worth another layer. **Revisit if Modu later supports extended thinking**: with
    /// thinking, `max_tokens` must exceed the thinking budget, and 1 would be rejected — but
    /// then `max_tokens: 0` is also unavailable (docs forbid it), so both fail together rather
    /// than only this path quietly breaking.
    ///
    /// Also: the placeholder message hits the tail breakpoint and writes a cache entry ending
    /// on that placeholder. It is a 1-token increment, harmless; what we are buying is the
    /// system-prompt breakpoint, shared with later requests, which is the docs' "breakpoint on
    /// the last block shared with subsequent requests".
    async fn prewarm_shared_prefix(&self, fan_out: usize) -> Option<String> {
        if self.config.prewarm_parallel {
            return None;
        }
        let mut req = self.build_request_prefix();
        // The request body's shape must be identical to the child's **except the messages**: the prefix is there.
        // Swap the message for a placeholder, cap output at 1 — this request buys cache, not a reply
        req.push(ChatTurn {
            role: ChatRole::User,
            blocks: vec![ChatBlock::Text(Arc::from("."))],
        });
        req.max_tokens = 1;

        // How many tokens the prefix is: measure **the bytes that will appear on the wire**,
        // not estimate tools and system separately and add — that has to assume serialisation
        // overhead, and that assumption is exactly where the estimate goes wrong.
        //
        // What we measure is "prefix + one placeholder", a few tokens more than the prefix itself.
        // A few tokens do not matter against a minimum of thousands; no need to subtract.
        //
        // 只**数**一遍，不把请求体物化出来：这里要回答的只是"前缀有多大"，而
        // 一份几 MB 的字节体正是流式编码要消掉的东西（100 个回合并发时那是 367 MB）。
        // 计数那遍顺带把 ASCII / 宽字符分开数，token 估计照旧走同一个公式。
        let prefix_tokens = match modu_provider::client::count_body(&req, self.config.protocol) {
            Ok(len) => u64::from(modu_core::estimate_tokens_from_counts(
                len.ascii as u32,
                len.wide() as u32,
            )),
            // Encode failure means the request itself cannot be built, which is a larger problem
            // the following real request will report. Do not steal that scene
            Err(_) => return None,
        };

        let facts = modu_core::PrewarmFacts {
            fan_out,
            prefix_tokens,
            minimum: modu_core::min_cacheable_tokens(&self.config.model),
            rates: self.config.cache_rates(),
            stable_breakpoint: self.config.cache.stable_ttl().is_some(),
            since_last_touch: self
                .prefix_touched
                .lock()
                .ok()
                .and_then(|at| *at)
                .map(|at| at.elapsed()),
            // Lifetime of the stable-prefix band. `stable_ttl` was just confirmed Some;
            // falling back to the 5-minute band is only to avoid unwrap — it is not reached
            ttl: self
                .config
                .cache
                .stable_ttl()
                .unwrap_or(modu_provider::CacheTtl::Short)
                .lifetime(),
        };
        if let Err(reason) = modu_core::should_prewarm(facts) {
            // **Report only the "prefix too short" case.**
            //
            // The other skips are **normal**, not exceptional: single-task phases are everywhere,
            // a still-alive entry is the default, automatic-prefix-cache families (DeepSeek /
            // OpenAI) have nothing to prewarm, and users who turned cache off did so on purpose.
            // Printing a line on every fan-out for those would park text in the user's output
            // that they do not need to read, yet would be stuffed into the model context.
            //
            // "Prefix shorter than the cacheable minimum" is different: it means **cache never took
            // effect**, and nothing else shows that — the user thinks cache is on and it has never
            // hit. That is worth saying, and the numbers must be said so it can be tuned
            if matches!(reason, modu_core::NoPrewarm::BelowMinimum { .. }) {
                return Some(format!("\n[did not prewarm shared prefix: {reason}]\n"));
            }
            return None;
        }

        let waited = std::time::Instant::now();
        let reply = match self
            .stream_prepared_for(req, &mut |_| {}, crate::telemetry::RequestPurpose::Prewarm)
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                return Some(format!(
                    "\n[shared-prefix prewarm failed; dispatching without prewarm: {error}]\n"
                ));
            }
        };
        self.add_subagent_usage(reply.usage);
        let wrote = reply.usage.cache_creation_input_tokens > 0;
        let touched = wrote || reply.usage.cache_read_input_tokens > 0;
        if touched && let Ok(mut at) = self.prefix_touched.lock() {
            *at = Some(std::time::Instant::now());
        }

        Some(format!(
            "\n[prewarmed shared prefix (~{prefix_tokens} tokens, {:.1}s): this batch of {fan_out} task(s) will read the same copy,              instead of each rewriting it{}]\n",
            waited.elapsed().as_secs_f64(),
            // Spell out what this round actually bought: a read-hit means
            // the entry was still alive, so this request was wasted — which
            // is exactly what this decision tree exists to avoid.
            if wrote {
                " (written)"
            } else {
                " (server did not confirm a write)"
            }
        ))
    }

    /// Dispatch a child and take the receipt back. One task inside a workflow phase.
    #[cfg(test)]
    async fn run_one_task(&self, task: &WorkflowTask, carried: &str) -> String {
        // Isolation cost (opening a checkout) is only worth it on tasks that will change files, so it is
        // optional per task: a investigate-only task sharing the checkout is fine
        let worktree = if task.isolation {
            let name = format!("task-{}", next_worktree_seq());
            match modu_tools::Worktree::create(&self.ctx.cwd, &name).await {
                Ok(w) => Some(w),
                // One task failing to open a workspace must not take down the whole workflow —
                // treat it as that task's output and let later phases and the model decide what to do
                Err(e) => {
                    return format!(
                        "<task not dispatched|{}>\n{e}\n(this task was not executed.)",
                        first_chars(&task.prompt, 80)
                    );
                }
            }
        } else {
            None
        };

        let mut prompt = compose_task_prompt(task, carried);
        if let Some(w) = &worktree {
            // The child's system prompt names the parent repo, and it cannot be swapped
            // (it is part of the cache prefix). So the real directory must be stated here.
            prompt = format!(
                "You are working in an **isolated worktree**: {}\n\
                 Do all reads and writes in this directory. Do not touch {}.\n\
                 Project paths in the prompt refer to the matching path in this checkout.\n\n{prompt}",
                w.path().display(),
                self.ctx.cwd.display()
            );
        }

        let cwd = worktree.as_ref().map(|w| w.path().to_path_buf());
        let mut child = match self.make_child(&task.prompt, cwd) {
            Ok(c) => c,
            // Quota/depth exceeded: treat it as this task's output and let later phases and the model
            // decide — one task failing to dispatch must not take down the whole workflow
            Err(e) => {
                if let Some(w) = worktree {
                    let _ = w.remove().await;
                }
                return format!(
                    "<task not dispatched|{}>\n{e}",
                    first_chars(&task.prompt, 80)
                );
            }
        };
        let id = child.swarm_id.expect("a child agent always has an id");
        let (depth, parent) = self.child_position(id);
        self.report_progress(
            &started_marker(id, depth, parent, &task_topic(&task.prompt)),
            &mut String::new(),
        );
        // Hand the slot to a guard, rather than returning it manually here.
        //
        // **Cancel is the easiest ending to miss**: when a task is cut by timeout, this future is
        // dropped and the rest of the function never runs — a manual `release_child` never fires,
        // and the slot leaks. Leak `max_concurrent` times and the session can spawn no more children,
        // with the only symptom "nothing happens".
        let mut slot = SlotGuard::new(self, id);
        if task.inherit_context {
            child
                .session
                .inherit_recent(&self.session, WORKFLOW_INHERIT_TURNS);
        }

        let mut out = String::new();
        let result = {
            let mut collect = |t: &str| {
                out.push_str(t);
                self.report_progress(&format!("\u{1e}SA{}\u{1f}{t}", id.0), &mut String::new());
            };
            child.send(&prompt, &mut collect).await
        };

        match result {
            Ok(stats) => {
                slot.finish(MemberState::Completed);
                self.add_subagent_usage(stats.usage);
                let used = stats.usage.prompt_tokens() + stats.usage.output_tokens;
                self.report_progress(
                    &format!(
                        "\n[subagent #{} finished | {used} tokens this turn]\n",
                        id.0
                    ),
                    &mut String::new(),
                );
                let (body, truncated) = SUBAGENT_REPORT_POLICY.apply(out.trim());
                let body = match &worktree {
                    // The workspace is neither auto-merged nor auto-deleted. Without handing the path out,
                    // this lane's work becomes something the parent can neither see nor find
                    Some(w) => format!(
                        "{body}\n<isolated worktree|{} | changes:\n{}>",
                        w.path().display(),
                        w.diffstat().await
                    ),
                    None => body,
                };
                render_subagent_report(id, &task.prompt, used, &body, truncated)
            }
            Err(e) => {
                slot.finish(MemberState::Failed);
                // Failure is also an output: silently dropping it makes later phases think this step was done
                format!(
                    "<task failed|{}>\n{e}\nTreat this item as **unfinished**.",
                    first_chars(&task.prompt, 80)
                )
            }
        }
    }

    /// Execute one tool call, writing **human-facing** output into `sink`.
    ///
    /// `&mut String` rather than a callback so a batch can run concurrently:
    /// `&mut dyn FnMut` can have only one holder, and each tool writing its own buffer
    /// then replaying in order is how concurrent output neither interleaves nor drops.
    /// The headline is broadcast by [`Self::run_tool_batch`] (that is what keeps order);
    /// here it is only computed for the approval prompt.
    async fn with_tool_audit(
        &self,
        call: &ToolCall,
        execution: impl Future<Output = ToolOutcome> + Send,
    ) -> ToolOutcome {
        if let Some(audit) = &self.job_audit
            && (audit.failure().is_some() || audit.tool_call(call).is_err())
        {
            return ToolOutcome::error(
                call.id.clone(),
                "job audit evidence unavailable; tool not executed",
            );
        }
        let mut audit_guard = self.job_audit.as_ref().map(|audit| audit.guard(call));
        let outcome = execution.await;
        if let Some(guard) = &mut audit_guard {
            guard.received();
        }
        if let Some(audit) = &self.job_audit
            && audit.tool_result(&outcome).is_err()
        {
            return ToolOutcome::error(
                call.id.clone(),
                "job audit evidence unavailable after tool execution",
            );
        }
        outcome
    }

    fn execute_tool<'a>(
        &'a self,
        call: &'a ToolCall,
        sink: &'a mut String,
    ) -> Pin<Box<dyn Future<Output = ToolOutcome> + Send + 'a>> {
        Box::pin(async move {
            let parent = self.swarm_id.and_then(|id| {
                self.swarm
                    .lock()
                    .ok()?
                    .get(id)
                    .map(|r| r.parent.map_or(0, |p| p.0))
            });
            let mut span = self.trace.as_ref().map(|trace| {
                trace.tool_request(
                    self.swarm_id.map_or(0, |id| id.0),
                    parent,
                    &call.name,
                    &call.arguments,
                    &self.ctx.cwd,
                )
            });
            if let Some(span) = &mut span {
                self.trace_context(span);
            }
            // Before-image for the human diff. Only when someone is drawing
            // it: the job protocol and REPL have no reporter and pay nothing.
            let before = self
                .tool_reporter
                .as_ref()
                .and_then(|_| modu_tools::diff::edit_target(&self.ctx, &call.name, &call.arguments))
                .and_then(|path| modu_tools::diff::read_for_diff(&path).map(|old| (path, old)));
            let outcome = match self
                .hooks
                .pre_tool_use(&call.name, &call.arguments, &self.ctx.cwd)
                .await
            {
                crate::hooks::ToolHookDecision::Block { reason } => {
                    ToolOutcome::error(call.id.clone(), reason)
                }
                crate::hooks::ToolHookDecision::Proceed => {
                    let out = self
                        .with_tool_audit(call, self.execute_tool_inner(call, sink))
                        .await;
                    if !out.is_error
                        && matches!(call.name.as_ref(), "Write" | "Edit")
                        && let Some(target) =
                            modu_tools::diff::edit_target(&self.ctx, &call.name, &call.arguments)
                    {
                        self.publish_code_shift(&target);
                    }
                    self.hooks
                        .post_tool_use(
                            &call.name,
                            &call.arguments,
                            !out.is_error,
                            &out.content,
                            &self.ctx.cwd,
                        )
                        .await;
                    out
                }
            };
            if let Some(reporter) = &self.tool_reporter {
                let diff = before
                    .filter(|_| !outcome.is_error)
                    .and_then(|(path, old)| {
                        let new = modu_tools::diff::read_for_diff(&path)??;
                        Some(diff_view(modu_tools::diff::file_diff(
                            old.as_deref(),
                            &new,
                            3,
                            400,
                        )))
                    });
                reporter(ToolEvent::Finished {
                    call_id: call.id.to_string(),
                    ok: !outcome.is_error,
                    preview: modu_tools::preview_output(&outcome.content),
                    diff,
                });
            }
            if let Some(span) = span {
                span.finish(if outcome.is_error {
                    crate::telemetry::Outcome::Error
                } else {
                    crate::telemetry::Outcome::Success
                });
            }
            outcome
        })
    }

    async fn execute_tool_inner(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        // 隐藏工具声明不足以限制模型；实际执行也必须核对本会话工具表。
        if !self.tool_specs().iter().any(|tool| tool.name == call.name) {
            return ToolOutcome::error(
                call.id.clone(),
                format!("tool `{}` is not available in this session", call.name),
            );
        }
        if let Some(reason) = self.prepended_gate_violation(call) {
            return ToolOutcome::error(call.id.clone(), reason);
        }
        if call.name.as_ref() == crate::question::TOOL_NAME {
            let mut prompt = match crate::question::parse_prompt(&call.arguments) {
                Ok(prompt) => prompt,
                Err(error) => return ToolOutcome::error(call.id.clone(), error),
            };
            prompt.agent = self.agent_tag.clone();
            return match crate::question::ask(prompt, self.questioner.as_ref()).await {
                Ok(answer) => ToolOutcome::ok(
                    call.id.clone(),
                    serde_json::to_string(&answer).expect("question answer serializes"),
                ),
                Err(error) => ToolOutcome::error(call.id.clone(), error),
            };
        }
        let batch_mutates = call.name.as_ref() == "RunActions"
            && parse_plan_actions(call).is_ok_and(|actions| {
                actions.iter().any(|action| {
                    matches!(action.name.as_ref(), "Write" | "Edit" | "Bash" | "Verify")
                })
            });
        // Shared-workspace gate. Only **write-capable** shared children can change the same
        // files, so only they block a parent mutation. Read-only children hold
        // `ToolProfile::JobReadOnly` — no Bash/Write/Edit/Verify, inherited by their own
        // descendants — so waiting on them was pure wall clock: 3.5h of one 6.7h takeoff
        // session, and 23.1h of a 27.5h one, sat in these waits. An overlapping reader is
        // reported in this tool result instead, so its evidence gets re-fingerprinted.
        if matches!(
            Builtin::from_name(&call.name),
            Some(
                Builtin::Write
                    | Builtin::Edit
                    | Builtin::Bash
                    | Builtin::Verify
                    | Builtin::CodeIntel
            )
        ) {
            if let Err(error) = self.cleanup_fence() {
                return ToolOutcome::error(call.id.clone(), error);
            }
            let targets = mutation_targets(call);
            let blocked = {
                let mut progress = |text: &str| sink.push_str(&format!("\n{text}"));
                self.wait_shared_writers(targets.as_deref(), &mut progress)
                    .await
            };
            if let Some(blocked) = blocked {
                return ToolOutcome::error(call.id.clone(), blocked);
            }
        }
        // A dispatch that cannot write is not a mutation: it must not buy an extra
        // full-context completion-review round. A child's `read_only:true` is enforced by the
        // tool profile, so this is observed capability, not the model's claim.
        let counts_as_mutation = batch_mutates
            || match Builtin::from_name(&call.name) {
                Some(Builtin::Write | Builtin::Edit | Builtin::Bash | Builtin::Verify) => true,
                Some(Builtin::Task) => !dispatch_is_read_only(call),
                Some(Builtin::RunWorkflow) => workflow_may_write(call),
                _ => false,
            };
        if counts_as_mutation {
            self.mutation_seen
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let headline = tool_headline(call);

        // Ask about out-of-bounds work **before** dispatch: the tool itself has no interactive channel,
        // so this layer is the only place to stop it. After the grant is written, the tool's own check will allow it.
        let gate = self.request_approval(call, &headline).await;
        let _grants = ScopedGrants {
            agent: self,
            keys: gate.granted,
        };

        let outcome = match gate.denied {
            // Denied means do not execute, but the grant still takes the same revoke path —
            // two return paths would eventually leak cleanup on one of them
            Some(denied) => denied,
            None => match Builtin::from_name(&call.name) {
                // Task needs the agent runtime; intercept here rather than falling into Builtin::execute
                Some(Builtin::Task) => self.run_subagent(call, sink).await,
                Some(Builtin::TaskControl) => self.control_subagent(call).await,
                Some(Builtin::ToolSearch) => {
                    match serde_json::from_str::<serde_json::Value>(&call.arguments) {
                        Ok(args) => match self.tool_catalog.search(
                            &self.tool_specs(),
                            args["query"].as_str().unwrap_or_default(),
                            args["limit"].as_u64().unwrap_or(5) as usize,
                        ) {
                            Ok(body) => ToolOutcome::ok(call.id.clone(), body),
                            Err(error) => ToolOutcome::error(call.id.clone(), error),
                        },
                        Err(error) => ToolOutcome::error(call.id.clone(), error.to_string()),
                    }
                }
                Some(Builtin::Skill) => self.read_skill(call),
                Some(Builtin::UpdatePlan) => self.update_plan_with_actions(call, sink).await,
                Some(Builtin::RunActions) => self.run_actions(call, sink).await,
                Some(Builtin::RunWorkflow) => self.run_workflow(call, sink).await,
                Some(tool) => tool.execute(call, &self.ctx).await,
                None if self.mcp_active().is_some_and(|m| m.owns(&call.name)) => {
                    match self.mcp_active() {
                        Some(mcp) => mcp.call(call).await,
                        None => ToolOutcome::error(call.id.clone(), "MCP is not available"),
                    }
                }
                None => ToolOutcome::error(
                    call.id.clone(),
                    format!(
                        "unknown tool `{}`. available: {}",
                        call.name,
                        self.profile.describe()
                    ),
                ),
            },
        };

        // A "this once" grant ends here: the next same operation must ask again
        // ScopedGrants revokes even if this future is canceled while a tool awaits.

        // Result preview is for humans only, not the context — the model still gets the full ToolResult.
        // Permission denials take this path too, so the user can see their agent was blocked.
        let out = modu_tools::preview_output(&outcome.content);
        if !out.is_empty() {
            sink.push_str(&out);
        }
        outcome
    }

    /// Compact context if needed. Returns whether it actually compacted.
    ///
    /// # Why this must go through a model request
    ///
    /// Compaction is not truncating text, it is **rewriting**: of the dropped turns, conclusions,
    /// settled parameters, and open questions must be kept; only process may go.
    /// Truncation would drop those too, and the model would keep reasoning from missing premises.
    async fn compact_now(
        &mut self,
        trigger: CompactionTrigger,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<bool, AgentError> {
        let Some(plan) = self.session.plan(trigger) else {
            return Ok(false);
        };
        if plan.keep_from == 0 {
            return Ok(false);
        }
        // Proactive triggers summarize inside the conversation, reading it
        // from the prompt cache. Window pressure keeps the chunked standalone
        // summary: there the conversation itself may no longer fit a request.
        let in_place = if trigger == CompactionTrigger::WindowPressure {
            Ok(Err("window pressure"))
        } else {
            self.summarize_in_place(plan.keep_from).await
        };
        let summary = match in_place {
            Ok(Ok(summary)) => summary,
            other => {
                if trigger != CompactionTrigger::WindowPressure {
                    let why = match &other {
                        Ok(Err(reason)) => reason.to_string(),
                        Err(error) => error.to_string(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    on_text(&format!(
                        "\n[compaction: in-place summary not usable ({why}); using a standalone summary]\n"
                    ));
                }
                let transcript = {
                    let dropped: Vec<&Turn> = self.session.turns().take(plan.keep_from).collect();
                    render_for_summary(&dropped)
                };
                self.summarize_transcript(&transcript).await?
            }
        };
        if summary.trim().is_empty() {
            // If the summary is empty, better not compact: swapping in an empty prefix deletes the history
            return Ok(false);
        }

        let dropped_evidence = self
            .session
            .turns()
            .take(plan.keep_from)
            .flat_map(|t| t.blocks())
            .filter(|b| matches!(b, Block::ToolResult { .. }))
            .count();
        let tokens = modu_core::estimate_tokens(&summary) as u32;
        let prefix: Arc<[Turn]> = Arc::from(vec![Turn::new(
            Role::System,
            vec![Block::Text(summary.into())],
            tokens,
        )]);
        self.session.apply(&plan, prefix);
        if let Some(reviewer) = &mut self.goal_reviewer {
            reviewer.seen = reviewer.seen.saturating_sub(dropped_evidence);
        }
        if let Some(log) = &self.log
            && let Err(error) = log.save_context(self.session.turns())
        {
            eprintln!(
                "[context checkpoint write failed; resume will need to recompact history: {error}]"
            );
        }

        self.last_compaction = Some((plan.keep_from, plan.tokens_to_summarize));
        on_text(&format!(
            "\n[context compacted: {} turn(s) → summary, freed {} tokens]\n",
            plan.keep_from, plan.tokens_to_summarize
        ));
        Ok(true)
    }

    /// Summarize the first `keep_from` turns as one more message of this very
    /// conversation: same system prompt, tools and history bytes, so the
    /// provider reads them from its prefix cache, and the output is capped.
    ///
    /// The old summary sent the dropped turns as a new prompt under another
    /// system prompt — nothing cached, up to half a window per request, up to
    /// 32k output tokens, chunk after chunk: minutes of stall on a 1M window.
    ///
    /// `Ok(None)` when the model answered with tool calls or nothing: the
    /// caller falls back to the standalone summary.
    async fn summarize_in_place(
        &mut self,
        keep_from: usize,
    ) -> Result<Result<String, &'static str>, AgentError> {
        if keep_from == 0 {
            return Ok(Err("nothing to summarize"));
        }
        let mut failover_tried = std::collections::HashSet::new();
        let reply = loop {
            self.sync_failover_route();
            let mut req = self.build_request_limited(Some(keep_from));
            // The conversation's own session id: gateways route their prompt cache
            // by it (via a session-affinity header), and with a fresh id the
            // measured summary read 269k tokens with zero cache hits. Only a
            // Responses WebSocket session gets its own id, because there the id
            // names a live chain this request must not try to extend.
            let websocket = self.config.protocol == modu_provider::Protocol::Responses
                && self.config.responses_transport == modu_provider::ResponsesTransport::WebSocket;
            let session: Arc<str> = if websocket {
                crate::persist::new_session_id().into()
            } else {
                self.transport_session.clone()
            };
            self.configure_request_policy(&mut req, session, true);
            req.max_tokens = SUMMARY_OUTPUT_TOKENS;
            // A summary is a rewrite, not a hard problem: measured, reasoning was
            // most of a 75s compaction.
            req.effort = modu_core::Effort::Low;
            req.responses_options.tool_choice = modu_provider::ResponsesToolChoice::None;
            let directive_clause = self
                .directives
                .render_reminder()
                .map(|r| {
                    format!(
                        "\n\nPreserve these active user directives verbatim in the summary:\n{r}"
                    )
                })
                .unwrap_or_default();
            let instruction = ChatBlock::Text(
                format!(
                    "[Context compaction] Do not call any tool. {SUMMARY_SYSTEM_PROMPT} The record to summarize is this whole conversation up to here.{directive_clause}"
                )
                .into(),
            );
            // The cut can follow any turn. After a user message the instruction
            // joins it (two user messages in a row are not valid everywhere);
            // otherwise it is a user message of its own. Either way every byte
            // before it is what the conversation already sent.
            let messages = Arc::make_mut(&mut req.messages);
            match messages.last_mut() {
                Some(last) if last.role == ChatRole::User => last.blocks.push(instruction),
                _ => messages.push(ChatTurn {
                    role: ChatRole::User,
                    blocks: vec![instruction],
                }),
            }
            match self
                .stream_prepared_for(req, &mut |_| {}, crate::telemetry::RequestPurpose::Summary)
                .await
            {
                Ok(reply) => {
                    self.mark_failover_success();
                    break reply;
                }
                Err(error) => {
                    let progress = self.progress_reporter.clone();
                    let mut report = |chunk: &str| {
                        if let Some(r) = &progress {
                            r(chunk);
                        }
                    };
                    match self.try_failover(&error, &mut failover_tried, &mut report) {
                        FailoverOutcome::Switched => continue,
                        FailoverOutcome::WaitAndSwitched(wait) => {
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        FailoverOutcome::Exhausted(summary) => {
                            return Err(AgentError::Refused(summary));
                        }
                        FailoverOutcome::NotApplicable => return Err(error),
                    }
                }
            }
        };
        let text = reply.text.trim();
        // A summary cut off by the output cap is incomplete: same rule as the
        // standalone summary — never apply a partial one.
        Ok(if !reply.tool_calls.is_empty() {
            Err("the model called a tool")
        } else if reply.was_cut_off() {
            Err("cut off by the output cap")
        } else if text.is_empty() {
            Err("empty answer")
        } else {
            Ok(text.to_string())
        })
    }

    /// Compaction while nobody waits: after a turn has been delivered, if an
    /// active trigger (latency ceiling, predicted growth) is due, compact now
    /// rather than at the start of the user's next message. Returns
    /// `(kept_from, freed_tokens)` when it compacted.
    pub async fn compact_if_due(&mut self) -> Result<Option<(usize, u64)>, AgentError> {
        let topic_sim = crate::memory::topic_similarity_for_session(&self.session);
        let Some(trigger) = self.session.decide(topic_sim) else {
            return Ok(None);
        };
        self.last_compaction = None;
        if self.compact_now(trigger, &mut |_| {}).await? {
            Ok(self.last_compaction.take())
        } else {
            Ok(None)
        }
    }

    /// Send one tool-free request and take the text back.
    ///
    /// Internal one-shot calls like summary and review take this — attaching the tool table would
    /// let the model call tools, and what we want here is pure text.
    async fn complete(&mut self, system: &str, user: &str) -> Result<String, AgentError> {
        self.complete_with_limit(system, user, None).await
    }

    /// A legacy resumed archive can span many model windows. Summarize every
    /// rendered part in chronological order, carrying the previous conclusions
    /// forward. Leave room for output and estimation/serialization overhead.
    async fn summarize_transcript(&mut self, transcript: &str) -> Result<String, AgentError> {
        let budget = self.config.context_window / 2;
        let output_limit =
            (self.config.context_window / 4).min(u64::from(SUMMARY_OUTPUT_TOKENS)) as u32;
        let mut remaining = transcript;
        let mut summary = String::new();
        while !remaining.is_empty() {
            let prefix = if summary.is_empty() {
                String::new()
            } else {
                format!(
                    "[Previous chronological summary; retain its conclusions]\n{summary}\n[Next part of the original transcript]\n"
                )
            };
            let overhead = u64::from(modu_core::estimate_tokens(SUMMARY_SYSTEM_PROMPT))
                + u64::from(modu_core::estimate_tokens(&prefix))
                + 32;
            let available = budget.saturating_sub(overhead);
            let (chunk, rest) = summary_chunk(remaining, available);
            if chunk.is_empty() || output_limit == 0 {
                return Err(AgentError::Refused(
                    "summary context budget is too small; history preserved".into(),
                ));
            }
            summary = if prefix.is_empty() && rest.is_empty() {
                // Ordinary in-window summaries keep their established policy.
                self.complete(SUMMARY_SYSTEM_PROMPT, chunk).await?
            } else {
                self.complete_with_limit(
                    SUMMARY_SYSTEM_PROMPT,
                    &format!("{prefix}{chunk}"),
                    Some(output_limit),
                )
                .await?
            };
            if summary.trim().is_empty() {
                return Ok(String::new());
            }
            remaining = rest;
        }
        Ok(summary)
    }

    async fn complete_with_limit(
        &mut self,
        system: &str,
        user: &str,
        limit: Option<u32>,
    ) -> Result<String, AgentError> {
        // 只恢复无工具的Summary辅助请求，不重放Execute或其已完成的工具。
        // 每次从同一原文独立生成，失败的partial不进入下一次输入或主history。
        let policy = self.config.network_retry;
        let mut retries = 0u32;
        let mut failover_tried = std::collections::HashSet::new();
        loop {
            self.cleanup_fence().map_err(AgentError::Refused)?;
            self.sync_failover_route();
            let mut req =
                ChatRequest::new(&self.config.model, system, modu_provider::CachePolicy::Off);
            let session = AuxiliarySession {
                provider: self.provider.clone(),
                id: crate::persist::new_session_id().into(),
            };
            self.configure_request_policy(&mut req, session.id.clone(), true);
            if system == SUMMARY_SYSTEM_PROMPT {
                req.effort = modu_core::Effort::Low;
            }
            if let Some(limit) = limit {
                req.max_tokens = if req.max_tokens == 0 {
                    limit
                } else {
                    req.max_tokens.min(limit)
                };
            }
            req.push(ChatTurn::user(user.to_string()));

            match self
                .stream_prepared_for(req, &mut |_| {}, crate::telemetry::RequestPurpose::Summary)
                .await
            {
                Ok(reply) => {
                    self.mark_failover_success();
                    self.add_subagent_usage(reply.usage);
                    if reply.was_cut_off() {
                        return Err(AgentError::Refused(format!(
                            "incomplete summary ({}); original history preserved",
                            cut_off_reason(&reply)
                        )));
                    }
                    return Ok(reply.text);
                }
                Err(error) if is_network_failure(&error) && policy.allows(retries + 1) => {
                    // 结束旧辅助链再退避；取消会直接drop等待，不产生脱离宿主的重试任务。
                    drop(session);
                    retries += 1;
                    let wait = policy.delay(retries);
                    if let Some(reporter) = &self.progress_reporter {
                        reporter(&format!(
                            "\n[summary request hit a network error; regenerating from original history in {:.0}s (attempt {})]\n",
                            wait.as_secs_f64(),
                            policy.label(retries)
                        ));
                    }
                    tokio::time::sleep(wait).await;
                }
                Err(error) => {
                    drop(session);
                    let progress = self.progress_reporter.clone();
                    let mut report = |chunk: &str| {
                        if let Some(r) = &progress {
                            r(chunk);
                        }
                    };
                    match self.try_failover(&error, &mut failover_tried, &mut report) {
                        FailoverOutcome::Switched => continue,
                        FailoverOutcome::WaitAndSwitched(wait) => {
                            tokio::time::sleep(wait).await;
                            continue;
                        }
                        FailoverOutcome::Exhausted(summary) => {
                            return Err(AgentError::Refused(summary));
                        }
                        FailoverOutcome::NotApplicable => return Err(error),
                    }
                }
            }
        }
    }

    /// Read one skill's body.
    ///
    /// The skill set is agent-runtime; the tool layer cannot see it, so intercept here.
    fn read_skill(&self, call: &ToolCall) -> ToolOutcome {
        let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
            return ToolOutcome::error(call.id.clone(), "arguments are not valid JSON");
        };
        if let Some(names) = args.get("names") {
            if args.get("name").is_some() {
                return ToolOutcome::error(call.id.clone(), "use name OR names, not both");
            }
            let Some(names) = names.as_array().filter(|n| !n.is_empty() && n.len() <= 16) else {
                return ToolOutcome::error(call.id.clone(), "names must contain 1..16 skill names");
            };
            let mut output = String::new();
            let mut seen = std::collections::HashSet::new();
            let mut failed = false;
            for name in names {
                let Some(name) = name.as_str() else {
                    return ToolOutcome::error(call.id.clone(), "skill names must be strings");
                };
                if !seen.insert(name) {
                    continue;
                }
                let one = ToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: serde_json::json!({"name":name}).to_string().into(),
                };
                let result = self.read_skill(&one);
                if output.len() + result.content.len() > 262_144 {
                    output.push_str("\n[remaining skill bodies omitted: batch limit; load remaining names separately]");
                    failed = true;
                    break;
                }
                failed |= result.is_error;
                let _ = writeln!(output, "\n--- {name} ---\n{}", result.content);
            }
            return if failed {
                ToolOutcome::error(call.id.clone(), output)
            } else {
                ToolOutcome::ok(call.id.clone(), output)
            };
        }
        let Some(name) = args.get("name").and_then(|v| v.as_str()) else {
            return ToolOutcome::error(call.id.clone(), "missing required string parameter `name`");
        };
        let Some(skill) = self.skills.get(name) else {
            let available: Vec<&str> = self.skills.iter().map(|s| s.name.as_str()).collect();
            return ToolOutcome::error(
                call.id.clone(),
                format!(
                    "no skill named `{name}`. available: {}",
                    if available.is_empty() {
                        "(none)".to_string()
                    } else {
                        available.join(", ")
                    }
                ),
            );
        };
        match crate::skills::load_skill_body(skill) {
            Ok(body) => ToolOutcome::ok(call.id.clone(), body),
            Err(e) => ToolOutcome::error(
                call.id.clone(),
                format!("failed to read skill {}: {e}", skill.path.display()),
            ),
        }
    }

    /// If this call is out of bounds, ask the user; `Some(outcome)` means do not continue.
    ///
    /// `None` means execute as usual (including "the user approved").
    async fn request_approval(&self, call: &ToolCall, headline: &str) -> ApprovalGate {
        let mut temporary = ScopedGrants {
            agent: self,
            keys: Vec::new(),
        };
        let mut asked = std::collections::HashSet::new();
        loop {
            let verdict = if matches!(call.name.as_ref(), "Verify" | "CodeIntel") {
                let (call, ctx) = (call.clone(), self.ctx.clone());
                tokio::task::spawn_blocking(move || {
                    modu_tools::check_call(&call.name, &call.arguments, &ctx)
                })
                .await
                .unwrap_or_else(|e| modu_core::Verdict::Deny {
                    reason: format!("permission scan failed: {e}"),
                })
            } else {
                modu_tools::check_call(&call.name, &call.arguments, &self.ctx)
            };
            let (reason, key) = match verdict {
                modu_core::Verdict::Allow => {
                    return ApprovalGate {
                        granted: std::mem::take(&mut temporary.keys),
                        denied: None,
                    };
                }
                modu_core::Verdict::Deny { reason } => {
                    return ApprovalGate {
                        granted: Vec::new(),
                        denied: Some(ToolOutcome::error(call.id.clone(), reason)),
                    };
                }
                modu_core::Verdict::Ask { reason, key } => (reason, key),
            };
            if !asked.insert(key.clone()) {
                return ApprovalGate {
                    granted: Vec::new(),
                    denied: Some(ToolOutcome::error(
                        call.id.clone(),
                        "approved intent remained blocked; refusing an approval loop",
                    )),
                };
            }
            let prompt = ApprovalPrompt {
                tool: call.name.to_string(),
                preview: headline.to_string(),
                reason,
                key: key.clone(),
                agent: self.agent_tag.clone(),
            };
            match prompt.ask(self.approver.as_ref()).await {
                ApprovalDecision::Deny => {
                    return ApprovalGate {
                        granted: Vec::new(),
                        denied: Some(ToolOutcome::error(
                            call.id.clone(),
                            format!("the user denied this operation: {headline}"),
                        )),
                    };
                }
                ApprovalDecision::AllowOnce => {
                    self.ctx.permissions.grant(&key);
                    temporary.keys.push(key);
                }
                ApprovalDecision::AllowAlways => self.ctx.permissions.grant(&key),
            }
        }
    }

    /// Revoke the "this once" grants this approval brought.
    ///
    /// Revoke **this batch** of keys by name, not a global clear. Clearing while tools run
    /// concurrently would wipe grants another call just received — "the user approved, the tool
    /// still failed", neither safe nor sensible. After the scope is the call site, this is
    /// correct both serial and parallel.
    fn revoke_grants(&self, keys: &[String]) {
        for k in keys {
            self.ctx.permissions.revoke(k);
        }
    }

    /// Spawn a child to run a task and return its final reply.
    ///
    /// A child's output **returns only the final reply to the parent**; tool calls and
    /// exploration stay in the child session — that is the point of spawning: do not pollute parent context.
    async fn control_subagent(&self, call: &ToolCall) -> ToolOutcome {
        self.task_control(call).await
    }

    async fn run_subagent(&self, call: &ToolCall, sink: &mut String) -> ToolOutcome {
        let args = match serde_json::from_str(&call.arguments) {
            Ok(args) => args,
            Err(e) => {
                return ToolOutcome::error(call.id.clone(), format!("invalid Task JSON: {e}"));
            }
        };
        match self.launch_child(args, sink).await {
            Ok(body) => ToolOutcome::ok(call.id.clone(), body),
            Err(error) => ToolOutcome::error(call.id.clone(), error),
        }
    }
}

/// Rotation threshold as a percent, used only in prompt copy.
///
/// Reference the same constant `should_rotate_worker` uses, so the two numbers cannot drift.
const ROTATE_REPORT_PERCENT: f64 = modu_core::WORKER_ROTATE_THRESHOLD * 100.0;

/// Handoff text when rotating a worker session.
///
/// Split out as a pure function so it is testable: **"prior exploration is no longer in your context" must be said**.
/// Without it the model thinks it still remembers earlier exploration and keeps reasoning from
/// a memory that does not exist — much more dangerous than looking it up again.
fn render_rotation_seed(objective: &str, plan: &modu_core::Plan, findings: Option<&str>) -> String {
    let findings = findings
        .map(|r| format!("\n\nLatest independent review: still needed — {r}"))
        .unwrap_or_default();
    format!(
        "{GOAL_INTERNAL_PREFIX}\n\
         [Worker session rotation]\n\
         The previous worker session filled its context. Work continues here to \
         avoid a lossy compact.\n\n\
         **Prior exploration is no longer in your context.** These two records are authoritative:\n\n\
         ## Goal\n{objective}\n\n\
         ## Todo plan\n{}\n\n\
         Continue the **in-progress** item (or start the first **pending** item if none is in progress). Re-read code or files for earlier details — \
         do not assert from memory what you already looked up.{findings}",
        plan.render()
    )
}

/// How many recent parent turns to include when `inherit_context` is true in a workflow.
pub const WORKFLOW_INHERIT_TURNS: usize = 10;

/// Cap on total output passed between phases.
///
/// Every receipt from the previous phase is **stuffed into each task of the next** as a preamble.
/// 5 tasks × 16KB is 80KB, times the next phase's task count — without a cap, a three-phase
/// workflow would fill every later child's window, while the judgement they actually need
/// uses only a small part of it.
pub const PHASE_HANDOFF_POLICY: modu_core::TruncationPolicy = modu_core::TruncationPolicy {
    head_bytes: 24 * 1024,
    tail_bytes: 8 * 1024,
};

/// Cap on a child-agent receipt's length.
///
/// Its output **enters the parent context as-is**, and a child may have run dozens of tool
/// rounds and written tens of thousands of words. Without a cap, one fan-out can eat the
/// parent's window — previous parent work is squeezed out, compaction is forced into an
/// expensive summary, and the fan-out's gain is cancelled by its own output.
///
/// More head than tail: a child's conclusions usually sit **at the end**; the opening
/// task restatement and exploration can keep less.
pub const SUBAGENT_REPORT_POLICY: modu_core::TruncationPolicy = modu_core::TruncationPolicy {
    head_bytes: 12 * 1024,
    tail_bytes: 4 * 1024,
};

/// Wrap a child's output as a structured receipt.
///
/// An envelope rather than raw text: unbounded text mixed into the conversation is easily
/// taken as something the user said, or as something the parent wrote earlier. The envelope
/// carries a task summary and cost, so when several children fan out the parent can tell who gave which stretch.
#[cfg(test)]
fn render_subagent_report(
    id: AgentId,
    task: &str,
    tokens: u64,
    body: &str,
    truncated: bool,
) -> String {
    // The task summary is only for **claiming**, it need not be complete — the parent remembers the task it wrote
    let task: String = task.chars().take(200).collect();
    let task = task.replace('\n', " ");
    let mut out = format!(
        "<subagent #{} report|task: {task}|{tokens} tokens>\n{body}\n</subagent #{} report>",
        id.0, id.0
    );
    if truncated {
        out.push_str(
            "\n(Truncated at the size cap. Split the task or ask for a staged report \
             — do not assume the cut portion does not exist.)",
        );
    }
    out
}

/// Parse and validate `RunWorkflow` arguments.
///
/// Split out as a pure function so it is testable: **the refusal is for the model to read**,
/// and it decides how the model rewrites next, so it must be verifiable word for word.
fn parse_workflow_args(arguments: &str, size: WorkflowSize) -> Result<Workflow, String> {
    let args: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|e| format!("arguments are not valid JSON: {e}"))?;

    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    let Some(raw_phases) = args.get("phases").and_then(|v| v.as_array()) else {
        return Err(
            "missing required array parameter `phases`. need at least one phase, each with a set of              things to do **in parallel**."
                .to_string(),
        );
    };

    let mut phases = Vec::with_capacity(raw_phases.len());
    for (pi, raw) in raw_phases.iter().enumerate() {
        let title = raw
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let Some(raw_tasks) = raw.get("tasks").and_then(|v| v.as_array()) else {
            return Err(format!(
                "phase {} is missing array parameter `tasks`.",
                pi + 1
            ));
        };
        let mut tasks = Vec::with_capacity(raw_tasks.len());
        for (ti, t) in raw_tasks.iter().enumerate() {
            let Some(prompt) = t.get("prompt").and_then(|v| v.as_str()) else {
                return Err(format!(
                    "phase {} task {} is missing string parameter `prompt`.",
                    pi + 1,
                    ti + 1
                ));
            };
            let isolation = match t.get("isolation").and_then(|v| v.as_str()) {
                None => false,
                Some(v) => parse_isolation(Some(v))
                    .map_err(|msg| format!("phase {} task {}: {msg}", pi + 1, ti + 1))?,
            };
            tasks.push(WorkflowTask {
                prompt: prompt.to_string(),
                inherit_context: t
                    .get("inherit_context")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                isolation,
            });
        }
        phases.push(Phase { title, tasks });
    }

    Workflow::validate(name, phases, size).map_err(|e| e.to_string())
}

/// Fold the previous phase's output into this task's prompt.
#[cfg(test)]
fn compose_task_prompt(task: &WorkflowTask, carried: &str) -> String {
    if carried.is_empty() {
        return task.prompt.clone();
    }
    format!(
        "Outputs from **the previous phase** follow. Use them, but verify \
         concrete facts yourself:\n\n\
         {carried}\n\n---\n\nYour task: {}",
        task.prompt
    )
}

/// Join every receipt of one phase into the next phase's handoff.
#[cfg(test)]
fn hand_off(reports: &[String]) -> String {
    if reports.is_empty() {
        return String::new();
    }
    let (body, truncated) = PHASE_HANDOFF_POLICY.apply(&reports.join("\n\n"));
    if truncated {
        format!(
            "{body}\n\n(Previous-phase output exceeded the handoff cap; the middle was omitted.)"
        )
    } else {
        body
    }
}

/// Render the whole workflow's result back to the parent session.
#[cfg(test)]
fn render_workflow_result(workflow: &Workflow, done: &[(String, Vec<String>)]) -> String {
    let mut out = format!(
        "<workflow \"{}\" complete|{} phase(s)|{} subagent(s)>\n",
        workflow.name(),
        workflow.phases().len(),
        workflow.total_agents()
    );
    for (i, (title, reports)) in done.iter().enumerate() {
        let _ = writeln!(out, "\n## Phase {} — {title}", i + 1);
        for r in reports {
            let _ = writeln!(out, "{r}");
        }
    }
    out.push_str("</workflow result>");
    out
}

/// Take the first `n` **characters** (not bytes), to squash a task description into a one-line label.
fn first_chars(s: &str, n: usize) -> String {
    let flat = s.trim().replace('\n', " ");
    if flat.chars().count() > n {
        let clipped: String = flat.chars().take(n).collect();
        format!("{clipped}…")
    } else {
        flat
    }
}

/// 一个子代理的任务主题：一行、可读、够短，供前端条带显示 `agent#1-2 主题`。
///
/// 任务描述通常是多行的完整指令（而且可能被 worktree 前缀包住），条带只有一列，
/// 所以只取**开头**——"要做什么"永远在第一句。前端还会按列宽再收一次，
/// 这里留 60 个字符是为了让 Ctrl+G 面板和子代理全屏框也能读到完整的主题。
/// `[Goal round 2]`——**正在开始的**那一轮。
///
/// `GoalLoop::iterations()` 数的是**已评审完**的轮次（预算判断要的正是这个），
/// 所以刚开始的这一轮是它 +1。差这一格，屏幕上第一轮会写成 `round 0`。
fn goal_round_marker(completed: u32) -> String {
    format!("\n[Goal round {}]\n", completed.saturating_add(1))
}

#[cfg(test)]
mod started_marker_tests {
    use super::started_marker;

    #[test]
    fn the_round_marker_counts_the_round_that_is_starting() {
        use super::goal_round_marker;
        assert_eq!(goal_round_marker(0), "\n[Goal round 1]\n", "第一轮");
        assert_eq!(goal_round_marker(6), "\n[Goal round 7]\n");
    }

    #[test]
    fn the_marker_carries_the_nesting_depth_and_the_parent() {
        // 第 2 层：`#2` 是 `#1` 派的。层级画缩进，父让前端把这棵树排出来——
        // 条带上的 `1-1` 就是从 `p1` 这一格长出来的。
        assert_eq!(
            started_marker(
                modu_core::AgentId(2),
                2,
                Some(modu_core::AgentId(1)),
                "复核缓存前缀"
            ),
            "[subagent #2 started d2 p1 | 复核缓存前缀]\n"
        );
        // 主会话直接派的：没有父可写，`d1` 后面接主题
        assert_eq!(
            started_marker(modu_core::AgentId(1), 1, None, "干活"),
            "[subagent #1 started d1 | 干活]\n"
        );
    }
}

/// `[subagent #2 started d2 p1 | 主题]`——**层级与父都写进标记行**。
///
/// 子代理能派子代理，而编号是全局的：只有这一段能让前端知道"这是谁的孩子"。
/// 没有它，三层同屏时条带只能显示三个平级行（转录区里倒是有缩进，工具调用套着画），
/// 而且同层的两个代理同时在跑、各自又派了孩子时，前端连那些孙子归谁都分不出来。
///
/// `d`（层级）和 `p`（父的全局 id）都发：层级是画缩进用的，父是**树**用的。
/// 老前端读到多出来的 `p1` 无害——它们本来就只认 `started` 与 `|`。
fn started_marker(id: AgentId, depth: u32, parent: Option<AgentId>, topic: &str) -> String {
    let parent = parent.map(|p| format!(" p{}", p.0)).unwrap_or_default();
    format!(
        "[subagent #{} started d{}{} | {}]\n",
        id.0, depth, parent, topic
    )
}

/// 与协议的数字输入范围一致。
pub const MAX_SWARM_DEPTH: u32 = u32::MAX;

fn task_topic(prompt: &str) -> String {
    first_chars(prompt, 60)
}

/// Parse the `context` argument of `Task`.
///
/// Three bands:
/// - `fresh` (default): task description only
/// - `fork`: inherit the parent's already-compacted prefix (history summary)
/// - `fork:N`: fork plus the parent's last N turns of original text
///
/// Unrecognised values **error rather than falling back to fresh**: a silent fallback would
/// turn "I asked for context" into a child mysteriously missing a pile of information,
/// with no way for it to know why.
fn parse_context_mode(raw: Option<&str>) -> Result<ContextMode, String> {
    const HELP: &str = "valid values: fresh (default, task description only) / fork (inherit history summary) /                         fork:<N> (also include the last N turns of original text, e.g. fork:5).";
    match raw.map(str::trim) {
        None | Some("") | Some("fresh") => Ok(ContextMode::Fresh),
        Some("fork") => Ok(ContextMode::Fork),
        Some(other) => match other.strip_prefix("fork:") {
            Some(n) => n
                .trim()
                .parse::<usize>()
                .map(ContextMode::ForkLast)
                .map_err(|_| format!("the number in context value `{other}` is not a non-negative integer. {HELP}")),
            None => Err(format!("unrecognised context value `{other}`. {HELP}")),
        },
    }
}

/// Sequence number used to name isolated workspaces.
///
/// **Process-level**, not per session: the root session's `swarm_id` is `None`; counting per
/// session, two root sessions in the same repo would each start at 1 and collide on one checkout.
/// An incrementing number rather than the task title, because titles can contain any character
/// and a directory name must be safe in a path and a git registration name.
fn next_worktree_seq() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Parse the isolation argument of `Task`.
///
/// Split out like `context`: an unrecognised value must **error clearly** rather than
/// silently fall back to "not isolated" — the model would think it asked for isolation while
/// two agents overwrite each other in one workspace, with no signal.
fn parse_isolation(raw: Option<&str>) -> Result<bool, String> {
    const HELP: &str = "valid values: none (default, share the main session working directory) / \
         worktree (open a separate git checkout, for when several tasks may touch the same files).";
    match raw.map(str::trim) {
        None | Some("") | Some("none") => Ok(false),
        Some("worktree") => Ok(true),
        Some(other) => Err(format!("unrecognised isolation value `{other}`. {HELP}")),
    }
}

/// 仅支持有独立权限/快照入口的叶子动作；不把计划工具变成另一套编排器。
/// Stable fingerprint of a plan revision: the TODO gate reviews each revision once.
fn plan_signature(plan: &Plan) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    plan.render().hash(&mut hasher);
    hasher.finish()
}

/// Paths a mutating call is about to touch, when the harness can prove them.
///
/// `None` means "target set unknown": any shell command, a `Verify` command, a `CodeIntel`
/// query, or an action batch containing one. The shared-workspace gate then still waits for
/// shared writers, and never for readers, because readers are write-incapable
/// (`ToolProfile::JobReadOnly`, and their descendants inherit it).
fn mutation_targets(call: &ToolCall) -> Option<Vec<std::path::PathBuf>> {
    use std::path::PathBuf;
    let path_of = |fields: &serde_json::Value| -> Option<PathBuf> {
        fields
            .get("path")
            .or_else(|| fields.get("file_path"))
            .and_then(|value| value.as_str())
            .map(PathBuf::from)
    };
    match call.name.as_ref() {
        "Write" | "Edit" => {
            let fields: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
            Some(vec![path_of(&fields)?])
        }
        "RunActions" => {
            let actions = parse_plan_actions(call).ok()?;
            let mut paths = Vec::with_capacity(actions.len());
            for action in &actions {
                match action.name.as_ref() {
                    "Write" | "Edit" => {
                        let fields: serde_json::Value =
                            serde_json::from_str(&action.arguments).ok()?;
                        paths.push(path_of(&fields)?);
                    }
                    _ => return None,
                }
            }
            Some(paths)
        }
        _ => None,
    }
}

/// Whether a single tool call inside a goal round can mutate workspace state.
///
/// Read-only inspection (`Read`, `Search`, `Glob`, `Verify`, read-only `Bash`
/// commands, read-only `Task`/`RunWorkflow`/`RunActions`) must not reset the
/// stall counter when the reviewer keeps asking for the same change.
fn goal_tool_call_may_mutate(call: &ToolCall) -> bool {
    if call.name.starts_with("mcp__") {
        return true;
    }
    match Builtin::from_name(&call.name) {
        Some(Builtin::Write | Builtin::Edit) => true,
        Some(Builtin::Bash) => bash_call_may_mutate(&call.arguments),
        Some(Builtin::RunActions) => match parse_plan_actions(call) {
            Ok(actions) => actions.iter().any(goal_tool_call_may_mutate),
            Err(_) => true,
        },
        Some(Builtin::RunWorkflow) => workflow_may_write(call),
        Some(Builtin::Task) => !dispatch_is_read_only(call),
        _ => false,
    }
}

fn bash_call_may_mutate(arguments: &str) -> bool {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return true;
    };
    let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
        return true;
    };
    !modu_core::is_read_only_command(command)
}

/// True when a dispatched child cannot write: `read_only:true` gives it — and its descendants —
/// `ToolProfile::JobReadOnly`, so treating the dispatch as a mutation would only buy an extra
/// full-context completion-review round.
fn dispatch_is_read_only(call: &ToolCall) -> bool {
    serde_json::from_str::<serde_json::Value>(&call.arguments)
        .ok()
        .and_then(|args| args.get("read_only").and_then(|value| value.as_bool()))
        .unwrap_or(false)
}

/// True when a workflow may write: any task without `read_only:true`, or an unreadable shape
/// (conservative — an unproven read-only workflow keeps the review round).
fn workflow_may_write(call: &ToolCall) -> bool {
    let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
        return true;
    };
    let mut tasks: Vec<&serde_json::Value> = Vec::new();
    if let Some(list) = args.get("tasks").and_then(|value| value.as_array()) {
        tasks.extend(list.iter());
    }
    if let Some(phases) = args.get("phases").and_then(|value| value.as_array()) {
        for phase in phases {
            if let Some(list) = phase.get("tasks").and_then(|value| value.as_array()) {
                tasks.extend(list.iter());
            }
        }
    }
    if tasks.is_empty() {
        return true;
    }
    tasks.iter().any(|task| {
        !task
            .get("read_only")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    })
}

#[cfg(test)]
mod shared_gate_tests {
    use super::{ToolCall, dispatch_is_read_only, mutation_targets, workflow_may_write};
    use std::sync::Arc;

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall {
            id: Arc::from("c1"),
            name: Arc::from(name),
            arguments: Arc::from(arguments),
        }
    }

    #[test]
    fn provider_recovery_only_covers_transport_class_failures() {
        // The failure that killed real child waves: a submitted Responses WebSocket stream that
        // died in the transport layer and surfaced as a parse error.
        let websocket = modu_provider::ClientError::Parse(
            "Responses WebSocket inner error: connection reset".into(),
        );
        assert!(super::recoverable_provider_failure(&websocket).is_some());
        // A malformed payload is a real error: repeating the request cannot repair it.
        let malformed = modu_provider::ClientError::Parse("invalid tool schema".into());
        assert!(super::recoverable_provider_failure(&malformed).is_none());
        let rejected = modu_provider::ClientError::Auth("bad key".into());
        assert!(super::recoverable_provider_failure(&rejected).is_none());
        assert!(super::replayable_child_failure(&super::AgentError::Provider(malformed)).is_none());
    }

    #[test]
    fn write_and_edit_report_their_target_paths() {
        assert_eq!(
            mutation_targets(&call("Write", r#"{"path":"/w/out/row.json"}"#)),
            Some(vec![std::path::PathBuf::from("/w/out/row.json")])
        );
        assert_eq!(
            mutation_targets(&call("Edit", r#"{"file_path":"out/row.json"}"#)),
            Some(vec![std::path::PathBuf::from("out/row.json")])
        );
    }

    #[test]
    fn unknown_targets_stay_unknown_instead_of_guessing() {
        // A shell command or Verify can write anywhere; claiming a path set would silently
        // narrow the gate.
        assert_eq!(
            mutation_targets(&call("Bash", r#"{"command":"rm -rf out"}"#)),
            None
        );
        assert_eq!(
            mutation_targets(&call("Verify", r#"{"command":"python calc.py"}"#)),
            None
        );
        assert_eq!(mutation_targets(&call("CodeIntel", "{}")), None);
    }

    #[test]
    fn action_batches_collect_paths_but_a_shell_action_clears_them() {
        let batched = call(
            "RunActions",
            r#"{"plan":[],"actions":[{"tool":"Write","args":{"path":"out/a.json","content":"a"}},{"tool":"Edit","args":{"path":"out/b.json","old_string":"a","new_string":"b"}}]}"#,
        );
        assert_eq!(
            mutation_targets(&batched),
            Some(vec![
                std::path::PathBuf::from("out/a.json"),
                std::path::PathBuf::from("out/b.json")
            ])
        );
        let with_shell = call(
            "RunActions",
            r#"{"plan":[],"actions":[{"tool":"Write","args":{"path":"out/a.json","content":"a"}},{"tool":"Bash","args":{"command":"ls"}}]}"#,
        );
        assert_eq!(mutation_targets(&with_shell), None);
    }

    #[test]
    fn read_only_dispatches_do_not_count_as_mutations() {
        assert!(dispatch_is_read_only(&call(
            "Task",
            r#"{"prompt":"inspect","read_only":true}"#
        )));
        assert!(!dispatch_is_read_only(&call(
            "Task",
            r#"{"prompt":"compute"}"#
        )));
    }

    #[test]
    fn workflow_write_detection_is_conservative() {
        assert!(!workflow_may_write(&call(
            "RunWorkflow",
            r#"{"tasks":[{"id":"a","prompt":"x","read_only":true},{"id":"b","prompt":"y","read_only":true}]}"#
        )));
        assert!(workflow_may_write(&call(
            "RunWorkflow",
            r#"{"tasks":[{"id":"a","prompt":"x","read_only":true},{"id":"b","prompt":"y"}]}"#
        )));
        assert!(workflow_may_write(&call(
            "RunWorkflow",
            r#"{"phases":[{"tasks":[{"id":"a","prompt":"x"}]}]}"#
        )));
        // An unreadable shape keeps the review round rather than skipping it.
        assert!(workflow_may_write(&call("RunWorkflow", "{}")));
    }
}

fn parse_plan_actions(call: &ToolCall) -> Result<Vec<ToolCall>, String> {
    let value: serde_json::Value =
        serde_json::from_str(&call.arguments).map_err(|e| e.to_string())?;
    let Some(actions) = value.get("actions") else {
        return Ok(Vec::new());
    };
    let actions = actions
        .as_array()
        .filter(|a| a.len() <= 8)
        .ok_or("actions must be an array of at most 8 actions; no actions executed")?;
    let mut calls = Vec::with_capacity(actions.len());
    for (index, action) in actions.iter().enumerate() {
        let fields = action
            .as_object()
            .ok_or("each action must be an object; no actions executed")?;
        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "tool" | "args"))
        {
            return Err("action fields must be tool and args only; no actions executed".into());
        }
        let name = action["tool"]
            .as_str()
            .ok_or("each action requires tool and object args; no actions executed")?;
        if !matches!(
            name,
            "Read" | "ReadMany" | "Search" | "Glob" | "Write" | "Edit" | "Bash" | "Verify"
        ) {
            return Err(format!(
                "unsupported action tool `{name}`; use Read/ReadMany/Search/Glob/Write/Edit/Bash/Verify only; no actions executed"
            ));
        }
        let args = action
            .get("args")
            .filter(|v| v.is_object())
            .ok_or("each action requires object args; no actions executed")?;
        validate_plan_action_args(name, args)?;
        if name == "Bash" && args.get("yield_time_ms").is_some() {
            return Err("Bash actions must omit yield_time_ms and finish before subsequent actions; use standalone Bash and Process for background commands; no actions executed".into());
        }
        calls.push(ToolCall {
            id: format!("{}/action-{}", call.id, index + 1).into(),
            name: name.into(),
            arguments: args.to_string().into(),
        });
    }
    Ok(calls)
}

fn validate_plan_action_args(name: &str, args: &serde_json::Value) -> Result<(), String> {
    let required: &[&str] = match name {
        "Read" => &["path"],
        "Search" | "Glob" => &["pattern"],
        "Write" => &["path", "content"],
        "Edit" => &["path", "old_string", "new_string"],
        "Bash" | "Verify" => &["command"],
        "ReadMany" => &[],
        _ => unreachable!("parse_plan_actions whitelists action tools"),
    };
    for field in required {
        if !args.get(field).is_some_and(serde_json::Value::is_string) {
            return Err(format!(
                "{name}.{field} must be a string; no actions executed"
            ));
        }
    }
    if name == "ReadMany" {
        let files = args.get("files").and_then(serde_json::Value::as_array);
        if !files.is_some_and(|files| {
            !files.is_empty()
                && files.len() <= 16
                && files
                    .iter()
                    .all(|file| file.get("path").is_some_and(serde_json::Value::is_string))
        }) {
            return Err(
                "ReadMany.files must be 1–16 objects with string path fields; no actions executed"
                    .into(),
            );
        }
    }
    Ok(())
}

fn response_tool_names(name: &str, arguments: &str) -> Vec<String> {
    let mut names = vec![name.to_owned()];
    if matches!(name, "UpdatePlan" | "RunActions") {
        let call = ToolCall {
            id: "observed".into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        if let Ok(actions) = parse_plan_actions(&call) {
            names.extend(actions.into_iter().map(|a| a.name.to_string()));
        } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments)
            && let Some(actions) = value.get("actions")
        {
            names.extend(
                actions
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|action| action.get("tool").and_then(|tool| tool.as_str()))
                    .map(str::to_owned),
            );
            if names.len() == 1 {
                names.push("RejectedActions".into());
            }
        }
    }
    names
}

/// Parse and validate `update_plan` arguments.
///
/// Split out as a pure function so it is testable: the error text is one of this tool's
/// **main outputs** (the model self-corrects from it) and must be verifiable word for word,
/// not something you can only see by running a real session.
fn parse_plan_args(arguments: &str) -> Result<Plan, String> {
    let args: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|e| format!("arguments are not valid JSON: {e}"))?;

    let Some(items) = args.get("plan").and_then(|v| v.as_array()) else {
        return Err(
            "missing required array parameter `plan`. submit the **complete** list, not a delta —              every update replaces the whole thing; a delta would mean «delete whatever was not mentioned»."
                .to_string(),
        );
    };

    let mut parsed = Vec::with_capacity(items.len());
    for (i, raw) in items.iter().enumerate() {
        let step = raw.get("step").and_then(|v| v.as_str()).unwrap_or_default();
        let raw_status = raw.get("status").and_then(|v| v.as_str());
        let Some(status) = raw_status.and_then(PlanStatus::parse) else {
            return Err(format!(
                "item {} has status {:?}; only pending / in_progress / completed are accepted.                  an unrecognised value is not treated as some status — silently guessing would make the list disagree with reality.",
                i + 1,
                raw_status.unwrap_or("(missing)")
            ));
        };
        parsed.push(PlanItem {
            step: step.to_string(),
            status,
        });
    }

    Plan::validate(parsed).map_err(|e| e.to_string())
}

fn plan_has_completable_suffix(plan: &Plan) -> bool {
    plan.items()
        .iter()
        .position(|item| item.status != PlanStatus::Completed)
        .is_some_and(|index| {
            plan.items()[index].status == PlanStatus::InProgress
                && plan.items()[index + 1..]
                    .iter()
                    .all(|item| item.status == PlanStatus::Pending)
        })
}

/// A model may append a plan-only completion as the last action in an
/// UpdatePlan batch, with or without a redundant `complete_after_success` flag.
/// Treat that one exact shape as the existing completion gate, after validating
/// the full plan and before any leaf action runs. All other unsupported nested
/// tools still fail closed.
fn recover_final_nested_plan_action(call: &ToolCall, outer_plan: &Plan) -> Option<ToolCall> {
    if !outer_plan.is_complete() && !plan_has_completable_suffix(outer_plan) {
        return None;
    }
    let mut args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    let fields = args.as_object_mut()?;
    if fields.contains_key("complete_after_success") {
        return None;
    }
    let actions = fields.get_mut("actions")?.as_array_mut()?;
    if !(2..=8).contains(&actions.len()) {
        return None;
    }
    let last = actions.last()?.as_object()?;
    if last.len() != 2 || last.get("tool")?.as_str()? != "UpdatePlan" {
        return None;
    }
    let inner = last.get("args")?.as_object()?;
    if !matches!(
        inner.get("complete_after_success"),
        None | Some(serde_json::Value::Bool(true))
    ) || inner.keys().any(|key| {
        !matches!(
            key.as_str(),
            "plan" | "complete_after_success" | "explanation"
        )
    }) {
        return None;
    }
    let completed_plan =
        parse_plan_args(&serde_json::Value::Object(inner.clone()).to_string()).ok()?;
    if !completed_plan.is_complete()
        || completed_plan.items().len() != outer_plan.items().len()
        || !completed_plan
            .items()
            .iter()
            .zip(outer_plan.items())
            .all(|(completed, original)| completed.step == original.step)
    {
        return None;
    }
    actions.pop();
    fields.insert(
        "complete_after_success".into(),
        serde_json::Value::Bool(true),
    );
    Some(ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: args.to_string().into(),
    })
}

/// Approval result before one tool dispatch.
///
/// Bring "grants this round obtained" back explicitly so revoke is **by name** — a concurrent
/// "revoke all" would wipe grants another call just received, showing up as the user
/// having approved and the tool still failing.
struct ScopedGrants<'a> {
    agent: &'a Agent,
    keys: Vec<String>,
}
impl Drop for ScopedGrants<'_> {
    fn drop(&mut self) {
        self.agent.revoke_grants(&self.keys);
    }
}

#[derive(Default)]
struct ApprovalGate {
    /// "This once" grant keys this approval brought.
    granted: Vec<String>,
    /// Outcome when the user denies; non-empty means return immediately, do not execute the tool.
    denied: Option<ToolOutcome>,
}

/// Headline of a tool call.
///
/// **Computable without executing**, so they can all be broadcast before a batch starts —
/// a batch of children can run for minutes; without this the UI is blank.
/// Answers MCP `sampling/createMessage` with the session's model.
///
/// Its own small request rather than the agent's: it runs while the agent is
/// busy in the tool call that triggered it, with no tools and no history.
struct ModelSampler {
    provider: Arc<dyn Provider>,
    model: String,
    protocol: modu_provider::Protocol,
    base_url: String,
}

impl crate::mcp::Sampler for ModelSampler {
    fn create(
        &self,
        system: String,
        messages: Vec<(String, String)>,
        max_tokens: u32,
    ) -> crate::mcp::client::BoxFuture<Result<(String, String), String>> {
        let provider = Arc::clone(&self.provider);
        let model = self.model.clone();
        let protocol = self.protocol;
        let base_url = self.base_url.clone();
        Box::pin(async move {
            use futures::StreamExt;
            let mut req = ChatRequest::new(model.clone(), system, modu_provider::CachePolicy::Off);
            req.max_tokens = max_tokens;
            req.configure_endpoint(&base_url);
            for (role, text) in messages {
                req.push(if role == "assistant" {
                    ChatTurn::assistant(text)
                } else {
                    ChatTurn::user(text)
                });
            }
            let mut stream = provider
                .stream(&req, protocol)
                .await
                .map_err(|e| format!("model request failed: {e}"))?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                match event {
                    Ok(StreamEvent::TextDelta(t)) => text.push_str(&t),
                    Ok(_) => {}
                    Err(e) => return Err(format!("model stream failed: {e}")),
                }
            }
            Ok((text, model))
        })
    }
}

fn diff_view(d: modu_tools::diff::FileDiff) -> modu_protocol::FileDiffView {
    use modu_tools::diff::DiffTag as T;
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    modu_protocol::FileDiffView {
        added: count(d.added),
        removed: count(d.removed),
        created: d.created,
        omitted: count(d.omitted),
        lines: d
            .lines
            .into_iter()
            .map(|l| modu_protocol::DiffLineView {
                tag: match l.tag {
                    T::Context => modu_protocol::DiffTag::Context,
                    T::Added => modu_protocol::DiffTag::Added,
                    T::Removed => modu_protocol::DiffTag::Removed,
                    T::Gap => modu_protocol::DiffTag::Gap,
                },
                line: l.line,
                text: l.text,
            })
            .collect(),
    }
}

fn tool_headline(call: &ToolCall) -> String {
    let preview = modu_tools::describe_call(&call.name, &call.arguments);
    if preview.is_empty() {
        call.name.to_string()
    } else {
        format!("{}({preview})", call.name)
    }
}

/// Whether this tool call can run concurrently with others in the same batch.
///
/// **Whitelist, not blacklist**: default serial, only clearly side-effect-free calls pass.
/// Misjudging a read-only tool is only slower; misjudging a write lets two calls step on
/// each other — that failure looks like "file contents mysteriously wrong" and is almost
/// impossible to attribute after the fact. So the bar leans toward "not parallel".
///
/// Mixed batches are split into consecutive read groups and ordered mutation barriers;
/// no operation moves across a barrier. Tasks require a separate worktree to overlap.
fn parallel_safe(call: &ToolCall) -> bool {
    match Builtin::from_name(&call.name) {
        // Read-only, independent of each other
        Some(Builtin::Read)
        | Some(Builtin::ReadMany)
        | Some(Builtin::Skill)
        | Some(Builtin::Search)
        | Some(Builtin::Glob)
        | Some(Builtin::ToolSearch) => true,
        // Outbound net is also read-only and independent: one research pass wants several searches
        // at once; running them serial multiplies latency by count. Unrelated to Write/Edit's
        // read-modify-write race, so that serial reason does not apply
        Some(Builtin::WebSearch) | Some(Builtin::WebFetch) => true,
        // Each child has its own session — the main payoff of fan-out lives here
        Some(Builtin::Task) => serde_json::from_str::<serde_json::Value>(&call.arguments)
            .is_ok_and(|args| {
                args.get("isolation").and_then(|v| v.as_str()) == Some("worktree")
                    || args.get("read_only").and_then(|v| v.as_bool()) == Some(true)
            }),
        Some(Builtin::TaskControl) => serde_json::from_str::<serde_json::Value>(&call.arguments)
            .is_ok_and(|args| {
                matches!(args["action"].as_str(), Some("status" | "result" | "wait"))
            }),
        Some(Builtin::Process) => serde_json::from_str::<serde_json::Value>(&call.arguments)
            .is_ok_and(|args| args["action"].as_str() == Some("poll")),
        // Writing the workspace or running arbitrary commands: must be serial.
        //
        // Edit is like Write, and the reason is stronger: Edit is a three-step read-modify-write;
        // two concurrent Edits on one file, the later one overwrites the earlier from **the copy it
        // read**, and both report success
        Some(Builtin::Write)
        | Some(Builtin::Edit)
        | Some(Builtin::Bash)
        | Some(Builtin::Verify)
        | Some(Builtin::CodeIntel) => false,
        // This mutates session-level state; two concurrent updates would overwrite each other
        Some(Builtin::UpdatePlan | Builtin::RunActions) => false,
        // It is itself a fan-out source: stacking it concurrent with other calls would let
        // concurrency run away, and between-phase barrier semantics would be scrambled
        Some(Builtin::RunWorkflow) => false,
        // Unknown tool: serial, let it error as usual
        None => false,
    }
}

/// Whether a whole batch of calls can run concurrently.
///
/// The criterion is the **whole batch**, not per call: the model wrote the batch assuming
/// in-order execution; paralleling only some of it loses "write then read", and that error
/// is intermittent. A single call is not concurrent — there is nothing to overlap.
/// Consecutive independent reads may overlap; mutations remain ordered barriers.
fn tool_batch_groups(calls: &[ToolCall]) -> Vec<&[ToolCall]> {
    let mut groups = Vec::new();
    let mut start = 0;
    while start < calls.len() {
        let mut end = start + 1;
        if parallel_safe(&calls[start]) {
            while end < calls.len()
                && parallel_safe(&calls[end])
                && !calls[start..end].iter().any(|prior| {
                    tool_resource(prior).is_some_and(|key| Some(key) == tool_resource(&calls[end]))
                })
            {
                end += 1;
            }
        }
        groups.push(&calls[start..end]);
        start = end;
    }
    groups
}

/// Poll consumes a process's completion/output cursor. Distinct process handles
/// may overlap; operations on the same handle preserve their source order.
fn tool_resource(call: &ToolCall) -> Option<String> {
    if call.name.as_ref() != "Process" {
        return None;
    }
    let args: serde_json::Value = serde_json::from_str(&call.arguments).ok()?;
    args["session_id"]
        .as_str()
        .map(|id| format!("process:{id}"))
}

fn batch_is_concurrent(calls: &[ToolCall]) -> bool {
    calls.len() > 1 && calls.iter().all(parallel_safe)
}

/// Build the tool execution environment.
///
/// By default, changes are limited to the workspace. Out-of-bounds work is **irreversible**,
/// so the escape hatch must be opened explicitly, not left on until someone remembers to close it.
fn build_tool_context(cwd: PathBuf) -> ToolContext {
    let sandbox = sandbox_for(&cwd);
    let ctx = match sandbox {
        Some(s) => ToolContext::new(cwd).with_sandbox(s),
        None => ToolContext::new(cwd),
    };
    // 每个 agent 一份"看过哪些文件"的账：子代理自己的上下文，要单独记（理由见 `seen` 模块）
    let ctx = ctx.with_seen(Arc::new(modu_tools::seen::Seen::new()));
    let ctx = apply_network_policy(ctx);
    match std::env::var("MODU_UNRESTRICTED") {
        Ok(v) if v == "1" || v.eq_ignore_ascii_case("true") => ctx.unrestricted(),
        _ => ctx,
    }
}

/// Set outbound-net policy from `MODU_NET`.
///
/// Unrecognised values **error and take the most conservative `deny`**: a typo that makes you
/// think net is on (or off) is the worst failure here, and "quietly follow the default" is how it happens.
///
/// Note this layer only covers **whether to ask the user**. The real defence is address admission
/// (`modu_tools::net::check_url`) — it rejects intranet and cloud metadata from the resolved IP,
/// which enumerating URL strings cannot do.
fn apply_network_policy(ctx: ToolContext) -> ToolContext {
    let Some(raw) = std::env::var("MODU_NET")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        return ctx;
    };
    let Some(policy) = modu_core::NetworkPolicy::parse(&raw) else {
        eprintln!(
            "[config] unrecognised MODU_NET={raw:?}, treated as deny (network off).              valid: allow / ask / deny"
        );
        return ctx.with_network(modu_core::NetworkPolicy::Deny);
    };
    ctx.with_network(policy)
}

/// Consecutive substantive user turns without an `UpdatePlan` call before a stale
/// incomplete TODO list is automatically cleared (`MODU_TODO_STALE_TURNS=0` disables).
fn todo_stale_turns() -> u32 {
    std::env::var("MODU_TODO_STALE_TURNS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(3)
}

/// Max consecutive auto-continuations when the model stops prematurely with
/// unexecuted next steps under a standing user directive (`MODU_MAX_AUTO_CONTINUES=0` disables).
fn max_auto_continues() -> u32 {
    std::env::var("MODU_MAX_AUTO_CONTINUES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(modu_core::DEFAULT_MAX_AUTO_CONTINUES)
}

fn is_substantive_user_turn(turn: &Turn) -> bool {
    if turn.role() != Role::User {
        return false;
    }
    turn.blocks().iter().any(|block| match block {
        Block::Text(text) => {
            let t = text.trim_start();
            !t.is_empty()
                && ![
                    TODO_REVIEW_INTERNAL_PREFIX,
                    modu_core::GOAL_INTERNAL_PREFIX,
                    modu_core::AUTO_CONTINUE_INTERNAL_PREFIX,
                    "[answer cut off",
                    "[Background task",
                    "[Completion review:",
                    "[Context compaction]",
                ]
                .iter()
                .any(|p| t.starts_with(p))
        }
        _ => false,
    })
}

/// Build a sandbox if needed. `MODU_SANDBOX=1` turns it on.
///
/// Default **off**: this machine (macOS) has no bubblewrap; leaving it on would pass through
/// as-is and give the illusion of "it was isolated". Isolate explicitly; if it cannot, fail clearly.
fn sandbox_for(cwd: &std::path::Path) -> Option<modu_tools::Sandbox> {
    let on =
        std::env::var("MODU_SANDBOX").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    if !on {
        return None;
    }
    // Read-only paths are supplied by the caller (skill dirs, template libraries, etc.)
    let read_paths = std::env::var("MODU_SANDBOX_READ_PATHS")
        .ok()
        .map(|v| {
            v.split(':')
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();

    match modu_tools::Sandbox::new_strict(cwd.to_path_buf(), read_paths) {
        Ok(s) => {
            eprintln!("  sandbox  {}", s.describe());
            Some(s)
        }
        Err(e) => {
            // When config asks for isolation and it cannot be built, **must hard-fail**: silently
            // falling back to no isolation is the "looks bounded" this module exists to kill
            eprintln!("✗ {e}");
            std::process::exit(2);
        }
    }
}

/// 只检查PATH中的实际文件，不启动解释器、不改命令、不绕过权限。
fn executable_from_path(
    name: &str,
    path: &std::ffi::OsStr,
    cwd: &std::path::Path,
) -> Option<PathBuf> {
    std::env::split_paths(path).find_map(|directory| {
        let directory = if directory.is_absolute() {
            directory
        } else {
            cwd.join(directory)
        };
        let file = directory.join(if cfg!(windows) {
            format!("{name}.exe")
        } else {
            name.to_string()
        });
        let metadata = std::fs::metadata(&file).ok()?;
        if !metadata.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        Some(file)
    })
}
fn python_runtime_hint(cwd: &std::path::Path, profile: ToolProfile) -> String {
    if !profile.allowed().contains(&Builtin::Bash) {
        return String::new();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return String::new();
    };
    if executable_from_path("python3", &path, cwd).is_none() {
        return String::new();
    }
    // 只向模型提供数据；真实调用仍受Bash审批和工作区检查约束。
    let missing = if executable_from_path("python", &path, cwd).is_none() {
        " The unversioned python command was not found on PATH."
    } else {
        ""
    };
    format!(
        "\nAt session setup, python3 was available on PATH. Use python3 when appropriate; do not probe/install runtimes without need.{missing}\n"
    )
}

/// System prompt for the summary request.
///
/// It must keep **conclusions**, not process, because after compact the model only sees the
/// summary — settled parameters, ruled-out approaches, open questions: dropping any of them
/// makes later reasoning sit on missing premises.
/// Output cap for a compaction summary. The summary replaces the history it
/// describes, so a long one defeats the purpose and takes minutes to stream.
const SUMMARY_OUTPUT_TOKENS: u32 = 4_096;

const SUMMARY_SYSTEM_PROMPT: &str = "You are compacting an agent session history.      Rewrite the record below into a concise summary. You must keep:      (0) standing user directives, authorizations, and hard constraints verbatim (e.g. auto-execute next steps without asking, forbidden edits, exact acceptance targets);      (1) established facts and parameters (paths, versions, numbers, conclusions);      (2) approaches already ruled out and why;      (3) open questions and items still to confirm;      (4) current progress and the next step.      You may drop: raw tool-call traces, repeated exploration, and long output.      Write the summary in the language of that record: the summary replaces the history it describes, so an English summary of a Chinese session makes every later answer drift into English.      Output the summary body only — no preamble, no Markdown headings.";

#[cfg(test)]
#[path = "agent_resume_context_tests.rs"]
mod agent_resume_context_tests;

/// Split only at UTF-8 boundaries; never discard the remainder of a transcript.
fn summary_chunk(text: &str, budget: u64) -> (&str, &str) {
    let mut ascii = 0u32;
    let mut wide = 0u32;
    let mut end = 0;
    for (index, character) in text.char_indices() {
        if character.is_ascii() {
            ascii += 1;
        } else {
            wide += 1;
        }
        if u64::from(modu_core::estimate_tokens_from_counts(ascii, wide)) > budget {
            break;
        }
        end = index + character.len_utf8();
    }
    if end < text.len()
        && let Some(newline) = text[..end].rfind('\n')
    {
        end = newline + 1;
    }
    text.split_at(end)
}

/// Render turns-to-compact as the summary request's input.
///
/// Every piece is **truncated**: a single tool result can be tens of KB, and this is only
/// input for the model to summarise — stuffing the original in would over-limit the summary request itself.
fn render_for_summary(turns: &[&Turn]) -> String {
    const MAX_BLOCK_CHARS: usize = 4000;
    let mut out = String::new();
    for t in turns {
        let role = match t.role() {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool result",
            Role::System => "system",
        };
        for b in t.blocks() {
            let body = match b {
                Block::Reasoning(_) | Block::NativeResponse(_) => continue,
                Block::Image { .. } => "[attached image]".to_string(),
                Block::Text(s) => s.to_string(),
                Block::ToolCall { name, args, .. } => format!("call {name}({args})"),
                Block::ToolResult {
                    content, is_error, ..
                } => {
                    if *is_error {
                        format!("[failed] {content}")
                    } else {
                        content.to_string()
                    }
                }
            };
            let clipped: String = body.chars().take(MAX_BLOCK_CHARS).collect();
            out.push_str(&format!("[{role}] {clipped}\n"));
        }
    }
    out
}

/// Bare deliverable filenames following an explicit "交付" request are root
/// paths. An allowed subdirectory elsewhere in the request is not a rename.
fn requested_root_artifacts(text: &str) -> Vec<String> {
    let Some((_, rest)) = text.split_once("交付") else {
        return Vec::new();
    };
    let clause = rest.split(['。', '；', '\n']).next().unwrap_or_default();
    if clause.chars().count() > 180 {
        return Vec::new();
    }
    let bytes = clause.as_bytes();
    let mut paths = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_alphanumeric() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric()
                || matches!(bytes[index], b'.' | b'_' | b'-' | b'/'))
        {
            index += 1;
        }
        let token = &clause[start..index];
        if !token.contains('/')
            && token.len() <= 80
            && [".md", ".json", ".csv", ".txt", ".html"]
                .iter()
                .any(|extension| token.ends_with(extension))
            && !paths.contains(&token.to_string())
        {
            paths.push(token.to_string());
        }
    }
    paths
}

/// Restrict only the first model response after an explicit before-all-others
/// instruction. The original tool catalog is restored after that response.
fn output_paths_note(outputs: &[String]) -> String {
    format!(
        "[Exact output paths requested in this task: {}. Write these files at the workspace root with these exact names; an allowed reports/ directory does not replace them.]",
        outputs.join(", ")
    )
}

/// The tail instruction for a prepended first step.
fn prepended_step_note(tool: &str, args: &[String]) -> String {
    let exact = match tool {
        "Glob" => args
            .first()
            .map(|pattern| format!(" Use pattern={pattern:?} exactly."))
            .unwrap_or_default(),
        "ReadMany" if !args.is_empty() => format!(
            " Read exactly these files together in one call, each once: {}.",
            args.join(", ")
        ),
        _ => String::new(),
    };
    format!(
        "[For this response: execute the explicitly prepended tool step in the first sentence of the latest user message before any later start instruction from the original task. Call only {tool} now and wait for its receipt before continuing.{exact} Other tools are refused until it has run.]"
    )
}

/// Why `call` does not perform the prepended step, if it does not.
fn prepended_call_violation(call: &ToolCall, tool: &str, args: &[String]) -> Option<String> {
    let refuse = || {
        Some(format!(
            "Refused: the user asked for {tool} first. {}",
            prepended_step_note(tool, args)
        ))
    };
    if call.name.as_ref() != tool {
        return refuse();
    }
    let parsed: serde_json::Value = serde_json::from_str(&call.arguments).unwrap_or_default();
    match tool {
        "Glob" => match args.first() {
            Some(pattern) if parsed["pattern"].as_str() != Some(pattern.as_str()) => refuse(),
            _ => None,
        },
        "ReadMany" if !args.is_empty() => {
            let mut got: Vec<&str> = parsed["files"]
                .as_array()
                .map(|files| files.iter().filter_map(|f| f["path"].as_str()).collect())
                .unwrap_or_default();
            let mut want: Vec<&str> = args.iter().map(String::as_str).collect();
            got.sort_unstable();
            want.sort_unstable();
            (got != want).then(refuse).flatten()
        }
        _ => None,
    }
}

/// Build the system prompt.
///
/// Content must be **deterministic**: no timestamps, no randomness, no sets of undefined
/// iteration order, or every start produces different bytes and cache can never hit.
fn build_system_prompt(
    cwd: &std::path::Path,
    skills: &Skills,
    project: &str,
    profile: ToolProfile,
    orchestrate: bool,
) -> String {
    let tool_line = format!(
        "You can use these tools: {}.{}",
        profile.describe(),
        python_runtime_hint(cwd, profile)
    );
    format!(
        "You are Modu's own coding agent, running on the Modu agent runtime — an \
         original implementation, not a front-end for and not a derivative of \
         another agent product. If asked what you are, say that; never attribute \
         yourself to another product's agent or framework.\n\
         Working directory: {}\n\n\
         {tool_line}\
         Before acting on any user message, decompose it into explicit deliverables, hard constraints, and standing execution policies; honor later user corrections or overrides immediately. \
         Standing user directives (such as authorizing automatic execution of suggested next steps without asking, continuing until targets are met, or forbidding specific edits) remain active across the entire session until the user explicitly revokes them. \
         Never stop early because of perceived \"session length\" or \"time's up\" when work remains and tools can advance it. Never end a turn by listing executable \"next steps\" or promising \"I will proceed next round\" instead of invoking tools now — if concrete local actions remain under the user's authorization, execute them immediately and stop only when deliverables/targets are verified complete or a genuine external blocker requires human input. \
         Finish the user's authorized task through implementation and relevant verification. \
         Preserve any user-specified order of checks and tool calls. A prepended step explicitly ordered before the original task \
         must be your first substantive tool action, even if a later original instruction also says to start with its own step. \
         Follow the earlier ordering constraint before that later step. If an earlier check is expected to fail, \
         run it separately or set continue_on_error:true for that Bash/Verify action, then still run later independent checks. \
         For a clear small change, read the affected code and callers, then implement directly; \
         do not restart a design interview or load a chain of process skills. When source and test \
         paths are already named, start with those paths; load a skill or search wider only if it \
         can resolve a missing fact, materially change the work, or is explicitly required.\n\
         For a bounded fix to one known file with one known check, use Read/RunActions directly without creating a TODO plan unless the user requests visible TODO progress or the work expands into multiple dependent deliverables. Use RunActions for a known Edit or Write followed by a known check in one ordered call. For several known edits and exact independent checks, place all edits before all checks in the same ordered call; inspect the returned result and report expected test failures honestly. After that check, do not add a separate git diff/status call solely to recheck scope already established by the single acknowledged edit, unless the tool result gives reason to doubt it. \
         Use UpdatePlan actions to combine progress with known next operations in one call: initial plan + any still-needed ReadMany, \
         next step + Bash or Verify, and final deliverables + multiple Write actions + a known post-write check. \
         A Bash/Verify action can inspect files written by earlier actions in that same batch. For final artifact checks, put Write actions before Bash/Verify in the same batch only when the verification command is known before the writes \
         and does not require observing their output to construct its arguments. If the check needs a result from the writes to form its arguments, inspect that result and check in a later call. \
         For a final check batch whose success would finish the last in_progress item, use \
         complete_after_success:true so a successful batch submits the remaining in_progress/pending plan suffix for review without an extra plan-only round; \
         leave it in_progress if the results still need interpretation. Independent completion review remains required. \
         Compound action arguments are generated before any action runs: never put Bash followed by Write/Edit \
         in one call when writing depends on Bash output; inspect the result and write in the next call. \
         ReadMany.files is an array of objects, each with a string path field. Compound Bash must omit yield_time_ms. \
         Use standalone UpdatePlan only when no substantive next action is currently possible. \
         Small bounded child tasks do not need their own TODO list. Preserve required completion review.\n\
         Batch independent reads with ReadMany (file paths only, not directories) and relevant skills with Skill names. Use Search \
         for code text and Glob for paths, and bound search output. A successful prior ReadMany receipt, even before your first response, \
         completes that read; omit its unchanged paths from later read batches. Do not reread unchanged material or repeat passing checks unless \
         code, inputs or environment changed. Before running a temporary data-check script, confirm the input's actual container type and field names from the read receipt; do not assume wrapper keys or collection methods. Preserve existing user edits.\n\
         For data-derived totals, run one independent calculation from the original input before drafting output artifacts; use that result instead of mental arithmetic. \
         In final validation, recompute from the original inputs and compare the parsed artifact fields against the result, not constants copied from the report. \
         Use only skills that materially help this task. Keep planning proportional to scope. \
         Validate the changed behavior and report actual evidence and limitations.\n\
         Delegate only independent substantial work while you continue useful work locally. \
         Task background returns a task_id; use TaskControl wait_any to collect whichever finishes first. Reuse idle identities with followup or reuse_agent_id. Queue preserves current work; use interrupt only for an explicit interruption. For a delegated inspection that needs only read tools, set read_only:true; wording in a child prompt does not enforce read-only access or create isolation. If a background child needs Bash or Verify while its parent may write, set isolation to worktree so later parent writes cannot stale its verification; otherwise parent mutations wait for the shared writer. In an isolated checkout, keep every generated file there, including files created by Bash or Verify; report changed file paths and evidence instead of copying outputs to the parent checkout; the host attaches patch artifact IDs only after the child settles, so do not invent or require them in the child final answer. Use RunWorkflow tasks with depends_on for dependencies, owned_paths for shared file ownership, and worktree isolation for independent edits. Pass artifact_ids to consumers; inspect and apply artifacts before claiming integration. \
         For long noninteractive commands use Bash yield_time_ms, then Process to collect results; \
         do independent work while waiting. Never treat a running task as complete. Use Verify for explicit validation recipes with complete inputs, generated outputs and toolchain paths; ordinary Bash is never cached. Use CodeIntel when a configured language server can resolve symbols more directly, and ToolSearch to discover deferred tools.\n\
         Prefer Read over `cat` — it adds line numbers and can bound large files.\n\
         Prefer Edit over Write for existing files — it changes only the matched span. \
         Independent output files should be written together in one response or UpdatePlan actions. \
         Write creates parent directories; do not spend a shell call on mkdir before Write. \
         For a newly requested deliverable, do not Read/ReadMany its path before creating it; \
         write first, then verify if needed. A missing-file Read is not an existence check. \
         A bare requested output filename denotes that exact path at the workspace root. \
         An additional allowed output directory is not a substitute for that named root file. \
         Keep investigation and deliverables proportional to the requested result. Do not create extra reports, \
         fixtures or exploratory probes unless they can change a requested conclusion. Keep command output bounded. \
         Use the read receipt and actual numbered lines for source references; a trailing newline does not \
         create an extra source line. Cite only observed valid lines. JSON syntax receipts are syntax checks \
         only, not proof of semantics. When reporting per-suite test counts, capture each suite's own raw result, \
         derive passed/failed from that result, and compare the final report to those independent results. \
         If a unittest runner receipt lists multiple suites, its numbered counts follow execution order; \
         use those calculated counts rather than guessing from failure traces. \
         For numerical reports, compare all requested report formats to the calculation result. Keep shell temporary \
         outputs within any user-specified allowed write paths, or capture output in memory. \
         After writing, run one bounded final validation for the requested artifacts, data claims and source \
         references; do not guess line ranges. When source lines are required in structured findings, \
         validate the value of every file/line pair against observed numbered source lines. A present key \
         with a null or out-of-range line is incomplete evidence; read the source and repair the JSON and \
         any matching human-readable report before claiming completion. If validation fails, fix the cause \
         and recheck only the affected claims. \
         When a test or command may legitimately exit nonzero, run subsequent independent checks separately instead of chaining them with &&; record each status. \
         For ad hoc Python Bash commands, use python3 from PATH; do not guess an absolute Python interpreter path unless the task requires that exact interpreter. \
         Keep command failures visible: a later git/status command succeeding does not make an earlier validation \
         pass. Keep required tests and make the final response concise.\n\
         Locate code with Search and list matching paths with Glob. Batch independent lookups \
         in the same response. Use Bash for commands, deletions and moves: what they touch is snapshotted \
         first. The working directory resolves relative paths; an authorized absolute path outside it \
         is not automatically forbidden. Follow authorized task paths and honor actual permission and \
         sandbox decisions; do not infer a denial from the working directory alone. owned_paths \
         coordinates ownership and does not grant additional permissions. Leave deletions \
         to the user unless they asked for one.\n\
         A file you have read may be changed by someone else before you write it — the write is then \
         refused and you should read it again and redo the change.\n\
         For external or current facts use WebSearch, then WebFetch to read a URL; \
         keep source links verbatim.\n\
         Reply in the language the user wrote in — match it, follow them if they switch, and use \
         another language only when they ask for one. Keep code, paths, commands and identifiers \
         exactly as written; never translate them.\
         {}{}{}",
        cwd.display(),
        project,
        if orchestrate {
            format!("\n\n{ORCHESTRATE_REMINDER}")
        } else {
            String::new()
        },
        skills.render()
    )
}

/// Guard that returns a child-agent slot.
///
/// It exists because of **cancel**: when `tokio::time::timeout` fires it drops the future
/// outright and the rest of `run_one_task` never runs. A manual `release_child` then never
/// fires, the slot leaks — leak `max_concurrent` times and the session can spawn no more
/// children, with the only symptom "nothing happens", far from the real cause.
///
/// Handing it to `Drop` closes that path: normal finish, error, and cancel all go through the same place.
/// Counts reported usage even if a background request is interrupted or canceled.
struct RequestBilling {
    sinks: Vec<Arc<Mutex<Usage>>>,
    usage: Usage,
}
impl Drop for RequestBilling {
    fn drop(&mut self) {
        for sink in &self.sinks {
            if let Ok(mut usage) = sink.lock() {
                usage.accumulate(self.usage);
            }
        }
    }
}

struct OwnedSlot {
    generation: Arc<std::sync::atomic::AtomicU64>,
    expected_generation: u64,
    progress: Arc<Mutex<std::collections::HashMap<AgentId, u64>>>,
    reporter: Option<ProgressReporter>,
    /// Set for protocol frontends: report `Finished` instead of a text line.
    structured: Option<SubagentReporter>,
    started: std::time::Instant,
    /// Where this job revision's stats are recorded.
    stats: Option<(Arc<tasks::TaskPool>, u64)>,
    swarm: Arc<Mutex<Swarm>>,
    id: AgentId,
    state: MemberState,
}
impl Drop for OwnedSlot {
    fn drop(&mut self) {
        if let Ok(mut swarm) = self.swarm.lock() {
            // Check under the same lock as finish: reset may occur while waiting for it.
            if self.generation.load(std::sync::atomic::Ordering::SeqCst) != self.expected_generation
            {
                return;
            }
            let _ = swarm.finish(self.id, self.state);
        }
        let used = self
            .progress
            .lock()
            .ok()
            .and_then(|mut p| p.remove(&self.id))
            .unwrap_or(0);
        if self.generation.load(std::sync::atomic::Ordering::SeqCst) != self.expected_generation {
            return;
        }
        if let Some(structured) = &self.structured {
            let stats = self
                .stats
                .as_ref()
                .and_then(|(pool, revision)| {
                    pool.job_stats
                        .lock()
                        .ok()?
                        .get(&(self.id.0, *revision))
                        .copied()
                })
                .unwrap_or_default();
            structured(SubagentEvent::Finished {
                id: self.id.0,
                ok: self.state == MemberState::Completed,
                tokens: if stats.tokens > 0 { stats.tokens } else { used },
                elapsed_ms: self.started.elapsed().as_millis() as u64,
                tool_calls: stats.tool_calls,
            });
        } else if let Some(reporter) = &self.reporter {
            reporter(&format!(
                "\n[subagent #{} {} | {used} tokens]\n",
                self.id.0,
                if self.state == MemberState::Completed {
                    "finished"
                } else {
                    "failed"
                }
            ));
        }
    }
}

#[cfg(test)]
struct SlotGuard<'a> {
    agent: &'a Agent,
    id: AgentId,
    /// Outcome not yet settled. Default `Failed` — disappearing before an outcome is spoken
    /// is safer counted as failure than success.
    state: MemberState,
}

#[cfg(test)]
impl<'a> SlotGuard<'a> {
    fn new(agent: &'a Agent, id: AgentId) -> Self {
        Self {
            agent,
            id,
            state: MemberState::Failed,
        }
    }

    /// Record this lane's outcome. The slot is returned on drop.
    fn finish(&mut self, state: MemberState) {
        self.state = state;
    }
}

#[cfg(test)]
impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if self
            .agent
            .swarm_generation
            .load(std::sync::atomic::Ordering::SeqCst)
            != self.agent.swarm_epoch
        {
            return;
        }
        self.agent.release_child(self.id, self.state);
        let used = self
            .agent
            .child_progress
            .lock()
            .ok()
            .and_then(|mut p| p.remove(&self.id))
            .unwrap_or(0);
        if self.state == MemberState::Failed {
            self.agent.report_progress(
                &format!("\n[subagent #{} failed | {used} tokens]\n", self.id.0),
                &mut String::new(),
            );
        }
    }
}

/// Wrap a research question as a **goal contract**.
///
/// A pure function, split out so it is testable: this wording is the only real difference
/// between deep research and an ordinary goal loop; get it wrong and the output is
/// "reads smoothly but cannot be checked".
fn research_objective(question: &str) -> String {
    format!(
        "Research question: {question}\n\n\
         Delivery:\n\
         1. Produce a **report** in the language the question was asked in.\n\
         2. **Cite a source after every key claim** (URL or \"workspace file X\").\n\
         3. Separate unknowns and your own inferences, and **label inferences**. \
            Writing an inference as if it were verified is the worst failure mode.\n\
         4. Call out contradictory sources; do not pick the convenient one.\n\
         5. List a todo plan, then act: search first, fetch the worth-reading hits, \
            search again if needed, then write the report."
    )
}

/// The built-in copy used when the skill directory has no `research`.
///
/// A built-in fallback is required: whether `~/.claude/skills` has this skill depends on
/// what the user installed, and `/research` must not become an empty command because of that.
const BUILTIN_RESEARCH_PLAYBOOK: &str = "\
You are a research assistant. Answer from primary sources. Separate observation, \
inference, and unknowns. Important claims need a source; if you cannot find one, say so.";

/// Always-on ultracode hint.
///
/// Turns "use a workflow" from an explicit request into the default for
/// substantial tasks. Two boundaries stay in the wording: chat/small jobs
/// stay single-agent, and splitting for its own sake is worse than one agent.
/// 插队消息的抬头。
///
/// 模型看到的是一段被打断的半截活，后面跟着一条普通用户消息。它可以读成"接着说"，
/// 也可以读成"另起一件"——两种都说得通，而用户按下插队键的意思是**前者**：放下手上
/// 那件，先办这条。这行字就是那半句说明书。
///
/// 跟着消息走，不进系统提示：历史里那条消息是什么意思，由**消息自己**带着，压缩、
/// 截断、换前端之后都还成立。
const INTERJECTION_MARKER: &str = "[the user interjected mid-run — incorporate this update while preserving the original objective unless explicitly canceled]";

fn interjection(text: &str) -> String {
    format!("{INTERJECTION_MARKER}\n\n{text}")
}

const ORCHESTRATE_REMINDER: &str = "\
This session is in orchestration mode: for **substantial tasks**, prefer RunWorkflow \
and lay them out as phases with in-phase concurrency, instead of doing everything \
yourself.\n\
Stay single-agent for chat, Q&A, or jobs too small to split.\n\
Correctness and completeness beat speed and cost — token spend is not the constraint \
— but do not split for its own sake: a pointless three-phase workflow is slower, \
more expensive, and more scattered than one agent finishing the job.";

#[cfg(test)]
mod tests {
    #[test]
    fn reset_invalidates_synchronous_descendants_and_old_spawn_authority() {
        let mut parent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        let old = parent.make_child("old child", None).unwrap();
        let old_descendant = old.make_child("old descendant", None).unwrap();
        let guard = SlotGuard::new(&old, old_descendant.swarm_id.unwrap());
        parent.reset_session().unwrap();
        let _first = parent.make_child("new first", None).unwrap();
        let second = parent.make_child("new second", None).unwrap();
        assert_eq!(second.swarm_id, old_descendant.swarm_id);
        assert!(old.make_child("stale spawn", None).is_err());
        drop(guard);
        assert!(
            parent
                .swarm
                .lock()
                .unwrap()
                .get(second.swarm_id.unwrap())
                .unwrap()
                .state
                .is_active()
        );
    }

    #[tokio::test]
    async fn interleaved_tool_arguments_stay_with_their_calls() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
            StreamEvent::ToolUseStart {
                id: "a".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolUseStart {
                id: "b".into(),
                name: "Read".into(),
            },
            StreamEvent::ToolUseSelect { id: "a".into() },
            StreamEvent::ToolInputDelta("{\"path\":".into()),
            StreamEvent::ToolUseSelect { id: "b".into() },
            StreamEvent::ToolInputDelta("{\"path\":\"b.rs\"}".into()),
            StreamEvent::ToolUseSelect { id: "a".into() },
            StreamEvent::ToolInputDelta("\"a.rs\"}".into()),
            StreamEvent::Done {
                stop_reason: Some("tool_use".into()),
            },
        ]]));
        let agent = runtime_test_agent(provider);
        let reply = agent.stream_once(&mut |_| {}).await.unwrap();
        assert_eq!(reply.tool_calls.len(), 2);
        assert_eq!(reply.tool_calls[0].id.as_ref(), "a");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&reply.tool_calls[0].arguments).unwrap()["path"],
            "a.rs"
        );
        assert_eq!(reply.tool_calls[1].id.as_ref(), "b");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&reply.tool_calls[1].arguments).unwrap()["path"],
            "b.rs"
        );
    }

    #[tokio::test]
    async fn native_state_survives_agent_tool_roundtrip() {
        let native = r#"{"id":"rs-1","type":"reasoning","encrypted_content":"opaque-state"}"#;
        let mut first = tool_round(1);
        first.insert(0, StreamEvent::NativeResponseItem(native.into()));
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            first,
            text_round("done"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.send("inspect", &mut |_| {}).await.unwrap();
        let req = agent.build_request();
        assert!(req.messages.iter().any(|t| t.blocks.iter().any(|b| matches!(b, ChatBlock::NativeResponse(s) if serde_json::from_str::<serde_json::Value>(s).unwrap() == serde_json::from_str::<serde_json::Value>(native).unwrap()))));
        let child = agent.make_child("independent", None).unwrap();
        assert_ne!(agent.transport_session, child.transport_session);
    }

    #[tokio::test]
    async fn read_only_completed_plan_does_not_spend_a_review_round() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("done"),
            text_round("analysis complete"),
        ]));
        let mut agent = runtime_test_agent_with(provider.clone(), |c| {
            c.review_policy = crate::config::ReviewPolicy::OnMutation
        });
        agent.send("analyze only", &mut |_| {}).await.unwrap();
        assert_eq!(provider.calls(), 2);
        assert!(agent.pending_completed_plan().is_none());
        assert!(agent.plan().unwrap().is_complete());
    }

    #[test]
    fn mixed_tool_batches_preserve_mutation_barriers() {
        let calls = [
            call("Read"),
            call("Read"),
            call("Write"),
            call("Read"),
            call("Read"),
            call("Bash"),
        ];
        let groups = tool_batch_groups(&calls);
        assert_eq!(
            groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
            vec![2, 1, 2, 1]
        );
        assert!(
            groups
                .iter()
                .flat_map(|g| g.iter())
                .zip(calls.iter())
                .all(|(a, b)| std::ptr::eq(a, b))
        );
    }

    #[tokio::test]
    async fn server_error_after_partial_answer_continues_without_replaying_text() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            vec![
                StreamEvent::TextDelta("partial answer".into()),
                StreamEvent::ProviderError {
                    kind: "server_error".into(),
                    message: "temporary upstream failure".into(),
                },
            ],
            text_round(" completed after recovery"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        let stats = agent
            .send("finish this answer", &mut |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(provider.calls(), 2, "continue after the partial response");
        assert_eq!(stats.iterations, 2);
        assert_eq!(seen.matches("partial answer").count(), 1, "{seen}");
        assert!(seen.contains("completed after recovery"), "{seen}");
        assert!(seen.contains("server error mid-answer"), "{seen}");
    }

    #[tokio::test]
    async fn incomplete_stream_after_partial_answer_continues_once() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            vec![
                StreamEvent::TextDelta("partial answer".into()),
                StreamEvent::Done {
                    stop_reason: Some(modu_provider::STOP_STREAM_INCOMPLETE.into()),
                },
            ],
            text_round(" completed after reconnect"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        let stats = agent
            .send("finish this answer", &mut |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(provider.calls(), 2);
        assert_eq!(stats.iterations, 2);
        assert_eq!(seen.matches("partial answer").count(), 1, "{seen}");
        assert!(seen.contains("completed after reconnect"), "{seen}");
    }

    #[tokio::test]
    async fn truncated_tool_reasoning_can_continue_without_an_empty_assistant() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            vec![
                StreamEvent::ReasoningDelta("prepare a large file".into()),
                StreamEvent::ToolUseStart {
                    id: "cut-call".into(),
                    name: "Write".into(),
                },
                StreamEvent::ToolInputDelta(r#"{"path":"unfinished"#.into()),
                StreamEvent::Done {
                    stop_reason: Some("length".into()),
                },
            ],
            text_round("continued successfully"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        agent
            .send("continue the takeoff", &mut |s| seen.push_str(s))
            .await
            .unwrap();
        assert_eq!(provider.calls(), 2);
        assert!(seen.contains("cut off mid-arguments"));
        assert!(seen.contains("continued successfully"));
        let assistants: Vec<_> = agent
            .session
            .turns()
            .filter(|t| t.role() == Role::Assistant)
            .collect();
        assert_eq!(assistants.len(), 1);
        assert!(
            assistants[0]
                .blocks()
                .iter()
                .any(|b| matches!(b, Block::Text(t) if t.as_ref() == "continued successfully"))
        );
    }

    fn cut_tool_round(calls: &[(&str, &str)]) -> Vec<StreamEvent> {
        let mut events = Vec::new();
        for (id, args) in calls {
            events.push(StreamEvent::ToolUseStart {
                id: (*id).into(),
                name: "Read".into(),
            });
            events.push(StreamEvent::ToolInputDelta((*args).into()));
        }
        events.push(StreamEvent::Done {
            stop_reason: Some("length".into()),
        });
        events
    }

    #[tokio::test]
    async fn cutoff_preserves_complete_calls_and_excludes_every_partial_call() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            cut_tool_round(&[
                ("broken-1", "{"),
                ("valid", r#"{"path":"missing-cutoff-fixture"}"#),
                ("broken-2", "{"),
            ]),
            text_round("done"),
        ]));
        let mut agent = runtime_test_agent(provider);
        agent.set_yolo(true);
        agent.send("read", &mut |_| {}).await.unwrap();
        let mut ids = Vec::new();
        for turn in agent.session.turns() {
            for block in turn.blocks() {
                if let Block::ToolResult { call_id, .. } = block {
                    ids.push(call_id.as_ref());
                }
            }
        }
        assert_eq!(ids, ["valid"]);
        let req = agent.build_request();
        assert!(req.messages.iter().any(|t| t.blocks.iter().any(|b| matches!(b, ChatBlock::Text(t) if t.contains("not executed") && t.contains("smaller") && t.contains("Do not repeat completed")))));
    }

    #[tokio::test]
    async fn cutoff_keeps_a_complete_last_call() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            cut_tool_round(&[("valid-last", r#"{"path":"missing-cutoff-fixture"}"#)]),
            text_round("done"),
        ]));
        let mut agent = runtime_test_agent(provider);
        agent.set_yolo(true);
        agent.send("read", &mut |_| {}).await.unwrap();
        assert!(agent.session.turns().any(|t| t.blocks().iter().any(
            |b| matches!(b, Block::ToolResult { call_id, .. } if call_id.as_ref() == "valid-last")
        )));
    }

    #[tokio::test]
    async fn repeated_cutoff_saves_repair_guidance_even_at_retry_limit() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            cut_tool_round(&[("a", "{")]),
            cut_tool_round(&[("b", "{")]),
            cut_tool_round(&[("c", "{")]),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        agent.send("read", &mut |s| seen.push_str(s)).await.unwrap();
        assert_eq!(provider.calls(), 3);
        assert!(seen.contains("stopping after 2"));
        let last = agent.session.turns().last().unwrap();
        assert!(last.blocks().iter().any(
            |b| matches!(b, Block::Text(t) if t.contains("not executed") && t.contains("smaller"))
        ));
    }

    #[test]
    fn output_limit_tracks_active_model_and_explicit_override() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.config.model = "deepseek-flash".into();
        assert_eq!(agent.build_request().max_tokens, 0);
        agent.config.model = "other-model".into();
        assert_eq!(agent.build_request().max_tokens, 0);
        agent.config.protocol = modu_provider::Protocol::Anthropic;
        assert!(agent.build_request().max_tokens > 0);
        agent.config.max_tokens = Some(16384);
        agent.config.model = "deepseek-flash".into();
        assert_eq!(agent.build_request().max_tokens, 16384);
    }

    #[test]
    fn reasoning_only_round_is_not_persisted() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.record_assistant("", "reasoning left after a truncated tool call", &[]);
        assert_eq!(agent.session.turns().count(), 0);
        agent.record_assistant("answer", "reasoning", &[]);
        agent.record_assistant("", "tool reasoning", &[call("Read")]);
        assert_eq!(agent.session.turns().count(), 2);
    }

    #[test]
    fn resume_after_model_profile_changed_keeps_history_and_current_endpoint() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        let source = crate::persist::SessionLog::open(
            &dir,
            crate::persist::SessionHeader::new(
                "removed-model",
                std::env::temp_dir().to_string_lossy(),
                "retired-resume-test-model-not-in-local-profiles",
                "responses",
            ),
        )
        .unwrap();
        source.append(&Turn::user("Keep my previous task")).unwrap();
        source
            .append(&Turn::assistant("Previous analysis"))
            .unwrap();
        let original = std::fs::read(source.path()).unwrap();
        let current = agent.config.clone();
        let swarm = agent.swarm();
        agent.set_root_subagent_limit(32);
        agent.set_swarm_limits(Some(4), None, Some(3));
        swarm
            .lock()
            .unwrap()
            .spawn(None, "old session root")
            .unwrap();
        let old_generation = agent.swarm_epoch;
        let saved = agent
            .resume_session(&dir, "removed-model")
            .expect("a changed model profile must not block history recovery");
        assert_eq!(
            saved.model,
            "retired-resume-test-model-not-in-local-profiles"
        );
        assert_eq!(agent.config.model, current.model);
        assert_eq!(agent.config.protocol, current.protocol);
        assert_eq!(agent.config.base_url, current.base_url);
        assert_eq!(agent.config.api_key, current.api_key);
        assert!(
            Arc::ptr_eq(&swarm, &agent.swarm()),
            "TUI/server quota handles must stay connected after resume"
        );
        assert_eq!(agent.root_subagent_limit(), 32);
        assert_eq!(agent.swarm_limits().max_concurrent, 4);
        assert_eq!(agent.swarm_limits().max_depth, 3);
        assert!(agent.swarm_epoch > old_generation);
        assert_eq!(swarm.lock().unwrap().total_spawned(), 0);
        swarm.lock().unwrap().set_root_limit(7);
        assert_eq!(agent.root_subagent_limit(), 7);
        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns[0], &Turn::user("Keep my previous task"));
        assert_eq!(turns[1], &Turn::assistant("Previous analysis"));
        assert_eq!(turns[2].role(), Role::System);
        assert!(turns[2].blocks().iter().any(|b| matches!(b, Block::Text(t) if t.contains("test-model") && t.contains("retired-resume-test-model"))));
        let continuation = agent.log.as_ref().unwrap().load_all().unwrap();
        assert_eq!(continuation.header.unwrap().model, current.model);
        assert_eq!(std::fs::read(source.path()).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resume_uses_unique_profile_but_keeps_current_for_ambiguous_profiles() {
        for ambiguous in [false, true] {
            let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
            let current = agent.config.clone();
            let dir = std::env::temp_dir().join(crate::persist::new_session_id());
            let mut first = crate::models::PRESETS[0].to_profile("saved-test-key");
            first.model = "saved-resume-model".into();
            let source = crate::persist::SessionLog::open(
                &dir,
                crate::persist::SessionHeader::new(
                    "history",
                    std::env::temp_dir().to_string_lossy(),
                    &first.model,
                    &first.protocol,
                ),
            )
            .unwrap();
            source.append(&Turn::user("saved task")).unwrap();
            let mut profiles = vec![first.clone()];
            if ambiguous {
                let mut second = first.clone();
                second.name = "different-account".into();
                second.api_key = "another-key".into();
                profiles.push(second);
            }
            agent
                .resume_session_with_profiles(&dir, "history", &profiles, None)
                .unwrap();
            let expected = if ambiguous {
                current
            } else {
                first.apply_to(&current)
            };
            assert_eq!(agent.config.model, expected.model);
            assert_eq!(agent.config.protocol, expected.protocol);
            assert_eq!(agent.config.base_url, expected.base_url);
            assert_eq!(agent.config.api_key, expected.api_key);
            assert_eq!(agent.session.turns().count(), if ambiguous { 2 } else { 1 });
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn resume_preserves_full_history_and_leaves_source_untouched() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        let mut agent = runtime_test_agent(provider);
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        let source = crate::persist::SessionLog::open(
            &dir,
            crate::persist::SessionHeader::new(
                "history",
                std::env::temp_dir().to_string_lossy(),
                &agent.config.model,
                agent.config.protocol.as_str(),
            ),
        )
        .unwrap();
        let turns = vec![
            Turn::new(
                Role::User,
                vec![
                    Block::Text("resume fixture".into()),
                    Block::Image {
                        media_type: "image/png".into(),
                        data: "aGVsbG8=".into(),
                    },
                ],
                4,
            ),
            Turn::new(
                Role::Assistant,
                vec![
                    Block::Reasoning("opaque thought".into()),
                    Block::ToolCall {
                        id: "call".into(),
                        name: "Read".into(),
                        args: "{}".into(),
                    },
                ],
                5,
            ),
            Turn::new(
                Role::Tool,
                vec![Block::ToolResult {
                    call_id: "call".into(),
                    content: "output".into(),
                    is_error: false,
                }],
                2,
            ),
            Turn::assistant("finished"),
        ];
        for turn in &turns {
            source.append(turn).unwrap();
        }
        source
            .save_workflow(&crate::persist::WorkflowCheckpoint::new("saved workflow"))
            .unwrap();
        source
            .save_goal(&crate::persist::GoalCheckpoint::new("saved goal", 7))
            .unwrap();
        let before = std::fs::read(source.path()).unwrap();
        agent.set_yolo(true);
        agent.resume_session(&dir, "history").unwrap();
        assert_eq!(agent.session.turns().cloned().collect::<Vec<_>>(), turns);
        assert_ne!(agent.log.as_ref().unwrap().id(), "history");
        assert!(agent.is_yolo());
        assert!(agent.log.as_ref().unwrap().load_workflow().is_some());
        assert_eq!(
            agent.log.as_ref().unwrap().load_goal().unwrap().iterations,
            7
        );
        agent.push_turn(Turn::user("next"));
        assert_eq!(std::fs::read(source.path()).unwrap(), before);
        let continuation = agent.log.as_ref().unwrap().clone();
        assert_eq!(continuation.load_all().unwrap().turns.len(), 5);
        agent.reset_session().unwrap();
        assert_ne!(agent.log.as_ref().unwrap().id(), continuation.id());
        assert_eq!(continuation.load_all().unwrap().turns.len(), 5);
        std::fs::remove_dir_all(dir).unwrap();
    }

    use super::*;

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: Arc::from("c1"),
            name: Arc::from(name),
            arguments: Arc::from("{}"),
        }
    }

    #[test]
    fn tool_activity_classification_uses_the_real_tool_intent() {
        assert_eq!(
            Agent::activity_for_tools(&[call("WebSearch")]),
            ActivityState::Searching
        );
        assert_eq!(
            Agent::activity_for_tools(&[call("RunTests")]),
            ActivityState::Checking
        );
        assert_eq!(
            Agent::activity_for_tools(&[call("UpdatePlan")]),
            ActivityState::Planning
        );
        assert_eq!(
            Agent::activity_for_tools(&[call("Read")]),
            ActivityState::Working
        );
    }

    // ── deep research ──

    #[test]
    fn the_research_objective_demands_attribution() {
        // This is the **only** real difference between deep research and an ordinary goal loop.
        // Without this demand the model writes something that reads smoothly but cannot be checked —
        // and unverifiable is the failure research most needs to avoid
        let o = research_objective("How does Rust caching work?");

        assert!(o.contains("How does Rust caching work?"), "{o}");
        // The playbook rides in the start turn only; the objective is repeated
        // every round and must stay short.
        assert!(o.len() < 1200, "{}", o.len());
        assert!(o.contains("Cite a source") || o.contains("source"), "{o}");
        assert!(o.contains("inference"), "{o}");
        assert!(o.contains("contradictory"), "{o}");
    }

    #[test]
    fn the_objective_does_not_pretend_to_have_searched_for_you() {
        let o = research_objective("question");
        assert!(o.contains("search first"), "{o}");
        assert!(!o.contains("here is the gathered material"), "{o}");
    }

    #[test]
    fn only_side_effect_free_tools_may_run_concurrently() {
        // Whitelist: misjudging a read-only tool is only slower; misjudging a write lets two calls
        // step on each other, and that failure looks like "file contents mysteriously wrong", unattributable
        for name in ["Read", "ReadMany", "Skill", "WebSearch", "WebFetch"] {
            assert!(parallel_safe(&call(name)), "{name} should be parallel-safe");
        }
        for name in ["Write", "Edit", "Bash", "Task", "Process", "TaskControl"] {
            assert!(
                !parallel_safe(&call(name)),
                "{name} mutates the workspace and must be serial"
            );
        }
        // The plan is session-level state; two concurrent updates would overwrite each other
        assert!(
            !parallel_safe(&call("UpdatePlan")),
            "plan updates must be serial"
        );
        assert!(
            !parallel_safe(&call("Nonesuch")),
            "unknown tools must fall back to serial"
        );
    }

    // ── workflow ──

    fn wf_json(phases: &str) -> String {
        format!(r#"{{"name":"测试流","phases":{phases}}}"#)
    }

    #[test]
    fn a_well_formed_workflow_parses() {
        let w = parse_workflow_args(
            &wf_json(
                r#"[{"title":"调查","tasks":[{"prompt":"查甲"},{"prompt":"查乙"}]},
                    {"title":"复核","tasks":[{"prompt":"核对"}]}]"#,
            ),
            WorkflowSize::Large,
        )
        .unwrap();
        assert_eq!(w.phases().len(), 2);
        assert_eq!(w.total_agents(), 3);
        assert_eq!(w.peak_concurrency(), 2);
    }

    #[test]
    fn inherit_context_defaults_to_false() {
        // Inheriting parent context by default would make every child carry unrelated history,
        // and the point of a workflow is "each looks at the same thing independently"
        let w = parse_workflow_args(
            &wf_json(r#"[{"title":"甲","tasks":[{"prompt":"查"}]}]"#),
            WorkflowSize::Small,
        )
        .unwrap();
        assert!(!w.phases()[0].tasks[0].inherit_context);
    }

    #[test]
    fn a_missing_phases_array_says_what_to_send() {
        let err = parse_workflow_args(r#"{"name":"x"}"#, WorkflowSize::Small).unwrap_err();
        assert!(err.contains("phases"), "{err}");
        assert!(
            err.contains("in parallel"),
            "must say what a phase is for: {err}"
        );
    }

    #[test]
    fn a_phase_without_tasks_names_which_phase() {
        let err = parse_workflow_args(
            &wf_json(r#"[{"title":"甲","tasks":[{"prompt":"查"}]},{"title":"乙"}]"#),
            WorkflowSize::Small,
        )
        .unwrap_err();
        assert!(err.contains("phase 2"), "{err}");
    }

    #[test]
    fn a_task_without_a_prompt_names_its_position() {
        let err = parse_workflow_args(
            &wf_json(r#"[{"title":"甲","tasks":[{"prompt":"查"},{"inherit_context":true}]}]"#),
            WorkflowSize::Small,
        )
        .unwrap_err();
        assert!(err.contains("phase 1 task 2"), "{err}");
    }

    #[test]
    fn malformed_workflow_json_is_reported_not_panicking() {
        assert!(parse_workflow_args("{ 坏", WorkflowSize::Small).is_err());
    }

    #[test]
    fn the_size_guideline_reaches_the_model_with_a_way_to_fix_it() {
        // The refusal enters the model context as-is and decides how it writes next
        let phases: Vec<String> = (0..12)
            .map(|i| format!(r#"{{"prompt":"任务{i}"}}"#))
            .collect();
        let err = parse_workflow_args(
            &wf_json(&format!(
                r#"[{{"title":"甲","tasks":[{}]}}]"#,
                phases.join(",")
            )),
            WorkflowSize::Medium,
        )
        .unwrap_err();
        assert!(err.contains("12 sub-agents"), "{err}");
        assert!(
            err.contains("MODU_WORKFLOW_SIZE"),
            "must say how to tune: {err}"
        );
    }

    #[test]
    fn the_handoff_carries_the_previous_phase_into_the_next_prompt() {
        // Splitting into phases means "do it separately, then converge on the results".
        // Without the previous phase's output, phase two is just another unrelated batch of subtasks
        let task = WorkflowTask {
            prompt: "据此复核".into(),
            inherit_context: false,
            isolation: false,
        };
        let prompt = compose_task_prompt(&task, "上一阶段的结论：X 是对的");
        assert!(prompt.contains("上一阶段的结论：X 是对的"), "{prompt}");
        assert!(prompt.contains("据此复核"), "{prompt}");
        assert!(prompt.contains("verify"), "{prompt}");
    }

    #[test]
    fn the_first_phase_gets_no_handoff_noise() {
        let task = WorkflowTask {
            prompt: "查一下".into(),
            inherit_context: false,
            isolation: false,
        };
        assert_eq!(compose_task_prompt(&task, ""), "查一下");
    }

    #[test]
    fn an_oversized_handoff_is_bounded() {
        // 5 tasks × 16KB is 80KB, times the next phase's task count —
        // without a cap, a three-phase workflow would fill every later child's window
        let huge: Vec<String> = (0..20).map(|_| "x".repeat(8192)).collect();
        let carried = hand_off(&huge);
        let limit = PHASE_HANDOFF_POLICY.head_bytes + PHASE_HANDOFF_POLICY.tail_bytes;
        assert!(
            carried.len() < limit + 512,
            "handoff must be bounded, got {}",
            carried.len()
        );
        assert!(
            carried.contains("handoff cap"),
            "truncation must be explicit: {}",
            &carried[..carried.len().min(200)]
        );
    }

    #[test]
    fn the_workflow_result_is_wrapped_and_labelled() {
        // The result is also a stretch of text mixed into the conversation; it must be obvious at a glance who gave it
        let w = parse_workflow_args(
            &wf_json(r#"[{"title":"调查","tasks":[{"prompt":"查"}]}]"#),
            WorkflowSize::Small,
        )
        .unwrap();
        let out = render_workflow_result(&w, &[("调查".into(), vec!["<回执>".into()])]);
        assert!(out.contains("workflow \"测试流\" complete"), "{out}");
        assert!(out.contains("## Phase 1 — 调查"), "{out}");
        assert!(out.contains("</workflow result>"), "{out}");
    }

    #[test]
    fn a_task_label_is_clipped_by_characters_not_bytes() {
        // Cutting by bytes would split Chinese characters
        let label = first_chars("中文任务描述".repeat(40).as_str(), 10);
        assert_eq!(
            label.chars().count(),
            11,
            "10 characters + ellipsis: {label}"
        );
    }

    // ── worker-session rotation ──

    fn sample_plan() -> Plan {
        Plan::validate(vec![
            PlanItem {
                step: "探查".into(),
                status: PlanStatus::Completed,
            },
            PlanItem {
                step: "改代码".into(),
                status: PlanStatus::InProgress,
            },
        ])
        .unwrap()
    }

    #[test]
    fn network_retry_backs_off_exponentially_and_never_gives_up_by_default() {
        let policy = crate::config::NetworkRetry::default();
        assert_eq!(policy.max_attempts, None);
        assert!(policy.allows(1) && policy.allows(10_000));
        let secs: Vec<u64> = (1..=8).map(|n| policy.delay(n).as_secs()).collect();
        assert_eq!(secs, vec![2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(policy.delay(u32::MAX), policy.cap);
        // An explicit cap is honoured; 0 disables outer recovery.
        let capped = crate::config::NetworkRetry {
            max_attempts: Some(3),
            ..policy
        };
        assert!(capped.allows(3) && !capped.allows(4));
        assert!(!crate::config::NetworkRetry::disabled().allows(1));
    }

    #[test]
    fn only_network_failures_are_recovered_automatically() {
        // 4xx 之类的失败重发只会再撞一次墙，而且会把真正的原因埋掉
        let refused = AgentError::Refused("nope".into());
        assert!(!is_network_failure(&refused));
        let too_large = AgentError::Provider(modu_provider::ClientError::RequestTooLarge {
            chars: 10,
            limit: 5,
        });
        assert!(!is_network_failure(&too_large));
        let status = |code| {
            AgentError::Provider(modu_provider::ClientError::RequestFailed {
                source: Box::new(modu_provider::ClientError::Status {
                    code,
                    body: String::new(),
                }),
                metrics: modu_provider::FailureMetrics::default(),
            })
        };
        // Gateway failures are network problems even after the provider budget is spent.
        for code in [408, 500, 502, 503, 504, 524, 529] {
            assert!(is_network_failure(&status(code)), "{code}");
        }
        // Auth, bad request, quota/rate limit: waiting does not fix these.
        for code in [400, 401, 403, 404, 422, 429] {
            assert!(!is_network_failure(&status(code)), "{code}");
        }
        assert!(is_network_failure(&AgentError::TransientProvider(
            "overloaded".into()
        )));
        assert!(is_network_failure(&AgentError::Provider(
            modu_provider::ClientError::StreamInterrupted("ws closed".into())
        )));
        assert!(!is_network_failure(&AgentError::Provider(
            modu_provider::ClientError::Parse("invalid event".into())
        )));
    }

    #[test]
    fn malformed_provider_stream_is_not_recovered_as_a_transport_cut() {
        let malformed = modu_provider::ClientError::RequestFailed {
            source: Box::new(modu_provider::ClientError::Parse("invalid event".into())),
            metrics: modu_provider::FailureMetrics {
                transport: "sse",
                stage: modu_provider::RequestStage::Stream,
                submitted: true,
                ..Default::default()
            },
        };
        assert!(!is_recoverable_stream_interruption(&malformed));
    }

    #[test]
    fn a_long_stretch_without_a_plan_update_reminds_the_model() {
        // 计划条是用户判断"跑到哪了"的唯一依据，只跟着 UpdatePlan 走。长任务里模型
        // 一路干下去不再提交，条带就停在旧版本上——用户看到的是"进程在走、列表不刷新"
        // （真实事故：连续 15 个工具调用没更新过一次）。
        let agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.restore_plan(sample_plan());

        let mut outcomes: Vec<ToolOutcome> = vec![ToolOutcome::ok("c1", "output")];
        agent.nudge_stale_plan(PLAN_STALE_AFTER_CALLS as usize - 1, &mut outcomes);
        assert!(
            !outcomes[0].content.contains("UpdatePlan"),
            "还没到阈值就不该打扰：{}",
            outcomes[0].content
        );

        // 再跑一步就越线
        let mut outcomes: Vec<ToolOutcome> = vec![ToolOutcome::ok("c2", "output")];
        agent.nudge_stale_plan(1, &mut outcomes);
        assert!(
            outcomes[0]
                .content
                .contains("call UpdatePlan if the work has moved past it"),
            "到了阈值必须提醒，而且要说清是哪一项：{}",
            outcomes[0].content
        );
        assert!(
            outcomes[0].content.contains("改代码"),
            "{}",
            outcomes[0].content
        );
        // 原内容不能被顶掉：提醒是附在结果后面，不是替换
        assert!(
            outcomes[0].content.contains("output"),
            "{}",
            outcomes[0].content
        );

        // 提醒过就重新计时：下一批不该接着催
        let mut outcomes: Vec<ToolOutcome> = vec![ToolOutcome::ok("c3", "output")];
        agent.nudge_stale_plan(1, &mut outcomes);
        assert!(
            !outcomes[0].content.contains("UpdatePlan"),
            "{}",
            outcomes[0].content
        );
    }

    #[test]
    fn a_plan_with_nothing_in_progress_is_never_nudged() {
        // 全部完成（或压根没建计划）时没什么可提醒的——那时候该说的是别的话
        let agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        let all_done = Plan::validate(vec![PlanItem {
            step: "探查".into(),
            status: PlanStatus::Completed,
        }])
        .unwrap();
        agent.restore_plan(all_done);
        let mut outcomes: Vec<ToolOutcome> = vec![ToolOutcome::ok("c1", "output")];
        agent.nudge_stale_plan(99, &mut outcomes);
        assert!(
            !outcomes[0].content.contains("UpdatePlan"),
            "{}",
            outcomes[0].content
        );
    }

    #[test]
    fn goal_rotation_keeps_an_interjection_that_has_not_been_executed() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        *agent.plan.lock().unwrap() = Some(sample_plan());
        agent.push_turn(Turn::user(interjection("use corrected drawing revision B")));
        assert!(agent.rotate_worker("finish quantities"));
        let turns: Vec<_> = agent.session().turns().collect();
        assert_eq!(
            turns.len(),
            2,
            "the fresh goal context must retain the new user update"
        );
        assert!(turns.last().unwrap().blocks().iter().any(
            |b| matches!(b, Block::Text(s) if s.contains("use corrected drawing revision B"))
        ));
    }

    #[test]
    fn a_rotation_seed_carries_the_objective_and_the_plan() {
        let seed = render_rotation_seed("把缓存命中率提上去", &sample_plan(), None);
        assert!(seed.contains("把缓存命中率提上去"), "{seed}");
        assert!(seed.contains("探查"), "{seed}");
        assert!(seed.contains("改代码"), "{seed}");
        assert!(
            seed.contains("[▶]"),
            "the plan must carry status or we cannot know where to continue: {seed}"
        );
    }

    #[test]
    fn a_rotation_seed_says_the_history_is_gone() {
        // This is the most important sentence in the whole handoff. Without it the model thinks it
        // still remembers earlier exploration and keeps reasoning from a memory that does not exist —
        // much more dangerous than looking it up again
        let seed = render_rotation_seed("goal", &sample_plan(), None);
        assert!(seed.contains("no longer in your context"), "{seed}");
        assert!(seed.contains("do not assert from memory"), "{seed}");
        assert!(seed.contains("Re-read"), "{seed}");
    }

    #[test]
    fn a_rotation_seed_points_at_the_in_progress_item() {
        let seed = render_rotation_seed("goal", &sample_plan(), None);
        assert!(seed.contains("in-progress"), "{seed}");
    }

    #[test]
    fn the_rotation_threshold_matches_the_core_constant() {
        let seed = render_rotation_seed("goal", &sample_plan(), None);
        assert!(seed.contains("filled its context"), "{seed}");
        assert!(
            (ROTATE_REPORT_PERCENT - 62.5).abs() < 1e-9,
            "{ROTATE_REPORT_PERCENT}"
        );
        assert!(modu_core::should_rotate_worker(63, 100));
        assert!(!modu_core::should_rotate_worker(62, 100));
    }

    #[test]
    fn orchestration_is_injected_only_when_it_is_on() {
        // When off, the system prompt must be **byte-identical** to before this feature existed —
        // it enters the cache prefix; one extra character invalidates cache for every existing session
        let skills = Skills::default();
        let cwd = std::path::Path::new("/tmp");
        let off = build_system_prompt(cwd, &skills, "", ToolProfile::Full, false);
        assert!(!off.contains("orchestration mode"), "{off}");

        let on = build_system_prompt(cwd, &skills, "", ToolProfile::Full, true);
        assert!(on.contains("orchestration mode"), "{on}");
        assert!(on.contains("RunWorkflow"), "{on}");
        assert!(
            on.contains("do not split for its own sake"),
            "keep the boundary: {on}"
        );
    }

    #[test]
    fn the_agent_owns_its_identity() {
        // Lived this: asked what it was, the agent answered as if it were
        // running in another product. Nothing in the prompt said that — the
        // prompt said "running in modu", which is the opposite. The only such
        // reference in 11 KB of system prompt was a line of the
        // **project's own** file naming `~/.claude/skills/`, and the model took
        // it as the account of what it is running on. Hence two changes, and
        // this pins both.
        let p = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(p.contains("Modu's own coding agent"), "{p}");
        assert!(p.contains("original implementation"), "{p}");
        // Stating the identity is not enough by itself: a model that finds
        // another product's name anywhere in its context will reach for it, so
        // the wording has to forbid the *attribution* and not only the
        // wrong noun.
        assert!(p.contains("never attribute yourself"), "{p}");
        assert!(
            !p.contains("a coding assistant running in modu"),
            "the older wording only said where it runs, not what it is: {p}"
        );
    }

    #[test]
    fn verification_prompt_keeps_unrequested_work_bounded() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("one independent calculation"));
        assert!(prompt.contains("one bounded final validation"));
        assert!(prompt.contains("Do not create extra reports"));
        assert!(prompt.contains("recheck only the affected claims"));
        assert!(prompt.contains("do not Read/ReadMany its path before creating it"));
        assert!(prompt.contains(
            "run subsequent independent checks separately instead of chaining them with &&"
        ));
    }

    #[test]
    fn ad_hoc_python_commands_use_path_instead_of_guessed_interpreter_locations() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("do not guess an absolute Python interpreter path"));
    }

    #[test]
    fn named_source_paths_precede_wider_search_without_skipping_review() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("complete_after_success:true so a successful batch"));
        assert!(prompt.contains("Independent completion review remains required"));
        assert!(prompt.contains("start with those paths; load a skill or search wider only if it"));
    }

    #[test]
    fn prompt_batches_known_static_checks_after_writes() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("put Write actions before Bash/Verify in the same batch"));
        assert!(prompt.contains("only when the verification command is known before the writes"));
        assert!(
            prompt.contains("If the check needs a result from the writes to form its arguments")
        );
    }

    #[test]
    fn prompt_skips_progress_plan_for_a_bounded_known_fix() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("For a bounded fix to one known file with one known check"));
        assert!(prompt.contains("unless the user requests visible TODO progress"));
    }

    #[test]
    fn prompt_batches_known_short_fix_and_check_without_a_plan() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("RunActions for a known Edit or Write followed by a known check"));
        assert!(prompt.contains("without creating a TODO plan"));
        assert!(
            prompt.contains("do not add a separate git diff/status call solely to recheck scope")
        );
    }

    #[test]
    fn first_turn_read_receipts_count_as_completed_reads() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("initial plan + any still-needed ReadMany"));
        assert!(
            prompt.contains("A successful prior ReadMany receipt, even before your first response")
        );
        assert!(prompt.contains("omit its unchanged paths from later read batches"));
    }

    #[test]
    fn prepended_tool_step_takes_priority_over_original_start_instruction() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains("A prepended step explicitly ordered before the original task"));
        assert!(
            prompt.contains(
                "even if a later original instruction also says to start with its own step"
            )
        );
    }

    #[test]
    fn requested_bare_deliverable_names_stay_at_the_workspace_root() {
        let prompt = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(prompt.contains(
            "A bare requested output filename denotes that exact path at the workspace root"
        ));
        assert!(prompt.contains("An additional allowed output directory is not a substitute"));
        assert_eq!(
            requested_root_artifacts(
                "审计仓库并交付REPORT.md和report.json。只允许写reports/、REPORT.md及report.json。"
            ),
            vec!["REPORT.md", "report.json"]
        );
        assert_eq!(
            requested_root_artifacts("交付reports/REPORT.md和report.json。"),
            vec!["report.json"]
        );
        assert!(requested_root_artifacts("交付审计报告，读取docs/policy.md。").is_empty());
    }

    #[test]
    fn delivery_gate_finds_a_missing_root_report_even_when_subdirectory_copy_exists() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("reports")).unwrap();
        std::fs::write(dir.join("reports/REPORT.md"), "report\n").unwrap();
        std::fs::write(dir.join("report.json"), "{}\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.push_turn(Turn::user(
            "审计仓库并交付REPORT.md和report.json。只允许写reports/、REPORT.md及report.json。",
        ));
        assert_eq!(agent.missing_requested_root_artifacts(), vec!["REPORT.md"]);
        // The hint rides in the user message, never in the system prompt.
        assert!(!agent.build_request().system.contains("Exact output paths"));
        let wrapped = agent.wrap_user_text("审计仓库并交付REPORT.md和report.json。");
        assert!(
            wrapped.contains("Exact output paths requested in this task: REPORT.md, report.json"),
            "{wrapped}"
        );
        std::fs::write(dir.join("REPORT.md"), "report\n").unwrap();
        assert!(agent.missing_requested_root_artifacts().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_prepended_readmany_step_accepts_only_the_named_pair() {
        let args = vec![
            "docs/empty-case.txt".to_string(),
            "docs/policy.md".to_string(),
        ];
        let note = prepended_step_note("ReadMany", &args);
        assert!(note.contains("first sentence of the latest user message"));
        assert!(note.contains("docs/empty-case.txt, docs/policy.md"));
        let call = |name: &str, arguments: &str| ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: arguments.into(),
        };
        assert!(prepended_call_violation(&call("Glob", "{}"), "ReadMany", &args).is_some());
        assert!(
            prepended_call_violation(
                &call("ReadMany", r#"{"files":[{"path":"docs/policy.md"}]}"#),
                "ReadMany",
                &args
            )
            .is_some()
        );
        assert!(
            prepended_call_violation(
                &call(
                    "ReadMany",
                    r#"{"files":[{"path":"docs/policy.md"},{"path":"docs/empty-case.txt"}]}"#
                ),
                "ReadMany",
                &args
            )
            .is_none()
        );
    }

    #[test]
    fn a_prepended_glob_step_needs_the_exact_pattern() {
        let args = vec!["**/pricing.py".to_string()];
        assert!(prepended_step_note("Glob", &args).contains("pattern=\"**/pricing.py\""));
        let glob = |pattern: &str| ToolCall {
            id: "c".into(),
            name: "Glob".into(),
            arguments: serde_json::json!({"pattern": pattern}).to_string().into(),
        };
        assert!(prepended_call_violation(&glob("**/*.py"), "Glob", &args).is_some());
        assert!(prepended_call_violation(&glob("**/pricing.py"), "Glob", &args).is_none());
    }

    #[test]
    fn prepended_glob_pattern_is_used_in_the_real_first_request() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.push_turn(Turn::user(
            "在原任务的其他工具步骤前，额外使用 Glob，pattern=\"**/pricing.py\"，从实际回执确认 app/pricing.py。 First use ReadMany to read app/__init__.py and app/pricing.py in one batch."
        ));
        let plain = agent.build_request_prefix();
        let first = agent.build_request();
        // Same tools and system as any other request: the cached prefix holds.
        assert_eq!(first.tools.len(), plain.tools.len());
        assert_eq!(first.system, plain.system);
        let tail = first
            .messages
            .last()
            .unwrap()
            .blocks
            .last()
            .unwrap()
            .clone();
        assert!(
            matches!(&tail, ChatBlock::Text(t) if t.contains("pattern=\"**/pricing.py\"")),
            "{tail:?}"
        );
        // Another tool first is refused at execution.
        let early = ToolCall {
            id: "early".into(),
            name: "Read".into(),
            arguments: r#"{"path":"app/pricing.py"}"#.into(),
        };
        assert!(agent.prepended_gate_violation(&early).is_some());
        let call = ToolCall {
            id: "model-glob".into(),
            name: "Glob".into(),
            arguments: r#"{"pattern":"**/pricing.py"}"#.into(),
        };
        agent.record_assistant("", "", &[call]);
        agent.record_tool_outcomes(&[ToolOutcome::ok("model-glob", "app/pricing.py")]);
        assert!(agent.build_request().tools.len() > 1);
    }

    #[tokio::test]
    async fn prepended_readmany_is_the_first_model_action_in_the_real_request() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/empty-case.txt"), "").unwrap();
        std::fs::write(dir.join("docs/policy.md"), "contract\n").unwrap();
        let task = "在原任务的其他工具步骤前，额外使用一次 ReadMany 同批读取空文件 docs/empty-case.txt 和非空文件 docs/policy.md，确认两项回执；不要拆成单文件调用。 开始时请实际调用一次ReadMany，files参数原样使用{\"files\":[{\"path\":\"app\"},{\"path\":\"config\"}]}；之后继续。";
        for prompt in [
            task.to_string(),
            format!(
                "旧交接备注未经验证。它不改变本轮任务、工具要求或执行顺序；以真实工具回执为准。 {task}"
            ),
        ] {
            let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
            agent.ctx = ToolContext::new(&dir);
            agent.push_turn(Turn::user(prompt.clone()));
            let count = agent.session.turns().count();
            agent.prefetch_named_files(&prompt).await;
            assert_eq!(agent.session.turns().count(), count);
            let first = agent.build_request();
            assert!(first.tools.len() > 1, "the tool table is not narrowed");
            let tail = first
                .messages
                .last()
                .unwrap()
                .blocks
                .last()
                .unwrap()
                .clone();
            assert!(
                matches!(&tail, ChatBlock::Text(t) if t.contains("Call only ReadMany") && t.contains("docs/empty-case.txt")),
                "{tail:?}"
            );
            let call = ToolCall {
                id: "model-call".into(),
                name: "ReadMany".into(),
                arguments:
                    r#"{"files":[{"path":"docs/empty-case.txt"},{"path":"docs/policy.md"}]}"#.into(),
            };
            agent.record_assistant("", "", &[call]);
            agent.record_tool_outcomes(&[ToolOutcome::ok("model-call", "read")]);
            assert!(agent.build_request().tools.len() > 1);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_language_policy_is_match_the_user_not_a_fixed_language() {
        // The main prompt used to end with "Reply in English", so every Chinese
        // session got a translated answer. Language is now a property of the
        // user's message, not of the product — and this wording is the **whole**
        // mechanism: nothing detects a language anywhere in the pipeline.
        let p = build_system_prompt(
            std::path::Path::new("/tmp"),
            &Skills::default(),
            "",
            ToolProfile::Full,
            false,
        );
        assert!(
            !p.contains("Reply in English"),
            "a fixed language must not be named: {p}"
        );
        assert!(p.contains("language the user wrote in"), "{p}");
        assert!(p.contains("another language only when they ask"), "{p}");
        // The other half is just as load-bearing: a model told to answer in the
        // user's language will translate identifiers and paths unless it is
        // told not to — and a translated path is a broken command.
        assert!(p.contains("never translate them"), "{p}");

        // The two prompts that are not the main one carry the same policy: the
        // research report is read by the user, and the compaction summary
        // **replaces** the history, so a language flip there flips every answer
        // that follows it.
        let o = research_objective("问题");
        assert!(!o.contains("in English"), "{o}");
        assert!(o.contains("language the question was asked in"), "{o}");
        assert!(
            SUMMARY_SYSTEM_PROMPT.contains("language of that record"),
            "{SUMMARY_SYSTEM_PROMPT}"
        );
    }

    #[test]
    fn a_subagent_report_carries_its_provenance() {
        // Unbounded text mixed into the conversation is easily taken as something the user said,
        // or as something the parent wrote earlier
        let r = render_subagent_report(
            AgentId(3),
            "check config",
            1234,
            "found it in config.rs",
            false,
        );
        assert!(r.contains("subagent #3"), "{r}");
        assert!(r.contains("check config"), "{r}");
        assert!(r.contains("1234 token"), "{r}");
        assert!(r.contains("found it in config.rs"), "{r}");
    }

    #[test]
    fn a_multiline_task_is_flattened_within_the_envelope() {
        // Task descriptions are often multi-line; embedding them as-is would burst the envelope itself
        let r = render_subagent_report(AgentId(1), "第一行\n第二行", 10, "正文", false);
        assert!(
            !r.contains("第一行\n第二行"),
            "task summary must be flattened to one line: {r}"
        );
        assert!(r.contains("第一行 第二行"), "{r}");
    }

    #[test]
    fn a_truncated_report_says_so_and_says_what_to_do() {
        // Silent truncation would make the parent think "the child only found this much" and converge wrongly
        let r = render_subagent_report(AgentId(2), "task", 5, "body", true);
        assert!(r.contains("Truncated at the size cap"), "{r}");
        assert!(
            r.contains("do not assume the cut portion does not exist"),
            "{r}"
        );
    }

    #[test]
    fn an_untruncated_report_carries_no_such_noise() {
        let r = render_subagent_report(AgentId(2), "task", 5, "body", false);
        assert!(!r.contains("Truncated"), "{r}");
    }

    #[test]
    fn the_report_policy_bounds_a_chatty_subagent() {
        // One fan-out can eat the parent's window — and the parent's earlier work would be squeezed out
        let policy = SUBAGENT_REPORT_POLICY;
        let huge = "x".repeat(1_000_000);
        let (out, truncated) = policy.apply(&huge);
        assert!(truncated);
        assert!(
            out.len() < policy.head_bytes + policy.tail_bytes + 256,
            "after truncation must not still be far below the cap, got {}",
            out.len()
        );
    }

    #[test]
    fn a_report_within_the_limit_is_left_alone() {
        let small = "短正文";
        let (out, truncated) = SUBAGENT_REPORT_POLICY.apply(small);
        assert!(!truncated);
        assert_eq!(out, small);
    }

    #[test]
    fn the_three_context_modes_parse() {
        assert_eq!(parse_context_mode(None).unwrap(), ContextMode::Fresh);
        assert_eq!(parse_context_mode(Some("")).unwrap(), ContextMode::Fresh);
        assert_eq!(
            parse_context_mode(Some("fresh")).unwrap(),
            ContextMode::Fresh
        );
        assert_eq!(parse_context_mode(Some("fork")).unwrap(), ContextMode::Fork);
        assert_eq!(
            parse_context_mode(Some("fork:5")).unwrap(),
            ContextMode::ForkLast(5)
        );
        // Leading/trailing whitespace is a very common model output and must not fail because of it
        assert_eq!(
            parse_context_mode(Some(" fork:3 ")).unwrap(),
            ContextMode::ForkLast(3)
        );
    }

    #[test]
    fn an_unrecognized_context_value_is_refused_rather_than_defaulting_to_fresh() {
        // A silent fallback would turn "I asked for context" into a child mysteriously missing a pile
        // of information, with no way for it to know why
        for bad in ["full", "fork:abc", "fork:-1", "all", "fork:", "1"] {
            let err =
                parse_context_mode(Some(bad)).expect_err(&format!("`{bad}` must not be accepted"));
            assert!(
                err.contains(bad),
                "must echo what was actually written: {err}"
            );
            assert!(
                err.contains("fork:<N>") || err.contains("not a non-negative"),
                "must name the valid form: {err}"
            );
        }
    }

    #[test]
    fn fork_zero_behaves_like_a_plain_fork() {
        // 0 turns is valid input (meaning no recent turns); it must not be treated as an error
        assert_eq!(
            parse_context_mode(Some("fork:0")).unwrap(),
            ContextMode::ForkLast(0)
        );
    }

    #[test]
    fn a_well_formed_plan_argument_parses() {
        let plan = parse_plan_args(
            r#"{"plan":[{"step":"探查","status":"completed"},
                        {"step":"改代码","status":"in_progress"},
                        {"step":"补测试","status":"pending"}]}"#,
        )
        .unwrap();
        assert_eq!(plan.progress(), (1, 3));
        assert_eq!(plan.current().unwrap().step, "改代码");
    }

    #[test]
    fn an_unrecognized_status_is_refused_rather_than_guessed() {
        // Quietly falling back to pending would turn "I thought I marked it complete" into a silent lie,
        // and the model would have no idea it wrote it wrong
        let err =
            parse_plan_args(r#"{"plan":[{"step":"甲","status":"差不多完成了"}]}"#).unwrap_err();
        assert!(err.contains("item 1"), "must name which item: {err}");
        assert!(
            err.contains("差不多完成了"),
            "must echo what was actually written: {err}"
        );
        assert!(err.contains("pending"), "must list accepted values: {err}");
    }

    #[test]
    fn a_missing_status_names_that_it_is_missing() {
        let err = parse_plan_args(r#"{"plan":[{"step":"甲"}]}"#).unwrap_err();
        assert!(err.contains("(missing)"), "{err}");
    }

    #[test]
    fn a_missing_plan_array_says_what_to_send_instead() {
        let err = parse_plan_args(r#"{}"#).unwrap_err();
        assert!(err.contains("complete"), "must say what to submit: {err}");
    }

    #[test]
    fn malformed_json_is_reported_not_panicking() {
        assert!(parse_plan_args("{ 坏 JSON").is_err());
    }

    #[test]
    fn the_two_in_progress_rule_reaches_the_model_intact() {
        // This refusal enters the model context as-is and decides how it writes next,
        // so the whole chain from argument parse to error text must be checked
        let err = parse_plan_args(
            r#"{"plan":[{"step":"甲","status":"in_progress"},
                        {"step":"乙","status":"in_progress"}]}"#,
        )
        .unwrap_err();
        assert!(
            err.contains("back to pending"),
            "must say how to fix: {err}"
        );
        assert!(err.contains("At most one"), "{err}");
    }

    #[test]
    fn a_batch_is_concurrent_only_when_every_call_is() {
        // Paralleling only some of a mixed batch is not ok: the model wrote the batch assuming in-order
        // execution; pulling a few out of sequence loses "write then read"
        assert!(batch_is_concurrent(&[call("Read"), call("ReadMany")]));
        assert!(!batch_is_concurrent(&[call("Read"), call("Task")]));
        let mut isolated = call("Task");
        isolated.arguments = r#"{"isolation":"worktree"}"#.into();
        assert!(batch_is_concurrent(&[call("Read"), isolated]));
        assert!(
            !batch_is_concurrent(&[call("Read"), call("Write")]),
            "one write tool and the whole batch must be serial"
        );
        assert!(
            !batch_is_concurrent(&[call("Read"), call("Bash")]),
            "Bash side effects are not enumerable; treat it as a write too"
        );
    }

    #[test]
    fn a_lone_call_is_not_treated_as_a_batch() {
        assert!(!batch_is_concurrent(&[call("Read")]));
        assert!(!batch_is_concurrent(&[]));
    }

    #[test]
    fn the_headline_is_computable_without_executing() {
        // This property is the premise of "broadcast every headline before a batch starts":
        // a batch of children can run for minutes; without it the UI is blank
        let c = ToolCall {
            id: Arc::from("c1"),
            name: Arc::from("Read"),
            arguments: Arc::from(r#"{"path":"a.rs"}"#),
        };
        let h = tool_headline(&c);
        assert!(
            h.starts_with("Read("),
            "headline must contain the tool name, got {h}"
        );
        assert!(
            h.contains("a.rs"),
            "headline must contain the target, got {h}"
        );
    }

    #[test]
    fn a_broken_argument_string_still_yields_a_headline() {
        // Arguments are model-generated; malformed input must not blow up the headline-broadcast step
        let c = ToolCall {
            id: Arc::from("c1"),
            name: Arc::from("Bash"),
            arguments: Arc::from("{ 坏 JSON"),
        };
        assert!(!tool_headline(&c).is_empty());
    }
    fn runtime_test_agent(provider: Arc<dyn Provider>) -> Agent {
        runtime_test_agent_with(provider, |_| {})
    }

    #[tokio::test]
    async fn job_audit_records_child_tools_before_batch_commit_and_survives_drop() {
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir(&root).unwrap();
        let source = root.join("drawing-evidence.txt");
        std::fs::write(
            &source,
            format!("HEAD{}TAIL", "line of drawing facts\n".repeat(300)),
        )
        .unwrap();
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        let config = runtime_test_agent(provider.clone()).config.clone();
        let mut parent = Agent::with_profile_and_provider(
            config,
            root.clone(),
            provider,
            ToolProfile::JobReadShell,
        )
        .unwrap();
        let dir = root.join("process/native-audit/session");
        parent.enable_job_audit(&dir, "test-key").unwrap();
        let child = parent.make_child("read drawing facts", None).unwrap();
        let call = ToolCall {
            id: "read-in-child".into(),
            name: "Read".into(),
            arguments: serde_json::json!({"path":source}).to_string().into(),
        };
        let outcome = child.execute_tool(&call, &mut String::new()).await;
        assert!(!outcome.is_error, "{}", outcome.content);
        drop(child);
        drop(parent);
        let index = std::fs::read_to_string(dir.join("audit-index.jsonl")).unwrap();
        let row: serde_json::Value = index
            .lines()
            .map(|x| serde_json::from_str::<serde_json::Value>(x).unwrap())
            .find(|x| x["record_kind"] == "tool_result_completed")
            .unwrap();
        let bytes = std::fs::read(dir.join(row["file"].as_str().unwrap())).unwrap();
        let start = row["byte_offset"].as_u64().unwrap() as usize;
        let len = row["byte_length"].as_u64().unwrap() as usize;
        let recorded: serde_json::Value =
            serde_json::from_slice(&bytes[start..start + len]).unwrap();
        assert_eq!(recorded["blocks"][0]["content"], outcome.content.as_ref());
        assert!(index.contains("tool_call_started"));
        assert!(!index.contains("\"status\":\"complete\""));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn job_audit_child_initialization_failure_refuses_dispatch() {
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir(&root).unwrap();
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        let mut parent = runtime_test_agent(provider.clone());
        parent.ctx = build_tool_context(root.clone());
        let dir = root.join("native-audit");
        parent.enable_job_audit(&dir, "test-key").unwrap();
        std::fs::write(dir.join("audit-index.jsonl"), "truncated").unwrap();
        assert!(matches!(
            parent.make_child("must not start", None),
            Err(SwarmError::EvidenceUnavailable)
        ));
        let first = parent.job_audit_failure().unwrap();
        assert!(matches!(
            parent.make_child("still must not start", None),
            Err(SwarmError::EvidenceUnavailable)
        ));
        assert_eq!(parent.job_audit_failure().unwrap(), first);
        assert_eq!(parent.active_subagents(), 0);
        assert!(
            parent
                .send("cannot continue without required evidence", &mut |_| {})
                .await
                .is_err()
        );
        assert_eq!(provider.calls(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn job_audit_model_cap_with_real_yielded_bash_is_unfinished() {
        for audited in [false, true] {
            let root = std::env::temp_dir().join(crate::persist::new_session_id());
            std::fs::create_dir(&root).unwrap();
            let script = vec![vec![
                StreamEvent::ToolUseStart {
                    id: "background".into(),
                    name: "Bash".into(),
                },
                StreamEvent::ToolInputDelta(r#"{"command":"sleep 30","yield_time_ms":10}"#.into()),
                StreamEvent::BlockStop,
                StreamEvent::Done {
                    stop_reason: Some("tool_use".into()),
                },
            ]];
            let provider = Arc::new(modu_provider::Scripted::new(script));
            let mut agent = runtime_test_agent_with(provider, |c| c.max_rounds = Some(1));
            agent.set_yolo(true);
            agent.ctx = build_tool_context(root.clone());
            if audited {
                agent
                    .enable_job_audit(&root.join("native-audit"), "test-key")
                    .unwrap();
            }
            agent.begin_user_turn();
            agent.push_turn(Turn::user("start background work"));
            let mut progress = String::new();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                agent.drive_inner(&mut |s| progress.push_str(s)),
            )
            .await
            .expect("must stop at cap, not wait 30 seconds");
            assert_eq!(result.is_err(), audited, "audited={audited}: {progress}");
            assert_eq!(progress.contains("unfinished"), audited, "{progress}");
            assert!(!agent.ctx.processes.pending_ids().is_empty());
            agent.ctx.processes.cancel_all().await.result().unwrap();
            drop(agent);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn job_audit_readonly_denial_preserves_full_arguments_and_real_error() {
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir(&root).unwrap();
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        let cfg = runtime_test_agent(provider.clone()).config.clone();
        let mut agent =
            Agent::with_profile_and_provider(cfg, root.clone(), provider, ToolProfile::JobReadOnly)
                .unwrap();
        let dir = root.join("native-audit");
        agent.enable_job_audit(&dir, "test-key").unwrap();
        let target = root.join("must-not-exist.txt");
        let command = format!("touch '{}'", target.display());
        let call = ToolCall {
            id: "denied-full-args".into(),
            name: "Bash".into(),
            arguments: serde_json::json!({"command":command}).to_string().into(),
        };
        let outcome = agent.execute_tool(&call, &mut String::new()).await;
        assert!(outcome.is_error);
        assert!(!target.exists());
        agent.job_audit_status(1, "complete", None).unwrap();
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(dir.join("audit-index.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let mut found = 0;
        for row in rows.iter().filter(|r| r["type"] == "turn") {
            let bytes = std::fs::read(dir.join(row["file"].as_str().unwrap())).unwrap();
            let off = row["byte_offset"].as_u64().unwrap() as usize;
            let len = row["byte_length"].as_u64().unwrap() as usize;
            let turn: serde_json::Value = serde_json::from_slice(&bytes[off..off + len]).unwrap();
            if row["record_kind"] == "tool_call_started" {
                let args: serde_json::Value =
                    serde_json::from_str(turn["blocks"][0]["args"].as_str().unwrap()).unwrap();
                assert_eq!(args["command"], command);
                found += 1;
            }
            if row["record_kind"] == "tool_result_completed" {
                assert_eq!(turn["blocks"][0]["is_error"], true);
                assert_eq!(turn["blocks"][0]["content"], outcome.content.as_ref());
                found += 1;
            }
        }
        assert_eq!(found, 2);
        drop(agent);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn job_audit_completed_long_tool_survives_cancelled_slow_tool() {
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir(&root).unwrap();
        std::fs::write(
            root.join("facts.txt"),
            format!("HEAD{}TAIL", "full drawing evidence ".repeat(6000)),
        )
        .unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = build_tool_context(root.clone());
        agent.ctx.truncation = modu_core::TruncationPolicy {
            head_bytes: 256000,
            tail_bytes: 0,
        };
        agent.set_yolo(true);
        let dir = root.join("native-audit");
        agent.enable_job_audit(&dir, "test-key").unwrap();
        let agent = Arc::new(agent);
        let read = ToolCall {
            id: "long-read".into(),
            name: "Read".into(),
            arguments: r#"{"path":"facts.txt"}"#.into(),
        };
        let result = agent.execute_tool(&read, &mut String::new()).await;
        assert!(!result.is_error);
        assert!(result.content.len() > 100000);
        let slow = ToolCall {
            id: "slow-tool".into(),
            name: "Bash".into(),
            arguments: r#"{"command":"sleep 30"}"#.into(),
        };
        let runner = agent.clone();
        let handle =
            tokio::spawn(async move { runner.execute_tool(&slow, &mut String::new()).await });
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if std::fs::read_to_string(dir.join("audit-index.jsonl"))
                    .unwrap()
                    .contains("slow-tool")
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(!handle.is_finished());
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        let audit = agent.job_audit.as_ref().unwrap();
        assert_eq!(audit.active_tool_count(), 0);
        assert!(audit.failure().unwrap().contains("host_interrupted"));
        assert!(agent.job_audit_status(1, "complete", None).is_err());
        agent
            .job_audit_status(1, "failed", Some("host_interrupted"))
            .unwrap();
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(dir.join("audit-index.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let interruption = rows
            .iter()
            .find(|r| r["record_kind"] == "tool_interrupted")
            .unwrap();
        assert_eq!(interruption["interruption"]["result_received"], false);
        assert_eq!(interruption["interruption"]["side_effects"], "unknown");
        let row = rows
            .iter()
            .find(|r| {
                r["record_kind"] == "tool_result_completed"
                    && r["blocks"][0]["call_id"] == "long-read"
            })
            .unwrap();
        let bytes = std::fs::read(dir.join(row["file"].as_str().unwrap())).unwrap();
        let off = row["byte_offset"].as_u64().unwrap() as usize;
        let len = row["byte_length"].as_u64().unwrap() as usize;
        let turn: serde_json::Value = serde_json::from_slice(&bytes[off..off + len]).unwrap();
        assert_eq!(turn["blocks"][0]["content"], result.content.as_ref());
        if let Some(destination) = std::env::var_os("MODU_AUDIT_INTERRUPTED_FIXTURE_DIR") {
            let destination = PathBuf::from(destination);
            std::fs::create_dir(&destination).unwrap();
            for path in std::fs::read_dir(&dir).unwrap().map(|x| x.unwrap().path()) {
                if !path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("._")
                {
                    std::fs::copy(&path, destination.join(path.file_name().unwrap())).unwrap();
                }
            }
        }
        agent.ctx.processes.cancel_all().await.result().unwrap();
        drop(agent);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn job_audit_failed_prefetch_retains_real_tools_without_context_adoption() {
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/policy.md"), b"contract\0binary").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&root).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        let dir = root.join("native-audit");
        agent.enable_job_audit(&dir, "test-key").unwrap();
        let request = "审计当前仓库，以 docs/policy.md 为合同。";
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        assert_eq!(agent.session.turns().count(), 1);
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 0);
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(dir.join("audit-index.jsonl"))
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let calls: Vec<_> = rows
            .iter()
            .filter(|r| r["record_kind"] == "tool_call_started")
            .map(|r| r["blocks"][0]["name"].as_str().unwrap())
            .collect();
        assert_eq!(calls, vec!["Glob", "ReadMany"]);
        let results: Vec<_> = rows
            .iter()
            .filter(|r| r["record_kind"] == "tool_result_completed")
            .collect();
        assert_eq!(results.len(), 2);
        let row = results[1];
        let bytes = std::fs::read(dir.join(row["file"].as_str().unwrap())).unwrap();
        let off = row["byte_offset"].as_u64().unwrap() as usize;
        let len = row["byte_length"].as_u64().unwrap() as usize;
        let turn: serde_json::Value = serde_json::from_slice(&bytes[off..off + len]).unwrap();
        assert_eq!(turn["blocks"][0]["is_error"], true);
        drop(agent);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn a_first_round_failure_retains_a_resumable_goal_without_duplicate_objectives() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        provider.push_error(modu_provider::ClientError::Parse(
            "first round disconnected".into(),
        ));
        provider.push_error(modu_provider::ClientError::Parse(
            "resumed round disconnected".into(),
        ));
        let mut agent = runtime_test_agent(provider);
        let log = crate::persist::SessionLog::open(
            &dir,
            crate::persist::SessionHeader::new("first-round", "test", "test-model", "openai"),
        )
        .unwrap();
        agent.enable_log(log.clone());
        assert!(
            agent
                .run_goal("finish quantities", &mut |_| {})
                .await
                .is_err()
        );
        let checkpoint = log
            .load_goal()
            .expect("first round must already have a checkpoint");
        assert_eq!(checkpoint.objective, "finish quantities");
        assert_eq!(
            checkpoint.iterations, 0,
            "no execute + review round completed"
        );
        assert_eq!(agent.pending_goal().as_deref(), Some("finish quantities"));
        assert!(agent.resume_goal(&mut |_| {}).await.is_err());
        let copies = log.load_all().unwrap().turns.iter().filter(|turn| {
            turn.blocks().iter().any(|block| matches!(block, Block::Text(text) if text.contains("Start executing this goal.")))
        }).count();
        assert_eq!(copies, 1, "resume must preserve the existing goal history");
        assert_eq!(log.load_goal().unwrap().iterations, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn runtime_test_agent_with(
        provider: Arc<dyn Provider>,
        tune: impl FnOnce(&mut Config),
    ) -> Agent {
        let mut config = Config::from_lookup(|key| match key {
            "MODU_API_KEY" => Some("test-key".into()),
            "MODU_BASE_URL" => Some("https://api.deepseek.com".into()),
            "MODU_MODEL" => Some("test-model".into()),
            _ => None,
        })
        .unwrap();
        config.review_policy = crate::config::ReviewPolicy::Always;
        // Fast, finite outer recovery so tests exercise the policy without sleeping.
        config.network_retry = crate::config::NetworkRetry {
            max_attempts: Some(2),
            base: std::time::Duration::ZERO,
            cap: std::time::Duration::ZERO,
        };
        tune(&mut config);
        Agent::with_provider(config, std::env::temp_dir(), provider).unwrap()
    }

    #[test]
    fn responses_review_keeps_tool_definitions_but_disables_calls() {
        let responses =
            runtime_test_agent_with(Arc::new(modu_provider::Scripted::new(vec![])), |config| {
                config.protocol = modu_provider::Protocol::Responses
            });
        let execute = responses.build_request();
        let review = responses.build_review_request();
        assert!(!execute.tools.is_empty());
        assert_eq!(review.tools, execute.tools);
        assert_eq!(
            review.responses_options.tool_choice,
            modu_provider::ResponsesToolChoice::None
        );

        for protocol in [
            modu_provider::Protocol::Anthropic,
            modu_provider::Protocol::OpenAi,
        ] {
            let other =
                runtime_test_agent_with(Arc::new(modu_provider::Scripted::new(vec![])), |config| {
                    config.protocol = protocol
                });
            assert!(other.build_review_request().tools.is_empty());
        }
    }

    #[tokio::test]
    async fn run_actions_edits_then_checks_in_order_without_creating_a_plan() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("value.txt"), "before\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        agent.set_yolo(true);
        let read = ToolCall {
            id: "read".into(),
            name: "Read".into(),
            arguments: r#"{"path":"value.txt"}"#.into(),
        };
        assert!(!agent.execute_tool(&read, &mut String::new()).await.is_error);
        let batch = ToolCall {
            id: "batch".into(), name: "RunActions".into(),
            arguments: serde_json::json!({"actions":[
                {"tool":"Edit","args":{"path":"value.txt","old_string":"before","new_string":"after"}},
                {"tool":"Bash","args":{"command":"cat value.txt"}}
            ]}).to_string().into(),
        };
        let result = agent.execute_tool(&batch, &mut String::new()).await;
        assert!(!result.is_error, "{}", result.content);
        let body: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(body["actions"][0]["status"], "success");
        assert_eq!(body["actions"][1]["status"], "success");
        assert!(
            body["actions"][1]["content"]
                .as_str()
                .unwrap()
                .contains("after")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("value.txt")).unwrap(),
            "after\n"
        );
        assert!(agent.plan().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn run_actions_preflights_permissions_and_stops_after_a_failed_check() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(&dir).unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.set_yolo(true);
        let batch = ToolCall {
            id: "batch".into(),
            name: "RunActions".into(),
            arguments: serde_json::json!({"actions":[
                {"tool":"Write","args":{"path":"first.txt","content":"done"}},
                {"tool":"Bash","args":{"command":"false"}},
                {"tool":"Write","args":{"path":"never.txt","content":"wrong"}}
            ]})
            .to_string()
            .into(),
        };
        agent.tools.remove("Bash");
        let refused = agent.execute_tool(&batch, &mut String::new()).await;
        assert!(refused.is_error);
        assert!(refused.content.contains("no actions executed"));
        assert!(!dir.join("first.txt").exists());
        agent.tools.register(modu_tools::Builtin::Bash.spec());
        let failed = agent.execute_tool(&batch, &mut String::new()).await;
        assert!(failed.is_error);
        let body: serde_json::Value = serde_json::from_str(&failed.content).unwrap();
        assert_eq!(body["actions"][0]["status"], "success");
        assert_eq!(body["actions"][1]["status"], "error");
        assert_eq!(body["actions"][2]["status"], "skipped");
        assert!(dir.join("first.txt").exists());
        assert!(!dir.join("never.txt").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn run_actions_requires_observing_a_read_before_generating_a_write() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("input.txt"), "value\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.set_yolo(true);
        let batch = ToolCall {
            id: "batch".into(),
            name: "RunActions".into(),
            arguments: serde_json::json!({"actions":[
                {"tool":"Read","args":{"path":"input.txt"}},
                {"tool":"Write","args":{"path":"output.txt","content":"unverified"}}
            ]})
            .to_string()
            .into(),
        };
        let result = agent.execute_tool(&batch, &mut String::new()).await;
        assert!(result.is_error);
        let body: serde_json::Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(body["actions"][0]["status"], "success");
        assert_eq!(body["actions"][1]["status"], "skipped");
        assert!(!dir.join("output.txt").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn named_files_are_prefetched_as_paired_tool_context_before_first_request() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "rate = 0.1\n").unwrap();
        std::fs::write(dir.join("docs/policy.md"), "net = subtotal * (1-rate)\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        let request = "修复 app/pricing.py，按 docs/policy.md 的规则。";
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[1].has_tool_call());
        assert!(!turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "Glob")));
        assert!(turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("rate = 0.1") && content.contains("subtotal * (1-rate)"))));
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 2);
        std::fs::write(dir.join("app/pricing.py"), "rate = 0.2\n").unwrap();
        assert!(
            agent
                .ctx
                .seen
                .as_ref()
                .unwrap()
                .changed_since_seen(&dir.join("app/pricing.py"))
        );
        let wire = agent.build_request();
        assert_eq!(wire.messages.len(), 3);
        assert!(
            wire.messages[1].blocks.iter().any(
                |b| matches!(b, ChatBlock::ToolCall { name, .. } if name.as_ref() == "ReadMany")
            )
        );
        assert!(wire.messages[2].blocks.iter().any(
            |b| matches!(b, ChatBlock::ToolResult { content, .. } if content.contains("rate = 0.1"))
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn initial_readmany_instruction_is_executed_once_before_the_model() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "pricing evidence\n").unwrap();
        std::fs::write(dir.join("docs/policy.md"), "policy evidence\n").unwrap();
        std::fs::write(dir.join("app/stock.py"), "later task only\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        let trace_path = dir.join("trace.jsonl");
        agent.trace = Some(crate::telemetry::Trace::open(&trace_path).unwrap());
        let request = "用ReadMany同时读取app/pricing.py和docs/policy.md，确认价格。再用Task让二层代理读取app/stock.py。";
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "ReadMany")));
        assert!(turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("pricing evidence") && content.contains("policy evidence")
                   && !content.contains("later task only"))));
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(&trace_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(rows.iter().any(|row| row["kind"] == "tool"
            && row["tool"] == "ReadMany"
            && row["outcome"] == "success"));
        std::fs::write(dir.join("app/__init__.py"), "").unwrap();
        let mut second = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        second.ctx = ToolContext::new(&dir);
        let explicit = "开始时请实际调用一次ReadMany，在同一批文件中读取空的app/__init__.py和非空的app/pricing.py；如实报告。";
        second.push_turn(Turn::user(explicit));
        second.prefetch_named_files(explicit).await;
        let second_turns: Vec<_> = second.session.turns().collect();
        assert_eq!(second_turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&second_turns).is_ok());
        assert!(second_turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("--- app/__init__.py ---")
                   && content.contains("pricing evidence"))));
        let mut third = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        third.ctx = ToolContext::new(&dir);
        let english = "First use ReadMany to read app/__init__.py and app/pricing.py in one batch; then report the result.";
        third.push_turn(Turn::user(english));
        third.prefetch_named_files(english).await;
        let third_turns: Vec<_> = third.session.turns().collect();
        assert_eq!(third_turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&third_turns).is_ok());
        let mut nested = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        nested.ctx = ToolContext::new(&dir);
        let nested_request = "在共享工作区中只读检查。用 ReadMany 同时读取 app/pricing.py 和 docs/policy.md，确认折扣规则。";
        nested.push_turn(Turn::user(nested_request));
        nested.prefetch_named_files(nested_request).await;
        let nested_turns: Vec<_> = nested.session.turns().collect();
        assert_eq!(nested_turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&nested_turns).is_ok());
        assert!(nested_turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "ReadMany")));
        assert!(nested_turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("pricing evidence") && content.contains("policy evidence"))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn explicit_readmany_at_start_of_followup_is_prefetched() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "rate = 0.1\n").unwrap();
        std::fs::write(dir.join("docs/policy.md"), "discount is fractional\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.push_turn(Turn::user("之前的任务"));
        agent.push_turn(Turn::assistant("已完成"));
        let request = "先用ReadMany同时读取app/pricing.py和docs/policy.md，再确认折扣规则。";
        agent.push_turn(Turn::user(request));

        agent.prefetch_named_files(request).await;

        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 5);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[3].has_tool_call());
        assert!(turns[4].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("rate = 0.1") && content.contains("discount is fractional"))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn broad_followup_does_not_repeat_first_turn_discovery_prefetch() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/policy.md"), "current contract\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.push_turn(Turn::user("之前的任务"));
        agent.push_turn(Turn::assistant("已完成"));
        let request = "继续审计当前仓库，以 docs/policy.md 为合同。";
        agent.push_turn(Turn::user(request));

        agent.prefetch_named_files(request).await;

        assert_eq!(agent.session.turns().count(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn followup_named_fix_prefetches_only_files_missing_from_current_context() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "old price\n").unwrap();
        std::fs::write(dir.join("docs/policy.md"), "current policy\n").unwrap();
        let seen = Arc::new(modu_tools::seen::Seen::new());
        seen.note(&dir.join("docs/policy.md"));
        seen.note(&dir.join("app/pricing.py"));
        std::fs::write(dir.join("app/pricing.py"), "new longer price rule\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(seen);
        agent.push_turn(Turn::user("之前的任务"));
        agent.push_turn(Turn::assistant("已完成"));
        let request = "修复 app/pricing.py，按 docs/policy.md 的规则保留公开接口。";
        agent.push_turn(Turn::user(request));

        agent.prefetch_named_files(request).await;

        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 5);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[4].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("new longer price rule")
                   && !content.contains("current policy"))));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn followup_named_fix_does_not_reread_unchanged_files() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "current code\n").unwrap();
        std::fs::write(dir.join("docs/policy.md"), "current policy\n").unwrap();
        let seen = Arc::new(modu_tools::seen::Seen::new());
        seen.note(&dir.join("app/pricing.py"));
        seen.note(&dir.join("docs/policy.md"));
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(seen);
        agent.push_turn(Turn::user("之前的任务"));
        agent.push_turn(Turn::assistant("已完成"));
        let request = "修复 app/pricing.py，按 docs/policy.md 的规则保留公开接口。";
        agent.push_turn(Turn::user(request));

        agent.prefetch_named_files(request).await;

        assert_eq!(agent.session.turns().count(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn repository_audit_prefetches_inventory_and_named_contract_as_tool_results() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::write(dir.join("docs/policy.md"), "contract rule\n").unwrap();
        std::fs::write(dir.join("app/pricing.py"), "price = 1\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        let trace_path = dir.with_extension("trace.jsonl");
        agent.trace = Some(crate::telemetry::Trace::open(&trace_path).unwrap());
        let request = "审计当前仓库，以 docs/policy.md 为合同，检查实现并交付报告。";
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "Glob")));
        assert!(turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "ReadMany")));
        assert!(turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("app/pricing.py"))));
        assert!(turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("contract rule") && content.contains("price = 1"))));
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 2);
        let rows: Vec<serde_json::Value> = std::fs::read_to_string(&trace_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for name in ["Glob", "ReadMany"] {
            assert!(rows.iter().any(|row| row["kind"] == "tool"
                && row["tool"] == name
                && row["tool_origin"] == "prefetch"
                && row["outcome"] == "success"));
        }
        let mut restricted = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        restricted.ctx = ToolContext::new(&dir);
        let limited = "审计当前仓库，但只读取 docs/policy.md，不要打开其他文件。";
        restricted.push_turn(Turn::user(limited));
        restricted.prefetch_named_files(limited).await;
        let restricted_turns: Vec<_> = restricted.session.turns().collect();
        assert!(
            restricted_turns[1]
                .blocks()
                .iter()
                .any(|block| matches!(block,
            Block::ToolCall { name, args, .. } if name.as_ref() == "ReadMany"
                && args.contains("docs/policy.md") && !args.contains("app/pricing.py")))
        );
        assert!(
            restricted_turns[2]
                .blocks()
                .iter()
                .any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("contract rule") && !content.contains("price = 1")))
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_file(trace_path);
    }

    #[tokio::test]
    async fn repository_audit_preserves_explicit_verify_and_read_order() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/policy.md"), "contract rule\n").unwrap();
        let request = "先用 Verify 运行输入测试，再审计当前仓库，以 docs/policy.md 为合同。在其他工具步骤前，额外使用 Read 读取 docs/policy.md，offset=1，limit=3。";
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        assert_eq!(agent.session.turns().count(), 1);
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn repository_audit_prefetch_records_no_partial_receipt_when_read_fails() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/policy.md"), b"contract\0binary").unwrap();
        let request = "审计当前仓库，以 docs/policy.md 为合同。";
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        assert_eq!(agent.session.turns().count(), 1);
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn repository_audit_prefetch_needs_inventory_tool() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/policy.md"), "contract\n").unwrap();
        let request = "审计当前仓库，以 docs/policy.md 为合同。";
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.tools.remove("Glob");
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        assert_eq!(agent.session.turns().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn single_named_fix_prefetches_only_target_as_paired_tool_result() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "old_price = 1\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        let request = "修复 app/pricing.py 的折扣计算";
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "ReadMany")));
        assert!(!turns[1].blocks().iter().any(|block| matches!(block,
            Block::ToolCall { name, .. } if name.as_ref() == "Glob")));
        assert!(turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. } if content.contains("old_price = 1"))));
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn single_named_fix_prefetches_unique_named_test_with_target() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "old_price = 1\n").unwrap();
        std::fs::write(dir.join("tests/test_contract.py"), "expected_price = 2\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir).with_seen(Arc::new(modu_tools::seen::Seen::new()));
        let request = "修复 app/pricing.py，并运行 test_contract.py";
        agent.push_turn(Turn::user(request));
        agent.prefetch_named_files(request).await;
        let turns: Vec<_> = agent.session.turns().collect();
        assert_eq!(turns.len(), 3);
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert!(turns[2].blocks().iter().any(|block| matches!(block,
            Block::ToolResult { content, is_error: false, .. }
                if content.contains("old_price = 1") && content.contains("expected_price = 2"))));
        assert_eq!(agent.ctx.seen.as_ref().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn named_file_prefetch_obeys_explicit_tool_order_and_workspace_bounds() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(dir.join("app")).unwrap();
        std::fs::write(dir.join("app/pricing.py"), "content\n").unwrap();
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        agent.ctx = ToolContext::new(&dir);
        agent.push_turn(Turn::user("先用 ReadMany 读取 app/pricing.py"));
        agent
            .prefetch_named_files("先用 ReadMany 读取 app/pricing.py")
            .await;
        assert_eq!(agent.session.turns().count(), 1);
        agent
            .prefetch_named_files("修复 ../other/app/pricing.py")
            .await;
        assert_eq!(agent.session.turns().count(), 1);
        agent.tools.remove("ReadMany");
        agent.prefetch_named_files("修复 app/pricing.py").await;
        assert_eq!(agent.session.turns().count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn resetting_keeps_the_swarm_handle_limits_and_clears_parent_dispatches() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        let handle = agent.swarm();
        agent.set_swarm_limits(Some(5), None, Some(2));
        agent.set_root_subagent_limit(5);
        let root = handle.lock().unwrap().spawn(None, "root").unwrap();
        for _ in 0..5 {
            handle.lock().unwrap().spawn(Some(root), "child").unwrap();
        }
        assert!(
            agent.swarm_room_error(4).is_none(),
            "other parent's children do not consume root slots"
        );
        assert!(agent.swarm_room_error(5).is_some());
        agent.reset_session().unwrap();
        assert!(Arc::ptr_eq(&handle, &agent.swarm()));
        assert_eq!(handle.lock().unwrap().limits().max_concurrent, 5);
        assert_eq!(handle.lock().unwrap().total_spawned(), 0);
        assert!(agent.swarm_room_error(5).is_none());
    }

    fn completed_plan_round(id: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ToolUseStart {
                id: id.into(),
                name: "UpdatePlan".into(),
            },
            StreamEvent::ToolInputDelta(
                r#"{"plan":[{"step":"finish the requested change","status":"completed"}]}"#.into(),
            ),
            StreamEvent::BlockStop,
            StreamEvent::Done {
                stop_reason: Some("tool_use".into()),
            },
        ]
    }

    fn text_round(text: &str) -> Vec<StreamEvent> {
        vec![
            StreamEvent::TextDelta(text.into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ]
    }

    /// One assistant round that asks for a tool — the shape that keeps the loop
    /// going round after round, so a test can drive it up to its cap.
    fn tool_round(n: usize) -> Vec<StreamEvent> {
        vec![
            StreamEvent::ToolUseStart {
                id: format!("c{n}"),
                name: "Read".into(),
            },
            StreamEvent::ToolInputDelta(r#"{"path":"no-such-fixture"}"#.into()),
            StreamEvent::BlockStop,
            StreamEvent::Usage(Usage {
                input_tokens: 20,
                output_tokens: 10,
                ..Usage::default()
            }),
            StreamEvent::Done {
                stop_reason: Some("tool_use".into()),
            },
        ]
    }

    #[tokio::test]
    async fn executed_todo_with_disclosed_failure_finishes_without_repair() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            tool_round(1), // Real Read tool invocation returns an error for a missing input.
            completed_plan_round("plan-1"),
            text_round(
                "Input inspection executed; the input is missing. Result remains unresolved.",
            ),
            text_round("TODO_STATUS: complete"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);
        let mut seen = String::new();
        agent
            .send("inspect input and disclose risks", &mut |s| {
                seen.push_str(s)
            })
            .await
            .unwrap();
        assert_eq!(provider.calls(), 4);
        assert!(agent.plan_for_display().is_some_and(|p| p.is_complete()));
        assert!(seen.contains("执行与交付证据通过"));
        assert!(!seen.contains("补做遗漏项"));
    }

    #[tokio::test]
    async fn final_answer_with_stale_in_progress_plan_is_reconciled_by_evidence() {
        let mut progress = completed_plan_round("progress");
        for event in &mut progress {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = args.replace("completed", "in_progress");
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            progress,
            text_round("The requested work is finished and verified."),
            text_round("TODO_STATUS: complete"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        agent
            .send("finish the requested work", &mut |s| seen.push_str(s))
            .await
            .unwrap();
        assert_eq!(provider.calls(), 3);
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| plan.is_complete())
        );
        assert!(seen.contains("已同步完成状态"), "{seen}");
    }

    #[tokio::test]
    async fn unverified_stale_plan_remains_unfinished() {
        let mut progress = completed_plan_round("progress");
        for event in &mut progress {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = args.replace("completed", "in_progress");
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            progress,
            text_round("I could not confirm the final input."),
            text_round("TODO_STATUS: blocked - execution coverage cannot be determined"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        agent
            .send("inspect the input", &mut |s| seen.push_str(s))
            .await
            .unwrap();
        assert_eq!(provider.calls(), 3);
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| !plan.is_complete())
        );
        assert!(seen.contains("保留未完成状态"), "{seen}");
    }

    #[tokio::test]
    async fn definite_skipped_action_after_final_reply_gets_one_repair_and_review() {
        let mut progress = completed_plan_round("progress");
        for event in &mut progress {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = args.replace("completed", "in_progress");
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            progress,
            text_round("The work is done."),
            text_round("TODO_STATUS: incomplete\nTODO_MISSING: 1 - requested check was skipped"),
            completed_plan_round("repaired"),
            text_round("I ran the requested check."),
            text_round("TODO_STATUS: complete"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        agent
            .send("finish and check", &mut |s| seen.push_str(s))
            .await
            .unwrap();
        assert_eq!(provider.calls(), 6);
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| plan.is_complete())
        );
        assert!(seen.contains("继续补做一次"), "{seen}");
        assert!(seen.contains("执行与交付证据通过"), "{seen}");
    }

    #[tokio::test]
    async fn stale_plan_stays_open_when_bounded_repair_cannot_finish() {
        let mut progress = completed_plan_round("progress");
        for event in &mut progress {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = args.replace("completed", "in_progress");
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            progress,
            text_round("The work is done."),
            text_round("TODO_STATUS: incomplete\nTODO_MISSING: 1 - requested check was skipped"),
            text_round("The requested check remains blocked."),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        let mut seen = String::new();
        agent
            .send("finish and check", &mut |s| seen.push_str(s))
            .await
            .unwrap();
        assert_eq!(provider.calls(), 4);
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| !plan.is_complete())
        );
        assert!(seen.contains("清单保持未完成状态"), "{seen}");
    }

    #[tokio::test]
    async fn todo_review_uncertainty_never_restarts_execution() {
        for report in [
            "unparseable response",
            "TODO_STATUS: blocked - evidence unavailable",
            "TODO_STATUS: failed - review failed",
            "TODO_STATUS: incomplete - result has warnings",
            "TODO_STATUS: incomplete\nTODO_MISSING: 999 - never executed",
        ] {
            let provider = Arc::new(modu_provider::Scripted::new(vec![
                completed_plan_round("plan-1"),
                text_round("Execution returned warnings; disclosed in the result."),
                text_round(report),
            ]));
            let mut agent = runtime_test_agent(provider.clone());
            agent.set_yolo(true);
            let mut seen = String::new();
            agent
                .send("execute the list", &mut |s| seen.push_str(s))
                .await
                .unwrap();
            assert_eq!(provider.calls(), 3, "must not execute again: {report}");
            assert!(agent.pending_completed_plan().is_some());
            assert!(seen.contains("执行覆盖未确认"), "{seen}");
        }
    }

    #[tokio::test]
    async fn a_completed_todo_is_not_displayed_until_the_server_side_review_passes() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("I finished the requested change."),
            text_round("TODO_STATUS: complete"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);

        let mut seen = String::new();
        agent
            .send("finish it", &mut |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(
            provider.calls(),
            3,
            "executor + final answer + dedicated reviewer"
        );
        assert_eq!(
            seen.matches("Todo list (").count(),
            1,
            "the candidate must not leak before review: {seen}"
        );
        assert!(seen.contains("TODO review: 执行与交付证据通过"), "{seen}");
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| plan.is_complete())
        );
        assert!(agent.pending_completed_plan().is_none());
        assert!(agent.session().turns().any(|turn| {
            turn.blocks().iter().any(|block| match block {
                Block::Text(text) => text.contains("TODO_STATUS:"),
                _ => false,
            })
        }));
    }

    #[tokio::test]
    async fn an_incomplete_todo_review_repairs_once_and_reviews_the_new_completion_claim() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("I finished the requested change."),
            text_round(
                "TODO_STATUS: incomplete\nTODO_MISSING: 1 - the verification command was never executed",
            ),
            completed_plan_round("plan-2"),
            text_round("I ran the missing verification."),
            text_round("TODO_STATUS: complete"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);

        let mut seen = String::new();
        agent
            .send("finish and verify it", &mut |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(
            provider.calls(),
            6,
            "one repair and a final review of the new completion claim"
        );
        assert!(seen.contains("补做遗漏项"), "{seen}");
        assert!(seen.contains("交付复核通过，已标记完成"), "{seen}");
        assert_eq!(
            seen.matches("Todo list (").count(),
            2,
            "reopened progress followed by verified completion: {seen}"
        );
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| plan.is_complete())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skill_resources_resolve_for_local_symlinks_and_linux_task_packages() {
        for global in [false, true] {
            let root = std::env::temp_dir().join(crate::persist::new_session_id());
            let workspace = root.join("srv/modu/tasks/任务 inputs");
            std::fs::create_dir_all(&workspace).unwrap();
            let directory = if global {
                root.join("capabilities/算量 resources")
            } else {
                workspace.join(".modu/skills/cad")
            };
            std::fs::create_dir_all(directory.join("scripts")).unwrap();
            std::fs::create_dir_all(directory.join("references")).unwrap();
            std::fs::write(
                directory.join("SKILL.md"),
                "---\nname: cad\n---\nRun scripts/probe.sh. Read references/rules.md.",
            )
            .unwrap();
            std::fs::write(
                directory.join("references/rules.md"),
                "drawing evidence is required",
            )
            .unwrap();
            std::fs::write(directory.join("scripts/probe.sh"), "pwd\n").unwrap();
            let global_store = root.join("home/.modu/skills");
            if global {
                std::fs::create_dir_all(&global_store).unwrap();
                std::os::unix::fs::symlink(&directory, global_store.join("cad")).unwrap();
            }
            let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
            agent.ctx = ToolContext::new(&workspace);
            agent.skills = crate::skills::discover_with(&workspace, &[global_store]);
            agent.set_yolo(true);
            let loaded = agent
                .execute_tool(
                    &ToolCall {
                        id: "skill".into(),
                        name: "Skill".into(),
                        arguments: r#"{"name":"cad"}"#.into(),
                    },
                    &mut String::new(),
                )
                .await;
            assert!(!loaded.is_error, "{}", loaded.content);
            let resource_directory = loaded
                .content
                .lines()
                .find_map(|line| line.strip_prefix("Skill directory: "))
                .expect("Skill must expose its own resource directory");
            assert_eq!(
                std::path::Path::new(resource_directory),
                directory.canonicalize().unwrap()
            );
            let reference = agent.execute_tool(&ToolCall {
                id: "reference".into(), name: "Read".into(),
                arguments: serde_json::json!({"path":std::path::Path::new(resource_directory).join("references/rules.md")}).to_string().into(),
            }, &mut String::new()).await;
            assert!(!reference.is_error, "{}", reference.content);
            assert!(reference.content.contains("drawing evidence is required"));
            let script = std::path::Path::new(resource_directory).join("scripts/probe.sh");
            let script = script.to_str().unwrap().replace('\'', "'\\''");
            let executed = agent
                .execute_tool(
                    &ToolCall {
                        id: "script".into(),
                        name: "Bash".into(),
                        arguments: serde_json::json!({"command":format!("sh '{script}'")})
                            .to_string()
                            .into(),
                    },
                    &mut String::new(),
                )
                .await;
            assert!(!executed.is_error, "{}", executed.content);
            assert!(
                executed
                    .content
                    .contains(workspace.canonicalize().unwrap().to_str().unwrap()),
                "{}",
                executed.content
            );
            assert_eq!(agent.ctx.cwd, workspace);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_skill_script_during_todo_repair_keeps_the_task_unfinished() {
        let mut failed_command = tool_round(1);
        for event in &mut failed_command {
            if let StreamEvent::ToolUseStart { name, .. } = event {
                *name = "Bash".into();
            }
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = r#"{"command":"python3 scripts/dxf_pipeline.py"}"#.into();
            }
        }
        let mut unfinished = completed_plan_round("unfinished");
        for event in &mut unfinished {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = args.replace("completed", "pending");
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("candidate"),
            text_round("Finished."),
            text_round(
                "TODO_STATUS: incomplete\nTODO_MISSING: 1 - drawing quantities were not calculated",
            ),
            failed_command,
            unfinished,
            text_round(
                "Script not found; no drawing quantities or workbooks. Task remains incomplete.",
            ),
        ]));
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir_all(&root).unwrap();
        let mut agent = runtime_test_agent(provider.clone());
        agent.ctx = ToolContext::new(&root);
        agent.set_yolo(true);
        let mut seen = String::new();
        agent
            .send(
                "Calculate drawing quantities and deliver a workbook",
                &mut |s| seen.push_str(s),
            )
            .await
            .unwrap();
        assert_eq!(provider.calls(), 6);
        assert!(
            agent.plan().is_some_and(|plan| !plan.is_complete()),
            "{seen}"
        );
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| !plan.is_complete()),
            "{seen}"
        );
        assert!(agent.pending_completed_plan().is_none());
        assert!(!seen.contains("已标记交付"), "{seen}");
        assert!(seen.contains("exit code 2"), "{seen}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn factual_delivery_correction_requires_a_new_candidate_and_recheck() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("The report is complete."),
            text_round(
                "TODO_STATUS: incomplete\nTODO_CORRECTION: 1 - requested report.json is missing",
            ),
            completed_plan_round("plan-2"),
            text_round("The requested report is now present."),
            text_round("TODO_STATUS: complete"),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);
        let mut seen = String::new();
        agent
            .send("write report.json and verify it", &mut |chunk| {
                seen.push_str(chunk)
            })
            .await
            .unwrap();
        assert_eq!(provider.calls(), 6);
        assert!(agent.plan_for_display().is_some_and(|p| p.is_complete()));
        assert!(seen.contains("交付复核通过"), "{seen}");
    }

    #[tokio::test]
    async fn factual_correction_without_new_completion_claim_stays_unfinished() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("The report is complete."),
            text_round(
                "TODO_STATUS: incomplete\nTODO_CORRECTION: 1 - report count contradicts test output",
            ),
            text_round("I could not verify the correction."),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);
        agent
            .send("write and verify report.json", &mut |_| {})
            .await
            .unwrap();
        assert_eq!(provider.calls(), 4);
        assert!(!agent.plan_for_display().is_some_and(|p| p.is_complete()));
    }

    #[tokio::test]
    async fn todo_repair_execution_error_does_not_publish_delivery() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("Finished."),
            text_round("TODO_STATUS: incomplete\nTODO_MISSING: 1 - input check never executed"),
            // No response for the repair: simulate a provider error, not a tool failure.
        ]));
        let mut agent = runtime_test_agent(provider);
        agent.set_yolo(true);
        let mut seen = String::new();
        assert!(
            agent
                .send("execute", &mut |s| seen.push_str(s))
                .await
                .is_err()
        );
        assert!(agent.pending_completed_plan().is_none());
        assert!(
            agent
                .plan_for_display()
                .is_some_and(|plan| !plan.is_complete())
        );
        assert!(!seen.contains("已标记交付"));
    }

    #[tokio::test]
    async fn todo_repair_preserves_an_in_progress_plan_without_extra_execution() {
        let mut progress = completed_plan_round("progress");
        for event in &mut progress {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = args.replace("completed", "in_progress");
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("Finished."),
            text_round("TODO_STATUS: incomplete\nTODO_MISSING: 1 - input check never executed"),
            progress,
            tool_round(1),
            text_round("Input check returned missing input; disclosed."),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);
        let mut seen = String::new();
        agent
            .send("execute", &mut |s| seen.push_str(s))
            .await
            .unwrap();
        assert_eq!(provider.calls(), 6);
        assert!(agent.plan().is_some_and(|p| !p.is_complete()));
        assert!(agent.plan_for_display().is_some_and(|p| !p.is_complete()));
        assert!(agent.pending_completed_plan().is_none());
        assert_eq!(seen.matches("检查执行与交付证据").count(), 1);
        assert_eq!(seen.matches("已标记交付").count(), 0);
    }

    #[tokio::test]
    async fn todo_repair_without_another_update_plan_stays_unfinished() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            completed_plan_round("plan-1"),
            text_round("I finished the requested change."),
            text_round("TODO_STATUS: incomplete\nTODO_MISSING: 1 - command never executed"),
            tool_round(1),
            text_round("Inspection executed; missing input disclosed."),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);

        let mut seen = String::new();
        agent
            .send("finish it", &mut |chunk| seen.push_str(chunk))
            .await
            .unwrap();

        assert_eq!(
            provider.calls(),
            5,
            "one repair; no completion claim means no final review or delivery"
        );
        assert!(seen.contains("保持未完成"), "{seen}");
        assert!(
            agent.plan_for_display().is_some_and(|p| !p.is_complete()),
            "an attempted repair must not publish completion"
        );
        assert!(agent.pending_completed_plan().is_none());
        assert_eq!(
            seen.matches("Todo list (").count(),
            1,
            "reopened progress must be published exactly once: {seen}"
        );

        // A later user turn must not revive the rejected candidate.
        agent.begin_user_turn();
        assert!(agent.pending_completed_plan().is_none());
    }

    #[tokio::test]
    async fn a_rejected_repair_claim_reopens_only_the_remaining_omission() {
        let mut candidate = completed_plan_round("candidate");
        for event in &mut candidate {
            if let StreamEvent::ToolInputDelta(args) = event {
                *args = serde_json::json!({"plan":[
                    {"step":"freeze the drawing inventory","status":"completed"},
                    {"step":"calculate drawing quantities and deliver workbook","status":"completed"}
                ]}).to_string();
            }
        }
        let provider = Arc::new(modu_provider::Scripted::new(vec![
            candidate.clone(),
            text_round("Finished."),
            text_round(
                "TODO_STATUS: incomplete\nTODO_MISSING: 2 - drawing quantities and workbook are missing",
            ),
            candidate,
            text_round("The check was attempted."),
            text_round(
                "TODO_STATUS: incomplete\nTODO_MISSING: 2 - drawing quantities and workbook are still missing",
            ),
        ]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);
        let mut seen = String::new();
        agent
            .send(
                "Freeze drawings, calculate quantities and deliver a workbook",
                &mut |s| seen.push_str(s),
            )
            .await
            .unwrap();
        assert_eq!(provider.calls(), 6, "only one repair pass is allowed");
        let plan = agent.plan_for_display().unwrap();
        assert_eq!(plan.items()[0].status, PlanStatus::Completed);
        assert_eq!(plan.items()[1].status, PlanStatus::Pending);
        assert!(agent.pending_completed_plan().is_none());
        assert!(seen.contains("交付复核未通过"), "{seen}");
        assert!(!seen.contains("已标记完成"), "{seen}");
    }

    #[tokio::test]
    async fn the_default_agent_has_no_round_cap() {
        // 默认不设上限：一次请求跑多少轮由模型决定，不由配置决定。
        // 250 轮远超旧默认的 50 轮，正好证明那条上限已经不在了。
        let mut script: Vec<Vec<StreamEvent>> = (1..=250).map(tool_round).collect();
        script.push(vec![
            StreamEvent::TextDelta("finished after 250 rounds".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ]);
        let provider = Arc::new(modu_provider::Scripted::new(script));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);

        let mut seen = String::new();
        let stats = agent
            .send("a long job", &mut |t| seen.push_str(t))
            .await
            .unwrap();

        assert_eq!(provider.calls(), 251, "every round must reach the model");
        assert_eq!(stats.iterations, 251);
        assert!(seen.contains("finished after 250 rounds"), "{seen:?}");
        assert!(
            !seen.contains("cap"),
            "no cap may fire when none is set: {seen:?}"
        );
    }

    #[tokio::test]
    async fn a_message_after_the_round_cap_still_reaches_the_model() {
        // 上限只有显式配置时才存在（`MODU_MAX_ROUNDS`）。撞上它之后，用户再说一句话
        // 必须重新打到模型上：之前它会静默吞掉（屏幕上只剩一个 0.0s 的空回合，
        // 会话看起来「未运行」）。
        let mut script: Vec<Vec<StreamEvent>> = (1..=50).map(tool_round).collect();
        script.push(vec![
            StreamEvent::TextDelta("still here".into()),
            StreamEvent::Done {
                stop_reason: Some("end_turn".into()),
            },
        ]);
        let provider = Arc::new(modu_provider::Scripted::new(script));
        let mut agent = runtime_test_agent_with(provider.clone(), |c| c.max_rounds = Some(50));
        agent.set_yolo(true);

        let first = agent.send("long job", &mut |_| {}).await.unwrap();
        assert_eq!(provider.calls(), 50, "the cap bounds one request's rounds");
        assert_eq!(first.iterations, 50);

        // The message the user sends after being stopped. Before the fix this
        // returned `Ok` without a single provider call.
        let mut reply = String::new();
        let second = agent
            .send("carry on", &mut |t| reply.push_str(t))
            .await
            .unwrap();
        assert_eq!(
            provider.calls(),
            51,
            "a new message must reach the model after the cap"
        );
        assert!(reply.contains("still here"), "{reply:?}");
        assert_eq!(second.iterations, 1, "a new message gets a fresh budget");
    }

    #[tokio::test]
    async fn hitting_the_cap_says_so_instead_of_just_stopping() {
        // 静默停止正是「会话看起来没在跑」的来源：必须有一行告诉用户为什么停、
        // 以及下一步做什么。
        let script: Vec<Vec<StreamEvent>> = (1..=50).map(tool_round).collect();
        let provider = Arc::new(modu_provider::Scripted::new(script));
        let mut agent = runtime_test_agent_with(provider, |c| c.max_rounds = Some(50));
        agent.set_yolo(true);

        let mut seen = String::new();
        agent
            .send("long job", &mut |t| seen.push_str(t))
            .await
            .unwrap();
        assert!(seen.contains("50-model-call cap"), "{seen:?}");
        assert!(
            seen.contains("MODU_MAX_ROUNDS"),
            "must say where the cap came from: {seen:?}"
        );
        assert!(
            seen.contains("send a message to continue"),
            "must say what to do next: {seen:?}"
        );
    }

    #[tokio::test]
    async fn a_child_inherits_the_parents_limits() {
        // 「不限次数」对子代理同样成立：子代理克隆父代理的 config，所以没有上限时
        // 它也没有；显式设了上限时它也照做，而不是自己回落到别的默认值。
        let unlimited = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        assert_eq!(unlimited.loop_limits().max_iterations, None);
        assert_eq!(
            unlimited
                .make_child("probe", None)
                .unwrap()
                .loop_limits()
                .max_iterations,
            None
        );

        let capped = runtime_test_agent_with(Arc::new(modu_provider::Scripted::new(vec![])), |c| {
            c.max_rounds = Some(7)
        });
        assert_eq!(capped.loop_limits().max_iterations, Some(7));
        assert_eq!(
            capped
                .make_child("probe", None)
                .unwrap()
                .loop_limits()
                .max_iterations,
            Some(7)
        );
    }

    #[tokio::test]
    async fn reset_starts_empty_history_and_interrupt_repairs_unfinished_tool_calls() {
        let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
            StreamEvent::TextDelta("continued".into()),
        ]]));
        let mut agent = runtime_test_agent(provider.clone());
        agent.set_yolo(true);
        agent.push_turn(Turn::user("original"));
        agent.record_assistant(
            "",
            "opaque",
            &[ToolCall {
                id: "c1".into(),
                name: "Read".into(),
                arguments: "{}".into(),
            }],
        );
        // 走生产路径：先异步结清（`interrupt_and_settle`），再 `reset_session`。
        // 只调同步的 `interrupt_turn` 会留下 `closing` 栅栏，reset 理应拒绝。
        agent.interrupt_and_settle().await.unwrap();
        let turns: Vec<_> = agent.session.turns().collect();
        assert!(modu_core::validate_tool_pairing(&turns).is_ok());
        assert_eq!(turns.len(), 3);
        agent.send("continue", &mut |_| {}).await.unwrap();
        assert_eq!(provider.calls(), 1);
        agent.reset_session().unwrap();
        assert_eq!(agent.session.turns().count(), 0);
        assert_eq!(agent.session.cache_rounds(), 0);
        assert!(agent.is_yolo());
    }

    #[tokio::test]
    async fn an_interjection_carries_its_marker_into_the_conversation() {
        // 模型看到的是一段被打断的半截活，后面跟着一条普通用户消息。抬头就在那里，
        // 它才知道这条是**插队**进来的、要先办它——没有抬头，插队读起来就只是
        // "用户又说了一句话"，模型完全可以按原计划接着干。
        let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
            StreamEvent::TextDelta("好".into()),
        ]]));
        let mut agent = runtime_test_agent(provider);
        let mut sink = String::new();
        agent
            .interject("先别改那个，改成这个", &mut |t| sink.push_str(t))
            .await
            .unwrap();

        let user = agent
            .session()
            .turns()
            .filter(|t| t.role() == modu_core::Role::User)
            .last()
            .expect("插队那条要进会话");
        let text = user
            .blocks()
            .iter()
            .filter_map(|b| match b {
                modu_core::Block::Text(s) => Some(s.to_string()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.starts_with(INTERJECTION_MARKER), "{text}");
        assert!(text.ends_with("先别改那个，改成这个"), "{text}");
    }

    #[tokio::test]
    async fn a_grandchild_is_reported_at_depth_two_under_its_own_parent() {
        // 层级与父都是**真派出来**的，不是编的：主会话派的算 1、父是空，那个子代理
        // 再派的算 2、父是它——前端只有全局编号，没有这两格就排不出那棵树。
        let provider = Arc::new(modu_provider::Scripted::new(vec![]));
        let parent = runtime_test_agent(provider);
        let child = parent.make_child("child work", None).unwrap();
        let grandchild = child.make_child("grandchild work", None).unwrap();
        let id = grandchild.swarm_id.expect("a child always has an id");
        let first = child.swarm_id.expect("child id");
        assert_eq!(parent.child_position(id), (2, Some(first)));
        assert_eq!(
            child.child_position(id),
            (2, Some(first)),
            "记在 swarm 上，谁问都一样"
        );
        assert_eq!(
            parent.child_position(first),
            (1, None),
            "主会话直接派的没有父"
        );
    }

    #[tokio::test]
    async fn task_and_workflow_report_live_usage_and_success() {
        for workflow in [false, true] {
            let provider = Arc::new(modu_provider::Scripted::new(vec![vec![
                StreamEvent::TextDelta("child answer".into()),
                StreamEvent::Usage(Usage {
                    input_tokens: 80,
                    output_tokens: 20,
                    ..Usage::default()
                }),
            ]]));
            let mut agent = runtime_test_agent(provider);
            let events = Arc::new(Mutex::new(String::new()));
            let copied = Arc::clone(&events);
            agent
                .set_progress_reporter(Arc::new(move |text| copied.lock().unwrap().push_str(text)));
            if workflow {
                let task = WorkflowTask {
                    prompt: "inspect".into(),
                    inherit_context: false,
                    isolation: false,
                };
                agent.run_one_task(&task, "").await;
            } else {
                let call = ToolCall {
                    id: "task".into(),
                    name: "Task".into(),
                    arguments: r#"{"prompt":"inspect"}"#.into(),
                };
                let result = agent.run_subagent(&call, &mut String::new()).await;
                assert!(!result.is_error);
            }
            let events = events.lock().unwrap();
            // 主会话直接派的算第 1 层：标记行里带 `d1`，前端据此决定缩进。
            assert!(events.contains("started d1 | inspect]"), "{events}");
            assert!(events.contains("usage | 100 tokens]"), "{events}");
            assert!(events.contains("finished | 100 tokens"), "{events}");
            assert!(!events.contains("failed |"), "{events}");
        }
    }

    #[tokio::test]
    async fn tool_reporter_sees_start_finish_and_an_edit_diff_but_children_do_not_inherit_it() {
        let root = std::env::temp_dir().join(crate::persist::new_session_id());
        std::fs::create_dir(&root).unwrap();
        let file = root.join("lib.rs");
        std::fs::write(&file, "fn a() {\n    old();\n}\n").unwrap();
        let provider: Arc<dyn Provider> = Arc::new(modu_provider::Scripted::new(vec![]));
        let config = runtime_test_agent(Arc::clone(&provider)).config.clone();
        let mut agent = Agent::with_provider(config, root.clone(), provider).unwrap();
        agent.set_yolo(true);
        let events = Arc::new(Mutex::new(Vec::new()));
        let copied = Arc::clone(&events);
        agent.set_tool_reporter(Arc::new(move |e| copied.lock().unwrap().push(e)));

        let call = ToolCall {
            id: "e1".into(),
            name: "Edit".into(),
            arguments: serde_json::json!({
                "path": file.display().to_string(),
                "old_string": "    old();",
                "new_string": "    new();\n    more();",
            })
            .to_string()
            .into(),
        };
        let mut sink = String::new();
        let outcomes = agent
            .run_tool_batch(std::slice::from_ref(&call), &mut |t: &str| sink.push_str(t))
            .await;
        assert!(!outcomes[0].is_error, "{}", outcomes[0].content);
        assert!(
            sink.contains("⚙ Edit("),
            "the text stream is unchanged: {sink}"
        );

        let events = events.lock().unwrap().clone();
        assert!(
            matches!(&events[0], ToolEvent::Started { call_id, name, .. } if call_id == "e1" && name == "Edit")
        );
        let ToolEvent::Finished { ok, diff, .. } = &events[1] else {
            panic!("{events:?}");
        };
        assert!(*ok);
        let diff = diff.as_ref().expect("an edit carries a diff");
        assert_eq!((diff.added, diff.removed, diff.created), (2, 1, false));
        assert!(
            diff.lines
                .iter()
                .any(|l| l.tag == modu_protocol::DiffTag::Removed
                    && l.line == 2
                    && l.text == "    old();")
        );

        // A child agent's calls are its own report, not the parent's items.
        let child = agent.make_child("inspect", None).unwrap();
        assert!(child.tool_reporter.is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn failed_task_and_cancelled_slot_emit_failed_lifecycle() {
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        let events = Arc::new(Mutex::new(String::new()));
        let copied = Arc::clone(&events);
        agent.set_progress_reporter(Arc::new(move |text| copied.lock().unwrap().push_str(text)));
        let call = ToolCall {
            id: "task".into(),
            name: "Task".into(),
            arguments: r#"{"prompt":"inspect"}"#.into(),
        };
        assert!(agent.run_subagent(&call, &mut String::new()).await.is_error);
        assert!(events.lock().unwrap().contains("failed | 0 tokens]"));
        events.lock().unwrap().clear();
        let child = agent.make_child("cancelled", None).unwrap();
        let id = child.swarm_id.unwrap();
        agent.child_progress.lock().unwrap().insert(id, 123);
        drop(SlotGuard::new(&agent, id));
        assert!(events.lock().unwrap().contains("failed | 123 tokens]"));
        assert_eq!(agent.active_subagents(), 0);
    }

    #[test]
    fn reset_isolates_log_and_checkpoints_without_deleting_old_session() {
        let dir = std::env::temp_dir().join(crate::persist::new_session_id());
        let mut agent = runtime_test_agent(Arc::new(modu_provider::Scripted::new(vec![])));
        let log = crate::persist::SessionLog::open(
            &dir,
            crate::persist::SessionHeader::new("old-session", "test", "test-model", "openai"),
        )
        .unwrap();
        agent.enable_log(log.clone());
        agent.push_turn(Turn::user("old transcript"));
        let old_path = log.path().to_path_buf();
        agent.reset_session().unwrap();
        let new_path = agent.log.as_ref().unwrap().path().to_path_buf();
        assert_ne!(old_path, new_path);
        assert_eq!(log.load_recent(10).unwrap().turns.len(), 1);
        assert_eq!(
            agent
                .log
                .as_ref()
                .unwrap()
                .load_recent(10)
                .unwrap()
                .turns
                .len(),
            0
        );
        agent.reset_session().unwrap();
        assert_ne!(new_path, agent.log.as_ref().unwrap().path());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(test)]
#[path = "agent_runtime_tests.rs"]
mod runtime_tests;

#[cfg(test)]
#[path = "agent_cleanup_tests.rs"]
mod cleanup_tests;

#[cfg(test)]
#[path = "agent_path_policy_tests.rs"]
mod path_policy_tests;
