//! Message model and frame codec between the server and its clients.
//!
//! # Why this boundary exists
//!
//! The modu owns all session state; clients only subscribe to the events they
//! care about. That split buys three things:
//! 1. **A TUI crash does not drop the session** — the client is a consumer; reconnect and continue
//! 2. **Many frontends share one state** — TUI / REPL / SDK / ACP are all clients on the same wire
//! 3. **UI is decoupled from the core** — core does not need to know a terminal exists
//!
//! The message model is an asynchronous submission/event queue: the client submits
//! [`Op`], the server replies with a stream of [`Event`].

use serde::{Deserialize, Serialize};

pub mod frame;

pub use frame::{
    FrameError, FrameKind, HEADER_BYTES, MAX_FRAME_BYTES, decode_frame, encode_frame, read_frame,
    read_frame_async, write_frame, write_frame_async,
};

/// Re-exported so wire users reach the effort ladder through this crate.
///
/// It travels as a **name**, not as an encoded enum: `modu-core` has no serde
/// by design (its manifest has an empty `[dependencies]`), and the orphan rule
/// stops this crate from implementing `Serialize` for a foreign type. That is
/// the same shape `modu_core::WorkflowSize` already uses on the config
/// boundary — the defining crate owns the names, the caller parses.
///
/// It is also the safer encoding. `postcard` numbers variants by position, so
/// an unknown level from a newer peer would decode into a *different* level
/// and say nothing; an unparseable name fails loudly. Nothing else guards this
/// — `PROTOCOL_VERSION` is declared but never compared.
pub use modu_core::Effort;

/// Protocol version. Client and modu compare this at handshake and refuse on mismatch.
///
/// Evolves independently of the crate version: the crate version changes every
/// release, the protocol only moves when the message model changes.
/// 2 = 模型档案过线（`Op::{ListModels,SaveModel,UseModel}`）。
/// 3 = Codex 认证档案与 agent 活动状态事件。
/// 4 = 模型删除；子代理配额改为每父代理累计派发上限。
/// 5 = 第一层独立子代理配额，SetSwarm/SwarmLimits 新增 root_limit。
/// 6 = 结构化工具事件（`ToolStarted`/`ToolFinished`）与 `TurnView` 的逐次调用明细。
/// 7 = MCP：服务器列表与启停（`ListMcp`/`SetMcpEnabled`/…/`McpServers`），提问框的文本题。
/// 8 = 握手（`Op::Hello` / `Event::HelloAck`）：版本不一致时明确拒绝，不再"解码成功但意思不对"。
/// 9 = `Op::DiscardGoal`（`/goal discard`、`/goal restart`）。
/// 10 = 子代理结构化事件（`Event::Subagent`）、`Op::CancelSubagent`、审批与提问带上
///      发起它的子代理（`AgentTag`）、后台子代理完成后的自动回合（`Event::AutoTurn`）。
/// 11 = 订阅池与自动故障切换（`Op::{ListModelGroups,SaveModelGroup,DeleteModelGroup,
///      UseModelGroup,RotateModelGroup}`、`Event::{ModelGroupsListed,ModelGroupSaved,
///      ModelGroupDeleted,SubscriptionFailover}`）。
/// 12 = 工具调用结束事件不再携带单次耗时（`ToolFinished` 去掉 `ms`）。
/// 13 = `UsageView` 新增 `model_ms`：本轮模型请求实际耗时，用于计算扣除工具执行后的平均 TPS。
pub const PROTOCOL_VERSION: u16 = 13;

/// Session identifier. Assigned monotonically by the server.
pub type SessionId = u64;

/// 保留的模型操作拒绝回执：只在尚未修改任何配置时发送。
/// 保持现有帧格式；客户端可安全解除等待，其余通用错误仍按结果未知处理。
pub const MODEL_CHANGE_BUSY_MESSAGE: &str = "session is busy — wait before changing models";

/// Client → modu.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Op {
    /// Create a new session.
    CreateSession {
        cwd: String,
        model: String,
    },
    /// Send a user message and start generation.
    SendMessage {
        session: SessionId,
        text: String,
    },
    /// 插队：**打断**正在跑的那一轮，把这条消息立刻送进去，让模型先办它。
    ///
    /// 不是 `Interrupt` + `SendMessage` 两步走。两步之间有一个真实存在的中间态——
    /// 已经停了、还没开跑——客户端会在那一瞬闪回 Idle，而用户看到的是"消息发出去了，
    /// 但什么都没发生"。这里一次做完：那一轮是**被换掉**的，不是断掉之后接上的。
    Interject {
        session: SessionId,
        text: String,
    },
    /// Interrupt the current generation (keep what has already been produced).
    Interrupt {
        session: SessionId,
    },
    /// Subscribe to this session's event stream. Without a subscription, no [`Event`] arrives.
    Subscribe {
        session: SessionId,
    },
    /// Unsubscribe. Background tabs use this to stop the token stream and keep only status events.
    Unsubscribe {
        session: SessionId,
    },
    /// Fetch a history window. The TUI's virtual scroll uses this to pull on demand
    /// instead of downloading the entire history to the client.
    GetWindow {
        session: SessionId,
        from: usize,
        len: usize,
    },
    /// Close and release the session.
    CloseSession {
        session: SessionId,
    },
    /// Answer an out-of-workspace approval request.
    ApprovalResponse {
        session: SessionId,
        request_id: u64,
        decision: ApprovalChoice,
    },
    /// Set how hard the session should ask the model to think, from here on.
    ///
    /// `level` is an [`Effort`] name (`off`, `low`, … `max`); see the re-export
    /// above for why it is a string rather than the enum. The modu answers with
    /// [`Event::EffortSet`] carrying what the backend will actually honour.
    ///
    /// Applies from the **next** turn; one already running keeps the level it
    /// started with, so a single turn never mixes two.
    ///
    /// **Appended after the variants above on purpose.** `postcard` numbers
    /// variants by position, so inserting one in the middle would silently
    /// change what an older peer decodes.
    SetEffort {
        session: SessionId,
        level: String,
    },
    /// Explicit live session approval override.
    SetYolo {
        session: SessionId,
        enabled: bool,
    },
    QuestionResponse {
        session: SessionId,
        request_id: u64,
        answer: QuestionAnswer,
    },
    ResetSession {
        session: SessionId,
        model: String,
    },
    ListSessions {
        session: SessionId,
    },
    ResumeSession {
        session: SessionId,
        id: String,
    },
    /// 子代理的配额：`None` 表示"这一项不动"。
    ///
    /// `max_concurrent` 是嵌套父代理的累计身份上限；`root_limit` 独立控制主会话。改完由后端回一条
    /// [`Event::SwarmLimits`]——客户端显示的是后端真正在用的数，不是它自己发出去的那个。
    SetSwarm {
        session: SessionId,
        #[serde(default)]
        root_limit: Option<u32>,
        max_concurrent: Option<u32>,
        max_total: Option<u32>,
        max_depth: Option<u32>,
    },
    /// 跑一个 goal 循环：执行 → **独立评审**（清空工具的另一次请求）→ 直到完成或停下。
    ///
    /// 不是 `SendMessage` 的变体：`SendMessage` 是"这一句话，答完就算完"，goal 是
    /// "这件事，做到评审说完成才算完"，会连着打好几轮模型。
    RunGoal {
        session: SessionId,
        /// 目标（`research` 为真时是**研究问题**，playbook 与目标模板由后端拼）。
        objective: String,
        /// 走研究那套：后端会把研究 playbook（可被同名 skill 覆盖）拼进目标。
        research: bool,
    },
    /// 接着上次没跑完的 goal 继续（目标与轮次都从检查点读）。
    ///
    /// 单独一条而不是 `RunGoal` 加个 bool：这里**没有 objective**——用户不该为了
    /// 续跑再抄一遍当初那句话，而目标文本只存在后端。
    ResumeGoal {
        session: SessionId,
    },
    /// 列出"这个会话改过、还能还原"的文件。
    ///
    /// 快照存在**后端**（跟着会话日志走：`<session_dir>/checkpoints/`），前端够不着——
    /// 所以这里是一条请求而不是前端自己扫盘。回 [`Event::UndoList`]。
    ListUndo {
        session: SessionId,
    },
    /// 把一个文件还原成 agent 动手之前的样子。
    ///
    /// 单条操作而不是"回退 N 步"：快照是**逐文件**存的（`restore_latest`），
    /// 没有全局时间线可以回滚，说成"回退一步"会假装有一个并不存在的顺序。
    /// 回 [`Event::FileRestored`]（失败走 [`Event::Error`]）。
    RestoreFile {
        session: SessionId,
        path: String,
    },
    /// 这个会话发现到的技能（名字 + 一行说明）。
    ListSkills {
        session: SessionId,
    },
    /// 这个会话当前的计划（todo list）。
    ///
    /// 计划是**后端的状态**（`Agent::plan_for_display()`，`--continue` 时从盘上恢复），
    /// 完成候选在独立 TODO 复核通过前不会从这里返回。前端此前只能靠解析流过的文本拿到它——
    /// 于是会话一恢复、或者某一轮里模型没重发清单，条带就停在旧版本上，屏幕上"进程在走、列表不刷新"。
    /// 这是一条**读**请求：不改任何状态，只把后端已经握着的、可展示版本取回来。
    GetPlan {
        session: SessionId,
    },
    /// 清理当前会话的计划（todo list）：`completed_only: false` 整表清空并删除磁盘
    /// `.plan.json`；`completed_only: true` 仅移除已完成项、保留待办/进行中项。
    /// 回 [`Event::PlanState`]。
    ClearPlan {
        session: SessionId,
        #[serde(default)]
        completed_only: bool,
    },
    /// 后端手上的模型档案：已经存下的档 + 还没存的内置预设。
    ///
    /// 凭据在**后端**（`~/.modu/models.json`，0600），前端一个字节都拿不到，而且
    /// `modu-tui` 连的可能是**另一台机器上的** server——它本机那份文件根本不是后端
    /// 在用的。所以"列出来"只能是一条请求。回 [`Event::ModelsListed`]。
    ListModels {
        session: SessionId,
    },
    /// 存一个模型档案（新档，或改掉一个同名的旧档），并且**立刻拿它开跑**。
    ///
    /// 与 REPL 的 `/model setup` 同义：写盘（临时文件 + rename + 0600）+ 把 endpoint
    /// 换到活着的 agent 上。api key 在这一条里过一次线——本机 unix socket 是
    /// owner-only 的，而这条 socket 本来就等于"以该用户身份改文件、跑命令"，没有多
    /// 出信任面；但它不进日志、不进转录，见 [`ModelProfileView`] 的 `Debug`。
    ///
    /// 回 [`Event::ModelInUse`]（失败走 [`Event::Error`]）。
    SaveModel {
        session: SessionId,
        profile: ModelProfileView,
    },
    /// 用后端已经存着的某个档（按名字，或它在列表里的 1 起序号）。
    ///
    /// 单独一条而不是"前端把档案发回来"：`/model <名字>` 只需要说"换成这个"，而名字
    /// 怎么解析（大小写、序号、是不是预设）是持有那份文件的那一头的事。回
    /// [`Event::ModelInUse`]。
    UseModel {
        session: SessionId,
        name: String,
    },
    /// Bounded history page. Cursors count raw turns, including hidden internal
    /// turns. `len` is clamped to 1..=64; `usize::MAX` requests the tail page.
    GetHistoryPage {
        session: SessionId,
        from: usize,
        len: usize,
    },
    /// 删除已保存且未使用的档案；追加以保留 postcard 索引。
    DeleteModel {
        session: SessionId,
        name: String,
    },
    /// MCP 服务器列表（回 [`Event::McpServers`]）。
    ListMcp {
        session: SessionId,
    },
    /// 启用或关闭一个 MCP 服务器，并记住这个选择。
    SetMcpEnabled {
        session: SessionId,
        name: String,
        enabled: bool,
    },
    /// 断开并重新连接一个 MCP 服务器。
    McpReconnect {
        session: SessionId,
        name: String,
    },
    /// 远程 MCP 服务器的 OAuth 登录（打开浏览器）。
    McpAuthenticate {
        session: SessionId,
        name: String,
    },
    /// 删除一个远程 MCP 服务器保存的登录凭据。
    McpLogout {
        session: SessionId,
        name: String,
    },
    /// 连接后的第一条消息：客户端说的协议版本。
    ///
    /// 放在枚举**末尾**是有意的：旧服务端解不出这个序号，会回一条"cannot parse
    /// request"的 `Error`（`Error` 的序号从来没变过），新客户端据此判定"服务端太旧"。
    Hello {
        protocol: u16,
        /// `modu-tui 0.4.17` 这类，只用于报错文案。
        client: String,
    },
    /// 丢弃会话里那个没跑完的 goal 的检查点（`/goal discard`；`/goal restart`
    /// 先发它、再发 `RunGoal`）。
    DiscardGoal {
        session: SessionId,
    },
    /// 停掉会话里的某一个子代理（连同它派出的后代），其余的照跑。
    CancelSubagent {
        session: SessionId,
        agent: u64,
    },
    /// 列出这个会话能派的子代理类型（`/agents`）。
    ListAgents {
        session: SessionId,
    },
    /// 自动压缩的上限：上下文到这个数就压（`/autocompact 500K`）。
    ///
    /// 单独一条而不是走环境变量：`MODU_COMPACT_SOFT_TOKENS` 是**启动时**的设定，
    /// 而用户是在对话中途想起来改阈值的。回 [`Event::AutoCompactSet`] 带上真正
    /// 生效的那一档——前端显示的是后端的答案，不是它自己发出去的那个。
    SetAutoCompact {
        session: SessionId,
        limit: AutoCompactLimit,
    },
    /// 列出已保存的订阅组合（failover pool）及当前会话的运行健康状态。
    ListModelGroups {
        session: SessionId,
    },
    /// 创建或更新一个订阅组合；`activate` 为 true 时立即切到此组合。
    SaveModelGroup {
        session: SessionId,
        group: ModelGroupView,
        activate: bool,
    },
    /// 删除一个已保存且非激活的订阅组合。
    DeleteModelGroup {
        session: SessionId,
        name: String,
    },
    /// 启用一个订阅组合。
    UseModelGroup {
        session: SessionId,
        name: String,
    },
    /// 手动轮换当前订阅组合到下一条健康路由，或清除全部冷却计时。
    RotateModelGroup {
        session: SessionId,
        reset_cooldowns: bool,
    },
    /// 列出 daemon 中所有存活的 live 会话（供新客户端发现并 `Subscribe` attach）。
    ListLiveSessions {
        session: SessionId,
    },
}

/// Daemon 中一个存活的 live 会话摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSessionInfo {
    pub session: SessionId,
    pub cwd: String,
    pub model: String,
    pub running: bool,
    pub subscribers: usize,
}

/// `/autocompact` 的三档。
///
/// 与 `modu-core` 的 `SoftLimit` 一一对应：协议不依赖核心库，所以两边各有一个
/// 枚举，映射写在处理这条 op 的地方（`cli/src/session`）。追加在枚举末尾同样是为了
/// `postcard` 的序号。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoCompactLimit {
    /// 关：只在窗口快满时才压。
    #[default]
    Off,
    /// 窗口的四分之一，夹在 128k–256k 之间；小窗口不留这条线。
    Auto,
    /// 明确的 token 数。
    Tokens(u64),
}

/// 一种子代理类型（内置或定义文件）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTypeView {
    pub name: String,
    pub description: String,
    /// `built-in` 或定义文件路径。
    pub source: String,
    pub read_only: bool,
    pub model: Option<String>,
    pub tools: Option<Vec<String>>,
}

/// 哪个子代理发起了这次审批/提问。`None` 是主会话自己。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTag {
    pub id: u64,
    /// 一行任务主题。
    pub topic: String,
    /// 子代理类型（`general-purpose`、`Explore`、自定义定义名…）。
    pub agent_type: String,
}

/// 子代理生命周期与过程，替代旧的文本标记行与 `\u{1e}SA` 夹带。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SubagentUpdate {
    Started {
        id: u64,
        /// 派它的子代理；`None` 是主会话直接派的。
        parent: Option<u64>,
        /// 主会话直接派的是 1。
        depth: u32,
        topic: String,
        agent_type: String,
        model: String,
        background: bool,
    },
    /// 子代理的回复文本（增量）。
    Text { id: u64, text: String },
    ToolStarted {
        id: u64,
        call_id: String,
        name: String,
        headline: String,
    },
    ToolFinished {
        id: u64,
        call_id: String,
        ok: bool,
        preview: String,
        diff: Option<FileDiffView>,
    },
    /// 到目前为止花掉的 token。
    Usage { id: u64, tokens: u64 },
    Finished {
        id: u64,
        ok: bool,
        tokens: u64,
        elapsed_ms: u64,
        tool_calls: u32,
    },
    /// 恢复会话时从磁盘还原的、已结束的子代理（带保存下来的过程文本）。
    Restored {
        id: u64,
        parent: Option<u64>,
        depth: u32,
        topic: String,
        agent_type: String,
        ok: bool,
        tokens: u64,
        transcript: String,
    },
}

impl SubagentUpdate {
    pub fn id(&self) -> u64 {
        match self {
            SubagentUpdate::Started { id, .. }
            | SubagentUpdate::Text { id, .. }
            | SubagentUpdate::ToolStarted { id, .. }
            | SubagentUpdate::ToolFinished { id, .. }
            | SubagentUpdate::Usage { id, .. }
            | SubagentUpdate::Finished { id, .. }
            | SubagentUpdate::Restored { id, .. } => *id,
        }
    }
}

/// User's answer to an approval request.
///
/// Deliberately not reused from `modu-cli`'s `ApprovalDecision`: that type is
/// in-process; this is the wire format. They evolve on different clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalChoice {
    /// Approve this once.
    Once,
    /// Do not ask again for the same kind of operation in this session.
    Always,
    Deny,
}

/// The backend's current execution phase. This is an explicit event rather
/// than a UI guess from transcript text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActivityState {
    Thinking,
    Working,
    Checking,
    Searching,
    Planning,
}

impl ActivityState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Working => "working",
            Self::Checking => "checking",
            Self::Searching => "searching",
            Self::Planning => "planning",
        }
    }
}

/// Modu → client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// Session created; returns the assigned id.
    SessionCreated {
        session: SessionId,
    },
    /// ID of the active persistent log. A resume creates a new continuation log,
    /// so this can differ from `SessionResumed.id` (the source log).
    SessionIdentity {
        session: SessionId,
        id: String,
    },
    /// Streaming text delta.
    ///
    /// Deliberately `String` rather than `Arc<str>`: this boundary is
    /// cross-process. Shared-memory tricks belong on the large-payload
    /// channel; a delta is usually just a few tokens.
    Delta {
        session: SessionId,
        text: String,
    },
    /// One generation turn finished.
    TurnComplete {
        session: SessionId,
        usage: UsageView,
    },
    /// Compaction happened. The client can tell the user "context was compacted".
    Compacted {
        session: SessionId,
        kept_from: usize,
        freed_tokens: u64,
    },
    /// History window. `from` is the global turn index where the window starts.
    Window {
        session: SessionId,
        from: usize,
        turns: Vec<TurnView>,
    },
    /// Current context occupancy, for the TUI watermark.
    ContextUsage {
        session: SessionId,
        used_tokens: u64,
        window: u64,
    },
    /// An error. `fatal` true means the session is no longer usable.
    Error {
        session: SessionId,
        message: String,
        fatal: bool,
    },
    /// A tool call went out of bounds and is waiting for user approval.
    /// The session is **paused** at this step.
    ///
    /// `preview` and `reason` must both be delivered in full: those are what
    /// the user decides on. Omitting either is asking them to sign blindly.
    ApprovalNeeded {
        session: SessionId,
        request_id: u64,
        tool: String,
        preview: String,
        reason: String,
        /// 发起审批的子代理；主会话自己发起时为 `None`。
        agent: Option<AgentTag>,
    },
    /// Answer to [`Op::SetEffort`]. Every field is a list of [`Effort`] names.
    ///
    /// `ladder` is what the backend will **actually do with each rung**, in
    /// ascending order, so the picker can annotate every row. Answering only
    /// for the rung that was just set is not enough: it says nothing about the
    /// others, and a picker that labelled them all with it would be inventing
    /// the numbers it is supposed to be reporting.
    ///
    /// The client shows no annotation at all when this event has not arrived —
    /// which is also what happens against a server too old to send it.
    EffortSet {
        session: SessionId,
        requested: String,
        ladder: Vec<String>,
    },
    YoloSet {
        session: SessionId,
        enabled: bool,
    },
    QuestionNeeded {
        session: SessionId,
        request_id: u64,
        prompt: QuestionPrompt,
    },
    Interrupted {
        session: SessionId,
    },
    SessionReset {
        session: SessionId,
    },
    TurnFailed {
        session: SessionId,
        message: String,
    },
    SessionsListed {
        session: SessionId,
        sessions: Vec<SessionSummary>,
    },
    SessionResumed {
        session: SessionId,
        id: String,
        model: String,
        cwd: String,
    },
    /// goal 循环的状态。开始、每轮、结束各报一次。
    ///
    /// `objective` 为 `None` 表示**没有在跑**（完成、停下、或被打断）——前端据此
    /// 收掉标记，而不是靠解析文本里的 `[Goal finished: …]`（那行可能被打断吞掉，
    /// 也可能来自另一个前端）。
    GoalState {
        session: SessionId,
        /// `None` = 没有在跑。
        ///
        /// 这里**不带轮次**：轮次是循环自己知道的事，它每轮会在正文里打一行
        /// `[Goal round N]`（REPL 里也看得见）。事件负责"在不在跑、跑的是什么"，
        /// 正文负责细节——一处来源说一件事。
        objective: Option<String>,
    },
    /// 后端当前的子代理配额。开新会话时发一次，每次改也发一次。
    SwarmLimits {
        session: SessionId,
        #[serde(default = "default_root_limit")]
        root_limit: u32,
        /// 嵌套父代理可创建的累计身份数（恢复身份不重新计数）。
        max_concurrent: u32,
        /// 整体最大数：**一个进程内所有层级加起来的** agent 总数。
        max_total: u32,
        max_depth: u32,
    },
    /// 会话里改过、还能还原的文件。空列表是**正常**结果（还没改过文件），不是错误。
    UndoList {
        session: SessionId,
        files: Vec<UndoFile>,
    },
    /// 一个文件还原完了。三种"成功"互不相同，前端要照着说，别合成一句"已还原"。
    FileRestored {
        session: SessionId,
        path: String,
        outcome: RestoreOutcome,
    },
    /// 这个会话发现到的技能，按名字排序。
    SkillsListed {
        session: SessionId,
        skills: Vec<SkillInfo>,
    },
    /// 会话当前的计划。`items` 为空是**正常**结果（还没建计划），不是错误。
    PlanState {
        session: SessionId,
        items: Vec<PlanItemView>,
    },
    /// 服务端**没有问用户**就定的审批（无头部署的自动放行/拒绝，或 yolo 下直接放行）。
    ///
    /// 为什么要发出来：yolo 开着、客户端也在场时，工具被自动批准而客户端一无所知——
    /// 屏幕上像什么都没发生过。这条事件是那件事的痕迹。`reason` 说明是谁定的。
    ApprovalAuto {
        session: SessionId,
        /// 工具名，与 `ApprovalNeeded` 同义。
        tool: String,
        /// `Write(/tmp/x)` 这类调用摘要——客户端要显示的是这个，不是工具名。
        preview: String,
        approved: bool,
        /// 谁定的：`yolo` 或 `no client attached`。
        reason: String,
    },
    /// 后端手上的模型档案（[`Op::ListModels`] 的回答）。
    ///
    /// 空列表是**正常**结果，不是错误：新机器上还没有任何档，只剩内置预设——而那些
    /// 也在列表里（`saved: false`），所以正常情况下它不会空。
    ModelsListed {
        session: SessionId,
        rows: Vec<ModelRowView>,
    },
    /// 后端**现在用的**是哪个档。
    ///
    /// [`Op::SaveModel`] 与 [`Op::UseModel`] 共用这一条回答：对用户来说两者只差"要不要
    /// 先写盘"，而"现在在用哪个"是唯一需要看见的结果。没 key 的档也会回这一条
    /// （`ready: false`）——存下来了、也切过去了，只是请求会 401，前端照实说。
    ModelInUse {
        session: SessionId,
        row: ModelRowView,
    },
    /// The agent changed execution phase while the turn is active.
    ActivityState {
        session: SessionId,
        state: ActivityState,
    },
    /// `from` is the resolved raw cursor; `next` is the first unconsumed raw
    /// turn. Empty visible pages can still advance `next`. `next == total`
    /// means end-of-history. Oversized display content is explicitly marked.
    HistoryPage {
        session: SessionId,
        from: usize,
        next: usize,
        total: usize,
        turns: Vec<TurnView>,
    },
    /// 档案已持久化删除，随后发送刷新后的清单。
    ModelDeleted {
        session: SessionId,
        name: String,
    },
    /// Native steering keeps the current generation running. `message` reports
    /// uncertain acceptance without treating the still-running turn as failed.
    InterjectionContinuing {
        session: SessionId,
        message: Option<String>,
    },
    /// 主代理开始执行一次工具调用（子代理的调用不发）。
    ///
    /// 为什么要单独一条事件：文本流里只有 `⚙ headline` 和缩进的预览行，批量调用时
    /// 所有标题先出、结果后出，前端分不清哪段输出属于哪次调用，也拿不到成败。
    /// `call_id` 与随后的 [`Event::ToolFinished`] 配对。
    ToolStarted {
        session: SessionId,
        call_id: String,
        /// 工具名（`Read`、`Bash`…），前端按它归类计数。
        name: String,
        /// `Read(src/main.rs)` 这类一行摘要，与文本流里 `⚙` 后面那段相同。
        headline: String,
    },
    /// 一次工具调用结束。`preview` 与文本流里的预览同一格式（已缩进、已截断）。
    ToolFinished {
        session: SessionId,
        call_id: String,
        ok: bool,
        preview: String,
        /// `Edit` / `Write` 改动前后的行级 diff；其他工具为 `None`。
        diff: Option<FileDiffView>,
    },
    /// MCP 服务器的当前状态。回答 `ListMcp`，连接状态变化时也主动推送。
    McpServers {
        session: SessionId,
        servers: Vec<McpServerView>,
    },
    /// 握手通过：服务端说的协议版本与自己的版本号。版本不一致时服务端回的是
    /// `fatal` 的 `Error` 并断开连接。
    HelloAck {
        protocol: u16,
        server: String,
    },
    /// 子代理的生命周期与过程。
    Subagent {
        session: SessionId,
        update: SubagentUpdate,
    },
    /// [`Op::ListAgents`] 的回答。`errors` 是读不进来的定义文件及原因。
    AgentsListed {
        session: SessionId,
        agents: Vec<AgentTypeView>,
        errors: Vec<String>,
    },
    /// 后端自己开了一轮（没有用户消息）：后台子代理完成，结果交回主会话处理。
    /// 随后是这一轮的 `Delta`… 与 `TurnComplete`/`TurnFailed`。
    AutoTurn {
        session: SessionId,
        reason: String,
    },
    /// [`Op::SetAutoCompact`] 的回答：后端真正生效的那一档。
    AutoCompactSet {
        session: SessionId,
        limit: AutoCompactLimit,
    },
    /// 已保存的订阅组合列表（含当前激活组合的实时路由状态）。
    ModelGroupsListed {
        session: SessionId,
        groups: Vec<ModelGroupView>,
    },
    /// 订阅组合保存完成。
    ModelGroupSaved {
        session: SessionId,
        group: ModelGroupView,
    },
    /// 订阅组合已删除。
    ModelGroupDeleted {
        session: SessionId,
        name: String,
    },
    /// 自动订阅切换通知：任务运行中途识别到限额/配额耗尽后无缝切换到了下一条订阅路由。
    SubscriptionFailover {
        session: SessionId,
        group: String,
        from: String,
        to: String,
        model: String,
        base_url: String,
        reason: String,
    },
    /// [`Op::ListLiveSessions`] 的回答：daemon 当前所有存活的 live 会话。
    LiveSessionsListed {
        session: SessionId,
        sessions: Vec<LiveSessionInfo>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpStatus {
    Disabled,
    Connecting,
    Connected,
    /// 远程服务器要求登录（OAuth）。
    NeedsAuth,
    Failed,
}

/// 一个 MCP 工具或提示词。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpItemView {
    pub name: String,
    pub description: String,
    /// 提示词的参数名；可选参数以 `?` 结尾。工具为空。
    pub arguments: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerView {
    pub name: String,
    /// `user` / `project` / `session`，配置写错的条目为 `config`。
    pub scope: String,
    /// `stdio` / `http` / `sse`。
    pub transport: String,
    /// 命令行或 URL。
    pub target: String,
    pub enabled: bool,
    pub status: McpStatus,
    pub error: Option<String>,
    /// `name version`，来自 initialize。
    pub server: Option<String>,
    pub tools: Vec<McpItemView>,
    pub prompts: Vec<McpItemView>,
    pub resources: bool,
    /// 远程服务器是否已保存登录凭据；stdio 为 `None`。
    pub authenticated: Option<bool>,
    /// 登录进行中：浏览器没打开时让用户自己打开的地址。
    pub login_url: Option<String>,
}

/// 一次文件改动的行级 diff（给人看，模型看不到）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiffView {
    pub added: u32,
    pub removed: u32,
    /// 改动前文件不存在（`Write` 新建）。
    pub created: bool,
    pub lines: Vec<DiffLineView>,
    /// 超出行数上限而没有发过来的 diff 行数。
    pub omitted: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffTag {
    Context,
    Added,
    Removed,
    /// 两个 hunk 之间省略的未改动行。
    Gap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLineView {
    pub tag: DiffTag,
    /// 删除行是旧文件行号，新增/上下文行是新文件行号，Gap 为 0。
    pub line: u32,
    pub text: String,
}

/// Per-call detail of one turn: the call ids (assistant turns) and the results
/// (tool turns), in block order.
///
/// One projection for every `TurnView` builder (server window, server history
/// page, in-process embed) — three hand-written copies is how replay drifted
/// before. `preview` is the caller's display truncation, so the history page can
/// keep its byte bounds.
pub fn tool_detail(
    turn: &modu_core::Turn,
    preview: impl Fn(&str) -> String,
) -> (Vec<String>, Vec<ToolResultView>) {
    let mut ids = Vec::new();
    let mut results = Vec::new();
    for block in turn.blocks() {
        match block {
            modu_core::Block::ToolCall { id, .. } => ids.push(id.to_string()),
            modu_core::Block::ToolResult {
                call_id,
                content,
                is_error,
            } => results.push(ToolResultView {
                call_id: call_id.to_string(),
                ok: !*is_error,
                preview: preview(content),
            }),
            _ => {}
        }
    }
    (ids, results)
}

/// 计划 → 线格式。
///
/// 转换放在这里（两个类型都在本 crate，`modu_core` 又是它的依赖）而不是两个后端各写
/// 一遍 `match`：那正是两处会漂的地方。
pub fn plan_view(plan: Option<&modu_core::Plan>) -> Vec<PlanItemView> {
    plan.map(|p| {
        p.items()
            .iter()
            .map(|i| PlanItemView {
                step: i.step.clone(),
                status: match i.status {
                    modu_core::PlanStatus::Pending => PlanItemStatus::Pending,
                    modu_core::PlanStatus::InProgress => PlanItemStatus::InProgress,
                    modu_core::PlanStatus::Completed => PlanItemStatus::Completed,
                },
            })
            .collect()
    })
    .unwrap_or_default()
}

/// 计划里的一条，前端要的形状。
///
/// 不复用 `modu-core` 的 `PlanItem`：那是会话内部状态（带校验规则、渲染逻辑），
/// 这是**线格式**，两者按各自的节奏演化——与 `ApprovalChoice` 是同一个理由。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PlanItemView {
    pub step: String,
    pub status: PlanItemStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PlanItemStatus {
    Pending,
    InProgress,
    Completed,
}

/// 一个可还原的文件：`versions` 是存了几版（越多次说明改动越多）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UndoFile {
    pub path: String,
    pub versions: u32,
}

/// 还原的三种结果。分开说是因为它们对用户意味着不同的事。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RestoreOutcome {
    /// 写回了旧内容（`bytes` 是写回的字节数）。
    Restored { bytes: u64 },
    /// 删除：这个文件在 agent 动手之前**并不存在**，还原就是把它删掉。
    Deleted,
    /// 没动过它——列出的是这一版快照里没有的路径。
    NotRecorded,
}

/// 一条技能：名字与它自己的一行说明（`SKILL.md` 的 frontmatter）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
}

/// 一个模型档案的线格式：名字 + 端点 + 密钥 + 模型 + 协议 + 上下文窗口。
///
/// 不复用 `modu-cli` 的 `ModelProfile`：那是**磁盘格式**（`models.json` 的形状、serde
/// 默认值都归它管），这是**线格式**，两者按各自的节奏演化——与 `ApprovalChoice`、
/// `PlanItemView` 是同一个理由。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileView {
    pub name: String,
    pub base_url: String,
    /// **空 = 保留同名档里已经存着的那把 key**，不是清空。
    ///
    /// 前端拿不到密钥（清单 [`ModelRowView`] 里就没有这个字段），所以它回传的永远是
    /// 空字符串；照直写下去，改一次 URL 就等于把 key 抹了。
    pub api_key: String,
    pub model: String,
    /// `anthropic`、`openai` 或 `responses`（`Protocol::as_str` 的取值）。
    pub protocol: String,
    pub context_window: u64,
    /// `api_key` or `codex_subscription`. Subscription tokens never travel in
    /// this profile; the backend reads the local subscription auth cache on demand.
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
}

fn default_auth_mode() -> String {
    "api_key".to_string()
}

/// 手写 `Debug`，因为这里面**有密钥**。
///
/// `Op` 与 `Event` 都 derive 了 `Debug`，而它们会在失败路径上被打出来：往返测试的
/// `assert_eq!`、服务端集成测试的断言消息。derive 的 `Debug` 会让一句失败断言把 api key
/// 抄进测试输出——这不是理论风险，是那两条现成的消息。生产路径不打印 op/event
/// （这个仓库没有日志框架），这层是给那些路径兜底的。
impl std::fmt::Debug for ModelProfileView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = if self.api_key.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("ModelProfileView")
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key", &key)
            .field("model", &self.model)
            .field("protocol", &self.protocol)
            .field("context_window", &self.context_window)
            .field("auth_mode", &self.auth_mode)
            .finish()
    }
}

/// 列表里的一行：一个可选的档，加上"后端拿它能不能用"的两个事实。
///
/// 这里**没有 api_key**：列出清单不需要密钥过线，前端也从不显示它。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRowView {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub protocol: String,
    pub context_window: u64,
    #[serde(default = "default_auth_mode")]
    pub auth_mode: String,
    /// 认证可用（API key 非空，或 Codex 订阅的本地登录缓存可用）。未就绪的档仍可选，
    /// 但请求会失败——前端照实说，不假装它可用。
    pub ready: bool,
    /// `false` = 内置预设，还没存进 `models.json`（选中它才落盘）。
    pub saved: bool,
    /// 后端**现在**用的就是这个。
    ///
    /// 读不出来时**全部为 false**（会话正忙拿不到 config 之类），而不是猜一个——猜错
    /// 会让选择器把假的那一行标成"在用"。
    pub active: bool,
}

/// 订阅组合中的单条路由：引用一个已保存的 API 档案，并可选覆写模型 ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRouteView {
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// 订阅组合中某条路由的实时状态（用于 `/pool` 与 `/pool status`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRouteStatusView {
    pub label: String,
    pub profile: String,
    pub model: String,
    pub base_url: String,
    pub ready: bool,
    pub active: bool,
    pub cooldown_remaining_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reason: Option<String>,
}

/// 一个订阅组合（API 订阅与模型组合的自动故障切换池）的线格式。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelGroupView {
    pub name: String,
    pub routes: Vec<GroupRouteView>,
    pub cooldown_secs: u64,
    /// `sticky` 或 `priority`。
    pub strategy: String,
    pub active: bool,
    pub ready_count: usize,
    pub total_count: usize,
    #[serde(default)]
    pub switches: u64,
    #[serde(default)]
    pub runtime_routes: Vec<GroupRouteStatusView>,
}

/// Token usage. Fields line up with mainstream providers' `usage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageView {
    /// Total input INCLUDING cache reads and writes, summed across the drive.
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// 本轮所有模型请求的实际运行耗时（毫秒），不含本地工具执行与排队/退避等待；0 = 未知。
    pub model_ms: u64,
    /// Portion that hit the prefix cache. The only authoritative source of cache-optimization effect.
    pub cache_read_tokens: u64,
    /// Portion written into the cache.
    pub cache_write_tokens: u64,
}

/// Display-oriented view of a turn.
///
/// Deliberately not reused from `modu-core`'s `Turn`: the in-process
/// `Arc<str>` / `Block` enum memory tricks do not help the UI; a flat
/// structure is cheaper on the wire and keeps the UI from depending on
/// core's internals. **Decoupling is why this boundary exists.**
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnView {
    pub role: RoleView,
    /// Merged body text, shown as-is by the UI.
    pub text: String,
    pub tokens: u32,
    /// Summary of tool calls this turn made (name + argument overview).
    pub tool_calls: Vec<String>,
    /// **Display** preview of tool results, already truncated and indented.
    ///
    /// Precomputed by the server: truncation is presentation logic, and the
    /// client should not pull in the whole tool layer for it. Empty string
    /// means there is nothing to show.
    pub output_preview: String,
    /// Whether this turn is a tool result.
    pub is_tool_result: bool,
    /// Call ids parallel to `tool_calls` (assistant turns). Lets the client pair
    /// each call with its result on the following tool turn.
    pub tool_call_ids: Vec<String>,
    /// One entry per tool result block (tool turns), in block order.
    pub tool_results: Vec<ToolResultView>,
}

/// One tool result as the client shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResultView {
    pub call_id: String,
    pub ok: bool,
    /// Display preview, same format as [`TurnView::output_preview`].
    pub preview: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RoleView {
    System,
    User,
    Assistant,
    Tool,
}

impl Op {
    /// Session this op targets, if any.
    pub fn session(&self) -> Option<SessionId> {
        match self {
            Op::CreateSession { .. } => None,
            Op::SendMessage { session, .. }
            | Op::Interject { session, .. }
            | Op::Interrupt { session }
            | Op::Subscribe { session }
            | Op::Unsubscribe { session }
            | Op::GetWindow { session, .. }
            | Op::GetHistoryPage { session, .. }
            | Op::CloseSession { session }
            | Op::ApprovalResponse { session, .. }
            | Op::ResetSession { session, .. }
            | Op::SetSwarm { session, .. }
            | Op::RunGoal { session, .. }
            | Op::ResumeGoal { session }
            | Op::ListUndo { session }
            | Op::RestoreFile { session, .. }
            | Op::ListSkills { session }
            | Op::GetPlan { session }
            | Op::ClearPlan { session, .. }
            | Op::ListModels { session }
            | Op::SaveModel { session, .. }
            | Op::DeleteModel { session, .. }
            | Op::UseModel { session, .. }
            | Op::ListSessions { session }
            | Op::ResumeSession { session, .. }
            | Op::QuestionResponse { session, .. }
            | Op::SetYolo { session, .. }
            | Op::SetEffort { session, .. }
            | Op::ListMcp { session }
            | Op::SetMcpEnabled { session, .. }
            | Op::McpReconnect { session, .. }
            | Op::McpAuthenticate { session, .. }
            | Op::McpLogout { session, .. }
            | Op::DiscardGoal { session }
            | Op::CancelSubagent { session, .. }
            | Op::ListAgents { session }
            | Op::SetAutoCompact { session, .. }
            | Op::ListModelGroups { session }
            | Op::SaveModelGroup { session, .. }
            | Op::DeleteModelGroup { session, .. }
            | Op::UseModelGroup { session, .. }
            | Op::RotateModelGroup { session, .. }
            | Op::ListLiveSessions { session } => Some(*session),
            Op::Hello { .. } => None,
        }
    }
}

impl Event {
    pub fn session(&self) -> SessionId {
        match self {
            Event::SessionCreated { session }
            | Event::SessionIdentity { session, .. }
            | Event::Delta { session, .. }
            | Event::TurnComplete { session, .. }
            | Event::Compacted { session, .. }
            | Event::Window { session, .. }
            | Event::HistoryPage { session, .. }
            | Event::ContextUsage { session, .. }
            | Event::ApprovalNeeded { session, .. }
            | Event::Interrupted { session }
            | Event::TurnFailed { session, .. }
            | Event::SessionReset { session }
            | Event::SessionsListed { session, .. }
            | Event::SessionResumed { session, .. }
            | Event::QuestionNeeded { session, .. }
            | Event::YoloSet { session, .. }
            | Event::EffortSet { session, .. }
            | Event::SwarmLimits { session, .. }
            | Event::GoalState { session, .. }
            | Event::UndoList { session, .. }
            | Event::FileRestored { session, .. }
            | Event::SkillsListed { session, .. }
            | Event::PlanState { session, .. }
            | Event::ApprovalAuto { session, .. }
            | Event::ModelsListed { session, .. }
            | Event::ModelDeleted { session, .. }
            | Event::InterjectionContinuing { session, .. }
            | Event::ModelInUse { session, .. }
            | Event::ActivityState { session, .. }
            | Event::ToolStarted { session, .. }
            | Event::ToolFinished { session, .. }
            | Event::McpServers { session, .. }
            | Event::Subagent { session, .. }
            | Event::AutoTurn { session, .. }
            | Event::AutoCompactSet { session, .. }
            | Event::AgentsListed { session, .. }
            | Event::ModelGroupsListed { session, .. }
            | Event::ModelGroupSaved { session, .. }
            | Event::ModelGroupDeleted { session, .. }
            | Event::SubscriptionFailover { session, .. }
            | Event::LiveSessionsListed { session, .. }
            | Event::Error { session, .. } => *session,
            Event::HelloAck { .. } => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserQuestion {
    pub id: String,
    pub question: String,
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    /// 自由输入题（MCP elicitation 的文本/数字字段）：没有选项，答案在
    /// [`QuestionAnswer::texts`]。
    #[serde(default)]
    pub text: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionPrompt {
    pub questions: Vec<UserQuestion>,
    /// 发起提问的子代理；主会话自己发起时为 `None`。
    #[serde(default)]
    pub agent: Option<AgentTag>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub selections: Vec<Vec<usize>>,
    pub cancelled: bool,
    /// 与题目一一对应；选择题为空串。
    #[serde(default)]
    pub texts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub model: String,
    pub updated_at_ms: u64,
}

fn default_root_limit() -> u32 {
    3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_limit_survives_binary_protocol_roundtrip() {
        let op = Op::SetSwarm {
            session: 1,
            root_limit: Some(32),
            max_concurrent: Some(3),
            max_total: None,
            max_depth: Some(2),
        };
        let bytes = postcard::to_allocvec(&op).unwrap();
        assert_eq!(postcard::from_bytes::<Op>(&bytes).unwrap(), op);
        let event = Event::SwarmLimits {
            session: 1,
            root_limit: 32,
            max_concurrent: 3,
            max_total: 100,
            max_depth: 2,
        };
        let bytes = postcard::to_allocvec(&event).unwrap();
        assert_eq!(postcard::from_bytes::<Event>(&bytes).unwrap(), event);
    }

    #[test]
    fn continuing_interjection_roundtrips_without_renumbering_events() {
        for message in [
            None,
            Some("acceptance unknown; current run continues".into()),
        ] {
            let event = Event::InterjectionContinuing {
                session: 7,
                message,
            };
            let bytes = postcard::to_allocvec(&event).unwrap();
            let previous = postcard::to_allocvec(&Event::ModelDeleted {
                session: 7,
                name: "profile".into(),
            })
            .unwrap();
            assert_eq!(bytes[0], previous[0] + 1);
            assert_eq!(postcard::from_bytes::<Event>(&bytes).unwrap(), event);
            assert_eq!(event.session(), 7);
        }
    }

    #[test]
    fn tool_events_roundtrip_and_are_appended_after_interjection() {
        let started = Event::ToolStarted {
            session: 3,
            call_id: "call_9".into(),
            name: "Bash".into(),
            headline: "Bash(cargo test)".into(),
        };
        let finished = Event::ToolFinished {
            session: 3,
            call_id: "call_9".into(),
            ok: false,
            preview: "  │ 失败\n".into(),
            diff: Some(FileDiffView {
                added: 1,
                removed: 1,
                created: false,
                lines: vec![DiffLineView {
                    tag: DiffTag::Added,
                    line: 170,
                    text: "} => Event::ToolStarted {".into(),
                }],
                omitted: 0,
            }),
        };
        let previous = postcard::to_allocvec(&Event::InterjectionContinuing {
            session: 3,
            message: None,
        })
        .unwrap();
        for (offset, event) in [(1u8, started), (2, finished)] {
            let bytes = postcard::to_allocvec(&event).unwrap();
            assert_eq!(bytes[0], previous[0] + offset, "new variants go at the end");
            assert_eq!(postcard::from_bytes::<Event>(&bytes).unwrap(), event);
            assert_eq!(event.session(), 3);
        }
    }

    #[test]
    fn deletion_round_trips_and_is_appended() {
        let op = Op::DeleteModel {
            session: 7,
            name: "档案".into(),
        };
        let event = Event::ModelDeleted {
            session: 7,
            name: "档案".into(),
        };
        let bytes = postcard::to_allocvec(&op).unwrap();
        let old = postcard::to_allocvec(&Op::GetHistoryPage {
            session: 7,
            from: 0,
            len: 1,
        })
        .unwrap();
        assert_eq!(bytes[0], old[0] + 1);
        assert_eq!(postcard::from_bytes::<Op>(&bytes).unwrap(), op);
        assert_eq!(op.session(), Some(7));
        let bytes = postcard::to_allocvec(&event).unwrap();
        let old = postcard::to_allocvec(&Event::HistoryPage {
            session: 7,
            from: 0,
            next: 0,
            total: 0,
            turns: vec![],
        })
        .unwrap();
        assert_eq!(bytes[0], old[0] + 1);
        assert_eq!(postcard::from_bytes::<Event>(&bytes).unwrap(), event);
        assert_eq!(event.session(), 7);
    }

    #[test]
    fn op_round_trips_through_the_wire() {
        let ops = [
            Op::CreateSession {
                cwd: "/tmp".into(),
                model: "deepseek-flash".into(),
            },
            Op::SendMessage {
                session: 7,
                text: "你好 🚀".into(),
            },
            Op::Interject {
                session: 7,
                text: "等等，先改这个".into(),
            },
            Op::Interrupt { session: 7 },
            Op::Subscribe { session: 7 },
            Op::Unsubscribe { session: 7 },
            Op::GetWindow {
                session: 7,
                from: 10,
                len: 50,
            },
            Op::CloseSession { session: 7 },
            Op::ApprovalResponse {
                session: 7,
                request_id: 3,
                decision: ApprovalChoice::Always,
            },
            Op::SetEffort {
                session: 7,
                level: "xhigh".into(),
            },
            Op::SetYolo {
                session: 7,
                enabled: true,
            },
            Op::ResetSession {
                session: 7,
                model: "new-model".into(),
            },
            Op::QuestionResponse {
                session: 7,
                request_id: 8,
                answer: QuestionAnswer {
                    selections: vec![vec![0, 2]],
                    cancelled: false,
                    texts: vec![],
                },
            },
            Op::SetAutoCompact {
                session: 7,
                limit: AutoCompactLimit::Tokens(500_000),
            },
            Op::ListModels { session: 7 },
            Op::SaveModel {
                session: 7,
                profile: ModelProfileView {
                    name: "work".into(),
                    base_url: "https://api.deepseek.com/anthropic".into(),
                    api_key: "placeholder-测试-🎯".into(),
                    model: "deepseek-flash".into(),
                    protocol: "anthropic".into(),
                    context_window: 670_000,
                    auth_mode: "api_key".into(),
                },
            },
            Op::UseModel {
                session: 7,
                name: "work".into(),
            },
        ];
        for op in ops {
            let bytes = postcard::to_allocvec(&op).expect("encode failed");
            let back: Op = postcard::from_bytes(&bytes).expect("decode failed");
            assert_eq!(op, back);
        }
    }

    #[test]
    fn event_round_trips_through_the_wire() {
        let events = [
            Event::SessionCreated { session: 1 },
            Event::YoloSet {
                session: 1,
                enabled: true,
            },
            Event::ActivityState {
                session: 1,
                state: ActivityState::Searching,
            },
            Event::Interrupted { session: 1 },
            Event::SessionReset { session: 1 },
            Event::TurnFailed {
                session: 1,
                message: "failed".into(),
            },
            Event::QuestionNeeded {
                session: 1,
                request_id: 9,
                prompt: QuestionPrompt {
                    questions: vec![UserQuestion {
                        id: "q".into(),
                        question: "Choose".into(),
                        options: vec![QuestionOption {
                            label: "a".into(),
                            description: "b".into(),
                        }],
                        multi_select: true,
                        text: false,
                    }],
                    agent: None,
                },
            },
            Event::Delta {
                session: 1,
                text: "delta".into(),
            },
            Event::TurnComplete {
                session: 1,
                usage: UsageView {
                    prompt_tokens: 100,
                    completion_tokens: 20,
                    model_ms: 4_200,
                    cache_read_tokens: 80,
                    cache_write_tokens: 0,
                },
            },
            Event::Compacted {
                session: 1,
                kept_from: 30,
                freed_tokens: 5000,
            },
            Event::Window {
                session: 1,
                from: 0,
                turns: vec![TurnView {
                    role: RoleView::Assistant,
                    text: "answer".into(),
                    tokens: 12,
                    tool_calls: vec!["read(src/main.rs)".into()],
                    output_preview: "  │ file contents\n".into(),
                    is_tool_result: false,
                    tool_call_ids: vec!["call_1".into()],
                    tool_results: vec![ToolResultView {
                        call_id: "call_1".into(),
                        ok: false,
                        preview: "  │ boom\n".into(),
                    }],
                }],
            },
            Event::ContextUsage {
                session: 1,
                used_tokens: 1000,
                window: 670_000,
            },
            Event::Error {
                session: 1,
                message: "boom".into(),
                fatal: true,
            },
            Event::ApprovalNeeded {
                session: 1,
                request_id: 3,
                tool: "Write".into(),
                preview: "Write(/tmp/x)".into(),
                reason: "outside the workspace".into(),
                agent: Some(AgentTag {
                    id: 2,
                    topic: "audit".into(),
                    agent_type: "Explore".into(),
                }),
            },
            Event::Subagent {
                session: 1,
                update: SubagentUpdate::Finished {
                    id: 2,
                    ok: true,
                    tokens: 10,
                    elapsed_ms: 5,
                    tool_calls: 1,
                },
            },
            Event::AutoTurn {
                session: 1,
                reason: "background".into(),
            },
            Event::AutoCompactSet {
                session: 1,
                limit: AutoCompactLimit::Auto,
            },
            Event::EffortSet {
                session: 1,
                requested: "xhigh".into(),
                ladder: ["off", "low", "high", "high", "high", "max"]
                    .map(String::from)
                    .to_vec(),
            },
            Event::ApprovalAuto {
                session: 1,
                tool: "Bash".into(),
                preview: "Bash(rm -rf /tmp/x)".into(),
                approved: false,
                reason: "no client attached, --approvals=ask".into(),
            },
            Event::ModelsListed {
                session: 1,
                rows: vec![ModelRowView {
                    name: "work".into(),
                    base_url: "https://api.deepseek.com/anthropic".into(),
                    model: "deepseek-flash".into(),
                    protocol: "anthropic".into(),
                    context_window: 670_000,
                    auth_mode: "api_key".into(),
                    ready: true,
                    saved: true,
                    active: true,
                }],
            },
            Event::ModelInUse {
                session: 1,
                row: ModelRowView {
                    name: "preset-only".into(),
                    base_url: "https://api.openai.com/v1".into(),
                    model: "gpt-4.1".into(),
                    protocol: "openai".into(),
                    context_window: 128_000,
                    auth_mode: "api_key".into(),
                    ready: false,
                    saved: false,
                    active: false,
                },
            },
        ];
        for ev in events {
            let bytes = postcard::to_allocvec(&ev).expect("encode failed");
            let back: Event = postcard::from_bytes(&bytes).expect("decode failed");
            assert_eq!(ev, back);
        }
    }

    #[test]
    fn op_reports_the_session_it_targets() {
        assert_eq!(
            Op::CreateSession {
                cwd: "/".into(),
                model: "m".into()
            }
            .session(),
            None
        );
        assert_eq!(Op::Interrupt { session: 42 }.session(), Some(42));
    }

    #[test]
    fn event_always_reports_a_session() {
        assert_eq!(Event::SessionCreated { session: 9 }.session(), 9);
        assert_eq!(
            Event::Delta {
                session: 9,
                text: "x".into()
            }
            .session(),
            9
        );
        assert_eq!(
            Event::ActivityState {
                session: 9,
                state: ActivityState::Planning
            }
            .session(),
            9
        );
    }

    #[test]
    fn a_profile_never_prints_its_key() {
        // `Op`/`Event` derive `Debug`，而它们**真的**会在失败路径上被打出来：上面两条
        // 往返测试的 `assert_eq!`、`crates/server/tests/integration.rs` 里那句
        // `"{op:?} should report an error"`。derive 会把 key 抄进那些输出，所以
        // `ModelProfileView` 的 Debug 是手写的——这条用例把它钉住。
        let profile = ModelProfileView {
            name: "work".into(),
            base_url: "https://api.deepseek.com".into(),
            api_key: "placeholder-must-not-appear".into(),
            model: "deepseek-flash".into(),
            protocol: "anthropic".into(),
            context_window: 1,
            auth_mode: "api_key".into(),
        };
        let printed = format!("{profile:?}");
        assert!(
            !printed.contains("placeholder-must-not-appear"),
            "{printed}"
        );
        assert!(printed.contains("<redacted>"), "{printed}");
        // 装进 op 里也一样：外面的 Debug 会跟着一路打下去。
        let op = Op::SaveModel {
            session: 1,
            profile,
        };
        let printed = format!("{op:?}");
        assert!(
            !printed.contains("placeholder-must-not-appear"),
            "{printed}"
        );
    }

    #[test]
    fn non_ascii_survives_the_wire() {
        // Chinese and emoji must round-trip losslessly — CJK sessions are a primary workload.
        let op = Op::SendMessage {
            session: 1,
            text: "测试中文与 emoji 🎯 和符号 →".into(),
        };
        let bytes = postcard::to_allocvec(&op).unwrap();
        let back: Op = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(op, back);
    }
}
