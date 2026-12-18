//! The session layer: every client-facing session operation, in one place.
//!
//! `modu` (in-process) and `modu-server` (Unix socket) used to implement the
//! `Op` → agent → `Event` handling twice. The two copies drifted: the
//! in-process one did not announce a cancelled goal, did not refresh context
//! usage after a resume or model switch, swallowed stale approval answers,
//! and served a single session. Both now drive this module; only the transport
//! differs — [`in_process`] connects with channels, `modu-server` with frames
//! on a socket. Both go through [`Connection`].
//!
//! # Why sessions live in one shared state
//!
//! Under a multi-process model each session would hold its own model client,
//! connection pool, tool table, and system prompt. Here those are **a single
//! instance**; a session only carries its own mutable state. Measured
//! per-session delta is about 4 MB (see `xtask/mem-probe`), so 100 concurrent
//! sits well inside the 1 GB budget.
//!
//! # Connection model
//!
//! One client connection, one task. Events are pushed to subscribers over
//! `mpsc`. The session itself runs in its own task — a client disconnect does
//! not stop the session from finishing.

mod history_page;
pub mod registry;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use tokio::sync::{Mutex, mpsc, oneshot};

use crate::approval::{ApprovalDecision, ApprovalRequest, Approver};
use crate::{Agent, Client, Config};
use modu_protocol::{
    ApprovalChoice, Event, Op, RestoreOutcome, SessionId, SkillInfo, UndoFile, UsageView,
};

use registry::{Registry, SessionPhase};

/// A session's subscriber list, shared with the approver and questioner.
///
/// Outside the session map's lock on purpose: those two run from inside a
/// turn and used to `try_lock` the whole map to find who is listening. Any
/// other op holding that lock at the same instant made an approval auto-deny
/// ("session busy") and a question vanish. A short-lived `RwLock` of its own
/// has no such window.
pub(super) struct Subscribers(Arc<std::sync::RwLock<Vec<mpsc::UnboundedSender<Event>>>>);

impl Subscribers {
    fn new(list: Vec<mpsc::UnboundedSender<Event>>) -> Self {
        Self(Arc::new(std::sync::RwLock::new(list)))
    }
    /// Another handle on the same list (deliberately not `Clone`, so a
    /// `.clone()` meant as "copy the senders" does not compile into a share).
    fn share(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
    /// The senders right now.
    pub(super) fn list(&self) -> Vec<mpsc::UnboundedSender<Event>> {
        self.0.read().map(|l| l.clone()).unwrap_or_default()
    }
    pub(super) fn push(&self, tx: mpsc::UnboundedSender<Event>) {
        if let Ok(mut l) = self.0.write()
            && !l.iter().any(|s| s.same_channel(&tx))
        {
            l.push(tx);
        }
    }
    fn remove(&self, tx: &mpsc::UnboundedSender<Event>) {
        if let Ok(mut l) = self.0.write() {
            l.retain(|s| !s.same_channel(tx));
        }
    }
    #[cfg(test)]
    pub(super) fn replace(&self, list: Vec<mpsc::UnboundedSender<Event>>) {
        if let Ok(mut l) = self.0.write() {
            *l = list;
        }
    }
    pub(super) fn len(&self) -> usize {
        self.0.read().map(|l| l.len()).unwrap_or(0)
    }
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn retain_open(&self) {
        if let Ok(mut l) = self.0.write() {
            l.retain(|s| !s.is_closed());
        }
    }
}

/// Forward the agent's structured tool lifecycle to every subscriber.
///
/// Same channel as `Delta`, so a `ToolStarted` stays ordered with the `⚙` line
/// it accompanies — the client relies on that to drop the text copy.
fn tool_events(
    session: SessionId,
    subscribers: Vec<mpsc::UnboundedSender<Event>>,
) -> crate::ToolReporter {
    Arc::new(move |event| {
        let event = match event {
            crate::ToolEvent::Started {
                call_id,
                name,
                headline,
            } => Event::ToolStarted {
                session,
                call_id,
                name,
                headline,
            },
            crate::ToolEvent::Finished {
                call_id,
                ok,
                preview,
                diff,
            } => Event::ToolFinished {
                session,
                call_id,
                ok,
                preview,
                diff,
            },
        };
        for subscriber in &subscribers {
            let _ = subscriber.send(event.clone());
        }
    })
}

/// Forward structured sub-agent events. Same channel as `Delta`, so a child's
/// lifecycle stays ordered with the parent's text around it.
fn subagent_events(
    session: SessionId,
    subscribers: Vec<mpsc::UnboundedSender<Event>>,
) -> crate::agent::SubagentReporter {
    use crate::agent::SubagentEvent as E;
    use modu_protocol::SubagentUpdate as U;
    Arc::new(move |event| {
        let update = match event {
            E::Started {
                id,
                parent,
                depth,
                topic,
                agent_type,
                model,
                background,
            } => U::Started {
                id,
                parent,
                depth,
                topic,
                agent_type,
                model,
                background,
            },
            E::Text { id, text } => U::Text { id, text },
            E::Tool { id, event } => match event {
                crate::ToolEvent::Started {
                    call_id,
                    name,
                    headline,
                } => U::ToolStarted {
                    id,
                    call_id,
                    name,
                    headline,
                },
                crate::ToolEvent::Finished {
                    call_id,
                    ok,
                    preview,
                    diff,
                } => U::ToolFinished {
                    id,
                    call_id,
                    ok,
                    preview,
                    diff,
                },
            },
            E::Usage { id, tokens } => U::Usage { id, tokens },
            E::Finished {
                id,
                ok,
                tokens,
                elapsed_ms,
                tool_calls,
            } => U::Finished {
                id,
                ok,
                tokens,
                elapsed_ms,
                tool_calls,
            },
        };
        let event = Event::Subagent { session, update };
        for subscriber in &subscribers {
            let _ = subscriber.send(event.clone());
        }
    })
}

/// Broadcast automatic subscription failover events and refreshed context window
/// to all subscribers whenever an active failover pool rotates mid-turn.
fn failover_events(
    session: SessionId,
    subscribers: Vec<mpsc::UnboundedSender<Event>>,
) -> crate::agent::FailoverReporter {
    Arc::new(move |ev| {
        let switched = Event::SubscriptionFailover {
            session,
            group: ev.group,
            from: ev.from,
            to: ev.to,
            model: ev.model,
            base_url: ev.base_url,
            reason: ev.reason,
        };
        let usage = Event::ContextUsage {
            session,
            used_tokens: ev.used_tokens,
            window: ev.context_window,
        };
        for subscriber in &subscribers {
            let _ = subscriber.send(switched.clone());
            let _ = subscriber.send(usage.clone());
        }
    })
}

#[cfg(test)]
tokio::task_local! { static CLEANUP_BOUNDARY_FAILURE: &'static str; }
fn settlement_result<T>(result: Result<T, String>) -> Result<T, String> {
    #[cfg(test)]
    if let Ok(error) = CLEANUP_BOUNDARY_FAILURE.try_with(|error| *error) {
        return Err(error.into());
    }
    result
}

/// Handle for a session inside the server.
struct SessionHandle {
    base_url: String,
    // 回合持锁时，列模型仍需使用本会话的端点和账户范围。
    model_config: Config,
    agent: Arc<Mutex<Agent>>,
    permissions: modu_core::Permissions,
    task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    steering: Option<crate::agent::NativeSteeringHandle>,
    running: Arc<AtomicBool>,
    /// swarm 的句柄：**绕开 agent 的锁**改配额。
    ///
    /// agent 的锁被一整个回合持有，配额又恰恰是"正跑着的时候才想调"的东西——
    /// 走 `agent.try_lock()` 只会在忙时失败，早先失败时回报的是默认值，用户刚改的
    /// 数就被打回 32/100/3，看起来像"保存失败"。swarm 自己的锁只在 spawn/kill 那
    /// 几行里短暂持有，单独拿它不会等一整个回合。
    swarm: Arc<std::sync::Mutex<modu_core::Swarm>>,
    /// Cancel handles for this session's sub-agents, outside the agent lock
    /// for the same reason as `swarm`: stopping one child is something the
    /// user does *while* the turn runs.
    cancels: crate::agent::SubagentCancels,
    /// A `watch_background` task is alive for this session.
    watching: Arc<AtomicBool>,
    /// An effort change the agent could not take yet.
    ///
    /// The agent mutex is held for a whole turn, so a change that arrives
    /// mid-turn is parked here and applied at the top of the next one. Parking
    /// rather than awaiting the lock: `dispatch` runs inline on the connection's
    /// read loop, so blocking there would stall every op behind it — `Interrupt`
    /// included — for the length of a turn. Last write wins, and no turn ever
    /// mixes two levels.
    pending_effort: Option<modu_core::Effort>,
    /// 一个 `SetAutoCompact`，agent 锁被一整轮占着时停在这里、下一轮开头生效。
    ///
    /// 与 `pending_effort` 同一套理由：`dispatch` 跑在连接的读循环上，为了拿锁而在
    /// 这里等一整轮，会把排在后面的 `Interrupt` 一起堵住。后写覆盖先写。
    pending_auto_compact: Option<modu_protocol::AutoCompactLimit>,
    /// 一个 `ClearPlan`（`false` 清空 / `true` 仅清理已完成项），agent 锁被占着时停在这里、
    /// 回合收尾或下一轮开头生效，避免在读循环上等一整轮堵住 `Interrupt`。
    pending_plan_clear: Option<bool>,
    /// Clients subscribed to this session's events.
    subscribers: Subscribers,
    /// MCP servers, outside the agent's lock so `/mcp` answers mid-turn.
    mcp: Option<Arc<crate::mcp::McpManager>>,
    /// Active subscription failover router, kept outside the agent lock so
    /// `/pool` and `/pool status` can read live cooldowns while a turn runs.
    failover: Option<Arc<crate::failover::FailoverRouter>>,
    /// Lock-free read-only snapshot of rendered turns so `Op::GetWindow` during
    /// an active turn never returns empty and wipes a reconnecting client.
    transcript_cache: Arc<std::sync::Mutex<Vec<modu_protocol::TurnView>>>,
    /// Canonical working directory of this session (for `ListLiveSessions`).
    cwd: String,
}

type PendingQuestion = (
    SessionId,
    modu_protocol::QuestionPrompt,
    oneshot::Sender<modu_protocol::QuestionAnswer>,
);

/// In-process shared state.
/// 没有任何客户端能回答审批时，服务端怎么办。
///
/// 两种情况会走到这里：会话一个订阅者都没有（无头部署），或者订阅者列表
/// 读不出来（会话正忙、锁被占）。前者是**无头部署的常态**——今天的行为是
/// 静默拒绝，任务看起来跑完了、实际什么都没做。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalPolicy {
    /// 没人能回答就自动放行（默认）。工作区内的操作本来就不进审批，
    /// 所以这只影响"本来就该问"的那一类（工作区外路径、按策略需问的网络访问）。
    Auto,
    /// 没人能回答就拒绝，但**写日志**——拒绝必须看得见。
    Ask,
}

pub struct State {
    registry: Mutex<Registry>,
    sessions: Mutex<HashMap<SessionId, SessionHandle>>,
    config: Config,
    /// Model client shared by all sessions (one connection pool).
    client: Arc<Client>,
    /// Approval requests that have been issued and are still waiting for a user answer.
    ///
    /// `std::sync::Mutex` rather than tokio's: `Approver::request` is a sync
    /// method and cannot `.await`. This is a single insert/remove, not a long
    /// critical section.
    pending_approvals:
        std::sync::Mutex<HashMap<u64, (SessionId, oneshot::Sender<ApprovalDecision>)>>,
    pending_questions: std::sync::Mutex<HashMap<u64, PendingQuestion>>,
    approval_seq: AtomicU64,
    yolo: bool,
    approvals: ApprovalPolicy,
    sessions_dir: PathBuf,
    /// 模型档案文件（`~/.modu/models.json`）。**服务器持有凭据**，`modu-tui` 那边一个
    /// 字节都没有——`/model` 与 `/model setup` 都是请求这里去做。
    ///
    /// 一个字段而不是每次现算 `ModelStore::default_path()`：测试要能把它指到临时目录，
    /// 否则跑一次测试就动到开发机上真的那份密钥文件。
    models_path: PathBuf,
    /// 模型档案的读-改-写要串起来。
    ///
    /// 两个会话同时存两个档时，各自读到同一份旧内容、各自写回去，后写的那次把先写的那个
    /// 档抹掉——这就是最普通的 lost update。用 async 锁（而不是 std 的）：临界区里要取
    /// agent 的锁（`.await`），而 `dispatch` 跑在连接读循环上，std 的 guard 跨 await 会让
    /// future 不再是 `Send`。
    models_write: tokio::sync::Mutex<()>,
    model_catalog: crate::models::CodexCatalog,
    /// Optional startup subscription failover pool applied to newly created sessions.
    startup_failover: Option<Arc<crate::failover::FailoverRouter>>,
    /// Daemon-shared runtime failover routers keyed by group name so concurrent
    /// sessions share 429/quota cooldowns and active route rotations.
    shared_failovers: std::sync::Mutex<HashMap<String, Arc<crate::failover::FailoverRouter>>>,
    /// Daemon-shared MCP managers keyed by canonical workspace path so multiple
    /// sessions in the same repo reuse one set of stdio MCP subprocesses.
    shared_mcps: tokio::sync::Mutex<HashMap<PathBuf, Arc<crate::mcp::McpManager>>>,
}

/// Send a pending approval to the client and wake the session task when the
/// answer comes back.
///
/// Holds `Weak<State>` rather than `Arc`: `State → SessionHandle → Agent →
/// Approver` would otherwise be a cycle and the server would never reclaim
/// anything.
struct SocketApprover {
    state: Weak<State>,
    session: SessionId,
    permissions: modu_core::Permissions,
    policy: ApprovalPolicy,
    subscribers: Subscribers,
}

impl SocketApprover {
    /// 这一刻在场的人。读自会话自己的订阅表，不碰全局会话锁，所以总能读出来。
    fn subscribers(&self) -> Option<Vec<mpsc::UnboundedSender<Event>>> {
        Some(self.subscribers.list())
    }

    /// 这次审批**没有问用户**就定了。做法一致：往 stderr 写一行（无头部署里
    /// 这是唯一可靠的痕迹），并广播给在场的人（yolo + 有客户端时，客户端
    /// 今天什么都收不到，屏幕上像什么都没发生）。
    fn note(
        &self,
        subscribers: &[mpsc::UnboundedSender<Event>],
        prompt: &crate::approval::ApprovalPrompt,
        approved: bool,
        reason: &str,
    ) {
        let verdict = if approved {
            "auto-allowed"
        } else {
            "auto-denied"
        };
        eprintln!(
            "[modu] approval {verdict} ({reason}): session {} · {} · {}",
            self.session, prompt.preview, prompt.reason
        );
        let event = Event::ApprovalAuto {
            session: self.session,
            tool: prompt.tool.clone(),
            preview: prompt.preview.clone(),
            approved,
            reason: reason.to_string(),
        };
        for s in subscribers {
            let _ = s.send(event.clone());
        }
    }
}

impl Approver for SocketApprover {
    fn request(&self, req: ApprovalRequest) {
        let Some(state) = self.state.upgrade() else {
            // Modu is shutting down; nobody can answer
            let _ = req.respond.send(ApprovalDecision::Deny);
            return;
        };
        let Ok(mut pending) = state.pending_approvals.lock() else {
            return;
        };
        if self.permissions.is_yolo() {
            // yolo 优先于策略，也优先于"没人能回答"：它本来就是"全不问"。
            let seen = self.subscribers().unwrap_or_default();
            self.note(&seen, &req.prompt, true, "yolo");
            let _ = req.respond.send(ApprovalDecision::AllowOnce);
            return;
        }
        let request_id = state.approval_seq.fetch_add(1, Ordering::Relaxed);

        let event = Event::ApprovalNeeded {
            session: self.session,
            request_id,
            tool: req.prompt.tool.clone(),
            preview: req.prompt.preview.clone(),
            reason: req.prompt.reason.clone(),
            agent: req.prompt.agent.clone(),
        };

        // Look up subscribers at request time: clients may subscribe/unsubscribe
        // for the life of the session.
        let subscribers = match self.subscribers() {
            Some(subscribers) => subscribers,
            // 会话正忙，问不到在场的人。**不许猜**——猜"没人"就等于把 Auto
            // 变成"锁一忙就放行"。拒绝，但留下痕迹。
            None => {
                self.note(
                    &[],
                    &req.prompt,
                    false,
                    "session busy, could not check for clients",
                );
                let _ = req.respond.send(ApprovalDecision::Deny);
                return;
            }
        };
        if subscribers.is_empty() {
            // 无头部署的常态：一个人都没有。按策略定，并且**必须留痕**——
            // 这里以前是静默 Deny，任务看起来跑完了、实际什么都没做。
            let approved = self.policy == ApprovalPolicy::Auto;
            self.note(
                &subscribers,
                &req.prompt,
                approved,
                if approved {
                    "no client attached"
                } else {
                    "no client attached, --approvals=ask"
                },
            );
            let _ = req.respond.send(if approved {
                ApprovalDecision::AllowOnce
            } else {
                ApprovalDecision::Deny
            });
            return;
        }
        pending.insert(request_id, (self.session, req.respond));
        for s in &subscribers {
            let _ = s.send(event.clone());
        }
    }
}

struct SocketQuestioner {
    state: Weak<State>,
    session: SessionId,
    subscribers: Subscribers,
}

impl crate::question::Questioner for SocketQuestioner {
    fn request(&self, request: crate::question::QuestionRequest) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let Ok(mut pending) = state.pending_questions.lock() else {
            return;
        };
        pending.retain(|_, (_, _, respond)| !respond.is_closed());
        let id = state.approval_seq.fetch_add(1, Ordering::Relaxed);
        let event = Event::QuestionNeeded {
            session: self.session,
            request_id: id,
            prompt: request.prompt.clone(),
        };
        pending.insert(id, (self.session, request.prompt, request.respond));
        let delivered = self
            .subscribers
            .list()
            .iter()
            .filter(|subscriber| subscriber.send(event.clone()).is_ok())
            .count();
        if delivered == 0 {
            pending.remove(&id);
        }
    }
}

impl State {
    pub fn new(config: Config, max_concurrent: usize) -> Self {
        Self::try_new(config, max_concurrent).expect("failed to initialize model client")
    }

    /// Create a session directly (no IPC). For memory self-tests and embedded use.
    pub async fn create_session_for_test(&self, cwd: &str) -> SessionId {
        let cfg = self.config.clone();
        let mut agent = Agent::with_client(cfg, PathBuf::from(cwd), Arc::clone(&self.client))
            .expect("failed to create session");
        agent.set_background_handoff(true);
        agent.set_persist_children(true);
        let id = {
            let mut reg = self.registry.lock().await;
            reg.create(cwd.to_string())
        };
        let mut sessions = self.sessions.lock().await;
        sessions.insert(
            id,
            SessionHandle {
                base_url: agent.config().base_url.clone(),
                model_config: agent.config().clone(),
                permissions: agent.permissions(),
                task: Arc::new(Mutex::new(None)),
                steering: None,
                running: Arc::new(AtomicBool::new(false)),
                swarm: agent.swarm(),
                cancels: agent.subagent_cancels(),
                watching: Arc::new(AtomicBool::new(false)),
                agent: Arc::new(Mutex::new(agent)),
                pending_effort: None,
                pending_auto_compact: None,
                pending_plan_clear: None,
                subscribers: Subscribers::new(Vec::new()),
                mcp: None,
                failover: None,
                transcript_cache: Arc::new(std::sync::Mutex::new(Vec::new())),
                cwd: cwd.to_string(),
            },
        );
        id
    }

    /// Override persistence storage without changing process-wide HOME.
    pub fn with_session_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.sessions_dir = dir.into();
        self
    }

    /// 同上，但换的是**模型档案**那份文件：测试不该碰开发机上真的
    /// `~/.modu/models.json`（那里面有密钥）。
    ///
    /// 注意 `Agent::resume_session` 内部仍会自己 `open_default()` 读一次，用来给恢复的
    /// 会话找回它的档——**那一处不认这个路径**。不用恢复路径的测试不受影响。
    pub fn with_models_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.models_path = path.into();
        self
    }

    pub fn with_yolo(mut self, enabled: bool) -> Self {
        self.yolo = enabled;
        self
    }

    /// 没人能回答审批时的处置。默认 `Auto`（无头部署开箱即用）。
    pub fn with_approvals(mut self, policy: ApprovalPolicy) -> Self {
        self.approvals = policy;
        self
    }

    pub fn with_failover(mut self, router: Option<Arc<crate::failover::FailoverRouter>>) -> Self {
        self.startup_failover = router;
        self
    }

    pub fn try_new(config: Config, max_concurrent: usize) -> Result<Self, String> {
        let client = config
            .build_client()
            .map_err(|e| format!("failed to initialize model client: {e}"))?;
        Ok(Self {
            registry: Mutex::new(Registry::new(max_concurrent)),
            sessions: Mutex::new(HashMap::new()),
            config,
            client: Arc::new(client),
            pending_approvals: std::sync::Mutex::new(HashMap::new()),
            pending_questions: std::sync::Mutex::new(HashMap::new()),
            approval_seq: AtomicU64::new(1),
            yolo: false,
            approvals: ApprovalPolicy::Auto,
            sessions_dir: crate::default_dir(),
            models_path: crate::ModelStore::default_path(),
            models_write: tokio::sync::Mutex::new(()),
            model_catalog: crate::models::CodexCatalog::default(),
            startup_failover: None,
            shared_failovers: std::sync::Mutex::new(HashMap::new()),
            shared_mcps: tokio::sync::Mutex::new(HashMap::new()),
        })
    }
}

/// 这条消息以什么身份进会话。
///
/// 两个身份在协议上只差正文前面一行抬头（见 `Agent::interject`），但它们是**两件事**：
/// 一条是"接着说"，一条是"停下手上那件、先办这条"。
#[derive(Clone, PartialEq, Eq)]
enum Deliver {
    Message,
    Interjection(Option<String>),
    /// No user message: background sub-agents finished and their results go
    /// to the model (see `watch_background`).
    Background,
}

/// 开会话里的一轮：占额度、把消息交给 agent、跑完收尾广播。
///
/// `SendMessage` 与 `Interject` 共用这一段：两者的区别只在**从哪个状态出发**
/// （空闲，还是先把旧的停掉），轮次本身该怎么跑只有一份。
///
/// 调用方负责保证这一刻没有别的轮子在跑：`SendMessage` 直接拒绝，`Interject`
/// 先把它停掉。
async fn refresh_steering(state: &State, session: SessionId, agent: &Arc<Mutex<Agent>>) {
    let handle = agent.lock().await.steering_handle();
    if let Some(session) = state.sessions.lock().await.get_mut(&session) {
        session.steering = Some(handle);
    }
}

/// Occupancy the desktop status bar shows. Model switches already emit this;
/// a finished turn and a restored session must too, or the bar stays at the
/// zero reading from the empty session.
fn context_usage(session: SessionId, agent: &Agent) -> Event {
    Event::ContextUsage {
        session,
        used_tokens: agent.session().used_tokens(),
        window: agent.config().context_window,
    }
}

async fn start_turn(
    state: &Arc<State>,
    session: SessionId,
    text: String,
    deliver: Deliver,
) -> Vec<Event> {
    let (agent, pending, pending_compact, task_slot, running) = {
        let mut sessions = state.sessions.lock().await;
        match sessions.get_mut(&session) {
            // Taken here so it applies to *this* turn, which is the
            // first one after the user asked.
            Some(h) => (
                Arc::clone(&h.agent),
                h.pending_effort.take(),
                h.pending_auto_compact.take(),
                h.task.clone(),
                h.running.clone(),
            ),
            None => return vec![not_found(session)],
        }
    };

    let mut task_slot = task_slot.lock().await;
    if running.load(Ordering::SeqCst) {
        return vec![Event::Error {
            session,
            message: "session is already running".into(),
            fatal: false,
        }];
    }
    // Mark active: this occupies a concurrency slot
    {
        let mut reg = state.registry.lock().await;
        if let Err(e) = reg.set_phase(session, SessionPhase::Thinking) {
            return vec![Event::Error {
                session,
                message: e.to_string(),
                fatal: false,
            }];
        }
    }

    let subscribers = {
        let sessions = state.sessions.lock().await;
        sessions
            .get(&session)
            .map(|h| h.subscribers.list())
            .unwrap_or_default()
    };

    // The session runs in its own task: the client's read loop need not wait for it
    let turn_state = Arc::clone(state);
    refresh_steering(state, session, &agent).await;
    running.store(true, Ordering::SeqCst);
    *task_slot = Some(tokio::spawn(async move {
        let mut agent = agent.lock().await;
        if let Some(e) = pending {
            agent.set_effort(e);
        }
        if let Some(limit) = pending_compact {
            agent.set_auto_compact(limit);
        }
        let progress_subscribers = subscribers.clone();
        let activity_subscribers = subscribers.clone();
        agent.set_progress_reporter(Arc::new(move |text| {
            for subscriber in &progress_subscribers {
                let _ = subscriber.send(Event::Delta {
                    session,
                    text: text.into(),
                });
            }
        }));
        agent.set_activity_reporter(Arc::new(move |state| {
            for subscriber in &activity_subscribers {
                let _ = subscriber.send(Event::ActivityState { session, state });
            }
        }));
        agent.set_tool_reporter(tool_events(session, subscribers.clone()));
        agent.set_subagent_reporter(subagent_events(session, subscribers.clone()));
        agent.set_failover_reporter(failover_events(session, subscribers.clone()));
        let subscribers_for_auto = subscribers.clone();
        let result = {
            let subscribers = subscribers.clone();
            let mut on_text = move |chunk: &str| {
                for subscriber in &subscribers {
                    let _ = subscriber.send(Event::Delta {
                        session,
                        text: chunk.into(),
                    });
                }
            };
            match &deliver {
                Deliver::Interjection(goal) => agent
                    .interject_with_goal(&text, goal.as_deref(), &mut on_text)
                    .await
                    .map(Some),
                Deliver::Message => agent.send(&text, &mut on_text).await.map(Some),
                Deliver::Background => {
                    if agent.background_ready() {
                        for subscriber in &subscribers_for_auto {
                            let _ = subscriber.send(Event::AutoTurn {
                                session,
                                reason: "background agents finished".into(),
                            });
                        }
                    }
                    agent.deliver_background(&mut on_text).await
                }
            }
        };
        let background_left = agent.background_pending() > 0;
        // Nothing was ready after all (another turn took the results): no
        // turn happened, so nothing to report.
        let result = match result {
            Ok(None) => {
                {
                    let mut reg = turn_state.registry.lock().await;
                    let _ = reg.set_phase(session, SessionPhase::Idle);
                }
                running.store(false, Ordering::SeqCst);
                drop(agent);
                if background_left {
                    watch_background(Arc::clone(&turn_state), session);
                }
                return;
            }
            Ok(Some(stats)) => Ok(stats),
            Err(e) => Err(e),
        };

        let pending_clear = {
            let mut sessions = turn_state.sessions.lock().await;
            sessions
                .get_mut(&session)
                .and_then(|h| h.pending_plan_clear.take())
        };
        if let Some(completed_only) = pending_clear {
            if completed_only {
                agent.prune_completed_plan();
            } else {
                agent.clear_plan();
            }
        }
        let mut final_events: Vec<Event> = match result {
            Ok(stats) => vec![
                context_usage(session, &agent),
                Event::TurnComplete {
                    session,
                    usage: UsageView {
                        prompt_tokens: stats.usage.prompt_tokens(),
                        completion_tokens: stats.usage.output_tokens,
                        model_ms: stats.usage.model_ms,
                        cache_read_tokens: stats.usage.cache_read_input_tokens,
                        cache_write_tokens: stats.usage.cache_creation_input_tokens,
                    },
                },
            ],
            Err(e) => vec![Event::TurnFailed {
                session,
                message: e.to_string(),
            }],
        };

        if matches!(deliver, Deliver::Interjection(Some(_))) {
            final_events.insert(
                0,
                Event::GoalState {
                    session,
                    objective: None,
                },
            );
        }

        // The concurrency slot **must** be returned when the turn ends.
        //
        // `Registry::set_phase` only counts the inactive → active
        // transition (correct, otherwise the same session would occupy
        // a slot every turn), but the only place in the whole codebase
        // that set Idle again was `Op::Interrupt` — a turn that finished
        // normally never released. Every session that had run at least
        // one turn would **permanently** occupy a slot: after 100 the
        // modu would reply `concurrent session limit 100 reached` to
        // every new turn, and the only recovery was Interrupt/CloseSession
        // one by one. Each Ctrl-T in the TUI is a new session, so this
        // path is easy to hit.
        //
        // Do this **before** broadcasting the end event: the turn's
        // work is already done; what remains is notification. If we
        // notify first and release later, a client that sends the next
        // turn immediately on TurnComplete can hit a slot that is not
        // yet free — a flake that only shows up near the concurrency
        // limit.
        {
            let mut reg = turn_state.registry.lock().await;
            let _ = reg.set_phase(session, SessionPhase::Idle);
        }

        running.store(false, Ordering::SeqCst);
        let delivered = final_events
            .iter()
            .any(|ev| matches!(ev, Event::TurnComplete { .. }));
        for ev in final_events {
            subscribers.iter().for_each(|s| {
                let _ = s.send(ev.clone());
            });
        }
        // The answer is out; compact now if a latency trigger is due, while
        // the user reads it — not at the start of their next message. A
        // message sent meanwhile waits for the agent lock, then runs on the
        // smaller context.
        if delivered && let Ok(Some((kept_from, freed_tokens))) = agent.compact_if_due().await {
            let event = Event::Compacted {
                session,
                kept_from,
                freed_tokens,
            };
            subscribers.iter().for_each(|s| {
                let _ = s.send(event.clone());
            });
            let usage = context_usage(session, &agent);
            subscribers.iter().for_each(|s| {
                let _ = s.send(usage.clone());
            });
        }
        // Refresh the lock-free transcript snapshot while we hold `agent`, so
        // reconnecting clients querying `Op::GetWindow` mid-turn still receive
        // all prior turns instead of an empty wipe.
        let snapshot: Vec<modu_protocol::TurnView> = agent
            .session()
            .turns()
            .filter(|t| !is_internal_todo_review_turn(t))
            .map(history_page::view)
            .collect();
        drop(agent);
        if let Some(h) = turn_state.sessions.lock().await.get(&session)
            && let Ok(mut cache) = h.transcript_cache.lock()
        {
            *cache = snapshot;
        }
        if background_left {
            watch_background(turn_state, session);
        }
    }));

    vec![]
}

/// Make sure someone is waiting on this session's background sub-agents.
///
/// A turn may end while background children run (interactive sessions hand
/// them off). When one finishes and the session is idle, its result starts a
/// turn of its own — the model reads it and carries on — announced to the
/// client as `Event::AutoTurn`. If a user turn is running instead, that turn
/// collects the result itself at its end. At most one watcher per session.
fn watch_background(state: Arc<State>, session: SessionId) {
    tokio::spawn(async move {
        // Handles are taken once. The loop below must not touch the global
        // session map on every tick: it runs four times a second while a turn
        // is busy, and every other op of every session queues on that lock.
        let (agent, running, watching) = {
            let sessions = state.sessions.lock().await;
            match sessions.get(&session) {
                Some(h) => (
                    Arc::downgrade(&h.agent),
                    Arc::clone(&h.running),
                    Arc::clone(&h.watching),
                ),
                None => return,
            }
        };
        if watching.swap(true, Ordering::SeqCst) {
            return;
        }
        loop {
            // Closed (or replaced): its children were cancelled with it.
            let Some(agent) = agent.upgrade() else {
                break;
            };
            // A running turn holds the agent; it collects results itself.
            let Ok(guard) = agent.try_lock() else {
                drop(agent);
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                continue;
            };
            let pending = guard.background_pending();
            let ready = guard.background_ready();
            let signal = guard.background_signal();
            let seen = signal.seq();
            drop(guard);
            if pending == 0 {
                watching.store(false, Ordering::SeqCst);
                // A turn that ended between our check and the store above saw
                // `watching` still set and left; pick its children up.
                let again = agent
                    .try_lock()
                    .map(|a| a.background_pending() > 0)
                    .unwrap_or(false);
                if again && !watching.swap(true, Ordering::SeqCst) {
                    continue;
                }
                break;
            }
            drop(agent);
            if ready && !running.load(Ordering::SeqCst) {
                // Releases `watching` first: the turn re-arms it when it ends
                // with children still out.
                watching.store(false, Ordering::SeqCst);
                let _ = start_turn(&state, session, String::new(), Deliver::Background).await;
                if !watching.swap(true, Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
                break;
            }
            signal
                .wait_past(seen, std::time::Duration::from_secs(30))
                .await;
        }
    });
}

/// One client of the session layer, whatever carries its messages.
///
/// The socket server reads frames and hands each `Op` here; the in-process
/// backend does the same with a channel. Everything after the transport —
/// the handshake, dispatch, and what happens when the client goes away — is
/// this one type, so the two cannot answer differently.
pub struct Connection {
    state: Arc<State>,
    tx: mpsc::UnboundedSender<Event>,
}

impl Connection {
    pub fn new(state: Arc<State>, tx: mpsc::UnboundedSender<Event>) -> Self {
        Self { state, tx }
    }

    /// Handle one op. `false` means the connection must close: the client
    /// speaks another protocol version, and anything it sends next could
    /// decode into a different message.
    pub async fn handle(&self, op: Op) -> bool {
        if let Op::Hello { protocol, client } = &op {
            return self.hello(*protocol, client);
        }
        for ev in dispatch(op, &self.state, &self.tx).await {
            let _ = self.tx.send(ev);
        }
        true
    }

    fn hello(&self, protocol: u16, client: &str) -> bool {
        if protocol == modu_protocol::PROTOCOL_VERSION {
            let _ = self.tx.send(Event::HelloAck {
                protocol,
                server: format!("modu {}", env!("CARGO_PKG_VERSION")),
            });
            return true;
        }
        let _ = self.tx.send(Event::Error {
            session: 0,
            message: protocol_mismatch(protocol, client),
            fatal: true,
        });
        false
    }

    /// A frame that did not decode as an `Op`.
    pub fn unparseable(&self, error: &str) {
        let _ = self.tx.send(Event::Error {
            session: 0,
            message: format!("cannot parse request: {error}"),
            fatal: false,
        });
    }

    /// The client went away: stop sending it events, and drop the questions
    /// and approvals of sessions nobody is watching any more.
    pub async fn close(self) {
        let state = self.state;
        let tx = self.tx;
        let mut sessions = state.sessions.lock().await;
        for (session, handle) in sessions.iter_mut() {
            handle.subscribers.remove(&tx);
            handle.subscribers.retain_open();
            if handle.subscribers.is_empty() {
                if let Ok(mut pending) = state.pending_questions.lock() {
                    pending.retain(|_, (owner, _, _)| owner != session);
                }
                if let Ok(mut pending) = state.pending_approvals.lock() {
                    pending.retain(|_, (owner, _)| owner != session);
                }
            }
        }
    }
}

/// What a client is told when its protocol differs from this build's.
pub fn protocol_mismatch(client_protocol: u16, client: &str) -> String {
    format!(
        "protocol mismatch: {} speaks protocol {client_protocol}, this modu {} speaks {} — \
         run the same Modu version on both ends",
        if client.is_empty() {
            "the client"
        } else {
            client
        },
        env!("CARGO_PKG_VERSION"),
        modu_protocol::PROTOCOL_VERSION
    )
}

/// Connect a client living in this process (plain `modu`): the same
/// [`Connection`] as a socket client, over channels instead of frames.
pub fn in_process(
    state: Arc<State>,
) -> (mpsc::UnboundedSender<Op>, mpsc::UnboundedReceiver<Event>) {
    let (op_tx, mut op_rx) = mpsc::unbounded_channel::<Op>();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel::<Event>();
    tokio::spawn(async move {
        let conn = Connection::new(state, ev_tx);
        while let Some(op) = op_rx.recv().await {
            if !conn.handle(op).await {
                break;
            }
        }
        conn.close().await;
    });
    (op_tx, ev_rx)
}

/// Sends a session's MCP updates to its subscribers. Holds the state weakly:
/// the manager lives inside the state, and a strong reference would keep the
/// whole server alive through its own session.
fn mcp_emitter(state: &Arc<State>, session: SessionId) -> crate::mcp::Emit {
    let weak = Arc::downgrade(state);
    Arc::new(move |event| {
        let Some(state) = weak.upgrade() else { return };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let sessions = state.sessions.lock().await;
            if let Some(h) = sessions.get(&session) {
                for s in &h.subscribers.list() {
                    let _ = s.send(event.clone());
                }
            }
        });
    })
}

/// Handle one request, returning events that should go back to this client immediately.
pub(crate) async fn dispatch(
    op: Op,
    state: &Arc<State>,
    tx: &mpsc::UnboundedSender<Event>,
) -> Vec<Event> {
    if let Op::ListMcp { session }
    | Op::SetMcpEnabled { session, .. }
    | Op::McpReconnect { session, .. }
    | Op::McpAuthenticate { session, .. }
    | Op::McpLogout { session, .. } = &op
    {
        let session = *session;
        let manager = {
            let sessions = state.sessions.lock().await;
            match sessions.get(&session) {
                Some(h) => h.mcp.clone(),
                None => return vec![not_found(session)],
            }
        };
        let reply = tx.clone();
        crate::mcp::handle_op(
            manager,
            &op,
            Arc::new(move |e| {
                let _ = reply.send(e);
            }),
        );
        return vec![];
    }
    match op {
        Op::ListSessions { session } => match crate::persist::summaries(&state.sessions_dir) {
            Ok(sessions) => vec![Event::SessionsListed { session, sessions }],
            Err(error) => vec![Event::Error {
                session,
                message: error.to_string(),
                fatal: false,
            }],
        },
        // 快照与技能都在后端（快照跟着会话日志走、技能是开会话时扫盘冻结的），
        // 前端够不着。这两条与 `ListSessions` 同形：问一次、答一份。
        Op::ListUndo { session } => {
            let (agent, running) = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => (Arc::clone(&h.agent), h.running.load(Ordering::SeqCst)),
                    None => return vec![not_found(session)],
                }
            };
            if running {
                // 不编一份空列表：空列表会被读成"没有可还原的文件"，那是另一件事
                return vec![Event::Error { session, message: "session is busy — wait for this turn to finish before listing restorable files".into(), fatal: false }];
            }
            let agent = agent.lock().await;
            let files = agent
                .checkpoints()
                .map(|cp| {
                    cp.list()
                        .into_iter()
                        .map(|r| UndoFile {
                            path: r.path.display().to_string(),
                            versions: r.versions as u32,
                        })
                        .collect()
                })
                .unwrap_or_default();
            vec![Event::UndoList { session, files }]
        }
        // The handshake is the connection's business, not a session's.
        Op::Hello { .. } => vec![],
        Op::ListAgents { session } => {
            let agent = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => Arc::clone(&h.agent),
                    None => return vec![not_found(session)],
                }
            };
            // The type list is frozen at session start; reading it mid-turn
            // only needs the lock briefly, and a busy turn gets an answer
            // from a fresh scan of the same directories instead.
            let defs = match agent.try_lock() {
                Ok(agent) => agent.agent_defs(),
                Err(_) => {
                    let cwd = {
                        let sessions = state.sessions.lock().await;
                        sessions
                            .get(&session)
                            .map(|h| h.permissions.root().to_path_buf())
                    };
                    Arc::new(crate::agent_defs::AgentDefs::discover(
                        &cwd.unwrap_or_else(|| PathBuf::from(".")),
                    ))
                }
            };
            vec![Event::AgentsListed {
                session,
                agents: defs
                    .iter()
                    .map(|d| modu_protocol::AgentTypeView {
                        name: d.name.clone(),
                        description: d.description.clone(),
                        source: match &d.source {
                            crate::agent_defs::DefSource::BuiltIn => "built-in".into(),
                            crate::agent_defs::DefSource::File(p) => p.display().to_string(),
                        },
                        read_only: d.read_only,
                        model: d.model.clone(),
                        tools: d.tools.clone(),
                    })
                    .collect(),
                errors: defs
                    .errors
                    .iter()
                    .map(|(path, e)| format!("{}: {e}", path.display()))
                    .collect(),
            }]
        }
        Op::CancelSubagent { session, agent } => {
            let cancels = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => Arc::clone(&h.cancels),
                    None => return vec![not_found(session)],
                }
            };
            let stopped = cancels
                .lock()
                .ok()
                .and_then(|c| c.get(&agent).cloned())
                .is_some_and(|c| c.cancel());
            if stopped {
                // The child's own slot guard reports `Finished { ok: false }`
                // once its future is dropped; nothing more to say here.
                vec![]
            } else {
                vec![Event::Error {
                    session,
                    message: format!("sub-agent #{agent} is not running"),
                    fatal: false,
                }]
            }
        }
        Op::DiscardGoal { session } => {
            let (agent, running) = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => (Arc::clone(&h.agent), h.running.load(Ordering::SeqCst)),
                    None => return vec![not_found(session)],
                }
            };
            if running {
                return vec![Event::Error {
                    session,
                    message: "a turn is running — stop it (Esc twice) before discarding the goal"
                        .into(),
                    fatal: false,
                }];
            }
            let agent = agent.lock().await;
            let text = match agent.discard_goal() {
                Some((objective, rounds)) => {
                    let short: String = objective.split_whitespace().collect::<Vec<_>>().join(" ");
                    let short = if short.chars().count() > 80 {
                        format!("{}…", short.chars().take(80).collect::<String>())
                    } else {
                        short
                    };
                    format!(
                        "\n[Goal discarded: “{short}” ({rounds} round(s)); a new /goal starts from scratch]\n"
                    )
                }
                None => "\n[Goal discarded: there was no unfinished goal]\n".to_string(),
            };
            vec![
                Event::Delta { session, text },
                Event::GoalState {
                    session,
                    objective: None,
                },
            ]
        }
        // Answered above, before the match.
        Op::ListMcp { .. }
        | Op::SetMcpEnabled { .. }
        | Op::McpReconnect { .. }
        | Op::McpAuthenticate { .. }
        | Op::McpLogout { .. } => vec![],
        Op::ListSkills { session } => {
            let agent = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => Arc::clone(&h.agent),
                    None => return vec![not_found(session)],
                }
            };
            let agent = agent.lock().await;
            let skills = agent
                .skills()
                .iter()
                .map(|s| SkillInfo {
                    name: s.name.clone(),
                    description: s.description.clone(),
                })
                .collect();
            vec![Event::SkillsListed { session, skills }]
        }
        Op::GetPlan { session } => {
            let agent = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => Arc::clone(&h.agent),
                    None => return vec![not_found(session)],
                }
            };
            let agent = agent.lock().await;
            vec![Event::PlanState {
                session,
                items: modu_protocol::plan_view(agent.plan_for_display().as_ref()),
            }]
        }
        Op::ClearPlan {
            session,
            completed_only,
        } => {
            let (agent, subscribers) = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => (Arc::clone(&h.agent), h.subscribers.list()),
                    None => return vec![not_found(session)],
                }
            };
            match agent.try_lock() {
                Ok(agent) => {
                    if completed_only {
                        agent.prune_completed_plan();
                    } else {
                        agent.clear_plan();
                    }
                    let items = modu_protocol::plan_view(agent.plan_for_display().as_ref());
                    let ev = Event::PlanState { session, items };
                    for sub in &subscribers {
                        let _ = sub.send(ev.clone());
                    }
                    vec![ev]
                }
                Err(_) => {
                    let mut sessions = state.sessions.lock().await;
                    if let Some(h) = sessions.get_mut(&session) {
                        h.pending_plan_clear = Some(completed_only);
                    }
                    if !completed_only {
                        let ev = Event::PlanState {
                            session,
                            items: Vec::new(),
                        };
                        for sub in &subscribers {
                            let _ = sub.send(ev.clone());
                        }
                        vec![ev]
                    } else {
                        vec![]
                    }
                }
            }
        }
        // ── 模型档案：列 / 存 / 用 ──
        //
        // 凭据在**服务器**上（`~/.modu/models.json`），客户端一个字节都没有——这三条
        // op 就是"让持有它的那一头去做"。参数与答复都是线格式，客户端不需要 `modu-cli`。
        request @ (Op::ListModels { session } | Op::DeleteModel { session, .. }) => {
            let mut events = Vec::new();
            if let Op::DeleteModel { name, .. } = request {
                match delete_model(state, session, &name).await {
                    Ok(name) => events.push(Event::ModelDeleted { session, name }),
                    Err(message) => {
                        return vec![Event::Error {
                            session,
                            message,
                            fatal: false,
                        }];
                    }
                }
            }
            // 只读，而且**不等**回合结束：正跑着的时候想看看有哪些档、现在在用哪个，
            // 是很正常的事（拿不到锁时使用会话句柄里的最近配置）。
            let agent = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => Arc::clone(&h.agent),
                    None => return vec![not_found(session)],
                }
            };
            let current = match agent.try_lock() {
                Ok(agent) => Some(agent.config().clone()),
                Err(_) => state
                    .sessions
                    .lock()
                    .await
                    .get(&session)
                    .map(|h| h.model_config.clone()),
            };
            let store = crate::ModelStore::open(&state.models_path);
            events.push(Event::ModelsListed {
                session,
                rows: state.model_catalog.rows(&store, current.as_ref()),
            });
            if !store.groups().is_empty() {
                let router = state
                    .sessions
                    .lock()
                    .await
                    .get(&session)
                    .and_then(|h| h.failover.clone());
                events.push(Event::ModelGroupsListed {
                    session,
                    groups: crate::models::groups_for(&store, router.as_deref()),
                });
            }
            if let Some(refresh) = state.model_catalog.begin_refresh(current.as_ref()) {
                let state = Arc::clone(state);
                let tx = tx.clone();
                tokio::spawn(async move {
                    // 后台失败只保留已有目录，不能用无请求编号的 Error 误伤正在切换的前端。
                    let _ = refresh.run().await;
                    drop(refresh);
                    let sessions = state.sessions.lock().await;
                    if !sessions
                        .get(&session)
                        .is_some_and(|handle| Arc::ptr_eq(&handle.agent, &agent))
                    {
                        return;
                    }
                    // 回合可能持锁很久；缓存已发布，忙时不等待，下次列目录即可看到。
                    let Ok(agent) = agent.try_lock() else {
                        return;
                    };
                    let store = crate::ModelStore::open(&state.models_path);
                    let _ = tx.send(Event::ModelsListed {
                        session,
                        rows: state.model_catalog.rows(&store, Some(agent.config())),
                    });
                });
            }
            events
        }
        Op::SaveModel { session, profile } => {
            let Some(outcome) = switch_model(state, session, Move::Save(&profile)).await else {
                return vec![not_found(session)];
            };
            outcome
        }
        Op::UseModel { session, name } => {
            let Some(outcome) = switch_model(state, session, Move::Use(&name)).await else {
                return vec![not_found(session)];
            };
            outcome
        }
        Op::ListModelGroups { session } => {
            let router = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => h.failover.clone(),
                    None => return vec![not_found(session)],
                }
            };
            let store = crate::ModelStore::open(&state.models_path);
            vec![Event::ModelGroupsListed {
                session,
                groups: crate::models::groups_for(&store, router.as_deref()),
            }]
        }
        Op::SaveModelGroup {
            session,
            group,
            activate,
        } => {
            let Some(outcome) = save_model_group(state, session, &group, activate).await else {
                return vec![not_found(session)];
            };
            outcome
        }
        Op::DeleteModelGroup { session, name } => {
            match delete_model_group(state, session, &name).await {
                Ok(deleted) => {
                    let router = {
                        let sessions = state.sessions.lock().await;
                        sessions.get(&session).and_then(|h| h.failover.clone())
                    };
                    let store = crate::ModelStore::open(&state.models_path);
                    vec![
                        Event::ModelGroupDeleted {
                            session,
                            name: deleted,
                        },
                        Event::ModelGroupsListed {
                            session,
                            groups: crate::models::groups_for(&store, router.as_deref()),
                        },
                    ]
                }
                Err(message) => vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }],
            }
        }
        Op::UseModelGroup { session, name } => {
            let Some(outcome) = use_model_group(state, session, &name).await else {
                return vec![not_found(session)];
            };
            outcome
        }
        Op::RotateModelGroup {
            session,
            reset_cooldowns,
        } => {
            let Some(outcome) = rotate_model_group(state, session, reset_cooldowns).await else {
                return vec![not_found(session)];
            };
            outcome
        }
        Op::ListLiveSessions { session } => {
            let sessions = state.sessions.lock().await;
            let mut list: Vec<modu_protocol::LiveSessionInfo> = sessions
                .iter()
                .map(|(&sid, h)| modu_protocol::LiveSessionInfo {
                    session: sid,
                    cwd: h.cwd.clone(),
                    model: h.model_config.model.clone(),
                    running: h.running.load(Ordering::SeqCst),
                    subscribers: h.subscribers.len(),
                })
                .collect();
            list.sort_by_key(|s| s.session);
            vec![Event::LiveSessionsListed {
                session,
                sessions: list,
            }]
        }
        Op::RestoreFile { session, path } => {
            let (agent, running) = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => (Arc::clone(&h.agent), h.running.load(Ordering::SeqCst)),
                    None => return vec![not_found(session)],
                }
            };
            // 回合跑着的时候不许还原：agent 可能正握着这个文件改，还原会与它正在写的
            // 内容打架，快照账本也会跟着乱。让用户先停下。
            if running {
                return vec![Event::Error {
                    session,
                    message: "this turn is still running — stop it before restoring files".into(),
                    fatal: false,
                }];
            }
            let agent = agent.lock().await;
            let Some(cp) = agent.checkpoints() else {
                return vec![Event::Error {
                    session,
                    message: "this session has no snapshots (none without a session log)".into(),
                    fatal: false,
                }];
            };
            match cp.restore_latest(std::path::Path::new(&path)) {
                Ok(modu_tools::Restored::Content(bytes)) => {
                    vec![Event::FileRestored {
                        session,
                        path,
                        outcome: RestoreOutcome::Restored { bytes },
                    }]
                }
                Ok(modu_tools::Restored::Deleted) => {
                    vec![Event::FileRestored {
                        session,
                        path,
                        outcome: RestoreOutcome::Deleted,
                    }]
                }
                Ok(modu_tools::Restored::NotRecorded) => {
                    vec![Event::FileRestored {
                        session,
                        path,
                        outcome: RestoreOutcome::NotRecorded,
                    }]
                }
                Err(error) => vec![Event::Error {
                    session,
                    message: error.to_string(),
                    fatal: false,
                }],
            }
        }
        Op::ResumeSession { session, id } => {
            if let Err(error) = crate::persist::validate_resume(&state.sessions_dir, &id) {
                return vec![Event::Error {
                    session,
                    message: error.to_string(),
                    fatal: false,
                }];
            }
            let (agent, task, running, subscribers) = {
                let sessions = state.sessions.lock().await;
                let Some(handle) = sessions.get(&session) else {
                    return vec![not_found(session)];
                };
                (
                    handle.agent.clone(),
                    handle.task.clone(),
                    handle.running.clone(),
                    handle.subscribers.list(),
                )
            };
            let mut task = task.lock().await;
            if let Some(task) = task.take() {
                task.abort();
                let _ = task.await;
            }
            running.store(false, Ordering::SeqCst);
            if let Ok(mut pending) = state.pending_questions.lock() {
                pending.retain(|_, (owner, _, _)| *owner != session);
            }
            if let Ok(mut pending) = state.pending_approvals.lock() {
                pending.retain(|_, (owner, _)| *owner != session);
            }
            let mut agent = agent.lock().await;
            if let Err(message) = settlement_result(agent.interrupt_and_settle().await) {
                let _ = state
                    .registry
                    .lock()
                    .await
                    .set_phase(session, SessionPhase::Idle);
                return vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }];
            }
            let result = agent.resume_session(&state.sessions_dir, &id);
            let _ = state
                .registry
                .lock()
                .await
                .set_phase(session, SessionPhase::Idle);
            match result {
                Ok(header) => {
                    if let Some(handle) = state.sessions.lock().await.get_mut(&session) {
                        handle.pending_effort = None;
                        handle.pending_auto_compact = None;
                        handle.pending_plan_clear = None;
                        handle.base_url = agent.config().base_url.clone();
                        handle.model_config = agent.config().clone();
                    }
                    let event = Event::SessionResumed {
                        session,
                        id,
                        model: agent.config().model.clone(),
                        cwd: header.cwd,
                    };
                    let usage = context_usage(session, &agent);
                    let children: Vec<Event> = agent
                        .take_restored_subagents()
                        .into_iter()
                        .map(|update| Event::Subagent { session, update })
                        .collect();
                    for subscriber in &subscribers {
                        let _ = subscriber.send(event.clone());
                        let _ = subscriber.send(usage.clone());
                        if let Some(id) = agent.persistent_session_id() {
                            let _ = subscriber.send(Event::SessionIdentity {
                                session,
                                id: id.to_owned(),
                            });
                        }
                        for child in &children {
                            let _ = subscriber.send(child.clone());
                        }
                    }
                    vec![]
                }
                Err(message) => vec![
                    Event::Interrupted { session },
                    Event::Error {
                        session,
                        message,
                        fatal: false,
                    },
                ],
            }
        }
        Op::CreateSession { cwd, model } => {
            let mut cfg = state.config.clone();
            if !model.is_empty() {
                cfg.model = model;
            }
            let mut agent =
                match Agent::with_client(cfg, PathBuf::from(&cwd), Arc::clone(&state.client)) {
                    Ok(a) => a,
                    Err(e) => {
                        return vec![Event::Error {
                            session: 0,
                            message: format!("failed to create session: {e}"),
                            fatal: false,
                        }];
                    }
                };
            // Interactive: a turn may end while background agents run; their
            // results start a turn of their own (`watch_background`).
            agent.set_background_handoff(true);
            agent.set_persist_children(true);
            if let Some(router) = &state.startup_failover {
                let _ = agent.apply_failover_group(Arc::clone(router));
            }

            if let Err(message) = agent.start_persistent_session(&state.sessions_dir) {
                return vec![Event::Error {
                    session: 0,
                    message,
                    fatal: false,
                }];
            }
            agent.set_yolo(state.yolo);
            let id = {
                let mut reg = state.registry.lock().await;
                reg.create(cwd.clone())
            };

            // Approval requests have to cross the process boundary, so use the
            // socket channel rather than the default DenyAll.
            // Hold Weak: State → SessionHandle → Agent → Approver would never
            // reclaim if it became a cycle.
            let subscribers = Subscribers::new(vec![tx.clone()]);
            agent.set_approver(Arc::new(SocketApprover {
                state: Arc::downgrade(state),
                session: id,
                permissions: agent.permissions(),
                policy: state.approvals,
                subscribers: subscribers.share(),
            }));

            agent.set_questioner(Arc::new(SocketQuestioner {
                state: Arc::downgrade(state),
                session: id,
                subscribers: subscribers.share(),
            }));
            // MCP after the approver and questioner: servers reach the user
            // through them. Share one McpManager per canonical workspace across
            // daemon sessions unless `MODU_MCP_SHARED=0`.
            let share_mcp = std::env::var("MODU_MCP_SHARED")
                .map(|v| {
                    !matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "0" | "false" | "off"
                    )
                })
                .unwrap_or(true);
            let mcp = if share_mcp {
                let cwd_path = PathBuf::from(&cwd);
                let key = cwd_path.canonicalize().unwrap_or(cwd_path);
                let mut pool = state.shared_mcps.lock().await;
                if let Some(existing) = pool.get(&key).cloned() {
                    agent.attach_mcp(Arc::clone(&existing));
                    existing
                } else {
                    let created = agent.enable_mcp();
                    pool.insert(key, Arc::clone(&created));
                    created
                }
            } else {
                agent.enable_mcp()
            };
            mcp.emit_changes(id, mcp_emitter(state, id));
            // 装箱之前读一次：客户端要显示的是"真正在用的数"，不能靠默认值猜。
            let limits = agent.swarm_limits();
            let root_limit = agent.root_subagent_limit() as u32;
            let persistent_id = agent.persistent_session_id().unwrap().to_owned();
            let failover = agent.failover_router_arc();
            let cwd_display = cwd.clone();
            let mut sessions = state.sessions.lock().await;
            sessions.insert(
                id,
                SessionHandle {
                    base_url: agent.config().base_url.clone(),
                    model_config: agent.config().clone(),
                    permissions: agent.permissions(),
                    task: Arc::new(Mutex::new(None)),
                    steering: None,
                    running: Arc::new(AtomicBool::new(false)),
                    swarm: agent.swarm(),
                    cancels: agent.subagent_cancels(),
                    watching: Arc::new(AtomicBool::new(false)),
                    agent: Arc::new(Mutex::new(agent)),
                    pending_effort: None,
                    pending_auto_compact: None,
                    pending_plan_clear: None,
                    subscribers,
                    mcp: Some(mcp),
                    failover,
                    transcript_cache: Arc::new(std::sync::Mutex::new(Vec::new())),
                    cwd: cwd_display,
                },
            );

            vec![
                Event::SessionCreated { session: id },
                Event::SessionIdentity {
                    session: id,
                    id: persistent_id,
                },
                Event::YoloSet {
                    session: id,
                    enabled: state.yolo,
                },
                Event::SwarmLimits {
                    session: id,
                    root_limit,
                    max_concurrent: limits.max_concurrent as u32,
                    max_total: limits.max_total as u32,
                    max_depth: limits.max_depth,
                },
            ]
        }

        Op::Subscribe { session } | Op::Unsubscribe { session } => {
            let mut sessions = state.sessions.lock().await;
            match sessions.get_mut(&session) {
                Some(h) => {
                    if matches!(op, Op::Subscribe { .. }) {
                        // **Idempotent.** The connection that created the
                        // session is already seeded as a subscriber
                        // (`CreateSession`), and the TUI subscribes again when
                        // the tab opens — a blind push put the same channel in
                        // the list twice, so every event went out twice and
                        // every token rendered twice: `DEPLOYED-OK` arrived as
                        // `DEPDEPLOYLOYEDED--OKOK`. `Unsubscribe` has always
                        // dropped *every* entry for the channel; this is the
                        // other half of that rule.
                        h.subscribers.push(tx.clone());
                    } else {
                        h.subscribers.remove(tx);
                    }
                    vec![]
                }
                None => vec![not_found(session)],
            }
        }

        Op::QuestionResponse {
            session,
            request_id,
            answer,
        } => {
            let Ok(mut pending) = state.pending_questions.lock() else {
                return vec![];
            };
            let Some((owner, prompt, _)) = pending.get(&request_id) else {
                return vec![Event::Error {
                    session,
                    message: "question is no longer pending".into(),
                    fatal: false,
                }];
            };
            if *owner != session {
                return vec![Event::Error {
                    session,
                    message: "question belongs to another session".into(),
                    fatal: false,
                }];
            }
            if let Err(message) = crate::question::validate_answer(prompt, &answer) {
                return vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }];
            }
            if let Some((_, _, respond)) = pending.remove(&request_id) {
                let _ = respond.send(answer);
            }
            vec![]
        }
        Op::SetYolo { session, enabled } => {
            let sessions = state.sessions.lock().await;
            let Some(handle) = sessions.get(&session) else {
                return vec![not_found(session)];
            };
            if let Ok(mut pending) = state.pending_approvals.lock() {
                handle.permissions.set_yolo(enabled);
                if enabled {
                    let ids: Vec<_> = pending
                        .iter()
                        .filter_map(|(id, (owner, _))| (*owner == session).then_some(*id))
                        .collect();
                    for id in ids {
                        if let Some((_, respond)) = pending.remove(&id) {
                            let _ = respond.send(ApprovalDecision::AllowOnce);
                        }
                    }
                }
            }
            let event = Event::YoloSet {
                session,
                enabled: handle.permissions.is_yolo(),
            };
            for subscriber in &handle.subscribers.list() {
                let _ = subscriber.send(event.clone());
            }
            vec![]
        }
        Op::SetSwarm {
            session,
            root_limit,
            max_concurrent,
            max_total,
            max_depth,
        } => {
            let swarm = {
                let sessions = state.sessions.lock().await;
                match sessions.get(&session) {
                    Some(h) => Arc::clone(&h.swarm),
                    None => return vec![not_found(session)],
                }
            };
            let (limits, root_limit) = match swarm.lock() {
                Ok(mut swarm) => {
                    let mut limits = swarm.limits();
                    if let Some(n) = max_concurrent {
                        limits.max_concurrent = (n as usize).max(1);
                    }
                    if let Some(t) = max_total {
                        limits.max_total = (t as usize).max(1);
                    }
                    if let Some(d) = max_depth {
                        limits.max_depth = d;
                    }
                    if let Some(n) = root_limit {
                        swarm.set_root_limit(n as usize);
                    }
                    (swarm.set_limits(limits), swarm.root_limit())
                }
                // 锁中毒：说实话（回一条错误），不编一个数
                Err(_) => {
                    return vec![Event::Error {
                        session,
                        message: "subagent quota could not be updated".into(),
                        fatal: false,
                    }];
                }
            };
            vec![Event::SwarmLimits {
                session,
                root_limit: root_limit as u32,
                max_concurrent: limits.max_concurrent as u32,
                max_total: limits.max_total as u32,
                max_depth: limits.max_depth,
            }]
        }
        Op::SetAutoCompact { session, limit } => {
            // 与 `Op::SetEffort` 同一套：锁空闲就当场改，被一整轮占着就停到下一轮
            // 开头。答案要回后端真正生效的那一档，而不是把请求原样回声。
            {
                let mut sessions = state.sessions.lock().await;
                match sessions.get_mut(&session) {
                    Some(h) => match h.agent.try_lock() {
                        Ok(mut agent) => agent.set_auto_compact(limit),
                        Err(_) => h.pending_auto_compact = Some(limit),
                    },
                    None => return vec![not_found(session)],
                }
            }
            vec![Event::AutoCompactSet { session, limit }]
        }
        Op::SetEffort { session, level } => {
            let Some(effort) = modu_core::Effort::parse(&level) else {
                return vec![Event::Error {
                    session,
                    message: format!("unknown effort level {level:?}"),
                    fatal: false,
                }];
            };
            {
                let mut sessions = state.sessions.lock().await;
                match sessions.get_mut(&session) {
                    Some(h) => match h.agent.try_lock() {
                        Ok(mut agent) => agent.set_effort(effort),
                        Err(_) => h.pending_effort = Some(effort),
                    },
                    None => return vec![not_found(session)],
                }
            }
            // What this backend will really do with the level. Computed from
            // the server's own config — the same one sessions are built from —
            // so the answer is the truth for this endpoint rather than a guess
            // the client made.
            let mapping = {
                let sessions = state.sessions.lock().await;
                let Some(handle) = sessions.get(&session) else {
                    return vec![not_found(session)];
                };
                modu_core::EffortMapping::of(&handle.base_url)
            };
            vec![Event::EffortSet {
                session,
                requested: level,
                ladder: modu_core::Effort::ALL
                    .iter()
                    .map(|e| mapping.apply(*e).as_str().to_string())
                    .collect(),
            }]
        }
        Op::ResumeGoal { session } => {
            let (agent, pending, pending_compact, task_slot, running) = {
                let mut sessions = state.sessions.lock().await;
                match sessions.get_mut(&session) {
                    Some(h) => (
                        Arc::clone(&h.agent),
                        h.pending_effort.take(),
                        h.pending_auto_compact.take(),
                        h.task.clone(),
                        h.running.clone(),
                    ),
                    None => return vec![not_found(session)],
                }
            };
            let mut task_slot = task_slot.lock().await;
            if running.load(Ordering::SeqCst) {
                return vec![Event::Error {
                    session,
                    message: "session is already running".into(),
                    fatal: false,
                }];
            }
            {
                let mut reg = state.registry.lock().await;
                if let Err(e) = reg.set_phase(session, SessionPhase::Thinking) {
                    return vec![Event::Error {
                        session,
                        message: e.to_string(),
                        fatal: false,
                    }];
                }
            }
            let subscribers = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session)
                    .map(|h| h.subscribers.list())
                    .unwrap_or_default()
            };
            let progress_subscribers = subscribers.clone();
            let turn_state = Arc::clone(state);
            refresh_steering(state, session, &agent).await;
            running.store(true, Ordering::SeqCst);
            *task_slot = Some(tokio::spawn(async move {
                let mut agent = agent.lock().await;
                if let Some(e) = pending {
                    agent.set_effort(e);
                }
                if let Some(limit) = pending_compact {
                    agent.set_auto_compact(limit);
                }
                let activity_subscribers = subscribers.clone();
                agent.set_progress_reporter(Arc::new(move |text| {
                    for subscriber in &progress_subscribers {
                        let _ = subscriber.send(Event::Delta {
                            session,
                            text: text.into(),
                        });
                    }
                }));
                agent.set_activity_reporter(Arc::new(move |state| {
                    for subscriber in &activity_subscribers {
                        let _ = subscriber.send(Event::ActivityState { session, state });
                    }
                }));
                agent.set_tool_reporter(tool_events(session, subscribers.clone()));
                agent.set_subagent_reporter(subagent_events(session, subscribers.clone()));
                agent.set_failover_reporter(failover_events(session, subscribers.clone()));
                let pending_goal = agent.pending_goal();
                let outcome = {
                    // 闭包拿走自己那一份，下面还要用外层这份报"接着跑的是哪个目标"
                    let notify = subscribers.clone();
                    let mut on_text = move |chunk: &str| {
                        for subscriber in &notify {
                            let _ = subscriber.send(Event::Delta {
                                session,
                                text: chunk.into(),
                            });
                        }
                    };
                    if let Some(objective) = &pending_goal {
                        for subscriber in &subscribers {
                            let _ = subscriber.send(Event::ActivityState {
                                session,
                                state: modu_protocol::ActivityState::Planning,
                            });
                        }
                        for subscriber in &subscribers {
                            let _ = subscriber.send(Event::GoalState {
                                session,
                                objective: Some(objective.clone()),
                            });
                        }
                    }
                    let out = agent.resume_goal(&mut on_text).await;
                    if out.as_ref().is_ok_and(|o| o.is_none()) {
                        on_text("[no goal to resume — nothing was left unfinished]\n");
                    }
                    out
                };
                let pending_clear = {
                    let mut sessions = turn_state.sessions.lock().await;
                    sessions
                        .get_mut(&session)
                        .and_then(|h| h.pending_plan_clear.take())
                };
                if let Some(completed_only) = pending_clear {
                    if completed_only {
                        agent.prune_completed_plan();
                    } else {
                        agent.clear_plan();
                    }
                }
                let final_events: Vec<Event> = match outcome {
                    Ok(Some(o)) => vec![
                        Event::GoalState {
                            session,
                            objective: None,
                        },
                        context_usage(session, &agent),
                        Event::TurnComplete {
                            session,
                            usage: UsageView {
                                prompt_tokens: o.input_tokens,
                                completion_tokens: o.output_tokens,
                                model_ms: o.model_ms,
                                cache_read_tokens: o.cache_read_tokens,
                                cache_write_tokens: o.cache_write_tokens,
                            },
                        },
                    ],
                    Ok(None) => vec![
                        Event::GoalState {
                            session,
                            objective: None,
                        },
                        Event::TurnComplete {
                            session,
                            usage: UsageView::default(),
                        },
                    ],
                    Err(e) => vec![
                        Event::GoalState {
                            session,
                            objective: None,
                        },
                        Event::TurnFailed {
                            session,
                            message: e.to_string(),
                        },
                    ],
                };
                {
                    let mut reg = turn_state.registry.lock().await;
                    let _ = reg.set_phase(session, SessionPhase::Idle);
                }
                running.store(false, Ordering::SeqCst);
                let subscribers = {
                    let sessions = turn_state.sessions.lock().await;
                    sessions
                        .get(&session)
                        .map(|h| h.subscribers.list())
                        .unwrap_or_default()
                };
                for event in final_events {
                    for subscriber in &subscribers {
                        let _ = subscriber.send(event.clone());
                    }
                }
            }));
            Vec::new()
        }
        Op::RunGoal {
            session,
            objective,
            research,
        } => {
            let (agent, pending, pending_compact, task_slot, running) = {
                let mut sessions = state.sessions.lock().await;
                match sessions.get_mut(&session) {
                    Some(h) => (
                        Arc::clone(&h.agent),
                        h.pending_effort.take(),
                        h.pending_auto_compact.take(),
                        h.task.clone(),
                        h.running.clone(),
                    ),
                    None => return vec![not_found(session)],
                }
            };
            let mut task_slot = task_slot.lock().await;
            if running.load(Ordering::SeqCst) {
                return vec![Event::Error {
                    session,
                    message: "session is already running".into(),
                    fatal: false,
                }];
            }
            {
                let mut reg = state.registry.lock().await;
                if let Err(e) = reg.set_phase(session, SessionPhase::Thinking) {
                    return vec![Event::Error {
                        session,
                        message: e.to_string(),
                        fatal: false,
                    }];
                }
            }
            let subscribers = {
                let sessions = state.sessions.lock().await;
                sessions
                    .get(&session)
                    .map(|h| h.subscribers.list())
                    .unwrap_or_default()
            };
            let progress_subscribers = subscribers.clone();
            let turn_state = Arc::clone(state);
            refresh_steering(state, session, &agent).await;
            running.store(true, Ordering::SeqCst);
            // 开始就报一次：标记要立刻出现，不能等第一轮跑完；新目标同时清掉旧任务计划
            let started = vec![
                Event::ActivityState {
                    session,
                    state: modu_protocol::ActivityState::Planning,
                },
                Event::PlanState {
                    session,
                    items: Vec::new(),
                },
                Event::GoalState {
                    session,
                    objective: Some(objective.clone()),
                },
            ];
            *task_slot = Some(tokio::spawn(async move {
                let mut agent = agent.lock().await;
                if let Some(e) = pending {
                    agent.set_effort(e);
                }
                if let Some(limit) = pending_compact {
                    agent.set_auto_compact(limit);
                }
                let activity_subscribers = subscribers.clone();
                agent.set_progress_reporter(Arc::new(move |text| {
                    for subscriber in &progress_subscribers {
                        let _ = subscriber.send(Event::Delta {
                            session,
                            text: text.into(),
                        });
                    }
                }));
                agent.set_activity_reporter(Arc::new(move |state| {
                    for subscriber in &activity_subscribers {
                        let _ = subscriber.send(Event::ActivityState { session, state });
                    }
                }));
                agent.set_tool_reporter(tool_events(session, subscribers.clone()));
                agent.set_subagent_reporter(subagent_events(session, subscribers.clone()));
                agent.set_failover_reporter(failover_events(session, subscribers.clone()));
                let outcome = {
                    let subscribers = subscribers.clone();
                    let mut on_text = move |chunk: &str| {
                        for subscriber in &subscribers {
                            let _ = subscriber.send(Event::Delta {
                                session,
                                text: chunk.into(),
                            });
                        }
                    };
                    if research {
                        agent.run_research(&objective, &mut on_text).await
                    } else {
                        agent.run_goal(&objective, &mut on_text).await
                    }
                };
                let pending_clear = {
                    let mut sessions = turn_state.sessions.lock().await;
                    sessions
                        .get_mut(&session)
                        .and_then(|h| h.pending_plan_clear.take())
                };
                if let Some(completed_only) = pending_clear {
                    if completed_only {
                        agent.prune_completed_plan();
                    } else {
                        agent.clear_plan();
                    }
                }
                let final_events: Vec<Event> = match outcome {
                    Ok(o) => vec![
                        Event::GoalState {
                            session,
                            objective: None,
                        },
                        context_usage(session, &agent),
                        // 整个循环算**一个**回合的用量：前端记一次账。
                        Event::TurnComplete {
                            session,
                            usage: UsageView {
                                prompt_tokens: o.input_tokens,
                                completion_tokens: o.output_tokens,
                                model_ms: o.model_ms,
                                cache_read_tokens: o.cache_read_tokens,
                                cache_write_tokens: o.cache_write_tokens,
                            },
                        },
                    ],
                    Err(e) => vec![
                        Event::GoalState {
                            session,
                            objective: None,
                        },
                        Event::TurnFailed {
                            session,
                            message: e.to_string(),
                        },
                    ],
                };
                {
                    let mut reg = turn_state.registry.lock().await;
                    let _ = reg.set_phase(session, SessionPhase::Idle);
                }
                running.store(false, Ordering::SeqCst);
                let subscribers = {
                    let sessions = turn_state.sessions.lock().await;
                    sessions
                        .get(&session)
                        .map(|h| h.subscribers.list())
                        .unwrap_or_default()
                };
                for event in final_events {
                    for subscriber in &subscribers {
                        let _ = subscriber.send(event.clone());
                    }
                }
            }));
            started
        }
        Op::SendMessage { session, text } => {
            start_turn(state, session, text, Deliver::Message).await
        }

        // 插队：把正在跑的那一轮**换掉**，而不是等它跑完。
        //
        // 与 `Interrupt` 前半段同路（停任务、收回额度、清掉挂着的审批与提问），
        // 后半段与 `SendMessage` 同路（起新的一轮）。两段都不抄第二份：抄一份的
        // 代价是"打断"和"接着跑"两条路径慢慢长出各自的毛病。
        //
        // 落下的 `Interrupted` 事件要发：客户端得知道刚才那一轮**结束**了，
        // 本地的回合块才会收口、子代理才会停。它之后紧接着的就是新一轮的 delta。
        Op::Interject { session, text } => {
            let (agent, task, subscribers, running, steering) = {
                let sessions = state.sessions.lock().await;
                let Some(handle) = sessions.get(&session) else {
                    return vec![not_found(session)];
                };
                (
                    handle.agent.clone(),
                    handle.task.clone(),
                    handle.subscribers.list(),
                    handle.running.clone(),
                    handle.steering.clone(),
                )
            };
            if running.load(Ordering::SeqCst)
                && let Some(handle) = steering
            {
                match handle.steer(&text).await {
                    Ok(modu_provider::SteerResult::Accepted { .. }) => {
                        return vec![Event::InterjectionContinuing {
                            session,
                            message: None,
                        }];
                    }
                    Ok(modu_provider::SteerResult::Retained) => {
                        return vec![Event::InterjectionContinuing {
                            session,
                            message: Some("The update was retained by local recovery; no fallback request was sent.".into()),
                        }];
                    }
                    Ok(
                        modu_provider::SteerResult::Unavailable
                        | modu_provider::SteerResult::Rejected { .. },
                    ) => {}
                    Err(error) => {
                        return vec![Event::InterjectionContinuing {
                            session,
                            message: Some(format!(
                                "Could not confirm whether the running model accepted the update. The current task continues; the update was not resent: {error}"
                            )),
                        }];
                    }
                }
            }
            {
                let mut task = task.lock().await;
                if let Some(task) = task.take() {
                    task.abort();
                    let _ = task.await;
                }
            }
            running.store(false, Ordering::SeqCst);
            if let Ok(mut pending) = state.pending_questions.lock() {
                pending.retain(|_, (owner, _, _)| *owner != session);
            }
            if let Ok(mut pending) = state.pending_approvals.lock() {
                pending.retain(|_, (owner, _)| *owner != session);
            }
            let interrupted_goal = {
                let mut agent = agent.lock().await;
                match settlement_result(agent.interrupt_for_interjection().await) {
                    Ok(goal) => goal,
                    Err(message) => {
                        let _ = state
                            .registry
                            .lock()
                            .await
                            .set_phase(session, SessionPhase::Idle);
                        return vec![Event::Error {
                            session,
                            message,
                            fatal: false,
                        }];
                    }
                }
            };
            for subscriber in &subscribers {
                let _ = subscriber.send(Event::Interrupted { session });
            }
            start_turn(
                state,
                session,
                text,
                Deliver::Interjection(interrupted_goal),
            )
            .await
        }

        Op::ApprovalResponse {
            session,
            request_id,
            decision,
        } => {
            let tx = state.pending_approvals.lock().ok().and_then(|mut p| {
                if p.get(&request_id)
                    .is_some_and(|(owner, _)| *owner == session)
                {
                    p.remove(&request_id).map(|(_, sender)| sender)
                } else {
                    None
                }
            });
            match tx {
                Some(tx) => {
                    let _ = tx.send(match decision {
                        ApprovalChoice::Once => ApprovalDecision::AllowOnce,
                        ApprovalChoice::Always => ApprovalDecision::AllowAlways,
                        ApprovalChoice::Deny => ApprovalDecision::Deny,
                    });
                    vec![]
                }
                // After timeout the session already denied on its own; answering again is a no-op
                None => vec![Event::Error {
                    session,
                    message: "this approval request is no longer valid (it may have timed out)"
                        .into(),
                    fatal: false,
                }],
            }
        }

        Op::Interrupt { session } | Op::ResetSession { session, .. } => {
            let (agent, task, subscribers, running) = {
                let sessions = state.sessions.lock().await;
                let Some(handle) = sessions.get(&session) else {
                    return vec![not_found(session)];
                };
                (
                    handle.agent.clone(),
                    handle.task.clone(),
                    handle.subscribers.list(),
                    handle.running.clone(),
                )
            };
            let mut task = task.lock().await;
            if let Some(task) = task.take() {
                task.abort();
                let _ = task.await;
            }
            running.store(false, Ordering::SeqCst);
            if let Ok(mut pending) = state.pending_questions.lock() {
                pending.retain(|_, (owner, _, _)| *owner != session);
            }
            if let Ok(mut pending) = state.pending_approvals.lock() {
                pending.retain(|_, (owner, _)| *owner != session);
            }
            let mut agent = agent.lock().await;
            // Read before settling: settling clears it. A goal cancelled here keeps its
            // checkpoint, and the user should be told so instead of seeing a bare stop.
            let cancelled_goal = matches!(op, Op::Interrupt { .. })
                .then(|| agent.active_goal().map(str::to_owned))
                .flatten();
            // Esc stops the turn in front of the user; background agents an
            // earlier turn handed off keep running. A reset stops everything.
            let settled = if matches!(op, Op::Interrupt { .. }) {
                agent.interrupt_keeping_background().await
            } else {
                agent.interrupt_and_settle().await
            };
            if let Err(message) = settlement_result(settled) {
                let _ = state
                    .registry
                    .lock()
                    .await
                    .set_phase(session, SessionPhase::Idle);
                return vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }];
            }
            let event = if let Op::ResetSession { model, .. } = op {
                if !model.is_empty() && model != agent.config().model {
                    let mut config = agent.config().clone();
                    config.model = model;
                    if let Err(error) = agent.apply_endpoint(config) {
                        let _ = state
                            .registry
                            .lock()
                            .await
                            .set_phase(session, SessionPhase::Idle);
                        return vec![Event::Error {
                            session,
                            message: error.to_string(),
                            fatal: false,
                        }];
                    }
                }
                if let Some(handle) = state.sessions.lock().await.get_mut(&session) {
                    handle.model_config = agent.config().clone();
                }
                if let Err(message) = agent.reset_session() {
                    let _ = state
                        .registry
                        .lock()
                        .await
                        .set_phase(session, SessionPhase::Idle);
                    return vec![Event::Error {
                        session,
                        message,
                        fatal: false,
                    }];
                }
                Event::SessionReset { session }
            } else {
                if cancelled_goal.is_some() {
                    let notice = format!(
                        "\n[Goal stopped: {} — interrupted by the user; checkpoint kept, `/goal resume` continues]\n",
                        modu_core::StopKind::Cancelled.as_str()
                    );
                    for subscriber in &subscribers {
                        let _ = subscriber.send(Event::Delta {
                            session,
                            text: notice.clone(),
                        });
                        let _ = subscriber.send(Event::GoalState {
                            session,
                            objective: None,
                        });
                    }
                }
                Event::Interrupted { session }
            };
            let _ = state
                .registry
                .lock()
                .await
                .set_phase(session, SessionPhase::Idle);
            for subscriber in &subscribers {
                let _ = subscriber.send(event.clone());
                if matches!(event, Event::SessionReset { .. })
                    && let Some(id) = agent.persistent_session_id()
                {
                    let _ = subscriber.send(Event::SessionIdentity {
                        session,
                        id: id.to_owned(),
                    });
                }
            }
            vec![]
        }

        Op::GetHistoryPage { session, from, len } => {
            let sessions = state.sessions.lock().await;
            let Some(handle) = sessions.get(&session) else {
                return vec![not_found(session)];
            };
            let busy = || {
                vec![Event::Error {
                    session,
                    message: "history unavailable while session is busy; retry after completion"
                        .into(),
                    fatal: false,
                }]
            };
            if handle.running.load(Ordering::SeqCst) {
                return busy();
            }
            let Ok(agent) = handle.agent.try_lock() else {
                return busy();
            };
            let total = agent.session().turns().count();
            vec![history_page::page(
                session,
                from,
                len,
                total,
                agent.session().turns(),
            )]
        }

        Op::GetWindow { session, from, .. } => {
            let sessions = state.sessions.lock().await;
            match sessions.get(&session) {
                Some(h) => {
                    // Do not block while the agent is held by the session task:
                    // fall back to the lock-free transcript snapshot instead of
                    // returning an empty window that wipes a reconnecting client.
                    let Ok(agent) = h.agent.try_lock() else {
                        let cached = h
                            .transcript_cache
                            .lock()
                            .ok()
                            .map(|v| v.iter().skip(from).cloned().collect())
                            .unwrap_or_default();
                        return vec![Event::Window {
                            session,
                            from,
                            turns: cached,
                        }];
                    };
                    let all: Vec<modu_protocol::TurnView> = agent
                        .session()
                        .turns()
                        .filter(|t| !is_internal_todo_review_turn(t))
                        .map(history_page::view)
                        .collect();
                    if let Ok(mut cache) = h.transcript_cache.lock() {
                        *cache = all.clone();
                    }
                    let turns = all.into_iter().skip(from).collect();
                    vec![Event::Window {
                        session,
                        from,
                        turns,
                    }]
                }
                None => vec![not_found(session)],
            }
        }

        Op::CloseSession { session } => {
            let removed = {
                let sessions = state.sessions.lock().await;
                sessions.get(&session).map(|handle| {
                    (
                        handle.agent.clone(),
                        handle.task.clone(),
                        handle.running.clone(),
                    )
                })
            };
            let Some((agent, task_slot, running)) = removed else {
                return vec![not_found(session)];
            };
            if let Some(task) = task_slot.lock().await.take() {
                task.abort();
                let _ = task.await;
            }
            running.store(false, Ordering::SeqCst);
            let mut agent = agent.lock().await;
            if let Err(message) = settlement_result(agent.interrupt_and_settle().await) {
                let _ = state
                    .registry
                    .lock()
                    .await
                    .set_phase(session, SessionPhase::Idle);
                return vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }];
            }
            state.sessions.lock().await.remove(&session);
            if let Ok(mut pending) = state.pending_questions.lock() {
                pending.retain(|_, (owner, _, _)| *owner != session);
            }
            if let Ok(mut pending) = state.pending_approvals.lock() {
                pending.retain(|_, (owner, _)| *owner != session);
            }
            // Free the id for reuse — otherwise the slot table grows without bound
            // with historical sessions
            let mut reg = state.registry.lock().await;
            let _ = reg.close(session);
            vec![]
        }
    }
}

fn not_found(session: SessionId) -> Event {
    Event::Error {
        session,
        message: format!("session {session} does not exist"),
        fatal: false,
    }
}

/// Reviewer and automatic-repair turns remain in the backend audit trail, but they are not
/// user messages and must not reappear as `you` rows after a reconnect.
/// Turns the harness wrote on its own behalf: TODO review gates, the goal
/// loop's execution nudges, review instructions and rotation seeds. They stay
/// in the backend history (the model needs them) but are not the user's words,
/// so replay must not show them as `›` rows.
fn is_internal_todo_review_turn(turn: &modu_core::Turn) -> bool {
    turn.blocks().iter().any(|block| match block {
        modu_core::Block::Text(text) => {
            text.starts_with(modu_core::TODO_REVIEW_INTERNAL_PREFIX)
                || text.starts_with(modu_core::GOAL_INTERNAL_PREFIX)
                || text.starts_with(modu_core::AUTO_CONTINUE_INTERNAL_PREFIX)
        }
        _ => false,
    })
}

/// 换模型的两条路：存一个新的档，或者用已经存着的那个。
///
/// 差别只有一句（要不要先写盘），而"取锁的顺序、拒绝的时机、回报什么"一字不差——
/// 抄第二份就会慢慢长出各自的毛病。
enum Move<'a> {
    Save(&'a modu_protocol::ModelProfileView),
    Use(&'a str),
}

/// 删除期间串行化档案写入，并锁住全部活会话，避免删除其他会话正在使用的档案。
async fn delete_model(
    state: &Arc<State>,
    session: SessionId,
    name: &str,
) -> Result<String, String> {
    let _writing = state.models_write.lock().await;
    let sessions = state.sessions.lock().await;
    if !sessions.contains_key(&session) {
        return Err(format!("session {session} not found"));
    }
    let mut guards = Vec::new();
    for handle in sessions.values() {
        if handle.running.load(Ordering::SeqCst) {
            return Err("a session is busy — stop it before deleting models".into());
        }
        guards.push(
            handle
                .agent
                .try_lock()
                .map_err(|_| "a session is busy — wait before deleting models".to_string())?,
        );
    }
    let configs: Vec<_> = guards.iter().map(|agent| agent.config()).collect();
    let mut store = crate::ModelStore::open(&state.models_path);
    crate::models::delete_saved(&mut store, &configs, name)
}

/// [`Op::SaveModel`] / [`Op::UseModel`] 的共同实现。
///
/// 返回 `None` = 这个会话不存在（调用方回 `not_found`）。返回的事件走 `dispatch` 的
/// 返回值（发给提问的那条连接），不广播——与 `Op::SetSwarm`、`Op::SetEffort` 一致：
/// 这是对一条请求的回答。广播会让订阅者收到两遍，转录里那一行就会出现两次。
async fn switch_model(
    state: &Arc<State>,
    session: SessionId,
    what: Move<'_>,
) -> Option<Vec<Event>> {
    let (agent, running) = {
        let sessions = state.sessions.lock().await;
        match sessions.get(&session) {
            Some(h) => (Arc::clone(&h.agent), h.running.load(Ordering::SeqCst)),
            None => return None,
        }
    };
    // 与 `RestoreFile` 同一条规矩：端点是**每轮**才去取的，跑着的时候换等于在同一个回合
    // 中间换供应商。而 `dispatch` 跑在连接读循环上，这里无条件 `lock().await` 会把这条连接
    // 后面所有 op 一起卡住——先问 `running`，再取锁。
    if running {
        return Some(vec![Event::Error {
            session,
            message: "this turn is still running — stop it before changing models".into(),
            fatal: false,
        }]);
    }
    // 读-改-写串起来：两个会话同时存两个档，会各自读到同一份旧内容、各自写回去，
    // 后写的那次把先写的那个档抹掉。
    let _writing = state.models_write.lock().await;
    let (row, model_config, window, used_tokens, failover) = {
        let mut store = crate::ModelStore::open(&state.models_path);
        let Ok(mut agent) = agent.try_lock() else {
            return Some(vec![Event::Error {
                session,
                message: modu_protocol::MODEL_CHANGE_BUSY_MESSAGE.into(),
                fatal: false,
            }]);
        };
        let applied = match &what {
            Move::Save(profile) => crate::models::save_and_use(&mut store, &mut agent, profile),
            Move::Use(name) => state.model_catalog.use_model(&mut store, &mut agent, name),
        };
        match applied {
            Ok(row) => (
                row,
                agent.config().clone(),
                agent.config().context_window,
                agent.session().used_tokens(),
                agent.failover_router_arc(),
            ),
            Err(message) => {
                return Some(vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }]);
            }
        }
    };
    // `/effort` 的刻度是**按端点**定的（DeepSeek 把 xhigh 折成 high），会话句柄里缓存的
    // 那份 base_url 要跟着换，否则换到别的家之后刻度还是旧的那套。
    {
        let mut sessions = state.sessions.lock().await;
        if let Some(handle) = sessions.get_mut(&session) {
            handle.base_url = model_config.base_url.clone();
            handle.model_config = model_config;
            handle.failover = failover.clone();
        }
    }
    let store = crate::ModelStore::open(&state.models_path);
    let mut events = vec![
        Event::ModelInUse { session, row },
        // 窗口跟着档走：水线不能等到下一轮才开始说新窗口。
        Event::ContextUsage {
            session,
            used_tokens,
            window,
        },
    ];
    if !store.groups().is_empty() {
        events.push(Event::ModelGroupsListed {
            session,
            groups: crate::models::groups_for(&store, failover.as_deref()),
        });
    }
    Some(events)
}

async fn save_model_group(
    state: &Arc<State>,
    session: SessionId,
    view: &modu_protocol::ModelGroupView,
    activate: bool,
) -> Option<Vec<Event>> {
    let (agent, running) = {
        let sessions = state.sessions.lock().await;
        match sessions.get(&session) {
            Some(h) => (Arc::clone(&h.agent), h.running.load(Ordering::SeqCst)),
            None => return None,
        }
    };
    if activate && running {
        return Some(vec![Event::Error {
            session,
            message: "this turn is still running — stop it before switching subscription pools"
                .into(),
            fatal: false,
        }]);
    }
    let group = match crate::models::ModelGroup::from_view(view) {
        Ok(g) => g,
        Err(message) => {
            return Some(vec![Event::Error {
                session,
                message,
                fatal: false,
            }]);
        }
    };
    let _writing = state.models_write.lock().await;
    let mut store = crate::ModelStore::open(&state.models_path);
    let Ok(mut agent) = agent.try_lock() else {
        return Some(vec![Event::Error {
            session,
            message: modu_protocol::MODEL_CHANGE_BUSY_MESSAGE.into(),
            fatal: false,
        }]);
    };
    let (saved_view, maybe_row) =
        match crate::models::save_group(&mut store, &mut agent, group, activate) {
            Ok(res) => res,
            Err(message) => {
                return Some(vec![Event::Error {
                    session,
                    message,
                    fatal: false,
                }]);
            }
        };
    let model_config = agent.config().clone();
    let window = model_config.context_window;
    let used_tokens = agent.session().used_tokens();
    let failover = agent.failover_router_arc();
    drop(agent);
    if activate {
        if let Some(ref router) = failover
            && let Ok(mut shared) = state.shared_failovers.lock()
        {
            shared.insert(router.group_name().to_string(), Arc::clone(router));
        }
        let mut sessions = state.sessions.lock().await;
        if let Some(handle) = sessions.get_mut(&session) {
            handle.base_url = model_config.base_url.clone();
            handle.model_config = model_config;
            handle.failover = failover.clone();
        }
    } else if let Ok(mut shared) = state.shared_failovers.lock() {
        // Invalidate cached router when a pool definition is edited.
        shared.remove(&saved_view.name);
    }
    let mut events = vec![
        Event::ModelGroupSaved {
            session,
            group: saved_view,
        },
        Event::ModelGroupsListed {
            session,
            groups: crate::models::groups_for(&store, failover.as_deref()),
        },
    ];
    if let Some(row) = maybe_row {
        events.push(Event::ModelInUse { session, row });
        events.push(Event::ContextUsage {
            session,
            used_tokens,
            window,
        });
    }
    Some(events)
}

async fn use_model_group(state: &Arc<State>, session: SessionId, name: &str) -> Option<Vec<Event>> {
    let (agent, running) = {
        let sessions = state.sessions.lock().await;
        match sessions.get(&session) {
            Some(h) => (Arc::clone(&h.agent), h.running.load(Ordering::SeqCst)),
            None => return None,
        }
    };
    if running {
        return Some(vec![Event::Error {
            session,
            message: "this turn is still running — stop it before changing subscription pools"
                .into(),
            fatal: false,
        }]);
    }
    let _writing = state.models_write.lock().await;
    let mut store = crate::ModelStore::open(&state.models_path);
    let Ok(mut agent) = agent.try_lock() else {
        return Some(vec![Event::Error {
            session,
            message: modu_protocol::MODEL_CHANGE_BUSY_MESSAGE.into(),
            fatal: false,
        }]);
    };
    let existing_shared = state
        .shared_failovers
        .lock()
        .ok()
        .and_then(|map| map.get(name.trim()).cloned());
    let (row, shared_router) = match crate::models::use_group_with_shared_router(
        &mut store,
        &mut agent,
        name,
        existing_shared,
    ) {
        Ok(res) => res,
        Err(message) => {
            return Some(vec![Event::Error {
                session,
                message,
                fatal: false,
            }]);
        }
    };
    if let Ok(mut map) = state.shared_failovers.lock() {
        map.insert(
            shared_router.group_name().to_string(),
            Arc::clone(&shared_router),
        );
    }
    let model_config = agent.config().clone();
    let window = model_config.context_window;
    let used_tokens = agent.session().used_tokens();
    let failover = agent.failover_router_arc();
    drop(agent);
    {
        let mut sessions = state.sessions.lock().await;
        if let Some(handle) = sessions.get_mut(&session) {
            handle.base_url = model_config.base_url.clone();
            handle.model_config = model_config;
            handle.failover = failover.clone();
        }
    }
    Some(vec![
        Event::ModelInUse { session, row },
        Event::ContextUsage {
            session,
            used_tokens,
            window,
        },
        Event::ModelGroupsListed {
            session,
            groups: crate::models::groups_for(&store, failover.as_deref()),
        },
    ])
}

async fn delete_model_group(
    state: &Arc<State>,
    _session: SessionId,
    name: &str,
) -> Result<String, String> {
    let _writing = state.models_write.lock().await;
    let active_names: Vec<Option<String>> = {
        let sessions = state.sessions.lock().await;
        sessions
            .values()
            .map(|h| h.failover.as_ref().map(|r| r.group_name().to_string()))
            .collect()
    };
    let active_refs: Vec<Option<&str>> = active_names.iter().map(|s| s.as_deref()).collect();
    let mut store = crate::ModelStore::open(&state.models_path);
    crate::models::delete_saved_group(&mut store, &active_refs, name)
}

async fn rotate_model_group(
    state: &Arc<State>,
    session: SessionId,
    reset_cooldowns: bool,
) -> Option<Vec<Event>> {
    let (agent, running, failover_opt) = {
        let sessions = state.sessions.lock().await;
        match sessions.get(&session) {
            Some(h) => (
                Arc::clone(&h.agent),
                h.running.load(Ordering::SeqCst),
                h.failover.clone(),
            ),
            None => return None,
        }
    };
    // Clearing cooldowns or manually rotating the shared router works even mid-turn!
    if running {
        let Some(router) = failover_opt else {
            return Some(vec![Event::Error {
                session,
                message: "no subscription pool is active — use `/pool use <name>` first".into(),
                fatal: false,
            }]);
        };
        if reset_cooldowns {
            router.reset_cooldowns();
        } else if router.manual_rotate().is_none() {
            return Some(vec![Event::Error {
                session,
                message: format!("pool `{}` has only one ready route", router.group_name()),
                fatal: false,
            }]);
        }
        let store = crate::ModelStore::open(&state.models_path);
        return Some(vec![Event::ModelGroupsListed {
            session,
            groups: crate::models::groups_for(&store, Some(router.as_ref())),
        }]);
    }
    let Ok(mut agent) = agent.try_lock() else {
        return Some(vec![Event::Error {
            session,
            message: modu_protocol::MODEL_CHANGE_BUSY_MESSAGE.into(),
            fatal: false,
        }]);
    };
    let (group_name, route) = match agent.rotate_failover_group(reset_cooldowns) {
        Ok(res) => res,
        Err(message) => {
            return Some(vec![Event::Error {
                session,
                message,
                fatal: false,
            }]);
        }
    };
    let model_config = agent.config().clone();
    let window = model_config.context_window;
    let used_tokens = agent.session().used_tokens();
    let failover = agent.failover_router_arc();
    drop(agent);
    {
        let mut sessions = state.sessions.lock().await;
        if let Some(handle) = sessions.get_mut(&session) {
            handle.base_url = model_config.base_url.clone();
            handle.model_config = model_config;
        }
    }
    let store = crate::ModelStore::open(&state.models_path);
    let row = modu_protocol::ModelRowView {
        name: format!("{group_name} → {}", route.label),
        base_url: route.profile.base_url.trim_end_matches('/').to_string(),
        model: route.profile.model.clone(),
        protocol: route.profile.protocol().as_str().to_string(),
        context_window: route.profile.context_window,
        auth_mode: route.profile.auth_mode().as_str().to_string(),
        ready: route.profile.is_ready(),
        saved: true,
        active: true,
    };
    Some(vec![
        Event::ModelInUse { session, row },
        Event::ContextUsage {
            session,
            used_tokens,
            window,
        },
        Event::ModelGroupsListed {
            session,
            groups: crate::models::groups_for(&store, failover.as_deref()),
        },
    ])
}

#[cfg(test)]
mod tests;
